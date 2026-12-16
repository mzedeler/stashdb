//! What is kept on disk.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::ops::RangeInclusive;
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
use crate::object::Metadata;
use crate::snapshot::{Snapshot, replace};
use crate::target::collection_of;

/// Path to encoded [`Record`].
pub(crate) const OBJECTS: TableDefinition<&str, &[u8]> = TableDefinition::new("objects");
/// Path to body. Separate, so that looking at metadata doesn't load the body.
pub(crate) const BODIES: TableDefinition<&str, &[u8]> = TableDefinition::new("bodies");

/// Path to the revision of its deletion, for objects that have been deleted.
pub(crate) const TOMBSTONES: TableDefinition<&str, u64> = TableDefinition::new("tombstones");
/// Collection and revision to the path that changed. Each path appears once, at its
/// latest revision. It is either in `OBJECTS` or in `TOMBSTONES`.
pub(crate) const CHANGES: TableDefinition<(&str, u64), &str> = TableDefinition::new("changes");
/// Single numbers, by name.
pub(crate) const NUMBERS: TableDefinition<&str, u64> = TableDefinition::new("numbers");
/// The revision of the latest change to anything.
const REVISION: &str = "revision";
/// Which version of this layout the file uses.
const FORMAT: &str = "format";
const CURRENT_FORMAT: u64 = 4;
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
    },
    Delete {
        path: String,
        condition: Condition,
    },
}

