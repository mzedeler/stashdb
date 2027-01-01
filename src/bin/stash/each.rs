//! Runs a command for each change in a collection.

use std::io::{ErrorKind, Write};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

use anyhow::Context;

use crate::Each;
use crate::client::Refused;
use crate::feed::{Change, Feed};

/// How long to wait before trying again when the server can't be reached.
const SHORTEST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

pub fn run(options: Each) -> anyhow::Result<()> {
    let mut feed = Feed::open(options.reader)?;
    let mut has_answered = false;
    let mut pause = SHORTEST_PAUSE;
    loop {
        let (change, next) = match feed.next(options.follow) {
            Ok(answer) => answer,
            // If it has never worked, the URL is probably wrong.
            Err(error) if options.follow && has_answered && may_pass(&error) => {
                eprintln!("stash: {error:#}. Trying again in {} s", pause.as_secs());
                sleep(pause);
                pause = LONGEST_PAUSE.min(pause * 2);
                continue;
            }
            Err(error) => return Err(error),
        };
        has_answered = true;
        pause = SHORTEST_PAUSE;
        let is_end = change.is_none();
        if let Some(change) = change {
            handle(&options.command, change)?;
        }
        feed.done(next)?;
        if is_end && !options.follow {
            return Ok(());
        }
    }
}

fn handle(command: &[String], change: Change) -> anyhow::Result<()> {
    let (program, arguments) = command.split_first().context("there is no command")?;
    let mut process = Command::new(program);
    process
        .args(arguments)
        .env("STASH_EVENT", change.event.name())
        .env("STASH_PATH", change.url.path())
        .env("STASH_URL", change.url.as_str())
        // There may be one from a stash that runs this one.
        .env_remove("STASH_TYPE")
        .stdin(Stdio::piped());
    if let Some(content_type) = change.content_type {
        process.env("STASH_TYPE", content_type);
    }
    let mut process = process
        .spawn()
        .with_context(|| format!("can't run {program}"))?;
    if let Some(mut stdin) = process.stdin.take()
        && let Err(error) = stdin.write_all(&change.body)
        // The command doesn't have to read everything.
        && error.kind() != ErrorKind::BrokenPipe
    {
        return Err(error).with_context(|| format!("can't write to {program}"));
    }
    let status = process.wait()?;
    anyhow::ensure!(
        status.success(),
        "{program} failed for {} ({status}). It gets the same change the next time",
        change.url
    );
    Ok(())
}

/// Whether it makes sense to try again: when the connection breaks, or the server has trouble.
fn may_pass(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<Refused>() {
        Some(refused) => refused.status.is_server_error(),
        None => error.is::<reqwest::Error>() || error.is::<std::io::Error>(),
    }
}
