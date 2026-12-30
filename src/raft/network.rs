//! Sends requests to the other servers of the cluster.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use bytes::Bytes;
use futures_util::stream;
use http_body_util::BodyExt;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use openraft::OptionalSend;
use openraft::alias::{SnapshotOf, VoteOf};
use openraft::errors::{NetworkError, RPCError, ReplicationClosed, StreamingError, Unreachable};
use openraft::network::{RPCOption, RaftNetworkFactory, RaftNetworkV2};
use openraft::raft::{
    AppendEntriesRequest, AppendResult, SnapshotResponse, StreamAppendError, TransferLeaderRequest,
    TransferLeaderResponse, VoteRequest, VoteResponse,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use tower_service::Service;

use super::tls::{Connector, Identity};
use super::{LogId, Member, Status, Types, transport};
use crate::snapshot::Snapshot;

// The paths of requests begin with a version. Increase it when servers would come to different
// results from the same log, so that they don't work together.

/// Says which server a request is meant for.
pub const RECIPIENT: &str = "stashdb-recipient";

const CONNECTING: Duration = Duration::from_secs(1);
/// How long a server may take to answer a small request.
const ANSWERING: Duration = Duration::from_secs(5);
/// How slow a connection can be before it counts as broken, in bytes per second. If this was too
/// high, a large object could never be copied, and all changes after it would wait for it.
const SLOWEST: u64 = 128 * 1024;

/// Answers are small, except that nobody should be able to fill our memory with one.
const LARGEST_ANSWER: usize = 1024 * 1024;

/// All servers of the cluster, and connections to them.
#[derive(Clone)]
pub struct Peers {
    client: Client<Connector, Body>,
    /// What this server was started with.
    configured: Arc<BTreeMap<u64, String>>,
    book: Arc<Mutex<AddressBook>>,
}

/// Where the servers may be. The cluster and the configuration can disagree after a server has
/// moved, so when one address fails, the other is tried next. Asking the wrong server does no
/// harm, as every request says which one it is for.
#[derive(Default)]
struct AddressBook {
    /// What the cluster knows.
    members: BTreeMap<u64, String>,
    /// The address that failed last.
    failed: BTreeMap<u64, String>,
}

#[derive(Debug, thiserror::Error)]
pub enum CallError {
    /// The request was certainly not carried out.
    #[error("can't reach server {0}")]
    NotSent(u64),
    /// The request may have been carried out.
    #[error("no answer from server {0}")]
    NoAnswer(u64),
    #[error("server {0} refused: {1}")]
    Refused(u64, String),
}

impl Peers {
    pub fn new(addresses: BTreeMap<u64, String>, identity: Option<Identity>) -> Self {
        let connector = Connector::new(transport::connector(CONNECTING), identity);
        Self {
            client: Client::builder(TokioExecutor::new()).build(connector),
            configured: Arc::new(addresses),
            book: Arc::default(),
        }
    }

    fn book(&self) -> std::sync::MutexGuard<'_, AddressBook> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces what is known about the members of the cluster.
    pub fn remember(&self, members: impl Iterator<Item = (u64, String)>) {
        self.book().members = members.filter(|(_, address)| !address.is_empty()).collect();
    }

    /// All servers that this one has heard of, in order.
    pub fn servers(&self) -> Vec<u64> {
        let book = self.book();
        let servers = self.configured.keys().chain(book.members.keys());
        servers
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn configured_servers(&self) -> Vec<u64> {
        self.configured.keys().copied().collect()
    }

    pub fn configured(&self, server: u64) -> Option<String> {
        self.configured.get(&server).cloned()
    }

    fn address(&self, server: u64) -> Option<String> {
        let book = self.book();
        let known = [book.members.get(&server), self.configured.get(&server)];
        let mut known = known.into_iter().flatten();
        let first = known.next()?;
        match known.next() {
            Some(second) if book.failed.get(&server) == Some(first) => Some(second.clone()),
            _ => Some(first.clone()),
        }
    }

    fn has_failed(&self, server: u64, address: String) {
        self.book().failed.insert(server, address);
    }

    /// Asks a server how it is doing, also if it doesn't have its data yet.
    pub async fn status(&self, server: u64) -> Result<Status, CallError> {
        let address = self.address(server).ok_or(CallError::NotSent(server))?;
        let status = self.status_at(server, &address).await;
        if !status.as_ref().is_ok_and(|status| status.server == server) {
            self.has_failed(server, address);
        }
        status
    }

    /// Asks the server at an address.
    pub async fn status_at(&self, server: u64, address: &str) -> Result<Status, CallError> {
        let request = Request::get(format!("http://{address}/status"));
        let answer = self.send(server, request, Body::empty(), ANSWERING).await?;
        serde_json::from_slice(&answer)
            .map_err(|error| CallError::Refused(server, error.to_string()))
    }

    /// Whether anything accepts connections at an address, encrypted or not.
    pub async fn is_in_use(address: &str) -> bool {
        let Ok(uri) = format!("http://{address}").parse() else {
            return false;
        };
        transport::connector(CONNECTING).call(uri).await.is_ok()
    }

    /// Sends a request and waits for the answer.
    pub async fn call<Q, A>(
        &self,
        server: u64,
        member: &Member,
        path: &str,
        question: Q,
        patience: Duration,
    ) -> Result<A, CallError>
    where
        Q: Serialize + Send + 'static,
        A: DeserializeOwned,
    {
        // Questions can contain bodies, which take a while to copy.
        let encoded = spawn_blocking(move || postcard::to_stdvec(&question))
            .await
            .map_err(|error| CallError::Refused(server, error.to_string()))?
            .map_err(|error| CallError::Refused(server, error.to_string()))?;
        let patience = patience + Duration::from_secs(encoded.len() as u64 / SLOWEST);
        self.send_to(server, member, path, encoded.into(), patience)
            .await
    }

    async fn send_to<A: DeserializeOwned>(
        &self,
        server: u64,
        member: &Member,
        path: &str,
        body: Body,
        patience: Duration,
    ) -> Result<A, CallError> {
        let address = self.address(server).ok_or(CallError::NotSent(server))?;
        let request = Request::post(format!("http://{address}{path}"))
            .header(RECIPIENT, member.recipient(server));
        let answer = self.send(server, request, body, patience).await;
        if answer.is_err() {
            self.has_failed(server, address);
        }
        let answer = answer?;
        postcard::from_bytes(&answer).map_err(|error| CallError::Refused(server, error.to_string()))
    }

    async fn send(
        &self,
        server: u64,
        request: axum::http::request::Builder,
        body: Body,
        patience: Duration,
    ) -> Result<Bytes, CallError> {
        let request = request
            .body(body)
            .map_err(|error| CallError::Refused(server, error.to_string()))?;
        let exchange = async {
            let response = self.client.request(request).await.map_err(|error| {
                if error.is_connect() {
                    CallError::NotSent(server)
                } else {
                    CallError::NoAnswer(server)
                }
            })?;
            let status = response.status();
            let answer = read(response)
                .await
                .map_err(|_| CallError::NoAnswer(server))?;
            // Another server has this address, or the server has lost its data.
            if status == StatusCode::MISDIRECTED_REQUEST {
                return Err(CallError::NotSent(server));
            }
            if status != StatusCode::OK {
                let reason = String::from_utf8_lossy(&answer).trim().to_owned();
                return Err(CallError::Refused(server, reason));
            }
            Ok(answer)
        };
        timeout(patience, exchange)
            .await
            .unwrap_or(Err(CallError::NoAnswer(server)))
    }
}

async fn read(response: Response<hyper::body::Incoming>) -> Result<Bytes, axum::BoxError> {
    let body = http_body_util::Limited::new(response.into_body(), LARGEST_ANSWER);
    Ok(body.collect().await?.to_bytes())
}

impl RaftNetworkFactory<Types> for Peers {
    type Network = Peer;

    async fn new_client(&mut self, target: u64, member: &Member) -> Peer {
        Peer {
            peers: self.clone(),
            server: target,
            member: member.clone(),
        }
    }
}

/// A server that Raft wants to talk to.
pub struct Peer {
    peers: Peers,
    server: u64,
    member: Member,
}

impl Peer {
    async fn call<Q, A>(
        &self,
        path: &str,
        question: Q,
        option: &RPCOption,
    ) -> Result<A, RPCError<Types>>
    where
        Q: Serialize + Send + 'static,
        A: DeserializeOwned,
    {
        // Raft uses timeouts that are right for small requests between healthy servers. It
        // doesn't mind that a request takes longer.
        let patience = option.hard_ttl().max(ANSWERING);
        self.peers
            .call(self.server, &self.member, path, question, patience)
            .await
            .map_err(|error| match error {
                CallError::NoAnswer(_) => NetworkError::new(&error).into(),
                _ => Unreachable::new(&error).into(),
            })
    }
}

impl RaftNetworkV2<Types> for Peer {
    type SnapshotData = Snapshot;

    async fn append_entries(
        &mut self,
        request: AppendEntriesRequest<Types>,
        option: RPCOption,
    ) -> Result<AppendResult<Types>, RPCError<Types>> {
        let answer: Result<Option<LogId>, StreamAppendError<Types>> =
            self.call("/v2/append", request, &option).await?;
        Ok(answer.map_err(Into::into))
    }

    async fn vote(
        &mut self,
        request: VoteRequest<Types>,
        option: RPCOption,
    ) -> Result<VoteResponse<Types>, RPCError<Types>> {
        self.call("/v2/vote", request, &option).await
    }

    async fn pre_vote(
        &mut self,
        request: VoteRequest<Types>,
        option: RPCOption,
    ) -> Result<VoteResponse<Types>, RPCError<Types>> {
        self.call("/v2/pre-vote", request, &option).await
    }

    async fn transfer_leader(
        &mut self,
        request: TransferLeaderRequest<Types>,
        option: RPCOption,
    ) -> Result<TransferLeaderResponse<Types>, RPCError<Types>> {
        self.call("/v2/transfer-leader", request, &option).await
    }

    async fn full_snapshot(
        &mut self,
        vote: VoteOf<Types>,
        snapshot: SnapshotOf<Types, Snapshot>,
        cancel: impl Future<Output = ReplicationClosed> + OptionalSend + 'static,
        _option: RPCOption,
    ) -> Result<SnapshotResponse<Types>, StreamingError<Types>> {
        let (sender, receiver) = mpsc::channel(4);
        let sending = spawn_blocking(move || {
            let mut output = Chunks(sender);
            let head = postcard::to_stdvec(&(vote, &snapshot.meta))?;
            output.write_all(&u32::try_from(head.len())?.to_le_bytes())?;
            output.write_all(&head)?;
            snapshot.snapshot.send(output)
        });
        let chunks = stream::unfold(receiver, |mut receiver| async {
            let chunk = receiver.recv().await?;
            Some((Ok::<_, io::Error>(chunk), receiver))
        });
        // There is no limit, because it depends on how much is stored. If the other server
        // disappears, the connection breaks or Raft cancels.
        let exchange = self.peers.send_to(
            self.server,
            &self.member,
            "/v2/snapshot",
            Body::from_stream(chunks),
            Duration::from_secs(24 * 60 * 60),
        );
        let answer = tokio::select! {
            answer = exchange => answer,
            closed = cancel => return Err(closed.into()),
        };
        match answer {
            Ok(answer) => {
                tracing::info!("sent a snapshot to server {}", self.server);
                Ok(answer)
            }
            Err(error) => {
                // A broken pipe only means that the other server is gone.
                if let Ok(Err(cause)) = sending.await
                    && !cause
                        .downcast_ref::<io::Error>()
                        .is_some_and(|cause| cause.kind() == io::ErrorKind::BrokenPipe)
                {
                    tracing::warn!("sending the snapshot failed: {cause:#}");
                }
                Err(Unreachable::new(&error).into())
            }
        }
    }
}

/// Passes on what is written to it. Must be used outside of async code.
struct Chunks(mpsc::Sender<Bytes>);

impl Write for Chunks {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(Bytes::copy_from_slice(data))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
