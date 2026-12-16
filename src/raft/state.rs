//! Lets Raft drive the store.

use std::io;
use std::sync::Arc;

use futures_util::{Stream, TryStreamExt};
use openraft::alias::{LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf};
use openraft::storage::{EntryResponder, RaftSnapshotBuilder, RaftStateMachine};
use openraft::{EntryPayload, OptionalSend, StoredMembership};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::Types;
use crate::store::{self, Store};

/// The state of the store at one moment. Costs nothing to make, because the database
/// keeps old versions for as long as somebody reads them.
pub type Snapshot = crate::snapshot::Snapshot;

#[derive(Clone)]
pub struct State {
    store: Arc<Store>,
}

/// How many bytes of bodies to apply in one transaction, so that catching up with a long
/// log doesn't need memory for all of it.
const BATCH_SIZE: usize = 32 * 1024 * 1024;

/// How far the store has come. It is saved along with the changes themselves, so that no
/// entry is applied twice or left out after a crash.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Position {
    pub applied: Option<LogIdOf<Types>>,
    pub membership: StoredMembershipOf<Types>,
}

impl State {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    pub fn read_position(&self) -> anyhow::Result<Position> {
        decode(self.store.position()?)
    }

    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Store) -> anyhow::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let store = Arc::clone(&self.store);
        spawn_blocking(move || work(&store))
            .await?
            .map_err(io::Error::other)
    }

    async fn take_snapshot(&self) -> io::Result<SnapshotOf<Types, Snapshot>> {
        self.run(|store| {
            let snapshot = store.snapshot()?;
            let position = decode(snapshot.position()?)?;
            Ok(SnapshotOf::<Types, Snapshot> {
                meta: SnapshotMetaOf::<Types> {
                    last_log_id: position.applied,
                    last_membership: position.membership,
                },
                snapshot,
            })
        })
        .await
    }

    /// Applies entries in one transaction, so that many simultaneous writes take about as
    /// long as one.
    async fn apply_batch(&self, entries: Vec<EntryResponder<Types>>) -> io::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let responses = self
            .run(move |store| {
                let mut position = decode(store.position()?)?;
                let mut commands = Vec::new();
                let mut responders = Vec::new();
                for (entry, responder) in entries {
                    position.applied = Some(entry.log_id);
                    match entry.payload {
                        EntryPayload::Normal(command) => {
                            commands.push(command);
                            responders.push((responder, true));
                        }
                        EntryPayload::Membership(membership) => {
                            position.membership =
                                StoredMembership::new(Some(entry.log_id), membership);
                            responders.push((responder, false));
                        }
                        EntryPayload::Blank => responders.push((responder, false)),
                    }
                }
                let outcomes = store.apply(&commands, &postcard::to_stdvec(&position)?)?;
                let mut outcomes = outcomes.into_iter();
                let mut responses = Vec::new();
                for (responder, has_command) in responders {
                    let outcome = if has_command {
                        outcomes.next().expect("one outcome for each command")
                    } else {
                        store::Outcome::Nothing
                    };
                    responses.extend(responder.map(|responder| (responder, outcome)));
                }
                Ok(responses)
            })
            .await?;
        for (responder, outcome) in responses {
            responder.send(outcome);
        }
        Ok(())
    }
}

fn decode(position: Option<Vec<u8>>) -> anyhow::Result<Position> {
    match position {
        None => Ok(Position::default()),
        Some(encoded) => Ok(postcard::from_bytes(&encoded)?),
    }
}

impl RaftStateMachine<Types> for State {
    type SnapshotData = Snapshot;
    type SnapshotBuilder = Self;

    async fn applied_state(
        &mut self,
    ) -> io::Result<(Option<LogIdOf<Types>>, StoredMembershipOf<Types>)> {
        let state = self.clone();
        let position = self.run(move |_| state.read_position()).await?;
        Ok((position.applied, position.membership))
    }

    async fn apply<S>(&mut self, mut entries: S) -> io::Result<()>
    where
        S: Stream<Item = io::Result<EntryResponder<Types>>> + Unpin + OptionalSend,
    {
        let mut batch = Vec::new();
        let mut size = 0;
        while let Some((entry, responder)) = entries.try_next().await? {
            if let EntryPayload::Normal(command) = &entry.payload {
                size += command.size();
            }
            batch.push((entry, responder));
            if size >= BATCH_SIZE {
                self.apply_batch(std::mem::take(&mut batch)).await?;
                size = 0;
            }
        }
        self.apply_batch(batch).await
    }

    async fn get_snapshot_builder(&mut self) -> Self {
        self.clone()
    }

    async fn install_snapshot(
        &mut self,
        _meta: &SnapshotMetaOf<Types>,
        snapshot: Snapshot,
    ) -> io::Result<()> {
        // The snapshot contains its own position, which is the same as in `meta`.
        self.run(move |store| store.install(&snapshot)).await
    }

    async fn get_current_snapshot(&mut self) -> io::Result<Option<SnapshotOf<Types, Snapshot>>> {
        let snapshot = self.take_snapshot().await?;
        Ok(snapshot.meta.last_log_id.is_some().then_some(snapshot))
    }
}

impl RaftSnapshotBuilder<Types> for State {
    type SnapshotData = Snapshot;

    async fn build_snapshot(&mut self) -> io::Result<SnapshotOf<Types, Snapshot>> {
        self.take_snapshot().await
    }
}
