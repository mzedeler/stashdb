//! What the sentences in the feature files mean.

use std::collections::HashSet;
use std::io::Read;
use std::time::{Duration, Instant, SystemTime};

use axum::body::Bytes;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use cucumber::gherkin::Step;
use cucumber::{given, then, when};
use sha2::{Digest, Sha256};
use stashdb::coding::Coding;
use tokio::time::{sleep, timeout};

use crate::connection::{self, Framing, Upload};
use crate::world::{Headers, Reply, World};

/// Long enough to notice a long-poll that returns when it shouldn't.
const STILL_WAITING: Duration = Duration::from_millis(300);
const PATIENCE: Duration = Duration::from_secs(5);

fn every_byte() -> Vec<u8> {
    (0..=255).collect()
}

/// A body that shows if parts of it are missing, repeated or swapped. It has to be made
/// quickly, because all scenarios share a thread.
fn large_body(size: usize, seed: usize) -> Vec<u8> {
    let mut block = [b'x'; 256];
    let mut body = Vec::with_capacity(size + block.len());
    for number in 0..size.div_ceil(block.len()) {
        block[..8].copy_from_slice(&number.to_le_bytes());
        block[8..16].copy_from_slice(&seed.to_le_bytes());
        body.extend_from_slice(&block);
    }
    body.truncate(size);
    body
}

/// The rows of a step's table, without the heading. Every step that asks for them must have
/// one.
fn rows(step: &Step) -> &[Vec<String>] {
    &step.table.as_ref().expect("this step needs a table").rows[1..]
}

