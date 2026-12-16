//! Answers requests from the other servers of the cluster.

use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Request, State as Shared};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use openraft::alias::{SnapshotMetaOf, SnapshotOf, VoteOf};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::{Mutex, mpsc};
use tokio::task::spawn_blocking;

use super::membership::{Change, Changed};
use super::network::RECIPIENT;
use super::{Core, Error, LogId, Types};
use crate::config::check_address;
use crate::snapshot::Snapshot;

/// Room for the largest body and what is sent along with it.
const LARGEST_REQUEST: usize = 80 * 1024 * 1024;

const LONGEST_ADDRESS: usize = 1024;

pub struct Service {
    pub core: Arc<Core>,
    pub data_dir: PathBuf,
    /// Only one snapshot can be received at a time.
    pub receiving: Mutex<()>,
}

enum Refusal {
    /// The request is for another server.
    WrongServer,
    Broken(String),
}

impl<E: std::fmt::Display> From<E> for Refusal {
    fn from(error: E) -> Self {
        Refusal::Broken(format!("{error:#}"))
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Refusal::WrongServer => {
                (StatusCode::MISDIRECTED_REQUEST, "this is another server\n").into_response()
            }
            Refusal::Broken(reason) => {
                (StatusCode::INTERNAL_SERVER_ERROR, reason + "\n").into_response()
            }
        }
    }
}

pub fn router(service: Service) -> axum::Router {
    axum::Router::new()
        .fallback(handle)
        .with_state(Arc::new(service))
}

async fn handle(
    Shared(service): Shared<Arc<Service>>,
    request: Request,
) -> Result<Response, Refusal> {
    let core = &service.core;
    if request.method() == Method::GET && request.uri().path() == "/status" {
        return Ok(axum::Json(core.status()).into_response());
    }
    if let Some(server) = request.uri().path().strip_prefix("/servers/") {
        let Ok(server) = server.parse() else {
            return Ok((StatusCode::NOT_FOUND, "Servers have numbers\n").into_response());
        };
        return change_servers(core, server, request).await;
    }
    let recipient = request.headers().get(RECIPIENT);
    let recipient = recipient.and_then(|value| value.to_str().ok());
    if !core.is_me(recipient.unwrap_or_default()) {
        return Err(Refusal::WrongServer);
    }

    let path = request.uri().path().to_owned();
    let body = request.into_body();
    let raft = &core.raft;
    match path.as_str() {
        "/v1/append" => {
            let answer = raft.append_entries(read(body).await?).await?;
            let answer: Result<Option<LogId>, openraft::raft::StreamAppendError<Types>> =
                answer.map_err(Into::into);
            reply(&answer)
        }
        "/v1/vote" => reply(&raft.vote(read(body).await?).await?),
        "/v1/pre-vote" => reply(&raft.pre_vote(read(body).await?).await?),
        "/v1/transfer-leader" => reply(&raft.handle_transfer_leader(read(body).await?).await?),
        "/v1/snapshot" => {
            let _turn = service.receiving.lock().await;
            let (vote, snapshot) = receive_snapshot(service.data_dir.clone(), body).await?;
            tracing::info!("received a snapshot");
            reply(&raft.install_full_snapshot(vote, snapshot).await?)
        }
        "/v1/submit" => reply(&core.submit_here(read(body).await?).await),
        "/v1/servers" => reply(&core.change_here(read(body).await?).await),
        "/v1/read" => reply(&core.read_here().await),
        _ => Err(Refusal::Broken(format!("{path} is not known"))),
    }
}

/// What somebody who runs the cluster asks for.
async fn change_servers(core: &Core, server: u64, request: Request) -> Result<Response, Refusal> {
    let is_addition = request.method() == Method::PUT;
    let change = if is_addition {
        let body = to_bytes(request.into_body(), LONGEST_ADDRESS).await?;
        let address = String::from_utf8_lossy(&body).trim().to_owned();
        if let Err(problem) = check_address(&address) {
            return Ok((StatusCode::BAD_REQUEST, problem + "\n").into_response());
        }
        Change::Set { server, address }
    } else if request.method() == Method::DELETE {
        Change::Remove { server }
    } else {
        let allow = [(header::ALLOW, "PUT, DELETE")];
        return Ok((StatusCode::METHOD_NOT_ALLOWED, allow).into_response());
    };
    let (status, text) = match core.change_servers(change).await {
        Ok(Changed::Done) if is_addition => (StatusCode::OK, "The server has a vote".to_owned()),
        Ok(Changed::Done) => (StatusCode::OK, "The server has been removed".to_owned()),
        Ok(Changed::CatchingUp) => (
            StatusCode::ACCEPTED,
            "The server is copying the data, and will get a vote when it is done".to_owned(),
        ),
        Ok(Changed::NotFound) => (StatusCode::NOT_FOUND, "There is no such server".to_owned()),
        Ok(Changed::Refused(reason)) => (StatusCode::CONFLICT, reason),
        Err(error @ Error::NoLeader) => (StatusCode::SERVICE_UNAVAILABLE, error.to_string()),
        Err(error @ Error::Unknown) => (StatusCode::GATEWAY_TIMEOUT, error.to_string()),
    };
    Ok((status, text + "\n").into_response())
}

async fn read<T: DeserializeOwned + Send + 'static>(body: Body) -> Result<T, Refusal> {
    let encoded = to_bytes(body, LARGEST_REQUEST).await?;
    // Can contain bodies, which take a while to copy.
    Ok(spawn_blocking(move || postcard::from_bytes(&encoded)).await??)
}

fn reply<T: Serialize>(answer: &T) -> Result<Response, Refusal> {
    Ok(postcard::to_stdvec(answer)?.into_response())
}

async fn receive_snapshot(
    data_dir: PathBuf,
    mut body: Body,
) -> Result<(VoteOf<Types>, SnapshotOf<Types, Snapshot>), Refusal> {
    let (sender, receiver) = mpsc::channel(4);
    let receiving = spawn_blocking(move || {
        let mut input = Chunks {
            receiver,
            current: Bytes::new(),
        };
        let mut size = [0; 4];
        input.read_exact(&mut size)?;
        let size = u32::from_le_bytes(size) as usize;
        anyhow::ensure!(size <= LARGEST_REQUEST, "the snapshot is broken");
        let mut head = vec![0; size];
        input.read_exact(&mut head)?;
        let (vote, meta): (_, SnapshotMetaOf<Types>) = postcard::from_bytes(&head)?;
        let snapshot = Snapshot::receive(&data_dir, input)?;
        anyhow::Ok((vote, SnapshotOf::<Types, Snapshot> { meta, snapshot }))
    });
    while let Some(Ok(frame)) = body.frame().await {
        if let Ok(data) = frame.into_data()
            && sender.send(data).await.is_err()
        {
            break;
        }
    }
    // If the body broke off, the end of the snapshot is missing, which is an error.
    drop(sender);
    Ok(receiving.await??)
}

/// Reads what arrives. Must be used outside of async code.
struct Chunks {
    receiver: mpsc::Receiver<Bytes>,
    current: Bytes,
}

impl Read for Chunks {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.current.is_empty() {
            match self.receiver.blocking_recv() {
                Some(chunk) => self.current = chunk,
                None => return Ok(0),
            }
        }
        let size = buffer.len().min(self.current.len());
        buffer[..size].copy_from_slice(&self.current.split_to(size));
        Ok(size)
    }
}
