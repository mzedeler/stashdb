use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// Everything that is stored about an object apart from its body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metadata {
    pub headers: StoredHeaders,
    /// Including the quotes.
    pub etag: String,
    modified_millis: u64,
    pub body: Body,
}

/// The request headers that are returned with the object, byte for byte.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredHeaders {
    pub content_type: Option<Vec<u8>>,
    pub content_encoding: Option<Vec<u8>>,
}

/// How the body is stored. A way to split large bodies can be added here later without
/// touching the objects that already exist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Body {
    /// In one piece.
    Whole { length: u64 },
}

impl Metadata {
    pub fn new(headers: StoredHeaders, body: &[u8], modified: SystemTime) -> Self {
        let mut metadata = Self {
            etag: etag(&headers, body),
            headers,
            modified_millis: 0,
            body: Body::Whole {
                length: body.len() as u64,
            },
        };
        metadata.set_modified(modified);
        metadata
    }

    pub fn set_modified(&mut self, modified: SystemTime) {
        self.modified_millis = modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
    }

    pub fn modified(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(self.modified_millis)
    }

    pub fn length(&self) -> u64 {
        match self.body {
            Body::Whole { length } => length,
        }
    }
}

/// Covers the headers as well as the body, because a strong ETag must change whenever
/// anything about the response does.
fn etag(headers: &StoredHeaders, body: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    for header in [&headers.content_type, &headers.content_encoding] {
        // Lengths keep the fields apart, and tell a missing header from an empty one.
        match header {
            None => hasher.update(&[0]),
            Some(value) => hasher
                .update(&[1])
                .update(&(value.len() as u64).to_le_bytes())
                .update(value),
        };
    }
    hasher.update(body);
    format!("\"{}\"", hasher.finalize().to_hex())
}