/// Request headers from a table. `{etag}` stands for the ETag remembered earlier.
fn headers(world: &World, step: &Step) -> Headers {
    if !step.value.ends_with(" with headers:") {
        return Headers::new();
    }
    rows(step)
        .iter()
        .map(|row| {
            let mut value = row[1].clone();
            if value.contains("{etag}") {
                let etag = world.etag.as_ref().expect("no ETag remembered");
                value = value.replace("{etag}", etag);
            }
            for (name, remembered) in &world.remembered {
                value = value.replace(&format!("{{{name}}}"), remembered);
            }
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

#[given(regex = r#"^the environment variable "([^"]*)" is "([^"]*)"$"#)]
async fn environment_variable(world: &mut World, name: String, value: String) {
    world.environment.push((name, value));
}

#[when(regex = r#"^I try to start the server with "([^"]*)"$"#)]
async fn try_to_start_with(world: &mut World, options: String) {
    let options = options.split_whitespace().map(str::to_owned).collect();
    world.try_start(options).await;
}

#[when("I try to start a second server with the same data directory")]
async fn try_to_start_second(world: &mut World) {
    world.try_start_second().await;
}

#[when("the data is marked as written by a different version")]
async fn other_version(world: &mut World) {
    let path = world.data_dir().join("stashdb.redb");
    let mut data = std::fs::read(&path).unwrap();
    assert!(data.starts_with(b"\x89stashdb"), "the file has no header");
    data[12..16].copy_from_slice(&1_000_000_u32.to_be_bytes());
    std::fs::write(path, data).unwrap();
}

#[when("the objects are replaced by a file of another program")]
async fn foreign_file(world: &mut World) {
    std::fs::write(world.data_dir().join("stashdb.redb"), [b'x'; 10_000]).unwrap();
}

#[when("the log is removed")]
async fn remove_log(world: &mut World) {
    std::fs::remove_file(world.data_dir().join("log.redb")).unwrap();
}

#[when("the server is told to stop in the meantime")]
async fn stop_in_background(world: &mut World) {
    let server = world.take_server();
    world.stopping = Some(tokio::spawn(server.stop()));
    // Give the signal time to arrive.
    sleep(STILL_WAITING).await;
}

#[when("the server is started again")]
async fn start_again(world: &mut World) {
    world.start_again().await;
}

#[when("the server is interrupted with Ctrl+C")]
async fn interrupt(world: &mut World) {
    world.exit = Some(world.take_server().stop_with("INT").await);
}

#[when("the server is told to stop")]
async fn stop(world: &mut World) {
    world.exit = Some(world.take_server().stop().await);
}

#[when("the server is restarted")]
async fn restart(world: &mut World) {
    let status = world.take_server().stop().await.status;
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
    if let Some(stopping) = world.stopping.take() {
        world.exit = Some(stopping.await.unwrap());
    }
    let status = world.exit().status;
    assert!(status.success(), "the server stopped with {status}");
}

#[then(regex = r#"^stdout mentions "([^"]*)"$"#)]
async fn stdout_mentions(world: &mut World, text: String) {
    let stdout = &world.exit().stdout;
    assert!(stdout.contains(&text), "{stdout}");
}

#[then(regex = r#"^stderr mentions "([^"]*)"$"#)]
async fn stderr_mentions(world: &mut World, text: String) {
    let stderr = &world.exit().stderr;
    assert!(stderr.contains(&text), "{stderr}");
}

#[then(regex = r"^(stdout|stderr) is empty$")]
async fn output_is_empty(world: &mut World, name: String) {
    let exit = world.exit();
    let output = if name == "stdout" {
        &exit.stdout
    } else {
        &exit.stderr
    };
    assert!(output.is_empty(), "{output}");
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

#[when(regex = r#"^I (GET|HEAD|DELETE|PATCH) "([^"]*)"(?: with headers:)?$"#)]
async fn request(world: &mut World, step: &Step, method: String, path: String) {
    let headers = headers(world, step);
    world.send(&method, &path, &headers, Vec::new()).await;
}

#[when(regex = r#"^I (PUT|POST) "([^"]*)" to "([^"]*)"(?: with headers:)?$"#)]
async fn upload(world: &mut World, step: &Step, method: String, body: String, path: String) {
    let headers = headers(world, step);
    world.send(&method, &path, &headers, body.into()).await;
}

#[when(regex = r#"^I PUT "([^"]*)" to a path with (\d+) collections above it$"#)]
async fn put_deep_down(world: &mut World, body: String, depth: usize) {
    let path = "/c".repeat(depth) + "/a";
    world.send("PUT", &path, &Headers::new(), body.into()).await;
}

#[when(regex = r#"^I PUT every possible byte to "([^"]*)"(?: with headers:)?$"#)]
async fn put_every_byte(world: &mut World, step: &Step, path: String) {
    let headers = headers(world, step);
    world.send("PUT", &path, &headers, every_byte()).await;
}

#[when(regex = r#"^I PUT (\d+) bytes to "([^"]*)"$"#)]
async fn put_bytes(world: &mut World, size: usize, path: String) {
    world.sent = large_body(size, 0);
    world
        .send("PUT", &path, &Headers::new(), world.sent.clone())
        .await;
}

#[when(regex = r#"^I PUT (\d+) bytes of text to "([^"]*)"(?: as "([^"]*)")?$"#)]
async fn put_text(world: &mut World, size: usize, path: String, coding: String) {
    let text = b"The quick brown fox jumps over the lazy dog. ";
    world.sent = text.iter().copied().cycle().take(size).collect();
    let mut headers = Headers::new();
    let body = convert(&world.sent, "identity", &coding);
    if !coding.is_empty() {
        headers.push(("Content-Encoding".to_owned(), coding));
    }
    world.uploaded = body.clone();
    world.send("PUT", &path, &headers, body).await;
}

#[then(regex = r#"^the body is the text, compressed with "([^"]*)"$"#)]
async fn body_is_compressed_text(world: &mut World, coding: String) {
    let body = &world.reply().body;
    assert!(body.len() < world.sent.len() / 2, "it isn't compressed");
    assert!(
        convert(body, &coding, "identity") == world.sent,
        "the body is different"
    );
}

#[then(regex = r#"^the checksum in "([^"]*)" is that of the body$"#)]
async fn checksum_is_right(world: &mut World, name: String) {
    let checksum = world.reply().header(&name).expect("no checksum");
    let digest = BASE64_STANDARD.encode(Sha256::digest(&world.reply().body));
    assert_eq!(checksum, format!("sha-256=:{digest}:"));
}

#[then("the body is byte for byte what I sent")]
async fn body_is_as_uploaded(world: &mut World) {
    assert!(world.reply().body == world.uploaded);
}

fn convert(body: &[u8], from: &str, to: &str) -> Vec<u8> {
    let coding = |name: &str| match name {
        "" => Coding::Plain,
        name => Coding::from_header(Some(name.as_bytes())),
    };
    let body = Bytes::copy_from_slice(body);
    let mut reader = stashdb::coding::convert(body, coding(from), coding(to)).unwrap();
    let mut converted = Vec::new();
    reader.read_to_end(&mut converted).unwrap();
    converted
}

#[when(regex = r#"^I PUT (\d+) bytes to "([^"]*)" in chunks$"#)]
async fn put_chunks(world: &mut World, size: usize, path: String) {
    world.sent = large_body(size, 0);
    let upload = Upload::begin(world.url(), &path, Framing::Chunks, world.sent.clone()).await;
    let reply = upload.finish().await;
    world.receive(reply);
}

#[when(regex = r#"^I ask whether I may PUT (\d+) bytes to "([^"]*)"$"#)]
async fn ask_first(world: &mut World, size: usize, path: String) {
    let reply = connection::ask(world.url(), &path, size).await;
    world.receive(reply);
}

#[when(
    regex = r#"^I PUT "([^"]*)" to "([^"]*)" (with a Content-Length|in chunks) but the connection breaks halfway$"#
)]
async fn broken_upload(world: &mut World, body: String, path: String, framing: String) {
    let framing = match framing.as_str() {
        "in chunks" => Framing::Chunks,
        _ => Framing::Length,
    };
    let upload = Upload::begin(world.url(), &path, framing, body.into()).await;
    upload.break_off().await;
}

#[when(regex = r#"^I begin to PUT "([^"]*)" to "([^"]*)"$"#)]
async fn begin_upload(world: &mut World, body: String, path: String) {
    let upload = Upload::begin(world.url(), &path, Framing::Length, body.into()).await;
    world.upload = Some(upload);
    // Give the server time to receive it.
    sleep(STILL_WAITING).await;
}

#[when("I finish the upload")]
async fn finish_upload(world: &mut World) {
    let upload = world.upload.take().expect("no upload has begun");
    let reply = upload.finish().await;
    world.receive(reply);
}

#[then(regex = r"^the server answers the upload after about (\d+) seconds$")]
async fn upload_is_answered(world: &mut World, seconds: u64) {
    let upload = world.upload.take().expect("no upload has begun");
    let reply = after_about(seconds, upload.begun, upload.reply()).await;
    world.receive(reply);
}

/// Waits for something that should happen a number of seconds after `start`.
async fn after_about<T>(seconds: u64, start: Instant, event: impl Future<Output = T>) -> T {
    let expected = Duration::from_secs(seconds);
    let result = timeout((expected + PATIENCE).saturating_sub(start.elapsed()), event)
        .await
        .expect("it took too long");
    let elapsed = start.elapsed();
    assert!(elapsed >= expected, "it took only {elapsed:?}");
    result
}

#[when(regex = r"^(\d+) seconds pass$")]
async fn time_passes(_world: &mut World, seconds: u64) {
    sleep(Duration::from_secs(seconds)).await;
}

#[when(regex = r#"^(\d+) clients each PUT (\d+) bytes to "([^"]*)" at the same time$"#)]
async fn large_uploads(world: &mut World, count: usize, size: usize, collection: String) {
    let uploads: Vec<_> = (0..count)
        .map(|number| {
            let path = format!("{collection}{number}");
            let body = large_body(size, number);
            let upload = world.request("PUT", &path, &Headers::new(), body);
            (path, tokio::spawn(upload))
        })
        .collect();
    for (path, upload) in uploads {
        world.replies.push((path, upload.await.unwrap()));
    }
}

#[then("every client can read back what it sent")]
async fn large_uploads_are_intact(world: &mut World) {
    for (number, (path, _)) in world.replies.clone().into_iter().enumerate() {
        world.get(&path).await;
        let body = &world.reply().body;
        assert!(*body == large_body(body.len(), number), "{path} is wrong");
        assert!(!body.is_empty());
    }
}

/// Every client writes one object after another, and notes which were confirmed.
#[when(regex = r#"^(\d+) clients write to "([^"]*)" until the server is killed$"#)]
async fn write_until_killed(world: &mut World, count: usize, collection: String) {
    let clients: Vec<_> = (0..count)
        .map(|client| {
            // Plenty of requests, prepared in advance because they borrow the world.
            let writes: Vec<_> = (0..1000)
                .map(|number| {
                    let path = format!("{collection}{client}-{number}");
                    let body = format!("body {client}-{number}");
                    let write =
                        world.try_request("PUT", &path, &Headers::new(), body.clone().into());
                    (path, body, write)
                })
                .collect();
            tokio::spawn(async move {
                let mut acknowledged = Vec::new();
                for (path, body, write) in writes {
                    match write.await {
                        Ok(reply) => assert_eq!(reply.status.as_u16(), 201),
                        Err(_) => return acknowledged,
                    }
                    acknowledged.push((path, body));
                }
                panic!("the server wasn't killed in time");
            })
        })
        .collect();
    sleep(Duration::from_millis(500)).await;
    world.take_server().kill().await;
    for client in clients {
        world.acknowledged.extend(client.await.unwrap());
    }
    assert!(!world.acknowledged.is_empty(), "nothing was written");
}

#[then("every acknowledged write is intact")]
async fn acknowledged_writes_are_intact(world: &mut World) {
    for (path, body) in world.acknowledged.clone() {
        get_returns(world, path, body).await;
    }
}

#[then(regex = r#"^every acknowledged write is in the feed of "([^"]*)"$"#)]
async fn acknowledged_writes_are_in_feed(world: &mut World, collection: String) {
    let feed = feed(world, &collection).await;
    let in_feed: HashSet<_> = feed.iter().collect();
    assert_eq!(in_feed.len(), feed.len(), "something is in the feed twice");
    for write in &world.acknowledged {
        assert!(in_feed.contains(write), "{write:?} isn't in the feed");
    }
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

#[when(regex = r#"^(\d+) clients POST "([^"]*)" to "([^"]*)" at the same time with headers:$"#)]
async fn simultaneous_repeats(
    world: &mut World,
    step: &Step,
    count: usize,
    body: String,
    path: String,
) {
    let headers = headers(world, step);
    let uploads: Vec<_> = (0..count)
        .map(|_| tokio::spawn(world.request("POST", &path, &headers, body.clone().into())))
        .collect();
    for upload in uploads {
        world.replies.push((body.clone(), upload.await.unwrap()));
    }
}

#[then(regex = r#"^all of them got the same header "([^"]*)"$"#)]
async fn same_header_for_all(world: &mut World, name: String) {
    let values: HashSet<_> = world
        .replies
        .iter()
        .map(|(_, reply)| reply.header(&name).expect("no such header"))
        .collect();
    assert_eq!(values.len(), 1, "{values:?}");
}

#[when("I remember the ETag")]
async fn remember_etag(world: &mut World) {
    let etag = world.reply().header("ETag").expect("no ETag");
    world.etag = Some(etag.to_owned());
}

#[when(regex = r#"^I remember the header "([^"]*)"$"#)]
async fn remember_header(world: &mut World, name: String) {
    let value = world.reply().header(&name).expect("no such header");
    let value = value.to_owned();
    world.remembered.retain(|(other, _)| *other != name);
    world.remembered.push((name, value));
}

/// The header in the latest reply, and the one that was remembered.
fn compare<'a>(world: &'a World, name: &str) -> (&'a str, &'a str) {
    let remembered = world.remembered.iter().find(|(other, _)| other == name);
    let (_, remembered) = remembered.expect("that header wasn't remembered");
    let current = world.reply().header(name).expect("no such header");
    (current, remembered)
}

#[then(regex = r#"^the header "([^"]*)" is the one I remember$"#)]
async fn same_header(world: &mut World, name: String) {
    let (current, remembered) = compare(world, &name);
    assert_eq!(current, remembered);
}

#[then(regex = r#"^the header "([^"]*)" is not the one I remember$"#)]
async fn other_header(world: &mut World, name: String) {
    let (current, remembered) = compare(world, &name);
    assert_ne!(current, remembered);
}

#[then(regex = r#"^the header "([^"]*)" is higher than the one I remember$"#)]
async fn higher_header(world: &mut World, name: String) {
    let (current, remembered) = compare(world, &name);
    let (current, remembered): (u64, u64) = (current.parse().unwrap(), remembered.parse().unwrap());
    assert!(current > remembered, "{current} after {remembered}");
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
    world.long_poll_started = Some(Instant::now());
    world.long_poll = Some(tokio::spawn(request));
}

#[given(r#"I long-poll the "next" link"#)]
#[when(r#"I long-poll the "next" link"#)]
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

#[then(regex = r"^the long-poll returns after about (\d+) seconds$")]
async fn long_poll_times_out(world: &mut World, seconds: u64) {
    let request = world.long_poll.take().expect("no long-poll was started");
    let start = world.long_poll_started.expect("no long-poll was started");
    let reply = after_about(seconds, start, request).await.unwrap();
    world.receive(reply);
}

#[given(regex = r#"^(\d+) readers long-poll the "next" link$"#)]
async fn many_readers(world: &mut World, count: usize) {
    let target = world.last_link("next");
    let headers = vec![("Long-Poll".to_owned(), "true".to_owned())];
    world.readers = (0..count)
        .map(|_| tokio::spawn(world.request("GET", &target, &headers, Vec::new())))
        .collect();
    sleep(STILL_WAITING).await;
    assert!(!world.readers.iter().any(|reader| reader.is_finished()));
}

#[then(regex = r#"^all (\d+) readers get "([^"]*)"$"#)]
async fn readers_get(world: &mut World, count: usize, body: String) {
    assert_eq!(world.readers.len(), count);
    for reader in std::mem::take(&mut world.readers) {
        let reply = timeout(PATIENCE, reader)
            .await
            .expect("a reader is still waiting");
        assert_eq!(reply.unwrap().text(), body);
    }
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

#[then(regex = r#"^the body contains "([^"]*)"$"#)]
async fn body_contains(world: &mut World, text: String) {
    let body = world.reply().text();
    assert!(body.contains(&text), "{body}");
}

#[then("the body is empty")]
async fn body_is_empty(world: &mut World) {
    assert_eq!(world.reply().text(), "");
}

#[then("the body is every possible byte")]
async fn body_is_every_byte(world: &mut World) {
    assert_eq!(world.reply().body, every_byte());
}

#[then("the body is exactly what I sent")]
async fn body_is_what_i_sent(world: &mut World) {
    // Not assert_eq, which would print megabytes.
    assert!(!world.sent.is_empty(), "nothing was sent");
    assert!(world.reply().body == world.sent, "the body is different");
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

#[then("the ETag is strong")]
async fn strong_etag(world: &mut World) {
    let etag = world.reply().header("ETag").expect("no ETag");
    assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
}

#[then(regex = r#"^the header "([^"]*)" is the "([^"]*)" link$"#)]
async fn header_is_link(world: &mut World, name: String, rel: String) {
    let link = world.reply().link(&rel).expect("no such link");
    assert_eq!(world.reply().header(&name), Some(link.as_str()));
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

/// Reads a feed as pairs of path and body, which is empty for collections. Tombstones are not
/// expected.
async fn feed(world: &mut World, collection: &str) -> Vec<(String, String)> {
    objects(&world.read_feed(collection).await)
}

fn objects(changes: &[Reply]) -> Vec<(String, String)> {
    changes
        .iter()
        .map(|reply| {
            assert_eq!(reply.header("Tombstone"), None, "unexpected tombstone");
            (reply.link("canonical").unwrap(), reply.text())
        })
        .collect()
}

#[when("I read all streams to the end")]
async fn read_streams(world: &mut World) {
    world.streamed = world.read_streams().await;
}

#[then("together, they had:")]
async fn streams_had(world: &mut World, step: &Step) {
    let expected: Vec<_> = rows(step)
        .iter()
        .map(|row| (row[0].clone(), row[1].clone()))
        .collect();
    assert_eq!(objects(&world.streamed), expected);
}

#[then(
    regex = r#"^together, they had all (\d+) objects in "([^"]*)" in the order they were written$"#
)]
async fn streams_had_all(world: &mut World, count: usize, collection: String) {
    assert_eq!(objects(&world.streamed), numbered(&collection, count));
}

#[then(regex = r#"^the feed of "([^"]*)" is:$"#)]
async fn feed_is(world: &mut World, step: &Step, collection: String) {
    let expected: Vec<_> = rows(step)
        .iter()
        .map(|row| (row[0].clone(), row[1].clone()))
        .collect();
    assert_eq!(feed(world, &collection).await, expected);
}

#[then(regex = r#"^the feed of "([^"]*)" is empty$"#)]
async fn feed_is_empty(world: &mut World, collection: String) {
    assert_eq!(feed(world, &collection).await, []);
}

#[then(regex = r#"^the feed of "([^"]*)" lists all (\d+) objects in the order they were written$"#)]
async fn feed_in_order(world: &mut World, collection: String, count: usize) {
    assert_eq!(feed(world, &collection).await, numbered(&collection, count));
}

/// What the step that stores many objects has stored.
fn numbered(collection: &str, count: usize) -> Vec<(String, String)> {
    let object = |number| (format!("{collection}{number}"), format!("body {number}"));
    (1..=count).map(object).collect()
}
