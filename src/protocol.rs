use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CLIENT_ID: &str = "amaran-tray";

#[derive(Serialize)]
pub struct Envelope<'a> {
    pub version: u8,
    pub client_id: &'a str,
    #[serde(rename = "type")]
    pub kind: &'a str,
    pub action: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
    pub request: RequestRef<'a>,
}

#[derive(Serialize)]
pub struct RequestRef<'a> {
    #[serde(rename = "type")]
    pub kind: &'a str,
}

impl<'a> Envelope<'a> {
    pub fn new(kind: &'a str, node_id: Option<&'a str>, args: Option<Value>) -> Self {
        Self {
            version: 1,
            client_id: CLIENT_ID,
            kind,
            action: kind,
            node_id,
            args,
            request: RequestRef { kind },
        }
    }
}

#[derive(Deserialize, Debug)]
pub struct Reply {
    #[serde(default)]
    pub code: i32,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub request: Option<RequestEcho>,
    #[serde(default)]
    pub data: Value,
}

#[derive(Deserialize, Debug)]
pub struct RequestEcho {
    #[serde(rename = "type")]
    pub kind: String,
}

impl Reply {
    pub fn request_kind(&self) -> Option<&str> {
        self.request.as_ref().map(|r| r.kind.as_str())
    }

    pub fn payload(&self) -> &Value {
        let nested = &self.data["data"];
        if nested.is_null() {
            &self.data
        } else {
            nested
        }
    }
}

#[allow(dead_code)]
#[derive(Deserialize, Debug, Clone)]
pub struct Device {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub node_id: String,
    #[serde(default)]
    pub rgb_support: bool,
}

impl Device {
    pub fn display_name(&self) -> String {
        if self.name.is_empty() {
            self.node_id.clone()
        } else {
            self.name.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn envelope_matches_cli_shape() {
        let envelope = Envelope::new(
            "set_intensity",
            Some("node-1"),
            Some(json!({ "intensity": 420 })),
        );
        let value = serde_json::to_value(&envelope).expect("serialize");

        assert_eq!(value["version"], 1);
        assert_eq!(value["client_id"], "amaran-tray");
        assert_eq!(value["type"], "set_intensity");
        assert_eq!(value["action"], "set_intensity");
        assert_eq!(value["node_id"], "node-1");
        assert_eq!(value["args"]["intensity"], 420);
        assert_eq!(value["request"]["type"], "set_intensity");
    }

    #[test]
    fn reply_payload_is_unwrapped() {
        let reply: Reply = serde_json::from_str(
            r#"{"code":0,"message":"ok","request":{"type":"get_intensity"},"data":{"data":420}}"#,
        )
        .expect("parse");

        assert_eq!(reply.request_kind(), Some("get_intensity"));
        assert_eq!(reply.payload().as_u64(), Some(420));
    }

    #[test]
    fn reply_payload_accepts_flat_data() {
        let reply: Reply = serde_json::from_str(r#"{"code":0,"data":420}"#).expect("flat");
        assert_eq!(reply.payload().as_u64(), Some(420));
        assert!(reply.message.is_empty());
    }
}
