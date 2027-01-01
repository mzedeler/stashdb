//! Starts and stops the stashdb executable.

use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const PATIENCE: Duration = Duration::from_secs(10);

/// A running server. The process is killed when this is dropped.
#[derive(Debug)]
pub struct Server {
    process: Child,
    pub url: String,
    stdout: JoinHandle<String>,
    stderr: JoinHandle<String>,
}

/// What a server left behind when it ended.
#[derive(Debug)]
pub struct Exit {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

impl Server {
    pub async fn start(
        data_dir: &Path,
        options: &[String],
        environment: &[(String, String)],
    ) -> Result<Self, Exit> {
        // Any free port, unless the scenario needs a certain one.
        let listen: &[&str] = match options.iter().any(|option| option == "--listen") {
            true => &[],
            false => &["--listen", "127.0.0.1:0"],
        };
        let mut process = Command::new(env!("CARGO_BIN_EXE_stashdb"))
            .arg("--data-dir")
            .arg(data_dir)
            .args(listen)
            .args(options)
            .envs(environment.iter().cloned())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("can't run the stashdb executable");

        let (announce, announced) = oneshot::channel();
        let stdout = collect(process.stdout.take().unwrap(), Some(announce));
        let stderr = collect(process.stderr.take().unwrap(), None);
        // Fails if the server exits without announcing anything.
        let url = timeout(PATIENCE, announced)
            .await
            .expect("the server didn't announce its address in time");
        let mut server = Self {
            process,
            url: String::new(),
            stdout,
            stderr,
        };
        match url {
            Ok(url) => {
                server.url = url;
                Ok(server)
            }
            Err(_) => Err(server.exit().await),
        }
    }

    /// Asks the server to stop, like an init system would.
    pub async fn stop(self) -> Exit {
        self.stop_with("TERM").await
    }

    pub async fn stop_with(self, signal: &str) -> Exit {
        self.signal(signal).await;
        self.exit().await
    }

    /// Waits for a server that stops by itself.
    pub async fn exit(mut self) -> Exit {
        let status = timeout(PATIENCE, self.process.wait())
            .await
            .expect("the server didn't exit in time")
            .unwrap();
        Exit {
            status,
            stdout: self.stdout.await.unwrap(),
            stderr: self.stderr.await.unwrap(),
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

/// Reads output for as long as the server runs, so that it never blocks on a full pipe. Passes
/// on the address when the server announces it.
fn collect(
    output: impl AsyncRead + Send + Unpin + 'static,
    mut announce: Option<oneshot::Sender<String>>,
) -> JoinHandle<String> {
    tokio::spawn(async move {
        let mut text = String::new();
        let mut lines = BufReader::new(output).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(url) = line.strip_prefix("listening on ")
                && let Some(announce) = announce.take()
            {
                let _ = announce.send(url.to_owned());
            }
            text.push_str(&line);
            text.push('\n');
        }
        text
    })
}
