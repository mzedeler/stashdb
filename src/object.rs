use std::time::{Duration, SystemTime};

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::coding::{self, Coding, Invalid};
use crate::condition::Version;
use crate::store::to_millis;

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

/// How the body is stored. A way to split large bodies can be added here later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Body {
    /// Can differ from what was uploaded, because bodies are compressed.
    pub coding: Coding,
    pub length: u64,
    /// The length without compression, unless we don't know the coding.
    pub plain_length: Option<u64>,
}

impl Metadata {
    /// For a body that is stored as it was uploaded.
    pub fn new(headers: StoredHeaders, body: &[u8], modified: SystemTime) -> Self {
        let coding = Coding::from_header(headers.content_encoding.as_deref());
        let length = body.len() as u64;
        let mut metadata = Self {
            etag: etag(&headers, body),
            headers,
            modified_millis: 0,
            body: Body {
                coding,
                length,
                plain_length: (coding == Coding::Plain).then_some(length),
            },
        };
        metadata.set_modified(modified);
        metadata
    }

    /// Checks an uploaded body, and compresses it if that is worthwhile. Returns what to store.
    /// The limit is for the length without compression.
    pub fn prepare(
        headers: StoredHeaders,
        body: Bytes,
        modified: SystemTime,
        limit: u64,
    ) -> Result<(Self, Bytes), Invalid> {
        let mut metadata = Self::new(headers, &body, modified);
        match metadata.body.coding {
            Coding::Other => Ok((metadata, body)),
            Coding::Plain => {
                // Compression into memory can't fail. If it did, the body is still good.
                let Ok(Some(compressed)) = coding::compress(&body) else {
                    return Ok((metadata, body));
                };
                metadata.body.coding = Coding::Gzip;
                metadata.body.length = compressed.len() as u64;
                Ok((metadata, compressed))
            }
            coding => {
                metadata.body.plain_length = Some(coding::plain_length(&body, coding, limit)?);
                Ok((metadata, body))
            }
        }
    }

    /// How the client compressed the body.
    pub fn uploaded_coding(&self) -> Coding {
        Coding::from_header(self.headers.content_encoding.as_deref())
    }

    /// The same object with another compression is another sequence of bytes, so it needs an
    /// ETag of its own.
    pub fn etag_with(&self, coding: Coding) -> String {
        if coding == self.uploaded_coding() {
            return self.etag.clone();
        }
        let tag = self.etag.trim_end_matches('"');
        format!("{tag}-{}\"", coding.name())
    }

    pub fn set_modified(&mut self, modified: SystemTime) {
        self.modified_millis = to_millis(modified);
    }

    pub fn modified(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(self.modified_millis)
    }

    /// Makes sure that a newer version of an object never seems older, not even if the server
    /// that leads now has a clock that is behind.
    pub fn follow(&mut self, previous: &Metadata) {
        self.modified_millis = self.modified_millis.max(previous.modified_millis);
    }

    /// In milliseconds, like all times in the store.
    pub fn modified_millis(&self) -> u64 {
        self.modified_millis
    }

    /// What conditions look at.
    pub fn version(&self) -> Version<'_> {
        Version {
            etag: &self.etag,
            modified: self.modified_millis / 1000,
        }
    }

    /// The length with a compression, if it is known without trying.
    pub fn length_with(&self, coding: Coding) -> Option<u64> {
        if coding == self.body.coding {
            Some(self.body.length)
        } else if coding == Coding::Plain {
            self.body.plain_length
        } else {
            None
        }
    }
}

/// The ETag of an object, given that of any of its compressed versions.
pub fn version_of(etag: &str) -> &str {
    // What comes before the first dash is a hash, which has none.
    etag.split_once('-')
        .map_or(etag.trim_end_matches('"'), |(version, _)| version)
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
