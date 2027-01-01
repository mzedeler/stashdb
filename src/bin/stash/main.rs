//! A command line client for stashdb.

mod client;
mod each;
mod feed;
mod position;

use std::io::{self, ErrorKind, Write, stdin, stdout};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use reqwest::Url;
use reqwest::header::{CONTENT_TYPE, LOCATION};
use reqwest::{Method, blocking::Body};

use crate::client::Client;
use crate::feed::{Event, Feed, Missed};

/// Reads and writes what is in stashdb. URLs that end in / are collections.
#[derive(Parser)]
#[command(name = "stash", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print an object, or the paths of what is in a collection.
    Get {
        /// Such as http://127.0.0.1:3000/notes/1
        #[arg(value_parser = parse_url)]
        url: Url,
    },
    /// Store what comes from stdin as an object.
    Put {
        /// Where to store it, such as http://127.0.0.1:3000/notes/1
        #[arg(value_parser = parse_url)]
        url: Url,
        #[command(flatten)]
        content: Content,
    },
    /// Add what comes from stdin to a collection, and print the URL of the new object.
    Post {
        /// The collection, such as http://127.0.0.1:3000/notes/
        #[arg(value_parser = parse_url)]
        url: Url,
        #[command(flatten)]
        content: Content,
    },
    /// Delete an object.
    Delete {
        /// Such as http://127.0.0.1:3000/notes/1
        #[arg(value_parser = parse_url)]
        url: Url,
    },
    /// Print the next change in a collection, and remember the position.
    ///
    /// An object goes to stdout. What has happened, and its path, go to stderr. The exit code is 0 for
    /// an object, 3 if deletions may have been missed, 4 if there is nothing new, 5 for a deletion and 6
    /// for a new collection. The position is the same as that of "stash each".
    Next(Reader),
    /// Run a command for each change in a collection that it hasn't been run for yet.
    ///
    /// The command gets the object as its stdin, and these variables: STASH_EVENT is "object",
    /// "collection" or "deleted". STASH_PATH and STASH_URL say what it is about. STASH_TYPE is the
    /// content type of an object. When the command fails, stash stops, and begins with the
    /// same change the next time.
    Each(Each),
}

#[derive(Args)]
struct Content {
    /// The content type.
    #[arg(long = "type", default_value = "application/octet-stream")]
    content_type: String,
}

/// Who reads a collection, and from where.
#[derive(Args)]
struct Reader {
    /// The collection, such as http://127.0.0.1:3000/notes/
    #[arg(value_parser = parse_url)]
    url: Url,
    /// A name for this reader. Each reader has a position of its own.
    #[arg(long = "as", value_name = "NAME", default_value = "default")]
    name: String,
    /// Keep the position in this file instead of ~/.local/state/stash.
    #[arg(long, value_name = "FILE", conflicts_with = "name")]
    state: Option<PathBuf>,
    /// Begin again with the first change.
    #[arg(long)]
    restart: bool,
}

#[derive(Args)]
struct Each {
    #[command(flatten)]
    reader: Reader,
    /// Wait for more changes at the end.
    #[arg(long)]
    follow: bool,
    /// The command, and what to pass to it.
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

/// Exit codes for scripts. Clap uses 2 for wrong arguments.
const FAILED: u8 = 1;
const MISSED: u8 = 3;
const NOTHING_NEW: u8 = 4;
const DELETED: u8 = 5;
const COLLECTION: u8 = 6;

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Get { url } => get(url),
        Command::Put { url, content } => put(url, content),
        Command::Post { url, content } => post(url, content),
        Command::Delete { url } => delete(url),
        Command::Each(options) => each::run(options),
        Command::Next(reader) => match next(reader) {
            Ok(code) => return ExitCode::from(code),
            Err(error) => Err(error),
        },
    };
    let Err(error) = result else {
        return ExitCode::SUCCESS;
    };
    // Whoever reads the output may have seen enough, like `head`.
    let broken_pipe = error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == ErrorKind::BrokenPipe);
    if !broken_pipe {
        eprintln!("stash: {error:#}");
    }
    ExitCode::from(if error.is::<Missed>() { MISSED } else { FAILED })
}

fn parse_url(text: &str) -> Result<Url, String> {
    // "localhost:3000/a" would be a URL too, with "localhost" as its scheme.
    match Url::parse(text) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => Ok(url),
        _ => Err("it has to be a URL that begins with http:// or https://".to_owned()),
    }
}

fn is_collection(url: &Url) -> bool {
    url.path().ends_with('/')
}

fn get(url: Url) -> anyhow::Result<()> {
    let client = Client::new()?;
    let mut stdout = stdout().lock();
    if is_collection(&url) {
        for page in client.list(url) {
            for path in page?.values() {
                writeln!(stdout, "{path}")?;
            }
        }
    } else {
        io::copy(&mut client.read(&url)?, &mut stdout)?;
    }
    stdout.flush()?;
    Ok(())
}

fn put(url: Url, content: Content) -> anyhow::Result<()> {
    anyhow::ensure!(
        !is_collection(&url),
        "{url} is a collection. Use \"stash post\" to add an object to it"
    );
    upload(Method::PUT, &url, content)?;
    Ok(())
}

fn post(url: Url, content: Content) -> anyhow::Result<()> {
    anyhow::ensure!(
        is_collection(&url),
        "{url} isn't a collection, because it doesn't end in /. Use \"stash put\" to store an object"
    );
    let response = upload(Method::POST, &url, content)?;
    let location = response.headers().get(LOCATION);
    let location = location.and_then(|location| location.to_str().ok());
    let location =
        location.ok_or_else(|| anyhow::anyhow!("{url} didn't say where the object is"))?;
    writeln!(stdout(), "{}", url.join(location)?)?;
    Ok(())
}

fn delete(url: Url) -> anyhow::Result<()> {
    anyhow::ensure!(
        !is_collection(&url),
        "{url} is a collection. It goes by itself when everything in it has been deleted"
    );
    client::send(Client::new()?.request(Method::DELETE, &url), &url)?;
    Ok(())
}

/// Returns the exit code, which says what it was.
fn next(reader: Reader) -> anyhow::Result<u8> {
    let mut feed = Feed::open(reader)?;
    let (change, next) = feed.next(false)?;
    let code = match change {
        None => NOTHING_NEW,
        Some(change) => {
            eprintln!("{} {}", change.event.name(), change.url.path());
            let mut stdout = stdout().lock();
            stdout.write_all(&change.body)?;
            stdout.flush()?;
            match change.event {
                Event::Object => 0,
                Event::Deleted => DELETED,
                Event::Collection => COLLECTION,
            }
        }
    };
    feed.done(next)?;
    Ok(code)
}

fn upload(
    method: Method,
    url: &Url,
    content: Content,
) -> anyhow::Result<reqwest::blocking::Response> {
    let client = Client::new()?;
    let request = client
        .request(method, url)
        .header(CONTENT_TYPE, content.content_type)
        .body(Body::new(stdin()));
    client::send(request, url)
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn the_options_make_sense() {
        Cli::command().debug_assert();
    }
}
