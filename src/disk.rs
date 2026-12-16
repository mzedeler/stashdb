//! Opening database files. Tests of this crate can put a simulated disk underneath.
//!
//! The files begin with a header that says what they are. The rest belongs to redb, which doesn't
//! know about the header.
//!
//! | Bytes   | Content                                       |
//! |---------|-----------------------------------------------|
//! | 0–7     | `\x89stashdb`                                 |
//! | 8–11    | `data` or `log` and a space                   |
//! | 12–15   | the version of the format, most significant byte first |
//! | 16–4095 | zeros                                         |

use std::fs::File;
use std::ops::Bound;
use std::path::Path;

use redb::backends::FileBackend;
use redb::{BackendError, Database, StorageBackend};

#[cfg(test)]
pub mod simulation;

/// The first byte isn't ASCII, so that nobody takes the file for text.
const MAGIC: [u8; 8] = *b"\x89stashdb";
/// The version of everything in both files. Increase it when older versions of stashdb couldn't
/// read a file anymore, or this one couldn't read older files.
const FORMAT: u32 = 7;
/// As much as redb's pages, so that they stay aligned with the pages of the system.
const HEADER_LENGTH: usize = 4096;
/// How the files began before they had a header of ours.
const REDB_MAGIC: [u8; 4] = *b"redb";

/// What a file is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Data,
    Log,
}

impl Kind {
    fn header(self) -> [u8; HEADER_LENGTH] {
        let mut header = [0; HEADER_LENGTH];
        header[..8].copy_from_slice(&MAGIC);
        header[8..12].copy_from_slice(match self {
            Kind::Data => b"data",
            Kind::Log => b"log ",
        });
        header[12..16].copy_from_slice(&FORMAT.to_be_bytes());
        header
    }
}

/// Opens a database, or creates it. `cache` is how many bytes of memory it may use.
pub fn open(file: &Path, kind: Kind, cache: usize) -> anyhow::Result<Database> {
    let mut builder = Database::builder();
    builder.set_cache_size(cache);
    #[cfg(test)]
    if let Some(disk) = simulation::find(file) {
        return Ok(builder.create_with_backend(AfterHeader::new(disk.plug_in()?, kind)?)?);
    }
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    let backend = FileBackend::new(options.open(file)?);
    Ok(builder.create_with_backend(AfterHeader::new(backend, kind)?)?)
}

/// Everything in a file that comes after its header.
#[derive(Debug)]
struct AfterHeader<B>(B);

impl<B: StorageBackend> AfterHeader<B> {
    /// Checks the header. A new file gets one.
    fn new(file: B, kind: Kind) -> anyhow::Result<Self> {
        match prepare(&file, kind) {
            Ok(()) => Ok(Self(file)),
            Err(error) => {
                let _ = file.close();
                Err(error)
            }
        }
    }
}

fn prepare(file: &impl StorageBackend, kind: Kind) -> anyhow::Result<()> {
    let expected = kind.header();
    let length = file.len()?;
    let mut found = vec![0; length.min(HEADER_LENGTH as u64) as usize];
    file.read(0, &mut found)?;

    // After a power failure, a file that was being created can have any part of its header. It has
    // nothing else yet, because the header is synced first.
    let is_new = length <= HEADER_LENGTH as u64
        && found
            .iter()
            .zip(expected)
            .all(|(found, expected)| *found == expected || *found == 0);
    if is_new {
        file.write(0, &expected)?;
        file.sync_data()?;
        return Ok(());
    }

    anyhow::ensure!(
        !found.starts_with(&REDB_MAGIC),
        "it has no stashdb header. It may be from a different version, from before there were any"
    );
    anyhow::ensure!(
        found.len() == HEADER_LENGTH && found.starts_with(&MAGIC),
        "it isn't a stashdb file"
    );
    let format = u32::from_be_bytes([found[12], found[13], found[14], found[15]]);
    anyhow::ensure!(
        format == FORMAT,
        "it was written by a different version of stashdb. It has format {format}, and this \
         version can only read format {FORMAT}"
    );
    anyhow::ensure!(
        found[8..12] == expected[8..12],
        "it is another file of stashdb. Has it been renamed?"
    );
    Ok(())
}

