use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::header::{
    ALLOW, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    EXPECT, HeaderName, LAST_MODIFIED, LINK, LOCATION,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tokio::task::spawn_blocking;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::condition::{Condition, Malformed, Tags};
use crate::config::Config;
use crate::object::{Metadata, StoredHeaders};
use crate::raft::{self, Node};
use crate::store::{Change, Command, Outcome, Store};
use crate::target::{Target, to_url};
use crate::upload::{self, Uploads};

const REVISION: HeaderName = HeaderName::from_static("revision");
const TOMBSTONE: HeaderName = HeaderName::from_static("tombstone");
const LONG_POLL: HeaderName = HeaderName::from_static("long-poll");

/// How long a long-poll waits before it answers that there is nothing new. Many proxies
/// break connections that are silent for a minute.
const LONGEST_WAIT: Duration = Duration::from_secs(50);

/// A server that has opened its data and claimed its port, but isn't serving yet.
pub struct Server {
    listener: TcpListener,
    app: Arc<App>,
}

struct App {
    store: Arc<Store>,
    node: Arc<Node>,
    uploads: Uploads,
    stopping: watch::Sender<bool>,
}

impl Server {
    pub async fn bind(config: &Config) -> anyhow::Result<Self> {
        let cluster = config.cluster()?;
        let listener = TcpListener::bind(config.listen)
            .await
            .with_context(|| format!("can't listen on {}", config.listen))?;
        let data_dir = config.data_dir.clone();
        let store = spawn_blocking(move || {
            std::fs::create_dir_all(&data_dir)
                .with_context(|| format!("can't create data directory {}", data_dir.display()))?;
            Store::open(&data_dir)
        })
        .await??;
        let store = Arc::new(store);
        let node = Node::start(&config.data_dir, Arc::clone(&store), cluster.as_ref()).await?;
        Ok(Self {
            listener,
            app: Arc::new(App {
                store,
                node: Arc::new(node),
                uploads: Uploads::new(config.max_object_size),
                stopping: watch::Sender::new(false),
            }),
        })
    }

    /// The address actually in use, which matters when the configured port is 0.
    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    /// Serves requests until `shutdown` completes, then lets open requests finish.
    /// Long-polls are answered right away.
    pub async fn run(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> anyhow::Result<()> {
        // Every path belongs to the user's data, so there are no routes: one handler
        // decides from the path what the request is about.
        let router = Router::new()
            .fallback(handle)
            .with_state(Arc::clone(&self.app));
        let app = Arc::clone(&self.app);
        let serving = axum::serve(self.listener, router)
            .with_graceful_shutdown(async move {
                shutdown.await;
                app.stopping.send_replace(true);
            })
            .into_future();
        tokio::select! {
            result = serving => {
                self.app.node.stop().await;
                Ok(result?)
            }
            // It can't recover by itself, so leave it to whoever starts the server.
            failure = self.app.node.failure() => Err(failure),
        }
    }
}

/// A request that can't be fulfilled.
enum Error {
    Refused(StatusCode, String),
    Internal(anyhow::Error),
}

impl Error {
    fn refused(status: StatusCode) -> Self {
        let reason = status.canonical_reason().unwrap_or("Refused");
        Error::Refused(status, reason.to_owned())
    }
}

impl<E: Into<anyhow::Error>> From<E> for Error {
    fn from(error: E) -> Self {
        Error::Internal(error.into())
    }
}

fn consensus(error: raft::Error) -> Error {
    match error {
        raft::Error::NoLeader => Error::Refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "Nothing was changed, because the cluster isn't ready. Try again later".to_owned(),
        ),
        raft::Error::Unknown => Error::Refused(
            StatusCode::GATEWAY_TIMEOUT,
            "The change may have been made, but it couldn't be confirmed".to_owned(),
        ),
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Error::Refused(status, reason) => (status, reason + "\n").into_response(),
            Error::Internal(error) => {
                tracing::error!("request failed: {error:#}");
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal error\n").into_response()
            }
        }
    }
}

