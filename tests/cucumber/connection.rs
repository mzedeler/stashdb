//! A plain connection to the server, for what a well-behaved HTTP client doesn't do:
//! pausing in the middle of an upload, or breaking it off.

use std::time::Instant;

use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::world::Reply;

/// How the server can tell where a body ends.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Framing {
    Length,
    Chunks,
}

#[derive(Debug)]
pub struct Upload {
    stream: TcpStream,
    framing: Framing,
    unsent: Vec<u8>,
    pub begun: Instant,
}

impl Upload {
    /// Sends everything except the second half of the body.
    pub async fn begin(url: &str, path: &str, framing: Framing, mut body: Vec<u8>) -> Self {
        let header = match framing {
            Framing::Length => format!("Content-Length: {}", body.len()),
            Framing::Chunks => "Transfer-Encoding: chunked".to_owned(),
        };
        let unsent = body.split_off(body.len() / 2);
        let mut upload = Self {
            stream: request(url, path, &header).await,
            framing,
            unsent,
            begun: Instant::now(),
        };
        upload.send(&body).await;
        upload
    }

    async fn send(&mut self, part: &[u8]) {
        if self.framing == Framing::Length {
            self.stream.write_all(part).await.unwrap();
            return;
        }
        // Several chunks, because a single one would be too easy.
        for chunk in part.chunks(1000) {
            let size = format!("{:x}\r\n", chunk.len());
            self.stream.write_all(size.as_bytes()).await.unwrap();
            self.stream.write_all(chunk).await.unwrap();
            self.stream.write_all(b"\r\n").await.unwrap();
        }
    }

    pub async fn finish(mut self) -> Reply {
        let rest = std::mem::take(&mut self.unsent);
        self.send(&rest).await;
        if self.framing == Framing::Chunks {
            self.stream.write_all(b"0\r\n\r\n").await.unwrap();
        }
        self.reply().await
    }

    /// Waits for an answer without sending the rest.
    pub async fn reply(mut self) -> Reply {
        let mut answer = Vec::new();
        self.stream.read_to_end(&mut answer).await.unwrap();
        parse(&answer)
    }

    /// Hangs up, and waits until the server has noticed.
    pub async fn break_off(mut self) {
        self.stream.shutdown().await.unwrap();
        let mut answer = Vec::new();
        let _ = self.stream.read_to_end(&mut answer).await;
        assert!(!answer.starts_with(b"HTTP/1.1 2"), "the upload succeeded");
    }
}

/// Asks with `Expect: 100-continue` whether a body is welcome, without sending it.
pub async fn ask(url: &str, path: &str, size: usize) -> Reply {
    let headers = format!("Expect: 100-continue\r\nContent-Length: {size}");
    let mut stream = request(url, path, &headers).await;
    let mut answer = Vec::new();
    while !answer.windows(4).any(|end| end == b"\r\n\r\n") {
        assert_ne!(stream.read_buf(&mut answer).await.unwrap(), 0, "no answer");
    }
    parse(&answer)
}

async fn request(url: &str, path: &str, headers: &str) -> TcpStream {
    let address = url.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(address).await.unwrap();
    let head =
        format!("PUT {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{headers}\r\n\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    stream
}

fn parse(answer: &[u8]) -> Reply {
    let end = answer
        .windows(4)
        .position(|end| end == b"\r\n\r\n")
        .expect("incomplete response");
    let head = std::str::from_utf8(&answer[..end]).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split(' ').nth(1).unwrap();
    let mut headers = HeaderMap::new();
    for line in lines {
        let (name, value) = line.split_once(": ").unwrap();
        headers.append(
            name.parse::<HeaderName>().unwrap(),
            value.parse::<HeaderValue>().unwrap(),
        );
    }
    Reply {
        status: status.parse::<StatusCode>().unwrap(),
        headers,
        body: answer[end + 4..].to_vec(),
    }
}
