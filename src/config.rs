use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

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

    /// How long to remember what has been deleted, such as 90s, 12h or 30d, or "forever".
    /// Clients that follow changes and were away for longer have to begin again.
    #[arg(long, env = "STASHDB_KEEP_TOMBSTONES", value_name = "TIME", default_value = "30d", value_parser = parse_period)]
    pub keep_tombstones: Period,

    /// How long to remember the Idempotency-Key of each POST, in the same form. Repeating a POST
    /// later than that creates another object.
    #[arg(long, env = "STASHDB_KEEP_IDEMPOTENCY_KEYS", value_name = "TIME", default_value = "1d", value_parser = parse_period)]
    pub keep_idempotency_keys: Period,

    /// All servers of the cluster with a number and an address for each, including this one:
    /// 1=10.0.0.1:4000,2=10.0.0.2:4000,3=10.0.0.3:4000. The addresses are for the servers
    /// to talk to each other. Without certificates, nobody else may be able to reach them.
    #[arg(long, env = "STASHDB_CLUSTER", value_name = "SERVERS", requires = "server", value_parser = parse_servers)]
    pub cluster: Option<BTreeMap<u64, String>>,

    /// Encrypts the connections between the servers. A PEM file with the certificate of the
    /// authority that has signed those of all servers. It must not sign any others, because
    /// whoever has one can read and change everything.
    #[arg(long, env = "STASHDB_CLUSTER_CA", value_name = "FILE", requires_all = ["cluster_certificate", "cluster_key"])]
    pub cluster_ca: Option<PathBuf>,

    /// A PEM file with the certificate of this server, for its address in --cluster.
    #[arg(
        long,
        env = "STASHDB_CLUSTER_CERTIFICATE",
        value_name = "FILE",
        requires = "cluster_ca"
    )]
    pub cluster_certificate: Option<PathBuf>,

    /// A PEM file with the private key that belongs to the certificate.
    #[arg(
        long,
        env = "STASHDB_CLUSTER_KEY",
        value_name = "FILE",
        requires = "cluster_ca"
    )]
    pub cluster_key: Option<PathBuf>,

    /// For when most servers of a cluster are lost forever: makes this one its only member, and
    /// exits. Changes that only the lost servers had are lost. Needs only --data-dir, and the
    /// certificates if there are any.
    #[arg(long)]
    pub forget_other_servers: bool,

    /// The number of this server in the cluster.
    #[arg(
        long,
        env = "STASHDB_SERVER",
        value_name = "NUMBER",
        requires = "cluster"
    )]
    pub server: Option<u64>,
}

/// A time span, or forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Period(pub Option<Duration>);

/// The servers that work together.
#[derive(Debug, Clone)]
pub struct Cluster {
    /// This server.
    pub server: u64,
    /// All servers, including this one.
    pub addresses: BTreeMap<u64, String>,
    /// Without them, connections between the servers aren't encrypted.
    pub certificates: Option<Certificates>,
}

/// Files that a server needs to talk to the others in secret.
#[derive(Debug, Clone)]
pub struct Certificates {
    pub authority: PathBuf,
    pub certificate: PathBuf,
    pub key: PathBuf,
}

impl Config {
    pub fn certificates(&self) -> Option<Certificates> {
        // The options are only accepted together.
        Some(Certificates {
            authority: self.cluster_ca.clone()?,
            certificate: self.cluster_certificate.clone()?,
            key: self.cluster_key.clone()?,
        })
    }

    pub fn cluster(&self) -> anyhow::Result<Option<Cluster>> {
        let (Some(server), Some(addresses)) = (self.server, &self.cluster) else {
            // Somebody expects encryption, but there is nothing to encrypt.
            anyhow::ensure!(
                self.cluster_ca.is_none(),
                "--cluster-ca is only for servers with --cluster"
            );
            return Ok(None);
        };
        anyhow::ensure!(
            addresses.contains_key(&server),
            "server {server} isn't one of the servers of the cluster"
        );
        Ok(Some(Cluster {
            server,
            addresses: addresses.clone(),
            certificates: self.certificates(),
        }))
    }
}

fn parse_period(text: &str) -> Result<Period, String> {
    if text == "forever" {
        return Ok(Period(None));
    }
    let seconds = text
        .char_indices()
        .next_back()
        .and_then(|(position, unit)| {
            let number: u64 = text[..position].parse().ok()?;
            let unit = match unit {
                's' => 1,
                'm' => 60,
                'h' => 60 * 60,
                'd' => 24 * 60 * 60,
                _ => return None,
            };
            number.checked_mul(unit)
        })
        .filter(|seconds| *seconds > 0)
        .ok_or_else(|| format!("\"{text}\" isn't like 90s, 15m, 12h, 30d or forever"))?;
    Ok(Period(Some(Duration::from_secs(seconds))))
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
    fn periods_have_a_unit() {
        let seconds = |seconds| Ok(Period(Some(Duration::from_secs(seconds))));
        assert_eq!(parse_period("90s"), seconds(90));
        assert_eq!(parse_period("15m"), seconds(900));
        assert_eq!(parse_period("2h"), seconds(7200));
        assert_eq!(parse_period("30d"), seconds(2_592_000));
        assert_eq!(parse_period("forever"), Ok(Period(None)));
        for wrong in [
            "",
            "s",
            "0s",
            "-1s",
            "10",
            "1.5h",
            "1w",
            "1 d",
            "99999999999999999999d",
            "1å",
        ] {
            assert!(parse_period(wrong).is_err(), "{wrong}");
        }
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
