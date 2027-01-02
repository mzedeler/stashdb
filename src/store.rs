//! What is kept on disk.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context;
use axum::body::Bytes;
use redb::{
    Database, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction,
};
use serde::{Deserialize, Deserializer, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::condition::Condition;
use crate::disk::{self, Kind};
use crate::object::Metadata;
use crate::snapshot::{Snapshot, replace};
use crate::target::{collection_of, collections_above};

/// Path to encoded [`Record`].
pub(crate) const OBJECTS: TableDefinition<&str, &[u8]> = TableDefinition::new("objects");
/// Path to body. Separate, so that looking at metadata doesn't load the body.
pub(crate) const BODIES: TableDefinition<&str, &[u8]> = TableDefinition::new("bodies");

/// Path of a collection to the revision of its creation. Contains exactly those that have an
/// object in them, directly or further down, except for the root. So a collection comes with its
/// first object and goes with its last one. Its path ends in a slash, also in the tables below.
pub(crate) const COLLECTIONS: TableDefinition<&str, u64> = TableDefinition::new("collections");
/// Path to the revision of its deletion, for objects and collections that are gone.
pub(crate) const TOMBSTONES: TableDefinition<&str, u64> = TableDefinition::new("tombstones");
/// Collection and revision to the path that changed. Each path appears once, at its
/// latest revision. It is either in `OBJECTS`, in `COLLECTIONS` or in `TOMBSTONES`.
pub(crate) const CHANGES: TableDefinition<(&str, u64), &str> = TableDefinition::new("changes");
/// Revision of a deletion to its time in milliseconds and the path, for finding old ones.
pub(crate) const DELETIONS: TableDefinition<u64, (u64, &str)> = TableDefinition::new("deletions");
/// Collection to the latest revision of a tombstone that has been removed from it. Readers
/// that haven't come this far may have missed a deletion.
pub(crate) const HORIZONS: TableDefinition<&str, u64> = TableDefinition::new("horizons");
/// Collection and `Idempotency-Key` to what the first request with them has created: its time
/// in milliseconds, the path, and the ETag.
pub(crate) const KEYS: TableDefinition<(&str, &str), (u64, &str, &str)> =
    TableDefinition::new("idempotency keys");
/// The same keys by time, for finding old ones.
pub(crate) const KEY_TIMES: TableDefinition<(u64, &str, &str), ()> =
    TableDefinition::new("idempotency key times");
/// Single numbers, by name.
pub(crate) const NUMBERS: TableDefinition<&str, u64> = TableDefinition::new("numbers");
/// The revision of the latest change to anything.
const REVISION: &str = "revision";
/// Is 1 after a collection has disappeared along with its last tombstone.
const HAS_FORGOTTEN: &str = "has forgotten";
/// Where in the Raft log the store is. Has at most one row.
pub(crate) const POSITION: TableDefinition<(), &[u8]> = TableDefinition::new("position");
/// Which log the store belongs to. Has at most one row, and isn't part of snapshots.
const LOG: TableDefinition<(), u128> = TableDefinition::new("log");

/// How many changes a reader that waits for news can fall behind before it has to look
/// in the database.
const NEWS_CAPACITY: usize = 1024;

/// Memory for recently used parts of the database.
const CACHE_SIZE: usize = 256 * 1024 * 1024;

/// A change to the store. Commands hold everything that decides their outcome, such as
/// the time, so that applying them gives the same result on every server.
#[derive(Clone, Serialize, Deserialize)]
pub enum Command {
    Put {
        path: String,
        metadata: Metadata,
        body: Bytes,
        condition: Condition,
        /// The same key in the same collection only has an effect once.
        idempotency_key: Option<String>,
    },
    Delete {
        path: String,
        condition: Condition,
        /// In milliseconds, like all times in the store.
        time: u64,
    },
    /// Removes some of the things that are older than a time. Repeat it until there are none
    /// left.
    Expire { what: Expiring, before: u64 },
}

/// What is only kept for a certain time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Expiring {
    Tombstones,
    IdempotencyKeys,
}

/// How many things one command removes. Other changes have to wait for it.
const EXPIRING_AT_ONCE: usize = 1000;

pub fn from_millis(millis: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(millis)
}

pub fn to_millis(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// Leaves out the body, because commands end up in log messages.
impl fmt::Display for Command {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Put { path, body, .. } => {
                write!(formatter, "PUT {path} ({} bytes)", body.len())
            }
            Command::Delete { path, .. } => write!(formatter, "DELETE {path}"),
            Command::Expire { what, before } => {
                write!(formatter, "remove {what:?} from before {before}")
            }
        }
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

impl Command {
    /// How many bytes of memory the command needs, roughly.
    pub fn size(&self) -> usize {
        match self {
            Command::Put { body, .. } => body.len(),
            Command::Delete { .. } | Command::Expire { .. } => 0,
        }
    }

    /// Sets the time of the change. The server that leads decides about it, so that one
    /// clock counts.
    pub fn set_time(&mut self, now: SystemTime) {
        match self {
            Command::Put { metadata, .. } => metadata.set_modified(now),
            Command::Delete { time, .. } => *time = to_millis(now),
            Command::Expire { .. } => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    /// There was no command, only an entry that Raft needs for itself.
    Nothing,
    Created {
        #[serde(deserialize_with = "if_sent")]
        modified: Option<u64>,
    },
    Replaced {
        #[serde(deserialize_with = "if_sent")]
        modified: Option<u64>,
    },
    Deleted,
    NotFound,
    ConditionFailed,
    /// The same request has created this path before. Nothing was changed.
    Repeated {
        path: String,
        #[serde(deserialize_with = "if_sent")]
        modified: Option<u64>,
    },
    /// Another request has used the idempotency key.
    KeyReused,
    Expired,
    /// This object or collection is in the way. Nothing was changed.
    Conflict {
        path: String,
    },
}

impl Outcome {
    /// When the version that the command has stored was modified, in milliseconds. That is only
    /// known after the command was applied, see `Metadata::follow`. A server with version 3.0 doesn't
    /// tell.
    pub fn modified(&self) -> Option<u64> {
        match self {
            Outcome::Created { modified }
            | Outcome::Replaced { modified }
            | Outcome::Repeated { modified, .. } => *modified,
            _ => None,
        }
    }
}

/// Reads the last field of an outcome, which isn't there if the leader has version 3.0. It must not
/// be taken for a failure, because the change has been made. Version 3.0 ignores the field.
fn if_sent<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    Ok(Option::deserialize(deserializer).unwrap_or_default())
}

#[derive(Serialize, Deserialize)]
struct Record {
    revision: u64,
    metadata: Metadata,
}

/// An entry in the feed of a collection.
#[derive(Debug, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub state: State,
}

/// What a path in a feed is now.
#[derive(Debug, PartialEq, Eq)]
pub enum State {
    Object(Metadata, Option<Bytes>),
    /// A collection is only in the feed because it exists, not because of what is in it.
    Collection,
    Deleted,
}

/// How far a reader of a feed has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Progress {
    /// The last revision that it has read, or 0 if it has read nothing.
    pub read: u64,
    /// The last revision when it began. Deletions up to this one don't concern the reader,
    /// because it can't have read the objects before they were deleted.
    pub begun: u64,
}

