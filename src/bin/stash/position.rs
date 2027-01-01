//! Remembers how far a reader has come in a collection.

use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use reqwest::Url;
use serde::{Deserialize, Serialize};

/// The position of one reader. Nobody else can use it meanwhile.
pub struct Position {
    file: PathBuf,
    collection: Url,
    next: Option<Url>,
    _lock: File,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    collection: String,
    /// The link to the changes that haven't been read.
    next: String,
}

/// Where the position is, unless the user says otherwise.
pub fn usual_file(reader: &str, collection: &Url) -> anyhow::Result<PathBuf> {
    let set = |name| std::env::var_os(name).map(PathBuf::from);
    let directory = set("XDG_STATE_HOME")
        .filter(|path| path.is_absolute())
        .or_else(|| set("HOME").map(|home| home.join(".local/state")))
        .context("neither XDG_STATE_HOME nor HOME is set. Use --state to name a file")?;
    // A hash, because URLs can be longer than file names. Zero bytes are in neither of the two.
    let name = blake3::hash(format!("{reader}\0{collection}").as_bytes());
    Ok(directory
        .join("stash")
        .join(format!("{}.json", name.to_hex())))
}

fn with_suffix(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

impl Position {
    pub fn open(file: PathBuf, collection: &Url) -> anyhow::Result<Self> {
        let name = file.display().to_string();
        if let Some(directory) = file.parent() {
            fs::create_dir_all(directory)
                .with_context(|| format!("can't create {}", directory.display()))?;
        }
        // Not the file itself, because that is replaced.
        let lock = File::create(with_suffix(&file, ".lock"))
            .with_context(|| format!("can't create {name}.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => anyhow::bail!(
                "this reader is already running. Use --as to give another one a name of its own"
            ),
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("can't lock {name}.lock"));
            }
        }
        let next = match fs::read(&file) {
            Ok(saved) => {
                let saved: Saved = serde_json::from_slice(&saved)
                    .with_context(|| format!("{name} isn't a position that stash has saved"))?;
                anyhow::ensure!(
                    saved.collection == collection.as_str(),
                    "{name} is for {}",
                    saved.collection
                );
                let next = Url::parse(&saved.next);
                Some(next.with_context(|| format!("{name} has no usable link"))?)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error).with_context(|| format!("can't read {name}")),
        };
        Ok(Self {
            file,
            collection: collection.clone(),
            next,
            _lock: lock,
        })
    }

    /// Where to continue.
    pub fn next(&self) -> Url {
        self.next.as_ref().unwrap_or(&self.collection).clone()
    }

    pub fn restart(&mut self) {
        self.next = None;
    }

    /// Replaces the file as a whole, so that there is always a complete one.
    pub fn save(&mut self, next: Url) -> anyhow::Result<()> {
        if self.next.as_ref() == Some(&next) {
            return Ok(());
        }
        let saved = Saved {
            collection: self.collection.to_string(),
            next: next.to_string(),
        };
        let new = with_suffix(&self.file, ".new");
        let write = || {
            let mut file = File::create(&new)?;
            file.write_all(&serde_json::to_vec(&saved)?)?;
            file.sync_all()?;
            fs::rename(&new, &self.file)
        };
        write().with_context(|| format!("can't write {}", self.file.display()))?;
        self.next = Some(next);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn a_position_is_for_one_reader_and_one_collection() {
        let directory = TempDir::new().unwrap();
        let file = directory.path().join("new/position");
        let url = |path: &str| Url::parse("http://host/").unwrap().join(path).unwrap();
        let mut position = Position::open(file.clone(), &url("c/")).unwrap();
        assert_eq!(position.next(), url("c/"));
        assert!(Position::open(file.clone(), &url("c/")).is_err(), "in use");
        position.save(url("c/?lastRevision=2")).unwrap();
        drop(position);

        let mut position = Position::open(file.clone(), &url("c/")).unwrap();
        assert_eq!(position.next(), url("c/?lastRevision=2"));
        position.restart();
        assert_eq!(position.next(), url("c/"));
        drop(position);

        assert!(Position::open(file.clone(), &url("d/")).is_err());
        fs::write(&file, "something else").unwrap();
        assert!(Position::open(file, &url("c/")).is_err());
    }
}
