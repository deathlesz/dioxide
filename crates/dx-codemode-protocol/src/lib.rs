//! Private protocol. Both peers validate frame boundaries and account for traffic.

use std::io::{self, Read, Write};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

pub const VERSION: u32 = 2;
pub const FRAME_LIMIT: usize = 128 * 1024;
pub const TRAFFIC_LIMIT: usize = 4 * 1024 * 1024;
pub const SOURCE_LIMIT: usize = 64 * 1024;
pub const VALUE_LIMIT: usize = 32 * 1024;
/// Ceiling for the script budget the host hands the worker.
pub const DEADLINE_LIMIT_MS: u64 = 60 * 60 * 1000;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToWorker {
    Start {
        version: u32,
        #[serde(with = "text")]
        code: String,
        /// Remaining host wall budget, so the worker's own timer agrees with it.
        timeout_ms: u64,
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
        /// Structured tool output for the script. Never journaled, never shown
        /// to the model; `null` when the tool produced none.
        #[serde(default)]
        metadata: Option<Value>,
    },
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

#[cfg(test)]
mod tests {
    use super::{Budget, FRAME_LIMIT, TRAFFIC_LIMIT, ToWorker};

    #[test]
    fn frames_reject_bad_length_utf8_and_unknown_fields() {
        let mut budget = Budget::default();
        for input in [
            0_u32.to_be_bytes().to_vec(),
            (128_u32 * 1024 + 1).to_be_bytes().to_vec(),
            b"\x00\x00\x00\x01\xff".to_vec(),
            b"\x00\x00\x00\x02{".to_vec(),
        ] {
            assert!(budget.read::<ToWorker>(&input[..]).is_err());
        }

        let valid = br#"{"type":"start","version":1,"code":"YQ==","timeout_ms":1000}"#;
        let mut frame = (valid.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(valid);
        assert!(budget.read::<ToWorker>(&frame[..]).is_ok());

        for body in [
            br#"{"type":"start","version":1,"code":"YQ==","timeout_ms":1000,"extra":true}"#
                .as_slice(),
            br#"{"type":"start","version":1,"code":"***","timeout_ms":1000}"#.as_slice(),
        ] {
            let mut frame = (body.len() as u32).to_be_bytes().to_vec();
            frame.extend_from_slice(body);
            assert!(budget.read::<ToWorker>(&frame[..]).is_err());
        }
    }

    #[test]
    fn the_traffic_budget_stops_at_the_limit() {
        let mut budget = Budget::default();

        for _ in 0..31 {
            budget
                .charge(FRAME_LIMIT)
                .expect("max frames stay inside the traffic budget");
        }

        // The 31 max frames leave room for one more frame, charged up to the byte.
        budget
            .charge(TRAFFIC_LIMIT - 31 * (FRAME_LIMIT + 4) - 4)
            .expect("exactly at the limit is allowed");

        assert!(budget.charge(1).is_err(), "one byte past the limit fails");
    }
}
