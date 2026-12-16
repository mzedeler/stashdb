//! What the sentences in the feature files mean.

use std::time::{Duration, SystemTime};

use cucumber::gherkin::Step;
use cucumber::{given, then, when};
use tokio::time::{sleep, timeout};

use crate::world::{Headers, World};

/// Long enough to notice a long-poll that returns when it shouldn't.
const STILL_WAITING: Duration = Duration::from_millis(300);
const PATIENCE: Duration = Duration::from_secs(5);

fn every_byte() -> Vec<u8> {
    (0..=255).collect()
}

/// The rows of a step's table. Every step that asks for them must have one.
fn rows(step: &Step) -> &[Vec<String>] {
    &step.table.as_ref().expect("this step needs a table").rows
}

/// Request headers from a table. `{etag}` stands for the ETag remembered earlier.
fn headers(world: &World, step: &Step) -> Headers {
    if !step.value.ends_with(" with headers:") {
        return Headers::new();
    }
    rows(step)
        .iter()
        .map(|row| {
            let value = if row[1].contains("{etag}") {
                let etag = world.etag.as_ref().expect("no ETag remembered");
                row[1].replace("{etag}", etag)
            } else {
                row[1].clone()
            };
            (row[0].clone(), value)
        })
        .collect()
}

// Running the server

#[given("a running server")]
async fn running_server(world: &mut World) {
    world.start(Vec::new()).await;
}

#[given(regex = r#"^a running server with "([^"]*)"$"#)]
async fn running_server_with(world: &mut World, options: String) {
    let options = options.split_whitespace().map(str::to_owned).collect();
    world.start(options).await;
}

#[given("a file where the data directory should be")]
async fn file_instead_of_data_dir(world: &mut World) {
    std::fs::write(world.data_dir(), "in the way").unwrap();
}

#[when("I try to start the server")]
async fn try_to_start(world: &mut World) {
    world.try_start(Vec::new()).await;
}

#[when("the server is told to stop")]
async fn stop(world: &mut World) {
    world.exit = Some(world.take_server().stop().await);
}

#[when("the server is restarted")]
async fn restart(world: &mut World) {
    let status = world.take_server().stop().await;
    assert!(status.success(), "the server stopped with {status}");
    world.start_again().await;
}

#[when("the server is killed and started again")]
async fn crash(world: &mut World) {
    world.take_server().kill().await;
    world.start_again().await;
}

#[then("the data directory exists")]
async fn data_dir_exists(world: &mut World) {
    assert!(world.data_dir().is_dir());
}

#[then("the server has exited successfully")]
async fn exited_successfully(world: &mut World) {
    let status = world.exit.expect("the server wasn't stopped");
    assert!(status.success(), "the server stopped with {status}");
}

#[then(regex = r#"^the server has exited with an error mentioning "([^"]*)"$"#)]
async fn exited_with_error(world: &mut World, text: String) {
    let failure = world.failure.as_ref().expect("the server started");
    assert!(!failure.status.success());
    assert!(failure.stderr.contains(&text), "{}", failure.stderr);
}

// Requests

#[given(regex = r#"^the object "([^"]*)" contains "([^"]*)"$"#)]
#[when(regex = r#"^the object "([^"]*)" contains "([^"]*)"$"#)]
async fn object_contains(world: &mut World, path: String, body: String) {
    world.store(&path, &body).await;
}

#[given(regex = r#"^(\d+) objects in "([^"]*)"$"#)]
async fn many_objects(world: &mut World, count: usize, collection: String) {
    for number in 1..=count {
        world
            .store(&format!("{collection}{number}"), &format!("body {number}"))
            .await;
    }
}

#[when(regex = r#"^I (GET|HEAD|DELETE) "([^"]*)"(?: with headers:)?$"#)]
async fn request(world: &mut World, step: &Step, method: String, path: String) {
    let headers = headers(world, step);
    world.send(&method, &path, &headers, Vec::new()).await;
}

#[when(regex = r#"^I (PUT|POST) "([^"]*)" to "([^"]*)"(?: with headers:)?$"#)]
async fn upload(world: &mut World, step: &Step, method: String, body: String, path: String) {
    let headers = headers(world, step);
    world.send(&method, &path, &headers, body.into()).await;
}

#[when(regex = r#"^I PUT every possible byte to "([^"]*)"(?: with headers:)?$"#)]
async fn put_every_byte(world: &mut World, step: &Step, path: String) {
    let headers = headers(world, step);
    world.send("PUT", &path, &headers, every_byte()).await;
}

