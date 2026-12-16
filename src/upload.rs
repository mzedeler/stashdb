//! Receiving request bodies.

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use http_body_util::BodyExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

use crate::config::LARGEST_OBJECT_SIZE;

/// Bodies are held in memory until they are stored, so this is roughly how much memory
/// uploads can use together. Further uploads wait for their turn.
const TOTAL_SIZE: usize = 4 * LARGEST_OBJECT_SIZE as usize;

/// How long a client can stay silent before its upload is abandoned. Without this, a few
/// stalled clients could block everybody else's uploads.
const SILENCE: Duration = Duration::from_secs(30);

/// How much of a refused upload to read and throw away. Most clients only look for an
/// answer after sending everything, and would otherwise see a broken connection.
const DISCARD: usize = LARGEST_OBJECT_SIZE as usize;

pub struct Uploads {
    max_size: usize,
    memory: Arc<Semaphore>,
}

/// A complete body. Counts towards the memory limit until it is dropped.
#[derive(Debug)]
pub struct Upload {
    pub bytes: Bytes,
    _memory: OwnedSemaphorePermit,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    TooLarge,
    /// The client went away, or broke the protocol, before the end of the body.
    Incomplete,
    TimedOut,
}

impl Error {
    pub fn status(&self) -> StatusCode {
        match self {
            Error::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Error::Incomplete => StatusCode::BAD_REQUEST,
            Error::TimedOut => StatusCode::REQUEST_TIMEOUT,
        }
    }
}

impl Uploads {
    pub fn new(max_size: u64) -> Self {
        Self::with_total(max_size as usize, TOTAL_SIZE)
    }

    pub fn max_size(&self) -> u64 {
        self.max_size as u64
    }

    fn with_total(max_size: usize, total: usize) -> Self {
        Self {
            max_size,
            memory: Arc::new(Semaphore::new(total)),
        }
    }

    /// Receives a whole body, or nothing: a body that breaks off is an error.
    ///
    /// `asks_first` is for clients that sent `Expect: 100-continue`. They wait for an
    /// answer before sending the body, so a refusal can be immediate.
    pub async fn receive(&self, mut body: Body, asks_first: bool) -> Result<Upload, Error> {
        let result = self.read(&mut body).await;
        if matches!(result, Err(Error::TooLarge)) && !asks_first {
            discard(body).await;
        }
        result
    }

    async fn read(&self, body: &mut Body) -> Result<Upload, Error> {
        use axum::body::HttpBody;

        // Known if the client sent Content-Length.
        let size = body.size_hint().upper();
        if size.is_some_and(|size| size > self.max_size as u64) {
            return Err(Error::TooLarge);
        }
        let reserved = size.map_or(self.max_size, |size| size as usize);
        let memory = Arc::clone(&self.memory)
            .acquire_many_owned(reserved as u32)
            .await
            .expect("the semaphore is never closed");

        let mut bytes = Vec::with_capacity(size.map_or(0, |size| size as usize));
        while let Some(frame) = timeout(SILENCE, body.frame())
            .await
            .map_err(|_| Error::TimedOut)?
        {
            let frame = frame.map_err(|_| Error::Incomplete)?;
            if let Some(data) = frame.data_ref() {
                if bytes.len() + data.len() > self.max_size {
                    return Err(Error::TooLarge);
                }
                bytes.extend_from_slice(data);
            }
        }
        Ok(Upload {
            bytes: bytes.into(),
            _memory: memory,
        })
    }
}

async fn discard(mut body: Body) {
    let mut left = DISCARD;
    while let Ok(Some(Ok(frame))) = timeout(SILENCE, body.frame()).await {
        let size = frame.data_ref().map_or(0, Bytes::len);
        if size > left {
            return;
        }
        left -= size;
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use axum::body::HttpBody;
    use http_body_util::Full;
    use http_body_util::combinators::UnsyncBoxBody;

    use super::*;

    /// A body without a known size, like one sent with chunked encoding. It stalls at the
    /// end if it isn't complete.
    struct Chunked {
        data: UnsyncBoxBody<Bytes, Infallible>,
        complete: bool,
    }

    fn chunked(size: usize, complete: bool) -> Body {
        Body::new(Chunked {
            data: Full::new(Bytes::from(vec![0; size])).boxed_unsync(),
            complete,
        })
    }

    impl HttpBody for Chunked {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
        ) -> Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
            match Pin::new(&mut self.data).poll_frame(context) {
                Poll::Ready(None) if !self.complete => Poll::Pending,
                other => other,
            }
        }
    }

    #[tokio::test]
    async fn the_limit_applies_with_and_without_a_known_size() {
        let uploads = Uploads::with_total(10, 100);
        for body in [Body::from(vec![0; 10]), chunked(10, true)] {
            assert_eq!(uploads.receive(body, false).await.unwrap().bytes.len(), 10);
        }
        for body in [Body::from(vec![0; 11]), chunked(11, true)] {
            assert_eq!(
                uploads.receive(body, false).await.unwrap_err(),
                Error::TooLarge
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_client_is_given_up_on() {
        let uploads = Uploads::with_total(10, 10);
        let error = uploads.receive(chunked(5, false), false).await.unwrap_err();
        assert_eq!(error, Error::TimedOut);
        // Its memory is available again.
        uploads.receive(chunked(10, true), false).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn uploads_wait_when_memory_is_used_up() {
        let uploads = Uploads::with_total(10, 10);
        let first = uploads
            .receive(Body::from(vec![0; 6]), false)
            .await
            .unwrap();
        let mut second = Box::pin(uploads.receive(Body::from(vec![0; 6]), false));
        timeout(Duration::from_secs(1), &mut second)
            .await
            .expect_err("there was no memory left");
        drop(first);
        second.await.unwrap();
    }
}
