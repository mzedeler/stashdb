//! Compression of bodies, and choosing one that the client understands.

use std::io::{self, Cursor, Read};

use axum::http::HeaderMap;
use axum::http::header::ACCEPT_ENCODING;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

/// How a body is compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Coding {
    Plain,
    Gzip,
    Deflate,
    Brotli,
    Zstd,
    /// Something that we can only return as it is, such as two codings on top of each other.
    Other,
}

/// What we can convert to. When a client likes several equally well, the first one counts.
const OFFERED: [Coding; 5] = [
    Coding::Zstd,
    Coding::Brotli,
    Coding::Gzip,
    Coding::Deflate,
    Coding::Plain,
];

/// Levels that compress well without being slow.
const GZIP_LEVEL: u32 = 6;
const BROTLI_LEVEL: u32 = 4;
const BROTLI_WINDOW: u32 = 22;
const ZSTD_LEVEL: i32 = 3;

const BUFFER_SIZE: usize = 64 * 1024;

impl Coding {
    /// Understands a `Content-Encoding`.
    pub fn from_header(value: Option<&[u8]>) -> Self {
        match value.map(str::from_utf8) {
            None => Coding::Plain,
            Some(Ok(name)) => Coding::from_name(name.trim()).unwrap_or(Coding::Other),
            Some(Err(_)) => Coding::Other,
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "identity" => Coding::Plain,
            "gzip" | "x-gzip" => Coding::Gzip,
            "deflate" => Coding::Deflate,
            "br" => Coding::Brotli,
            "zstd" => Coding::Zstd,
            _ => return None,
        })
    }

    /// The name in HTTP headers.
    pub fn name(self) -> &'static str {
        match self {
            Coding::Plain | Coding::Other => "identity",
            Coding::Gzip => "gzip",
            Coding::Deflate => "deflate",
            Coding::Brotli => "br",
            Coding::Zstd => "zstd",
        }
    }
}

/// What a client sent as `Accept-Encoding`: names with how much it likes them, from 0 to 1000.
/// Zero means that it refuses them.
pub struct Accepted(Vec<(String, u16)>);

impl Accepted {
    /// Returns nothing if the client didn't say. Parts that make no sense are left out.
    pub fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let mut lines = headers.get_all(ACCEPT_ENCODING).iter().peekable();
        lines.peek()?;
        let parts = lines
            .filter_map(|line| line.to_str().ok())
            .flat_map(|line| line.split(','))
            .filter_map(|part| {
                let (name, parameters) = part.split_once(';').unwrap_or((part, ""));
                let name = name.trim().to_ascii_lowercase();
                if name.is_empty() {
                    return None;
                }
                let name = match name.as_str() {
                    "x-gzip" => "gzip".to_owned(),
                    _ => name,
                };
                let quality = match parameters.trim() {
                    "" => 1.0,
                    parameter => {
                        let (key, value) = parameter.split_once('=')?;
                        if !key.trim().eq_ignore_ascii_case("q") {
                            return None;
                        }
                        value.trim().parse::<f32>().ok()?
                    }
                };
                (0.0..=1.0)
                    .contains(&quality)
                    .then_some((name, (quality * 1000.0) as u16))
            });
        Some(Self(parts.collect()))
    }

    fn listed(&self, name: &str) -> Option<u16> {
        let (_, quality) = self.0.iter().find(|(other, _)| other == name)?;
        Some(*quality)
    }

    fn quality(&self, name: &str) -> u16 {
        let quality = self.listed(name).or_else(|| self.listed("*"));
        // Uncompressed bodies are fine unless the client says otherwise.
        quality.unwrap_or(if name == Coding::Plain.name() { 1 } else { 0 })
    }

    fn accepts_all(&self, names: &[u8]) -> bool {
        str::from_utf8(names).is_ok_and(|names| {
            names
                .split(',')
                .all(|name| self.quality(&name.trim().to_ascii_lowercase()) > 0)
        })
    }
}

