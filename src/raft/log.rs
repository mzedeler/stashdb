//! The Raft log, in a database of its own.
//!
//! A thread does all the writing, so that Raft can send heartbeats while a large body is on
//! its way to the disk. Entries can be read as soon as they are handed to the thread.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::fs::File;
use std::io;
use std::ops::{Bound, RangeBounds};
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};

use anyhow::Context;
use openraft::alias::{EntryOf, LeaderIdOf, LogIdOf, MembershipOf, VoteOf};
use openraft::storage::{IOFlushed, LogState, RaftLogReader, RaftLogStorage};
use openraft::vote::RaftLeaderIdExt;
use openraft::{EntryPayload, Membership, OptionalSend};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::{oneshot, watch};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use super::{Member, Types};

type Entry = EntryOf<Types>;
type LogId = LogIdOf<Types>;
type Vote = VoteOf<Types>;

/// Index to encoded entry.
const ENTRIES: TableDefinition<u64, &[u8]> = TableDefinition::new("entries");
/// Index to the ID and the encoded size of the entry, to avoid reading bodies.
const SUMMARIES: TableDefinition<u64, &[u8]> = TableDefinition::new("summaries");
/// Single values, by name.
const VALUES: TableDefinition<&str, &[u8]> = TableDefinition::new("values");
const VOTE: &str = "vote";
/// The last entry that was removed from the beginning of the log.
const PURGED: &str = "purged";
/// Made up when the log is created. Tells this log from a new, empty one.
const INSTANCE: &str = "instance";
/// The instance before the server was separated from its cluster.
const FORMER_INSTANCE: &str = "former instance";

const CACHE_SIZE: usize = 64 * 1024 * 1024;

/// How much to read at once when sending entries to other servers.
const READ_SIZE: usize = 4 * 1024 * 1024;

/// How much to write in one transaction, unless a single entry is larger.
const WRITE_SIZE: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct Log {
    database: Arc<Database>,
    /// Entries that are not on disk yet.
    unwritten: Arc<Mutex<BTreeMap<u64, Entry>>>,
    writer: mpsc::Sender<Job>,
    size: Arc<watch::Sender<Size>>,
    instance: Uuid,
}

/// A size of the log, or a limit on it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Size {
    pub entries: u64,
    pub bytes: u64,
}

impl Size {
    fn exceeds(self, limit: Size) -> bool {
        self.entries > limit.entries || self.bytes > limit.bytes
    }
}

#[derive(Debug)]
pub struct Contents {
    pub purged: Option<LogId>,
    /// The last entry, also if it has been purged.
    pub last: Option<LogId>,
}

enum Job {
    Append(Vec<Entry>, IOFlushed<Types>),
    Change(Change, oneshot::Sender<anyhow::Result<()>>),
}

/// Changes the log, and returns the size of what it removed.
type Change = Box<dyn FnOnce(&WriteTransaction) -> anyhow::Result<Size> + Send>;

impl Log {
    pub fn open(directory: &Path) -> anyhow::Result<Self> {
        let file = directory.join("log.redb");
        let database = Database::builder()
            .set_cache_size(CACHE_SIZE)
            .create(&file)
            .with_context(|| format!("can't open the log {}", file.display()))?;
        File::open(directory)?.sync_all()?;

        let transaction = begin(&database)?;
        transaction.open_table(ENTRIES)?;
        let mut size = Size::default();
        for summary in transaction.open_table(SUMMARIES)?.iter()? {
            let (_, bytes): (LogId, u64) = decode(summary?.1.value())?;
            size.entries += 1;
            size.bytes += bytes;
        }
        let instance = read(&transaction.open_table(VALUES)?, INSTANCE)?;
        let instance = match instance {
            Some(instance) => instance,
            None => {
                let instance = Uuid::new_v4();
                write(&transaction, INSTANCE, &instance)?;
                instance
            }
        };
        transaction.commit()?;

        let database = Arc::new(database);
        let unwritten = Arc::default();
        let size = Arc::new(watch::Sender::new(size));
        let (writer, jobs) = mpsc::channel();
        let thread = Writer {
            database: Arc::clone(&database),
            unwritten: Arc::clone(&unwritten),
            size: Arc::clone(&size),
            jobs,
        };
        std::thread::Builder::new()
            .name("log".to_owned())
            .spawn(move || thread.run())?;
        Ok(Self {
            database,
            unwritten,
            writer,
            size,
            instance,
        })
    }

    pub fn instance(&self) -> Uuid {
        self.instance
    }

    /// Whether the log had another instance before. The store may not know about the new one yet.
    pub fn was(&self, instance: Uuid) -> anyhow::Result<bool> {
        let transaction = self.database.begin_read()?;
        let former: Option<Uuid> = read(&transaction.open_table(VALUES)?, FORMER_INSTANCE)?;
        Ok(former == Some(instance))
    }