impl Progress {
    /// Only what is ahead of `read` has to be remembered.
    pub fn begun_ahead(self) -> Option<u64> {
        (self.begun > self.read).then_some(self.begun)
    }
}

/// A part of a feed. Several of them can be read at the same time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stream {
    /// Counts from 0.
    pub number: u64,
    /// How many streams there are.
    pub count: u64,
}

impl Stream {
    /// Whether a change is in this stream. Revisions are dealt out like cards, in rounds of one for
    /// each stream. Each round begins with a stream that seems random. If it was always the same, and
    /// the collection only had every 16th revision, one of 16 streams would get everything.
    ///
    /// Servers with different versions have to agree about this, so it can't be changed without
    /// changing the links.
    fn contains(self, revision: u64) -> bool {
        const MIXER: u64 = 0x9E37_79B9_7F4A_7C15;
        // Once isn't enough, because there are distances for which it gives a regular pattern.
        let mixed = (revision / self.count).wrapping_mul(MIXER);
        let mixed = (mixed ^ (mixed >> 32)).wrapping_mul(MIXER);
        let begin = ((mixed >> 32) * self.count) >> 32;
        (revision % self.count + begin) % self.count == self.number
    }
}

/// What a reader of a feed gets next.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Change(Change, Progress),
    /// The reader has everything.
    End(Progress),
    /// The reader may have missed a deletion, and has to begin again.
    Expired,
    /// There is no such collection.
    NotFound,
}

pub struct Store {
    database: Database,
    news: broadcast::Sender<Arc<str>>,
}

impl Store {
    /// Opens the store in an existing directory, creating it if it's empty.
    pub fn open(directory: &Path) -> anyhow::Result<Self> {
        let file = directory.join("stashdb.redb");
        let database = disk::open(&file, Kind::Data, CACHE_SIZE)
            .with_context(|| format!("can't open the database {}", file.display()))?;
        // A new file can disappear in a power failure unless its directory is synced.
        File::open(directory)?.sync_all()?;

        let store = Self {
            database,
            news: broadcast::Sender::new(NEWS_CAPACITY),
        };
        let transaction = store.begin()?;
        transaction.open_table(NUMBERS)?;
        transaction.open_table(OBJECTS)?;
        transaction.open_table(BODIES)?;
        transaction.open_table(COLLECTIONS)?;
        transaction.open_table(TOMBSTONES)?;
        transaction.open_table(DELETIONS)?;
        transaction.open_table(HORIZONS)?;
        transaction.open_table(KEYS)?;
        transaction.open_table(KEY_TIMES)?;
        transaction.open_table(CHANGES)?;
        transaction.open_table(POSITION)?;
        transaction.open_table(LOG)?;
        transaction.commit()?;
        Ok(store)
    }

    /// The log that the store belongs to, if that has been decided.
    pub fn log(&self) -> anyhow::Result<Option<Uuid>> {
        let transaction = self.database.begin_read()?;
        let table = transaction.open_table(LOG)?;
        let log = table.get(())?;
        Ok(log.map(|log| Uuid::from_u128(log.value())))
    }

    pub fn set_log(&self, log: Uuid) -> anyhow::Result<()> {
        let transaction = self.begin()?;
        transaction.open_table(LOG)?.insert((), log.as_u128())?;
        Ok(transaction.commit()?)
    }

    /// Carries out commands in order, and saves the position in the log that they lead to.
    /// All changes go through here. When this returns, the changes are on disk.
    pub fn apply(&self, commands: &[Command], position: &[u8]) -> anyhow::Result<Vec<Outcome>> {
        let transaction = self.begin()?;
        let mut outcomes = Vec::with_capacity(commands.len());
        let mut changed = BTreeSet::new();
        for command in commands {
            outcomes.push(apply(&transaction, command, &mut changed)?);
        }
        transaction.open_table(POSITION)?.insert((), position)?;
        transaction.commit()?;
        for collection in changed {
            // Fails if nobody is waiting, which is fine.
            let _ = self.news.send(collection.into());
        }
        Ok(outcomes)
    }

    /// The position that was saved last.
    pub fn position(&self) -> anyhow::Result<Option<Vec<u8>>> {
        self.snapshot()?.position()
    }

    /// Returns the store as it is now. Later changes don't affect it.
    pub fn snapshot(&self) -> anyhow::Result<Snapshot> {
        Ok(Snapshot {
            transaction: self.database.begin_read()?,
            _file: None,
        })
    }

    /// Replaces everything in the store, including the position.
    pub fn install(&self, snapshot: &Snapshot) -> anyhow::Result<()> {
        let source = &snapshot.transaction;
        let target = self.begin()?;
        let mut collections = BTreeSet::new();
        for entry in source.open_table(CHANGES)?.iter()? {
            collections.insert(entry?.0.value().0.to_owned());
        }
        replace(source, &target, OBJECTS)?;
        replace(source, &target, BODIES)?;
        replace(source, &target, COLLECTIONS)?;
        replace(source, &target, TOMBSTONES)?;
        replace(source, &target, DELETIONS)?;
        replace(source, &target, HORIZONS)?;
        replace(source, &target, KEYS)?;
        replace(source, &target, KEY_TIMES)?;
        replace(source, &target, CHANGES)?;
        replace(source, &target, NUMBERS)?;
        replace(source, &target, POSITION)?;
        target.commit()?;
        for collection in collections {
            let _ = self.news.send(collection.into());
        }
        Ok(())
    }

    /// Returns an object if it exists. `wants_body` decides from the metadata whether to
    /// load the body too. Both come from the same version of the object.
    pub fn get(
        &self,
        path: &str,
        wants_body: impl FnOnce(&Metadata) -> bool,
    ) -> anyhow::Result<Option<(Metadata, Option<Bytes>)>> {
        read_object(&self.database.begin_read()?, path, wants_body)
    }

    /// Announces the collection of every change from now on.
    pub fn news(&self) -> broadcast::Receiver<Arc<str>> {
        self.news.subscribe()
    }

