use std::collections::BTreeMap;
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

    /// All servers of the cluster with a number and an address for each, including this one:
    /// 1=10.0.0.1:4000,2=10.0.0.2:4000,3=10.0.0.3:4000. The addresses are for the servers
    /// to talk to each other, and must not be reachable by anybody else.
    #[arg(long, env = "STASHDB_CLUSTER", value_name = "SERVERS", requires = "server", value_parser = parse_servers)]
    pub cluster: Option<BTreeMap<u64, String>>,

    /// The number of this server in the cluster.
    #[arg(
        long,
        env = "STASHDB_SERVER",
        value_name = "NUMBER",
        requires = "cluster"
    )]
    pub server: Option<u64>,
}

/// The servers that work together.
#[derive(Debug, Clone)]
pub struct Cluster {
    /// This server.
    pub server: u64,
    /// All servers, including this one.
    pub addresses: BTreeMap<u64, String>,
}

impl Config {
    pub fn cluster(&self) -> anyhow::Result<Option<Cluster>> {
        let (Some(server), Some(addresses)) = (self.server, &self.cluster) else {
            return Ok(None);
        };
        anyhow::ensure!(
            addresses.contains_key(&server),
            "server {server} isn't one of the servers of the cluster"
        );
        Ok(Some(Cluster {
            server,
            addresses: addresses.clone(),
        }))
    }
}

pub fn check_address(address: &str) -> Result<(), String> {
    let has_port = address
        .rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok());
    let is_url = format!("http://{address}/")
        .parse::<axum::http::Uri>()
        .is_ok();
    if has_port && is_url {
        Ok(())
    } else {
        Err(format!("\"{address}\" isn't an address with a port"))
    }
}

fn parse_servers(text: &str) -> Result<BTreeMap<u64, String>, String> {
    let mut servers = BTreeMap::new();
    for server in text.split(',') {
        let (number, address) = server
            .trim()
            .split_once('=')
            .ok_or_else(|| format!("\"{server}\" isn't like 1=10.0.0.1:4000"))?;
        let number = number
            .parse()
            .map_err(|_| format!("\"{number}\" isn't a number"))?;
        check_address(address)?;
        if servers.values().any(|other| other == address) {
            return Err(format!("{address} is used twice"));
        }
        if servers.insert(number, address.to_owned()).is_some() {
            return Err(format!("there are two servers with number {number}"));
        }
    }
    Ok(servers)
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
    fn servers_have_a_number_and_an_address() {
        let servers = parse_servers("1=10.0.0.1:4000, 2=[::1]:4000,3=example.org:1").unwrap();
        assert_eq!(servers[&2], "[::1]:4000");
        assert_eq!(servers.len(), 3);
        for wrong in [
            "",
            "10.0.0.1:4000",
            "x=10.0.0.1:4000",
            "1=10.0.0.1",
            "1=:4000",
            "1=a:1,1=b:1",
            "1=a:1,2=a:1",
        ] {
            assert!(parse_servers(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn max_object_size_stops_at_64_mib() {
        assert_eq!(max_object_size("67108864"), Some(LARGEST_OBJECT_SIZE));
        assert_eq!(max_object_size("67108865"), None);
        assert_eq!(max_object_size("0"), None);
    }
}
