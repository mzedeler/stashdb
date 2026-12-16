//! Uploads that go wrong. These talk to the server over a plain socket, to send broken
//! requests and to control when the answer is read.

use std::net::SocketAddr;

use clap::Parser;
use stashdb::config::Config;
use stashdb::server::Server;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn start(directory: &TempDir) -> SocketAddr {
    let data_dir = directory.path().to_str().unwrap();
    let config = Config::parse_from(["stashdb", "--listen", "127.0.0.1:0", "--data-dir", data_dir]);
    let server = Server::bind(&config).await.unwrap();
    let address = server.local_addr().unwrap();
    tokio::spawn(server.run(std::future::pending()));
    address
}

/// Sends a complete request and returns the whole response.
async fn ask(address: SocketAddr, request: &str) -> String {
    let mut connection = TcpStream::connect(address).await.unwrap();
    connection.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    connection.read_to_string(&mut answer).await.unwrap();
    answer
}

async fn get(address: SocketAddr) -> String {
    let request = "GET /a HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n";
    ask(address, request).await
}

/// Sends the beginning of a request, hangs up, and waits for the server to do the same.
/// Returns what the server said, which is usually nothing.
async fn break_off(address: SocketAddr, request: &str) -> String {
    let mut connection = TcpStream::connect(address).await.unwrap();
    connection.write_all(request.as_bytes()).await.unwrap();
    connection.shutdown().await.unwrap();
    let mut answer = String::new();
    let _ = connection.read_to_string(&mut answer).await;
    answer
}

const BROKEN: [&str; 2] = [
    "PUT /a HTTP/1.1\r\nHost: test\r\nContent-Length: 100\r\n\r\nonly this",
    "PUT /a HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\n\r\n9\r\nonly this\r\n",
];

#[tokio::test]
async fn a_broken_upload_creates_nothing() {
    let directory = TempDir::new().unwrap();
    let address = start(&directory).await;
    for request in BROKEN {
        let answer = break_off(address, request).await;
        assert!(!answer.starts_with("HTTP/1.1 2"), "{answer}");
        let answer = get(address).await;
        assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
    }
}

#[tokio::test]
async fn a_broken_upload_keeps_the_existing_object() {
    let directory = TempDir::new().unwrap();
    let address = start(&directory).await;
    let complete =
        "PUT /a HTTP/1.1\r\nHost: test\r\nContent-Length: 8\r\nConnection: close\r\n\r\noriginal";
    let answer = ask(address, complete).await;
    assert!(answer.starts_with("HTTP/1.1 201"), "{answer}");
    for request in BROKEN {
        break_off(address, request).await;
        let answer = get(address).await;
        assert!(answer.ends_with("\r\n\r\noriginal"), "{answer}");
    }
}

#[tokio::test]
async fn a_client_that_sends_too_much_is_told_so() {
    let directory = TempDir::new().unwrap();
    let address = start(&directory).await;
    // Over the default limit of 16 MiB, and too much to fit in any socket buffer.
    let size = 20 * 1024 * 1024;
    let request = format!(
        "PUT /a HTTP/1.1\r\nHost: test\r\nConnection: close\r\nContent-Length: {size}\r\n\r\n{}",
        "x".repeat(size)
    );
    let answer = ask(address, &request).await;
    assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");
}

#[tokio::test]
async fn a_client_that_asks_first_is_refused_without_sending_the_body() {
    let directory = TempDir::new().unwrap();
    let address = start(&directory).await;
    let request = "PUT /a HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\
        Expect: 100-continue\r\nContent-Length: 20000000\r\n\r\n";
    let answer = ask(address, request).await;
    assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");
}
