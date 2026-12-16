//! Checksums that clients send and ask for (RFC 9530).

use std::io::{self, Read};

use axum::http::{HeaderMap, HeaderName};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use sha2::{Digest, Sha256, Sha512};

/// Of what was sent.
const CONTENT: HeaderName = HeaderName::from_static("content-digest");
/// Of the object. The same for us, as we don't send or accept parts of objects.
const REPRESENTATION: HeaderName = HeaderName::from_static("repr-digest");

const WANT_CONTENT: HeaderName = HeaderName::from_static("want-content-digest");
const WANT_REPRESENTATION: HeaderName = HeaderName::from_static("want-repr-digest");

/// In order of preference.
const ALGORITHMS: [Algorithm; 2] = [Algorithm::Sha256, Algorithm::Sha512];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algorithm {
    Sha256,
    Sha512,
}

impl Algorithm {
    fn name(self) -> &'static str {
        match self {
            Algorithm::Sha256 => "sha-256",
            Algorithm::Sha512 => "sha-512",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        ALGORITHMS
            .into_iter()
            .find(|algorithm| algorithm.name() == name)
    }

    /// Returns the checksum of everything that can be read.
    fn digest(self, mut data: impl Read) -> io::Result<Vec<u8>> {
        Ok(match self {
            Algorithm::Sha256 => {
                let mut hasher = Sha256::new();
                copy(&mut data, |piece| hasher.update(piece))?;
                hasher.finalize().to_vec()
            }
            Algorithm::Sha512 => {
                let mut hasher = Sha512::new();
                copy(&mut data, |piece| hasher.update(piece))?;
                hasher.finalize().to_vec()
            }
        })
    }
}

fn copy(data: &mut impl Read, mut consume: impl FnMut(&[u8])) -> io::Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match data.read(&mut buffer)? {
            0 => return Ok(()),
            size => consume(&buffer[..size]),
        }
    }
}

/// The checksums that came with an upload.
#[derive(Debug, PartialEq, Eq)]
pub struct Expected(Vec<(Algorithm, Vec<u8>)>);

#[derive(Debug, PartialEq, Eq)]
pub enum Problem {
    Malformed(HeaderName),
    /// The client wants a check that we can't do. It should know that.
    Unsupported(HeaderName),
}

impl Expected {
    pub fn from_headers(headers: &HeaderMap) -> Result<Self, Problem> {
        let mut expected = Vec::new();
        for name in [CONTENT, REPRESENTATION] {
            if !headers.contains_key(&name) {
                continue;
            }
            let members = members(headers, &name).ok_or(Problem::Malformed(name.clone()))?;
            let before = expected.len();
            for (key, value) in members {
                let Some(algorithm) = Algorithm::from_name(&key) else {
                    continue;
                };
                let digest = value
                    .strip_prefix(':')
                    .and_then(|value| value.strip_suffix(':'))
                    .and_then(|value| BASE64_STANDARD.decode(value).ok())
                    .ok_or(Problem::Malformed(name.clone()))?;
                expected.push((algorithm, digest));
            }
            if expected.len() == before {
                return Err(Problem::Unsupported(name));
            }
        }
        Ok(Self(expected))
    }

    pub fn matches(&self, body: &[u8]) -> bool {
        self.0.iter().all(|(algorithm, expected)| {
            algorithm
                .digest(body)
                .is_ok_and(|digest| digest == *expected)
        })
    }
}

/// The checksums that a client wants with the response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Wanted(Vec<(HeaderName, Algorithm)>);