#[when(regex = r#"^I PUT (\d+) bytes to "([^"]*)"$"#)]
async fn put_bytes(world: &mut World, size: usize, path: String) {
    world
        .send("PUT", &path, &Headers::new(), vec![b'x'; size])
        .await;
}

#[when(regex = r#"^(\d+) clients (PUT|POST) to "([^"]*)" at the same time(?: with headers:)?$"#)]
async fn simultaneous_uploads(
    world: &mut World,
    step: &Step,
    count: usize,
    method: String,
    path: String,
) {
    let headers = headers(world, step);
    let uploads: Vec<_> = (1..=count)
        .map(|number| {
            let body = format!("body {number}");
            let upload = world.request(&method, &path, &headers, body.clone().into());
            (body, tokio::spawn(upload))
        })
        .collect();
    for (body, upload) in uploads {
        world.replies.push((body, upload.await.unwrap()));
    }
}

#[when("I remember the ETag")]
async fn remember_etag(world: &mut World) {
    let etag = world.reply().header("ETag").expect("no ETag");
    world.etag = Some(etag.to_owned());
}

#[when(regex = r#"^I follow the "([^"]*)" link$"#)]
async fn follow_link(world: &mut World, rel: String) {
    let target = world.last_link(&rel);
    world.get(&target).await;
}

#[given(regex = r#"^I read the feed of "([^"]*)" to the end$"#)]
#[when(regex = r#"^I read the feed of "([^"]*)" to the end$"#)]
async fn read_feed(world: &mut World, collection: String) {
    world.read_feed(&collection).await;
}

// Long polling

fn long_poll(world: &mut World, path: &str) {
    if let Some(previous) = world.long_poll.take() {
        previous.abort();
    }
    let headers = vec![("Long-Poll".to_owned(), "true".to_owned())];
    let request = world.request("GET", path, &headers, Vec::new());
    world.long_poll = Some(tokio::spawn(request));
}

#[given(r#"I long-poll the "next" link"#)]
async fn long_poll_next(world: &mut World) {
    let target = world.last_link("next");
    long_poll(world, &target);
}

#[when(regex = r#"^I long-poll "([^"]*)"$"#)]
async fn long_poll_path(world: &mut World, path: String) {
    long_poll(world, &path);
}

#[then("the long-poll is still waiting")]
async fn long_poll_waits(world: &mut World) {
    sleep(STILL_WAITING).await;
    let request = world.long_poll.as_ref().expect("no long-poll was started");
    assert!(!request.is_finished(), "the long-poll has already returned");
}

#[then("the long-poll returns")]
async fn long_poll_returns(world: &mut World) {
    let request = world.long_poll.take().expect("no long-poll was started");
    let reply = timeout(PATIENCE, request)
        .await
        .expect("the long-poll is still waiting")
        .unwrap();
    world.receive(reply);
}

// Responses

#[then("I get a response")]
async fn got_response(world: &mut World) {
    world.reply();
}

#[then(regex = r"^the status is (\d+)$")]
async fn status_is(world: &mut World, status: u16) {
    let reply = world.reply();
    assert_eq!(reply.status.as_u16(), status, "{}", reply.text());
}

#[then(regex = r#"^the body is "([^"]*)"$"#)]
async fn body_is(world: &mut World, body: String) {
    assert_eq!(world.reply().text(), body);
}

#[then("the body is empty")]
async fn body_is_empty(world: &mut World) {
    assert_eq!(world.reply().text(), "");
}

#[then("the body is every possible byte")]
async fn body_is_every_byte(world: &mut World) {
    assert_eq!(world.reply().body, every_byte());
}

#[then("the body is the JSON:")]
async fn body_is_json(world: &mut World, step: &Step) {
    let expected = step.docstring.as_ref().expect("this step needs JSON");
    let expected: serde_json::Value = serde_json::from_str(expected).unwrap();
    let actual: serde_json::Value =
        serde_json::from_slice(&world.reply().body).expect("the body isn't JSON");
    assert_eq!(actual, expected);
}

#[then(regex = r#"^the header "([^"]*)" is "([^"]*)"$"#)]
async fn header_is(world: &mut World, name: String, value: String) {
    assert_eq!(world.reply().header(&name), Some(value.as_str()));
}

#[then(regex = r#"^there is a header "([^"]*)"$"#)]
async fn header_exists(world: &mut World, name: String) {
    assert!(world.reply().header(&name).is_some());
}

