//! What is kept on disk.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::ops::{Bound, RangeInclusive};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::Context;
use axum::body::Bytes;
use redb::{
    Database, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction,
};
use serde::{Deserialize, Serialize};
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
    Created,
    Replaced,
    Deleted,
    NotFound,
    ConditionFailed,
    /// The same request has created this path before. Nothing was changed.
    Repeated {
        path: String,
    },
    /// Another request has used the idempotency key.
    KeyReused,
    Expired,
    /// This object or collection is in the way. Nothing was changed.
    Conflict {
        path: String,
    },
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

#[derive(Debug, PartialEq, Eq)]
pub struct Listing {
    /// Following the feed from here gives everything that isn't in the listing.
    pub revision: u64,
    /// Paths by name within the collection. The names of collections end in a slash.
    pub objects: BTreeMap<String, String>,
    /// Whether there are more objects after these.
    pub has_more: bool,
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
        let horizons = transaction.open_table(HORIZONS)?;
        let horizon = horizons
            .get(collection)?
            .map_or(0, |horizon| horizon.value());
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
        let path = path.value().to_owned();
        progress.read = key.value().1;
        let state = if path.ends_with('/') {
            match transaction.open_table(COLLECTIONS)?.get(path.as_str())? {
                Some(_) => State::Collection,
                None => State::Deleted,
            }
        } else {
            match read_object(&transaction, &path, |_| with_body)? {
                Some((metadata, body)) => State::Object(metadata, body),
                None => State::Deleted,
            }
        };
        Ok(Next::Change(Change { path, state }, progress))
    }

    /// Returns what is in a collection in order of the names, if the collection exists. Begins
    /// after a name, and stops after a number of objects and collections.
    pub fn list(
        &self,
        collection: &str,
        after: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<Option<Listing>> {
        let transaction = self.database.begin_read()?;
        if !exists(&transaction, collection)? {
            return Ok(None);
        }
        let changes = transaction.open_table(CHANGES)?;
        let horizons = transaction.open_table(HORIZONS)?;
        let horizon = horizons
            .get(collection)?
            .map_or(0, |horizon| horizon.value());
        let mut listing = Listing {
            revision: last_revision(&changes, collection, horizon)?,
            objects: BTreeMap::new(),
            has_more: false,
        };
        let objects = transaction.open_table(OBJECTS)?;
        // `0` comes after `/`, so this is after everything in a collection.
        let end_of = |child: &str| Bound::Included(format!("{collection}{child}0"));
        let after = after.unwrap_or_default();
        let mut start = match after.split_once('/') {
            Some((child, _)) => end_of(child),
            None => Bound::Excluded(format!("{collection}{after}")),
        };
        'search: loop {
            let range: (Bound<&str>, Bound<&str>) =
                (start.as_ref().map(String::as_str), Bound::Unbounded);
            for entry in objects.range(range)? {
                let (path, _) = entry?;
                let path = path.value();
                let Some(name) = path.strip_prefix(collection) else {
                    break 'search;
                };
                if listing.objects.len() == limit {
                    listing.has_more = true;
                    break 'search;
                }
                if let Some((child, _)) = name.split_once('/') {
                    let name = format!("{child}/");
                    let path = format!("{collection}{name}");
                    listing.objects.insert(name, path);
                    // Jump over everything that is further down.
                    start = end_of(child);
                    continue 'search;
                }
                listing.objects.insert(name.to_owned(), path.to_owned());
            }
            break;
        }
        Ok(Some(listing))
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
            let (_, path, etag) = first.value();
            // The ETag covers everything that is stored.
            return Ok(if etag == metadata.etag {
                Outcome::Repeated {
                    path: path.to_owned(),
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
            let encoded = postcard::to_stdvec(&Record { revision, metadata })?;
            objects.insert(path, encoded.as_slice())?;
            bodies.insert(path, body.as_ref())?;
            remove_tombstone(path)?;
            Ok(match current {
                None => Outcome::Created,
                Some(_) => Outcome::Replaced,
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
    use std::collections::HashMap;
    use std::time::SystemTime;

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
        store.apply(&[command], b"").unwrap().remove(0)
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

    fn feed(store: &Store, collection: &str) -> (Vec<Change>, u64) {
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
                Next::End(_) | Next::NotFound => return (feed, progress.read),
            }
        }
    }

    /// Reads a listing in small pages. A collection that doesn't exist is empty.
    fn list(store: &Store, collection: &str) -> Listing {
        let mut all = Listing {
            revision: 0,
            objects: BTreeMap::new(),
            has_more: false,
        };
        let mut after = None;
        while let Some(page) = store.list(collection, after.as_deref(), 2).unwrap() {
            assert!(page.objects.len() == 2 || !page.has_more);
            all.revision = page.revision;
            after = page.objects.last_key_value().map(|(name, _)| name.clone());
            for (name, path) in page.objects {
                assert!(all.objects.insert(name, path).is_none(), "listed twice");
            }
            if !page.has_more {
                break;
            }
        }
        all
    }

    /// Names that sort before and after the slash, next to collections.
    #[test]
    fn pages_skip_what_is_further_down() {
        let directory = TempDir::new().unwrap();
        let store = Store::open(directory.path()).unwrap();
        for path in [
            "/b", "/c/a/x", "/c/a/y/z", "/c/a-b/x", "/c/a-c", "/c/a0", "/c/a%2Fb", "/c/b/x",
            "/c/c", "/c//x", "/c0", "/d",
        ] {
            let outcome = run(&store, put(path, "", Condition::default()));
            assert_eq!(outcome, Outcome::Created);
        }
        let names: Vec<String> = list(&store, "/c/").objects.into_keys().collect();
        assert_eq!(names, ["/", "a%2Fb", "a-b/", "a-c", "a/", "a0", "b/", "c"]);
        let names: Vec<String> = list(&store, "/").objects.into_keys().collect();
        assert_eq!(names, ["b", "c/", "c0", "d"]);
        // It doesn't matter whether the last object still exists.
        let page = store.list("/c/", Some("a-"), 10).unwrap().unwrap();
        assert_eq!(page.objects.len(), 6);
        let page = store.list("/c/", Some("a.b/"), 10).unwrap().unwrap();
        assert_eq!(page.objects.len(), 4);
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
        let repeated = |path: &str| Outcome::Repeated {
            path: path.to_owned(),
        };
        assert_eq!(post("/c/1", "x", "k"), Outcome::Created);
        assert_eq!(post("/c/2", "x", "k"), repeated("/c/1"));
        assert_eq!(post("/c/3", "y", "k"), Outcome::KeyReused);
        assert_eq!(post("/c/4", "x", "other"), Outcome::Created);
        assert_eq!(post("/d/1", "y", "k"), Outcome::Created);
        // Also when the object is gone.
        run(&store, delete("/c/1", Condition::default()));
        assert_eq!(post("/c/5", "x", "k"), repeated("/c/1"));
        assert_eq!(body(&store, "/c/5"), None);

        let what = Expiring::IdempotencyKeys;
        let before = to_millis(SystemTime::now()) + 1;
        assert!(!store.has_expired(what, 1).unwrap());
        assert!(store.has_expired(what, before).unwrap());
        run(&store, Command::Expire { what, before });
        assert!(!store.has_expired(what, before).unwrap());
        assert_eq!(post("/c/6", "y", "k"), Outcome::Created);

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
            assert!(
                list(&store, "/a/").objects.len() <= 2,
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
                    (true, Some(_), None) => Outcome::Created,
                    (true, Some(_), Some(_)) => Outcome::Replaced,
                    (true, None, None) => Outcome::NotFound,
                    (true, None, Some(_)) => Outcome::Deleted,
                };
                let command = match value {
                    Some(value) => put(&path, vec![value], condition(&guard)),
                    None => delete(&path, condition(&guard)),
                };
                prop_assert_eq!(&run(&store, command), &expected);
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
                let (feed, last) = feed(&store, collection);
                let actual: Vec<_> = feed
                    .into_iter()
                    .map(|change| match change.state {
                        State::Object(_, body) => (change.path, body, false),
                        State::Collection => (change.path, None, true),
                        State::Deleted => (change.path, None, false),
                    })
                    .collect();
                prop_assert_eq!(&actual, &expected);

                let listing = list(&store, collection);
                prop_assert_eq!(listing.revision, last);
                let mut existing: Vec<_> = expected
                    .into_iter()
                    .filter(|(_, body, is_collection)| body.is_some() || *is_collection)
                    .map(|(path, ..)| path)
                    .collect();
                existing.sort();
                prop_assert_eq!(listing.objects.into_values().collect::<Vec<_>>(), existing);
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
            steps in prop::collection::vec((0..12u8, 0..4usize, 0..3usize, 0..30u64), 1..80)
        ) {
            const COLLECTION: &str = "/c/";
            // Two are in the way of each other, and one is only seen as its collection.
            const PATHS: [&str; 4] = ["/c/0", "/c/1", "/c/1/x", "/c/2/x"];
            let directory = TempDir::new().unwrap();
            let store = Store::open(directory.path()).unwrap();
            let mut readers = vec![(BTreeSet::new(), Progress::default()); 3];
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
                    8 => {
                        // Begins from a listing.
                        let listing = list(&store, COLLECTION);
                        let progress = Progress { read: listing.revision, begun: 0 };
                        readers[reader] = (listing.objects.into_values().collect(), progress);
                    }
                    _ => {
                        read(&store, &mut readers[reader]);
                    }
                }
            }
            let objects: BTreeSet<String> =
                list(&store, COLLECTION).objects.into_values().collect();
            for reader in &mut readers {
                let mut steps = 0;
                while read(&store, reader) {
                    steps += 1;
                    prop_assert!(steps < 100, "the reader never gets to the end");
                }
                prop_assert_eq!(&reader.0, &objects);
            }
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
