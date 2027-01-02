//! Starts rqlite, which the results are compared with, and sends the same operations to it.
//!
//! The objects are rows of a table. Their positions grow with every change, like revisions do.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::process::{Child, Command};
use tokio::time::sleep;
use uuid::Uuid;

use crate::servers::{PATIENCE, Through, directory, document, free_addresses};

/// The executable, if there is one to compare with.
pub static EXECUTABLE: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    let executable = std::env::var_os("STASHDB_BENCH_RQLITED");
    if executable.is_none() {
        eprintln!("rqlite is left out, because STASHDB_BENCH_RQLITED isn't set");
    }
    executable.map(PathBuf::from)
});

const INSERT: &str = "INSERT INTO objects (id, body) VALUES (?, ?) ON CONFLICT DO NOTHING";

/// What answers contain. If a statement changes nothing, there is no number of rows.
pub const RESULT: &str = r#"{"results":[{"#;
pub const ONE_CHANGED: &str = r#""rows_affected":1}"#;
pub const ROWS: &str = r#""values":[["#;

/// How rqlite makes sure that a read returns the latest data.
#[derive(Clone, Copy)]
pub enum Level {
    /// Asks a majority, like stashdb.
    Linearizable,
    /// Writes the read to the Raft log.
    Strong,
}

pub struct Rqlite {
    processes: Vec<Child>,
    client: Client,
    leader: String,
    /// The leader again if there is no other.
    follower: String,
    _directory: TempDir,
}

impl Rqlite {
    pub async fn start(count: usize) -> Arc<Self> {
        let directory = directory();
        let mut http = free_addresses(2 * count);
        let raft = http.split_off(count);
        let mut processes = Vec::new();
        for (number, (http, address)) in http.iter().zip(&raft).enumerate() {
            let mut command = Command::new(EXECUTABLE.as_ref().unwrap());
            command.args(["-node-id", &number.to_string()]);
            command.args(["-http-addr", http, "-raft-addr", address]);
            if count > 1 {
                command.args(["-bootstrap-expect", &count.to_string()]);
                command.args(["-join", &raft.join(",")]);
            }
            let process = command
                .arg(directory.path().join(number.to_string()))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn();
            processes.push(process.expect("can't run rqlited"));
        }
        let client = Client::builder().no_proxy().build().unwrap();
        let leader = leader(&client, &http).await;
        let rqlite = Self {
            leader: format!("http://{}", http[leader]),
            follower: format!("http://{}", http[(leader + 1) % count]),
            processes,
            client,
            _directory: directory,
        };
        let table = "CREATE TABLE objects \
            (position INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE, body TEXT)";
        finish(rqlite.write(Through::Leader, &json!([table])), "{").await;
        Arc::new(rqlite)
    }

    /// Ends the servers before their data is deleted.
    pub async fn stop(self: Arc<Self>) {
        let rqlite = Arc::into_inner(self).expect("there are still requests");
        for mut process in rqlite.processes {
            process.kill().await.unwrap();
        }
    }

    fn request(&self, through: Through, endpoint: &str, statements: &Value) -> RequestBuilder {
        let server = match through {
            Through::Leader => &self.leader,
            Through::Follower => &self.follower,
        };
        let request = self.client.post(format!("{server}/db/{endpoint}"));
        request
            .header("Content-Type", "application/json")
            .body(statements.to_string())
    }

    fn write(&self, through: Through, statements: &Value) -> RequestBuilder {
        self.request(through, "execute", statements)
    }

    /// Changes nothing if the row exists.
    pub fn insert(&self, through: Through, id: &str, body: &str) -> RequestBuilder {
        self.write(through, &json!([[INSERT, id, body]]))
    }

    /// Moves the row to the end, as stashdb does with objects.
    pub fn replace(&self, id: &str, body: &str) -> RequestBuilder {
        const REPLACE: &str = "REPLACE INTO objects (id, body) VALUES (?, ?)";
        self.write(Through::Leader, &json!([[REPLACE, id, body]]))
    }

