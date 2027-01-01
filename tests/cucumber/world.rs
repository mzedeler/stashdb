//! The state of one scenario, and the HTTP client it uses.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reqwest::header::HeaderMap;
use reqwest::{Client, Method, StatusCode};
use tempfile::TempDir;
use tokio::task::JoinHandle;

use crate::cluster::Cluster;
use crate::command::Running;
use crate::connection::Upload;
use crate::server::{Exit, Server};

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
    pub environment: Vec<(String, String)>,
    server: Option<Server>,
    /// Used instead of `server` in scenarios about several servers.
    pub cluster: Option<Cluster>,
    /// The exit of a server that was told to stop in the background.
    pub stopping: Option<JoinHandle<Exit>>,
    pub failure: Option<Exit>,
    pub exit: Option<Exit>,
    /// A command that runs in the background.
    pub command: Option<Running>,
    /// The address of a server that breaks off its answers.
    pub broken_server: Option<String>,
    reply: Option<Reply>,
    /// The latest target seen for each `rel`, so that a reader can carry on from its
    /// "next" link after other requests have been made.
    links: HashMap<String, String>,
    pub etag: Option<String>,
    /// Other headers to compare with later.
    pub remembered: Headers,
    /// The latest large body that was sent.
    pub sent: Vec<u8>,
    /// The same as it was sent, if it was compressed.
    pub uploaded: Vec<u8>,
    /// An upload that has begun but isn't complete.
    pub upload: Option<Upload>,
    pub long_poll: Option<JoinHandle<Reply>>,
    pub long_poll_started: Option<Instant>,
    /// Replies to simultaneous requests, along with the bodies that were sent.
    pub replies: Vec<(String, Reply)>,
    /// Paths and bodies of writes that the server has confirmed.
    pub acknowledged: Vec<(String, String)>,
    pub readers: Vec<JoinHandle<Reply>>,
}

impl World {
    fn new() -> Self {
        Self {
            directory: TempDir::new().unwrap(),
            client: Client::builder()
                .timeout(Duration::from_secs(90)) // longer than any long-poll
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()
                .unwrap(),
            options: Vec::new(),
            environment: Vec::new(),
            server: None,
            cluster: None,
            stopping: None,
            failure: None,
            exit: None,
            command: None,
            broken_server: None,
            reply: None,
            links: HashMap::new(),
            etag: None,
            remembered: Headers::new(),
            sent: Vec::new(),
            uploaded: Vec::new(),
            upload: None,
            long_poll: None,
            long_poll_started: None,
            replies: Vec::new(),
            acknowledged: Vec::new(),
            readers: Vec::new(),
        }
    }

    pub fn data_dir(&self) -> PathBuf {
        self.directory.path().join("data")
    }

    /// Where commands run, and keep their files.
    pub fn directory(&self) -> &Path {
        self.directory.path()
    }

    pub async fn try_start(&mut self, options: Vec<String>) {
        if let Some(previous) = self.server.take() {
            previous.kill().await;
        }
        self.options = options;
        match Server::start(&self.data_dir(), &self.options, &self.environment).await {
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

    /// Tries to start another server while the first keeps running.
    pub async fn try_start_second(&mut self) {
        let second = Server::start(&self.data_dir(), &self.options, &self.environment).await;
        self.failure = second.err();
    }

    pub fn url(&self) -> &str {
        if let Some(cluster) = &self.cluster {
            return cluster.url();
        }
        &self.server.as_ref().expect("the server isn't running").url
    }

    /// Starts the server again with the same data and options.
    pub async fn start_again(&mut self) {
        self.start(self.options.clone()).await;
    }

    /// Starts the server again where clients have known it.
    pub async fn start_again_at(&mut self, url: &str) {
        let address = url.strip_prefix("http://").unwrap().to_owned();
        let mut options = self.options.clone();
        options.extend(["--listen".to_owned(), address]);
        self.start(options).await;
    }

    /// How the server ended, or why it didn't start.
    pub fn exit(&self) -> &Exit {
        let exit = self.exit.as_ref().or(self.failure.as_ref());
        exit.expect("the server hasn't ended")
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
        let reply = self.try_request(method, path, headers, body);
        async move { reply.await.expect("no complete response") }
    }

    /// Like `request`, for when the server may go away.
    pub fn try_request(
        &self,
        method: &str,
        path: &str,
        headers: &Headers,
        body: Vec<u8>,
    ) -> impl Future<Output = reqwest::Result<Reply>> + Send + use<> {
        let method: Method = method.parse().unwrap();
        let mut request = self
            .client
            .request(method.clone(), format!("{}{path}", self.url()));
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if method == Method::PUT || method == Method::POST {
            request = request.body(body);
        }
        async move {
            let response = request.send().await?;
            Ok(Reply {
                status: response.status(),
                headers: response.headers().clone(),
                body: response.bytes().await?.to_vec(),
            })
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
        for rel in ["first", "next", "canonical", "monitor"] {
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
            assert!(
                changes.len() <= 50_000,
                "the feed of {collection} never ends"
            );
            self.get(&next).await;
        }
    }
}
