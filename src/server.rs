use std::future::Future;
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::Path;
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
use crate::condition::{Condition, Malformed, Tags, Version};
use crate::config::Config;
use crate::digest::{Expected, Problem, Wanted};
use crate::object::{Metadata, StoredHeaders};
use crate::raft::{self, Node};
use crate::store::{
    Change, Command, Expiring, Next, Outcome, Progress, State as Found, Store, Stream, from_millis,
    to_millis,
};
use crate::target::{Target, collections_above, to_url};
use crate::upload::{self, Uploads};

const REVISION: HeaderName = HeaderName::from_static("revision");
const IDEMPOTENCY_KEY: HeaderName = HeaderName::from_static("idempotency-key");
const LONGEST_IDEMPOTENCY_KEY: usize = 255;
const TOMBSTONE: HeaderName = HeaderName::from_static("tombstone");
/// Tells caches that the answer depends on what the client accepts.
const VARIES: HeaderValue = HeaderValue::from_static("Accept-Encoding");
const MAX_REVISION: HeaderName = HeaderName::from_static("max-revision");
/// The links to more of them would make the answer long.
const MOST_STREAMS: u64 = 64;
const LONG_POLL: HeaderName = HeaderName::from_static("long-poll");

/// How many collections an object can be in. All of them can come into being with it, so one request
/// could create thousands otherwise.
const DEEPEST: usize = 100;

/// How long a long-poll waits before it answers that there is nothing new. Many proxies
/// break connections that are silent for a minute.
const LONGEST_WAIT: Duration = Duration::from_secs(50);

/// A server that has opened its data and claimed its port, but isn't serving yet.
pub struct Server {
    listener: TcpListener,
    app: Arc<App>,
    /// What is removed after some time.
    expiring: [(Expiring, Option<Duration>); 2],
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
            create_directory(&data_dir)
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
            expiring: [
                (Expiring::Tombstones, config.keep_tombstones.0),
                (Expiring::IdempotencyKeys, config.keep_idempotency_keys.0),
            ],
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
        let removing = self.expiring.map(|(what, keep)| {
            let app = Arc::clone(&app);
            async move { tokio::join!(expire(app, what, keep)) }
        });
        let removing = futures_util::future::join_all(removing);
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
            _ = removing => unreachable!("goes on forever"),
        }
    }
}

/// Creates a directory, and the ones above it, so that they are still there after a power failure.
fn create_directory(directory: &Path) -> std::io::Result<()> {
    if directory.is_dir() {
        return Ok(());
    }
    let parent = match directory.parent() {
        Some(parent) if parent != Path::new("") => parent,
        _ => Path::new("."),
    };
    create_directory(parent)?;
    match std::fs::create_dir(directory) {
        // Somebody else may have been faster.
        Err(error) if !directory.is_dir() => return Err(error),
        _ => {}
    }
    std::fs::File::open(parent)?.sync_all()
}