    pub fn delete(&self, id: &str) -> RequestBuilder {
        const DELETE: &str = "DELETE FROM objects WHERE id = ?";
        self.write(Through::Leader, &json!([[DELETE, id]]))
    }

    fn query(&self, through: Through, level: Level, statements: &Value) -> RequestBuilder {
        let endpoint = match level {
            Level::Linearizable => "query?level=linearizable",
            Level::Strong => "query?level=strong",
        };
        self.request(through, endpoint, statements)
    }

    pub fn get(&self, id: &str) -> RequestBuilder {
        const GET: &str = "SELECT body FROM objects WHERE id = ?";
        self.query(Through::Leader, Level::Linearizable, &json!([[GET, id]]))
    }

    /// All rows that come after a position, in one answer.
    pub fn after(&self, through: Through, level: Level, position: usize) -> RequestBuilder {
        const AFTER: &str =
            "SELECT position, id, body FROM objects WHERE position > ? ORDER BY position";
        self.query(through, level, &json!([[AFTER, position]]))
    }

    /// Stores new rows, many in one request. Returns their ids. The first one gets position 1.
    pub async fn fill(&self, count: usize, size: usize) -> Vec<String> {
        let ids: Vec<_> = (0..count).map(|_| new_id()).collect();
        for some in ids.chunks(100) {
            let insert = |id| {
                let body = document(size);
                json!([INSERT, id, text(&body)])
            };
            let statements = some.iter().map(insert).collect();
            finish(self.write(Through::Leader, &statements), ONE_CHANGED).await;
        }
        ids
    }
}

pub fn new_id() -> String {
    Uuid::new_v4().to_string()
}

pub fn text(document: &[u8]) -> &str {
    std::str::from_utf8(document).unwrap()
}

/// How the rows begin in an answer.
pub fn first_row(position: usize) -> String {
    format!("{ROWS}{position},")
}

pub struct Answer {
    /// Some hundred bytes.
    pub beginning: String,
    pub size: usize,
}

/// Sends a request and reads the whole answer, which has to contain something near its beginning.
/// rqlite answers with 200 even if a statement has failed.
pub async fn finish(request: RequestBuilder, expected: &str) -> Answer {
    let mut response = request.send().await.expect("no response");
    assert_eq!(response.status(), StatusCode::OK, "{}", response.url());
    let mut beginning = Vec::new();
    let mut size = 0;
    while let Some(chunk) = response.chunk().await.expect("no complete response") {
        size += chunk.len();
        let missing = 300_usize.saturating_sub(beginning.len());
        beginning.extend_from_slice(&chunk[..chunk.len().min(missing)]);
    }
    let beginning = String::from_utf8_lossy(&beginning).into_owned();
    let is_error = beginning.contains(r#""error":"#);
    assert!(!is_error && beginning.contains(expected), "{beginning}");
    Answer { beginning, size }
}

/// Waits until all servers have found each other and agree on a leader.
async fn leader(client: &Client, addresses: &[String]) -> usize {
    let start = Instant::now();
    loop {
        let mut opinions = Vec::new();
        for address in addresses {
            opinions.push(opinion(client, address, addresses.len()).await);
        }
        if let Some(leader) = opinions[0]
            && opinions.iter().all(|opinion| *opinion == Some(leader))
        {
            return leader;
        }
        assert!(start.elapsed() < PATIENCE, "no leader: {opinions:?}");
        sleep(Duration::from_millis(50)).await;
    }
}

/// Which server leads, according to another one that can reach all of them.
async fn opinion(client: &Client, address: &str, count: usize) -> Option<usize> {
    let response = client.get(format!("http://{address}/nodes")).send().await;
    let nodes: Value = serde_json::from_slice(&response.ok()?.bytes().await.ok()?).ok()?;
    let nodes = nodes.as_object()?;
    let reachable = nodes.values().filter(|node| node["reachable"] == true);
    let (leader, _) = nodes.iter().find(|(_, node)| node["leader"] == true)?;
    (reachable.count() == count).then(|| leader.parse().unwrap())
}
