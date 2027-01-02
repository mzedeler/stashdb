//! Consensus. Every change to the store goes through a replicated log, also when there is
//! only one server. Nothing outside this module knows about openraft.
//!
//! Every server of a cluster has all data. One of them leads, and decides about the order of
//! changes. The others pass changes on to it, and ask it how far they must have come to
//! answer a read.

mod log;
mod membership;
mod network;
mod recovery;
mod service;
#[cfg(test)]
mod simulation;
mod state;
mod tls;
#[cfg(not(test))]
mod transport;
#[cfg(test)]
#[path = "simulation/transport.rs"]
mod transport;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context;
use openraft::alias::LogIdOf;
use openraft::async_runtime::WatchReceiver;
use openraft::errors::{ClientWriteError, RaftError};
use openraft::raft::linearizable_read::Linearizer;
use openraft::{Config, Instant as _, ReadPolicy, SnapshotPolicy};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};
use tokio::task::{JoinSet, spawn_blocking};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use uuid::Uuid;

use self::log::{Log, Size};
use self::network::{CallError, Peers};
pub use self::recovery::forget_other_servers;
use self::service::Service;
use self::state::State;
use self::tls::Identity;
use crate::config::Cluster;
use crate::snapshot;
use crate::store::{Command, Outcome, Store};

openraft::declare_raft_types!(
    /// The types that make up our kind of Raft.
    pub Types: D = Command, R = Outcome, Node = Member
);

type Raft = openraft::Raft<Types, State>;
type LogId = LogIdOf<Types>;

/// The log is cleaned up when it is larger than this. Entries contain whole bodies, so
/// counting entries isn't enough.
const LARGEST_LOG: Size = Size {
    entries: 10_000,
    bytes: 256 * 1024 * 1024,
};

// A server that hasn't heard from the leader for an election timeout tries to take over.
const HEARTBEAT: Duration = Duration::from_millis(250);
const SHORTEST_ELECTION_TIMEOUT: Duration = Duration::from_millis(1000);
const LONGEST_ELECTION_TIMEOUT: Duration = Duration::from_millis(2000);

/// How long requests wait for a leader. Enough for a few elections.
const ELECTING: Duration = Duration::from_secs(10);
/// How long to wait for a majority to store a change.
const STORING: Duration = Duration::from_secs(30);
/// How long to wait for a majority to confirm who leads.
const CONFIRMING: Duration = Duration::from_secs(2);
/// How long a server that stops tries to hand over the leadership.
const HANDING_OVER: Duration = Duration::from_secs(3);
/// How long a single server takes to start at most.
const RECOVERY: Duration = Duration::from_secs(60);

/// Between attempts to do something that has failed.
const PAUSE: Duration = Duration::from_millis(50);

/// What the cluster knows about each server.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Member {
    /// Which log the server had when it was added. A server that has lost its data
    /// has forgotten what it voted for and promised to keep. If it took part as if nothing
    /// had happened, changes could be lost, so it must not pass for the old one.
    instance: Uuid,
    /// Where the other servers reach it. Empty if it has always been alone.
    address: String,
}

impl Member {
    fn recipient(&self, server: u64) -> String {
        format!("{server}/{}", self.instance)
    }
}

/// What a server tells about itself.
#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    server: u64,
    instance: Uuid,
    /// Whether the server has joined a cluster.
    joined: bool,
    servers: BTreeMap<u64, ServerStatus>,
    /// The servers that it was started with.
    configured: Vec<u64>,
    leader: Option<u64>,
    /// Whether this is the leader, and a majority agrees.
    leads: bool,
    term: u64,
    applied: Option<u64>,
    /// The end of the log. If most servers are lost, the one where this is highest has most
    /// data. The term counts first.
    newest: Option<(u64, u64)>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ServerStatus {
    address: String,
    instance: Uuid,
    /// A server that has just been added gets a vote when it has all data.
    votes: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Nothing has been changed, because there is no leader that a majority agrees on.
    #[error("there is no leader")]
    NoLeader,
    /// The change may have been made, or may still be made.
    #[error("the outcome is unknown")]
    Unknown,
}

