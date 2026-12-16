//! Connections between the servers. Tests of this crate use simulated ones instead, see
//! `src/raft/simulation/transport.rs`.

use std::io;
use std::time::Duration;

use axum::serve::{Listener, ListenerExt};
use hyper_util::client::legacy::connect::HttpConnector;
use tokio::net::TcpListener;

pub type Connector = HttpConnector;

pub fn connector(timeout: Duration) -> Connector {
    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    connector.set_connect_timeout(Some(timeout));
    connector
}

pub async fn listen(address: &str) -> io::Result<impl Listener<Addr: std::fmt::Debug>> {
    let listener = TcpListener::bind(address).await?;
    Ok(listener.tap_io(|connection| {
        let _ = connection.set_nodelay(true);
    }))
}
