//! Which servers belong to the cluster, and how that changes.
//!
//! The servers are part of what the cluster agrees on. A new server is first added without a
//! vote. The leader gives it one when it has all data, because a server that still has to
//! copy everything would be counted on without being any help.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use openraft::async_runtime::WatchReceiver;
use openraft::errors::{ClientWriteError, RaftError};
use openraft::{ChangeMembers, Instant as _};
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

use super::network::CallError;
use super::{
    Core, ELECTING, Error, HEARTBEAT, LONGEST_ELECTION_TIMEOUT, Member, PAUSE, STORING, Status,
};

/// A server gets a vote when it is at most this many entries behind. It can't be zero, as
/// there may always be new ones.
const ALMOST_THERE: u64 = 100;

/// How long to wait for a new server to catch up before saying that it takes longer.
const CATCHING_UP: std::time::Duration = std::time::Duration::from_secs(5);

const DATA_IS_MISSING: &str = "the cluster has already been formed, and this server's data is \
                               missing. To use the server again, remove it from the cluster \
                               first, and then add it";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Change {
    /// Adds a server, or changes its address.
    Set {
        server: u64,
        address: String,
    },
    Remove {
        server: u64,
    },
}

/// The result of one attempt to change the servers.
#[derive(Debug, Serialize, Deserialize)]
pub enum Attempt {
    Done,
    /// Nothing happened, so it's safe to try again.
    NotLeading,
    Unknown,
    /// There is no server with this number.
    NotFound,
    Refused(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Changed {
    Done,
    /// The server has been added, but is still copying data.
    CatchingUp,
    NotFound,
    Refused(String),
}

fn refused<T: Into<String>>(reason: T) -> Attempt {
    Attempt::Refused(reason.into())
}

impl Core {
    /// Changes the servers of the cluster. Can be repeated without harm.
    pub async fn change_servers(&self, change: Change) -> Result<Changed, Error> {
        let deadline = Instant::now() + ELECTING;
        loop {
            let leader = self.leader(deadline).await?;
            let attempt = if leader == self.server {
                self.change_here(change.clone()).await
            } else if let Some(member) = self.find(leader) {
                self.change_at(leader, member.instance, change.clone())
                    .await
            } else {
                Attempt::NotLeading
            };
            match attempt {
                Attempt::Done => break,
                Attempt::NotLeading => sleep(PAUSE).await,
                Attempt::Unknown => return Err(Error::Unknown),
                Attempt::NotFound => return Ok(Changed::NotFound),
                Attempt::Refused(reason) => return Ok(Changed::Refused(reason)),
            }
        }
        let Change::Set { server, .. } = change else {
            return Ok(Changed::Done);
        };
        let deadline = Instant::now() + CATCHING_UP;
        while !self.has_vote(server) {
            if Instant::now() >= deadline {
                return Ok(Changed::CatchingUp);
            }
            sleep(PAUSE).await;
        }
        Ok(Changed::Done)
    }

    async fn change_at(&self, leader: u64, instance: Uuid, change: Change) -> Attempt {
        let member = Member {
            instance,
            address: String::new(),
        };
        let peers = &self.peers;
        let call = peers.call(leader, &member, "/v1/servers", change, STORING);
        match call.await {
            Ok(attempt) => attempt,
            Err(CallError::NotSent(_)) => Attempt::NotLeading,
            Err(CallError::NoAnswer(_) | CallError::Refused(..)) => Attempt::Unknown,
        }
    }

    /// Changes the servers if this one leads.
    pub async fn change_here(&self, change: Change) -> Attempt {
        let _turn = self.changing.lock().await;
        if !self.has_majority() {
            return Attempt::NotLeading;
        }
        match change {
            Change::Set { server, address } => self.set(server, address).await,
            Change::Remove { server } => self.remove(server).await,
        }
    }

    async fn set(&self, server: u64, address: String) -> Attempt {
        let status = match self.peers.status_at(server, &address).await {
            Ok(status) => status,
            Err(error) => return refused(format!("{error} at {address}")),
        };
        if status.server != server {
            return refused(format!(
                "the server at {address} is number {}",
                status.server
            ));
        }
        let member = Member {
            instance: status.instance,
            address,
        };
        let nodes = BTreeMap::from([(server, member.clone())]);
        match self.find(server) {
            Some(known) if known == member => Attempt::Done,
            Some(known) if known.instance == member.instance => {
                tracing::info!("server {server} has moved to {}", member.address);
                self.propose(ChangeMembers::SetNodes(nodes)).await
            }
            Some(_) => refused(format!(
                "there is a server {server} already, and it had other data. Remove it first"
            )),
            None if status.joined => refused(format!(
                "server {server} has data of a cluster already. Start it with an empty data \
                 directory"
            )),
            None => {
                tracing::info!("adding server {server}");
                self.propose(ChangeMembers::AddNodes(nodes)).await
            }
        }
    }

    async fn remove(&self, server: u64) -> Attempt {
        if self.find(server).is_none() {
            return Attempt::NotFound;
        }
        if !self.has_vote(server) {
            tracing::info!("removing server {server}");
            return self
                .propose(ChangeMembers::RemoveNodes(BTreeSet::from([server])))
                .await;
        }
        let mut rest = self.voters();
        rest.remove(&server);
        if rest.is_empty() {
            return refused("the last server can't be removed");
        }
        if !self.would_work(&rest) {
            return refused(format!(
                "without server {server}, too few of the others would be running for the cluster \
                 to work"
            ));
        }
        if server == self.server {
            // The next leader does it.
            self.hand_over().await;
            return Attempt::NotLeading;
        }
        tracing::info!("removing server {server}");
        self.propose(ChangeMembers::RemoveVoters(BTreeSet::from([server])))
            .await
    }

    async fn propose(&self, change: ChangeMembers<u64, Member>) -> Attempt {
        // Runs to the end even if nobody waits for it anymore, as it may take two steps.
        let raft = self.raft.clone();
        let proposal = tokio::spawn(async move { raft.change_membership(change, false).await });
        match tokio::time::timeout(STORING, proposal).await {
            Ok(Ok(Ok(_))) => Attempt::Done,
            Ok(Ok(Err(RaftError::APIError(error)))) => match error {
                ClientWriteError::ForwardToLeader(_) => Attempt::NotLeading,
                // Happens when the last change or election has just been.
                ClientWriteError::ChangeMembershipError(error) => {
                    tracing::info!("can't change the servers now: {error}");
                    Attempt::NotLeading
                }
                _ => Attempt::Unknown,
            },
            _ => Attempt::Unknown,
        }
    }

    pub fn voters(&self) -> BTreeSet<u64> {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        metrics.membership_config.voter_ids().collect()
    }

    fn has_vote(&self, server: u64) -> bool {
        self.voters().contains(&server)
    }

    /// Whether a majority of these servers is running, as far as the leader knows. Otherwise
    /// the cluster would stop working, and couldn't even undo the change.
    fn would_work(&self, voters: &BTreeSet<u64>) -> bool {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        let Some(heartbeats) = &metrics.heartbeat else {
            return false;
        };
        let is_running = |server: &&u64| {
            **server == self.server
                || heartbeats
                    .get(*server)
                    .copied()
                    .flatten()
                    .is_some_and(|time| time.elapsed() < LONGEST_ELECTION_TIMEOUT)
        };
        voters.iter().filter(is_running).count() > voters.len() / 2
    }

    /// Does what has to be done from time to time because the servers have changed.
    pub async fn look_after_servers(self: Arc<Self>) {
        self.join().await;
        loop {
            sleep(HEARTBEAT).await;
            if self.is_leading() {
                self.finish_changes().await;
            } else if self.is_lonely() {
                self.check_if_removed().await;
                sleep(HEARTBEAT).await;
            }
            self.announce_address().await;
        }
    }

    /// Continues what an earlier leader, or this one, has begun.
    async fn finish_changes(&self) {
        let _turn = self.changing.lock().await;
        let change = {
            // A copy, because `would_work` looks at the metrics too. Borrowing them twice at the
            // same time can block forever.
            let metrics = self.raft.metrics().borrow_watched().clone();
            if metrics.membership_config != metrics.committed_membership_config {
                return;
            }
            let configurations = metrics.membership_config.get_joint_config();
            if configurations.len() > 1 {
                let last = configurations.last().cloned().unwrap_or_default();
                Some(ChangeMembers::ReplaceAllVoters(last))
            } else {
                let voters: BTreeSet<u64> = metrics.membership_config.voter_ids().collect();
                let newest = metrics.last_log_index.unwrap_or_default();
                let replication = metrics.replication.iter().flatten();
                replication
                    .filter(|(server, _)| !voters.contains(server))
                    .filter(|(_, matching)| {
                        matching.is_some_and(|id| id.index + ALMOST_THERE >= newest)
                    })
                    .map(|(server, _)| *server)
                    .find(|server| {
                        self.would_work(&BTreeSet::from([*server, self.server]))
                            && self.would_work(&voters.iter().copied().chain([*server]).collect())
                    })
                    .map(|server| ChangeMembers::AddVoterIds(BTreeSet::from([server])))
            }
        };
        if let Some(change) = change {
            tracing::info!("changing the servers: {change}");
            self.propose(change).await;
        }
    }

    /// Tells the others if this server has been started with another address than they know.
    async fn announce_address(&self) {
        let Some(address) = self.peers.configured(self.server) else {
            return;
        };
        let is_known = self
            .find(self.server)
            .is_none_or(|me| me.address == address);
        if is_known {
            return;
        }
        let change = Change::Set {
            server: self.server,
            address,
        };
        let attempt = if self.is_leading() {
            self.change_here(change).await
        } else {
            // The leader can't get in touch first, because it knows the wrong address.
            let others = self.ask_others().await;
            let Some(leader) = others.iter().find(|status| status.leads) else {
                return;
            };
            self.change_at(leader.server, leader.instance, change).await
        };
        if !matches!(attempt, Attempt::Done) {
            tracing::warn!("can't tell the cluster the address of this server: {attempt:?}");
            sleep(LONGEST_ELECTION_TIMEOUT).await;
        }
    }

    pub fn is_leading(&self) -> bool {
        let metrics = self.raft.metrics();
        let leader = metrics.borrow_watched().current_leader;
        leader == Some(self.server) && self.has_majority()
    }

    /// Whether no leader has been in touch lately.
    fn is_lonely(&self) -> bool {
        let metrics = self.raft.metrics();
        let contact = metrics.borrow_watched().last_leader_contact;
        contact.is_none_or(|time| time.elapsed() > LONGEST_ELECTION_TIMEOUT)
    }

    /// Asks all servers that this one knows.
    async fn ask_others(&self) -> Vec<Status> {
        let mut answers = Vec::new();
        for server in self.peers.servers() {
            if server == self.server {
                continue;
            }
            match self.peers.status(server).await {
                Ok(status) if status.server == server => answers.push(status),
                Ok(_) => tracing::warn!("another server uses the address of server {server}"),
                Err(_) => {}
            }
        }
        answers
    }

    /// A server that has been removed isn't told, because nobody talks to it anymore.
    async fn check_if_removed(&self) {
        let term = self.status().term;
        for status in self.ask_others().await {
            // Only the present leader knows for certain.
            if status.leads && status.term >= term && !status.has(self) {
                self.fail(
                    "this server has been removed from the cluster. To add it again, start it \
                     with an empty data directory",
                );
            }
        }
    }

    /// Waits until this server belongs to a cluster. If there isn't one yet, the server with
    /// the lowest number forms it. All servers have to be there then, because the cluster
    /// remembers which data each of them has.
    async fn join(&self) {
        let mut is_announced = false;
        while !self.status().joined {
            let others = self.ask_others().await;
            if let Some(leader) = others.iter().find(|status| status.leads) {
                if leader.servers.contains_key(&self.server) && !leader.has(self) {
                    self.fail(DATA_IS_MISSING);
                    return;
                }
                if !is_announced && !leader.has(self) {
                    is_announced = true;
                    tracing::info!("waiting to be added to the cluster");
                }
            } else if others.iter().all(|status| !status.joined) {
                if !is_announced {
                    is_announced = true;
                    tracing::info!("waiting for the other servers to form a cluster");
                }
                self.form_cluster(&others).await;
            }
            sleep(HEARTBEAT).await;
        }
    }

    async fn form_cluster(&self, others: &[Status]) {
        let configured = self.peers.configured_servers();
        if configured.first() != Some(&self.server) || others.len() + 1 != configured.len() {
            return;
        }
        let mut members = BTreeMap::from([(self.server, self.member())]);
        for status in others {
            if status.configured != configured {
                let server = status.server;
                tracing::warn!("server {server} has been started with a different list of servers");
                return;
            }
            let member = Member {
                instance: status.instance,
                address: self.peers.configured(status.server).unwrap_or_default(),
            };
            members.insert(status.server, member);
        }
        if let Err(error) = self.initialize(members).await {
            self.fail(&format!("can't form a cluster: {error:#}"));
        }
    }
}

impl Status {
    /// Whether a server belongs to the cluster, with the data it has.
    fn has(&self, core: &Core) -> bool {
        self.servers
            .get(&core.server)
            .is_some_and(|server| server.instance == core.instance)
    }
}
