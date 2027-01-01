//! Runs the `stash` command, and what scenarios do with it in a shell.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cucumber::gherkin::Step;
use cucumber::{given, then, when};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

use crate::server::Exit;
use crate::world::World;

/// What scenarios write instead of the address of the server, which is a different one each time.
const SERVER: &str = "http://server";
const BROKEN_SERVER: &str = "http://broken-server";
const PATIENCE: Duration = Duration::from_secs(20);

/// A command in the background. It is killed when this is dropped.
#[derive(Debug)]
pub struct Running {
    _process: Child,
    stdout: Arc<Mutex<String>>,
    stderr: Arc<Mutex<String>>,
}

fn shell(world: &World, line: &str) -> Command {
    let programs = Path::new(env!("CARGO_BIN_EXE_stash")).parent().unwrap();
    let path = std::env::var("PATH").unwrap();
    let mut line = line.replace(SERVER, world.url());
    if let Some(broken) = &world.broken_server {
        line = line.replace(BROKEN_SERVER, broken);
    }
    let mut command = Command::new("sh");
    command
        .args(["-c", &line])
        .current_dir(world.directory())
        .env("PATH", format!("{}:{path}", programs.display()))
        .env("XDG_STATE_HOME", world.directory().join("state"))
        .env("NO_PROXY", "*")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

#[when(regex = r#"^I run "([^"]*)"$"#)]
async fn run(world: &mut World, line: String) {
    let output = timeout(PATIENCE, shell(world, &line).output())
        .await
        .expect("the command didn't end in time")
        .unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace(world.url(), SERVER);
    world.exit = Some(Exit {
        status: output.status,
        stdout: text(&output.stdout),
        stderr: text(&output.stderr),
    });
}

#[when(regex = r#"^I run "([^"]*)" in the background$"#)]
async fn run_in_background(world: &mut World, line: String) {
    // Without "exec", the shell would be killed in the end, and not the command.
    let mut process = shell(world, &format!("exec {line}")).spawn().unwrap();
    let stdout = collect(process.stdout.take().unwrap());
    let stderr = collect(process.stderr.take().unwrap());
    world.command = Some(Running {
        _process: process,
        stdout,
        stderr,
    });
}

/// Reads output while the command runs.
fn collect(output: impl AsyncRead + Send + Unpin + 'static) -> Arc<Mutex<String>> {
    let text = Arc::new(Mutex::new(String::new()));
    let collected = Arc::clone(&text);
    let mut lines = BufReader::new(output).lines();
    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            let mut collected = collected.lock().unwrap();
            collected.push_str(&line);
            collected.push('\n');
        }
    });
    text
}

#[when("the command in the background is killed")]
async fn kill(world: &mut World) {
    world.command.take().expect("nothing was started");
}

#[when("the server is killed, and started again at the same address after a second")]
async fn restart_at_same_address(world: &mut World) {
    let url = world.url().to_owned();
    world.take_server().kill().await;
    sleep(Duration::from_secs(1)).await;
    world.start_again_at(&url).await;
}

/// It promises more than it sends.
#[given(regex = r#"^a server at "http://broken-server" that breaks off every answer halfway$"#)]
async fn broken_server(world: &mut World) {
    const HALF: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\
        Link: </c/?lastRevision=1>; rel=next, </c/a>; rel=canonical\r\n\r\nhalf";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    world.broken_server = Some(format!("http://{}", listener.local_addr().unwrap()));
    tokio::spawn(async move {
        while let Ok((mut connection, _)) = listener.accept().await {
            let _ = connection.read(&mut [0; 4096]).await;
            let _ = connection.write_all(HALF).await;
        }
    });
}

fn expected(step: &Step) -> &str {
    let text = step.docstring.as_ref().expect("this step needs a text");
    text.trim_matches('\n')
}

#[then("it prints:")]
async fn prints(world: &mut World, step: &Step) {
    let exit = world.exit();
    assert_eq!(exit.stdout.trim_end(), expected(step), "{}", exit.stderr);
}

#[then("it has soon printed:")]
async fn has_soon_printed(world: &mut World, step: &Step) {
    let command = world.command.as_ref().expect("nothing was started");
    let printed = || command.stdout.lock().unwrap().trim_end().to_owned();
    let _ = timeout(PATIENCE, async {
        while printed() != expected(step) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert_eq!(printed(), expected(step));
}

#[then("it prints nothing")]
async fn prints_nothing(world: &mut World) {
    let exit = world.exit();
    assert_eq!((exit.stdout.as_str(), exit.stderr.as_str()), ("", ""));
}

#[then(regex = r"^the exit code is (\d+)$")]
async fn exit_code(world: &mut World, code: i32) {
    let exit = world.exit();
    assert_eq!(exit.status.code(), Some(code), "{}", exit.stderr);
}

#[then(regex = r#"^stderr soon mentions "([^"]*)"$"#)]
async fn stderr_soon_mentions(world: &mut World, text: String) {
    let command = world.command.as_ref().expect("nothing was started");
    let written = || command.stderr.lock().unwrap().clone();
    let _ = timeout(PATIENCE, async {
        while !written().contains(&text) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(written().contains(&text), "{}", written());
}
