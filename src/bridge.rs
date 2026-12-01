//! Wire protocol of the bridge: the Amaran Desktop WebSocket API, version 1.
//!
//! This module is pure on purpose. `amaran-bridge` supplies a `LampApi`
//! implementation backed by Bluetooth; tests supply a fake. That keeps the one
//! contract the tray depends on - envelope shape and status codes - under test
//! without any hardware.

use serde_json::{json, Value};

/// What the bridge needs from the transport.
pub trait LampApi {
    /// Applies a 0..1000 level; returns the value the lamp accepted.
    fn set_level(&self, level: u16) -> Result<u16, String>;
    /// Reads the level back from the lamp.
    fn get_level(&self) -> Result<u16, String>;
    /// Turns the lamp on (`false`) or off (`true`); returns the applied state.
    fn set_sleep(&self, sleep: bool) -> Result<bool, String>;
    /// Reads the on/off state; `true` means the lamp reports itself asleep.
    fn get_sleep(&self) -> Result<bool, String>;
    /// Identity reported to `get_device_list` / `get_fixture_list`.
    fn device_id(&self) -> String;
    fn device_name(&self) -> String;
}

pub const CODE_OK: i32 = 0;
pub const CODE_BAD_REQUEST: i32 = 1001;
pub const CODE_INVALID_TYPE: i32 = 1003;
pub const CODE_UNAVAILABLE: i32 = 1005;

/// Builds a reply in the vendor's shape: `data.data` carries the payload and
/// `request.type` is echoed, which is what the tray's parser expects.
pub fn envelope(
    kind: &str,
    client_id: &str,
    node_id: Option<&str>,
    code: i32,
    message: &str,
    data: Value,
) -> Value {
    let mut request = json!({
        "version": 1,
        "client_id": client_id,
        "type": kind,
    });
    if let Some(node) = node_id {
        request["node_id"] = json!(node);
    }
    let mut inner = json!({
        "client_id": client_id,
        "type": kind,
        "data": data,
    });
    if let Some(node) = node_id {
        inner["node_id"] = json!(node);
    }
    json!({
        "code": code,
        "message": message,
        "version": 1,
        "client_id": client_id,
        "request": request,
        "data": inner,
    })
}

fn device_json<A: LampApi>(api: &A) -> Value {
    let id = api.device_id();
    json!({
        "id": id,
        "name": api.device_name(),
        "node_id": id,
        "rgb_support": false,
    })
}