/// Removes things when they are old enough. The server that leads does it for all, so its
/// setting is the one that counts.
async fn expire(app: Arc<App>, what: Expiring, keep: Option<Duration>) {
    let Some(keep) = keep else {
        return std::future::pending().await;
    };
    let pause = (keep / 10).clamp(Duration::from_millis(100), Duration::from_secs(60));
    loop {
        sleep(pause).await;
        while app.node.is_leading() {
            let before = to_millis(SystemTime::now()).saturating_sub(keep.as_millis() as u64);
            let store = Arc::clone(&app.store);
            let found = spawn_blocking(move || store.has_expired(what, before)).await;
            if !matches!(found, Ok(Ok(true))) {
                break;
            }
            let command = Command::Expire { what, before };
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
            Method::GET | Method::HEAD => match Reading::of(&request)? {
                Reading::Changes(progress, stream) => {
                    app.feed(path, progress, stream, request).await
                }
                Reading::Streams(count) => app.streams(path, count).await,
            },
            Method::POST => {
                if let Some((name, _)) = parameters(&request).next() {
                    return Err(unknown_parameter(name));
                }
                app.post(path, request).await
            }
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

/// The names and values in the query string.
fn parameters(request: &Request) -> impl Iterator<Item = (&str, &str)> {
    let parameters = request.uri().query().unwrap_or_default().split('&');
    parameters
        .filter(|parameter| !parameter.is_empty())
        .map(|parameter| parameter.split_once('=').unwrap_or((parameter, "")))
}

/// Ignoring a parameter of a collection would give the client something else than it asked for.
fn unknown_parameter(name: &str) -> Error {
    Error::Refused(
        StatusCode::BAD_REQUEST,
        format!("Unknown parameter: {name}"),
    )
}

/// What the reader of a feed asks for.
enum Reading {
    /// The next change, in a stream or in the whole feed.
    Changes(Progress, Option<Stream>),
    /// Links to so many streams.
    Streams(u64),
}

impl Reading {
    fn of(request: &Request) -> Result<Self, Error> {
        let refused = |reason| Error::Refused(StatusCode::BAD_REQUEST, reason);
        let (mut read, mut begun, mut streams, mut stream) = (None, None, None, None);
        for (name, value) in parameters(request) {
            let number = match name {
                "lastRevision" => &mut read,
                "begun" => &mut begun,
                "streams" => &mut streams,
                "stream" => &mut stream,
                _ => return Err(unknown_parameter(name)),
            };
            let value = value.parse::<u64>();
            *number = Some(value.map_err(|_| refused(format!("{name} must be a number")))?);
        }
        if streams.is_some_and(|count| !(1..=MOST_STREAMS).contains(&count)) {
            return Err(refused(format!("streams must be 1 to {MOST_STREAMS}")));
        }
        let progress = Progress {
            read: read.unwrap_or_default(),
            begun: begun.unwrap_or_default(),
        };
        match (streams, stream, read, begun) {
            (None, None, _, _) => Ok(Self::Changes(progress, None)),
            (Some(count), None, None, None) => Ok(Self::Streams(count)),
            // Without `begun`, nobody knows where the stream ends.
            (Some(count), Some(number), _, Some(_)) if number < count => {
                Ok(Self::Changes(progress, Some(Stream { number, count })))
            }
            _ => Err(refused("These parameters don't fit together".to_owned())),
        }
    }
}

impl App {
    async fn get(&self, path: String, request: Request) -> Result<Response, Error> {
        let condition = condition(request.headers())?;
        let wishes = Wishes::of(&request);
        self.node.catch_up().await.map_err(consensus)?;
        let store = Arc::clone(&self.store);

        let (status, wishes, metadata, body) = spawn_blocking(move || {
            let mut status = StatusCode::OK;
            let found = store.get(&path, |metadata| {
                let version = metadata.version();
                let etag = wishes.choose(metadata).map(|c| metadata.etag_with(c));
                let chosen = etag.as_deref().map(|etag| Version { etag, ..version });
                if !condition.match_holds(Some(version)) {
                    status = StatusCode::PRECONDITION_FAILED;
                } else if !condition.is_news(chosen) {
                    status = StatusCode::NOT_MODIFIED;
                }
                wishes.need_body() && status == StatusCode::OK
            })?;
            match found {
                Some((metadata, body)) => Ok((status, wishes, metadata, body)),
                None => Err(Error::refused(StatusCode::NOT_FOUND)),
            }
        })
        .await??;

        if status == StatusCode::PRECONDITION_FAILED {
            return Err(Error::refused(status));
        }
        object_response(status, &wishes, metadata, body).await
    }

    async fn put(&self, path: String, request: Request) -> Result<Response, Error> {
        let condition = condition(request.headers())?;
        let (outcome, etag) = self.store_body(path, condition, None, request).await?;
        written(&outcome, &etag)
    }

    /// Adds an object with a generated name to a collection.
    async fn post(&self, collection: String, request: Request) -> Result<Response, Error> {
        // Names start with the time, so that they sort roughly in order of creation.
        let mut path = format!("{collection}{}", Uuid::now_v7());
        let only_if_new = Condition {
            if_none_match: Some(Tags::Any),
            ..Condition::default()
        };
        let key = idempotency_key(request.headers())?;
        let (outcome, etag) = self
            .store_body(path.clone(), only_if_new, key, request)
            .await?;
        let mut response = written(&outcome, &etag)?;
        if let Outcome::Repeated { path: first, .. } = outcome {
            path = first;
        }
        let url = to_url(&path);
        let headers = response.headers_mut();
        headers.insert(LINK, link(&url, "canonical")?);
        headers.insert(LOCATION, url.parse()?);
        Ok(response)
    }

    /// Returns the outcome and the ETag.
    async fn store_body(
        &self,
        path: String,
        condition: Condition,
        idempotency_key: Option<String>,
        request: Request,
    ) -> Result<(Outcome, String), Error> {
        if collections_above(&path).nth(DEEPEST).is_some() {
            return Err(Error::Refused(
                StatusCode::BAD_REQUEST,
                format!("An object can't be in more than {DEEPEST} collections"),
            ));
        }
        if request.headers().contains_key(CONTENT_RANGE) {
            // Storing a part as if it were the whole object would lose data.
            return Err(Error::Refused(
                StatusCode::BAD_REQUEST,
                "Partial PUT is not supported".to_owned(),
            ));
        }
        let expected = Expected::from_headers(request.headers()).map_err(|problem| {
            let reason = match problem {
                Problem::Malformed(name) => format!("Malformed {name} header"),
                Problem::Unsupported(name) => {
                    format!("{name} has neither sha-256 nor sha-512, which are supported")
                }
            };
            Error::Refused(StatusCode::BAD_REQUEST, reason)
        })?;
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
            if !expected.matches(&upload.bytes) {
                return Err(Error::Refused(
                    StatusCode::BAD_REQUEST,
                    "The body doesn't match its checksum".to_owned(),
                ));
            }
            let prepared = Metadata::prepare(headers, upload.bytes.clone(), modified, limit);
            Ok((upload, prepared))
        })
        .await??;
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
            idempotency_key,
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

        Ok((outcome, etag))
    }

    async fn delete(&self, path: String, request: Request) -> Result<Response, Error> {
        let condition = condition(request.headers())?;
        let command = Command::Delete {
            path,
            condition,
            time: 0, // The leader decides.
        };
        let outcome = self.node.submit(command).await.map_err(consensus)?;
        Ok(status(&outcome)?.into_response())
    }

    /// Returns links to the streams that a feed can be read in, and to what comes after them.
    async fn streams(&self, collection: String, count: u64) -> Result<Response, Error> {
        self.node.catch_up().await.map_err(consensus)?;
        let store = Arc::clone(&self.store);
        let url = to_url(&collection);
        let last = spawn_blocking(move || store.last_revision(&collection)).await??;
        let Some(last) = last else {
            return Err(Error::refused(StatusCode::NOT_FOUND));
        };
        let begin = Progress {
            read: 0,
            begun: last,
        };
        // In one header, because some clients only accept a hundred.
        let mut links: Vec<_> = (0..count)
            .map(|number| {
                let target = next_url(&url, begin, Some(Stream { number, count }));
                format!("<{target}>; rel=first; title=\"stream {number}\"")
            })
            .collect();
        let rest = Progress {
            read: last,
            begun: 0,
        };
        links.push(format!("<{}>; rel=next", next_url(&url, rest, None)));
        let mut response = StatusCode::OK.into_response();
        let headers = response.headers_mut();
        headers.insert(MAX_REVISION, last.into());
        headers.insert(LINK, links.join(", ").parse()?);
        not_cached(&mut response);
        Ok(response)
    }

    async fn feed(
        &self,
        collection: String,
        progress: Progress,
        stream: Option<Stream>,
        request: Request,
    ) -> Result<Response, Error> {
        let wishes = Wishes::of(&request);
        let wait = request
            .headers()
            .get(LONG_POLL)
            .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"true"));
        let wait = if wait { LONGEST_WAIT } else { Duration::ZERO };

        let url = to_url(&collection);
        let with_body = wishes.need_body();
        let next = match stream {
            None => {
                self.wait_for_change(&collection, progress, with_body, wait)
                    .await?
            }
            // Nothing is ever added to a stream, so there is nothing to wait for.
            Some(stream) => {
                self.node.catch_up().await.map_err(consensus)?;
                let store = Arc::clone(&self.store);
                spawn_blocking(move || {
                    store.next_in_stream(&collection, progress, stream, with_body)
                })
                .await??
            }
        };
        let link_to = |progress| link(&next_url(&url, progress, stream), "next");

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
                if stream.is_none() {
                    response.headers_mut().insert(LINK, link_to(progress)?);
                }
                response
            }
            Next::Change(Change { path, state }, progress) => {
                let mut response = match state {
                    Found::Object(metadata, body) => {
                        object_response(StatusCode::OK, &wishes, metadata, body).await?
                    }
                    Found::Collection => StatusCode::NO_CONTENT.into_response(),
                    Found::Deleted => {
                        (StatusCode::NO_CONTENT, [(TOMBSTONE, path.clone())]).into_response()
                    }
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
}

/// What a client would like the answer to be like.
struct Wishes {
    with_body: bool,
    accepted: Option<Accepted>,
    digests: Wanted,
}

impl Wishes {
    fn of(request: &Request) -> Self {
        Self {
            with_body: request.method() == Method::GET,
            accepted: Accepted::from_headers(request.headers()),
            digests: Wanted::from_headers(request.headers()),
        }
    }

    fn need_body(&self) -> bool {
        self.with_body || !self.digests.is_empty()
    }

    /// Chooses the compression for an object.
    fn choose(&self, metadata: &Metadata) -> Option<Coding> {
        let header = metadata.headers.content_encoding.as_deref();
        coding::choose(
            self.accepted.as_ref(),
            metadata.uploaded_coding(),
            header,
            metadata.body.coding,
        )
    }
}

/// Returns an object in the way that the client would like it.
async fn object_response(
    status: StatusCode,
    wishes: &Wishes,
    metadata: Metadata,
    body: Option<Bytes>,
) -> Result<Response, Error> {
    let Some(coding) = wishes.choose(&metadata) else {
        let mut response = Error::Refused(
            StatusCode::NOT_ACCEPTABLE,
            "The object isn't available in an encoding that Accept-Encoding allows".to_owned(),
        )
        .into_response();
        response.headers_mut().insert(VARY, VARIES);
        return Ok(response);
    };
    let stored = metadata.body.coding;
    let digests = match &body {
        Some(body) if !wishes.digests.is_empty() => {
            let (body, wanted) = (body.clone(), wishes.digests.clone());
            // Converts the body once more, because the checksum is sent first.
            let convert = move || coding::convert(body.clone(), stored, coding);
            spawn_blocking(move || wanted.answer(convert)).await??
        }
        _ => Vec::new(),
    };
    let body = body.filter(|_| wishes.with_body);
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
    for (name, value) in digests {
        headers.insert(name, value.parse()?);
    }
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

/// Where a reader that has come so far gets the next change.
fn next_url(collection: &str, progress: Progress, stream: Option<Stream>) -> String {
    let Progress { read, begun } = progress;
    if let Some(Stream { number, count }) = stream {
        return format!(
            "{collection}?lastRevision={read}&begun={begun}&streams={count}&stream={number}"
        );
    }
    match progress.begun_ahead() {
        Some(begun) => format!("{collection}?lastRevision={read}&begun={begun}"),
        None => format!("{collection}?lastRevision={read}"),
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

/// The answer to a request that stores an object, unless it was refused.
fn written(outcome: &Outcome, etag: &str) -> Result<Response, Error> {
    let mut response = status(outcome)?.into_response();
    let headers = response.headers_mut();
    headers.insert(ETAG, etag.parse()?);
    if let Some(modified) = outcome.modified() {
        let modified = httpdate::fmt_http_date(from_millis(modified));
        headers.insert(LAST_MODIFIED, modified.parse()?);
    }
    Ok(response)
}

fn status(outcome: &Outcome) -> Result<StatusCode, Error> {
    match outcome {
        // A repeated request gets the same answer as the first one.
        Outcome::Created { .. } | Outcome::Repeated { .. } => Ok(StatusCode::CREATED),
        Outcome::KeyReused => Err(Error::Refused(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Another request has used this Idempotency-Key".to_owned(),
        )),
        Outcome::Conflict { path } => Err(Error::Refused(
            StatusCode::CONFLICT,
            if path.ends_with('/') {
                format!("There is a collection {path}, so there can't be an object of that name")
            } else {
                format!("{path} is an object, so there can't be anything below it")
            },
        )),
        Outcome::Replaced { .. } | Outcome::Deleted => Ok(StatusCode::NO_CONTENT),
        Outcome::Nothing | Outcome::Expired => {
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

fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, Error> {
    let mut lines = headers.get_all(IDEMPOTENCY_KEY).iter();
    let Some(key) = lines.next() else {
        return Ok(None);
    };
    let key = key.to_str().ok().filter(|key| {
        !key.is_empty() && key.len() <= LONGEST_IDEMPOTENCY_KEY && lines.next().is_none()
    });
    match key {
        Some(key) => Ok(Some(key.to_owned())),
        None => Err(Error::Refused(
            StatusCode::BAD_REQUEST,
            format!("Idempotency-Key must have 1 to {LONGEST_IDEMPOTENCY_KEY} ASCII characters"),
        )),
    }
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