    /// The last membership that is in the log, if any.
    pub fn last_membership(&self) -> anyhow::Result<Option<MembershipOf<Types>>> {
        let transaction = self.database.begin_read()?;
        for entry in transaction.open_table(ENTRIES)?.iter()?.rev() {
            let entry: Entry = decode(entry?.1.value())?;
            if let EntryPayload::Membership(membership) = entry.payload {
                return Ok(Some(membership));
            }
        }
        Ok(None)
    }

    /// Adds an entry that makes a server the only member, as if the others had agreed. The log
    /// gets a new instance, so that the others can't take it for the server they knew. That
    /// keeps them from changing it if they come back. Returns the instance.
    pub fn begin_alone(
        &self,
        server: u64,
        mut member: Member,
        applied: Option<LogId>,
    ) -> anyhow::Result<Uuid> {
        let instance = Uuid::new_v4();
        member.instance = instance;
        let last = self.contents()?.last;
        let transaction = begin(&self.database)?;
        if let Some(applied) = applied.filter(|_| applied > last) {
            // The store has just been copied from another server. What the log has is older.
            write(&transaction, PURGED, &applied)?;
            remove(&transaction, ..=applied.index)?;
        }
        let last = last.max(applied).context("the log is empty")?;
        let vote: Option<Vote> = read(&transaction.open_table(VALUES)?, VOTE)?;
        let term = vote.map_or(0, |vote| vote.leader_id().term);
        let term = term.max(last.committed_leader_id().term) + 1;
        let vote = Vote::new(term, server);
        let id = LogId::new(
            LeaderIdOf::<Types>::new_committed(term, server),
            last.index + 1,
        );
        let membership = Membership::new(
            vec![BTreeSet::from([server])],
            BTreeMap::from([(server, member)]),
        )?;
        let entry = Entry {
            log_id: id,
            payload: EntryPayload::Membership(membership),
        };
        let encoded = postcard::to_stdvec(&entry)?;
        let summary = postcard::to_stdvec(&(id, encoded.len() as u64))?;
        transaction
            .open_table(ENTRIES)?
            .insert(id.index, encoded.as_slice())?;
        transaction
            .open_table(SUMMARIES)?
            .insert(id.index, summary.as_slice())?;
        write(&transaction, VOTE, &vote)?;
        write(&transaction, FORMER_INSTANCE, &self.instance)?;
        write(&transaction, INSTANCE, &instance)?;
        transaction.commit()?;
        Ok(instance)
    }

    /// What is on disk.
    pub fn contents(&self) -> anyhow::Result<Contents> {
        let transaction = self.database.begin_read()?;
        let purged: Option<LogId> = read(&transaction.open_table(VALUES)?, PURGED)?;
        let last = transaction
            .open_table(SUMMARIES)?
            .last()?
            .map(|(_, summary)| decode::<(LogId, u64)>(summary.value()))
            .transpose()?
            .map(|(id, _)| id);
        Ok(Contents {
            purged,
            last: last.or(purged),
        })
    }

    /// Waits until the log grows while being larger than a limit.
    pub async fn exceeds(&self, limit: Size) {
        let mut size = self.size.subscribe();
        loop {
            size.changed().await.expect("`self` has the sender");
            if size.borrow_and_update().exceeds(limit) {
                return;
            }
        }
    }

    /// The last entry that has to be removed to get the log within a limit.
    pub fn surplus(&self, limit: Size) -> anyhow::Result<Option<u64>> {
        let transaction = self.database.begin_read()?;
        let mut size = Size::default();
        for summary in transaction.open_table(SUMMARIES)?.iter()?.rev() {
            let (index, summary) = summary?;
            let (_, bytes): (LogId, u64) = decode(summary.value())?;
            size.entries += 1;
            size.bytes += bytes;
            if size.exceeds(limit) {
                return Ok(Some(index.value()));
            }
        }
        Ok(None)
    }

    /// Changes the log after everything that was asked for earlier. The change is on disk
    /// when this returns.
    async fn change(
        &self,
        change: impl FnOnce(&WriteTransaction) -> anyhow::Result<Size> + Send + 'static,
    ) -> io::Result<()> {
        let (done, result) = oneshot::channel();
        self.writer
            .send(Job::Change(Box::new(change), done))
            .map_err(|_| io::Error::other("the log has stopped"))?;
        result
            .await
            .map_err(io::Error::other)?
            .map_err(io::Error::other)
    }

