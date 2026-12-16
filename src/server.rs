use std::future::Future;
use std::io::{self, Read};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::header::{
    ALLOW, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    EXPECT, HeaderName, LAST_MODIFIED, LINK, LOCATION, VARY,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{StreamExt, stream};
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tokio::task::spawn_blocking;
use tokio::time::{Instant, sleep, timeout_at};
use uuid::Uuid;

use crate::coding::{self, Accepted, Coding, Invalid};
use crate::condition::{Condition, Malformed, Tags};
use crate::config::Config;
use crate::object::{Metadata, StoredHeaders};
use crate::raft::{self, Node};
use crate::store::{Change, Command, Next, Outcome, Progress, Store, to_millis};
use crate::target::{Target, to_url};
use crate::upload::{self, Uploads};

const REVISION: HeaderName = HeaderName::from_static("revision");
const TOMBSTONE: HeaderName = HeaderName::from_static("tombstone");
/// Tells caches that the answer depends on what the client accepts.
const VARIES: HeaderValue = HeaderValue::from_static("Accept-Encoding");
const LONG_POLL: HeaderName = HeaderName::from_static("long-poll");

/// How long a long-poll waits before it answers that there is nothing new. Many proxies
/// break connections that are silent for a minute.
const LONGEST_WAIT: Duration = Duration::from_secs(50);

/// A server that has opened its data and claimed its port, but isn't serving yet.
pub struct Server {
    listener: TcpListener,
    app: Arc<App>,
    keep_tombstones: Option<Duration>,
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
            keep_tombstones: config.keep_tombstones.0,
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
        let removing = remove_tombstones(Arc::clone(&app), self.keep_tombstones);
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
            () = removing => unreachable!("goes on forever"),
        }
    }
}