/// Handles one request message and returns the reply object.
pub fn handle<A: LampApi>(api: &A, text: &str) -> Value {
    let Ok(request) = serde_json::from_str::<Value>(text) else {
        return envelope("", "amaran-bridge", None, CODE_BAD_REQUEST, "bad json", Value::Null);
    };
    let kind = request["type"].as_str().unwrap_or("").to_string();
    let client_id = request["client_id"]
        .as_str()
        .unwrap_or("amaran-bridge")
        .to_string();
    let node_id = request["node_id"].as_str().map(str::to_string);
    let node = node_id.as_deref();

    match kind.as_str() {
        "get_device_list" | "get_fixture_list" => {
            envelope(&kind, &client_id, node, CODE_OK, "ok", json!([device_json(api)]))
        }
        "get_intensity" => match api.get_level() {
            Ok(level) => envelope(&kind, &client_id, node, CODE_OK, "ok", json!(level)),
            Err(error) => envelope(&kind, &client_id, node, CODE_UNAVAILABLE, &error, Value::Null),
        },
        "set_intensity" => {
            let Some(requested) = request["args"]["intensity"].as_i64() else {
                return envelope(
                    &kind,
                    &client_id,
                    node,
                    CODE_BAD_REQUEST,
                    "set_intensity requires a numeric args.intensity",
                    Value::Null,
                );
            };
            let level = requested.clamp(0, 1000) as u16;
            match api.set_level(level) {
                Ok(applied) => envelope(&kind, &client_id, node, CODE_OK, "ok", json!(applied)),
                Err(error) => {
                    envelope(&kind, &client_id, node, CODE_UNAVAILABLE, &error, Value::Null)
                }
            }
        }
        "get_sleep" => match api.get_sleep() {
            Ok(sleep) => envelope(&kind, &client_id, node, CODE_OK, "ok", json!(sleep)),
            Err(error) => envelope(&kind, &client_id, node, CODE_UNAVAILABLE, &error, Value::Null),
        },
        "set_sleep" => {
            let Some(requested) = request["args"]["sleep"].as_bool() else {
                return envelope(
                    &kind,
                    &client_id,
                    node,
                    CODE_BAD_REQUEST,
                    "set_sleep requires a boolean args.sleep",
                    Value::Null,
                );
            };
            match api.set_sleep(requested) {
                Ok(applied) => envelope(&kind, &client_id, node, CODE_OK, "ok", json!(applied)),
                Err(error) => {
                    envelope(&kind, &client_id, node, CODE_UNAVAILABLE, &error, Value::Null)
                }
            }
        }
        other => envelope(
            other,
            &client_id,
            node,
            CODE_INVALID_TYPE,
            &format!("invalid type: `{other}`"),
            Value::Null,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Reply;

    struct FakeLamp {
        level: u16,
        fail: bool,
        sleep: bool,
    }

    impl LampApi for FakeLamp {
        fn set_level(&self, level: u16) -> Result<u16, String> {
            if self.fail {
                return Err("lamp did not answer".to_string());
            }
            Ok(level)
        }
        fn get_level(&self) -> Result<u16, String> {
            if self.fail {
                return Err("lamp did not answer".to_string());
            }
            Ok(self.level)
        }
        fn set_sleep(&self, sleep: bool) -> Result<bool, String> {
            if self.fail {
                return Err("lamp did not answer".to_string());
            }
            Ok(sleep)
        }
        fn get_sleep(&self) -> Result<bool, String> {
            if self.fail {
                return Err("lamp did not answer".to_string());
            }
            Ok(self.sleep)
        }
        fn device_id(&self) -> String {
            "0002".to_string()
        }
        fn device_name(&self) -> String {
            "amaran Verge #1".to_string()
        }
    }

    fn ask(text: &str) -> Value {
        handle(
            &FakeLamp {
                level: 420,
                fail: false,
                sleep: false,
            },
            text,
        )
    }

    fn parse(reply: &Value) -> Reply {
        serde_json::from_str(&reply.to_string()).expect("reply parses as tray Reply")
    }

    #[test]
    fn device_list_is_shaped_like_the_vendor_reply() {
        let reply = ask(r#"{"version":1,"client_id":"tray","type":"get_device_list"}"#);
        let tray = parse(&reply);
        assert_eq!(tray.code, 0);
        assert_eq!(tray.request_kind(), Some("get_device_list"));
        let devices = tray.payload().as_array().expect("array").clone();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0]["node_id"], "0002");
        assert_eq!(devices[0]["rgb_support"], false);
    }

    #[test]
    fn get_intensity_lands_in_data_data() {
        let reply = ask(r#"{"version":1,"client_id":"tray","type":"get_intensity"}"#);
        let tray = parse(&reply);
        assert_eq!(tray.code, 0);
        assert_eq!(tray.payload().as_u64(), Some(420));
    }

    #[test]
    fn set_intensity_clamps_and_echoes_the_applied_value() {
        let reply = ask(r#"{"version":1,"client_id":"tray","type":"set_intensity","args":{"intensity":5000}}"#);
        let tray = parse(&reply);
        assert_eq!(tray.code, 0);
        assert_eq!(tray.payload().as_u64(), Some(1000));
    }

    #[test]
    fn set_intensity_zero_is_a_brightness_change_not_a_power_command() {
        // The Telink brightness frame carries 0 as a level; the WebSocket layer
        // must keep it a level, so the reply is `applied = 0` and not a sleep
        // flag. The brightness-only bridge mode relies on this contract.
        let reply = ask(r#"{"version":1,"client_id":"tray","type":"set_intensity","args":{"intensity":0}}"#);
        let tray = parse(&reply);
        assert_eq!(tray.code, 0);
        assert_eq!(tray.payload().as_u64(), Some(0));
    }

    #[test]
    fn get_intensity_zero_is_a_valid_readback() {
        let reply = handle(
            &FakeLamp {
                level: 0,
                fail: false,
                sleep: false,
            },
            r#"{"version":1,"client_id":"tray","type":"get_intensity"}"#,
        );
        let tray = parse(&reply);
        assert_eq!(tray.code, 0);
        assert_eq!(tray.payload().as_u64(), Some(0));
    }

    #[test]
    fn set_intensity_without_a_number_is_a_request_error() {
        let reply = ask(r#"{"version":1,"client_id":"tray","type":"set_intensity","args":{}}"#);
        let tray = parse(&reply);
        assert_eq!(tray.code, CODE_BAD_REQUEST);
        assert!(tray.message.contains("args.intensity"));
    }

    #[test]
    fn get_sleep_reports_the_lamp_state() {
        let reply = handle(
            &FakeLamp {
                level: 420,
                fail: false,
                sleep: true,
            },
            r#"{"version":1,"client_id":"tray","type":"get_sleep"}"#,
        );
        let tray = parse(&reply);
        assert_eq!(tray.code, 0);
        assert_eq!(tray.payload().as_bool(), Some(true));
    }

    #[test]
    fn set_sleep_echoes_the_applied_state() {
        let reply = ask(r#"{"version":1,"client_id":"tray","type":"set_sleep","args":{"sleep":false}}"#);
        let tray = parse(&reply);
        assert_eq!(tray.code, 0);
        assert_eq!(tray.payload().as_bool(), Some(false));
    }

    #[test]
    fn set_sleep_without_a_boolean_is_a_request_error() {
        let reply = ask(r#"{"version":1,"client_id":"tray","type":"set_sleep","args":{"sleep":"on"}}"#);
        let tray = parse(&reply);
        assert_eq!(tray.code, CODE_BAD_REQUEST);
        assert!(tray.message.contains("args.sleep"));
    }

    #[test]
    fn sleep_transport_failure_becomes_1005() {
        let reply = handle(
            &FakeLamp {
                level: 0,
                fail: true,
                sleep: false,
            },
            r#"{"version":1,"client_id":"tray","type":"set_sleep","args":{"sleep":true}}"#,
        );
        let tray = parse(&reply);
        assert_eq!(tray.code, CODE_UNAVAILABLE);
        assert_eq!(tray.message, "lamp did not answer");
    }

    #[test]
    fn unknown_type_is_rejected_like_the_vendor() {
        let reply = ask(r#"{"version":1,"client_id":"tray","type":"get_status"}"#);
        let tray = parse(&reply);
        assert_eq!(tray.code, CODE_INVALID_TYPE);
        assert_eq!(tray.message, "invalid type: `get_status`");
    }

    #[test]
    fn transport_failure_becomes_1005_with_its_reason() {
        let reply = handle(
            &FakeLamp {
                level: 0,
                fail: true,
                sleep: false,
            },
            r#"{"version":1,"client_id":"tray","type":"get_intensity"}"#,
        );
        let tray = parse(&reply);
        assert_eq!(tray.code, CODE_UNAVAILABLE);
        assert_eq!(tray.message, "lamp did not answer");
    }

    #[test]
    fn bad_json_is_rejected_without_panicking() {
        let reply = ask("not json");
        let tray = parse(&reply);
        assert_eq!(tray.code, CODE_BAD_REQUEST);
    }

    #[test]
    fn node_id_is_echoed_when_the_client_sends_one() {
        let reply = ask(r#"{"version":1,"client_id":"tray","type":"get_intensity","node_id":"0002"}"#);
        assert_eq!(reply["request"]["node_id"], "0002");
        assert_eq!(reply["data"]["node_id"], "0002");
    }
}
