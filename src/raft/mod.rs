//! Consensus. Every change to the store goes through a replicated log, also when there is
//! only one server. Nothing outside this module knows about openraft.

mod log;
mod network;
mod state;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use openraft::async_runtime::WatchReceiver;
use openraft::errors::{ClientWriteError, LinearizableReadError, RaftError};
use openraft::{BasicNode, Config, ReadPolicy, SnapshotPolicy};
use tokio::task::{JoinHandle, spawn_blocking};

use self::log::Log;
use self::network::NoPeers;
use self::state::State;
use crate::store::{Command, Outcome, Store};

openraft::declare_raft_types!(
    /// The types that make up our kind of Raft.
    pub Types: D = Command, R = Outcome
);

type Raft = openraft::Raft<Types, State>;

/// The number of the only member, until there can be more.
const THIS_NODE: u64 = 1;

/// The log is cleaned up after this many entries...
const LOG_ENTRIES: u64 = 10_000;
/// ...or this many bytes, whichever comes first. Entries contain whole bodies, so counting
/// entries isn't enough.
const LOG_BYTES: u64 = 256 * 1024 * 1024;

/// How long to wait for the data to be ready after starting.
const RECOVERY: Duration = Duration::from_secs(60);

/// This server's part in the cluster.
pub struct Node {
    raft: Raft,
    cleaner: JoinHandle<()>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// This server isn't the leader, so it can't answer.
    #[error("there is no leader")]
    NoLeader,
    #[error(transparent)]
    Internal(anyhow::Error),
}

impl Node {
    /// Starts taking part in consensus, and waits until the store is up to date.
    pub async fn start(data_dir: &Path, store: Arc<Store>) -> anyhow::Result<Self> {
        Self::start_with(data_dir, store, LOG_BYTES).await
    }

    async fn start_with(
        data_dir: &Path,
        store: Arc<Store>,
        log_bytes: u64,
    ) -> anyhow::Result<Self> {
        let data_dir = data_dir.to_owned();
        let state = State::new(store);
        let (log, state) = spawn_blocking(move || {
            let log = Log::open(&data_dir)?;
            check_consistency(&log, &state)?;
            anyhow::Ok((log, state))
        })
        .await??;

        let config = Config {
            cluster_name: "stashdb".to_owned(),
            election_timeout_min: 1000,
            election_timeout_max: 2000,
            heartbeat_interval: 250,
            snapshot_policy: SnapshotPolicy::LogsSinceLast(LOG_ENTRIES),
            // The store itself is the snapshot, so nothing is gained by keeping entries
            // that are in it already.
            max_in_snapshot_log_to_keep: 0,
            ..Config::default()
        };
        let config = Arc::new(config.validate()?);
        let raft = Raft::new(THIS_NODE, config, NoPeers, log.clone(), state).await?;
        if !raft.is_initialized().await? {
            let members = BTreeMap::from([(THIS_NODE, BasicNode::default())]);
            raft.initialize(members).await?;
        }
        raft.wait_for_recovery(Some(RECOVERY))
            .await
            .context("the data wasn't ready in time")?;

        let cleaner = tokio::spawn({
            let raft = raft.clone();
            async move {
                loop {
                    log.exceeds(log_bytes).await;
                    // After a snapshot, openraft removes the entries that are in it.
                    if raft.trigger().snapshot().await.is_err() {
                        return;
                    }
                }
            }
        });
        Ok(Self { raft, cleaner })
    }

    /// Carries out a change. When this returns, the change is permanent and visible.
    pub async fn submit(&self, command: Command) -> Result<Outcome, Error> {
        match self.raft.client_write(command).await {
            Ok(response) => Ok(response.data),
            Err(RaftError::APIError(
                ClientWriteError::ForwardToLeader(_) | ClientWriteError::LogEntryDiscarded(_),
            )) => Err(Error::NoLeader),
            Err(error) => Err(Error::Internal(error.into())),
        }
    }

    /// Makes sure that reading from the store gives the latest data. Without this, a
    /// leader that has been replaced without knowing it could return old data.
    pub async fn catch_up(&self) -> Result<(), Error> {
        match self.raft.ensure_linearizable(ReadPolicy::ReadIndex).await {
            Ok(_) => Ok(()),
            Err(RaftError::APIError(
                LinearizableReadError::ForwardToLeader(_)
                | LinearizableReadError::QuorumNotEnough(_),
            )) => Err(Error::NoLeader),
            Err(error) => Err(Error::Internal(error.into())),
        }
    }

