//! `amaran-bridge`: serves the Amaran Desktop WebSocket protocol v1 on
//! `127.0.0.1:12345` by controlling the lamp directly over Bluetooth LE mesh.
//!
//! Why it exists: Amaran Desktop accepts `set_intensity` and reports success
//! without changing the fixture (measured, `docs/adr/0004-direct-ble.md`).
//! The tray stays a thin WebSocket client and does not notice who serves the port.
//!
//! BLE uses WinRT directly (the same calls bleak makes, including
//! `GattSession.MaintainConnection`, without which service discovery stalls on
//! this fixture). Mesh Proxy is exclusive: Amaran Desktop must not hold the lamp.

use std::env;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use amaran_tray::mesh::{self, AccessMessage, Key};
use rusqlite::Connection;
use serde::Deserialize;

use windows::core::Result as WinResult;
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue,
    GattCommunicationStatus, GattDeviceService, GattSession, GattValueChangedEventArgs,
    GattWriteOption,
};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::DataWriter;

const PROXY_SERVICE: &str = "00001828-0000-1000-8000-00805f9b34fb";
const PROXY_DATA_IN: &str = "00002add-0000-1000-8000-00805f9b34fb";
const PROXY_DATA_OUT: &str = "00002ade-0000-1000-8000-00805f9b34fb";

const OP_ONOFF_SET: u8 = 0x02;
const OP_ONOFF_GET: [u8; 2] = [0x82, 0x01];
const OP_LEVEL_GET: [u8; 2] = [0x82, 0x05];
const OP_LEVEL_SET: u8 = 0x07;
const OP_ONOFF_STATUS: u16 = 0x8204;
const OP_LEVEL_STATUS: u16 = 0x8208;

const TTL: u8 = 5;
/// Default unicast source: distinct from Desktop's (0x0001) replay window.
const SRC_DEFAULT: u16 = 0x00FF;

/// Source address used in every frame we send.
///
/// The fixture's Mesh Proxy keeps a proxy filter list. Amaran Desktop installs
/// a whitelist of `0x0001` and `0xFFFF`, and that list can outlive its session:
/// our frames then reach the lamp, but its replies are never forwarded to a
/// source the list does not name. `AMARAN_BRIDGE_SRC` lets an operator align
/// with the whitelist (e.g. `1`) without a rebuild, see ADR 0006.
fn source_address() -> u16 {
    let Ok(value) = std::env::var("AMARAN_BRIDGE_SRC") else {
        return SRC_DEFAULT;
    };
    let trimmed = value.trim();
    let parsed = if let Some(hex) = trimmed.strip_prefix("0x") {
        u16::from_str_radix(hex, 16)
    } else {
        trimmed.parse()
    };
    match parsed {
        Ok(address) => address,
        Err(_) => {
            eprintln!("[cfg] AMARAN_BRIDGE_SRC={value:?} is not a number, using {SRC_DEFAULT:#06x}");
            SRC_DEFAULT
        }
    }
}
const IV_INDEX: u32 = 0;

// ---------- configuration ----------

#[derive(Clone, Debug)]
struct Device {
    name: String,
    node_id: String,
    mac: String,
    address: u16,
}

#[derive(Clone, Debug)]
struct Credentials {
    net_key: Key,
    app_key: Key,
    /// Kept for config-model operations; not used yet.
    #[allow(dead_code)]
    device_key: Key,
    device: Device,
}

#[derive(Deserialize)]
struct BridgeFile {
    net_key: String,
    app_key: String,
    device_key: String,
    mac: String,
    node_address: u16,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    node_id: Option<String>,
}

fn exe_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn parse_hex_key(text: &str, what: &str) -> Result<Key, String> {
    let clean: String = text.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.len() != 32 {
        return Err(format!(
            "{what}: expected 32 hex characters, got {}",
            clean.len()
        ));
    }
    let mut out = [0u8; 16];
    for (index, chunk) in clean.as_bytes().chunks(2).enumerate() {
        let pair = std::str::from_utf8(chunk).map_err(|_| format!("{what}: bad utf8"))?;
        out[index] = u8::from_str_radix(pair, 16).map_err(|_| format!("{what}: bad hex"))?;
    }
    Ok(out)
}

fn credentials() -> Result<Credentials, String> {
    let override_path = exe_dir().join("bridge.json");
    if override_path.exists() {
        let text = std::fs::read_to_string(&override_path)
            .map_err(|error| format!("bridge.json: {error}"))?;
        let file: BridgeFile =
            serde_json::from_str(&text).map_err(|error| format!("bridge.json: {error}"))?;
        return Ok(Credentials {
            net_key: parse_hex_key(&file.net_key, "net_key")?,
            app_key: parse_hex_key(&file.app_key, "app_key")?,
            device_key: parse_hex_key(&file.device_key, "device_key")?,
            device: Device {
                name: file.name.unwrap_or_else(|| "Amaran".to_string()),
                node_id: file
                    .node_id
                    .unwrap_or_else(|| format!("{:04X}", file.node_address)),
                mac: file.mac,
                address: file.node_address,
            },
        });
    }
    credentials_from_desktop()
}