    /// Reads entries, stopping early after `max_size` bytes but not before the first.
    async fn entries(
        &self,
        range: impl RangeBounds<u64>,
        max_size: usize,
    ) -> io::Result<Vec<Entry>> {
        let range = (range.start_bound().cloned(), range.end_bound().cloned());
        if is_empty(range) {
            return Ok(Vec::new());
        }
        // First the entries in memory, then the disk: an entry that moves from one to the
        // other meanwhile is found twice, but never missed.
        let unwritten: Vec<(u64, Entry)> = self
            .unwritten
            .lock()
            .unwrap()
            .range(range)
            .map(|(index, entry)| (*index, entry.clone()))
            .collect();
        let start = match range.0 {
            Bound::Included(start) => Some(start),
            Bound::Excluded(start) => Some(start + 1),
            Bound::Unbounded => None,
        };
        // New entries are read all the time, and are usually still in memory.
        if let (Some((first, _)), Some(start)) = (unwritten.first(), start)
            && *first == start
        {
            return Ok(limit_size(unwritten, max_size));
        }

        let database = Arc::clone(&self.database);
        spawn_blocking(move || {
            let transaction = database.begin_read()?;
            let mut entries = Vec::new();
            let mut size = 0;
            for item in transaction.open_table(ENTRIES)?.range(range)? {
                let (index, entry) = item?;
                if unwritten
                    .first()
                    .is_some_and(|(first, _)| index.value() >= *first)
                {
                    break;
                }
                size += entry.value().len();
                if size > max_size && !entries.is_empty() {
                    return Ok(entries);
                }
                entries.push(decode(entry.value())?);
            }
            entries.extend(unwritten.into_iter().map(|(_, entry)| entry));
            anyhow::Ok(entries)
        })
        .await?
        .map_err(io::Error::other)
    }
}

fn limit_size(entries: Vec<(u64, Entry)>, max_size: usize) -> Vec<Entry> {
    let mut size = 0;
    entries
        .into_iter()
        .enumerate()
        .take_while(|(number, (_, entry))| {
            size += memory(entry);
            *number == 0 || size <= max_size
        })
        .map(|(_, (_, entry))| entry)
        .collect()
}

/// Roughly how large an entry is.
fn memory(entry: &Entry) -> usize {
    match &entry.payload {
        openraft::EntryPayload::Normal(command) => command.size() + 100,
        _ => 100,
    }
}

/// The thread that writes.
struct Writer {
    database: Arc<Database>,
    unwritten: Arc<Mutex<BTreeMap<u64, Entry>>>,
    size: Arc<watch::Sender<Size>>,
    jobs: mpsc::Receiver<Job>,
}

