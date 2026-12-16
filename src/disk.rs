//! Opening databases. Tests of this crate can put a simulated disk underneath.

use std::path::Path;

use redb::{Database, DatabaseError};

#[cfg(test)]
pub mod simulation;

/// Opens a database, or creates it. `cache` is how many bytes of memory it may use.
pub fn open(file: &Path, cache: usize) -> Result<Database, DatabaseError> {
    let mut builder = Database::builder();
    builder.set_cache_size(cache);
    #[cfg(test)]
    if let Some(disk) = simulation::find(file) {
        return builder.create_with_backend(disk.plug_in()?);
    }
    builder.create(file)
}
