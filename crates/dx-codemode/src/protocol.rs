//! Private protocol. Both peers validate frame boundaries and account for traffic.

use std::io::{self, Read, Write};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

pub const VERSION: u32 = 1;
pub const FRAME_LIMIT: usize = 128 * 1024;
pub const TRAFFIC_LIMIT: usize = 4 * 1024 * 1024;
pub const SOURCE_LIMIT: usize = 64 * 1024;
pub const VALUE_LIMIT: usize = 32 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToWorker {
    Start {
        version: u32,
        #[serde(with = "text")]
        code: String,
    },
    Reply {
        id: u32,
        response: Result<Payload, String>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum FromWorker {
    Ready { version: u32 },
    Request { id: u32, request: Request },
    Finished { result: Result<EncodedText, String> },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Payload {
    Json {
        value: Value,
    },
    Tool {
        status: String,
        content: EncodedText,
        truncated: bool,
        mime_types: Vec<String>,
    },
}

impl Payload {
    pub(crate) fn into_json(self) -> Value {
        match self {
            Self::Json { value } => value,
            Self::Tool {
                status,
                content,
                truncated,
                mime_types,
            } => {
                let images: Vec<Value> = mime_types
                    .into_iter()
                    .map(|mime_type| serde_json::json!({"mime_type": mime_type}))
                    .collect();
                serde_json::json!({"status": status, "content": content.0, "truncated": truncated, "images": images})
            }
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Search { query: String },
    Schema { name: String },
    Call { name: String, args: Value },
}

/// Avoid JSON escaping multiplying the size of a bounded UTF-8 string by six.
#[derive(Debug, Deserialize, Serialize)]
pub struct EncodedText(#[serde(with = "text")] pub String);

pub mod text {
    use super::*;

    pub fn serialize<S: serde::Serializer>(value: &str, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(value))
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<String, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        let bytes = STANDARD.decode(encoded).map_err(serde::de::Error::custom)?;
        String::from_utf8(bytes).map_err(serde::de::Error::custom)
    }
}

#[derive(Default)]
pub struct Budget(usize);

impl Budget {
    pub fn charge(&mut self, len: usize) -> io::Result<()> {
        if !(1..=FRAME_LIMIT).contains(&len) {
            return Err(io::Error::other("invalid codemode frame length"));
        }

        self.0 = self.0.saturating_add(4 + len);
        if self.0 > TRAFFIC_LIMIT {
            return Err(io::Error::other("codemode IPC traffic limit exceeded"));
        }

        Ok(())
    }

    pub fn read<T: DeserializeOwned>(&mut self, mut reader: impl Read) -> io::Result<T> {
        let mut header = [0; 4];
        reader.read_exact(&mut header)?;
        let len = u32::from_be_bytes(header) as usize;
        self.charge(len)?;
        let mut bytes = vec![0; len];
        reader.read_exact(&mut bytes)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn write(&mut self, mut writer: impl Write, message: &impl Serialize) -> io::Result<()> {
        let bytes = serde_json::to_vec(message)?;
        self.charge(bytes.len())?;
        writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
        writer.write_all(&bytes)?;
        writer.flush()
    }
}
