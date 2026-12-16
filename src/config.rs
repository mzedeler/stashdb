use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;

const MIB: u64 = 1024 * 1024;

/// The most that `--max-object-size` can be set to. Bodies will travel through the Raft
/// log in one piece, where larger ones would hold up every other write.
pub const LARGEST_OBJECT_SIZE: u64 = 64 * MIB;

/// An HTTP data store: PUT something to a path and GET exactly the same thing back.
#[derive(Debug, Clone, Parser)]
#[command(version)]
pub struct Config {
    /// Address to serve HTTP on. Port 0 picks a free port.
    #[arg(long, env = "STASHDB_LISTEN", default_value = "127.0.0.1:3000")]
    pub listen: SocketAddr,

    /// Directory to keep data in. It is created if it doesn't exist.
    #[arg(long, env = "STASHDB_DATA_DIR", default_value = "data")]
    pub data_dir: PathBuf,

    /// Largest object to accept, in bytes. At most 67108864 (64 MiB).
    #[arg(
        long,
        env = "STASHDB_MAX_OBJECT_SIZE",
        default_value_t = 16 * MIB,
        value_parser = clap::value_parser!(u64).range(1..=LARGEST_OBJECT_SIZE),
    )]
    pub max_object_size: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn max_object_size(value: &str) -> Option<u64> {
        Config::try_parse_from(["stashdb", "--max-object-size", value])
            .ok()
            .map(|config| config.max_object_size)
    }

    #[test]
    fn max_object_size_stops_at_64_mib() {
        assert_eq!(max_object_size("67108864"), Some(LARGEST_OBJECT_SIZE));
        assert_eq!(max_object_size("67108865"), None);
        assert_eq!(max_object_size("0"), None);
    }
}
