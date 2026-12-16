//! Sends requests to the other servers of the cluster.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use bytes::Bytes;
use futures_util::stream;
use http_body_util::BodyExt;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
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

use super::{LogId, Member, Status, Types};
use crate::snapshot::Snapshot;

/// Says which server a request is meant for.
pub const RECIPIENT: &str = "stashdb-recipient";

const CONNECTING: Duration = Duration::from_secs(1);
/// How long a server may take to answer a small request.
const ANSWERING: Duration = Duration::from_secs(5);
/// How slow a connection can be before it counts as broken, in bytes per second.
const SLOWEST: u64 = 2 * 1024 * 1024;

/// Answers are small, except that nobody should be able to fill our memory with one.
const LARGEST_ANSWER: usize = 1024 * 1024;

/// All servers of the cluster, and connections to them.
#[derive(Clone)]
pub struct Peers {
    client: Client<HttpConnector, Body>,
    addresses: Arc<BTreeMap<u64, String>>,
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
    pub fn new(addresses: BTreeMap<u64, String>) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        connector.set_connect_timeout(Some(CONNECTING));
        Self {
            client: Client::builder(TokioExecutor::new()).build(connector),
            addresses: Arc::new(addresses),
        }
    }

    pub fn servers(&self) -> impl Iterator<Item = u64> {
        self.addresses.keys().copied()
    }

    /// Asks a server how it is doing, also if it doesn't have its data yet.
    pub async fn status(&self, server: u64) -> Result<Status, CallError> {
        let request = Request::get(self.url(server, "/status"));
        let answer = self.send(server, request, Body::empty(), ANSWERING).await?;
        serde_json::from_slice(&answer)
            .map_err(|error| CallError::Refused(server, error.to_string()))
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
        let request =
            Request::post(self.url(server, path)).header(RECIPIENT, member.recipient(server));
        let answer = self.send(server, request, body, patience).await?;
        postcard::from_bytes(&answer).map_err(|error| CallError::Refused(server, error.to_string()))
    }

    fn url(&self, server: u64, path: &str) -> String {
        let address = self.addresses.get(&server).map_or("", String::as_str);
        format!("http://{address}{path}")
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
            member: *member,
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
            self.call("/v1/append", request, &option).await?;
        Ok(answer.map_err(Into::into))
    }

    async fn vote(
        &mut self,
        request: VoteRequest<Types>,
        option: RPCOption,
    ) -> Result<VoteResponse<Types>, RPCError<Types>> {
        self.call("/v1/vote", request, &option).await
    }

    async fn pre_vote(
        &mut self,
        request: VoteRequest<Types>,
        option: RPCOption,
    ) -> Result<VoteResponse<Types>, RPCError<Types>> {
        self.call("/v1/pre-vote", request, &option).await
    }

    async fn transfer_leader(
        &mut self,
        request: TransferLeaderRequest<Types>,
        option: RPCOption,
    ) -> Result<TransferLeaderResponse<Types>, RPCError<Types>> {
        self.call("/v1/transfer-leader", request, &option).await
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
            "/v1/snapshot",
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
