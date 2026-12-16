//! The state of one scenario, and the HTTP client it uses.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::Duration;

use reqwest::header::HeaderMap;
use reqwest::{Client, Method, StatusCode};
use tempfile::TempDir;
use tokio::task::JoinHandle;

use crate::server::{Failure, Server};

/// Request headers, as listed in a scenario.
pub type Headers = Vec<(String, String)>;

#[derive(Debug, Clone)]
pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(name)
            .map(|value| value.to_str().expect("header isn't plain text"))
    }

    /// The target of the `Link` header with the given `rel`.
    pub fn link(&self, rel: &str) -> Option<String> {
        self.headers
            .get_all("link")
            .iter()
            .flat_map(|value| value.to_str().unwrap().split(','))
            .find_map(|link| {
                let (target, parameters) = link.trim().strip_prefix('<')?.split_once('>')?;
                parameters
                    .split(';')
                    .filter_map(|parameter| parameter.trim().strip_prefix("rel="))
                    .any(|value| value.trim_matches('"') == rel)
                    .then(|| target.to_owned())
            })
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

#[derive(Debug, cucumber::World)]
#[world(init = Self::new)]
pub struct World {
    directory: TempDir,
    client: Client,
    options: Vec<String>,
    server: Option<Server>,
    pub failure: Option<Failure>,
    pub exit: Option<ExitStatus>,
    reply: Option<Reply>,
    /// The latest target seen for each `rel`, so that a reader can carry on from its
    /// "next" link after other requests have been made.
    links: HashMap<String, String>,
    pub etag: Option<String>,
    pub long_poll: Option<JoinHandle<Reply>>,
    /// Replies to simultaneous requests, along with the bodies that were sent.
    pub replies: Vec<(String, Reply)>,
}

impl World {
    fn new() -> Self {
        Self {
            directory: TempDir::new().unwrap(),
            client: Client::builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()
                .unwrap(),
            options: Vec::new(),
            server: None,
            failure: None,
            exit: None,
            reply: None,
            links: HashMap::new(),
            etag: None,
            long_poll: None,
            replies: Vec::new(),
        }
    }

    pub fn data_dir(&self) -> PathBuf {
        self.directory.path().join("data")
    }

    pub async fn try_start(&mut self, options: Vec<String>) {
        if let Some(previous) = self.server.take() {
            previous.kill().await;
        }
        self.options = options;
        match Server::start(&self.data_dir(), &self.options).await {
            Ok(server) => self.server = Some(server),
            Err(failure) => self.failure = Some(failure),
        }
    }

    pub async fn start(&mut self, options: Vec<String>) {
        self.try_start(options).await;
        if let Some(failure) = &self.failure {
            panic!("the server didn't start: {}", failure.stderr);
        }
    }

    /// Starts the server again with the same data and options.
    pub async fn start_again(&mut self) {
        self.start(self.options.clone()).await;
    }

    pub fn take_server(&mut self) -> Server {
        self.server.take().expect("the server isn't running")
    }

    /// Prepares a request without sending it, so that it can also run in the background.
    pub fn request(
        &self,
        method: &str,
        path: &str,
        headers: &Headers,
        body: Vec<u8>,
    ) -> impl Future<Output = Reply> + Send + use<> {
        let server = self.server.as_ref().expect("the server isn't running");
        let method: Method = method.parse().unwrap();
        let mut request = self
            .client
            .request(method.clone(), format!("{}{path}", server.url));
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if method == Method::PUT || method == Method::POST {
            request = request.body(body);
        }
        async move {
            let response = request.send().await.expect("no response");
            Reply {
                status: response.status(),
                headers: response.headers().clone(),
                body: response
                    .bytes()
                    .await
                    .expect("incomplete response")
                    .to_vec(),
            }
        }
    }

    /// Sends a request and makes the reply the one that later steps talk about.
    pub async fn send(&mut self, method: &str, path: &str, headers: &Headers, body: Vec<u8>) {
        let reply = self.request(method, path, headers, body).await;
        self.receive(reply);
    }

    pub async fn get(&mut self, path: &str) {
        self.send("GET", path, &Headers::new(), Vec::new()).await;
    }

    pub fn receive(&mut self, reply: Reply) {
        for rel in ["next", "canonical"] {
            if let Some(target) = reply.link(rel) {
                self.links.insert(rel.to_owned(), target);
            }
        }
        self.reply = Some(reply);
    }

    /// Stores an object as part of setting the scene. Doesn't count as the latest reply.
    pub async fn store(&self, path: &str, body: &str) {
        let reply = self
            .request("PUT", path, &Headers::new(), body.into())
            .await;
        assert!(
            reply.status.is_success(),
            "PUT {path} failed with {}: {}",
            reply.status,
            reply.text()
        );
    }

    pub fn reply(&self) -> &Reply {
        self.reply.as_ref().expect("no request has been made yet")
    }

    pub fn last_link(&self, rel: &str) -> String {
        self.links
            .get(rel)
            .unwrap_or_else(|| panic!("no response has had a \"{rel}\" link"))
            .clone()
    }

    /// Reads a feed from the beginning until there are no more changes, leaving the
    /// last reply in place.
    pub async fn read_feed(&mut self, collection: &str) -> Vec<Reply> {
        let mut changes = Vec::new();
        self.get(collection).await;
        loop {
            let reply = self.reply().clone();
            assert!(
                matches!(reply.status.as_u16(), 200 | 204),
                "reading the feed of {collection} failed with {}: {}",
                reply.status,
                reply.text()
            );
            let next = reply.link("next").expect("no \"next\" link in the feed");
            // Only the end of the feed says nothing about any object.
            if reply.link("canonical").is_none() {
                return changes;
            }
            changes.push(reply);
            assert!(changes.len() <= 1000, "the feed of {collection} never ends");
            self.get(&next).await;
        }
    }
}