    /// Returns the first change in a collection that a reader hasn't read.
    pub fn next_change(
        &self,
        collection: &str,
        mut progress: Progress,
        with_body: bool,
    ) -> anyhow::Result<Next> {
        let transaction = self.database.begin_read()?;
        let changes = transaction.open_table(CHANGES)?;
        let horizon = horizon(&transaction, collection)?;
        if progress.read == 0 {
            progress.begun = last_revision(&changes, collection, horizon)?;
        } else if progress.read.max(progress.begun) < horizon {
            return Ok(Next::Expired);
        }
        let Some(entry) = changes.range(revisions(collection, progress.read))?.next() else {
            if !exists(&transaction, collection)? {
                return Ok(Next::NotFound);
            }
            progress.read = progress.read.max(horizon);
            return Ok(Next::End(progress));
        };
        let (key, path) = entry?;
        progress.read = key.value().1;
        let change = read_change(&transaction, path.value(), with_body)?;
        Ok(Next::Change(change, progress))
    }

    /// Returns the last revision in a collection's feed, which is where streams end, or nothing if
    /// there is no such collection.
    pub fn last_revision(&self, collection: &str) -> anyhow::Result<Option<u64>> {
        let transaction = self.database.begin_read()?;
        if !exists(&transaction, collection)? {
            return Ok(None);
        }
        let changes = transaction.open_table(CHANGES)?;
        let horizon = horizon(&transaction, collection)?;
        last_revision(&changes, collection, horizon).map(Some)
    }

    /// Returns the first change in a stream that its reader hasn't read. The stream ends with the
    /// last revision from when the reader began.
    pub fn next_in_stream(
        &self,
        collection: &str,
        mut progress: Progress,
        stream: Stream,
        with_body: bool,
    ) -> anyhow::Result<Next> {
        let transaction = self.database.begin_read()?;
        // The feed after the streams would say so too, but only when the reader has read them all.
        if progress.begun < horizon(&transaction, collection)? {
            return Ok(Next::Expired);
        }
        let changes = transaction.open_table(CHANGES)?;
        for entry in changes.range(revisions(collection, progress.read))? {
            let (key, path) = entry?;
            let revision = key.value().1;
            if revision > progress.begun {
                break;
            }
            if stream.contains(revision) {
                progress.read = revision;
                let change = read_change(&transaction, path.value(), with_body)?;
                return Ok(Next::Change(change, progress));
            }
        }
        if !exists(&transaction, collection)? {
            return Ok(Next::NotFound);
        }
        Ok(Next::End(progress))
    }

    /// Whether there is something from before a time.
    pub fn has_expired(&self, what: Expiring, before: u64) -> anyhow::Result<bool> {
        let transaction = self.database.begin_read()?;
        let oldest = match what {
            Expiring::Tombstones => {
                let deletions = transaction.open_table(DELETIONS)?;
                deletions.first()?.map(|(_, deletion)| deletion.value().0)
            }
            Expiring::IdempotencyKeys => {
                let times = transaction.open_table(KEY_TIMES)?;
                times.first()?.map(|(key, _)| key.value().0)
            }
        };
        Ok(oldest.is_some_and(|time| time < before))
    }

    fn begin(&self) -> anyhow::Result<WriteTransaction> {
        let mut transaction = self.database.begin_write()?;
        // Makes commits a little slower. Without it, opening the database after a crash
        // means reading all of it, which could keep a large server down for minutes.
        transaction.set_quick_repair(true);
        Ok(transaction)
    }
}

/// Looks up what a path in a feed is now.
fn read_change(
    transaction: &ReadTransaction,
    path: &str,
    with_body: bool,
) -> anyhow::Result<Change> {
    let state = if path.ends_with('/') {
        match transaction.open_table(COLLECTIONS)?.get(path)? {
            Some(_) => State::Collection,
            None => State::Deleted,
        }
    } else {
        match read_object(transaction, path, |_| with_body)? {
            Some((metadata, body)) => State::Object(metadata, body),
            None => State::Deleted,
        }
    };
    let path = path.to_owned();
    Ok(Change { path, state })
}

fn read_object(
    transaction: &ReadTransaction,
    path: &str,
    wants_body: impl FnOnce(&Metadata) -> bool,
) -> anyhow::Result<Option<(Metadata, Option<Bytes>)>> {
    let objects = transaction.open_table(OBJECTS)?;
    let Some(encoded) = objects.get(path)? else {
        return Ok(None);
    };
    let metadata = decode(encoded.value())?.metadata;
    if !wants_body(&metadata) {
        return Ok(Some((metadata, None)));
    }
    let bodies = transaction.open_table(BODIES)?;
    let body = bodies
        .get(path)?
        .with_context(|| format!("the body of {path} is missing"))?;
    let body = Bytes::copy_from_slice(body.value());
    Ok(Some((metadata, Some(body))))
}

/// Whether a collection can be read. That is so as long as it has tombstones, even if nothing else
/// is left of it. The root always exists.
fn exists(transaction: &ReadTransaction, collection: &str) -> anyhow::Result<bool> {
    let changes = transaction.open_table(CHANGES)?;
    Ok(collection == "/" || changes.range(revisions(collection, 0))?.next().is_some())
}

/// The latest revision of a tombstone that has been removed from a collection, or 0.
fn horizon(transaction: &ReadTransaction, collection: &str) -> anyhow::Result<u64> {
    let horizons = transaction.open_table(HORIZONS)?;
    let horizon = horizons.get(collection)?;
    Ok(horizon.map_or(0, |horizon| horizon.value()))
}

/// The keys in `CHANGES` of a collection's changes after a revision.
fn revisions(collection: &str, after: u64) -> RangeInclusive<(&str, u64)> {
    (collection, after.saturating_add(1))..=(collection, u64::MAX)
}

fn decode(encoded: &[u8]) -> anyhow::Result<Record> {
    postcard::from_bytes(encoded).context("can't decode metadata")
}

