//! `If-Match`, `If-None-Match`, `If-Unmodified-Since` and `If-Modified-Since`.

use axum::http::HeaderMap;
use axum::http::header::{
    HeaderName, IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_UNMODIFIED_SINCE,
};
use serde::{Deserialize, Serialize};

use crate::object::version_of;
use crate::store::to_millis;

/// What must be true of the stored object for a request to go ahead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    pub if_match: Option<Tags>,
    pub if_none_match: Option<Tags>,
    /// In seconds since 1970, because the headers have no fractions.
    pub if_unmodified_since: Option<u64>,
    /// Only for reading.
    pub if_modified_since: Option<u64>,
}

/// What conditions look at.
#[derive(Debug, Clone, Copy)]
pub struct Version<'a> {
    pub etag: &'a str,
    /// In whole seconds since 1970, which is what clients are told.
    pub modified: u64,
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
            if_unmodified_since: date(headers, IF_UNMODIFIED_SINCE)?,
            // Ignoring this one does no harm: the client gets the whole object. HTTP demands it.
            if_modified_since: date(headers, IF_MODIFIED_SINCE).unwrap_or_default(),
        })
    }

    /// Whether `If-Match` holds, given the object if there is one. Without `If-Match`,
    /// `If-Unmodified-Since` counts.
    pub fn match_holds(&self, current: Option<Version>) -> bool {
        match (&self.if_match, current) {
            (None, Some(version)) => self
                .if_unmodified_since
                .is_none_or(|date| version.modified <= date),
            (None, None) => true,
            (Some(_), None) => false,
            (Some(Tags::Any), Some(_)) => true,
            // Strong comparison: weak tags never match.
            // It doesn't matter with which compression the client has seen the object.
            (Some(Tags::List(tags)), Some(version)) => tags
                .iter()
                .any(|tag| !tag.weak && version_of(&tag.value) == version_of(version.etag)),
        }
    }

    /// Whether the client needs an object that it wants to read. Without `If-None-Match`,
    /// `If-Modified-Since` counts.
    pub fn is_news(&self, current: Option<Version>) -> bool {
        match (&self.if_none_match, current) {
            (_, None) => true,
            (None, Some(version)) => self
                .if_modified_since
                .is_none_or(|date| version.modified > date),
            (Some(Tags::Any), Some(_)) => false,
            (Some(Tags::List(tags)), Some(version)) => {
                tags.iter().all(|tag| tag.value != version.etag)
            }
        }
    }

    /// Whether a change can go ahead. Unlike for reading, the compression makes no difference.
    pub fn holds(&self, current: Option<Version>) -> bool {
        self.match_holds(current)
            && match (&self.if_none_match, current) {
                (None, _) | (_, None) => true,
                (Some(Tags::Any), Some(_)) => false,
                (Some(Tags::List(tags)), Some(version)) => tags
                    .iter()
                    .all(|tag| version_of(&tag.value) != version_of(version.etag)),
            }
    }
}

fn date(headers: &HeaderMap, name: HeaderName) -> Result<Option<u64>, Malformed> {
    let mut lines = headers.get_all(&name).iter();
    let Some(line) = lines.next() else {
        return Ok(None);
    };
    let date = line.to_str().ok().filter(|_| lines.next().is_none());
    let date = date.and_then(|date| httpdate::parse_http_date(date.trim()).ok());
    date.map(|date| Some(to_millis(date) / 1000))
        .ok_or(Malformed(name))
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

    fn tag(etag: &str) -> Option<Version<'_>> {
        Some(Version { etag, modified: 0 })
    }

    #[test]
    fn etags_win_over_dates() {
        let header = |name, value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(name, value.parse().unwrap());
            headers
        };
        let version = |modified| {
            Some(Version {
                etag: r#""a""#,
                modified,
            })
        };
        // The three ways to write a date that HTTP allows.
        for date in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            let mut headers = header(IF_UNMODIFIED_SINCE, date);
            let condition = Condition::from_headers(&headers).unwrap();
            assert!(condition.holds(version(784_111_777)), "{date}");
            assert!(!condition.holds(version(784_111_778)), "{date}");
            assert!(condition.holds(None));
            headers.insert(IF_MATCH, r#""a""#.parse().unwrap());
            let condition = Condition::from_headers(&headers).unwrap();
            assert!(condition.holds(version(784_111_778)), "{date}");

            let mut headers = header(IF_MODIFIED_SINCE, date);
            let condition = Condition::from_headers(&headers).unwrap();
            assert!(!condition.is_news(version(784_111_777)), "{date}");
            assert!(condition.is_news(version(784_111_778)), "{date}");
            assert!(condition.holds(version(0)), "it is only for reading");
            headers.insert(IF_NONE_MATCH, r#""b""#.parse().unwrap());
            let condition = Condition::from_headers(&headers).unwrap();
            assert!(condition.is_news(version(784_111_777)), "{date}");
        }
        let result = Condition::from_headers(&header(IF_UNMODIFIED_SINCE, "yesterday"));
        assert_eq!(result, Err(Malformed(IF_UNMODIFIED_SINCE)));
        let result = Condition::from_headers(&header(IF_MODIFIED_SINCE, "yesterday"));
        assert_eq!(result, Ok(Condition::default()));
    }

    #[test]
    fn no_headers_always_hold() {
        let condition = if_match(&[]).unwrap();
        assert!(condition.holds(None));
        assert!(condition.holds(tag("\"a\"")));
    }

    #[test]
    fn tags_may_contain_commas() {
        let condition = if_match(&[r#""a,b" , "c""#]).unwrap();
        assert!(condition.holds(tag(r#""a,b""#)));
        assert!(condition.holds(tag(r#""c""#)));
        assert!(!condition.holds(tag(r#""a""#)));
    }

    #[test]
    fn repeated_headers_are_one_list() {
        let condition = if_match(&[r#""a""#, r#""b""#]).unwrap();
        assert!(condition.holds(tag(r#""a""#)));
        assert!(condition.holds(tag(r#""b""#)));
    }

    #[test]
    fn writes_ignore_the_compression() {
        let condition = if_match(&[r#""a-gzip""#]).unwrap();
        assert!(condition.holds(tag(r#""a""#)));
        assert!(!condition.holds(tag(r#""b""#)));
        let mut headers = HeaderMap::new();
        headers.insert(IF_NONE_MATCH, r#""a-br""#.parse().unwrap());
        let condition = Condition::from_headers(&headers).unwrap();
        assert!(!condition.holds(tag(r#""a""#)));
        // But a cache that has it as Brotli may need it without.
        assert!(condition.is_news(tag(r#""a""#)));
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