/// The result of one attempt to change something.
#[derive(Debug, Serialize, Deserialize)]
enum Attempt {
    Done(Outcome),
    /// Nothing happened, so it's safe to try again.
    NotLeading,
    Unknown,
}

/// What a server needs to know before it can answer a read.
#[derive(Debug, Serialize, Deserialize)]
enum ReadPoint {
    /// The store must contain at least these entries.
    At {
        first: LogId,
        committed: Option<LogId>,
    },
    NotLeading,
}

/// This server's part in the cluster.
pub struct Node {
    core: Arc<Core>,
    /// Stopped when this is dropped.
    _tasks: JoinSet<()>,
}

struct Core {
    server: u64,
    instance: Uuid,
    raft: Raft,
    peers: Peers,
    /// Only one change of the servers at a time.
    changing: Mutex<()>,
    /// Why this server can't go on.
    failure: watch::Sender<Option<String>>,
}

impl Node {
    /// Starts taking part in consensus. A single server is up to date when this returns. A
    /// cluster may still have to elect a leader.
    pub async fn start(
        data_dir: &Path,
        store: Arc<Store>,
        cluster: Option<&Cluster>,
    ) -> anyhow::Result<Self> {
        Self::start_with(data_dir, store, cluster, LARGEST_LOG).await
    }

    async fn start_with(
        data_dir: &Path,
        store: Arc<Store>,
        cluster: Option<&Cluster>,
        largest_log: Size,
    ) -> anyhow::Result<Self> {
        let server = cluster.map_or(1, |cluster| cluster.server);
        let addresses = match cluster {
            Some(cluster) => cluster.addresses.clone(),
            None => BTreeMap::from([(server, String::new())]),
        };
        let identity = match cluster {
            Some(Cluster {
                certificates: Some(files),
                ..
            }) => Some(Identity::load(files, Some(&addresses[&server]))?),
            _ => None,
        };
        let listener = match cluster {
            Some(_) => {
                let address = &addresses[&server];
                let listener = transport::listen(address)
                    .await
                    .with_context(|| format!("can't listen on {address} for the cluster"))?;
                Some(tls::Listener::new(listener, identity.clone()))
            }
            None => None,
        };

        let log = spawn_blocking({
            let (data_dir, store) = (data_dir.to_owned(), Arc::clone(&store));
            move || {
                snapshot::remove_leftovers(&data_dir)?;
                let log = Log::open(&data_dir)?;
                check_consistency(&log, &store)?;
                anyhow::Ok(log)
            }
        })
        .await??;

        let config = Config {
            cluster_name: "stashdb".to_owned(),
            heartbeat_interval: HEARTBEAT.as_millis() as u64,
            election_timeout_min: SHORTEST_ELECTION_TIMEOUT.as_millis() as u64,
            election_timeout_max: LONGEST_ELECTION_TIMEOUT.as_millis() as u64,
            enable_pre_vote: Some(true),
            // The log is cleaned up by `clean_up`, which also looks at the number of bytes.
            snapshot_policy: SnapshotPolicy::Never,
            max_in_snapshot_log_to_keep: u64::MAX,
            ..Config::default()
        };
        let peers = Peers::new(addresses, identity);
        let raft = Raft::new(
            server,
            Arc::new(config.validate()?),
            peers.clone(),
            log.clone(),
            State::new(store),
        )
        .await?;
        let core = Arc::new(Core {
            server,
            instance: log.instance(),
            raft,
            peers,
            changing: Mutex::new(()),
            failure: watch::Sender::new(None),
        });
        let mut tasks = JoinSet::new();

        let joined = core.raft.is_initialized().await?;
        if joined {
            core.check_server(cluster.is_some())?;
        }
        if let Some(listener) = listener {
            let router = service::router(Service {
                core: Arc::clone(&core),
                data_dir: data_dir.to_owned(),
                receiving: Mutex::new(()),
            });
            tasks.spawn(async {
                let _ = axum::serve(listener, router).await;
            });
            tasks.spawn(remember_addresses(core.raft.clone(), core.peers.clone()));
            tasks.spawn(Arc::clone(&core).look_after_servers());
        } else {
            if !joined {
                core.initialize(BTreeMap::from([(server, core.member())]))
                    .await?;
            }
            core.raft
                .wait_for_recovery(Some(RECOVERY))
                .await
                .context("the data wasn't ready in time")?;
        }

        tasks.spawn(clean_up(core.raft.clone(), log, largest_log));
        Ok(Self {
            core,
            _tasks: tasks,
        })
    }