#[then(regex = r#"^there is no header "([^"]*)"$"#)]
async fn header_is_absent(world: &mut World, name: String) {
    assert_eq!(world.reply().header(&name), None);
}

#[then(regex = r#"^the header "([^"]*)" is within (\d+) seconds of now$"#)]
async fn header_is_recent(world: &mut World, name: String, seconds: u64) {
    let value = world.reply().header(&name).expect("no such header");
    let time = httpdate::parse_http_date(value).expect("not an HTTP date");
    let now = SystemTime::now();
    let distance = now
        .duration_since(time)
        .unwrap_or_else(|ahead| ahead.duration());
    assert!(distance <= Duration::from_secs(seconds), "{value}");
}

#[then("the ETag is the one I remember")]
async fn same_etag(world: &mut World) {
    let etag = world.reply().header("ETag").expect("no ETag");
    assert_eq!(Some(etag), world.etag.as_deref());
}

#[then("the ETag is not the one I remember")]
async fn other_etag(world: &mut World) {
    let etag = world.reply().header("ETag").expect("no ETag");
    assert_ne!(Some(etag), world.etag.as_deref());
}

#[then(regex = r#"^the "([^"]*)" link is "([^"]*)"$"#)]
async fn link_is(world: &mut World, rel: String, target: String) {
    assert_eq!(world.reply().link(&rel), Some(target));
}

#[then(regex = r#"^there is no "([^"]*)" link$"#)]
async fn link_is_absent(world: &mut World, rel: String) {
    assert_eq!(world.reply().link(&rel), None);
}

#[then(regex = r#"^the "([^"]*)" link is an object in "([^"]*)"$"#)]
async fn link_is_in_collection(world: &mut World, rel: String, collection: String) {
    let link = world.reply().link(&rel).expect("no such link");
    let name = link.strip_prefix(&collection).unwrap_or_default();
    assert!(!name.is_empty() && !name.contains('/'), "{link}");
}

#[then(regex = r"^exactly (\d+) of them got status (\d+)$")]
async fn replies_with_status(world: &mut World, count: usize, status: u16) {
    let statuses: Vec<_> = world
        .replies
        .iter()
        .map(|(_, reply)| reply.status.as_u16())
        .collect();
    let matching = statuses.iter().filter(|&&other| other == status).count();
    assert_eq!(matching, count, "{statuses:?}");
}

// Looking up what is stored

#[then(regex = r#"^GET "([^"]*)" returns "([^"]*)"$"#)]
async fn get_returns(world: &mut World, path: String, body: String) {
    world.get(&path).await;
    let reply = world.reply();
    assert_eq!((reply.status.as_u16(), reply.text()), (200, body));
}

#[then(regex = r#"^every posted body can be read from its own "canonical" link$"#)]
async fn posted_bodies(world: &mut World) {
    assert!(!world.replies.is_empty(), "nothing was posted");
    for (body, reply) in world.replies.clone() {
        let link = reply.link("canonical").expect("no canonical link");
        get_returns(world, link, body).await;
    }
}

#[then(regex = r#"^all (\d+) objects in "([^"]*)" are intact$"#)]
async fn objects_intact(world: &mut World, count: usize, collection: String) {
    for number in 1..=count {
        get_returns(
            world,
            format!("{collection}{number}"),
            format!("body {number}"),
        )
        .await;
    }
}

/// Reads a feed as pairs of path and body. Tombstones are not expected.
async fn feed(world: &mut World, collection: &str) -> Vec<(String, String)> {
    world
        .read_feed(collection)
        .await
        .iter()
        .map(|reply| {
            assert_eq!(reply.header("Tombstone"), None, "unexpected tombstone");
            (reply.link("canonical").unwrap(), reply.text())
        })
        .collect()
}

#[then(regex = r#"^the feed of "([^"]*)" is:$"#)]
async fn feed_is(world: &mut World, step: &Step, collection: String) {
    let expected: Vec<_> = rows(step)
        .iter()
        .map(|row| (row[0].clone(), row[1].clone()))
        .collect();
    assert_eq!(feed(world, &collection).await, expected);
}

#[then(regex = r#"^the feed of "([^"]*)" lists all (\d+) objects in the order they were written$"#)]
async fn feed_in_order(world: &mut World, collection: String, count: usize) {
    let expected: Vec<_> = (1..=count)
        .map(|number| (format!("{collection}{number}"), format!("body {number}")))
        .collect();
    assert_eq!(feed(world, &collection).await, expected);
}
