//! Reads the changes in a collection, and remembers how far it has come.

use std::io::Read;

use anyhow::Context;
use reqwest::header::CONTENT_TYPE;
use reqwest::{StatusCode, Url};

use crate::client::{Client, Refused, content, link, send};
use crate::position::{Position, usual_file};
use crate::{Reader, is_collection};

#[derive(Debug, thiserror::Error)]
#[error(
    "{0} has changed too much since the last time, and deletions may have been missed. \
     Use --restart to begin again"
)]
pub struct Missed(Url);

#[derive(Clone, Copy)]
pub enum Event {
    Object,
    Collection,
    Deleted,
}

impl Event {
    pub fn name(self) -> &'static str {
        match self {
            Event::Object => "object",
            Event::Collection => "collection",
            Event::Deleted => "deleted",
        }
    }
}

pub struct Change {
    pub event: Event,
    pub url: Url,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

pub struct Feed {
    client: Client,
    collection: Url,
    position: Position,
}

impl Feed {
    pub fn open(reader: Reader) -> anyhow::Result<Self> {
        let collection = reader.url;
        anyhow::ensure!(
            is_collection(&collection),
            "{collection} isn't a collection, because it doesn't end in /"
        );
        anyhow::ensure!(
            collection.query().is_none() && collection.fragment().is_none(),
            "{collection} has something after the path. The position is remembered without that"
        );
        let file = match reader.state {
            Some(file) => file,
            None => usual_file(&reader.name, &collection)?,
        };
        let mut position = Position::open(file, &collection)?;
        if reader.restart {
            position.restart();
        }
        Ok(Self {
            client: Client::new()?,
            collection,
            position,
        })
    }

    /// Returns the next change, unless this is the end, and what to pass to `done` when the change
    /// has been dealt with.
    pub fn next(&self, wait: bool) -> anyhow::Result<(Option<Change>, Url)> {
        fetch(&self.client, &self.position.next(), wait).map_err(|error| {
            if is_gone(&error) {
                Missed(self.collection.clone()).into()
            } else {
                error
            }
        })
    }

    pub fn done(&mut self, next: Url) -> anyhow::Result<()> {
        self.position.save(next)
    }
}

/// Returns the next change, unless this is the end, and the link to what follows. The object is
/// read completely, so that the command never sees a part of one.
fn fetch(client: &Client, url: &Url, wait: bool) -> anyhow::Result<(Option<Change>, Url)> {
    let mut request = client.get(url);
    if wait {
        request = request.header("Long-Poll", "true");
    }
    let response = send(request, url)?;
    let headers = response.headers();
    let next = link(headers, url, "next")
        .with_context(|| format!("{url} has no link to the next change. Is this stashdb?"))?;
    let Some(subject) = link(headers, url, "canonical") else {
        return Ok((None, next));
    };
    let event = if headers.contains_key("Tombstone") {
        Event::Deleted
    } else if response.status() == StatusCode::NO_CONTENT {
        Event::Collection
    } else {
        Event::Object
    };
    let content_type = headers.get(CONTENT_TYPE);
    let content_type = content_type.and_then(|value| value.to_str().ok());
    let content_type = content_type.map(str::to_owned);
    let mut body = Vec::new();
    content(response).read_to_end(&mut body)?;
    let change = Change {
        event,
        url: subject,
        content_type,
        body,
    };
    Ok((Some(change), next))
}

fn is_gone(error: &anyhow::Error) -> bool {
    let refused = error.downcast_ref::<Refused>();
    refused.is_some_and(|refused| refused.status == StatusCode::GONE)
}
