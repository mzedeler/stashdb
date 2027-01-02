//! Starts one server, or several that form a cluster, and sends requests to them.

use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use futures_util::future::join_all;
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use tempfile::TempDir;
use tokio::time::sleep;
use uuid::Uuid;

use crate::server::Server;

pub const PATIENCE: Duration = Duration::from_secs(20);

/// The server that a request is sent to. In a cluster it makes a difference whether it leads.
#[derive(Clone, Copy)]
pub enum Through {
    Leader,
    Follower,
}

pub struct Servers {
    processes: Vec<Server>,
    client: Client,
    leader: String,
    /// The leader again if there is no other.
    follower: String,
    _directory: TempDir,
}

impl Servers {
    pub async fn start(count: usize) -> Arc<Self> {
        let directory = directory();
        let addresses = free_addresses(count);
        let cluster: Vec<_> = (1..)
            .zip(&addresses)
            .map(|(number, address)| format!("{number}={address}"))
            .collect();
        let mut processes = Vec::new();
        for number in 1..=count {
            let options = match count {
                1 => Vec::new(),
                _ => [
                    "--cluster",
                    &cluster.join(","),
                    "--server",
                    &number.to_string(),
                ]
                .map(str::to_owned)
                .to_vec(),
            };
            let data = directory.path().join(number.to_string());
            let server = Server::start(&data, &options, &[]).await;
            processes.push(server.expect("the server didn't start"));
        }
        let client = Client::builder().no_proxy().build().unwrap();
        let leader = match count {
            1 => 1,
            _ => leader(&client, &addresses).await,
        };
        Arc::new(Self {
            leader: processes[leader - 1].url.clone(),
            follower: processes[leader % count].url.clone(),
            processes,
            client,
            _directory: directory,
        })
    }

    /// Ends the servers before their data is deleted.
    pub async fn stop(self: Arc<Self>) {
        let servers = Arc::into_inner(self).expect("there are still requests");
        for server in servers.processes {
            server.kill().await;
        }
    }

    /// A path in a collection that hasn't been used before.
    pub fn new_path(&self, collection: &str) -> String {
        format!("{collection}{}", Uuid::new_v4())
    }

    /// The path can also be a link that the servers have sent.
    pub fn request_through(&self, through: Through, method: Method, path: &str) -> RequestBuilder {
        let server = match through {
            Through::Leader => &self.leader,
            Through::Follower => &self.follower,
        };
        let request = self.client.request(method, format!("{server}{path}"));
        // Most clients accept it.
        request.header("Accept-Encoding", "gzip")
    }

    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.request_through(Through::Leader, method, path)
    }

    pub fn put(&self, path: &str, body: Bytes) -> RequestBuilder {
        let request = self.request(Method::PUT, path).body(body);
        request.header("Content-Type", "application/json")
    }

    /// Refused if the object exists.
    pub fn put_new(&self, through: Through, path: &str, body: Bytes) -> RequestBuilder {
        let request = self.request_through(through, Method::PUT, path).body(body);
        request
            .header("Content-Type", "application/json")
            .header("If-None-Match", "*")
    }

    /// Stores new objects, many at the same time. Returns their paths.
    pub async fn fill(&self, collection: &str, count: usize, size: usize) -> Vec<String> {
        let paths: Vec<_> = (0..count).map(|_| self.new_path(collection)).collect();
        for some in paths.chunks(64) {
            let put = |path| finish(self.put(path, document(size)), StatusCode::CREATED);
            join_all(some.iter().map(|path| put(path))).await;
        }
        paths
    }
}

/// Sends a request and reads the whole answer, which has to be the expected one.
pub async fn finish(request: RequestBuilder, expected: StatusCode) -> Response {
    let mut response = request.send().await.expect("no response");
    assert_eq!(response.status(), expected, "{}", response.url());
    while response
        .chunk()
        .await
        .expect("no complete response")
        .is_some()
    {}
    response
}

/// JSON of a certain size. It compresses about as well as real data, and is different each time.
pub fn document(size: usize) -> Bytes {
    const WORDS: [&str; 16] = [
        "milk ",
        "bread ",
        "the ",
        "a ",
        "buy ",
        "call ",
        "home ",
        "and ",
        "then ",
        "some ",
        "of ",
        "tomorrow ",
        "never ",
        "green ",
        "on ",
        "table ",
    ];
    let mut text = format!(
        r#"{{"id":"{}","user":"{}","type":"note","text":""#,
        Uuid::new_v4(),
        Uuid::new_v4()
    );
    const END: &str = "\"}";
    while text.len() < size {
        let random: u64 = rand::random();
        for shift in (0..64).step_by(4) {
            text.push_str(WORDS[(random >> shift) as usize % 16]);
        }
    }
    text.truncate(size - END.len());
    text.push_str(END);
    text.into()
}

/// A new directory for data.
pub fn directory() -> TempDir {
    // Not in `/tmp`, which is in memory on some systems.
    let parent = std::env::var_os("STASHDB_BENCH_DIR");
    let parent = parent.unwrap_or_else(|| env!("CARGO_TARGET_TMPDIR").into());
    TempDir::new_in(parent).expect("can't create a directory")
}

/// Addresses that the servers can tell each other before they use them.
pub fn free_addresses(count: usize) -> Vec<String> {
    // All at once, so that they are different.
    let listeners: Vec<_> = (0..count)
        .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let address = |listener: &TcpListener| listener.local_addr().unwrap().to_string();
    listeners.iter().map(address).collect()
}

/// Waits until all servers agree on a leader.
async fn leader(client: &Client, addresses: &[String]) -> usize {
    let start = Instant::now();
    loop {
        let opinions = join_all(addresses.iter().map(async |address| {
            let response = client.get(format!("http://{address}/status")).send().await;
            let status = response.ok()?.bytes().await.ok()?;
            let status: serde_json::Value = serde_json::from_slice(&status).ok()?;
            status["leader"].as_u64()
        }))
        .await;
        if let Some(leader) = opinions[0]
            && opinions.iter().all(|opinion| *opinion == Some(leader))
        {
            return leader as usize;
        }
        assert!(start.elapsed() < PATIENCE, "no leader: {opinions:?}");
        sleep(Duration::from_millis(20)).await;
    }
}
