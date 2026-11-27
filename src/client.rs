use crate::protocol::{Device, Envelope, Reply};
use serde_json::json;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;
use tungstenite::client::IntoClientRequest;
use tungstenite::{client, Message, WebSocket};

#[derive(Debug)]
pub enum Job {
    RefreshFixtures,
    RefreshIntensity { node_id: String },
    SetIntensity { node_id: String, percent: u16 },
}

#[derive(Debug)]
pub enum Event {
    Fixtures(Vec<Device>),
    Intensity(u16),
    Error(String),
}

pub struct WsClient {
    tx: Sender<Job>,
}

impl WsClient {
    pub fn new<F>(url: String, on_event: F) -> Self
    where
        F: Fn(Event) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || worker(url, rx, on_event));
        Self { tx }
    }

    pub fn send(&self, job: Job) {
        let _ = self.tx.send(job);
    }
}

fn worker<F>(url: String, rx: Receiver<Job>, on_event: F)
where
    F: Fn(Event),
{
    let mut socket: Option<WebSocket<TcpStream>> = None;
    while let Ok(job) = rx.recv() {
        match run_job(&mut socket, &url, &job) {
            Ok(Some(event)) => on_event(event),
            Ok(None) => {}
            Err(error) => on_event(Event::Error(error)),
        }
    }
}

fn run_job(
    socket: &mut Option<WebSocket<TcpStream>>,
    url: &str,
    job: &Job,
) -> Result<Option<Event>, String> {
    let mut last_error = String::new();

    for _ in 0..2 {
        if socket.is_none() {
            match connect(url) {
                Ok(connected) => *socket = Some(connected),
                Err(error) => {
                    last_error = error;
                    continue;
                }
            }
        }

        let active = socket.as_mut().expect("socket exists");
        match send_job(active, job) {
            Ok(event) => return Ok(event),
            Err(error) => {
                last_error = error;
                *socket = None;
            }
        }
    }

    Err(format!("Amaran Desktop: {last_error}"))
}