async fn handle(State(app): State<Arc<App>>, request: Request) -> Result<Response, Error> {
    match Target::from_path(request.uri().path()) {
        Target::Object(path) => match *request.method() {
            Method::GET | Method::HEAD => app.get(path, request).await,
            Method::PUT => app.put(path, request).await,
            Method::DELETE => app.delete(path, request).await,
            _ => Ok(method_not_allowed("GET, HEAD, PUT, DELETE")),
        },
        Target::Collection(path) => match *request.method() {
            Method::GET | Method::HEAD => match query(&request)? {
                Query::Feed { after } => app.feed(path, after, request).await,
                Query::List => app.list(path).await,
            },
            Method::POST => app.post(path, request).await,
            _ => Ok(method_not_allowed("GET, HEAD, POST")),
        },
    }
}

fn method_not_allowed(allowed: &'static str) -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(ALLOW, allowed)],
        "Method Not Allowed\n",
    )
        .into_response()
}

/// What to return about a collection. Unknown parameters are ignored.
enum Query {
    Feed { after: u64 },
    List,
}

fn query(request: &Request) -> Result<Query, Error> {
    let mut after = 0;
    for parameter in request.uri().query().unwrap_or_default().split('&') {
        match parameter.split_once('=').unwrap_or((parameter, "")) {
            ("list", _) => return Ok(Query::List),
            ("lastRevision", value) => {
                after = value.parse().map_err(|_| {
                    Error::Refused(
                        StatusCode::BAD_REQUEST,
                        "lastRevision must be a number".to_owned(),
                    )
                })?;
            }
            _ => {}
        }
    }
    Ok(Query::Feed { after })
}

impl App {
    async fn get(&self, path: String, request: Request) -> Result<Response, Error> {
        let condition = condition(request.headers())?;
        let with_body = request.method() == Method::GET;
        self.node.catch_up().await.map_err(consensus)?;
        let store = Arc::clone(&self.store);

        let (status, metadata, body) = spawn_blocking(move || {
            let mut status = StatusCode::OK;
            let found = store.get(&path, |metadata| {
                if !condition.match_holds(Some(&metadata.etag)) {
                    status = StatusCode::PRECONDITION_FAILED;
                } else if !condition.none_match_holds(Some(&metadata.etag)) {
                    status = StatusCode::NOT_MODIFIED;
                }
                with_body && status == StatusCode::OK
            })?;
            match found {
                Some((metadata, body)) => Ok((status, metadata, body)),
                None => Err(Error::refused(StatusCode::NOT_FOUND)),
            }
        })
        .await??;

        if status == StatusCode::PRECONDITION_FAILED {
            return Err(Error::refused(status));
        }
        object_response(status, metadata, body)
    }

    async fn put(&self, path: String, request: Request) -> Result<Response, Error> {
        let condition = condition(request.headers())?;
        self.store_body(path, condition, request).await
    }

    /// Adds an object with a generated name to a collection.
    async fn post(&self, collection: String, request: Request) -> Result<Response, Error> {
        // Names start with the time, so that a listing is roughly in order of creation.
        let path = format!("{collection}{}", Uuid::now_v7());
        let only_if_new = Condition {
            if_match: None,
            if_none_match: Some(Tags::Any),
        };
        let url = to_url(&path);
        let mut response = self.store_body(path, only_if_new, request).await?;
        let headers = response.headers_mut();
        headers.insert(LINK, link(&url, "canonical")?);
        headers.insert(LOCATION, url.parse()?);
        Ok(response)
    }