/// Removes tombstones when they are old enough. The server that leads does it for all, so its
/// setting is the one that counts.
async fn remove_tombstones(app: Arc<App>, keep: Option<Duration>) {
    let Some(keep) = keep else {
        return std::future::pending().await;
    };
    let pause = (keep / 10).clamp(Duration::from_millis(100), Duration::from_secs(60));
    loop {
        sleep(pause).await;
        while app.node.is_leading() {
            let before = to_millis(SystemTime::now()).saturating_sub(keep.as_millis() as u64);
            let store = Arc::clone(&app.store);
            let found = spawn_blocking(move || store.has_tombstone_before(before)).await;
            if !matches!(found, Ok(Ok(true))) {
                break;
            }
            let command = Command::RemoveTombstones { before };
            if app.node.submit(command).await.is_err() {
                break;
            }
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
                Query::Feed(progress) => app.feed(path, progress, request).await,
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
    Feed(Progress),
    List,
}

fn query(request: &Request) -> Result<Query, Error> {
    let mut progress = Progress::default();
    let number = |value: &str| {
        value.parse().map_err(|_| {
            Error::Refused(
                StatusCode::BAD_REQUEST,
                "lastRevision and begun must be numbers".to_owned(),
            )
        })
    };
    for parameter in request.uri().query().unwrap_or_default().split('&') {
        match parameter.split_once('=').unwrap_or((parameter, "")) {
            ("list", _) => return Ok(Query::List),
            ("lastRevision", value) => progress.read = number(value)?,
            ("begun", value) => progress.begun = number(value)?,
            _ => {}
        }
    }
    Ok(Query::Feed(progress))
}

impl App {
    async fn get(&self, path: String, request: Request) -> Result<Response, Error> {
        let condition = condition(request.headers())?;
        let with_body = request.method() == Method::GET;
        let accepted = Accepted::from_headers(request.headers());
        self.node.catch_up().await.map_err(consensus)?;
        let store = Arc::clone(&self.store);

        let (status, coding, metadata, body) = spawn_blocking(move || {
            let mut status = StatusCode::OK;
            let found = store.get(&path, |metadata| {
                let etag = choose(accepted.as_ref(), metadata).map(|c| metadata.etag_with(c));
                if !condition.match_holds(Some(&metadata.etag)) {
                    status = StatusCode::PRECONDITION_FAILED;
                } else if !condition.none_match_holds(etag.as_deref()) {
                    status = StatusCode::NOT_MODIFIED;
                }
                with_body && status == StatusCode::OK
            })?;
            match found {
                Some((metadata, body)) => {
                    let coding = choose(accepted.as_ref(), &metadata);
                    Ok((status, coding, metadata, body))
                }
                None => Err(Error::refused(StatusCode::NOT_FOUND)),
            }
        })
        .await??;

        if status == StatusCode::PRECONDITION_FAILED {
            return Err(Error::refused(status));
        }
        object_response(status, coding, metadata, body).await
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
        let limit = self.uploads.max_size();
        let (upload, prepared) = spawn_blocking(move || {
            let prepared = Metadata::prepare(headers, upload.bytes.clone(), modified, limit);
            (upload, prepared)
        })
        .await?;
        let (metadata, body) = prepared.map_err(|problem| match problem {
            Invalid::TooLarge => Error::refused(StatusCode::PAYLOAD_TOO_LARGE),
            Invalid::Broken => Error::Refused(
                StatusCode::BAD_REQUEST,
                "The body doesn't match its Content-Encoding".to_owned(),
            ),
        })?;
        let etag = metadata.etag.clone();
        let command = Command::Put {
            path,
            metadata,
            body,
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
        let command = Command::Delete {
            path,
            condition,
            time: 0, // The leader decides.
        };
        let outcome = self.node.submit(command).await.map_err(consensus)?;
        Ok(status(outcome)?.into_response())
    }

    async fn feed(
        &self,
        collection: String,
        progress: Progress,
        request: Request,
    ) -> Result<Response, Error> {
        let with_body = request.method() == Method::GET;
        let wait = request
            .headers()
            .get(LONG_POLL)
            .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"true"));
        let wait = if wait { LONGEST_WAIT } else { Duration::ZERO };
        let accepted = Accepted::from_headers(request.headers());

        let next = self
            .wait_for_change(&collection, progress, with_body, wait)
            .await?;
        let url = to_url(&collection);
        let link_to = |progress: Progress| {
            let begun = match progress.begun_ahead() {
                Some(begun) => format!("&begun={begun}"),
                None => String::new(),
            };
            link(
                &format!("{url}?lastRevision={}{begun}", progress.read),
                "next",
            )
        };

        let mut response = match next {
            Next::NotFound => return Err(Error::refused(StatusCode::NOT_FOUND)),
            Next::Expired => {
                let mut response = Error::Refused(
                    StatusCode::GONE,
                    "Deletions may have been missed. Read the collection from the beginning"
                        .to_owned(),
                )
                .into_response();
                response.headers_mut().insert(LINK, link(&url, "first")?);
                response
            }
            Next::End(progress) => {
                let mut response = StatusCode::NO_CONTENT.into_response();
                response.headers_mut().insert(LINK, link_to(progress)?);
                response
            }
            Next::Change(Change { path, object }, progress) => {
                let mut response = match object {
                    Some((metadata, body)) => {
                        let coding = choose(accepted.as_ref(), &metadata);
                        object_response(StatusCode::OK, coding, metadata, body).await?
                    }
                    None => (StatusCode::NO_CONTENT, [(TOMBSTONE, path.clone())]).into_response(),
                };
                let headers = response.headers_mut();
                headers.insert(REVISION, progress.read.into());
                headers.append(LINK, link(&to_url(&path), "canonical")?);
                headers.append(LINK, link_to(progress)?);
                response
            }
        };
        not_cached(&mut response);
        Ok(response)
    }

    /// Returns the first change that the reader hasn't read. If there is none yet, waits for
    /// it, but no longer than `wait` or until the server stops.
    async fn wait_for_change(
        &self,
        collection: &str,
        progress: Progress,
        with_body: bool,
        wait: Duration,
    ) -> Result<Next, Error> {
        let deadline = Instant::now() + wait;
        // Listen before looking, so that a change in between isn't missed.
        let mut news = self.store.news();
        let mut stopping = self.stopping.subscribe();

        self.node.catch_up().await.map_err(consensus)?;
        loop {
            let store = Arc::clone(&self.store);
            let name = collection.to_owned();
            let next =
                spawn_blocking(move || store.next_change(&name, progress, with_body)).await??;
            if !matches!(next, Next::End(_)) || wait.is_zero() {
                return Ok(next);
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
                _ = stopping.wait_for(|stopping| *stopping) => return Ok(next),
                heard = timeout_at(deadline, relevant_news) => if heard.is_err() {
                    return Ok(next);
                }
            }
        }
    }

    async fn list(&self, collection: String) -> Result<Response, Error> {
        self.node.catch_up().await.map_err(consensus)?;
        let store = Arc::clone(&self.store);
        let next = to_url(&collection);
        let listing = spawn_blocking(move || store.list(&collection)).await??;
        let listing = listing.ok_or_else(|| Error::refused(StatusCode::NOT_FOUND))?;

        let mut response = axum::Json(listing.objects).into_response();
        let headers = response.headers_mut();
        headers.insert(REVISION, listing.revision.into());
        let next = format!("{next}?lastRevision={}", listing.revision);
        headers.insert(LINK, link(&next, "next")?);
        not_cached(&mut response);
        Ok(response)
    }
}

/// Chooses the compression for an object.
fn choose(accepted: Option<&Accepted>, metadata: &Metadata) -> Option<Coding> {
    let header = metadata.headers.content_encoding.as_deref();
    coding::choose(
        accepted,
        metadata.uploaded_coding(),
        header,
        metadata.body.coding,
    )
}

/// Returns an object with a compression. There is none if the client refuses all we have.
async fn object_response(
    status: StatusCode,
    coding: Option<Coding>,
    metadata: Metadata,
    body: Option<Bytes>,
) -> Result<Response, Error> {
    let Some(coding) = coding else {
        let mut response = Error::Refused(
            StatusCode::NOT_ACCEPTABLE,
            "The object isn't available in an encoding that Accept-Encoding allows".to_owned(),
        )
        .into_response();
        response.headers_mut().insert(VARY, VARIES);
        return Ok(response);
    };
    let mut length = metadata.length_with(coding);
    let body = match body {
        None => Body::empty(),
        Some(body) if coding == metadata.body.coding => Body::from(body),
        Some(body) => {
            let mut pieces = Pieces::new(body, metadata.body.coding, coding)?;
            let (first, is_last) = pieces.next().await?;
            if is_last {
                length = Some(first.len() as u64);
                Body::from(first)
            } else {
                pieces.into_body(first)
            }
        }
    };

    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(ETAG, metadata.etag_with(coding).parse()?);
    headers.insert(VARY, VARIES);
    headers.insert(
        LAST_MODIFIED,
        httpdate::fmt_http_date(metadata.modified()).parse()?,
    );
    if status == StatusCode::OK {
        if let Some(length) = length {
            headers.insert(CONTENT_LENGTH, length.into());
        }
        if let Some(value) = &metadata.headers.content_type {
            headers.insert(CONTENT_TYPE, HeaderValue::from_bytes(value)?);
        }
        if coding != metadata.uploaded_coding() {
            if coding != Coding::Plain {
                headers.insert(CONTENT_ENCODING, HeaderValue::from_static(coding.name()));
            }
        } else if let Some(value) = &metadata.headers.content_encoding {
            headers.insert(CONTENT_ENCODING, HeaderValue::from_bytes(value)?);
        }
    }
    Ok(response)
}

/// A body that is converted to another compression while it is sent. Neither a thread nor much
/// memory is used while a slow client reads.
struct Pieces(Box<dyn Read + Send>);

impl Pieces {
    const SIZE: u64 = 256 * 1024;

    fn new(body: Bytes, from: Coding, to: Coding) -> io::Result<Self> {
        Ok(Self(coding::convert(body, from, to)?))
    }

    /// Returns the next piece, and whether it is the last one.
    async fn next(&mut self) -> io::Result<(Bytes, bool)> {
        let mut reader = std::mem::replace(&mut self.0, Box::new(io::empty()));
        let (reader, piece) = spawn_blocking(move || {
            let mut piece = Vec::new();
            let result = (&mut reader).take(Self::SIZE).read_to_end(&mut piece);
            (reader, result.map(|_| piece))
        })
        .await?;
        self.0 = reader;
        let piece = piece?;
        let is_last = (piece.len() as u64) < Self::SIZE;
        Ok((piece.into(), is_last))
    }

    fn into_body(self, first: Bytes) -> Body {
        let rest = stream::try_unfold(Some(self), |pieces| async {
            let Some(mut pieces) = pieces else {
                return Ok::<_, io::Error>(None);
            };
            let (piece, is_last) = pieces.next().await?;
            Ok(Some((piece, (!is_last).then_some(pieces))))
        });
        Body::from_stream(stream::once(async { Ok(first) }).chain(rest))
    }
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
        Outcome::Nothing | Outcome::TombstonesRemoved => {
            Err(anyhow::anyhow!("a command had no outcome").into())
        }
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
        let change = app
            .wait_for_change("/", Progress::default(), true, wait)
            .await;
        assert!(matches!(change, Ok(Next::End(_))));
        assert!(start.elapsed() >= wait);
    }
}