/// Carries out a command, and adds the collections with new entries in their feeds to `changed`.
fn apply(
    transaction: &WriteTransaction,
    command: &Command,
    changed: &mut BTreeSet<String>,
) -> anyhow::Result<Outcome> {
    let mut objects = transaction.open_table(OBJECTS)?;
    let mut bodies = transaction.open_table(BODIES)?;
    let mut tombstones = transaction.open_table(TOMBSTONES)?;
    let (path, condition) = match command {
        Command::Put {
            path, condition, ..
        }
        | Command::Delete {
            path, condition, ..
        } => (path.as_str(), condition),
        Command::Expire { what, before } => {
            drop((objects, bodies, tombstones));
            match what {
                Expiring::Tombstones => remove_tombstones(transaction, *before)?,
                Expiring::IdempotencyKeys => remove_keys(transaction, *before)?,
            }
            return Ok(Outcome::Expired);
        }
    };
    let mut record_change = |path: &str, previous| {
        changed.insert(collection_of(path).to_owned());
        record_change(transaction, path, previous)
    };
    let key = match command {
        Command::Put {
            metadata,
            idempotency_key: Some(key),
            ..
        } => Some((metadata, key)),
        _ => None,
    };
    let collection = collection_of(path);
    if let Some((metadata, key)) = key {
        let keys = transaction.open_table(KEYS)?;
        if let Some(first) = keys.get((collection, key.as_str()))? {
            let (modified, path, etag) = first.value();
            // The ETag covers everything that is stored.
            return Ok(if etag == metadata.etag {
                Outcome::Repeated {
                    path: path.to_owned(),
                    modified: Some(modified),
                }
            } else {
                Outcome::KeyReused
            });
        }
    }
    let mut collections = transaction.open_table(COLLECTIONS)?;
    if matches!(command, Command::Put { .. }) {
        // Comes before the key is remembered, because the client may solve the conflict and repeat
        // the request.
        if let Some(path) = find_conflict(&objects, &collections, path)? {
            return Ok(Outcome::Conflict { path });
        }
    }
    if let Some((metadata, key)) = key {
        let mut keys = transaction.open_table(KEYS)?;
        let time = metadata.modified_millis();
        keys.insert(
            (collection, key.as_str()),
            (time, path, metadata.etag.as_str()),
        )?;
        transaction
            .open_table(KEY_TIMES)?
            .insert((time, collection, key.as_str()), ())?;
    }

    let current = objects
        .get(path)?
        .map(|encoded| decode(encoded.value()))
        .transpose()?;
    let version = current.as_ref().map(|record| record.metadata.version());
    if !condition.holds(version) {
        return Ok(Outcome::ConditionFailed);
    }

    let previous = match &current {
        Some(record) => Some(record.revision),
        None => tombstones.get(path)?.map(|revision| revision.value()),
    };
    match command {
        Command::Put { metadata, body, .. } => {
            let mut remove_tombstone = |path: &str| -> anyhow::Result<Option<u64>> {
                let deletion = tombstones.remove(path)?.map(|revision| revision.value());
                if let Some(deletion) = deletion {
                    transaction.open_table(DELETIONS)?.remove(deletion)?;
                }
                Ok(deletion)
            };
            // From the outside to the inside, as if somebody had created them one by one.
            let mut missing = Vec::new();
            for collection in collections_above(path) {
                if collections.get(collection)?.is_some() {
                    break;
                }
                missing.push(collection);
            }
            for collection in missing.into_iter().rev() {
                let revision = record_change(collection, remove_tombstone(collection)?)?;
                collections.insert(collection, revision)?;
            }

            let revision = record_change(path, previous)?;
            let mut metadata = metadata.clone();
            if let Some(current) = &current {
                metadata.follow(&current.metadata);
            }
            let modified = Some(metadata.modified_millis());
            let encoded = postcard::to_stdvec(&Record { revision, metadata })?;
            objects.insert(path, encoded.as_slice())?;
            bodies.insert(path, body.as_ref())?;
            remove_tombstone(path)?;
            Ok(match current {
                None => Outcome::Created { modified },
                Some(_) => Outcome::Replaced { modified },
            })
        }
        Command::Delete { time, .. } => {
            if current.is_none() {
                return Ok(Outcome::NotFound);
            }
            let mut deletions = transaction.open_table(DELETIONS)?;
            let revision = record_change(path, previous)?;
            objects.remove(path)?;
            bodies.remove(path)?;
            tombstones.insert(path, revision)?;
            deletions.insert(revision, (*time, path))?;
            // Collections go with the last object in them.
            for collection in collections_above(path) {
                let first = objects.range(collection..)?.next().transpose()?;
                if first.is_some_and(|(path, _)| path.value().starts_with(collection)) {
                    break;
                }
                let previous = collections
                    .remove(collection)?
                    .map(|created| created.value());
                let revision = record_change(collection, previous)?;
                tombstones.insert(collection, revision)?;
                deletions.insert(revision, (*time, collection))?;
            }
            Ok(Outcome::Deleted)
        }
        Command::Expire { .. } => unreachable!("was carried out above"),
    }
}

/// Looks for an object or a collection that doesn't leave room for a new object: a name is either
/// one or the other.
fn find_conflict(
    objects: &impl ReadableTable<&'static str, &'static [u8]>,
    collections: &impl ReadableTable<&'static str, u64>,
    path: &str,
) -> anyhow::Result<Option<String>> {
    let same_name = format!("{path}/");
    if collections.get(same_name.as_str())?.is_some() {
        return Ok(Some(same_name));
    }
    for collection in collections_above(path) {
        // If it exists already, so do those above it, and there is no such object.
        if collections.get(collection)?.is_some() {
            break;
        }
        let same_name = &collection[..collection.len() - 1];
        if objects.get(same_name)?.is_some() {
            return Ok(Some(same_name.to_owned()));
        }
    }
    Ok(None)
}

fn remove_tombstones(transaction: &WriteTransaction, before: u64) -> anyhow::Result<()> {
    let mut deletions = transaction.open_table(DELETIONS)?;
    let mut tombstones = transaction.open_table(TOMBSTONES)?;
    let mut changes = transaction.open_table(CHANGES)?;
    let mut horizons = transaction.open_table(HORIZONS)?;
    let mut collections = BTreeSet::new();
    for _ in 0..EXPIRING_AT_ONCE {
        let Some((revision, path)) = deletions
            .first()?
            .filter(|(_, deletion)| deletion.value().0 < before)
            .map(|(revision, deletion)| (revision.value(), deletion.value().1.to_owned()))
        else {
            break;
        };
        deletions.remove(revision)?;
        tombstones.remove(path.as_str())?;
        let collection = collection_of(&path);
        changes.remove((collection, revision))?;
        horizons.insert(collection, revision)?;
        collections.insert(collection.to_owned());
    }
    // Nothing is left of collections that have become empty. Otherwise their names would add
    // up instead of the tombstones.
    for collection in &collections {
        let is_empty = changes.range(revisions(collection, 0))?.next().is_none();
        if is_empty && collection != "/" {
            horizons.remove(collection.as_str())?;
            transaction.open_table(NUMBERS)?.insert(HAS_FORGOTTEN, 1)?;
        }
    }
    Ok(())
}

fn remove_keys(transaction: &WriteTransaction, before: u64) -> anyhow::Result<()> {
    let mut times = transaction.open_table(KEY_TIMES)?;
    let mut keys = transaction.open_table(KEYS)?;
    let old = times.extract_if(..(before, "", ""), |_, ()| true)?;
    for entry in old.take(EXPIRING_AT_ONCE) {
        let (entry, _) = entry?;
        let (_, collection, key) = entry.value();
        keys.remove((collection, key))?;
    }
    Ok(())
}

