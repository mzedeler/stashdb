//! Continuing with one server when a majority of the cluster has been lost forever.
//!
//! Normally, the members only change by a decision of the majority. Here, one server decides
//! alone that it is the only member, so this can lose changes that only the others had.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use tokio::task::spawn_blocking;

use super::log::Log;
use super::network::Peers;
use super::state::State;
use super::{Member, check_consistency};
use crate::store::Store;

/// Makes a server that isn't running the only member of its cluster. Returns which servers
/// have been forgotten.
pub async fn forget_other_servers(data_dir: &Path) -> anyhow::Result<Vec<u64>> {
    anyhow::ensure!(
        data_dir.join("log.redb").is_file() && data_dir.join("stashdb.redb").is_file(),
        "there is no data in {}",
        data_dir.display()
    );
    let data_dir = data_dir.to_owned();
    let (store, log, members, applied) = spawn_blocking(move || {
        let store = Store::open(&data_dir)?;
        let log = Log::open(&data_dir)?;
        check_consistency(&log, &store)?;
        let store = Arc::new(store);
        let position = State::new(Arc::clone(&store)).read_position()?;
        // The newest one counts, even if it isn't certain that a majority had agreed to it.
        let members = log
            .last_membership()?
            .unwrap_or_else(|| position.membership.membership().clone());
        anyhow::Ok((store, log, members, position.applied))
    })
    .await??;

    let (server, me) = members
        .nodes()
        .find(|(_, member)| member.instance == log.instance())
        .map(|(server, member)| (*server, member.clone()))
        .context("this server doesn't belong to a cluster")?;
    let others: Vec<(u64, Member)> = members
        .nodes()
        .filter(|(other, _)| **other != server)
        .map(|(other, member)| (*other, member.clone()))
        .collect();
    anyhow::ensure!(!others.is_empty(), "there are no other servers");

    let peers = Peers::new(Default::default());
    for (other, member) in &others {
        if let Ok(status) = peers.status_at(*other, &member.address).await {
            anyhow::ensure!(
                !status.leads,
                "the cluster works, with server {} as its leader. Remove servers that are lost \
                 from it instead",
                status.server
            );
        }
    }

    spawn_blocking(move || {
        let instance = log.begin_alone(server, me, applied)?;
        store.set_log(instance)
    })
    .await??;
    Ok(others.into_iter().map(|(other, _)| other).collect())
}