fn send_job(socket: &mut WebSocket<TcpStream>, job: &Job) -> Result<Option<Event>, String> {
    let (kind, node_id, args) = match job {
        Job::RefreshFixtures => ("get_fixture_list", None, None),
        Job::RefreshIntensity { node_id } => ("get_intensity", Some(node_id.as_str()), None),
        Job::SetIntensity { node_id, percent } => (
            "set_intensity",
            Some(node_id.as_str()),
            Some(json!({ "intensity": percent.saturating_mul(10) })),
        ),
    };

    let envelope = Envelope::new(kind, node_id, args);
    let text = serde_json::to_string(&envelope).map_err(|e| e.to_string())?;
    socket
        .send(Message::Text(text.into()))
        .map_err(|e| e.to_string())?;

    loop {
        match socket.read() {
            Ok(Message::Text(text)) => {
                let reply: Reply = serde_json::from_str(&text).map_err(|e| e.to_string())?;
                if let Some(kind_echo) = reply.request_kind() {
                    if kind_echo != kind {
                        continue;
                    }
                }
                if reply.code != 0 {
                    return Err(format!("{}: {}", reply.code, reply.message));
                }
                return match job {
                    Job::RefreshFixtures => {
                        let devices: Vec<Device> = serde_json::from_value(reply.payload().clone())
                            .map_err(|e| e.to_string())?;
                        Ok(Some(Event::Fixtures(devices)))
                    }
                    Job::RefreshIntensity { .. } => {
                        let value = reply
                            .payload()
                            .as_u64()
                            .ok_or_else(|| "no intensity in reply".to_string())?;
                        Ok(Some(Event::Intensity(value as u16)))
                    }
                    Job::SetIntensity { percent, .. } => {
                        let value = reply
                            .payload()
                            .as_u64()
                            .map(|v| v as u16)
                            .unwrap_or_else(|| percent.saturating_mul(10));
                        Ok(Some(Event::Intensity(value)))
                    }
                };
            }
            Ok(Message::Close(_)) => return Err("connection closed".to_string()),
            Ok(_) => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn connect(url: &str) -> Result<WebSocket<TcpStream>, String> {
    let authority = url
        .strip_prefix("ws://")
        .ok_or_else(|| "only ws:// URLs are supported".to_string())?;
    let authority = authority.split('/').next().unwrap_or(authority);
    let addresses: Vec<_> = authority
        .to_socket_addrs()
        .map_err(|e| format!("bad address {authority}: {e}"))?
        .collect();
    if addresses.is_empty() {
        return Err(format!("address did not resolve: {authority}"));
    }

    let mut stream = None;
    let mut last_error = String::new();
    for address in addresses {
        match TcpStream::connect_timeout(&address, Duration::from_secs(2)) {
            Ok(connected) => {
                stream = Some(connected);
                break;
            }
            Err(error) => last_error = format!("connect to {address} failed: {error}"),
        }
    }
    let stream = stream.ok_or(last_error)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let request = url
        .into_client_request()
        .map_err(|e| format!("bad request: {e}"))?;
    let (socket, _response) = client::client(request, stream).map_err(|e| e.to_string())?;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;
    use tungstenite::accept;

    fn spawn_mock(response: serde_json::Value) -> (u16, mpsc::Receiver<serde_json::Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().expect("mock address").port();
        let (request_tx, request_rx) = mpsc::channel();

        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                if let Ok(mut socket) = accept(stream) {
                    if let Ok(Message::Text(text)) = socket.read() {
                        if let Ok(request) = serde_json::from_str::<serde_json::Value>(&text) {
                            let _ = request_tx.send(request);
                        }
                    }
                    let _ = socket.send(Message::Text(response.to_string().into()));
                }
            }
        });

        (port, request_rx)
    }

    #[test]
    fn set_intensity_scales_percent_and_emits_intensity() {
        let (port, request_rx) = spawn_mock(serde_json::json!({
            "code": 0,
            "message": "ok",
            "request": { "type": "set_intensity" },
            "data": { "data": 420 }
        }));

        let (event_tx, event_rx) = mpsc::channel();
        let client = WsClient::new(format!("ws://localhost:{port}"), move |event| {
            let _ = event_tx.send(event);
        });
        client.send(Job::SetIntensity {
            node_id: "node-1".to_string(),
            percent: 42,
        });

        let event = event_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("worker event");
        let request = request_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("mock request");

        assert_eq!(request["type"], "set_intensity");
        assert_eq!(request["node_id"], "node-1");
        assert_eq!(request["args"]["intensity"], 420);
        match event {
            Event::Intensity(value) => assert_eq!(value, 420),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn fixture_list_is_parsed() {
        let (port, _request_rx) = spawn_mock(serde_json::json!({
            "code": 0,
            "message": "ok",
            "request": { "type": "get_fixture_list" },
            "data": {
                "data": [
                    { "id": "a", "name": "Desk", "node_id": "node-a" },
                    { "id": "b", "name": "Back", "node_id": "node-b" }
                ]
            }
        }));

        let (event_tx, event_rx) = mpsc::channel();
        let client = WsClient::new(format!("ws://127.0.0.1:{port}"), move |event| {
            let _ = event_tx.send(event);
        });
        client.send(Job::RefreshFixtures);

        match event_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("worker event")
        {
            Event::Fixtures(devices) => {
                assert_eq!(devices.len(), 2);
                assert_eq!(devices[0].display_name(), "Desk");
                assert_eq!(devices[1].node_id, "node-b");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn flat_reply_without_request_echo_is_accepted() {
        let (port, _request_rx) = spawn_mock(serde_json::json!({
            "code": 0,
            "data": 420
        }));

        let (event_tx, event_rx) = mpsc::channel();
        let client = WsClient::new(format!("ws://127.0.0.1:{port}"), move |event| {
            let _ = event_tx.send(event);
        });
        client.send(Job::RefreshIntensity {
            node_id: "node-1".to_string(),
        });

        match event_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("worker event")
        {
            Event::Intensity(value) => assert_eq!(value, 420),
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
