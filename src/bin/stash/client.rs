//! Requests to the server.

use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

use anyhow::Context;
use flate2::read::MultiGzDecoder;
use reqwest::blocking::{RequestBuilder, Response};
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, HeaderMap, LINK};
use reqwest::redirect::Policy;
use reqwest::{Method, StatusCode, Url};

/// A server that can't be reached should be noticed, also while waiting for a change.
const PATIENCE: Duration = Duration::from_secs(20);

pub struct Client(reqwest::blocking::Client);

/// An answer that isn't what was asked for.
#[derive(Debug, thiserror::Error)]
#[error("{url}: {status}{}", explain(.reason))]
pub struct Refused {
    pub url: Url,
    pub status: StatusCode,
    reason: String,
}

fn explain(reason: &str) -> String {
    match reason.trim() {
        "" => String::new(),
        reason => format!(": {reason}"),
    }
}

impl Client {
    pub fn new() -> anyhow::Result<Self> {
        let client = reqwest::blocking::Client::builder()
            // There is no limit for a request as a whole, because objects can be large.
            .timeout(None)
            .connect_timeout(PATIENCE)
            .tcp_keepalive(PATIENCE)
            .redirect(Policy::none())
            .build()?;
        Ok(Self(client))
    }

    pub fn request(&self, method: Method, url: &Url) -> RequestBuilder {
        self.0.request(method, url.clone())
    }

    /// Asks for something that `content` can read.
    pub fn get(&self, url: &Url) -> RequestBuilder {
        self.request(Method::GET, url)
            .header(ACCEPT_ENCODING, "gzip")
    }

    /// Returns an object without compression.
    pub fn read(&self, url: &Url) -> anyhow::Result<Box<dyn Read>> {
        Ok(content(send(self.get(url), url)?))
    }

    /// Returns the names and paths in a collection, page by page.
    pub fn list(
        &self,
        mut url: Url,
    ) -> impl Iterator<Item = anyhow::Result<BTreeMap<String, String>>> {
        url.set_query(Some("list&limit=10000"));
        let mut next = Some(url);
        std::iter::from_fn(move || {
            let url = next.take()?;
            let page = send(self.get(&url), &url).and_then(|response| {
                next = link(response.headers(), &url, "next");
                serde_json::from_reader(content(response))
                    .with_context(|| format!("{url} isn't a listing from stashdb"))
            });
            Some(page)
        })
    }
}

/// Sends a request. Anything but success is an error.
pub fn send(request: RequestBuilder, url: &Url) -> anyhow::Result<Response> {
    let response = request.send()?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let mut reason = String::new();
    // Just to explain the error, so it doesn't matter if this fails.
    let _ = content(response).take(1000).read_to_string(&mut reason);
    // Most answers only repeat the status.
    if Some(reason.trim()) == status.canonical_reason() {
        reason.clear();
    }
    let url = url.clone();
    Err(Refused {
        url,
        status,
        reason,
    }
    .into())
}

/// The body of a response, without compression.
pub fn content(response: Response) -> Box<dyn Read> {
    let encoding = response.headers().get(CONTENT_ENCODING);
    if encoding.is_some_and(|encoding| encoding.as_bytes().eq_ignore_ascii_case(b"gzip")) {
        Box::new(MultiGzDecoder::new(response))
    } else {
        Box::new(response)
    }
}

/// The target of the `Link` header with this `rel`.
pub fn link(headers: &HeaderMap, base: &Url, rel: &str) -> Option<Url> {
    let lines = headers.get_all(LINK).iter();
    lines
        .filter_map(|line| line.to_str().ok())
        .find_map(|line| {
            let mut rest = line;
            // Targets may contain commas, so this can't just split on them.
            while let Some((_, link)) = rest.split_once('<') {
                let (target, after) = link.split_once('>')?;
                let (parameters, others) = after.split_once(',').unwrap_or((after, ""));
                let is_wanted = parameters.split(';').any(|parameter| {
                    let value = parameter.trim().strip_prefix("rel=");
                    value.is_some_and(|value| value.trim_matches('"') == rel)
                });
                if is_wanted {
                    return base.join(target).ok();
                }
                rest = others;
            }
            None
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_may_contain_commas_and_share_a_line() {
        let base = Url::parse("http://host/c/").unwrap();
        let mut headers = HeaderMap::new();
        let line = r#"</c/a,b>; rel=canonical, </c/?lastRevision=2>; rel="next""#;
        headers.append(LINK, line.parse().unwrap());
        headers.append(LINK, "</c/>; rel=first".parse().unwrap());
        let link = |rel| link(&headers, &base, rel).map(String::from);
        assert_eq!(link("canonical").unwrap(), "http://host/c/a,b");
        assert_eq!(link("next").unwrap(), "http://host/c/?lastRevision=2");
        assert_eq!(link("first").unwrap(), "http://host/c/");
        assert_eq!(link("monitor"), None);
    }
}
