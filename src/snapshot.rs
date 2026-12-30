//! The contents of a store at one moment, and how to send them to another server.
//!
//! A snapshot is sent as a series of rows. Each row is the number of its table, the sizes
//! of its key and value, and then the key and value as the database stores them. The last
//! row belongs to no table, so that the receiver can tell whether it got everything.

use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use redb::{
    Database, Key, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition, Value,
    WriteTransaction,
};

use crate::store::{
    BODIES, CHANGES, COLLECTIONS, DELETIONS, HORIZONS, KEY_TIMES, KEYS, NUMBERS, OBJECTS, POSITION,
    TOMBSTONES,
};

const END: u8 = 0xff;

/// Nothing in a store is larger than this, so a larger size means that the data is broken.
const LARGEST_VALUE: u32 = 128 * 1024 * 1024;

const FILE_NAME: &str = "incoming.redb";

pub struct Snapshot {
    // Fields are dropped in this order: the file is removed when nothing uses it.
    pub(crate) transaction: ReadTransaction,
    /// The file that a received snapshot is in. Others are just a view of the store.
    pub(crate) _file: Option<IncomingFile>,
}

pub(crate) struct IncomingFile {
    _database: Database,
    _file: RemoveOnDrop,
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Snapshot {
    pub fn position(&self) -> anyhow::Result<Option<Vec<u8>>> {
        let positions = self.transaction.open_table(POSITION)?;
        Ok(positions.get(())?.map(|position| position.value().to_vec()))
    }

    pub fn send(&self, output: impl Write) -> anyhow::Result<()> {
        let output = &mut BufWriter::with_capacity(256 * 1024, output);
        send(&self.transaction, 0, OBJECTS, output)?;
        send(&self.transaction, 1, BODIES, output)?;
        send(&self.transaction, 2, TOMBSTONES, output)?;
        send(&self.transaction, 3, CHANGES, output)?;
        send(&self.transaction, 4, NUMBERS, output)?;
        send(&self.transaction, 5, POSITION, output)?;
        send(&self.transaction, 6, DELETIONS, output)?;
        send(&self.transaction, 7, HORIZONS, output)?;
        send(&self.transaction, 8, KEYS, output)?;
        send(&self.transaction, 9, KEY_TIMES, output)?;
        send(&self.transaction, 10, COLLECTIONS, output)?;
        output.write_all(&[END])?;
        Ok(output.flush()?)
    }

    /// Reads a snapshot into a temporary file. There can only be one at a time.
    pub fn receive(directory: &Path, input: impl Read) -> anyhow::Result<Self> {
        let path = directory.join(FILE_NAME);
        remove_leftovers(directory)?;
        let file = RemoveOnDrop(path.clone());
        let database = Database::create(&path)?;
        let mut transaction = database.begin_write()?;
        // If the server crashes, it starts over, so there is no need to wait for the disk.
        transaction.set_durability(redb::Durability::None)?;
        {
            let mut objects = transaction.open_table(OBJECTS)?;
            let mut bodies = transaction.open_table(BODIES)?;
            let mut tombstones = transaction.open_table(TOMBSTONES)?;
            let mut changes = transaction.open_table(CHANGES)?;
            let mut numbers = transaction.open_table(NUMBERS)?;
            let mut position = transaction.open_table(POSITION)?;
            let mut deletions = transaction.open_table(DELETIONS)?;
            let mut horizons = transaction.open_table(HORIZONS)?;
            let mut keys = transaction.open_table(KEYS)?;
            let mut key_times = transaction.open_table(KEY_TIMES)?;
            let mut collections = transaction.open_table(COLLECTIONS)?;
            let input = &mut BufReader::with_capacity(256 * 1024, input);
            loop {
                let table = u8::from_le_bytes(read_array(input)?);
                if table == END {
                    break;
                }
                let key = read_value(input)?;
                let value = read_value(input)?;
                match table {
                    0 => insert(&mut objects, &key, &value)?,
                    1 => insert(&mut bodies, &key, &value)?,
                    2 => insert(&mut tombstones, &key, &value)?,
                    3 => insert(&mut changes, &key, &value)?,
                    4 => insert(&mut numbers, &key, &value)?,
                    5 => insert(&mut position, &key, &value)?,
                    6 => insert(&mut deletions, &key, &value)?,
                    7 => insert(&mut horizons, &key, &value)?,
                    8 => insert(&mut keys, &key, &value)?,
                    9 => insert(&mut key_times, &key, &value)?,
                    10 => insert(&mut collections, &key, &value)?,
                    _ => anyhow::bail!("there is no table {table}"),
                }
            }
        }
        transaction.commit()?;
        Ok(Self {
            transaction: database.begin_read()?,
            _file: Some(IncomingFile {
                _database: database,
                _file: file,
            }),
        })
    }
}

/// Removes what a crash may have left behind.
pub fn remove_leftovers(directory: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(directory.join(FILE_NAME)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn send<K: Key + 'static, V: Value + 'static>(
    source: &ReadTransaction,
    number: u8,
    table: TableDefinition<K, V>,
    output: &mut impl Write,
) -> anyhow::Result<()> {
    for row in source.open_table(table)?.iter()? {
        let (key, value) = row?;
        let (key, value) = (key.value(), value.value());
        let (key, value) = (K::as_bytes(&key), V::as_bytes(&value));
        output.write_all(&[number])?;
        for part in [key.as_ref(), value.as_ref()] {
            output.write_all(&u32::try_from(part.len())?.to_le_bytes())?;
            output.write_all(part)?;
        }
    }
    Ok(())
}

fn insert<K: Key + 'static, V: Value + 'static>(
    table: &mut redb::Table<K, V>,
    key: &[u8],
    value: &[u8],
) -> anyhow::Result<()> {
    table.insert(K::from_bytes(key), V::from_bytes(value))?;
    Ok(())
}

fn read_array<const SIZE: usize>(input: &mut impl Read) -> anyhow::Result<[u8; SIZE]> {
    let mut array = [0; SIZE];
    input
        .read_exact(&mut array)
        .context("the snapshot is incomplete")?;
    Ok(array)
}

fn read_value(input: &mut impl Read) -> anyhow::Result<Vec<u8>> {
    let size = u32::from_le_bytes(read_array(input)?);
    anyhow::ensure!(size <= LARGEST_VALUE, "the snapshot is broken");
    let mut value = vec![0; size as usize];
    input
        .read_exact(&mut value)
        .context("the snapshot is incomplete")?;
    Ok(value)
}

/// Makes a table equal to the one in a snapshot.
pub(crate) fn replace<K: Key + 'static, V: Value + 'static>(
    source: &ReadTransaction,
    target: &WriteTransaction,
    table: TableDefinition<K, V>,
) -> anyhow::Result<()> {
    target.delete_table(table)?;
    let mut copy = target.open_table(table)?;
    for entry in source.open_table(table)?.iter()? {
        let (key, value) = entry?;
        copy.insert(key.value(), value.value())?;
    }
    Ok(())
}
