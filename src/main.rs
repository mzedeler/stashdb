use std::io::Write;

use anyhow::Context;
use clap::Parser;
use stashdb::config::Config;
use stashdb::server::Server;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,openraft=warn")),
        )
        .init();

    // Install the handlers before announcing the address, so that a signal sent as soon
    // as the server is known to be up still shuts it down cleanly.
    let mut terminate = signal(SignalKind::terminate()).context("can't handle SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("can't handle SIGINT")?;

    let server = Server::bind(&config).await?;
    let address = server.local_addr()?;

    // Logs go to stderr. This is the only line on stdout, so that scripts and tests can
    // find the address when the port was picked automatically.
    let mut stdout = std::io::stdout();
    writeln!(stdout, "listening on http://{address}")?;
    stdout.flush()?;

    server
        .run(async move {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
            tracing::info!("shutting down");
        })
        .await
}