impl Writer {
    /// Works until the log is dropped.
    fn run(self) {
        let mut next = None;
        while let Some(job) = next.take().or_else(|| self.jobs.recv().ok()) {
            match job {
                Job::Change(change, done) => {
                    let _ = done.send(self.change(change));
                }
                Job::Append(mut entries, callback) => {
                    // Whatever came in during the previous write goes into one transaction.
                    let mut callbacks = vec![callback];
                    let mut size: usize = entries.iter().map(memory).sum();
                    while size < WRITE_SIZE {
                        match self.jobs.try_recv() {
                            Ok(Job::Append(more, callback)) => {
                                size += more.iter().map(memory).sum::<usize>();
                                entries.extend(more);
                                callbacks.push(callback);
                            }
                            Ok(other) => {
                                next = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    let result = self.append(&entries);
                    if let Err(error) = &result {
                        tracing::error!("can't write the log: {error:#}");
                    }
                    for callback in callbacks {
                        callback.io_completed(match &result {
                            Ok(()) => Ok(()),
                            Err(error) => Err(io::Error::other(format!("{error:#}"))),
                        });
                    }
                }
            }
        }
    }

    fn change(&self, change: Change) -> anyhow::Result<()> {
        let transaction = begin(&self.database)?;
        let removed = change(&transaction)?;
        transaction.commit()?;
        self.size.send_if_modified(|size| {
            size.entries -= removed.entries;
            size.bytes -= removed.bytes;
            false // Only growth is interesting.
        });
        Ok(())
    }

    fn append(&self, entries: &[Entry]) -> anyhow::Result<()> {
        let transaction = begin(&self.database)?;
        let mut added = Size::default();
        {
            let mut table = transaction.open_table(ENTRIES)?;
            let mut summaries = transaction.open_table(SUMMARIES)?;
            for entry in entries {
                let encoded = postcard::to_stdvec(entry)?;
                let bytes = encoded.len() as u64;
                let index = entry.log_id.index;
                table.insert(index, encoded.as_slice())?;
                let summary = postcard::to_stdvec(&(entry.log_id, bytes))?;
                let replaced = summaries.insert(index, summary.as_slice())?;
                anyhow::ensure!(replaced.is_none(), "entry {index} was already in the log");
                added.entries += 1;
                added.bytes += bytes;
            }
        }
        transaction.commit()?;
        let mut unwritten = self.unwritten.lock().unwrap();
        for entry in entries {
            unwritten.remove(&entry.log_id.index);
        }
        drop(unwritten);
        self.size.send_modify(|size| {
            size.entries += added.entries;
            size.bytes += added.bytes;
        });
        Ok(())
    }
}

fn begin(database: &Database) -> anyhow::Result<WriteTransaction> {
    let mut transaction = database.begin_write()?;
    // Makes opening the log fast after a crash, however large it is.
    transaction.set_quick_repair(true);
    Ok(transaction)
}

/// The database fails on ranges that end before they start.
fn is_empty(range: (Bound<u64>, Bound<u64>)) -> bool {
    match range {
        (Bound::Included(start), Bound::Excluded(end)) => start >= end,
        (Bound::Included(start), Bound::Included(end)) => start > end,
        (Bound::Excluded(start), Bound::Excluded(end) | Bound::Included(end)) => start >= end,
        _ => false,
    }
}

fn decode<T: DeserializeOwned>(encoded: &[u8]) -> anyhow::Result<T> {
    postcard::from_bytes(encoded).context("can't decode the log")
}

fn read<T: DeserializeOwned>(
    values: &impl ReadableTable<&'static str, &'static [u8]>,
    name: &str,
) -> anyhow::Result<Option<T>> {
    values
        .get(name)?
        .map(|value| decode(value.value()))
        .transpose()
}

fn write<T: Serialize>(
    transaction: &WriteTransaction,
    name: &str,
    value: &T,
) -> anyhow::Result<()> {
    let encoded = postcard::to_stdvec(value)?;
    transaction
        .open_table(VALUES)?
        .insert(name, encoded.as_slice())?;
    Ok(())
}

/// Removes entries and returns their size.
fn remove(transaction: &WriteTransaction, range: impl RangeBounds<u64>) -> anyhow::Result<Size> {
    let range = (range.start_bound().cloned(), range.end_bound().cloned());
    let mut removed = Size::default();
    let mut entries = transaction.open_table(ENTRIES)?;
    let mut summaries = transaction.open_table(SUMMARIES)?;
    for summary in summaries.extract_if(range, |_, _| true)? {
        let (index, summary) = summary?;
        let (_, bytes): (LogId, u64) = decode(summary.value())?;
        entries.remove(index.value())?;
        removed.entries += 1;
        removed.bytes += bytes;
    }
    Ok(removed)
}

impl RaftLogReader<Types> for Log {
    async fn try_get_log_entries<R>(&mut self, range: R) -> io::Result<Vec<Entry>>
    where
        R: RangeBounds<u64> + Clone + Debug + OptionalSend,
    {
        self.entries(range, usize::MAX).await
    }

    async fn limited_get_log_entries(&mut self, start: u64, end: u64) -> io::Result<Vec<Entry>> {
        self.entries(start..end, READ_SIZE).await
    }

    async fn read_vote(&mut self) -> io::Result<Option<Vote>> {
        let database = Arc::clone(&self.database);
        spawn_blocking(move || read(&database.begin_read()?.open_table(VALUES)?, VOTE))
            .await?
            .map_err(io::Error::other)
    }
}

impl RaftLogStorage<Types> for Log {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> io::Result<LogState<Types>> {
        let log = self.clone();
        let contents = spawn_blocking(move || log.contents())
            .await?
            .map_err(io::Error::other)?;
        let unwritten = self.unwritten.lock().unwrap();
        let newest = unwritten.last_key_value().map(|(_, entry)| entry.log_id);
        Ok(LogState {
            last_purged_log_id: contents.purged,
            last_log_id: newest.or(contents.last),
        })
    }

    async fn get_log_reader(&mut self) -> Self {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &Vote) -> io::Result<()> {
        let vote = *vote;
        self.change(move |transaction| {
            write(transaction, VOTE, &vote)?;
            Ok(Size::default())
        })
        .await
    }

    async fn append<I>(&mut self, entries: I, callback: IOFlushed<Types>) -> io::Result<()>
    where
        I: IntoIterator<Item = Entry> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        let entries: Vec<Entry> = entries.into_iter().collect();
        let copies = entries
            .iter()
            .map(|entry| (entry.log_id.index, entry.clone()));
        self.unwritten.lock().unwrap().extend(copies);
        self.writer
            .send(Job::Append(entries, callback))
            .map_err(|_| io::Error::other("the log has stopped"))
    }

    async fn truncate_after(&mut self, last: Option<LogId>) -> io::Result<()> {
        let first_removed = last.map_or(0, |last| last.index + 1);
        self.change(move |transaction| remove(transaction, first_removed..))
            .await
    }

    async fn purge(&mut self, upto: LogId) -> io::Result<()> {
        self.change(move |transaction| {
            write(transaction, PURGED, &upto)?;
            remove(transaction, ..=upto.index)
        })
        .await
    }
}
