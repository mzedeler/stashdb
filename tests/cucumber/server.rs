//! Starts and stops the stashdb executable.

use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const PATIENCE: Duration = Duration::from_secs(10);

/// A running server. The process is killed when this is dropped.
#[derive(Debug)]
pub struct Server {
    process: Child,
    pub url: String,
    errors: JoinHandle<String>,
}

/// What a server left behind when it failed to start.
#[derive(Debug)]
pub struct Failure {
    pub status: ExitStatus,
    pub stderr: String,
}

impl Server {
    pub async fn start(
        data_dir: &Path,
        options: &[String],
        environment: &[(String, String)],
    ) -> Result<Self, Failure> {
        let mut process = Command::new(env!("CARGO_BIN_EXE_stashdb"))
            .args(["--listen", "127.0.0.1:0", "--data-dir"])
            .arg(data_dir)
            .args(options)
            .envs(environment.iter().cloned())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("can't run the stashdb executable");

        // Keep reading stderr for as long as the server runs, so it never blocks on a
        // full pipe.
        let mut stderr = process.stderr.take().unwrap();
        let errors = tokio::spawn(async move {
            let mut text = Vec::new();
            stderr.read_to_end(&mut text).await.unwrap();
            String::from_utf8_lossy(&text).into_owned()
        });

        let mut line = String::new();
        let mut stdout = BufReader::new(process.stdout.take().unwrap());
        timeout(PATIENCE, stdout.read_line(&mut line))
            .await
            .expect("the server didn't announce its address in time")
            .unwrap();

        match line.trim().strip_prefix("listening on ") {
            Some(url) => Ok(Self {
                process,
                url: url.to_owned(),
                errors,
            }),
            None => Err(Failure {
                status: wait(&mut process).await,
                stderr: errors.await.unwrap(),
            }),
        }
    }

    /// Asks the server to stop, like an init system would.
    pub async fn stop(self) -> ExitStatus {
        self.stop_with("TERM").await
    }

    pub async fn stop_with(mut self, signal: &str) -> ExitStatus {
        self.signal(signal).await;
        wait(&mut self.process).await
    }

    /// Waits for a server that stops by itself.
    pub async fn exit(mut self) -> Failure {
        let status = wait(&mut self.process).await;
        Failure {
            status,
            stderr: self.errors.await.unwrap(),
        }
    }

    /// Sends a signal that doesn't end the server.
    pub async fn signal(&self, signal: &str) {
        let pid = self.process.id().expect("the server has already exited");
        let sent = Command::new("kill")
            .args([&format!("-{signal}"), &pid.to_string()])
            .status()
            .await
            .unwrap();
        assert!(sent.success(), "can't send a signal to the server");
    }

    /// Ends the server abruptly with SIGKILL, like a crash would.
    pub async fn kill(mut self) {
        self.process.kill().await.unwrap();
    }
}

async fn wait(process: &mut Child) -> ExitStatus {
    timeout(PATIENCE, process.wait())
        .await
        .expect("the server didn't exit in time")
        .unwrap()
}