/// Leaves out the body, because commands end up in log messages.
impl fmt::Display for Command {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Put { path, body, .. } => {
                write!(formatter, "PUT {path} ({} bytes)", body.len())
            }
            Command::Delete { path, .. } => write!(formatter, "DELETE {path}"),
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
            Command::Delete { .. } => 0,
        }
    }

    /// Sets the time of the change. The server that leads decides about it, so that one
    /// clock counts.
    pub fn set_time(&mut self, time: SystemTime) {
        if let Command::Put { metadata, .. } = self {
            metadata.set_modified(time);
        }
    }

    fn path(&self) -> &str {
        match self {
            Command::Put { path, .. } | Command::Delete { path, .. } => path,
        }
    }

    fn condition(&self) -> &Condition {
        match self {
            Command::Put { condition, .. } | Command::Delete { condition, .. } => condition,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    /// There was no command, only an entry that Raft needs for itself.
    Nothing,
    Created,
    Replaced,
    Deleted,
    NotFound,
    ConditionFailed,
}

#[derive(Serialize, Deserialize)]
struct Record {
    revision: u64,
    metadata: Metadata,
}

/// An entry in the feed of a collection.
#[derive(Debug, PartialEq, Eq)]
pub struct Change {
    pub revision: u64,
    pub path: String,
    /// The object as it is now, or nothing if it was deleted.
    pub object: Option<(Metadata, Option<Bytes>)>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Listing {
    /// Following the feed from here gives everything that isn't in the listing.
    pub revision: u64,
    /// Paths by name within the collection.
    pub objects: BTreeMap<String, String>,
}

pub struct Store {
    database: Database,
    news: broadcast::Sender<Arc<str>>,
}

impl Store {
    /// Opens the store in an existing directory, creating it if it's empty.
    pub fn open(directory: &Path) -> anyhow::Result<Self> {
        let file = directory.join("stashdb.redb");
        let database = Database::builder()
            .set_cache_size(CACHE_SIZE)
            .create(&file)
            .with_context(|| format!("can't open the database {}", file.display()))?;
        // A new file can disappear in a power failure unless its directory is synced.
        File::open(directory)?.sync_all()?;

        let store = Self {
            database,
            news: broadcast::Sender::new(NEWS_CAPACITY),
        };
        let transaction = store.begin()?;
        let is_new = transaction.list_tables()?.next().is_none();
        {
            let mut numbers = transaction.open_table(NUMBERS)?;
            if is_new {
                numbers.insert(FORMAT, CURRENT_FORMAT)?;
            }
            let format = numbers.get(FORMAT)?.map(|format| format.value());
            anyhow::ensure!(
                format == Some(CURRENT_FORMAT),
                "{} was written by a different version of stashdb, which this one can't read",
                file.display()
            );
        }
        transaction.open_table(OBJECTS)?;
        transaction.open_table(BODIES)?;
        transaction.open_table(TOMBSTONES)?;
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
            let outcome = apply(&transaction, command)?;
            if matches!(
                outcome,
                Outcome::Created | Outcome::Replaced | Outcome::Deleted
            ) {
                changed.insert(collection_of(command.path()));
            }
            outcomes.push(outcome);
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
        replace(source, &target, TOMBSTONES)?;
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

    /// Returns the first change in a collection after a revision, if there is one.
    pub fn next_change(
        &self,
        collection: &str,
        after: u64,
        with_body: bool,
    ) -> anyhow::Result<Option<Change>> {
        let transaction = self.database.begin_read()?;
        let changes = transaction.open_table(CHANGES)?;
        let Some(entry) = changes.range(revisions(collection, after))?.next() else {
            return Ok(None);
        };
        let (key, path) = entry?;
        let path = path.value().to_owned();
        Ok(Some(Change {
            revision: key.value().1,
            object: read_object(&transaction, &path, |_| with_body)?,
            path,
        }))
    }

    /// Returns the objects in a collection, leaving out deleted ones.
    pub fn list(&self, collection: &str) -> anyhow::Result<Listing> {
        let transaction = self.database.begin_read()?;
        let changes = transaction.open_table(CHANGES)?;
        let tombstones = transaction.open_table(TOMBSTONES)?;
        let mut listing = Listing {
            revision: 0,
            objects: BTreeMap::new(),
        };
        for entry in changes.range(revisions(collection, 0))? {
            let (key, path) = entry?;
            let path = path.value();
            listing.revision = key.value().1;
            if tombstones.get(path)?.is_none() {
                let name = path[collection.len()..].to_owned();
                listing.objects.insert(name, path.to_owned());
            }
        }
        Ok(listing)
    }

    /// A collection exists if it has ever had children, or if there is an object of the
    /// same name. The root always exists.
    pub fn collection_exists(&self, collection: &str) -> anyhow::Result<bool> {
        let transaction = self.database.begin_read()?;
        let changes = transaction.open_table(CHANGES)?;
        let objects = transaction.open_table(OBJECTS)?;
        let owner = collection.strip_suffix('/').unwrap_or(collection);
        Ok(owner.is_empty()
            || changes.range(revisions(collection, 0))?.next().is_some()
            || objects.get(owner)?.is_some())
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

/// The keys in `CHANGES` of a collection's changes after a revision.
fn revisions(collection: &str, after: u64) -> RangeInclusive<(&str, u64)> {
    (collection, after.saturating_add(1))..=(collection, u64::MAX)
}

fn decode(encoded: &[u8]) -> anyhow::Result<Record> {
    postcard::from_bytes(encoded).context("can't decode metadata")
}

fn apply(transaction: &WriteTransaction, command: &Command) -> anyhow::Result<Outcome> {
    let mut objects = transaction.open_table(OBJECTS)?;
    let mut bodies = transaction.open_table(BODIES)?;
    let mut tombstones = transaction.open_table(TOMBSTONES)?;
    let path = command.path();

    let current = objects
        .get(path)?
        .map(|encoded| decode(encoded.value()))
        .transpose()?;
    let etag = current.as_ref().map(|record| record.metadata.etag.as_str());
    if !command.condition().holds(etag) {
        return Ok(Outcome::ConditionFailed);
    }

    let previous = match &current {
        Some(record) => Some(record.revision),
        None => tombstones.get(path)?.map(|revision| revision.value()),
    };
    match command {
        Command::Put { metadata, body, .. } => {
            let revision = record_change(transaction, path, previous)?;
            let encoded = postcard::to_stdvec(&Record {
                revision,
                metadata: metadata.clone(),
            })?;
            objects.insert(path, encoded.as_slice())?;
            bodies.insert(path, body.as_ref())?;
            tombstones.remove(path)?;
            Ok(match current {
                None => Outcome::Created,
                Some(_) => Outcome::Replaced,
            })
        }
        Command::Delete { .. } => {
            if current.is_none() {
                return Ok(Outcome::NotFound);
            }
            let revision = record_change(transaction, path, previous)?;
            objects.remove(path)?;
            bodies.remove(path)?;
            tombstones.insert(path, revision)?;
            Ok(Outcome::Deleted)
        }
    }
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
    }
    changes.insert((collection, revision), path)?;
    Ok(revision)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::SystemTime;

    use proptest::prelude::*;
    use redb::ReadableTableMetadata;
    use tempfile::TempDir;

    use super::*;
    use crate::condition::{Tag, Tags};
    use crate::object::StoredHeaders;

    fn put(path: &str, body: impl Into<Bytes>, condition: Condition) -> Command {
        let body = body.into();
        Command::Put {
            path: path.to_owned(),
            metadata: Metadata::new(StoredHeaders::default(), &body, SystemTime::now()),
            body,
            condition,
        }
    }

    fn delete(path: &str, condition: Condition) -> Command {
        Command::Delete {
            path: path.to_owned(),
            condition,
        }
    }

    fn run(store: &Store, command: Command) -> Outcome {
        store.apply(&[command], b"").unwrap()[0]
    }

    fn body(store: &Store, path: &str) -> Option<Bytes> {
        let (metadata, body) = store.get(path, |_| true).unwrap()?;
        let body = body.unwrap();
        assert_eq!(metadata.length(), body.len() as u64);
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
        loop {
            let last = feed.last().map_or(0, |change| change.revision);
            match store.next_change(collection, last, true).unwrap() {
                Some(change) => feed.push(change),
                None => return feed,
            }
        }
    }

    #[test]
    fn files_of_another_format_are_refused() {
        let directory = TempDir::new().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let transaction = store.begin().unwrap();
        transaction
            .open_table(NUMBERS)
            .unwrap()
            .insert(FORMAT, CURRENT_FORMAT + 1)
            .unwrap();
        transaction.commit().unwrap();
        drop(store);
        let error = Store::open(directory.path()).err().unwrap().to_string();
        assert!(error.contains("different version"), "{error}");
    }

    /// Objects on several levels, some on top of a collection.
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
                prop_assert_eq!(run(&store, command), expected);
                if allowed && expected != Outcome::NotFound {
                    changed.retain(|other| *other != path);
                    changed.push(path.clone());
                    match value {
                        Some(value) => model.insert(path, value),
                        None => model.remove(&path),
                    };
                }
            }

            let expected_body = |path: &str| model.get(path).map(|value| Bytes::from(vec![*value]));
            for path in PATHS {
                prop_assert_eq!(body(&store, path), expected_body(path));
            }
            for collection in ["/", "/a/", "/a/b/", "/b/"] {
                let expected: Vec<_> = changed
                    .iter()
                    .filter(|path| collection_of(path) == collection)
                    .map(|path| (path.clone(), expected_body(path)))
                    .collect();
                let feed = feed(&store, collection);
                let last = feed.last().map_or(0, |change| change.revision);
                let actual: Vec<_> = feed
                    .into_iter()
                    .map(|change| (change.path, change.object.map(|(_, body)| body.unwrap())))
                    .collect();
                prop_assert_eq!(&actual, &expected);

                let listing = store.list(collection).unwrap();
                prop_assert_eq!(listing.revision, last);
                let mut live: Vec<_> = expected
                    .into_iter()
                    .filter_map(|(path, body)| body.map(|_| path))
                    .collect();
                live.sort();
                prop_assert_eq!(listing.objects.into_values().collect::<Vec<_>>(), live);
            }
            let transaction = store.database.begin_read().unwrap();
            let bodies = transaction.open_table(BODIES).unwrap();
            prop_assert_eq!(bodies.len().unwrap(), model.len() as u64);
        }
    }
}
