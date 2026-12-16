//! `If-Match` and `If-None-Match`.

use axum::http::HeaderMap;
use axum::http::header::{HeaderName, IF_MATCH, IF_NONE_MATCH};
use serde::{Deserialize, Serialize};

use crate::object::version_of;

/// What must be true of the stored object for a request to go ahead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    pub if_match: Option<Tags>,
    pub if_none_match: Option<Tags>,
}

/// The value of one of the headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tags {
    /// `*`, which stands for any existing object.
    Any,
    List(Vec<Tag>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tag {
    pub weak: bool,
    /// The tag including its quotes.
    pub value: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Malformed(pub HeaderName);

impl Condition {
    /// A header that can't be understood is an error. Ignoring it could overwrite data
    /// that the client meant to protect.
    pub fn from_headers(headers: &HeaderMap) -> Result<Self, Malformed> {
        Ok(Self {
            if_match: tags(headers, IF_MATCH)?,
            if_none_match: tags(headers, IF_NONE_MATCH)?,
        })
    }

    /// Whether `If-Match` holds, given the ETag of the object if there is one.
    pub fn match_holds(&self, etag: Option<&str>) -> bool {
        match (&self.if_match, etag) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(Tags::Any), Some(_)) => true,
            // Strong comparison: weak tags never match.
            // It doesn't matter with which compression the client has seen the object.
            (Some(Tags::List(tags)), Some(etag)) => tags
                .iter()
                .any(|tag| !tag.weak && version_of(&tag.value) == version_of(etag)),
        }
    }

    /// Whether `If-None-Match` holds, given the ETag of the object if there is one.
    pub fn none_match_holds(&self, etag: Option<&str>) -> bool {
        match (&self.if_none_match, etag) {
            (None, _) | (_, None) => true,
            (Some(Tags::Any), Some(_)) => false,
            (Some(Tags::List(tags)), Some(etag)) => tags.iter().all(|tag| tag.value != etag),
        }
    }

    /// Whether a change can go ahead. Unlike for reading, the compression makes no difference.
    pub fn holds(&self, etag: Option<&str>) -> bool {
        let is_same = |tags: &[Tag], etag: &str| {
            tags.iter()
                .any(|tag| version_of(&tag.value) == version_of(etag))
        };
        self.match_holds(etag)
            && match (&self.if_none_match, etag) {
                (Some(Tags::List(tags)), Some(etag)) => !is_same(tags, etag),
                _ => self.none_match_holds(etag),
            }
    }
}

fn tags(headers: &HeaderMap, name: HeaderName) -> Result<Option<Tags>, Malformed> {
    let mut list = Vec::new();
    let mut lines = headers.get_all(&name).iter().peekable();
    if lines.peek().is_none() {
        return Ok(None);
    }
    for line in lines {
        let parsed = line.to_str().ok().and_then(|line| match line.trim() {
            "*" => Some(Tags::Any),
            line => parse_list(line).map(Tags::List),
        });
        match parsed {
            Some(Tags::Any) => return Ok(Some(Tags::Any)),
            Some(Tags::List(tags)) => list.extend(tags),
            None => return Err(Malformed(name)),
        }
    }
    Ok(Some(Tags::List(list)))
}

/// Parses `"a", W/"b"`. Tags may contain commas, so this can't just split on them.
fn parse_list(mut rest: &str) -> Option<Vec<Tag>> {
    let mut tags = Vec::new();
    loop {
        let (weak, quoted) = match rest.strip_prefix("W/") {
            Some(quoted) => (true, quoted),
            None => (false, rest),
        };
        let length = quoted.strip_prefix('"')?.find('"')? + 2;
        tags.push(Tag {
            weak,
            value: quoted[..length].to_owned(),
        });
        rest = quoted[length..].trim_start();
        if rest.is_empty() {
            return Some(tags);
        }
        rest = rest.strip_prefix(',')?.trim_start();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn if_match(values: &[&str]) -> Result<Condition, Malformed> {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(IF_MATCH, value.parse().unwrap());
        }
        Condition::from_headers(&headers)
    }

    #[test]
    fn no_headers_always_hold() {
        let condition = if_match(&[]).unwrap();
        assert!(condition.holds(None));
        assert!(condition.holds(Some("\"a\"")));
    }

    #[test]
    fn tags_may_contain_commas() {
        let condition = if_match(&[r#""a,b" , "c""#]).unwrap();
        assert!(condition.holds(Some(r#""a,b""#)));
        assert!(condition.holds(Some(r#""c""#)));
        assert!(!condition.holds(Some(r#""a""#)));
    }

    #[test]
    fn repeated_headers_are_one_list() {
        let condition = if_match(&[r#""a""#, r#""b""#]).unwrap();
        assert!(condition.holds(Some(r#""a""#)));
        assert!(condition.holds(Some(r#""b""#)));
    }

    #[test]
    fn writes_ignore_the_compression() {
        let condition = if_match(&[r#""a-gzip""#]).unwrap();
        assert!(condition.holds(Some(r#""a""#)));
        assert!(!condition.holds(Some(r#""b""#)));
        let mut headers = HeaderMap::new();
        headers.insert(IF_NONE_MATCH, r#""a-br""#.parse().unwrap());
        let condition = Condition::from_headers(&headers).unwrap();
        assert!(!condition.holds(Some(r#""a""#)));
        // But a cache that has it as Brotli may need it without.
        assert!(condition.none_match_holds(Some(r#""a""#)));
    }

    #[test]
    fn if_match_needs_an_object() {
        assert!(!if_match(&["*"]).unwrap().holds(None));
        assert!(!if_match(&[r#""a""#]).unwrap().holds(None));
    }

    #[test]
    fn malformed_headers_are_refused() {
        for value in [
            "",
            "a",
            "\"a",
            "\"a\" \"b\"",
            "\"a\",",
            "w/\"a\"",
            "*, \"a\"",
        ] {
            assert_eq!(if_match(&[value]), Err(Malformed(IF_MATCH)), "{value}");
        }
    }
}
