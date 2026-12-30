use std::io::{Write, stderr, stdout};

use anyhow::Context;
use clap::Parser;
use stashdb::config::Config;
use stashdb::server::Server;
use tokio::signal::unix::{SignalKind, signal};
use tracing::Level;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::writer::MakeWriterExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::parse();
    tracing_subscriber::fmt()
        .with_writer(stderr.with_max_level(Level::WARN).or_else(stdout))
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,openraft=warn")),
        )
        .init();

    if config.forget_other_servers {
        let forgotten =
            stashdb::raft::forget_other_servers(&config.data_dir, config.certificates().as_ref())
                .await?;
        tracing::info!("servers {forgotten:?} have been forgotten. This server can continue alone");
        return Ok(());
    }

    // Install the handlers before announcing the address, so that a signal sent as soon
    // as the server is known to be up still shuts it down cleanly.
    let mut terminate = signal(SignalKind::terminate()).context("can't handle SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("can't handle SIGINT")?;

    let server = Server::bind(&config).await?;
    let address = server.local_addr()?;

    // Always printed in this form, whatever is logged, so that scripts and tests can
    // find the address when the port was picked automatically.
    let mut stdout = stdout();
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