    /// Carries out a change. When this returns, the change is permanent, and visible on
    /// every server.
    pub async fn submit(&self, command: Command) -> Result<Outcome, Error> {
        let deadline = Instant::now() + ELECTING;
        loop {
            let leader = self.core.leader(deadline).await?;
            let attempt = if leader == self.core.server {
                self.core.submit_here(command.clone()).await
            } else {
                self.core.submit_to(leader, command.clone()).await
            };
            match attempt {
                Attempt::Done(outcome) => return Ok(outcome),
                Attempt::Unknown => return Err(Error::Unknown),
                Attempt::NotLeading => sleep(PAUSE).await,
            }
        }
    }

    /// Makes sure that reading from the store gives the latest data. Without this, a server
    /// that has lost contact with the others could return old data.
    pub async fn catch_up(&self) -> Result<(), Error> {
        let core = &self.core;
        let deadline = Instant::now() + ELECTING;
        loop {
            let leader = core.leader(deadline).await?;
            let point = if leader == core.server {
                core.read_here().await
            } else {
                core.read_from(leader).await
            };
            match point {
                ReadPoint::At { first, committed } => {
                    let linearizer = Linearizer::<Types>::new(leader, first, committed, None);
                    let patience = deadline.saturating_duration_since(Instant::now());
                    return match linearizer.try_await_ready(&core.raft, Some(patience)).await {
                        Ok(Ok(_)) => Ok(()),
                        _ => Err(Error::NoLeader),
                    };
                }
                ReadPoint::NotLeading => sleep(PAUSE).await,
            }
        }
    }

    /// Waits until something goes so wrong that the server has to be restarted, such as a
    /// full disk.
    pub async fn failure(&self) -> anyhow::Error {
        let mut metrics = self.core.raft.metrics();
        let mut failure = self.core.failure.subscribe();
        loop {
            if let Err(error) = &metrics.borrow_and_update().running_state {
                return error.clone().into();
            }
            if let Some(reason) = failure.borrow_and_update().as_ref() {
                return anyhow::anyhow!("{reason}");
            }
            tokio::select! {
                result = metrics.changed() => if result.is_err() {
                    return anyhow::anyhow!("consensus has stopped");
                },
                _ = failure.changed() => {}
            }
        }
    }

    pub fn is_leading(&self) -> bool {
        self.core.is_leading()
    }

    /// Stops taking part. If this server leads, it lets another one take over first, so that
    /// nobody has to wait for an election.
    pub async fn stop(&self) {
        self.core.hand_over().await;
        // Only fails if it has stopped already.
        let _ = self.core.raft.shutdown().await;
    }
}

impl Core {
    fn member(&self) -> Member {
        Member {
            instance: self.instance,
            address: self.peers.configured(self.server).unwrap_or_default(),
        }
    }

    fn status(&self) -> Status {
        let leads = self.is_leading();
        let voters = self.voters();
        let last = self.raft.data_metrics().borrow_watched().last_log;
        let newest = last.map(|id| (id.committed_leader_id().term, id.index));
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        Status {
            server: self.server,
            instance: self.instance,
            joined: metrics.membership_config.log_id().is_some(),
            servers: metrics
                .membership_config
                .nodes()
                .map(|(server, member)| {
                    let status = ServerStatus {
                        address: member.address.clone(),
                        instance: member.instance,
                        votes: voters.contains(server),
                    };
                    (*server, status)
                })
                .collect(),
            configured: self.peers.configured_servers(),
            leader: metrics.current_leader,
            leads,
            term: metrics.current_term,
            applied: metrics.last_applied.map(|id| id.index),
            newest,
        }
    }