/// Chooses how to return a body that was uploaded with one coding and is stored with another.
/// Returns nothing if the client refuses everything that we can do.
pub fn choose(
    accepted: Option<&Accepted>,
    uploaded: Coding,
    header: Option<&[u8]>,
    stored: Coding,
) -> Option<Coding> {
    // Simple clients don't say what they understand. Whoever uploaded the object probably
    // knows what its readers can handle.
    let Some(accepted) = accepted else {
        return Some(uploaded);
    };
    if stored == Coding::Other {
        return accepted
            .accepts_all(header.unwrap_or_default())
            .then_some(stored);
    }
    if accepted.quality(stored.name()) > 0 {
        return Some(stored);
    }
    let mut best = None;
    for coding in OFFERED {
        let quality = accepted.quality(coding.name());
        if quality > best.map_or(0, |(_, quality)| quality) {
            best = Some((coding, quality));
        }
    }
    best.map(|(coding, _)| coding)
}

/// Compresses an uploaded body, unless that isn't worth it.
pub fn compress(body: &Bytes) -> io::Result<Option<Bytes>> {
    let worthwhile = body.len() - body.len() / 10;
    let mut compressed = Vec::new();
    let mut reader = convert(body.clone(), Coding::Plain, Coding::Gzip)?.take(worthwhile as u64);
    reader.read_to_end(&mut compressed)?;
    Ok((compressed.len() < worthwhile).then(|| compressed.into()))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Invalid {
    /// The body isn't what its `Content-Encoding` says.
    Broken,
    TooLarge,
}

/// Returns how long a compressed body is without compression, which can't be more than `limit`.
pub fn plain_length(body: &Bytes, coding: Coding, limit: u64) -> Result<u64, Invalid> {
    let reader = decode(body.clone(), coding).map_err(|_| Invalid::Broken)?;
    let length = io::copy(&mut reader.take(limit + 1), &mut io::sink());
    match length {
        Ok(length) if length > limit => Err(Invalid::TooLarge),
        Ok(length) => Ok(length),
        Err(_) => Err(Invalid::Broken),
    }
}

type Reader = Box<dyn Read + Send>;

/// Returns a reader that converts a body piece by piece.
pub fn convert(body: Bytes, from: Coding, to: Coding) -> io::Result<Reader> {
    use flate2::Compression;
    let plain = decode(body, from)?;
    Ok(match to {
        Coding::Plain | Coding::Other => plain,
        Coding::Gzip => Box::new(flate2::read::GzEncoder::new(
            plain,
            Compression::new(GZIP_LEVEL),
        )),
        Coding::Deflate => Box::new(flate2::read::ZlibEncoder::new(
            plain,
            Compression::new(GZIP_LEVEL),
        )),
        Coding::Brotli => Box::new(brotli::CompressorReader::new(
            plain,
            BUFFER_SIZE,
            BROTLI_LEVEL,
            BROTLI_WINDOW,
        )),
        Coding::Zstd => Box::new(zstd::stream::read::Encoder::new(plain, ZSTD_LEVEL)?),
    })
}

fn decode(body: Bytes, coding: Coding) -> io::Result<Reader> {
    // "deflate" should have a zlib header, but some programs leave it out.
    let has_zlib_header = matches!(*body, [first, second, ..]
        if first & 0x0f == 8 && u16::from_be_bytes([first, second]).is_multiple_of(31));
    let body = Cursor::new(body);
    Ok(match coding {
        Coding::Plain | Coding::Other => Box::new(body),
        Coding::Gzip => Box::new(flate2::bufread::MultiGzDecoder::new(body)),
        Coding::Deflate if has_zlib_header => Box::new(flate2::bufread::ZlibDecoder::new(body)),
        Coding::Deflate => Box::new(flate2::bufread::DeflateDecoder::new(body)),
        Coding::Brotli => Box::new(brotli::Decompressor::new(body, BUFFER_SIZE)),
        Coding::Zstd => Box::new(zstd::stream::read::Decoder::with_buffer(body)?),
    })
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn accepted(value: &str) -> Accepted {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_str(value).unwrap());
        Accepted::from_headers(&headers).unwrap()
    }

    /// For an object that was uploaded without compression, and is stored as gzip.
    fn choice(value: &str) -> Option<Coding> {
        choose(Some(&accepted(value)), Coding::Plain, None, Coding::Gzip)
    }

    #[test]
    fn the_best_acceptable_coding_is_chosen() {
        for (value, expected) in [
            ("gzip", Some(Coding::Gzip)),
            ("x-gzip", Some(Coding::Gzip)),
            ("GZIP;Q=0.5, br", Some(Coding::Gzip)),
            ("*", Some(Coding::Gzip)),
            ("br;q=1.0, gzip;q=0.001", Some(Coding::Gzip)),
            ("br", Some(Coding::Brotli)),
            ("deflate, br, zstd", Some(Coding::Zstd)),
            ("deflate;q=0.8, zstd;q=0.2", Some(Coding::Deflate)),
            ("gzip;q=0, *", Some(Coding::Zstd)),
            ("identity", Some(Coding::Plain)),
            ("", Some(Coding::Plain)),
            ("compress", Some(Coding::Plain)),
            ("gzip;q=0", Some(Coding::Plain)),
            ("br, identity;q=0", Some(Coding::Brotli)),
            ("identity;q=0.5, br;q=0.1", Some(Coding::Plain)),
            ("*;q=0", None),
            ("compress, *;q=0", None),
            ("identity;q=0", None),
            // Nonsense is left out.
            ("br;q=2, gzip;q=x, deflate;level=3", Some(Coding::Plain)),
            (",, zstd ,", Some(Coding::Zstd)),
        ] {
            assert_eq!(choice(value), expected, "{value}");
        }
    }

    #[test]
    fn unknown_codings_are_returned_or_refused() {
        let choose = |value, header: &str| {
            let accepted = accepted(value);
            choose(
                Some(&accepted),
                Coding::Other,
                Some(header.as_bytes()),
                Coding::Other,
            )
        };
        assert_eq!(choose("compress", "compress"), Some(Coding::Other));
        assert_eq!(choose("gzip, br", "br, gzip"), Some(Coding::Other));
        assert_eq!(choose("gzip", "br, gzip"), None);
        assert_eq!(choose("gzip", "compress"), None);
    }

    fn read(mut reader: Reader) -> Bytes {
        let mut result = Vec::new();
        reader.read_to_end(&mut result).unwrap();
        result.into()
    }

    #[test]
    fn every_coding_converts_to_every_other() {
        let long = "some text ".repeat(100_000);
        for body in ["", "a", &long] {
            let body = Bytes::copy_from_slice(body.as_bytes());
            for from in OFFERED {
                let encoded = read(convert(body.clone(), Coding::Plain, from).unwrap());
                let limit = body.len() as u64;
                assert_eq!(plain_length(&encoded, from, limit), Ok(limit), "{from:?}");
                for to in OFFERED {
                    let converted = read(convert(encoded.clone(), from, to).unwrap());
                    let plain = read(convert(converted, to, Coding::Plain).unwrap());
                    assert!(plain == body, "{from:?} to {to:?}");
                }
            }
        }
    }

    #[test]
    fn deflate_works_without_its_header() {
        let text = Bytes::from("some text ".repeat(100));
        let encoder =
            flate2::read::DeflateEncoder::new(Cursor::new(text.clone()), Default::default());
        let raw = read(Box::new(encoder));
        assert_eq!(read(decode(raw, Coding::Deflate).unwrap()), text);
    }

    #[test]
    fn broken_bodies_are_noticed() {
        let text = Bytes::from("some text ".repeat(1000));
        for coding in [Coding::Gzip, Coding::Deflate, Coding::Brotli, Coding::Zstd] {
            let good = read(convert(text.clone(), Coding::Plain, coding).unwrap());
            let cut = good.slice(..good.len() - 1);
            let result = plain_length(&cut, coding, 1 << 20);
            assert_eq!(result, Err(Invalid::Broken), "{coding:?}, cut off");
            let result = plain_length(&text, coding, 1 << 20);
            assert_eq!(result, Err(Invalid::Broken), "{coding:?}, not compressed");
            let result = plain_length(&good, coding, 9999);
            assert_eq!(result, Err(Invalid::TooLarge), "{coding:?}, too large");
        }
    }

    #[test]
    fn only_worthwhile_compression_is_kept() {
        assert_eq!(compress(&Bytes::from("short")).unwrap(), None);
        let text = Bytes::from("some text ".repeat(1000));
        let compressed = compress(&text).unwrap().unwrap();
        assert!(compressed.len() < 200);
        let noise: Vec<u8> = (0..1000u32)
            .flat_map(|number| *blake3::hash(&number.to_le_bytes()).as_bytes())
            .collect();
        assert_eq!(compress(&noise.into()).unwrap(), None);
    }
}