    /// Waits until something goes so wrong that the server has to be restarted, such as a
    /// full disk.
    pub async fn failure(&self) -> anyhow::Error {
        let mut metrics = self.raft.metrics();
        loop {
            if let Err(error) = &metrics.borrow_and_update().running_state {
                return error.clone().into();
            }
            if metrics.changed().await.is_err() {
                return anyhow::anyhow!("consensus has stopped");
            }
        }
    }

    pub async fn stop(&self) {
        self.cleaner.abort();
        // Only fails if it has stopped already.
        let _ = self.raft.shutdown().await;
    }
}

/// The log and the store depend on each other, so a server must not start with one of
/// them missing or restored from a different backup.
fn check_consistency(log: &Log, state: &State) -> anyhow::Result<()> {
    let applied = state.read_position()?.applied.map(|id| id.index);
    let contents = log.contents()?;
    if let Some(applied) = applied {
        anyhow::ensure!(
            contents.last.is_some_and(|last| last.index >= applied),
            "the log is missing or older than the data"
        );
    }
    if let Some(purged) = contents.purged {
        anyhow::ensure!(
            applied.is_some_and(|applied| applied >= purged.index),
            "the data is missing or older than the log"
        );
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
    use crate::object::{Metadata, StoredHeaders};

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
        }
    }

    fn body(store: &Store, path: &str) -> Option<Vec<u8>> {
        let (_, body) = store.get(path, |_| true).unwrap()?;
        Some(body?.to_vec())
    }

    fn open(directory: &TempDir) -> Arc<Store> {
        Arc::new(Store::open(directory.path()).unwrap())
    }

    async fn stop(node: Node) {
        node.stop().await;
        drop(node);
        // The last handles to the databases are closed by tasks that are ending.
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    #[tokio::test]
    async fn large_bodies_dont_pile_up_in_the_log() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let node = Node::start_with(directory.path(), Arc::clone(&store), 1024 * 1024)
            .await
            .unwrap();
        for round in 0..40 {
            let outcome = node.submit(put("/a", vec![round; 256 * 1024])).await;
            assert!(matches!(
                outcome.unwrap(),
                Outcome::Created | Outcome::Replaced
            ));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        stop(node).await;
        drop(store);
        let contents = Log::open(directory.path()).unwrap().contents().unwrap();
        let purged = contents.purged.expect("nothing was removed").index;
        assert!(contents.last.unwrap().index - purged < 12, "{contents:?}");

        // Everything is still there after the entries are gone.
        let store = open(&directory);
        let node = Node::start(directory.path(), Arc::clone(&store))
            .await
            .unwrap();
        assert_eq!(body(&store, "/a"), Some(vec![39; 256 * 1024]));
        assert_eq!(
            node.submit(put("/a", vec![1])).await.unwrap(),
            Outcome::Replaced
        );
    }

    #[tokio::test]
    async fn entries_are_applied_after_the_data_was_lost() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let node = Node::start(directory.path(), Arc::clone(&store))
            .await
            .unwrap();
        node.submit(put("/a", vec![1])).await.unwrap();
        stop(node).await;
        drop(store);
        std::fs::remove_file(directory.path().join("stashdb.redb")).unwrap();

        let store = open(&directory);
        let _node = Node::start(directory.path(), Arc::clone(&store))
            .await
            .unwrap();
        assert_eq!(body(&store, "/a"), Some(vec![1]));
    }

    #[tokio::test]
    async fn refuses_to_start_without_the_log() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory);
        let node = Node::start(directory.path(), Arc::clone(&store))
            .await
            .unwrap();
        node.submit(put("/a", vec![1])).await.unwrap();
        stop(node).await;
        std::fs::remove_file(directory.path().join("log.redb")).unwrap();

        let error = Node::start(directory.path(), store).await.err().unwrap();
        assert!(error.to_string().contains("the log is missing"), "{error}");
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
    }

    fn position(index: u64) -> Vec<u8> {
        let position = state::Position {
            applied: Some(openraft::testing::log_id::<Types>(1, 1, index)),
            ..Default::default()
        };
        postcard::to_stdvec(&position).unwrap()
    }
}