    /// Whether a request is meant for this server.
    fn is_me(&self, recipient: &str) -> bool {
        if recipient == self.member().recipient(self.server) {
            return true;
        }
        tracing::debug!("got a request that was meant for server {recipient}");
        false
    }

    fn fail(&self, reason: &str) {
        self.failure.send_replace(Some(reason.to_owned()));
    }

    async fn initialize(&self, members: BTreeMap<u64, Member>) -> anyhow::Result<()> {
        Ok(self.raft.initialize(members).await?)
    }

    /// The data knows which server it belongs to.
    fn check_server(&self, has_cluster: bool) -> anyhow::Result<()> {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        let mut nodes = metrics.membership_config.nodes();
        if let Some((owner, _)) = nodes.find(|(_, member)| member.instance == self.instance) {
            anyhow::ensure!(
                *owner == self.server,
                "the data belongs to server {owner}, but this is server {}",
                self.server
            );
        }
        anyhow::ensure!(
            has_cluster || metrics.membership_config.nodes().count() == 1,
            "the data belongs to a server of a cluster, so --cluster and --server are needed"
        );
        Ok(())
    }

    /// Waits until there is a leader.
    async fn leader(&self, deadline: Instant) -> Result<u64, Error> {
        if Instant::now() >= deadline {
            return Err(Error::NoLeader);
        }
        let mut metrics = self.raft.metrics();
        let leader = timeout_at(deadline, async {
            loop {
                if let Some(leader) = metrics.borrow_and_update().current_leader {
                    return Some(leader);
                }
                metrics.changed().await.ok()?;
            }
        });
        leader.await.ok().flatten().ok_or(Error::NoLeader)
    }

    /// Whether a majority has answered lately. A leader without one can't store anything, but
    /// doesn't know whether it has been replaced.
    fn has_majority(&self) -> bool {
        if self.voters().len() == 1 {
            return true;
        }
        let metrics = self.raft.metrics();
        let acknowledged = metrics.borrow_watched().last_quorum_acked;
        acknowledged.is_some_and(|time| time.elapsed() < LONGEST_ELECTION_TIMEOUT)
    }

    async fn submit_here(&self, mut command: Command) -> Attempt {
        if !self.has_majority() {
            return Attempt::NotLeading;
        }
        command.set_time(SystemTime::now());
        match timeout(STORING, self.raft.client_write(command)).await {
            Ok(Ok(response)) => Attempt::Done(response.data),
            Ok(Err(RaftError::APIError(ClientWriteError::ForwardToLeader(_)))) => {
                Attempt::NotLeading
            }
            Err(_) | Ok(Err(RaftError::APIError(ClientWriteError::LogEntryDiscarded(_)))) => {
                Attempt::Unknown
            }
            // This server is stopping, or can't go on. The change may be in the log already.
            Ok(Err(error)) => {
                tracing::warn!("a change was interrupted: {error}");
                Attempt::Unknown
            }
        }
    }

    async fn submit_to(&self, leader: u64, command: Command) -> Attempt {
        let Some(member) = self.find(leader) else {
            return Attempt::NotLeading;
        };
        let call = self
            .peers
            .call(leader, &member, "/v2/submit", command, STORING + PAUSE);
        tokio::select! {
            answer = call => match answer {
                Ok(attempt) => attempt,
                Err(CallError::NotSent(_)) => Attempt::NotLeading,
                Err(CallError::NoAnswer(_)) => Attempt::Unknown,
                Err(error @ CallError::Refused(..)) => {
                    tracing::warn!("{error}");
                    Attempt::Unknown
                }
            },
            () = self.replaced(leader) => Attempt::Unknown,
        }
    }

    async fn read_here(&self) -> ReadPoint {
        let confirmation = self.raft.get_read_linearizer(ReadPolicy::ReadIndex);
        match timeout(CONFIRMING, confirmation).await {
            Ok(Ok(linearizer)) => ReadPoint::At {
                first: *linearizer.noop_log_id(),
                committed: linearizer.committed().copied(),
            },
            // Includes a leader that is stopping. Soon there will be another one.
            Err(_) | Ok(Err(_)) => ReadPoint::NotLeading,
        }
    }