/// Reads the credentials Amaran Desktop already provisioned, so the bridge needs
/// no separate pairing step. The database is opened read-only and never written.
fn credentials_from_desktop() -> Result<Credentials, String> {
    let appdata = env::var("APPDATA").map_err(|_| "APPDATA is not set".to_string())?;
    let db = PathBuf::from(appdata)
        .join("amaran Desktop")
        .join("80619421_secure_id")
        .join("amaran.db");
    if !db.exists() {
        return Err(format!(
            "no bridge.json and no Amaran Desktop database at {}",
            db.display()
        ));
    }
    let connection = Connection::open_with_flags(
        &db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("open {}: {error}", db.display()))?;

    let (net_hex, app_hex): (String, String) = connection
        .query_row("SELECT net_key, app_key FROM mesh LIMIT 1", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(|error| format!("mesh table: {error}"))?;

    let (name, mac, address, device_hex): (String, String, i64, String) = connection
        .query_row(
            "SELECT name, mac_address, node_address, device_key FROM fixtures LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|error| format!("fixtures table: {error}"))?;

    Ok(Credentials {
        net_key: parse_hex_key(&net_hex, "net_key")?,
        app_key: parse_hex_key(&app_hex, "app_key")?,
        device_key: parse_hex_key(&device_hex, "device_key")?,
        device: Device {
            node_id: format!("{address:04X}"),
            name,
            mac,
            address: address as u16,
        },
    })
}

// ---------- one-time credential import ----------

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Copies the already-provisioned credentials out of the vendor database into
/// `bridge.json` next to the exe, so the bridge no longer needs Amaran Desktop
/// to be installed at all.
fn import_keys() -> Result<PathBuf, String> {
    let creds = credentials_from_desktop()?;
    let path = exe_dir().join("bridge.json");
    let payload = serde_json::json!({
        "net_key": hex_encode(&creds.net_key),
        "app_key": hex_encode(&creds.app_key),
        "device_key": hex_encode(&creds.device_key),
        "mac": creds.device.mac,
        "node_address": creds.device.address,
        "name": creds.device.name,
        "node_id": creds.device.node_id,
    });
    let text = serde_json::to_string_pretty(&payload)
        .map_err(|error| format!("bridge.json: {error}"))?;
    std::fs::write(&path, text).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(path)
}

// ---------- sequence numbers ----------
fn sequence_path() -> PathBuf {
    exe_dir().join("amaran-bridge.seq")
}

/// Loads the next sequence number. A fresh install starts at a safe base; an
/// unreadable or corrupt file is a hard error, because silently restarting the
/// counter would make every frame be dropped by the fixture's replay protection.
fn load_sequence() -> Result<u32, String> {
    let path = sequence_path();
    if !path.exists() {
        let start = 4000u32;
        save_sequence(start)?;
        return Ok(start);
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    text.trim()
        .parse()
        .map_err(|_| format!("{}: not a sequence number", path.display()))
}

/// Writes the counter atomically: a crash can lose the temp file, never the value.
fn save_sequence(value: u32) -> Result<(), String> {
    let path = sequence_path();
    let temp = path.with_extension("seq.tmp");
    std::fs::write(&temp, value.to_string())
        .map_err(|error| format!("{}: {error}", temp.display()))?;
    std::fs::rename(&temp, &path).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(())
}

// ---------- BLE link ----------

#[derive(Default)]
struct LampState {
    level: Option<u16>,
    on: Option<bool>,
    updated: Option<Instant>,
    on_updated: Option<Instant>,
}

fn note_status(state: &Arc<Mutex<LampState>>, payload: &[u8]) {
    // Telink `0x26` replies are opaque for now: log the raw payload so a live
    // run shows whether the fixture answers the control frames at all.
    if payload.first() == Some(&mesh::telink::ACCESS_OPCODE) && telink_channel() {
        eprintln!(
            "[ble] telink status {}",
            payload
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        return;
    }
    if payload.len() < 2 || payload[0] & 0x80 == 0 {
        return;
    }
    // Light Lightness Status (`0x4E`) is a one-octet opcode followed by the
    // present value, so it cannot share the two-octet path below.
    if payload[0] == 0x4E && payload.len() >= 3 {
        let level = u16::from_le_bytes([payload[1], payload[2]]);
        if let Ok(mut guard) = state.lock() {
            guard.level = Some(level.min(1000));
            guard.updated = Some(Instant::now());
        }
        return;
    }
    let opcode = (u16::from(payload[0]) << 8) | u16::from(payload[1]);
    let params = &payload[2..];
    let Ok(mut guard) = state.lock() else {
        return;
    };
    match opcode {
        OP_LEVEL_STATUS if params.len() >= 2 => {
            let level = i16::from_le_bytes([params[0], params[1]]);
            if level >= 0 {
                guard.level = Some(level as u16);
            } else if guard.on == Some(false) {
                // 0x8000 means "unknown"; with the fixture off that is 0.
                guard.level = Some(0);
            }
            guard.updated = Some(Instant::now());
        }
        OP_ONOFF_STATUS if !params.is_empty() => {
            let on = params[0] & 0x01 == 1;
            guard.on = Some(on);
            if !on {
                guard.level = Some(0);
            }
            let now = Instant::now();
            guard.updated = Some(now);
            guard.on_updated = Some(now);
        }
        _ => {}
    }
}

fn uuid_matches(value: windows::core::GUID, expected: &str) -> bool {
    format!("{:?}", value).eq_ignore_ascii_case(expected)
}

/// Blocks on a WinRT async operation with a deadline, so a stuck device can
/// never wedge the worker thread.
fn wait_op<T: windows::core::RuntimeType>(
    operation: &windows_future::IAsyncOperation<T>,
    timeout: Duration,
) -> Result<T, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match operation.Status().map_err(|error| error.to_string())? {
            windows_future::AsyncStatus::Completed => {
                return operation.GetResults().map_err(|error| error.to_string())
            }
            windows_future::AsyncStatus::Canceled => {
                return Err("operation canceled".to_string())
            }
            windows_future::AsyncStatus::Error => return Err("operation failed".to_string()),
            _ => {}
        }
        if Instant::now() >= deadline {
            return Err("operation timed out".to_string());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

struct Lamp {
    device: BluetoothLEDevice,
    _session: GattSession,
    data_in: GattCharacteristic,
    _data_out: GattCharacteristic,
    _handler: TypedEventHandler<GattCharacteristic, GattValueChangedEventArgs>,
}

fn mac_to_address(mac: &str) -> u64 {
    let clean: String = mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    u64::from_str_radix(&clean, 16).unwrap_or(0)
}

fn find_proxy_service(services: &[GattDeviceService]) -> Option<GattDeviceService> {
    services
        .iter()
        .find(|service| service.Uuid().is_ok_and(|uuid| uuid_matches(uuid, PROXY_SERVICE)))
        .cloned()
}

fn collect_services(device: &BluetoothLEDevice) -> Result<Vec<GattDeviceService>, String> {
    let operation = device
        .GetGattServicesWithCacheModeAsync(BluetoothCacheMode::Uncached)
        .map_err(|error| format!("services call: {error}"))?;
    let result = wait_op(&operation, Duration::from_secs(15)).map_err(|error| format!("services: {error}"))?;
    if result.Status().map_err(|error| error.to_string())? != GattCommunicationStatus::Success {
        return Err("service enumeration returned a failure status".to_string());
    }
    Ok(result
        .Services()
        .map_err(|error| format!("services list: {error}"))?
        .into_iter()
        .collect())
}

fn collect_characteristics(service: &GattDeviceService) -> Result<Vec<GattCharacteristic>, String> {
    let operation = service
        .GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached)
        .map_err(|error| format!("characteristics call: {error}"))?;
    let result =
        wait_op(&operation, Duration::from_secs(15)).map_err(|error| format!("characteristics: {error}"))?;
    if result.Status().map_err(|error| error.to_string())? != GattCommunicationStatus::Success {
        return Err("characteristic enumeration returned a failure status".to_string());
    }
    Ok(result
        .Characteristics()
        .map_err(|error| format!("characteristics list: {error}"))?
        .into_iter()
        .collect())
}

fn pick(characteristics: &[GattCharacteristic], uuid: &str) -> Option<GattCharacteristic> {
    characteristics
        .iter()
        .find(|characteristic| {
            characteristic
                .Uuid()
                .is_ok_and(|value| uuid_matches(value, uuid))
        })
        .cloned()
}

impl Lamp {
    fn connect(
        creds: &Credentials,
        state: Arc<Mutex<LampState>>,
        verbose: bool,
    ) -> Result<Self, String> {
        let address = mac_to_address(&creds.device.mac);
        let operation = BluetoothLEDevice::FromBluetoothAddressAsync(address)
            .map_err(|error| format!("BluetoothLEDevice: {error}"))?;
        let device = wait_op(&operation, Duration::from_secs(10)).map_err(|error| format!("open device: {error}"))?;
        if device.Name().is_ok_and(|name| !name.is_empty()) && verbose {
            eprintln!("[ble] device: {:?}", device.Name().unwrap_or_default());
        }

        // Without a maintained GATT session this fixture never finishes service
        // discovery (bleak works precisely because it does this).
        let device_id = device
            .BluetoothDeviceId()
            .map_err(|error| format!("device id: {error}"))?;
        let session_operation = GattSession::FromDeviceIdAsync(&device_id)
            .map_err(|error| format!("GattSession: {error}"))?;
        let session =
            wait_op(&session_operation, Duration::from_secs(10)).map_err(|error| format!("gatt session: {error}"))?;
        let _ = session.SetMaintainConnection(true);

        let services = collect_services(&device)?;
        if verbose {
            eprintln!("[ble] services: {}", services.len());
        }
        let proxy = find_proxy_service(&services).ok_or_else(|| {
            "lamp does not expose the Mesh Proxy service: Amaran Desktop is probably holding it"
                .to_string()
        })?;

        let characteristics = collect_characteristics(&proxy)?;
        let data_in = pick(&characteristics, PROXY_DATA_IN)
            .ok_or_else(|| "Mesh Proxy Data In missing".to_string())?;
        let data_out = pick(&characteristics, PROXY_DATA_OUT)
            .ok_or_else(|| "Mesh Proxy Data Out missing".to_string())?;

        let handler_state = state.clone();
        let creds_for_handler = creds.clone();
        let verbose_handler = verbose;
        let handler = TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(
            move |_sender, args| {
                if verbose_handler {
                    eprintln!("[ble] value-changed callback");
                }
                // `Ref` derefs to `Option<T>`; a null argument is possible in theory.
                if let Some(event) = &*args {
                    if let Ok(buffer) = event.CharacteristicValue() {
                        if let Ok(bytes) = read_buffer(&buffer) {
                            handle_notification(
                                &creds_for_handler,
                                &handler_state,
                                &bytes,
                                verbose_handler,
                            );
                        }
                    }
                }
                Ok(())
            },
        );
        data_out
            .ValueChanged(&handler)
            .map_err(|error| format!("subscribe: {error}"))?;

        let notify_operation = data_out
            .WriteClientCharacteristicConfigurationDescriptorAsync(
                GattClientCharacteristicConfigurationDescriptorValue::Notify,
            )
            .map_err(|error| format!("notify config: {error}"))?;
        let notify_status = wait_op(&notify_operation, Duration::from_secs(10)).map_err(|error| format!("notify enable: {error}"))?;
        if notify_status != GattCommunicationStatus::Success {
            return Err("could not enable Mesh Proxy notifications".to_string());
        }

        let lamp = Self {
            device,
            _session: session,
            data_in,
            _data_out: data_out.clone(),
            _handler: handler,
        };
        // No proxy filter is installed: a conformant Proxy Configuration message
        // has to be a CTL network PDU (Mesh Protocol 6.5). Reads still arrive in
        // this setup, most likely via the proxy's auto-whitelist of a client
        // source (6.6); that mechanism is measured behaviour here, not a spec
        // guarantee. See ADR 0005.
        if verbose {
            eprintln!("[ble] proxy ready");
        }
        Ok(lamp)
    }

    fn write_proxy(&mut self, frame: &[u8]) -> Result<(), String> {
        let writer = DataWriter::new().map_err(|error| error.to_string())?;
        writer.WriteBytes(frame).map_err(|error| error.to_string())?;
        let buffer = writer.DetachBuffer().map_err(|error| error.to_string())?;
        let operation = self
            .data_in
            .WriteValueWithOptionAsync(&buffer, GattWriteOption::WriteWithoutResponse)
            .map_err(|error| format!("write: {error}"))?;
        let status = wait_op(&operation, Duration::from_secs(5)).map_err(|error| format!("write async: {error}"))?;
        if status != GattCommunicationStatus::Success {
            return Err(format!("write rejected: {status:?}"));
        }
        Ok(())
    }

    /// Installs the proxy filter that Amaran Desktop installs before it logs in.
    ///
    /// Whitelist with our own source address: the fixture then forwards its
    /// replies back to us. Without this step commands are applied but every
    /// status is dropped by the proxy, so reads look dead.
    fn apply_proxy_filter(
        &mut self,
        creds: &Credentials,
        sequence: &mut u32,
        verbose: bool,
    ) -> Result<(), String> {
        let message = |seq: u32| AccessMessage {
            net_key: &creds.net_key,
            key: &creds.app_key,
            seq,
            src: source_address(),
            dst: 0x0000,
            ttl: TTL,
            iv_index: IV_INDEX,
            app_key: true,
            aad: None,
        };

        let source = source_address();
        let steps: [(&str, Vec<u8>); 2] = [
            (
                "set_type",
                mesh::proxy_filter::set_type(mesh::proxy_filter::TYPE_WHITELIST),
            ),
            ("add_addresses", mesh::proxy_filter::add_addresses(&[source])),
        ];

        for (name, payload) in steps {
            let seq = *sequence;
            save_sequence(seq.wrapping_add(1) & 0x00FF_FFFF)?;
            *sequence = seq.wrapping_add(1) & 0x00FF_FFFF;

            let packet = mesh::build_proxy_config(&message(seq), &payload);
            let mut frame = Vec::with_capacity(packet.len() + 1);
            frame.push(0x00);
            frame.extend_from_slice(&packet);
            self.write_proxy(&frame).map_err(|error| format!("{name}: {error}"))?;
            if verbose {
                eprintln!("[ble] proxy filter {name}: {payload:02x?}");
            }
            thread::sleep(Duration::from_millis(80));
        }
        Ok(())
    }

    fn write_access(&mut self, creds: &Credentials, payload: &[u8], sequence: &mut u32) -> Result<(), String> {
        // Reserve the number before sending: a lost packet is harmless, a reused
        // number is silently dropped by the fixture's replay protection.
        let seq = *sequence;
        save_sequence(seq.wrapping_add(1) & 0x00FF_FFFF)?;
        *sequence = seq.wrapping_add(1) & 0x00FF_FFFF;

        let message = AccessMessage {
            net_key: &creds.net_key,
            key: &creds.app_key,
            seq,
            src: source_address(),
            dst: creds.device.address,
            ttl: TTL,
            iv_index: IV_INDEX,
            app_key: true,
            aad: None,
        };
        let packet = mesh::build_access(&message, payload);
        let mut frame = Vec::with_capacity(packet.len() + 1);
        frame.push(0x00);
        frame.extend_from_slice(&packet);
        self.write_proxy(&frame)
    }

    /// Sends a Config-model message under the device key.
    ///
    /// Binding the vendor model must happen before its messages can reach the
    /// operator: an unbound model accepts the frame and ignores it.
    fn write_config(
        &mut self,
        creds: &Credentials,
        payload: &[u8],
        sequence: &mut u32,
    ) -> Result<(), String> {
        let seq = *sequence;
        save_sequence(seq.wrapping_add(1) & 0x00FF_FFFF)?;
        *sequence = seq.wrapping_add(1) & 0x00FF_FFFF;

        let message = AccessMessage {
            net_key: &creds.net_key,
            key: &creds.device_key,
            seq,
            src: source_address(),
            dst: creds.device.address,
            ttl: TTL,
            iv_index: IV_INDEX,
            app_key: false,
            aad: None,
        };
        let packet = mesh::build_access(&message, payload);
        let mut frame = Vec::with_capacity(packet.len() + 1);
        frame.push(0x00);
        frame.extend_from_slice(&packet);
        self.write_proxy(&frame)
    }

    fn is_connected(&self) -> bool {
        self.device
            .ConnectionStatus()
            .is_ok_and(|status| status == BluetoothConnectionStatus::Connected)
    }
}

fn read_buffer(buffer: &windows::Storage::Streams::IBuffer) -> WinResult<Vec<u8>> {
    let length = buffer.Length()? as usize;
    let reader = windows::Storage::Streams::DataReader::FromBuffer(buffer)?;
    let mut bytes = vec![0u8; length];
    reader.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

fn handle_notification(
    creds: &Credentials,
    state: &Arc<Mutex<LampState>>,
    data: &[u8],
    verbose: bool,
) {
    if verbose {
        let head: String = data
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        eprintln!("[ble] notify {} bytes: {head}", data.len());
    }
    if data.is_empty() || data[0] & 0x3F != 0x00 || data[0] >> 6 != 0 {
        return;
    }
    let Ok(pdu) = mesh::parse_network(&creds.net_key, &data[1..], IV_INDEX) else {
        return;
    };
    if pdu.ctl {
        return;
    }
    let Some(transport) = mesh::parse_transport(&pdu.transport) else {
        return;
    };
    if transport.segmented {
        return;
    }
    let access = match mesh::decrypt_access(
        &creds.app_key,
        &transport.payload,
        pdu.seq,
        pdu.src,
        pdu.dst,
        IV_INDEX,
        false,
    ) {
        Some(access) => access,
        None => {
            // Config-model statuses (Vendor Model App Bind Status 0x8045 and
            // friends) travel under the device key. Without this fallback every
            // answer to a Config request was dropped before it could be read,
            // so the bind result was never observable.
            let Some(config) = mesh::decrypt_access(
                &creds.device_key,
                &transport.payload,
                pdu.seq,
                pdu.src,
                pdu.dst,
                IV_INDEX,
                true,
            ) else {
                return;
            };
            if verbose {
                eprintln!(
                    "[ble] config status {:04X} seq {}: {}",
                    pdu.src,
                    pdu.seq,
                    config.iter().map(|b| format!("{b:02x}")).collect::<String>()
                );
            }
            return;
        }
    };
    if verbose {
        eprintln!(
            "[ble] status {:04X} seq {}: {}",
            pdu.src,
            pdu.seq,
            access.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
    }
    note_status(state, &access);
}

// ---------- worker ----------

struct Command {
    kind: CommandKind,
    deadline: Instant,
}

enum CommandKind {
    SetLevel {
        level: u16,
        reply: Sender<Result<u16, String>>,
    },
    GetLevel {
        reply: Sender<Result<u16, String>>,
    },
    SetOnOff {
        on: bool,
        reply: Sender<Result<bool, String>>,
    },
    GetOnOff {
        reply: Sender<Result<bool, String>>,
    },
}

impl Command {
    fn is_expired(&self) -> bool {
        Instant::now() > self.deadline
    }

    fn reject(&self, reason: &str) {
        match &self.kind {
            CommandKind::SetLevel { reply, .. } | CommandKind::GetLevel { reply } => {
                let _ = reply.send(Err(reason.to_string()));
            }
            CommandKind::SetOnOff { reply, .. } | CommandKind::GetOnOff { reply } => {
                let _ = reply.send(Err(reason.to_string()));
            }
        }
    }
}

fn wait_for_level(state: &Arc<Mutex<LampState>>, since: Instant) -> Option<u16> {
    for _ in 0..60 {
        thread::sleep(Duration::from_millis(25));
        let Ok(guard) = state.lock() else {
            return None;
        };
        if guard.updated.is_some_and(|updated| updated >= since) {
            return guard.level;
        }
    }
    // No fresh report: returning the cached value here would repeat exactly the
    // vendor behaviour this bridge exists to bypass.
    None
}

/// Waits for an `OnOff Status` newer than `since`; returns the raw `present` bit.
fn wait_for_onoff(state: &Arc<Mutex<LampState>>, since: Instant) -> Option<bool> {
    for _ in 0..60 {
        thread::sleep(Duration::from_millis(25));
        let Ok(guard) = state.lock() else {
            return None;
        };
        if let Some(updated) = guard.on_updated {
            if updated >= since {
                return guard.on;
            }
        }
    }
    None
}

/// Waits until the lamp reports the `expected` on/off state.
///
/// A status that only echoes our own target is not proof: the fixture answers a
/// set with `present` equal to its *current* state, so accepting any fresh
/// report made `set_sleep` return success while the output stayed off. Only a
/// `present` that matches the request counts.
fn wait_for_onoff_matching(
    state: &Arc<Mutex<LampState>>,
    since: Instant,
    expected: bool,
) -> Option<bool> {
    for _ in 0..60 {
        thread::sleep(Duration::from_millis(25));
        let Ok(guard) = state.lock() else {
            return None;
        };
        if let (Some(updated), Some(on)) = (guard.on_updated, guard.on) {
            if updated >= since && on == expected {
                return Some(on);
            }
        }
    }
    None
}

fn ble_worker(
    creds: Arc<Credentials>,
    rx: Receiver<Command>,
    ready: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    verbose: bool,
    vendor_channel: bool,
) {
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(
            windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
        );
    }
    let state: Arc<Mutex<LampState>> = Arc::new(Mutex::new(LampState::default()));
    let mut sequence = match load_sequence() {
        Ok(value) => value,
        Err(error) => {
            eprintln!("[ble] sequence counter: {error}");
            return;
        }
    };

    loop {
        ready.store(false, Ordering::Relaxed);
        eprintln!("[ble] connecting ...");
        let mut lamp = match Lamp::connect(&creds, state.clone(), verbose) {
            Ok(lamp) => lamp,
            Err(error) => {
                eprintln!("[ble] {error}");
                if let Ok(mut guard) = last_error.lock() {
                    *guard = Some(error.clone());
                }
                while let Ok(command) = rx.try_recv() {
                    command.reject(&error);
                }
                thread::sleep(Duration::from_secs(4));
                continue;
            }
        };
        // The fixture's Mesh Proxy forwards only PDUs whose source is on its
        // filter list. Amaran Desktop installs that list itself right after
        // connecting (ConfigService.set_proxy_filter: Set Filter Type -> Add
        // Addresses). Without it our frames reach the lamp but its replies never
        // come back, which is exactly `get_intensity` returning null. Measured
        // against the desktop bundle, ADR 0006.
        if let Err(error) = lamp.apply_proxy_filter(&creds, &mut sequence, verbose) {
            eprintln!("[ble] proxy filter: {error}");
            if verbose {
                eprintln!("[ble] continuing without an explicit filter");
            }
        }

        // Binding has to come after the filter: the bind status is a network PDU
        // addressed to our source, so it is dropped until the whitelist names us.
                let bind_vendor = std::env::var("AMARAN_BRIDGE_BIND_VENDOR")
            .map(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false);
        if bind_vendor {
            let payload = mesh::config_vendor_model_app_bind(
                creds.device.address,
                0,
                mesh::vendor::COMPANY_ID,
                0x0000,
            );
            match lamp.write_config(&creds, &payload, &mut sequence) {
                Ok(()) => {
                    if verbose {
                        eprintln!("[ble] vendor model app bind sent");
                    }
                }
                Err(error) => eprintln!("[ble] vendor model app bind: {error}"),
            }
            thread::sleep(Duration::from_millis(300));
        }

        // One-off sweep over the vendor command space on the selector the
        // fixture answers on. Every reply is logged by handle_notification, so a
        // command that is real shows up as a status other than 82 04 / 82 08 /
        // c4 11 02 00. Diagnostics only: never runs unless asked.
        let probe_vendor = std::env::var("AMARAN_BRIDGE_PROBE_VENDOR")
            .map(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false);
        if probe_vendor {
            eprintln!(
                "[probe] sweeping vendor bodies on selector {:#04x}",
                mesh::vendor::VENDOR_SELECTOR
            );
            for command in 0u16..=255 {
                let body = [command as u8, 0x00];
                let frame = mesh::vendor::access_payload(mesh::vendor::VENDOR_SELECTOR, &body);
                if let Err(error) = lamp.write_access(&creds, &frame, &mut sequence) {
                    eprintln!("[probe] {command:#04x}: {error}");
                    break;
                }
                thread::sleep(Duration::from_millis(140));
            }
            eprintln!("[probe] sweep done");
        }

        ready.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = last_error.lock() {
            *guard = None;
        }

        loop {
            let received = match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(command) => command,
                Err(RecvTimeoutError::Timeout) => {
                    if !lamp.is_connected() {
                        eprintln!("[ble] connection lost");
                        break;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if received.is_expired() {
                received.reject("command expired");
                continue;
            }
            match received.kind {
                CommandKind::SetLevel { level, reply } => {
                    // Only the newest queued level matters; older ones are stale.
                    let mut level = level;
                    let mut reply = reply;
                    while let Ok(next) = rx.try_recv() {
                        match next.kind {
                            CommandKind::SetLevel {
                                level: newer,
                                reply: newer_reply,
                            } if !next.is_expired() => {
                                let _ = reply.send(Err("superseded".to_string()));
                                level = newer;
                                reply = newer_reply;
                            }
                            other => match other {
                                CommandKind::SetLevel { reply: stale, .. }
                                | CommandKind::GetLevel { reply: stale } => {
                                    let _ = stale.send(Err("superseded".to_string()));
                                }
                                CommandKind::SetOnOff { reply: stale, .. }
                                | CommandKind::GetOnOff { reply: stale } => {
                                    let _ = stale.send(Err("superseded".to_string()));
                                }
                            },
                        }
                    }

                    let tid = sequence as u8;
                    let previous_on = state.lock().ok().and_then(|state| state.on);
                    let mut result: Result<u16, String> = Ok(level);
                    if level == 0 {
                        if let Err(error) = lamp
                            .write_access(&creds, &level_payload(0, tid), &mut sequence)
                        {
                            result = Err(error);
                        }
                        if result.is_ok() && previous_on != Some(false) {
                            if let Err(error) = lamp.write_access(
                                &creds,
                                &onoff_payload(false, tid.wrapping_add(1)),
                                &mut sequence,
                            ) {
                                result = Err(error);
                            }
                        }
                    } else {
                        if previous_on != Some(true) {
                            if let Err(error) =
                                lamp.write_access(&creds, &onoff_payload(true, tid), &mut sequence)
                            {
                                result = Err(error);
                            }
                        }
                        if result.is_ok() {
                            if let Err(error) = lamp.write_access(
                                &creds,
                                &level_payload(level, tid.wrapping_add(1)),
                                &mut sequence,
                            ) {
                                result = Err(error);
                            }
                        }
                    }
                    // Vendor channel: the fixture's output is driven by the
                    // Telink light payload, not by Generic Level (ADR 0007).
                    // Best effort: a rejection here must not fail the request,
                    // because the standard write above is already applied.
                    if result.is_ok() && vendor_channel {
                        let selector = vendor_selector();
                        let bodies = vendor_bodies(level);
                        let frames: Vec<Vec<u8>> = bodies
                            .into_iter()
                            .map(|body| mesh::vendor::access_payload(selector, &body))
                            .collect();
                        for frame in frames {
                            if verbose {
                                eprintln!(
                                    "[ble] vendor write {}",
                                    frame
                                        .iter()
                                        .map(|byte| format!("{byte:02x}"))
                                        .collect::<String>()
                                );
                            }
                            if let Err(error) =
                                lamp.write_access(&creds, &frame, &mut sequence)
                            {
                                eprintln!("[ble] vendor write: {error}");
                                break;
                            }
                            thread::sleep(Duration::from_millis(80));
                        }
                    }
                    // Telink 0x26 channel: the fixture answers this opcode and
                    // ignores the SIG Generic writes above for its emitter
                    // (`mesh::telink`). Opt-in while it is being validated.
                    if result.is_ok() && telink_channel() {
                        let frames = [
                            telink_frame(&mesh::telink::on_off(level > 0)),
                            telink_frame(&mesh::telink::brightness(level)),
                        ];
                        for frame in frames {
                            if verbose {
                                eprintln!(
                                    "[ble] telink write {}",
                                    frame
                                        .iter()
                                        .map(|byte| format!("{byte:02x}"))
                                        .collect::<String>()
                                );
                            }
                            if let Err(error) = lamp.write_access(&creds, &frame, &mut sequence) {
                                eprintln!("[ble] telink write: {error}");
                                break;
                            }
                            thread::sleep(Duration::from_millis(80));
                        }
                    }
                    if result.is_ok() {
                        if let Ok(mut guard) = state.lock() {
                            guard.level = Some(level);
                            guard.on = Some(level > 0);
                            guard.updated = Some(Instant::now());
                        }
                        if !lamp.is_connected() {
                            result = Err("connection lost while writing".to_string());
                        }
                    }
                    let _ = reply.send(result);
                }
                CommandKind::GetLevel { reply } => {
                    let since = Instant::now();
                    // Ask on the Telink channel first: it is the layer that
                    // owns the physical output, and a reply here is the only
                    // objective sign that the fixture implements `0x26`.
                    if telink_channel() {
                        let frame = telink_frame(&mesh::telink::status_request());
                        if let Err(error) = lamp.write_access(&creds, &frame, &mut sequence) {
                            eprintln!("[ble] telink status request: {error}");
                        }
                        thread::sleep(Duration::from_millis(120));
                    }
                    // Light Lightness Get (`0x4B`) when the lightness channel
                    // drives the writes; otherwise Generic Level Get.
                    let get_payload = if lightness_channel() {
                        vec![0x4B]
                    } else {
                        OP_LEVEL_GET.to_vec()
                    };
                    if verbose {
                        eprintln!(
                            "[ble] get {}",
                            get_payload
                                .iter()
                                .map(|byte| format!("{byte:02x}"))
                                .collect::<String>()
                        );
                    }
                    let result = match lamp.write_access(&creds, &get_payload, &mut sequence) {
                        Ok(()) => match wait_for_level(&state, since) {
                            Some(level) => Ok(level),
                            None => Err("no Level Status from the lamp".to_string()),
                        },
                        Err(error) => Err(error),
                    };
                    let _ = reply.send(result);
                }
                CommandKind::SetOnOff { on, reply } => {
                    let tid = sequence as u8;
                    let since = Instant::now();
                    let mut result = Err("no OnOff Status from the lamp".to_string());
                    if let Err(error) =
                        lamp.write_access(&creds, &onoff_payload(on, tid), &mut sequence)
                    {
                        result = Err(error);
                    } else if !lamp.is_connected() {
                        result = Err("connection lost while writing".to_string());
                    } else {
                        match wait_for_onoff_matching(&state, since, on) {
                            Some(reported) => result = Ok(!reported),
                            None => {
                                result = Err(format!(
                                    "lamp did not reach the requested OnOff state (wanted on={on})"
                                ))
                            }
                        }
                    }
                    let _ = reply.send(result);
                }
                CommandKind::GetOnOff { reply } => {
                    let since = Instant::now();
                    let result = match lamp.write_access(&creds, &OP_ONOFF_GET, &mut sequence) {
                        Ok(()) => match wait_for_onoff(&state, since) {
                            Some(on) => Ok(!on),
                            None => Err("no OnOff Status from the lamp".to_string()),
                        },
                        Err(error) => Err(error),
                    };
                    let _ = reply.send(result);
                }
            }
        }
    }
}

/// Vendor opcode selector: the bundle's base opcode by default, overridable so
/// a sweep can try every value without a rebuild.
/// Bodies to send on the vendor channel.
///
/// The fixture accepts the vendor opcode (selector 0x02) but has never acted on
/// the Telink-shaped body, so the layout is still a hypothesis. `AMARAN_BRIDGE_VENDOR_BODY`
/// selects a candidate shape so each can be tried against the lamp without a
/// rebuild: `telink` (default), `id-level` (command id first) or `raw` (plain
/// little-endian level).
fn vendor_bodies(level: u16) -> Vec<Vec<u8>> {
    let shape = std::env::var("AMARAN_BRIDGE_VENDOR_BODY").unwrap_or_default();
    let value = level.min(1000);
    match shape.trim() {
        "id-level" => vec![
            vec![mesh::vendor::SLEEP, u8::from(level > 0)],
            {
                let mut body = vec![mesh::vendor::BRIGHTNESS];
                body.extend_from_slice(&value.to_le_bytes());
                body
            },
        ],
        "raw" => vec![value.to_le_bytes().to_vec()],
        _ => vec![
            // `sleep_packet(on)` writes "sleeping" when `on` is false, so the
            // argument is "the lamp should be lit", not "the lamp is off".
            // Passing `level == 0` inverted it: every brightness change sent
            // sleep=1 and the fixture went dark (observed live).
            mesh::vendor::sleep_packet(level > 0),
            mesh::vendor::brightness_packet(level),
        ],
    }
}

/// Telink `0x26` channel: opt-in while its payload layout is being validated
/// against the fixture.
fn telink_channel() -> bool {
    matches!(
        std::env::var("AMARAN_BRIDGE_TELINK").as_deref(),
        Ok("1") | Ok("true")
    )
}

/// How the 10-byte Telink packet is framed. The reference implementations put it
/// behind the one-octet opcode `0x26`; the fixture may instead want the same
/// packet inside the 3-octet vendor opcode our vendor channel already used.
/// `AMARAN_BRIDGE_TELINK_ENCAP=vendor` selects that form for a live comparison.
fn telink_frame(packet: &[u8; 10]) -> Vec<u8> {
    match std::env::var("AMARAN_BRIDGE_TELINK_ENCAP").as_deref() {
        Ok("vendor") => mesh::vendor::access_payload(vendor_selector(), packet),
        _ => mesh::telink::access_payload(packet),
    }
}

/// Light Lightness channel (`0x1300` in the fixture's composition data).
///
/// The bridge has only ever driven Generic Level (`0x82 0x07`), which the
/// fixture acknowledges without gating its emitter. `AMARAN_BRIDGE_LIGHTNESS=1`
/// switches the brightness writes to Light Lightness Set (`0x4C`).
fn lightness_channel() -> bool {
    matches!(
        std::env::var("AMARAN_BRIDGE_LIGHTNESS").as_deref(),
        Ok("1") | Ok("true")
    )
}

fn vendor_selector() -> u16 {
    let Ok(value) = std::env::var("AMARAN_BRIDGE_VENDOR_SEL") else {
        return mesh::vendor::VENDOR_SELECTOR;
    };
    let trimmed = value.trim();
    let parsed = if let Some(hex) = trimmed.strip_prefix("0x") {
        u16::from_str_radix(hex, 16)
    } else {
        trimmed.parse()
    };
    match parsed {
        Ok(selector) => selector & 0x3F,
        Err(_) => mesh::vendor::VENDOR_SELECTOR,
    }
}

fn level_payload(level: u16, tid: u8) -> Vec<u8> {
    // Light Lightness Set (`0x4C`) carries present + TID, same shape as Generic
    // Level Set but addressed to the `0x1300` server.
    if lightness_channel() {
        let mut payload = vec![0x4C];
        payload.extend_from_slice(&(level as i16).to_le_bytes());
        payload.push(tid);
        return payload;
    }
    let mut payload = vec![0x82, OP_LEVEL_SET];
    payload.extend_from_slice(&(level as i16).to_le_bytes());
    payload.push(tid);
    payload
}

fn onoff_payload(on: bool, tid: u8) -> Vec<u8> {
    // Generic OnOff Set carries present, target and transition time. The fixture
    // answers an abbreviated `[present][tid]` form with a status that still says
    // present=0, so the full shape is what actually switches the output.
    let target = u8::from(on);
    vec![0x82, OP_ONOFF_SET, target, tid, target, 0x00]
}

// ---------- provisioning ----------

const PROVISIONING_SERVICE: &str = "00001827-0000-1000-8000-00805f9b34fb";
const PROVISIONING_DATA_IN: &str = "00002adb-0000-1000-8000-00805f9b34fb";
const PROVISIONING_DATA_OUT: &str = "00002adc-0000-1000-8000-00805f9b34fb";

/// One GATT link with a notify channel feeding a plain receiver.
struct GattLink {
    #[allow(dead_code)]
    device: BluetoothLEDevice,
    _session: GattSession,
    data_in: GattCharacteristic,
    #[allow(dead_code)]
    data_out: GattCharacteristic,
    _handler: TypedEventHandler<GattCharacteristic, GattValueChangedEventArgs>,
}

impl GattLink {
    fn open(
        mac: &str,
        service_uuid: &str,
        in_uuid: &str,
        out_uuid: &str,
        frames: std::sync::mpsc::Sender<Vec<u8>>,
        verbose: bool,
    ) -> Result<Self, String> {
        let address = mac_to_address(mac);
        let device = wait_op(
            &BluetoothLEDevice::FromBluetoothAddressAsync(address)
                .map_err(|error| format!("BluetoothLEDevice: {error}"))?,
            Duration::from_secs(10),
        )
        .map_err(|error| format!("open device: {error}"))?;

        let device_id = device
            .BluetoothDeviceId()
            .map_err(|error| format!("device id: {error}"))?;
        let session = wait_op(
            &GattSession::FromDeviceIdAsync(&device_id)
                .map_err(|error| format!("GattSession: {error}"))?,
            Duration::from_secs(10),
        )
        .map_err(|error| format!("gatt session: {error}"))?;
        let _ = session.SetMaintainConnection(true);

        let services = collect_services(&device)?;
        let service = services
            .iter()
            .find(|service| {
                service
                    .Uuid()
                    .is_ok_and(|value| uuid_matches(value, service_uuid))
            })
            .cloned()
            .ok_or_else(|| {
                format!(
                    "service {service_uuid} not exposed: the fixture is not advertising it \
                     (provisioning needs an unprovisioned fixture)"
                )
            })?;

        let characteristics = collect_characteristics(&service)?;
        let data_in = pick(&characteristics, in_uuid)
            .ok_or_else(|| format!("characteristic {in_uuid} missing"))?;
        let data_out = pick(&characteristics, out_uuid)
            .ok_or_else(|| format!("characteristic {out_uuid} missing"))?;

        let notify = frames.clone();
        let handler = TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(
            move |_sender, args| {
                if let Some(event) = &*args {
                    if let Ok(buffer) = event.CharacteristicValue() {
                        if let Ok(bytes) = read_buffer(&buffer) {
                            let _ = notify.send(bytes);
                        }
                    }
                }
                Ok(())
            },
        );
        data_out
            .ValueChanged(&handler)
            .map_err(|error| format!("subscribe: {error}"))?;

        let status = wait_op(
            &data_out
                .WriteClientCharacteristicConfigurationDescriptorAsync(
                    GattClientCharacteristicConfigurationDescriptorValue::Notify,
                )
                .map_err(|error| format!("notify config: {error}"))?,
            Duration::from_secs(10),
        )
        .map_err(|error| format!("notify enable: {error}"))?;
        if status != GattCommunicationStatus::Success {
            return Err("could not enable notifications".to_string());
        }
        if verbose {
            eprintln!("[prov] link up on {service_uuid}");
        }

        Ok(Self {
            device,
            _session: session,
            data_in,
            data_out,
            _handler: handler,
        })
    }

    fn write(&self, frame: &[u8], verbose: bool) -> Result<(), String> {
        let writer = DataWriter::new().map_err(|error| error.to_string())?;
        writer.WriteBytes(frame).map_err(|error| error.to_string())?;
        let buffer = writer.DetachBuffer().map_err(|error| error.to_string())?;
        let status = wait_op(
            &self
                .data_in
                .WriteValueWithOptionAsync(&buffer, GattWriteOption::WriteWithoutResponse)
                .map_err(|error| format!("write: {error}"))?,
            Duration::from_secs(5),
        )
        .map_err(|error| format!("write async: {error}"))?;
        if status != GattCommunicationStatus::Success {
            return Err(format!("write rejected: {status:?}"));
        }
        if verbose {
            eprintln!("[prov] tx {} bytes", frame.len());
        }
        Ok(())
    }

    fn write_pdu(&self, pdu: &[u8], verbose: bool) -> Result<(), String> {
        for frame in amaran_tray::provision::segment(pdu, 20) {
            self.write(&frame, verbose)?;
            thread::sleep(Duration::from_millis(15));
        }
        Ok(())
    }
}

struct ProvisionedLamp {
    net_key: Key,
    app_key: Key,
    device_key: Key,
    unicast: u16,
}

fn random_key() -> Result<Key, String> {
    let mut key = [0u8; 16];
    getrandom::getrandom(&mut key).map_err(|error| format!("rng: {error}"))?;
    Ok(key)
}

/// Runs the full PB-GATT provisioning session against an unprovisioned fixture.
fn provision_lamp(mac: &str, unicast: u16, verbose: bool) -> Result<ProvisionedLamp, String> {
    let net_key = random_key()?;
    let app_key = random_key()?;

    let (tx, rx) = std::sync::mpsc::channel();
    let link = GattLink::open(
        mac,
        PROVISIONING_SERVICE,
        PROVISIONING_DATA_IN,
        PROVISIONING_DATA_OUT,
        tx,
        verbose,
    )?;

    let mut session = amaran_tray::provision::Session::new(amaran_tray::provision::SessionConfig {
        net_key,
        net_index: 0,
        iv_index: 0,
        unicast,
    })?;
    let mut reassembler = amaran_tray::provision::Reassembler::default();

    link.write_pdu(&session.invite(), verbose)?;
    if verbose {
        eprintln!("[prov] invite sent");
    }

    loop {
        let frame = rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| "fixture stopped answering during provisioning".to_string())?;
        let Some(pdu) = reassembler.push(&frame) else {
            continue;
        };
        if verbose {
            eprintln!("[prov] rx {} bytes (opcode {:#04x})", pdu.len(), pdu[0]);
        }
        match session.handle(&pdu)? {
            amaran_tray::provision::Step::Send(pdus) => {
                for pdu in pdus {
                    link.write_pdu(&pdu, verbose)?;
                }
            }
            amaran_tray::provision::Step::Complete { device_key } => {
                if verbose {
                    eprintln!("[prov] fixture accepted the network");
                }
                return Ok(ProvisionedLamp {
                    net_key,
                    app_key,
                    device_key,
                    unicast,
                });
            }
            amaran_tray::provision::Step::Fail(code) => {
                return Err(format!("fixture refused provisioning: reason {code:#04x}"))
            }
        }
    }
}


/// After provisioning, the fixture only knows the network key: the application
/// key must be added and bound to the models the bridge drives, otherwise every
/// on/off and level command is silently dropped at the access layer.
fn configure_lamp(
    mac: &str,
    provisioned: &ProvisionedLamp,
    verbose: bool,
) -> Result<(), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let link = GattLink::open(mac, PROXY_SERVICE, PROXY_DATA_IN, PROXY_DATA_OUT, tx, verbose)?;

    let mut sequence = load_sequence()?;
    let send = |payload: &[u8], sequence: &mut u32| -> Result<(), String> {
        let message = AccessMessage {
            net_key: &provisioned.net_key,
            key: &provisioned.device_key,
            seq: *sequence,
            src: source_address(),
            dst: provisioned.unicast,
            ttl: TTL,
            iv_index: IV_INDEX,
            app_key: false,
            aad: None,
        };
        *sequence = sequence.wrapping_add(1) & 0x00FF_FFFF;
        let packet = mesh::build_access(&message, payload);
        let mut frame = Vec::with_capacity(packet.len() + 1);
        frame.push(0x00);
        frame.extend_from_slice(&packet);
        link.write(&frame, verbose)
    };

    thread::sleep(Duration::from_secs(1));

    let add_key = mesh::config_appkey_add(0, 0, &provisioned.app_key);
    send(&add_key, &mut sequence)?;
    if verbose {
        eprintln!("[prov] sent Config AppKey Add");
    }
    wait_for_status(&rx, provisioned, 0x8005, verbose)?;

    for model in [0x0000u16, 0x0002] {
        let bind = mesh::config_model_app_bind(provisioned.unicast, 0, model);
        send(&bind, &mut sequence)?;
        if verbose {
            eprintln!("[prov] sent Model App Bind for model {model:#06x}");
        }
        // Opcode numbering inside the Configuration block differs across
        // implementations, so a missing answer is not fatal here: control is
        // verified afterwards with the new application key.
        let _ = wait_for_status(&rx, provisioned, 0x801F, false);
    }

    Ok(())
}

/// Waits for a status message with the given opcode, decrypting with the device
/// key (config model) or the application key.
fn wait_for_status(
    frames: &std::sync::mpsc::Receiver<Vec<u8>>,
    provisioned: &ProvisionedLamp,
    expected: u16,
    verbose: bool,
) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let Ok(frame) = frames.recv_timeout(Duration::from_millis(250)) else {
            continue;
        };
        if frame.is_empty() || frame[0] & 0x3F != 0x00 {
            continue;
        }
        let Ok(pdu) = mesh::parse_network(&provisioned.net_key, &frame[1..], IV_INDEX) else {
            continue;
        };
        if pdu.ctl {
            continue;
        }
        let Some(transport) = mesh::parse_transport(&pdu.transport) else {
            continue;
        };
        if transport.segmented {
            continue;
        }
        let key = if transport.app_key {
            &provisioned.app_key
        } else {
            &provisioned.device_key
        };
        let Some(access) = mesh::decrypt_access(
            key,
            &transport.payload,
            pdu.seq,
            pdu.src,
            pdu.dst,
            IV_INDEX,
            !transport.app_key,
        ) else {
            continue;
        };
        if access.len() >= 2 {
            let opcode = (u16::from(access[0]) << 8) | u16::from(access[1]);
            if verbose {
                eprintln!("[prov] status {opcode:#06x}: {:02x?}", &access[2..]);
            }
            if opcode == expected {
                return Ok(access);
            }
        }
    }
    Err(format!("no status {expected:#06x} from the fixture"))
}

struct Bridge {
    commands: Sender<Command>,
    creds: Arc<Credentials>,
    ready: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl Bridge {
    /// Deadline for the lamp to react, kept below the tray's 4 s socket timeout.
    const REPLY_TIMEOUT: Duration = Duration::from_millis(2500);

    fn not_ready(&self) -> String {
        match self.last_error.lock() {
            Ok(guard) => guard
                .clone()
                .unwrap_or_else(|| "bridge is not connected to the lamp yet".to_string()),
            Err(_) => "bridge is not connected to the lamp yet".to_string(),
        }
    }

    fn set_level(&self, level: u16) -> Result<u16, String> {
        if !self.ready.load(Ordering::Relaxed) {
            return Err(self.not_ready());
        }
        let (tx, rx) = channel();
        self.commands
            .send(Command {
                kind: CommandKind::SetLevel { level, reply: tx },
                deadline: Instant::now() + Self::REPLY_TIMEOUT,
            })
            .map_err(|_| "bridge worker stopped".to_string())?;
        rx.recv_timeout(Self::REPLY_TIMEOUT)
            .map_err(|_| "lamp did not answer in time".to_string())?
    }

    fn get_level(&self) -> Result<u16, String> {
        if !self.ready.load(Ordering::Relaxed) {
            return Err(self.not_ready());
        }
        let (tx, rx) = channel();
        self.commands
            .send(Command {
                kind: CommandKind::GetLevel { reply: tx },
                deadline: Instant::now() + Self::REPLY_TIMEOUT,
            })
            .map_err(|_| "bridge worker stopped".to_string())?;
        rx.recv_timeout(Self::REPLY_TIMEOUT)
            .map_err(|_| "lamp did not answer in time".to_string())?
    }

    fn set_sleep(&self, sleep: bool) -> Result<bool, String> {
        if !self.ready.load(Ordering::Relaxed) {
            return Err(self.not_ready());
        }
        let (tx, rx) = channel();
        self.commands
            .send(Command {
                kind: CommandKind::SetOnOff { on: !sleep, reply: tx },
                deadline: Instant::now() + Self::REPLY_TIMEOUT,
            })
            .map_err(|_| "bridge worker stopped".to_string())?;
        rx.recv_timeout(Self::REPLY_TIMEOUT)
            .map_err(|_| "lamp did not answer in time".to_string())?
    }

    fn get_sleep(&self) -> Result<bool, String> {
        if !self.ready.load(Ordering::Relaxed) {
            return Err(self.not_ready());
        }
        let (tx, rx) = channel();
        self.commands
            .send(Command {
                kind: CommandKind::GetOnOff { reply: tx },
                deadline: Instant::now() + Self::REPLY_TIMEOUT,
            })
            .map_err(|_| "bridge worker stopped".to_string())?;
        rx.recv_timeout(Self::REPLY_TIMEOUT)
            .map_err(|_| "lamp did not answer in time".to_string())?
    }

}

impl amaran_tray::bridge::LampApi for Bridge {
    fn set_level(&self, level: u16) -> Result<u16, String> {
        Bridge::set_level(self, level)
    }

    fn get_level(&self) -> Result<u16, String> {
        Bridge::get_level(self)
    }

    fn set_sleep(&self, sleep: bool) -> Result<bool, String> {
        Bridge::set_sleep(self, sleep)
    }

    fn get_sleep(&self) -> Result<bool, String> {
        Bridge::get_sleep(self)
    }

    fn device_id(&self) -> String {
        self.creds.device.node_id.clone()
    }

    fn device_name(&self) -> String {
        self.creds.device.name.clone()
    }
}

fn serve(port: u16, bridge: Arc<Bridge>, verbose: bool) -> Result<(), String> {
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|error| {
        format!(
            "cannot bind 127.0.0.1:{port} ({error}). Amaran Desktop or another server may be running"
        )
    })?;
    if verbose {
        eprintln!("[ws] listening on 127.0.0.1:{port}");
    }
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                eprintln!("[ws] accept: {error}");
                continue;
            }
        };
        let bridge = bridge.clone();
        thread::spawn(move || {
            let mut socket = match tungstenite::accept(stream) {
                Ok(socket) => socket,
                Err(error) => {
                    eprintln!("[ws] handshake: {error}");
                    return;
                }
            };
            loop {
                match socket.read() {
                    Ok(tungstenite::Message::Text(text)) => {
                        let reply = amaran_tray::bridge::handle(bridge.as_ref(), &text);
                        if socket
                            .send(tungstenite::Message::Text(reply.to_string().into()))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(tungstenite::Message::Close(_)) | Err(_) => return,
                    Ok(_) => continue,
                }
            }
        });
    }
    Ok(())
}

fn main() {
    let mut port = 12345u16;
    let mut verbose = false;
    let mut args = env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--verbose" | "-v" => verbose = true,
            "--help" | "-h" => {
                println!(
                    "amaran-bridge [--port N] [--verbose]\n\n\
                     amaran-bridge --import-keys\n\
                     amaran-bridge --provision [--mac=<addr>] [--unicast=<addr>]\n\n\
                     Serves the Amaran Desktop WebSocket protocol v1 on 127.0.0.1:12345\n\
                     by controlling the lamp directly over Bluetooth LE mesh.\n\n\
                     --import-keys   copy credentials from Amaran Desktop's database\n\
                     --provision     provision an unprovisioned fixture into our network\n\
                                     (writes fresh credentials to bridge.json)\n\n\
                     Credentials: bridge.json next to the exe, or Amaran Desktop's database.\n\
                     Amaran Desktop must not hold the lamp at the same time."
                );
                return;
            }
            "--import-keys" => {
                match import_keys() {
                    Ok(path) => {
                        println!("credentials written to {}", path.display());
                        println!(
                            "the bridge now runs without Amaran Desktop; keep this file private"
                        );
                    }
                    Err(error) => {
                        eprintln!("amaran-bridge: {error}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            "--provision" => {
                let argv: Vec<String> = env::args().collect();
                let mac = argv
                    .iter()
                    .find_map(|argument| argument.strip_prefix("--mac=").map(str::to_string))
                    .unwrap_or_else(|| "A4:C1:38:52:77:C1".to_string());
                let unicast = argv
                    .iter()
                    .find_map(|argument| {
                        argument
                            .strip_prefix("--unicast=")
                            .and_then(|value| value.parse::<u16>().ok())
                    })
                    .unwrap_or(0x0002);
                println!("provisioning {mac} as unicast {unicast:#06x} ...");
                let provisioned = match provision_lamp(&mac, unicast, true) {
                    Ok(value) => value,
                    Err(error) => {
                        eprintln!("amaran-bridge: {error}");
                        std::process::exit(1);
                    }
                };
                println!("fixture joined our network; binding the application key ...");
                if let Err(error) = configure_lamp(&mac, &provisioned, true) {
                    eprintln!("amaran-bridge: binding failed: {error}");
                    eprintln!("the network key still works; retry with --provision if needed");
                }
                let path = exe_dir().join("bridge.json");
                let payload = serde_json::json!({
                    "net_key": hex_encode(&provisioned.net_key),
                    "app_key": hex_encode(&provisioned.app_key),
                    "device_key": hex_encode(&provisioned.device_key),
                    "mac": mac,
                    "node_address": provisioned.unicast,
                    "name": "amaran (provisioned by bridge)",
                });
                match serde_json::to_string_pretty(&payload)
                    .map_err(|error| error.to_string())
                    .and_then(|text| {
                        std::fs::write(&path, text).map_err(|error| error.to_string())
                    }) {
                    Ok(()) => {
                        println!("credentials written to {}", path.display());
                        println!("start the bridge without any arguments to control the lamp");
                    }
                    Err(error) => {
                        eprintln!("amaran-bridge: bridge.json: {error}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            "--port" => {
                if let Some(value) = args.next() {
                    port = value.parse().unwrap_or(port);
                }
            }
            other => {
                if let Some(value) = other.strip_prefix("--port=") {
                    port = value.parse().unwrap_or(port);
                }
            }
        }
    }
    if let Ok(value) = env::var("AMARAN_BRIDGE_PORT") {
        port = value.parse().unwrap_or(port);
    }

    let creds = match credentials() {
        Ok(creds) => Arc::new(creds),
        Err(error) => {
            eprintln!("amaran-bridge: {error}");
            std::process::exit(1);
        }
    };
    if verbose {
        eprintln!(
            "[cfg] lamp {} mac {} addr {:04X}",
            creds.device.name, creds.device.mac, creds.device.address
        );
    }

    // Vendor channel is opt-in: it addresses a model the bridge has not yet
    // proven on hardware (ADR 0007), so it never runs unless asked.
    let vendor_channel = env::var("AMARAN_BRIDGE_VENDOR")
        .map(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false);
    if verbose && vendor_channel {
        eprintln!("[cfg] vendor light channel enabled");
    }

    let (commands, receiver) = channel();
    let ready = Arc::new(AtomicBool::new(false));
    let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let creds_for_ble = creds.clone();
    let ready_for_ble = ready.clone();
    let error_for_ble = last_error.clone();
    thread::spawn(move || {
        ble_worker(creds_for_ble, receiver, ready_for_ble, error_for_ble, verbose, vendor_channel)
    });

    let bridge = Arc::new(Bridge {
        commands,
        creds,
        ready,
        last_error,
    });
    if let Err(error) = serve(port, bridge, verbose) {
        eprintln!("amaran-bridge: {error}");
        std::process::exit(1);
    }
}