impl Wanted {
    /// A wish that makes no sense, or that we can't fulfil, is left out.
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let mut wanted = Vec::new();
        for (wish, answer) in [
            (WANT_CONTENT, CONTENT),
            (WANT_REPRESENTATION, REPRESENTATION),
        ] {
            let mut best = None;
            for (key, value) in members(headers, &wish).unwrap_or_default() {
                let algorithm = Algorithm::from_name(&key);
                let preference = value.parse::<u8>().ok().filter(|p| (1..=10).contains(p));
                let (Some(algorithm), Some(preference)) = (algorithm, preference) else {
                    continue;
                };
                if best.is_none_or(|(_, highest)| preference > highest) {
                    best = Some((algorithm, preference));
                }
            }
            wanted.extend(best.map(|(algorithm, _)| (answer, algorithm)));
        }
        Self(wanted)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the headers for something that can be read more than once.
    pub fn answer<R: Read>(
        &self,
        read: impl Fn() -> io::Result<R>,
    ) -> io::Result<Vec<(HeaderName, String)>> {
        let answer = self.0.iter().map(|(name, algorithm)| {
            let digest = BASE64_STANDARD.encode(algorithm.digest(read()?)?);
            Ok((name.clone(), format!("{}=:{digest}:", algorithm.name())))
        });
        answer.collect()
    }
}

/// Splits `a=1, b=:eA==:` into keys and values. Parameters are left out.
fn members(headers: &HeaderMap, name: &HeaderName) -> Option<Vec<(String, String)>> {
    let mut members = Vec::new();
    for line in headers.get_all(name) {
        for member in line.to_str().ok()?.split(',') {
            let (key, value) = member.split_once('=')?;
            let value = value.split(';').next().unwrap_or_default();
            members.push((key.trim().to_owned(), value.trim().to_owned()));
        }
    }
    Some(members)
}

#[cfg(test)]
mod tests {
    use super::*;

    // From `printf hello | openssl dgst -sha256 -binary | base64`, and with -sha512.
    const SHA256: &str = "sha-256=:LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=:";
    const SHA512: &str = "sha-512=:m3HSJL1i83hdltRq0+o9czGb+8KJDKra4t/3JRlnPKcjI8PZm6XBHXx6zG4UuMXaDEZjR1wuXDre9G9zvN7AQw==:";

    fn check(value: &str) -> Result<bool, Problem> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT, value.parse().unwrap());
        Ok(Expected::from_headers(&headers)?.matches(b"hello"))
    }

    #[test]
    fn all_known_checksums_have_to_match() {
        let wrong = SHA256.replace("LPJ", "LPK");
        assert_eq!(check(SHA256), Ok(true));
        assert_eq!(check(SHA512), Ok(true));
        assert_eq!(check(&wrong), Ok(false));
        assert_eq!(check(&format!("{SHA512}, {SHA256}")), Ok(true));
        assert_eq!(check(&format!("{SHA512}, {wrong}")), Ok(false));
        assert_eq!(check(&format!("md5=:AAAA:, {SHA256};a=1")), Ok(true));
        assert_eq!(check("sha-256=:LPI=:"), Ok(false));
    }

    #[test]
    fn checksums_that_cant_be_checked_are_refused() {
        assert_eq!(check("md5=:AAAA:"), Err(Problem::Unsupported(CONTENT)));
        for value in ["", "x", "sha-256=LPJN", "sha-256=:?:", "sha-256"] {
            assert_eq!(check(value), Err(Problem::Malformed(CONTENT)), "{value}");
        }
    }

    #[test]
    fn the_preferred_algorithm_is_used() {
        let wanted = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(WANT_REPRESENTATION, value.parse().unwrap());
            let mut wanted = Wanted::from_headers(&headers).0;
            wanted.pop().map(|(name, algorithm)| {
                assert_eq!(name, REPRESENTATION);
                algorithm
            })
        };
        assert_eq!(wanted("sha-256=1"), Some(Algorithm::Sha256));
        assert_eq!(wanted("sha-256=1, sha-512=3"), Some(Algorithm::Sha512));
        assert_eq!(wanted("md5=9, sha-512=3"), Some(Algorithm::Sha512));
        assert_eq!(wanted("sha-256=0"), None);
        assert_eq!(wanted("sha-256=11"), None);
        assert_eq!(wanted("nonsense"), None);
    }
}
