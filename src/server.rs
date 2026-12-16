use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::Context;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{
    ALLOW, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, EXPECT, HeaderName,
    LAST_MODIFIED,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::net::TcpListener;
use tokio::task::spawn_blocking;

use crate::condition::{Condition, Malformed};
use crate::config::Config;
use crate::object::{Metadata, StoredHeaders};
use crate::store::{Command, Outcome, Store};
use crate::target::Target;
use crate::upload::{self, Uploads};

/// A server that has opened its data and claimed its port, but isn't serving yet.
pub struct Server {
    listener: TcpListener,
    app: Arc<App>,
}

struct App {
    store: Arc<Store>,
    uploads: Uploads,
}

impl Server {
    pub async fn bind(config: &Config) -> anyhow::Result<Self> {
        let data_dir = config.data_dir.clone();
        let store = spawn_blocking(move || {
            std::fs::create_dir_all(&data_dir)
                .with_context(|| format!("can't create data directory {}", data_dir.display()))?;
            Store::open(&data_dir)
        })
        .await??;
        let listener = TcpListener::bind(config.listen)
            .await
            .with_context(|| format!("can't listen on {}", config.listen))?;
        Ok(Self {
            listener,
            app: Arc::new(App {
                store: Arc::new(store),
                uploads: Uploads::new(config.max_object_size),
            }),
        })
    }

    /// The address actually in use, which matters when the configured port is 0.
    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    /// Serves requests until `shutdown` completes, then lets open requests finish.
    pub async fn run(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> anyhow::Result<()> {
        // Every path belongs to the user's data, so there are no routes: one handler
        // decides from the path what the request is about.
        let router = Router::new().fallback(handle).with_state(self.app);
        axum::serve(self.listener, router)
            .with_graceful_shutdown(shutdown)
            .await?;
        Ok(())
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
            _ => Ok((
                StatusCode::METHOD_NOT_ALLOWED,
                [(ALLOW, "GET, HEAD, PUT, DELETE")],
                "Method Not Allowed\n",
            )
                .into_response()),
        },
        Target::Collection(_) => Err(Error::Refused(
            StatusCode::NOT_IMPLEMENTED,
            "Collections are not implemented yet".to_owned(),
        )),
    }
}

impl App {
    async fn get(&self, path: String, request: Request) -> Result<Response, Error> {
        let condition = condition(request.headers())?;
        let with_body = request.method() == Method::GET;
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

    async fn put(&self, path: String, request: Request) -> Result<Response, Error> {
        let condition = condition(request.headers())?;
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
        let store = Arc::clone(&self.store);
        let (outcome, etag) = spawn_blocking(move || {
            let metadata = Metadata::new(headers, &upload.bytes, modified);
            let etag = metadata.etag.clone();
            let outcome = store.apply(&Command::Put {
                path,
                metadata,
                body: upload.bytes.clone(),
                condition,
            })?;
            anyhow::Ok((outcome, etag))
        })
        .await??;

        Ok((status(outcome)?, [(ETAG, etag)]).into_response())
    }

    async fn delete(&self, path: String, request: Request) -> Result<Response, Error> {
        let condition = condition(request.headers())?;
        let store = Arc::clone(&self.store);
        let outcome =
            spawn_blocking(move || store.apply(&Command::Delete { path, condition })).await??;
        Ok(status(outcome)?.into_response())
    }
}

fn status(outcome: Outcome) -> Result<StatusCode, Error> {
    match outcome {
        Outcome::Created => Ok(StatusCode::CREATED),
        Outcome::Replaced | Outcome::Deleted => Ok(StatusCode::NO_CONTENT),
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