    async fn store_body(
        &self,
        path: String,
        condition: Condition,
        request: Request,
    ) -> Result<Response, Error> {
        if request.headers().contains_key(CONTENT_RANGE) {
            // Storing a part as if it were the whole object would lose data.
            return Err(Error::Refused(
                StatusCode::BAD_REQUEST,
                "Partial PUT is not supported".to_owned(),
            ));
        }
        let headers = StoredHeaders {
            content_type: stored_header(request.headers(), CONTENT_TYPE),
            content_encoding: stored_header(request.headers(), CONTENT_ENCODING),
        };
        let asks_first = request.headers().contains_key(EXPECT);
        let upload = self
            .uploads
            .receive(request.into_body(), asks_first)
            .await
            .map_err(|error: upload::Error| Error::refused(error.status()))?;

        let modified = SystemTime::now();
        let (upload, metadata) = spawn_blocking(move || {
            let metadata = Metadata::new(headers, &upload.bytes, modified);
            (upload, metadata)
        })
        .await?;
        let etag = metadata.etag.clone();
        let command = Command::Put {
            path,
            metadata,
            body: upload.bytes.clone(),
            condition,
        };
        // A task of its own, because the change also continues if the client goes away,
        // and the body has to count towards the memory limit until it's done.
        let node = Arc::clone(&self.node);
        let outcome = tokio::spawn(async move {
            let outcome = node.submit(command).await;
            drop(upload);
            outcome
        })
        .await?
        .map_err(consensus)?;

        Ok((status(outcome)?, [(ETAG, etag)]).into_response())
    }

    async fn delete(&self, path: String, request: Request) -> Result<Response, Error> {
        let condition = condition(request.headers())?;
        let command = Command::Delete { path, condition };
        let outcome = self.node.submit(command).await.map_err(consensus)?;
        Ok(status(outcome)?.into_response())
    }

    async fn feed(
        &self,
        collection: String,
        after: u64,
        request: Request,
    ) -> Result<Response, Error> {
        let with_body = request.method() == Method::GET;
        let wait = request
            .headers()
            .get(LONG_POLL)
            .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"true"));
        let wait = if wait { LONGEST_WAIT } else { Duration::ZERO };

        let change = self
            .wait_for_change(&collection, after, with_body, wait)
            .await?;
        let url = to_url(&collection);
        let next = |revision| link(&format!("{url}?lastRevision={revision}"), "next");

        let mut response = match change {
            None => {
                let mut response = StatusCode::NO_CONTENT.into_response();
                response.headers_mut().insert(LINK, next(after)?);
                response
            }
            Some(Change {
                revision,
                path,
                object,
            }) => {
                let mut response = match object {
                    Some((metadata, body)) => object_response(StatusCode::OK, metadata, body)?,
                    None => (StatusCode::NO_CONTENT, [(TOMBSTONE, path.clone())]).into_response(),
                };
                let headers = response.headers_mut();
                headers.insert(REVISION, revision.into());
                headers.append(LINK, link(&to_url(&path), "canonical")?);
                headers.append(LINK, next(revision)?);
                response
            }
        };
        not_cached(&mut response);
        Ok(response)
    }

    /// Returns the first change after a revision. If there is none yet, waits for it, but
    /// no longer than `wait` or until the server stops.
    async fn wait_for_change(
        &self,
        collection: &str,
        after: u64,
        with_body: bool,
        wait: Duration,
    ) -> Result<Option<Change>, Error> {
        let deadline = Instant::now() + wait;
        // Listen before looking, so that a change in between isn't missed.
        let mut news = self.store.news();
        let mut stopping = self.stopping.subscribe();

        self.node.catch_up().await.map_err(consensus)?;
        loop {
            let store = Arc::clone(&self.store);
            let name = collection.to_owned();
            let change = spawn_blocking(move || {
                let change = store.next_change(&name, after, with_body)?;
                if change.is_none() && !store.collection_exists(&name)? {
                    return Err(Error::refused(StatusCode::NOT_FOUND));
                }
                Ok(change)
            })
            .await??;
            if change.is_some() || wait.is_zero() {
                return Ok(change);
            }

            let relevant_news = async {
                loop {
                    match news.recv().await {
                        Ok(changed) if *changed == *collection => return,
                        Ok(_) => {}
                        // Some news was missed, so it's time to look again.
                        Err(RecvError::Lagged(_)) => return,
                        Err(RecvError::Closed) => std::future::pending().await,
                    }
                }
            };
            tokio::select! {
                _ = stopping.wait_for(|stopping| *stopping) => return Ok(None),
                heard = timeout_at(deadline, relevant_news) => if heard.is_err() {
                    return Ok(None);
                }
            }
        }
    }

    async fn list(&self, collection: String) -> Result<Response, Error> {
        self.node.catch_up().await.map_err(consensus)?;
        let store = Arc::clone(&self.store);
        let next = to_url(&collection);
        let listing = spawn_blocking(move || {
            if !store.collection_exists(&collection)? {
                return Err(Error::refused(StatusCode::NOT_FOUND));
            }
            Ok(store.list(&collection)?)
        })
        .await??;

        let mut response = axum::Json(listing.objects).into_response();
        let headers = response.headers_mut();
        headers.insert(REVISION, listing.revision.into());
        let next = format!("{next}?lastRevision={}", listing.revision);
        headers.insert(LINK, link(&next, "next")?);
        not_cached(&mut response);
        Ok(response)
    }
}

