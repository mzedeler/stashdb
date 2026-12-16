//! What is kept on disk.

use std::fs::File;
use std::path::Path;

use anyhow::Context;
use axum::body::Bytes;
use redb::{
    Database, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction,
};

use crate::condition::Condition;
use crate::object::Metadata;

/// Path to encoded [`Metadata`].
const OBJECTS: TableDefinition<&str, &[u8]> = TableDefinition::new("objects");
/// Path to body. Separate, so that looking at metadata doesn't load the body.
const BODIES: TableDefinition<&str, &[u8]> = TableDefinition::new("bodies");

/// Memory for recently used parts of the database.
const CACHE_SIZE: usize = 256 * 1024 * 1024;

/// A change to the store. Commands hold everything that decides their outcome, such as
/// the time, so that applying them gives the same result on every server.
#[derive(Debug, Clone)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Created,
    Replaced,
    Deleted,
    NotFound,
    ConditionFailed,
}

pub struct Store {
    database: Database,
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

        let store = Self { database };
        let transaction = store.begin()?;
        transaction.open_table(OBJECTS)?;
        transaction.open_table(BODIES)?;
        transaction.commit()?;
        Ok(store)
    }

    /// Carries out a command. All changes go through here. When this returns, the change
    /// is on disk.
    pub fn apply(&self, command: &Command) -> anyhow::Result<Outcome> {
        let transaction = self.begin()?;
        let outcome = apply(&transaction, command)?;
        match outcome {
            Outcome::Created | Outcome::Replaced | Outcome::Deleted => transaction.commit()?,
            Outcome::NotFound | Outcome::ConditionFailed => transaction.abort()?,
        }
        Ok(outcome)
    }

    /// Returns an object if it exists. `wants_body` decides from the metadata whether to
    /// load the body too. Both come from the same version of the object.
    pub fn get(
        &self,
        path: &str,
        wants_body: impl FnOnce(&Metadata) -> bool,
    ) -> anyhow::Result<Option<(Metadata, Option<Bytes>)>> {
        let transaction = self.database.begin_read()?;
        let Some(metadata) = read_metadata(&transaction, path)? else {
            return Ok(None);
        };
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

    fn begin(&self) -> anyhow::Result<WriteTransaction> {
        let mut transaction = self.database.begin_write()?;
        // Makes commits a little slower. Without it, opening the database after a crash
        // means reading all of it, which could keep a large server down for minutes.
        transaction.set_quick_repair(true);
        Ok(transaction)
    }
}

fn read_metadata(transaction: &ReadTransaction, path: &str) -> anyhow::Result<Option<Metadata>> {
    let objects = transaction.open_table(OBJECTS)?;
    let encoded = objects.get(path)?;
    encoded.map(|encoded| decode(encoded.value())).transpose()
}

fn decode(encoded: &[u8]) -> anyhow::Result<Metadata> {
    postcard::from_bytes(encoded).context("can't decode metadata")
}

fn apply(transaction: &WriteTransaction, command: &Command) -> anyhow::Result<Outcome> {
    let mut objects = transaction.open_table(OBJECTS)?;
    let mut bodies = transaction.open_table(BODIES)?;

    let (Command::Put {
        path, condition, ..
    }
    | Command::Delete { path, condition }) = command;

    let current = objects
        .get(path.as_str())?
        .map(|encoded| decode(encoded.value()))
        .transpose()?;
    if !condition.holds(current.as_ref().map(|metadata| metadata.etag.as_str())) {
        return Ok(Outcome::ConditionFailed);
    }

    match command {
        Command::Put {
            path,
            metadata,
            body,
            ..
        } => {
            let encoded = postcard::to_stdvec(metadata)?;
            objects.insert(path.as_str(), encoded.as_slice())?;
            bodies.insert(path.as_str(), body.as_ref())?;
            Ok(match current {
                None => Outcome::Created,
                Some(_) => Outcome::Replaced,
            })
        }
        Command::Delete { path, .. } => {
            if current.is_none() {
                return Ok(Outcome::NotFound);
            }
            objects.remove(path.as_str())?;
            bodies.remove(path.as_str())?;
            Ok(Outcome::Deleted)
        }
    }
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
        store
            .apply(&put("/a", "hello", Condition::default()))
            .unwrap();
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
            store
                .apply(&put("/a", vec![round; 1024 * 1024], Condition::default()))
                .unwrap();
        }
        let size = std::fs::metadata(directory.path().join("stashdb.redb"))
            .unwrap()
            .len();
        assert!(size < 20 * 1024 * 1024, "the file grew to {size} bytes");
    }

    #[derive(Debug, Clone)]
    enum Step {
        Put(u8, u8, Guard),
        Delete(u8, Guard),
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
            6 => (0..4u8, 0..3u8, guard()).prop_map(|(path, body, guard)| Step::Put(path, body, guard)),
            4 => (0..4u8, guard()).prop_map(|(path, guard)| Step::Delete(path, guard)),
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

        /// Any sequence of commands does what it would do to a plain map.
        #[test]
        fn behaves_like_a_map(steps in steps()) {
            let directory = TempDir::new().unwrap();
            let mut store = Store::open(directory.path()).unwrap();
            let mut model: HashMap<String, u8> = HashMap::new();

            for step in steps {
                let (path, value, guard) = match step {
                    Step::Put(path, value, guard) => (format!("/{path}"), Some(value), guard),
                    Step::Delete(path, guard) => (format!("/{path}"), None, guard),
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
                prop_assert_eq!(store.apply(&command).unwrap(), expected);
                if allowed {
                    match value {
                        Some(value) => model.insert(path, value),
                        None => model.remove(&path),
                    };
                }
            }

            for path in 0..4u8 {
                let path = format!("/{path}");
                let expected = model.get(&path).map(|value| Bytes::from(vec![*value]));
                prop_assert_eq!(body(&store, &path), expected);
            }
            let transaction = store.database.begin_read().unwrap();
            let bodies = transaction.open_table(BODIES).unwrap();
            prop_assert_eq!(bodies.len().unwrap(), model.len() as u64);
        }
    }
}
