//! A received NATS message and its wire form for the browser.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, OnceLock};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

pub type Headers = BTreeMap<String, Vec<String>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    String,
    Json,
    Binary,
}

impl Kind {
    pub fn of(data: &[u8]) -> Kind {
        if std::str::from_utf8(data).is_err() {
            Kind::Binary
        } else if matches!(data.first(), Some(b'{' | b'['))
            && serde_json::from_slice::<serde::de::IgnoredAny>(data).is_ok()
        {
            Kind::Json
        } else {
            Kind::String
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::String => "string",
            Kind::Json => "json",
            Kind::Binary => "binary",
        }
    }
}

/// The wire format sent to the browser. Binary payloads are base64.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NatsMessage {
    pub subject: String,
    pub payload: String,
    pub payload_type: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<Headers>,
    pub timestamp: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reply: String,
    pub size: usize,
    /// Arrival number on the connection; merges the live feed with history.
    #[serde(skip_serializing_if = "is_zero")]
    pub sequence: u64,
    /// Set on messages served from history; the live feed has it on the envelope.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub conn_id: String,
    /// The verdict against the pinned schema; absent when none is pinned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<SchemaVerdict>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// How a message stands against the schema pinned for its subject. Absent
/// means there is no reference, which is not the same as matching one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SchemaVerdict {
    pub valid: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub violations: Vec<String>,
    pub pattern: String,
}

/// A received message as the server keeps it. The wire form is produced on
/// demand, so messages nobody looks at cost no more than this struct.
#[derive(Debug)]
pub struct Record {
    pub subject: Arc<str>,
    pub data: Bytes,
    pub headers: Headers,
    pub reply: Box<str>,
    pub timestamp: i64,
    pub sequence: u64,
    /// Routing hash of the subject, computed once by the receiver.
    pub hash: u32,
    kind: OnceLock<Kind>,
}

static HASHER: LazyLock<ahash::RandomState> = LazyLock::new(ahash::RandomState::new);

pub fn subject_hash(subject: &str) -> u32 {
    HASHER.hash_one(subject) as u32
}

impl Record {
    pub fn new(
        subject: Arc<str>,
        data: Bytes,
        headers: Headers,
        reply: &str,
        sequence: u64,
        timestamp: i64,
    ) -> Self {
        Record {
            hash: subject_hash(&subject),
            subject,
            data,
            headers,
            reply: reply.into(),
            timestamp,
            sequence,
            kind: OnceLock::new(),
        }
    }

    /// Wraps a delivered message. The payload is copied: the client hands
    /// out slices of its read buffer, and one retained message would keep the
    /// whole buffer alive outside the history's budget.
    pub fn from_nats(msg: &async_nats::Message, sequence: u64, now: i64) -> Self {
        Record::new(
            Arc::from(msg.subject.as_str()),
            Bytes::copy_from_slice(&msg.payload),
            headers_of(msg.headers.as_ref()),
            msg.reply.as_deref().unwrap_or(""),
            sequence,
            now,
        )
    }

    pub fn kind(&self) -> Kind {
        *self.kind.get_or_init(|| Kind::of(&self.data))
    }

    /// The payload for the browser: the text itself, or base64 for binary.
    pub fn text(&self) -> String {
        encode_as(&self.data, self.kind())
    }

    /// Estimated memory a record occupies in the history, for its budget.
    pub fn bytes(&self) -> usize {
        let headers: usize = self
            .headers
            .iter()
            .map(|(k, vals)| k.len() + 32 + vals.iter().map(|v| v.len() + 16).sum::<usize>())
            .sum();
        self.subject.len() + self.data.len() + self.reply.len() + 320 + headers
    }

    pub fn wire(&self, conn_id: &str) -> NatsMessage {
        NatsMessage {
            subject: self.subject.to_string(),
            payload: self.text(),
            payload_type: self.kind(),
            headers: (!self.headers.is_empty()).then(|| self.headers.clone()),
            timestamp: self.timestamp,
            reply: self.reply.to_string(),
            size: self.data.len(),
            sequence: self.sequence,
            conn_id: conn_id.to_string(),
            schema: None,
        }
    }
}

fn encode_as(data: &[u8], kind: Kind) -> String {
    match kind {
        Kind::Binary => BASE64.encode(data),
        _ => String::from_utf8_lossy(data).into_owned(),
    }
}

/// Classifies raw bytes into the wire representation.
pub fn encode_payload(data: &[u8]) -> (String, Kind) {
    let kind = Kind::of(data);
    (encode_as(data, kind), kind)
}

/// The inverse of [`encode_payload`], for replaying a recorded message.
pub fn decode_payload(payload: &str, kind: Kind) -> Result<Vec<u8>, base64::DecodeError> {
    match kind {
        Kind::Binary => BASE64.decode(payload),
        _ => Ok(payload.as_bytes().to_vec()),
    }
}

pub fn headers_of(map: Option<&async_nats::HeaderMap>) -> Headers {
    map.map(|m| {
        m.iter()
            .map(|(k, vals)| {
                let vals = vals.iter().map(|v| v.as_str().to_string()).collect();
                (AsRef::<str>::as_ref(k).to_string(), vals)
            })
            .collect()
    })
    .unwrap_or_default()
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