fn object_response(
    status: StatusCode,
    metadata: Metadata,
    body: Option<Bytes>,
) -> Result<Response, Error> {
    let mut response = Response::new(body.map_or_else(Body::empty, Body::from));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(ETAG, metadata.etag.parse()?);
    headers.insert(
        LAST_MODIFIED,
        httpdate::fmt_http_date(metadata.modified()).parse()?,
    );
    if status == StatusCode::OK {
        headers.insert(CONTENT_LENGTH, metadata.length().into());
        let StoredHeaders {
            content_type,
            content_encoding,
        } = metadata.headers;
        for (name, value) in [
            (CONTENT_TYPE, content_type),
            (CONTENT_ENCODING, content_encoding),
        ] {
            if let Some(value) = value {
                headers.insert(name, HeaderValue::from_bytes(&value)?);
            }
        }
    }
    Ok(response)
}

fn link(url: &str, rel: &str) -> Result<HeaderValue, Error> {
    Ok(format!("<{url}>; rel={rel}").parse()?)
}

/// Keeps caches from answering with an old state of a collection.
fn not_cached(response: &mut Response) {
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

fn status(outcome: Outcome) -> Result<StatusCode, Error> {
    match outcome {
        Outcome::Created => Ok(StatusCode::CREATED),
        Outcome::Replaced | Outcome::Deleted => Ok(StatusCode::NO_CONTENT),
        Outcome::Nothing => Err(anyhow::anyhow!("a command had no outcome").into()),
        Outcome::NotFound => Err(Error::refused(StatusCode::NOT_FOUND)),
        Outcome::ConditionFailed => Err(Error::refused(StatusCode::PRECONDITION_FAILED)),
    }
}

fn condition(headers: &HeaderMap) -> Result<Condition, Error> {
    Condition::from_headers(headers).map_err(|Malformed(name)| {
        Error::Refused(StatusCode::BAD_REQUEST, format!("Malformed {name} header"))
    })
}

/// A header repeated on several lines means the same as one line with commas.
fn stored_header(headers: &HeaderMap, name: HeaderName) -> Option<Vec<u8>> {
    let lines: Vec<_> = headers
        .get_all(name)
        .iter()
        .map(HeaderValue::as_bytes)
        .collect();
    (!lines.is_empty()).then(|| lines.join(&b", "[..]))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn a_long_poll_ends_when_nothing_happens() {
        let directory = TempDir::new().unwrap();
        let store = Arc::new(Store::open(directory.path()).unwrap());
        let node = Node::start(directory.path(), Arc::clone(&store), None).await;
        let app = App {
            store,
            node: Arc::new(node.unwrap()),
            uploads: Uploads::new(1),
            stopping: watch::Sender::new(false),
        };
        let wait = Duration::from_millis(100);
        let start = Instant::now();
        let change = app.wait_for_change("/", 0, true, wait).await;
        assert!(matches!(change, Ok(None)));
        assert!(start.elapsed() >= wait);
    }
}
