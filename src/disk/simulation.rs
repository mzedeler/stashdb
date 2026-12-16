//! Disks that lose power.
//!
//! What is written to a disk is only certain to be there after a sync. If the power fails before
//! that, any part of it may be missing, and not necessarily the latest: disks and systems write
//! in the order that suits them.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use rand::RngExt;
use rand::rngs::StdRng;
use redb::{BackendError, DatabaseError, StorageBackend};

/// Disks write at least this much in one go.
const SECTOR: usize = 512;

static DISKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Disk>>>> = LazyLock::new(Mutex::default);

pub fn find(file: &Path) -> Option<Arc<Disk>> {
    DISKS.lock().unwrap().get(file).cloned()
}

#[derive(Debug, Default)]
pub struct Disk(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    /// What is certain to survive.
    durable: Vec<u8>,
    /// What programs see.
    current: Vec<u8>,
    /// The difference, in the order in which it was written.
    unsynced: Vec<Change>,
    /// How often the power has failed. Whoever used the disk before that is gone.
    failures: usize,
    is_in_use: bool,
    /// After how many more changes nothing works anymore.
    remaining: Option<usize>,
}

#[derive(Debug)]
enum Change {
    Write(usize, Vec<u8>),
    Resize(usize),
}

impl Change {
    fn apply(&self, data: &mut Vec<u8>) {
        match self {
            Change::Write(offset, bytes) => {
                let end = offset + bytes.len();
                if data.len() < end {
                    data.resize(end, 0);
                }
                data[*offset..end].copy_from_slice(bytes);
            }
            Change::Resize(length) => data.resize(*length, 0),
        }
    }
}

impl Disk {
    /// Makes a database that is opened with this path use a simulated disk.
    pub fn new(file: PathBuf) -> Arc<Self> {
        let disk = Arc::new(Self::default());
        DISKS.lock().unwrap().insert(file, Arc::clone(&disk));
        disk
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stops working after a number of changes, until `lose_power` is called.
    pub fn fail_after(&self, changes: usize) {
        self.state().remaining = Some(changes);
    }

    /// Loses a random part of what hasn't been synced. The disk can be used again afterwards, but
    /// not by those who had it open.
    pub fn lose_power(&self, random: &mut StdRng) {
        let state = &mut *self.state();
        // Sometimes nearly all of it has been written, and sometimes nearly nothing.
        let written = [0.0, 0.1, 0.5, 0.9, 1.0][random.random_range(0..5)];
        for change in state.unsynced.drain(..) {
            match change {
                Change::Write(offset, bytes) => {
                    let mut begin = 0;
                    while begin < bytes.len() {
                        let end = ((offset + begin) / SECTOR + 1) * SECTOR - offset;
                        let end = end.min(bytes.len());
                        if random.random_bool(written) {
                            Change::Write(offset + begin, bytes[begin..end].to_vec())
                                .apply(&mut state.durable);
                        }
                        begin = end;
                    }
                }
                resize @ Change::Resize(_) => {
                    if random.random_bool(written) {
                        resize.apply(&mut state.durable);
                    }
                }
            }
        }
        state.current = state.durable.clone();
        state.failures += 1;
        state.is_in_use = false;
        state.remaining = None;
    }

    pub fn plug_in(self: Arc<Self>) -> Result<Plugged, DatabaseError> {
        let failures = {
            let mut state = self.state();
            if state.is_in_use {
                return Err(DatabaseError::DatabaseAlreadyOpen);
            }
            state.is_in_use = true;
            state.failures
        };
        Ok(Plugged {
            disk: self,
            failures,
        })
    }
}

/// Access to a disk for as long as it has power.
#[derive(Debug)]
pub struct Plugged {
    disk: Arc<Disk>,
    failures: usize,
}

impl Plugged {
    fn state(&self) -> Result<MutexGuard<'_, State>, BackendError> {
        let state = self.disk.state();
        if state.failures != self.failures || state.remaining == Some(0) {
            return Err(io::Error::other("the disk has no power").into());
        }
        Ok(state)
    }

    fn change(&self, change: Change) -> Result<(), BackendError> {
        let mut state = self.state()?;
        change.apply(&mut state.current);
        state.unsynced.push(change);
        state.remaining = state.remaining.map(|remaining| remaining - 1);
        Ok(())
    }
}

impl StorageBackend for Plugged {
    fn len(&self) -> Result<u64, BackendError> {
        Ok(self.state()?.current.len() as u64)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        let state = self.state()?;
        let offset = offset as usize;
        let data = state.current.get(offset..offset + out.len());
        out.copy_from_slice(data.ok_or(io::Error::from(io::ErrorKind::UnexpectedEof))?);
        Ok(())
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.change(Change::Resize(len as usize))
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        let state = &mut *self.state()?;
        for change in state.unsynced.drain(..) {
            change.apply(&mut state.durable);
        }
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.change(Change::Write(offset as usize, data.to_vec()))
    }

    fn close(&self) -> Result<(), BackendError> {
        let mut state = self.disk.state();
        if state.failures == self.failures {
            state.is_in_use = false;
        }
        Ok(())
    }
}