    async fn read_from(&self, leader: u64) -> ReadPoint {
        let Some(member) = self.find(leader) else {
            return ReadPoint::NotLeading;
        };
        let call = self
            .peers
            .call(leader, &member, "/v2/read", (), CONFIRMING + PAUSE);
        tokio::select! {
            answer = call => answer.unwrap_or(ReadPoint::NotLeading),
            () = self.replaced(leader) => ReadPoint::NotLeading,
        }
    }

    fn find(&self, server: u64) -> Option<Member> {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        metrics
            .membership_config
            .membership()
            .get_node(&server)
            .cloned()
    }

    /// Waits until another server leads. Then the old leader may never answer.
    async fn replaced(&self, leader: u64) {
        let mut metrics = self.raft.metrics();
        loop {
            let current = metrics.borrow_and_update().current_leader;
            if current.is_some_and(|current| current != leader) {
                // The answer may be on its way.
                return sleep(HEARTBEAT).await;
            }
            if metrics.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    async fn hand_over(&self) {
        let mut metrics = self.raft.metrics();
        let successor = {
            let metrics = metrics.borrow_watched();
            if metrics.current_leader != Some(self.server) {
                return;
            }
            // The one that has the most.
            let voters: Vec<u64> = metrics.membership_config.voter_ids().collect();
            let replication = metrics.replication.iter().flatten();
            replication
                .filter(|(server, _)| **server != self.server && voters.contains(server))
                .max_by_key(|(_, matching)| **matching)
                .map(|(server, _)| *server)
        };
        let Some(successor) = successor else {
            return;
        };
        if self
            .raft
            .trigger()
            .transfer_leader(successor)
            .await
            .is_err()
        {
            return;
        }
        let _ = timeout(HANDING_OVER, async {
            loop {
                let leader = metrics.borrow_and_update().current_leader;
                if leader.is_some_and(|leader| leader != self.server) {
                    return;
                }
                if metrics.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
    }
}

/// Tells the network where the servers are.
async fn remember_addresses(raft: Raft, peers: Peers) {
    let mut metrics = raft.metrics();
    loop {
        let membership = Arc::clone(&metrics.borrow_and_update().membership_config);
        let members = membership.nodes();
        peers.remember(members.map(|(server, member)| (*server, member.address.clone())));
        if metrics.changed().await.is_err() {
            return;
        }
    }
}

/// Keeps the log from growing forever. Half of it is kept, so that a server that has been
/// away for a moment can catch up without copying everything.
async fn clean_up(raft: Raft, log: Log, largest: Size) {
    let keep = Size {
        entries: largest.entries / 2,
        bytes: largest.bytes / 2,
    };
    loop {
        log.exceeds(largest).await;
        let surplus = spawn_blocking({
            let log = log.clone();
            move || log.surplus(keep)
        });
        let Ok(Ok(Some(surplus))) = surplus.await else {
            continue;
        };
        // Only what is in a snapshot can be removed. The store itself is the snapshot.
        if raft.trigger().snapshot().await.is_err() {
            return;
        }
        let wait = raft.wait(Some(Duration::from_secs(5)));
        let snapshot = wait.metrics(
            |metrics| metrics.snapshot.is_some_and(|id| id.index >= surplus),
            "a snapshot of what will be removed",
        );
        if snapshot.await.is_ok() && raft.trigger().purge_log(surplus).await.is_err() {
            return;
        }
    }
}

/// The log and the store depend on each other, so a server must not start with one of them
/// missing.
fn check_consistency(log: &Log, store: &Store) -> anyhow::Result<()> {
    match store.log()? {
        // Was interrupted between writing the two files.
        Some(former) if former != log.instance() && log.was(former)? => {
            store.set_log(log.instance())?;
        }
        Some(expected) => anyhow::ensure!(
            expected == log.instance(),
            "the log is missing or belongs to other data"
        ),
        None => {
            anyhow::ensure!(
                log.contents()?.purged.is_none(),
                "the data is missing, and the log doesn't go back far enough to restore it"
            );
            store.set_log(log.instance())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use openraft::storage::{RaftSnapshotBuilder, RaftStateMachine};
    use openraft::testing::log::{StoreBuilder, Suite};
    use tempfile::TempDir;

    use super::*;
    use crate::condition::Condition;
    use crate::disk;
    use crate::object::{Metadata, StoredHeaders};
    use crate::snapshot::Snapshot;

    struct Builder;

    impl StoreBuilder<Types, Log, State, TempDir> for Builder {
        async fn build(&self) -> Result<(TempDir, Log, State), openraft::StorageError<Types>> {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            let log = Log::open(directory.path()).unwrap();
            Ok((directory, log, State::new(Arc::new(store))))
        }
    }

    /// The tests that openraft has for storage.
    #[test]
    fn storage_does_what_raft_requires() {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(Suite::test_all(Builder))
            .unwrap();
    }

    fn put(path: &str, body: Vec<u8>) -> Command {
        let body = Bytes::from(body);
        Command::Put {
            path: path.to_owned(),
            metadata: Metadata::new(
                StoredHeaders::default(),
                &body,
                std::time::SystemTime::UNIX_EPOCH,
            ),
            body,
            condition: Condition::default(),
            idempotency_key: None,
        }
    }

    fn body(store: &Store, path: &str) -> Option<Vec<u8>> {
        let (_, body) = store.get(path, |_| true).unwrap()?;
        Some(body?.to_vec())
    }

    fn open(directory: &TempDir) -> Arc<Store> {
        Arc::new(Store::open(directory.path()).unwrap())
    }

    /// Waits until the databases can be opened again.
    async fn stop(node: Node, directory: &TempDir) {
        node.stop().await;
        drop(node);
        // The last handles to the store are closed by tasks that are ending.
        tokio::time::sleep(Duration::from_millis(200)).await;
        log_is_free(directory).await;
    }

    /// Waits for the thread of a log that was closed, which has the file open a little longer.
    async fn log_is_free(directory: &TempDir) {
        let file = directory.path().join("log.redb");
        let start = Instant::now();
        while let Err(error) = disk::open(&file, disk::Kind::Log, 0) {
            assert!(start.elapsed() < Duration::from_secs(20), "{error:#}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn large_bodies_dont_pile_up_in_the_log() {
        let limit = Size {
            entries: 1000,
            bytes: 1024 * 1024,
        };
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let node = Node::start_with(directory.path(), Arc::clone(&store), None, limit)
            .await
            .unwrap();
        for round in 0..40 {
            let outcome = node.submit(put("/a", vec![round; 256 * 1024])).await;
            assert!(matches!(
                outcome.unwrap(),
                Outcome::Created { .. } | Outcome::Replaced { .. }
            ));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        stop(node, &directory).await;
        drop(store);
        let contents = Log::open(directory.path()).unwrap().contents().unwrap();
        let purged = contents.purged.expect("nothing was removed").index;
        assert!(contents.last.unwrap().index - purged < 12, "{contents:?}");
        log_is_free(&directory).await;

        // Everything is still there after the entries are gone.
        let store = open(&directory);
        let node = Node::start(directory.path(), Arc::clone(&store), None)
            .await
            .unwrap();
        assert_eq!(body(&store, "/a"), Some(vec![39; 256 * 1024]));
        let outcome = node.submit(put("/a", vec![1])).await.unwrap();
        assert!(matches!(outcome, Outcome::Replaced { .. }));
    }

    #[tokio::test]
    async fn entries_are_applied_after_the_data_was_lost() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let node = Node::start(directory.path(), Arc::clone(&store), None)
            .await
            .unwrap();
        node.submit(put("/a", vec![1])).await.unwrap();
        stop(node, &directory).await;
        drop(store);
        std::fs::remove_file(directory.path().join("stashdb.redb")).unwrap();

        let store = open(&directory);
        let _node = Node::start(directory.path(), Arc::clone(&store), None)
            .await
            .unwrap();
        assert_eq!(body(&store, "/a"), Some(vec![1]));
    }

    #[tokio::test]
    async fn refuses_to_start_without_the_log() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let node = Node::start(directory.path(), Arc::clone(&store), None)
            .await
            .unwrap();
        node.submit(put("/a", vec![1])).await.unwrap();
        stop(node, &directory).await;
        std::fs::remove_file(directory.path().join("log.redb")).unwrap();

        let error = Node::start(directory.path(), store, None)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("the log is missing"), "{error}");
    }

    /// The log and the store are separate files, and a crash can come in between.
    #[tokio::test]
    async fn separating_a_server_can_be_interrupted() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let node = Node::start(directory.path(), Arc::clone(&store), None)
            .await
            .unwrap();
        node.submit(put("/a", vec![1])).await.unwrap();
        stop(node, &directory).await;
        let log = Log::open(directory.path()).unwrap();
        let applied = State::new(Arc::clone(&store))
            .read_position()
            .unwrap()
            .applied;
        log.begin_alone(1, Member::default(), applied).unwrap();
        drop(log);
        log_is_free(&directory).await;

        let node = Node::start(directory.path(), Arc::clone(&store), None)
            .await
            .unwrap();
        assert_eq!(body(&store, "/a"), Some(vec![1]));
        let outcome = node.submit(put("/a", vec![2])).await.unwrap();
        assert!(matches!(outcome, Outcome::Replaced { .. }));
        stop(node, &directory).await;

        // A log that has nothing to do with the store is still refused.
        let log = Log::open(directory.path()).unwrap();
        store.set_log(Uuid::new_v4()).unwrap();
        assert!(check_consistency(&log, &store).is_err());
    }

    #[tokio::test]
    async fn a_snapshot_replaces_everything() {
        let (source_directory, target_directory) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (source, target) = (open(&source_directory), open(&target_directory));
        source
            .apply(&[put("/a", vec![1]), put("/b/c", vec![2])], &position(7))
            .unwrap();
        target.apply(&[put("/old", vec![3])], &position(3)).unwrap();

        let mut source = State::new(source);
        let snapshot = source.build_snapshot().await.unwrap();
        let mut state = State::new(Arc::clone(&target));
        state
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();

        assert_eq!(body(&target, "/old"), None);
        assert_eq!(body(&target, "/b/c"), Some(vec![2]));
        let (applied, _) = state.applied_state().await.unwrap();
        assert_eq!(applied, snapshot.meta.last_log_id);
        assert_eq!(applied.unwrap().index, 7);
        // Collections are included.
        let outcomes = target.apply(&[put("/b", vec![3])], &position(8)).unwrap();
        let path = "/b/".to_owned();
        assert_eq!(outcomes, [Outcome::Conflict { path }]);
    }

    #[tokio::test]
    async fn a_snapshot_survives_being_sent() {
        let (source_directory, target_directory) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let source = open(&source_directory);
        source
            .apply(&[put("/a", vec![1]), put("/b/c", vec![])], &position(7))
            .unwrap();
        let mut sent = Vec::new();
        source.snapshot().unwrap().send(&mut sent).unwrap();

        // If the connection breaks, nothing is installed and nothing is left behind.
        for size in [0, 1, sent.len() / 2, sent.len() - 1] {
            assert!(Snapshot::receive(target_directory.path(), &sent[..size]).is_err());
        }
        let received = Snapshot::receive(target_directory.path(), &sent[..]).unwrap();
        assert_eq!(received.position().unwrap(), Some(position(7)));
        let target = open(&target_directory);
        target.install(&received).unwrap();
        assert_eq!(body(&target, "/a"), Some(vec![1]));
        assert_eq!(body(&target, "/b/c"), Some(vec![]));
        // Collections are included.
        let outcomes = target.apply(&[put("/b", vec![3])], &position(8)).unwrap();
        let path = "/b/".to_owned();
        assert_eq!(outcomes, [Outcome::Conflict { path }]);
        drop(received);
        let files = std::fs::read_dir(target_directory.path()).unwrap();
        assert_eq!(files.count(), 1);
    }

    fn position(index: u64) -> Vec<u8> {
        let position = state::Position {
            applied: Some(openraft::testing::log_id::<Types>(1, 1, index)),
            ..Default::default()
        };
        postcard::to_stdvec(&position).unwrap()
    }
}