impl<B: StorageBackend> StorageBackend for AfterHeader<B> {
    fn len(&self) -> Result<u64, BackendError> {
        Ok(self.0.len()?.saturating_sub(HEADER_LENGTH as u64))
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.0.read(offset + HEADER_LENGTH as u64, out)
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.0.set_len(len + HEADER_LENGTH as u64)
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        self.0.sync_data()
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.0.write(offset + HEADER_LENGTH as u64, data)
    }

    fn close(&self) -> Result<(), BackendError> {
        self.0.close()
    }

    // Locks only have a meaning for others that open the file in the same way, so it doesn't
    // matter that the ranges aren't moved.

    fn try_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.0.try_lock_range(start, end)
    }

    fn try_lock_shared_range(
        &self,
        start: Bound<u64>,
        end: Bound<u64>,
    ) -> Result<bool, BackendError> {
        self.0.try_lock_shared_range(start, end)
    }

    fn lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.0.lock_range(start, end)
    }

    fn lock_shared_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.0.lock_shared_range(start, end)
    }

    fn unlock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.0.unlock_range(start, end)
    }

    fn query_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.0.query_lock_range(start, end)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    const CACHE: usize = 1024 * 1024;

    /// Whatever is refused must also be left alone.
    fn refusal(content: &[u8]) -> String {
        let directory = TempDir::new().unwrap();
        let file = directory.path().join("file");
        fs::write(&file, content).unwrap();
        let error = open(&file, Kind::Data, CACHE).err().unwrap();
        assert!(fs::read(&file).unwrap() == content, "the file has changed");
        error.to_string()
    }

    /// If this fails, existing files can't be read anymore. Change `FORMAT` too.
    #[test]
    fn files_begin_with_the_header() {
        let directory = TempDir::new().unwrap();
        for (kind, start) in [
            (Kind::Data, b"\x89stashdbdata\0\0\0\x07"),
            (Kind::Log, b"\x89stashdblog \0\0\0\x07"),
        ] {
            let file = directory.path().join(format!("{kind:?}"));
            for _ in 0..2 {
                drop(open(&file, kind, CACHE).unwrap());
                let content = fs::read(&file).unwrap();
                assert_eq!(content[..16], *start);
                assert_eq!(content[4096..4100], REDB_MAGIC);
            }
        }
    }

    #[test]
    fn other_files_are_refused() {
        let directory = TempDir::new().unwrap();
        let file = directory.path().join("stashdb");
        drop(open(&file, Kind::Data, CACHE).unwrap());
        let content = fs::read(&file).unwrap();

        let mut newer = content.clone();
        newer[15] += 1;
        let error = refusal(&newer);
        assert!(error.contains("different version"), "{error}");
        assert!(error.contains("has format 8"), "{error}");

        let mut log = content.clone();
        log[8..12].copy_from_slice(b"log ");
        assert!(refusal(&log).contains("another file"));

        // Without our header.
        assert!(refusal(&content[4096..]).contains("has no stashdb header"));

        for other in [&b"hello"[..], &[b'x'; 10_000], &[0; 10_000]] {
            assert_eq!(refusal(other), "it isn't a stashdb file");
        }
    }

    #[test]
    fn files_that_were_being_created_are_completed() {
        let directory = TempDir::new().unwrap();
        let file = directory.path().join("file");
        let header = Kind::Data.header();
        for content in [&[][..], &header[..10], &header, &[0; HEADER_LENGTH]] {
            fs::write(&file, content).unwrap();
            drop(open(&file, Kind::Data, CACHE).unwrap());
            assert!(fs::read(&file).unwrap().starts_with(&header));
        }
    }
}