/// The last revision in a collection's feed, including tombstones that have been removed.
fn last_revision(
    changes: &impl ReadableTable<(&'static str, u64), &'static str>,
    collection: &str,
    horizon: u64,
) -> anyhow::Result<u64> {
    let last = changes.range(revisions(collection, 0))?.next_back();
    let last = last.transpose()?.map_or(0, |(key, _)| key.value().1);
    Ok(last.max(horizon))
}

/// Moves a path to the end of its collection's feed, and returns its new revision.
fn record_change(
    transaction: &WriteTransaction,
    path: &str,
    previous: Option<u64>,
) -> anyhow::Result<u64> {
    let mut numbers = transaction.open_table(NUMBERS)?;
    let latest = numbers.get(REVISION)?.map_or(0, |latest| latest.value());
    let revision = latest + 1;
    numbers.insert(REVISION, revision)?;

    let mut changes = transaction.open_table(CHANGES)?;
    let collection = collection_of(path);
    if let Some(previous) = previous {
        changes.remove((collection, previous))?;
    } else if numbers.get(HAS_FORGOTTEN)?.is_some() {
        // There may have been a collection with this name, whose readers have missed how it
        // ended. They can be recognized by having read something from before now.
        let mut horizons = transaction.open_table(HORIZONS)?;
        let is_new = changes.range(revisions(collection, 0))?.next().is_none();
        if is_new && horizons.get(collection)?.is_none() {
            horizons.insert(collection, latest)?;
        }
    }
    changes.insert((collection, revision), path)?;
    Ok(revision)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::mem::discriminant;

    use proptest::prelude::*;
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};
    use redb::ReadableTableMetadata;
    use tempfile::TempDir;

    use super::*;
    use crate::condition::{Tag, Tags};
    use crate::disk::simulation::Disk;
    use crate::object::StoredHeaders;

    fn put(path: &str, body: impl Into<Bytes>, condition: Condition) -> Command {
        let body = body.into();
        Command::Put {
            path: path.to_owned(),
            metadata: Metadata::new(StoredHeaders::default(), &body, SystemTime::now()),
            body,
            condition,
            idempotency_key: None,
        }
    }

    fn delete(path: &str, condition: Condition) -> Command {
        Command::Delete {
            path: path.to_owned(),
            condition,
            time: 0,
        }
    }

    fn run(store: &Store, command: Command) -> Outcome {
        let path = match &command {
            Command::Put { path, .. } => path.clone(),
            _ => String::new(),
        };
        let outcome = store.apply(&[command], b"").unwrap().remove(0);
        // It tells what readers are told from now on.
        if let Outcome::Created { modified } | Outcome::Replaced { modified } = &outcome {
            let (metadata, _) = store.get(&path, |_| false).unwrap().unwrap();
            assert_eq!(*modified, Some(metadata.modified_millis()));
        }
        outcome
    }

    fn body(store: &Store, path: &str) -> Option<Bytes> {
        let (metadata, body) = store.get(path, |_| true).unwrap()?;
        let body = body.unwrap();
        assert_eq!(metadata.body.length, body.len() as u64);
        Some(body)
    }

    #[test]
    fn data_is_there_after_reopening() {
        let directory = TempDir::new().unwrap();
        let store = Store::open(directory.path()).unwrap();
        run(&store, put("/a", "hello", Condition::default()));
        drop(store);

        let store = Store::open(directory.path()).unwrap();
        assert_eq!(body(&store, "/a").unwrap(), "hello");
    }

    #[test]
    fn a_directory_has_one_server() {
        let directory = TempDir::new().unwrap();
        let _store = Store::open(directory.path()).unwrap();
        assert!(Store::open(directory.path()).is_err());
    }

    #[test]
    fn replaced_bodies_are_not_kept() {
        let directory = TempDir::new().unwrap();
        let store = Store::open(directory.path()).unwrap();
        for round in 0..100u8 {
            run(
                &store,
                put("/a", vec![round; 1024 * 1024], Condition::default()),
            );
        }
        let size = std::fs::metadata(directory.path().join("stashdb.redb"))
            .unwrap()
            .len();
        assert!(size < 20 * 1024 * 1024, "the file grew to {size} bytes");
    }

    fn feed(store: &Store, collection: &str) -> Vec<Change> {
        let mut feed: Vec<Change> = Vec::new();
        let mut progress = Progress::default();
        loop {
            match store.next_change(collection, progress, true).unwrap() {
                Next::Change(change, next) => {
                    assert!(next.read > progress.read);
                    feed.push(change);
                    progress = next;
                }
                Next::Expired => panic!("a feed expired while nothing happened"),
                Next::End(_) | Next::NotFound => return feed,
            }
        }
    }

    /// The servers of a cluster are upgraded one after the other.
    #[test]
    fn outcomes_can_be_exchanged_with_version_3_0() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        enum Old {
            Nothing,
            Created,
            Replaced,
            Deleted,
            NotFound,
            ConditionFailed,
            Repeated { path: String },
        }
        let path = || "/a".to_owned();
        let pairs = |modified| {
            [
                (Old::Created, Outcome::Created { modified }),
                (Old::Replaced, Outcome::Replaced { modified }),
                (Old::Deleted, Outcome::Deleted),
                (
                    Old::Repeated { path: path() },
                    Outcome::Repeated {
                        path: path(),
                        modified,
                    },
                ),
            ]
        };
        for (old, new) in pairs(None) {
            let sent = postcard::to_stdvec(&old).unwrap();
            assert_eq!(postcard::from_bytes::<Outcome>(&sent).unwrap(), new);
        }
        for (old, new) in pairs(Some(1_800_000_000_000)) {
            let sent = postcard::to_stdvec(&new).unwrap();
            assert_eq!(postcard::from_bytes::<Old>(&sent).unwrap(), old);
            assert_eq!(postcard::from_bytes::<Outcome>(&sent).unwrap(), new);
        }
    }

    #[test]
    fn an_idempotency_key_has_one_effect() {
        let directory = TempDir::new().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let post = |path: &str, body: &'static str, name: &str| {
            let mut command = put(path, body, Condition::default());
            if let Command::Put {
                idempotency_key, ..
            } = &mut command
            {
                *idempotency_key = Some(name.to_owned());
            }
            run(&store, command)
        };
        let is_new = |outcome: &Outcome| matches!(outcome, Outcome::Created { .. });
        let first = post("/c/1", "x", "k");
        assert!(is_new(&first));
        // With the time of the first one.
        let repeated = Outcome::Repeated {
            path: "/c/1".to_owned(),
            modified: first.modified(),
        };
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(post("/c/2", "x", "k"), repeated);
        assert_eq!(post("/c/3", "y", "k"), Outcome::KeyReused);
        assert!(is_new(&post("/c/4", "x", "other")));
        assert!(is_new(&post("/d/1", "y", "k")));
        // Also when the object is gone.
        run(&store, delete("/c/1", Condition::default()));
        assert_eq!(post("/c/5", "x", "k"), repeated);
        assert_eq!(body(&store, "/c/5"), None);

        let what = Expiring::IdempotencyKeys;
        let before = to_millis(SystemTime::now()) + 1;
        assert!(!store.has_expired(what, 1).unwrap());
        assert!(store.has_expired(what, before).unwrap());
        run(&store, Command::Expire { what, before });
        assert!(!store.has_expired(what, before).unwrap());
        assert!(is_new(&post("/c/6", "y", "k")));

        // Many are removed in several steps.
        for number in 0..EXPIRING_AT_ONCE {
            post("/e/1", "x", &number.to_string());
        }
        let before = to_millis(SystemTime::now()) + 1;
        let mut rounds = 0;
        while store.has_expired(what, before).unwrap() {
            run(&store, Command::Expire { what, before });
            rounds += 1;
        }
        assert_eq!(rounds, 2);
        let transaction = store.database.begin_read().unwrap();
        assert!(transaction.open_table(KEYS).unwrap().is_empty().unwrap());
    }

    /// Whatever the disk was doing at that moment, everything that was acknowledged is there, and
    /// the store works. What was not acknowledged is there completely or not at all.
    #[test]
    fn nothing_is_lost_when_the_power_fails() {
        let directory = TempDir::new().unwrap();
        let disk = Disk::new(directory.path().join("stashdb.redb"));
        let mut random = StdRng::seed_from_u64(1);
        let mut acknowledged: HashMap<String, Option<Bytes>> = HashMap::new();
        let mut interrupted = 0;
        for _ in 0..300 {
            disk.fail_after(random.random_range(0..150));
            let mut pending = None;
            if let Ok(store) = Store::open(directory.path()) {
                for _ in 0..100 {
                    let path = PATHS[random.random_range(0..PATHS.len())].to_owned();
                    let (command, body) = if random.random_bool(0.3) {
                        (delete(&path, Condition::default()), None)
                    } else {
                        let body = vec![random.random(); random.random_range(0..20_000)];
                        let body = Bytes::from(body);
                        let command = put(&path, body.clone(), Condition::default());
                        (command, Some(body))
                    };
                    match store.apply(&[command], b"") {
                        Ok(outcomes) if matches!(outcomes[0], Outcome::Conflict { .. }) => {}
                        Ok(_) => {
                            acknowledged.insert(path, body);
                        }
                        Err(_) => {
                            pending = Some((path, body));
                            break;
                        }
                    }
                }
            }
            disk.lose_power(&mut random);
            let store = Store::open(directory.path()).unwrap();
            if let Some((path, new)) = pending {
                let now = body(&store, &path);
                let old = acknowledged.get(&path).cloned().flatten();
                assert!(now == new || now == old, "{path} is broken");
                interrupted += 1;
                acknowledged.insert(path, now);
            }
            for (path, expected) in &acknowledged {
                assert!(body(&store, path) == *expected, "{path} is wrong");
            }
            let feed = feed(&store, "/a/").into_iter();
            let existing = feed.filter(|change| change.state != State::Deleted);
            assert!(
                existing.count() <= 2,
                "there are objects that nobody has stored"
            );
        }
        assert!(interrupted > 100, "{interrupted}");
    }

    #[test]
    fn newer_versions_never_seem_older() {
        let directory = TempDir::new().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let now = SystemTime::now();
        for time in [now, now - std::time::Duration::from_secs(60)] {
            let mut command = put("/a", format!("{time:?}"), Condition::default());
            command.set_time(time);
            run(&store, command);
            let (metadata, _) = store.get("/a", |_| false).unwrap().unwrap();
            assert_eq!(metadata.modified_millis(), to_millis(now));
        }
    }

    /// Objects on several levels, some with the name of a collection.
    const PATHS: [&str; 5] = ["/a", "/b", "/a/b", "/a/c", "/a/b/c"];

    #[derive(Debug, Clone)]
    enum Step {
        Put(usize, u8, Guard),
        Delete(usize, Guard),
        Reopen,
    }

    #[derive(Debug, Clone)]
    enum Guard {
        None,
        IfExists,
        IfAbsent,
        /// `If-Match` with the ETag of the given body.
        IfBodyIs(u8),
    }

    fn steps() -> impl Strategy<Value = Vec<Step>> {
        let guard = || {
            prop_oneof![
                3 => Just(Guard::None),
                1 => Just(Guard::IfExists),
                1 => Just(Guard::IfAbsent),
                1 => (0..3u8).prop_map(Guard::IfBodyIs),
            ]
        };
        let step = prop_oneof![
            6 => (0..PATHS.len(), 0..3u8, guard()).prop_map(|(path, body, guard)| Step::Put(path, body, guard)),
            4 => (0..PATHS.len(), guard()).prop_map(|(path, guard)| Step::Delete(path, guard)),
            1 => Just(Step::Reopen),
        ];
        prop::collection::vec(step, 1..30)
    }

    fn condition(guard: &Guard) -> Condition {
        let mut condition = Condition::default();
        match guard {
            Guard::None => {}
            Guard::IfExists => condition.if_match = Some(Tags::Any),
            Guard::IfAbsent => condition.if_none_match = Some(Tags::Any),
            Guard::IfBodyIs(body) => {
                let metadata = Metadata::new(StoredHeaders::default(), &[*body], SystemTime::now());
                condition.if_match = Some(Tags::List(vec![Tag {
                    weak: false,
                    value: metadata.etag,
                }]));
            }
        }
        condition
    }

    /// The collections that objects are in, except for the root.
    fn collections(model: &HashMap<String, u8>) -> BTreeSet<String> {
        let paths = model.keys().flat_map(|path| collections_above(path));
        paths.map(str::to_owned).collect()
    }

    /// A client that reads all streams first, in any order, and then goes on with the feed. It only
    /// remembers the links.
    #[derive(Default)]
    struct StreamReader {
        /// The feed after the streams, unless it has to begin.
        feed: Option<Progress>,
        streams: Vec<(Stream, Progress)>,
        /// The latest revision that it has come across for each path.
        seen: HashMap<String, (u64, bool)>,
    }

    impl StreamReader {
        /// Makes one request. Returns whether there may be more.
        fn read(&mut self, store: &Store, collection: &str, count: u64, choice: usize) -> bool {
            let Some(feed) = self.feed else {
                let Some(begun) = store.last_revision(collection).unwrap() else {
                    return false;
                };
                let stream = |number| (Stream { number, count }, Progress { read: 0, begun });
                self.streams = (0..count).map(stream).collect();
                self.feed = Some(Progress {
                    read: begun,
                    begun: 0,
                });
                return true;
            };
            let next = if self.streams.is_empty() {
                store.next_change(collection, feed, true).unwrap()
            } else {
                let index = choice % self.streams.len();
                let (stream, progress) = self.streams[index];
                let next = store.next_in_stream(collection, progress, stream, true);
                let next = next.unwrap();
                match &next {
                    Next::Change(_, progress) => self.streams[index].1 = *progress,
                    Next::End(_) => {
                        self.streams.swap_remove(index);
                        return true;
                    }
                    _ => {}
                }
                next
            };
            match next {
                Next::Change(change, progress) => {
                    if self.streams.is_empty() {
                        self.feed = Some(Progress {
                            read: progress.read,
                            begun: progress.begun_ahead().unwrap_or_default(),
                        });
                    }
                    let latest = (progress.read, change.state != State::Deleted);
                    // The streams overlap in time, but never in what they return.
                    let previous = self.seen.insert(change.path, latest);
                    assert!(previous.is_none_or(|(revision, _)| revision < progress.read));
                    true
                }
                Next::End(_) => false,
                Next::Expired => {
                    *self = Self::default();
                    true
                }
                Next::NotFound => {
                    *self = Self::default();
                    false
                }
            }
        }

        fn paths(&self) -> BTreeSet<String> {
            let seen = self.seen.iter().filter(|(_, (_, exists))| *exists);
            seen.map(|(path, _)| path.clone()).collect()
        }
    }

    /// Returns the number of the stream that gets a revision. There is always exactly one.
    fn owner(revision: u64, count: u64) -> u64 {
        let owners: Vec<_> = (0..count)
            .filter(|number| {
                let number = *number;
                Stream { number, count }.contains(revision)
            })
            .collect();
        assert_eq!(owners.len(), 1, "revision {revision} of {count} streams");
        owners[0]
    }

    /// Links can be followed on servers with other versions.
    #[test]
    fn streams_never_change() {
        let owners: Vec<_> = (1..=12).map(|revision| owner(revision, 4)).collect();
        assert_eq!(owners, [1, 2, 3, 2, 3, 0, 1, 3, 0, 1, 2, 2]);
        assert_eq!(owner(u64::MAX, 64), 26);
        assert_eq!(owner(u64::MAX, 1), 0);
    }

    /// No stream gets much more than the others, or has to skip much to find its next change. Other
    /// collections may use up the revisions in between. Some of the distances are difficult, because
    /// they are like a pattern in how the beginnings of the rounds are chosen.
    #[test]
    fn streams_are_about_equally_long() {
        const CHANGES: u64 = 10_000;
        for count in [2, 3, 4, 16, 64] {
            for distance in [1, 2, 3, 7, 16, 64, 233, 1000, 1024, 10_336, 43_784] {
                let mut lengths = vec![0; count as usize];
                let mut latest = vec![0; count as usize];
                for number in 1..=CHANGES {
                    let owner = owner(number * distance, count) as usize;
                    lengths[owner] += 1;
                    let skipped = number - latest[owner];
                    latest[owner] = number;
                    assert!(skipped < count * 20, "{count} streams, every {distance}");
                }
                let longest = *lengths.iter().max().unwrap();
                assert!(
                    longest <= CHANGES / count * 3 / 2,
                    "{count} streams, every {distance}: {lengths:?}"
                );
            }
        }
    }

    #[test]
    fn streams_can_have_few_of_the_revisions() {
        let directory = TempDir::new().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let commands: Vec<_> = (0..64 * 200)
            .map(|number| {
                let collection = match number {
                    _ if number % 16 == 0 => "every-16th",
                    _ if number % 64 == 1 => "every-64th",
                    _ => "other",
                };
                put(&format!("/{collection}/{number}"), "", Condition::default())
            })
            .collect();
        store.apply(&commands, b"").unwrap();
        for collection in ["/every-16th/", "/every-64th/"] {
            for count in [16, 64] {
                assert_eq!(
                    read_streams(&store, collection, count),
                    feed(&store, collection)
                );
            }
        }
    }

    /// Reads all streams to the end, and returns the changes in the order of their revisions.
    fn read_streams(store: &Store, collection: &str, count: u64) -> Vec<Change> {
        let begun = store.last_revision(collection).unwrap().unwrap_or_default();
        let mut changes = BTreeMap::new();
        for number in 0..count {
            let stream = Stream { number, count };
            let mut progress = Progress { read: 0, begun };
            while let Next::Change(change, next) = store
                .next_in_stream(collection, progress, stream, true)
                .unwrap()
            {
                assert!(next.read > progress.read);
                assert!(changes.insert(next.read, change).is_none(), "twice");
                progress = next;
            }
        }
        changes.into_values().collect()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        /// Any sequence of commands does what it would do to a plain map, and the feeds
        /// are the changed paths in order of their latest change.
        #[test]
        fn behaves_like_a_simple_model(steps in steps()) {
            let directory = TempDir::new().unwrap();
            let mut store = Store::open(directory.path()).unwrap();
            let mut model: HashMap<String, u8> = HashMap::new();
            let mut changed: Vec<String> = Vec::new();

            for step in steps {
                let (path, value, guard) = match step {
                    Step::Put(path, value, guard) => (PATHS[path].to_owned(), Some(value), guard),
                    Step::Delete(path, guard) => (PATHS[path].to_owned(), None, guard),
                    Step::Reopen => {
                        drop(store);
                        store = Store::open(directory.path()).unwrap();
                        continue;
                    }
                };
                // A name is an object or a collection.
                let conflict = model.keys().find_map(|other| {
                    if other.starts_with(&format!("{path}/")) {
                        Some(format!("{path}/"))
                    } else {
                        path.starts_with(&format!("{other}/")).then(|| other.clone())
                    }
                });
                if let (Some(value), Some(conflict)) = (value, conflict) {
                    let outcome = run(&store, put(&path, vec![value], condition(&guard)));
                    prop_assert_eq!(outcome, Outcome::Conflict { path: conflict });
                    continue;
                }
                let current = model.get(&path).copied();
                let allowed = match guard {
                    Guard::None => true,
                    Guard::IfExists => current.is_some(),
                    Guard::IfAbsent => current.is_none(),
                    Guard::IfBodyIs(body) => current == Some(body),
                };
                let expected = match (allowed, value, current) {
                    (false, _, _) => Outcome::ConditionFailed,
                    (true, Some(_), None) => Outcome::Created { modified: None },
                    (true, Some(_), Some(_)) => Outcome::Replaced { modified: None },
                    (true, None, None) => Outcome::NotFound,
                    (true, None, Some(_)) => Outcome::Deleted,
                };
                let command = match value {
                    Some(value) => put(&path, vec![value], condition(&guard)),
                    None => delete(&path, condition(&guard)),
                };
                let outcome = run(&store, command);
                prop_assert_eq!(discriminant(&outcome), discriminant(&expected));
                if allowed && expected != Outcome::NotFound {
                    let before = collections(&model);
                    match value {
                        Some(value) => model.insert(path.clone(), value),
                        None => model.remove(&path),
                    };
                    let after = collections(&model);
                    let gone: Vec<_> = before.difference(&after).cloned().collect();
                    // New collections come before the object, and empty ones go after it.
                    let news = after
                        .difference(&before)
                        .cloned()
                        .chain([path])
                        .chain(gone.into_iter().rev());
                    for path in news {
                        changed.retain(|other| *other != path);
                        changed.push(path);
                    }
                }
            }

            let expected_body = |path: &str| model.get(path).map(|value| Bytes::from(vec![*value]));
            let live = collections(&model);
            for path in PATHS {
                prop_assert_eq!(body(&store, path), expected_body(path));
            }
            for collection in ["/", "/a/", "/a/b/", "/b/"] {
                let expected: Vec<_> = changed
                    .iter()
                    .filter(|path| collection_of(path) == collection)
                    .map(|path| (path.clone(), expected_body(path), live.contains(path)))
                    .collect();
                let actual: Vec<_> = feed(&store, collection)
                    .into_iter()
                    .map(|change| match change.state {
                        State::Object(_, body) => (change.path, body, false),
                        State::Collection => (change.path, None, true),
                        State::Deleted => (change.path, None, false),
                    })
                    .collect();
                prop_assert_eq!(&actual, &expected);

                // All streams together have the same.
                for count in [1, 3, 64] {
                    prop_assert_eq!(read_streams(&store, collection, count), feed(&store, collection));
                }
            }
            let transaction = store.database.begin_read().unwrap();
            let bodies = transaction.open_table(BODIES).unwrap();
            prop_assert_eq!(bodies.len().unwrap(), model.len() as u64);
            let table = transaction.open_table(COLLECTIONS).unwrap();
            prop_assert_eq!(table.len().unwrap(), live.len() as u64);
        }

        /// However slowly a client reads, and whenever tombstones are removed, it either ends
        /// up with exactly the objects that there are, or is told to begin again.
        #[test]
        fn readers_never_miss_a_deletion(
            steps in prop::collection::vec((0..11u8, 0..4usize, 0..3usize, 0..30u64), 1..80)
        ) {
            const COLLECTION: &str = "/c/";
            // Two are in the way of each other, and one is only seen as its collection.
            const PATHS: [&str; 4] = ["/c/0", "/c/1", "/c/1/x", "/c/2/x"];
            let directory = TempDir::new().unwrap();
            let store = Store::open(directory.path()).unwrap();
            let mut readers = vec![(BTreeSet::new(), Progress::default()); 3];
            let mut stream_reader = StreamReader::default();
            let mut expired = false;
            let mut read = |store: &Store, (seen, progress): &mut (BTreeSet<String>, Progress)| {
                match store.next_change(COLLECTION, *progress, true).unwrap() {
                    Next::Change(change, next) => {
                        // Like a client, which only remembers the link.
                        *progress = Progress {
                            read: next.read,
                            begun: next.begun_ahead().unwrap_or_default(),
                        };
                        match change.state {
                            State::Deleted => seen.remove(&change.path),
                            _ => seen.insert(change.path),
                        };
                        true
                    }
                    Next::End(next) => {
                        progress.read = next.read;
                        progress.begun = next.begun_ahead().unwrap_or_default();
                        false
                    }
                    Next::Expired => {
                        expired = true;
                        *progress = Progress::default();
                        seen.clear();
                        true
                    }
                    // Everything in it is gone.
                    Next::NotFound => {
                        *progress = Progress::default();
                        seen.clear();
                        false
                    }
                }
            };
            for (time, (action, path, reader, age)) in steps.into_iter().enumerate() {
                let time = time as u64;
                let path = PATHS[path].to_owned();
                match action {
                    0..4 => {
                        run(&store, put(&path, "", Condition::default()));
                    }
                    4..7 => {
                        let condition = Condition::default();
                        run(&store, Command::Delete { path, condition, time });
                    }
                    7 => {
                        let before = time.saturating_sub(age / 3);
                        let what = Expiring::Tombstones;
                        run(&store, Command::Expire { what, before });
                        prop_assert!(!store.has_expired(what, before).unwrap());
                    }
                    _ => {
                        read(&store, &mut readers[reader]);
                        stream_reader.read(&store, COLLECTION, 3, age as usize);
                    }
                }
            }
            // What a reader has to end up with.
            let objects: BTreeSet<String> = PATHS
                .into_iter()
                .filter(|path| store.get(path, |_| false).unwrap().is_some())
                .map(|path| match path.strip_suffix("/x") {
                    Some(above) => format!("{above}/"),
                    None => path.to_owned(),
                })
                .collect();
            for reader in &mut readers {
                let mut steps = 0;
                while read(&store, reader) {
                    steps += 1;
                    prop_assert!(steps < 100, "the reader never gets to the end");
                }
                prop_assert_eq!(&reader.0, &objects);
            }
            let mut steps = 0;
            while stream_reader.read(&store, COLLECTION, 3, steps) {
                steps += 1;
                prop_assert!(steps < 100, "the reader never gets to the end");
            }
            prop_assert_eq!(stream_reader.paths(), objects);
        }
    }

    #[test]
    fn nothing_is_left_of_empty_collections() {
        let directory = TempDir::new().unwrap();
        let store = Store::open(directory.path()).unwrap();
        for number in 0..2500 {
            let path = format!("/{number}/a");
            run(&store, put(&path, "", Condition::default()));
            run(&store, delete(&path, Condition::default()));
        }
        let mut rounds = 0;
        let what = Expiring::Tombstones;
        while store.has_expired(what, 1).unwrap() {
            run(&store, Command::Expire { what, before: 1 });
            rounds += 1;
        }
        // Each collection has a tombstone of its own.
        assert_eq!(rounds, 5);
        let transaction = store.database.begin_read().unwrap();
        assert!(transaction.open_table(CHANGES).unwrap().is_empty().unwrap());
        // Only that of the root.
        assert_eq!(transaction.open_table(HORIZONS).unwrap().len().unwrap(), 1);
        let collections = transaction.open_table(COLLECTIONS).unwrap();
        assert!(collections.is_empty().unwrap());
        let tombstones = transaction.open_table(TOMBSTONES).unwrap();
        assert!(tombstones.is_empty().unwrap());
    }
}
