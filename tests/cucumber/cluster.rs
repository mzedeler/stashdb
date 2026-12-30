//! Several servers that work together, and things that can happen to them.

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use cucumber::{given, then, when};
use tokio::time::{Instant, sleep};

use crate::authority::Authority;
use crate::server::{Exit, Server};
use crate::world::{Reply, World};

/// Longer than it takes to elect a leader.
const PATIENCE: Duration = Duration::from_secs(20);

#[derive(Debug)]
pub struct Cluster {
    directory: PathBuf,
    addresses: BTreeMap<u64, String>,
    servers: BTreeMap<u64, Server>,
    /// The server that requests are sent to.
    current: u64,
    /// The server that something has happened to.
    victim: Option<u64>,
    is_frozen: bool,
    /// Signs the certificates of the servers, if the cluster is encrypted.
    authority: Option<Authority>,
}

/// An address that other servers can be told about before it is used.
fn free_address() -> String {
    // Below the range that the system picks ports from, and different for every process.
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let offset = std::process::id() as u16 % 100 * 100;
    loop {
        let port = 20000 + (offset + NEXT.fetch_add(1, Ordering::Relaxed)) % 12000;
        let address = format!("127.0.0.1:{port}");
        if TcpListener::bind(&address).is_ok() {
            return address;
        }
    }
}

impl Cluster {
    fn new(directory: PathBuf, size: u64) -> Self {
        Self {
            directory,
            addresses: (1..=size).map(|number| (number, free_address())).collect(),
            servers: BTreeMap::new(),
            current: 1,
            victim: None,
            is_frozen: false,
            authority: None,
        }
    }

    fn data_dir(&self, number: u64) -> PathBuf {
        self.directory.join(number.to_string())
    }

    fn certificate_dir(&self, number: u64) -> PathBuf {
        self.directory.join(format!("certificates-{number}"))
    }

    /// The options for the files of a server, which are made if there are none.
    fn certificate_options(&self, number: u64) -> Vec<String> {
        let Some(authority) = &self.authority else {
            return Vec::new();
        };
        let directory = self.certificate_dir(number);
        if !directory.exists() {
            authority.issue(&directory, "127.0.0.1", false);
        }
        [
            ("--cluster-ca", "ca.pem"),
            ("--cluster-certificate", "server.pem"),
            ("--cluster-key", "server.key"),
        ]
        .into_iter()
        .flat_map(|(option, file)| {
            [
                option.to_owned(),
                directory.join(file).display().to_string(),
            ]
        })
        .collect()
    }

    /// Restarts all servers, but never more than one at a time.
    async fn restart_in_turn(&mut self) {
        for number in self.servers.keys().copied().collect::<Vec<_>>() {
            self.servers.remove(&number).unwrap().stop().await;
            self.start(number).await;
            self.leader().await;
        }
    }

    /// Reaches the address that is for the servers. Shows the certificate of one, if there are
    /// any.
    fn internal_client(&self, number: u64) -> reqwest::ClientBuilder {
        let client = reqwest::Client::builder().no_proxy();
        if self.authority.is_none() {
            return client;
        }
        let read = |file| std::fs::read(self.certificate_dir(number).join(file)).unwrap();
        let authorities = reqwest::Certificate::from_pem_bundle(&read("ca.pem")).unwrap();
        let identity = [read("server.pem"), read("server.key")].concat();
        client
            .tls_certs_only(authorities)
            .identity(reqwest::Identity::from_pem(&identity).unwrap())
    }

    fn internal_url(&self, number: u64) -> String {
        let scheme = if self.authority.is_some() {
            "https"
        } else {
            "http"
        };
        format!("{scheme}://{}", self.addresses[&number])
    }

    async fn try_start(&mut self, number: u64) -> Result<(), Exit> {
        let servers: Vec<_> = self
            .addresses
            .iter()
            .map(|(number, address)| format!("{number}={address}"))
            .collect();
        let mut options = [
            "--cluster",
            &servers.join(","),
            "--server",
            &number.to_string(),
        ]
        .map(str::to_owned)
        .to_vec();
        options.extend(self.certificate_options(number));
        let server = Server::start(&self.data_dir(number), &options, &[]).await?;
        self.servers.insert(number, server);
        Ok(())
    }

    async fn start(&mut self, number: u64) {
        if let Err(failure) = self.try_start(number).await {
            panic!("server {number} didn't start: {}", failure.stderr);
        }
    }

    pub fn url(&self) -> &str {
        &self.servers[&self.current].url
    }

    async fn status(&self, number: u64) -> Option<serde_json::Value> {
        let url = format!("{}/status", self.internal_url(number));
        let client = self
            .internal_client(number)
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        let status = client.get(url).send().await.ok()?.bytes().await.ok()?;
        Some(serde_json::from_slice(&status).unwrap())
    }

    /// What a server thinks is the leader.
    async fn opinion(&self, number: u64) -> Option<u64> {
        self.status(number).await?["leader"].as_u64()
    }

    /// Servers that are running.
    fn healthy(&self) -> Vec<u64> {
        let is_healthy = |number: &u64| !self.is_frozen || Some(*number) != self.victim;
        self.servers.keys().copied().filter(is_healthy).collect()
    }

    /// The leader that all healthy servers agree on. Waits until they do.
    async fn leader(&self) -> u64 {
        let deadline = Instant::now() + PATIENCE;
        let healthy = self.healthy();
        loop {
            let mut opinions = Vec::new();
            for number in &healthy {
                opinions.push(self.opinion(*number).await);
            }
            if let Some(leader) = opinions[0]
                && healthy.contains(&leader)
                && opinions.iter().all(|opinion| *opinion == Some(leader))
            {
                return leader;
            }
            assert!(Instant::now() < deadline, "no leader: {opinions:?}");
            sleep(Duration::from_millis(20)).await;
        }
    }

    async fn other_than_leader(&self) -> u64 {
        let leader = self.leader().await;
        let mut others = self.healthy().into_iter();
        others.find(|number| *number != leader).unwrap()
    }

    /// Does something bad to a server, and makes requests go to another one.
    async fn harm(&mut self, number: u64, how: &str) {
        self.victim = Some(number);
        match how {
            "killed" => self.servers.remove(&number).unwrap().kill().await,
            "told to stop" => {
                let status = self.servers.remove(&number).unwrap().stop().await.status;
                assert!(status.success(), "the server stopped with {status}");
            }
            "frozen" => {
                self.servers[&number].signal("STOP").await;
                self.is_frozen = true;
            }
            _ => panic!("no server can be {how}"),
        }
        self.current = self.healthy()[0];
    }

    fn victim(&self) -> u64 {
        self.victim.expect("nothing has happened to any server")
    }
}

impl World {
    fn cluster(&mut self) -> &mut Cluster {
        self.cluster.as_mut().expect("there is no cluster")
    }

    fn cluster_dir(&self) -> PathBuf {
        let data_dir = self.data_dir();
        data_dir.parent().map(Path::to_owned).unwrap()
    }
}

#[given(regex = r"^a cluster of (\d+) servers$")]
async fn cluster(world: &mut World, size: u64) {
    let mut cluster = Cluster::new(world.cluster_dir(), size);
    for number in 1..=size {
        cluster.start(number).await;
    }
    cluster.leader().await;
    world.cluster = Some(cluster);
}

#[given(regex = r"^a cluster of (\d+) servers, of which only the first (\d+) have been started$")]
async fn incomplete_cluster(world: &mut World, size: u64, started: u64) {
    let mut cluster = Cluster::new(world.cluster_dir(), size);
    for number in 1..=started {
        cluster.start(number).await;
    }
    world.cluster = Some(cluster);
}

#[when(regex = r"^server (\d+) is started$")]
async fn start_server(world: &mut World, number: u64) {
    world.cluster().start(number).await;
}

#[when(regex = r"^I use server (\d+)$")]
async fn use_server(world: &mut World, number: u64) {
    world.cluster().current = number;
}

#[when("I use the leader")]
async fn use_leader(world: &mut World) {
    let cluster = world.cluster();
    cluster.current = cluster.leader().await;
}

#[when("I use a server that doesn't lead")]
async fn use_follower(world: &mut World) {
    let cluster = world.cluster();
    cluster.current = cluster.other_than_leader().await;
}

#[when("I use that server")]
async fn use_victim(world: &mut World) {
    let cluster = world.cluster();
    cluster.current = cluster.victim();
}

#[when(regex = r"^the leader is (killed|told to stop|frozen)$")]
async fn harm_leader(world: &mut World, how: String) {
    let cluster = world.cluster();
    let leader = cluster.leader().await;
    cluster.harm(leader, &how).await;
}

#[when(regex = r"^a server that doesn't lead is (killed|told to stop|frozen)$")]
async fn harm_follower(world: &mut World, how: String) {
    let cluster = world.cluster();
    let number = cluster.other_than_leader().await;
    cluster.harm(number, &how).await;
}

#[when(regex = r"^server (\d+) is killed$")]
async fn harm_server(world: &mut World, number: u64) {
    world.cluster().harm(number, "killed").await;
}

#[when(regex = r"^servers (\d+) and (\d+) are lost forever$")]
async fn lose_servers(world: &mut World, first: u64, second: u64) {
    let cluster = world.cluster();
    for number in [first, second] {
        cluster.harm(number, "killed").await;
        std::fs::remove_dir_all(cluster.data_dir(number)).unwrap();
    }
}

impl Cluster {
    /// Runs the server with an option that makes it exit instead of serving.
    async fn forget_others(&self, number: u64) -> Exit {
        let mut options = self.certificate_options(number);
        options.push("--forget-other-servers".to_owned());
        let result = Server::start(&self.data_dir(number), &options, &[]).await;
        result.expect_err("the server should have exited")
    }
}

#[when(regex = r"^server (\d+) is stopped, and forgets the other servers$")]
async fn forget_others(world: &mut World, number: u64) {
    let cluster = world.cluster();
    if let Some(server) = cluster.servers.remove(&number) {
        server.stop().await;
    }
    let exit = cluster.forget_others(number).await;
    assert!(exit.status.success(), "{}", exit.stderr);
    world.exit = Some(exit);
}

#[when(regex = r"^I try to make server (\d+) forget the other servers$")]
async fn try_to_forget_others(world: &mut World, number: u64) {
    world.failure = Some(world.cluster().forget_others(number).await);
}

#[when("all servers are killed and started again")]
async fn restart_all(world: &mut World) {
    let cluster = world.cluster();
    let numbers: Vec<u64> = cluster.servers.keys().copied().collect();
    for server in std::mem::take(&mut cluster.servers).into_values() {
        server.kill().await;
    }
    for number in numbers {
        cluster.start(number).await;
    }
}

#[when("that server is started again")]
async fn revive(world: &mut World) {
    let cluster = world.cluster();
    cluster.start(cluster.victim()).await;
}

#[when("that server is thawed")]
async fn thaw(world: &mut World) {
    let cluster = world.cluster();
    cluster.servers[&cluster.victim()].signal("CONT").await;
    cluster.is_frozen = false;
}

#[when("that server is started again without its data")]
async fn lose_data(world: &mut World) {
    let cluster = world.cluster();
    let number = cluster.victim();
    std::fs::remove_dir_all(cluster.data_dir(number)).unwrap();
    let failure = match cluster.try_start(number).await {
        Err(failure) => failure,
        // It stops when it hears from the others.
        Ok(()) => cluster.servers.remove(&number).unwrap().exit().await,
    };
    world.failure = Some(failure);
}

#[when(regex = r"^its data is used for server 1 of a cluster of (\d+) servers$")]
async fn single_to_cluster(world: &mut World, size: u64) {
    let mut cluster = Cluster::new(world.cluster_dir(), size);
    std::fs::rename(world.data_dir(), cluster.data_dir(1)).unwrap();
    for number in 1..=size {
        cluster.start(number).await;
    }
    world.cluster = Some(cluster);
}

#[when(regex = r"^I try to use the data of server (\d+) for server (\d+)$")]
async fn swap_data(world: &mut World, from: u64, to: u64) {
    let cluster = world.cluster();
    for number in [from, to] {
        cluster.servers.remove(&number).unwrap().kill().await;
    }
    std::fs::remove_dir_all(cluster.data_dir(to)).unwrap();
    std::fs::rename(cluster.data_dir(from), cluster.data_dir(to)).unwrap();
    world.failure = cluster.try_start(to).await.err();
}

#[when(regex = r"^a new server (\d+) is started$")]
async fn start_new_server(world: &mut World, number: u64) {
    let cluster = world.cluster();
    cluster.addresses.insert(number, free_address());
    cluster.start(number).await;
}

#[when("that server is started with an empty data directory")]
async fn start_empty(world: &mut World) {
    let cluster = world.cluster();
    let number = cluster.victim();
    std::fs::remove_dir_all(cluster.data_dir(number)).unwrap();
    cluster.start(number).await;
}

#[when("that server is started again at another address")]
async fn move_server(world: &mut World) {
    let cluster = world.cluster();
    let number = cluster.victim();
    cluster.addresses.insert(number, free_address());
    cluster.start(number).await;
}

#[when("all servers are stopped, and started at other addresses")]
async fn move_all(world: &mut World) {
    let cluster = world.cluster();
    for server in std::mem::take(&mut cluster.servers).into_values() {
        server.kill().await;
    }
    for address in cluster.addresses.values_mut() {
        *address = free_address();
    }
    let numbers: Vec<u64> = cluster.addresses.keys().copied().collect();
    for number in numbers {
        cluster.start(number).await;
    }
}

#[when("that server stops by itself")]
async fn stops_by_itself(world: &mut World) {
    let cluster = world.cluster();
    let number = cluster.victim();
    let server = cluster.servers.remove(&number).unwrap();
    world.failure = Some(server.exit().await);
}

/// Sends a request to the address that is for the servers.
async fn administrate(world: &mut World, method: reqwest::Method, number: u64) {
    let cluster = world.cluster();
    let url = format!("{}/servers/{number}", cluster.internal_url(cluster.current));
    let address = cluster.addresses.get(&number).cloned().unwrap_or_default();
    let client = cluster.internal_client(cluster.current).build().unwrap();
    let response = client.request(method, url).body(address).send().await;
    let response = response.unwrap();
    let reply = Reply {
        status: response.status(),
        headers: response.headers().clone(),
        body: response.bytes().await.unwrap().to_vec(),
    };
    world.receive(reply);
}

#[when(regex = r"^I add server (\d+)$")]
async fn add_server(world: &mut World, number: u64) {
    administrate(world, reqwest::Method::PUT, number).await;
}

#[when("I add that server")]
async fn add_victim(world: &mut World) {
    let number = world.cluster().victim();
    administrate(world, reqwest::Method::PUT, number).await;
}

#[when(regex = r"^I remove server (\d+)$")]
async fn remove_server(world: &mut World, number: u64) {
    world.cluster().victim = Some(number);
    administrate(world, reqwest::Method::DELETE, number).await;
}

#[when("I remove that server")]
async fn remove_victim(world: &mut World) {
    let number = world.cluster().victim();
    administrate(world, reqwest::Method::DELETE, number).await;
}

#[when("I remove the leader")]
async fn remove_leader(world: &mut World) {
    let cluster = world.cluster();
    let leader = cluster.leader().await;
    cluster.victim = Some(leader);
    cluster.current = cluster.other_than_leader().await;
    administrate(world, reqwest::Method::DELETE, leader).await;
}

#[then(regex = r"^the cluster consists of servers? ([\d, and]+)$")]
async fn cluster_consists_of(world: &mut World, numbers: String) {
    let expected: Vec<u64> = numbers
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|number| number.parse().ok())
        .collect();
    let cluster = world.cluster();
    let deadline = Instant::now() + PATIENCE;
    loop {
        let mut answers = Vec::new();
        for number in &expected {
            let status = cluster.status(*number).await.unwrap_or_default();
            let servers = status["servers"].as_object().cloned().unwrap_or_default();
            let voters: Vec<u64> = servers
                .iter()
                .filter(|(_, server)| server["votes"] == true)
                .map(|(number, _)| number.parse().unwrap())
                .collect();
            answers.push((voters, servers.len()));
        }
        let is_right =
            |(voters, count): &(Vec<u64>, usize)| *voters == expected && *count == expected.len();
        if answers.iter().all(is_right) {
            return;
        }
        assert!(Instant::now() < deadline, "{answers:?}");
        sleep(Duration::from_millis(50)).await;
    }
}

#[when("another server leads")]
#[then("another server leads")]
async fn another_leads(world: &mut World) {
    let cluster = world.cluster();
    assert_ne!(cluster.leader().await, cluster.victim());
}

#[given(regex = r#"^GET "([^"]*)" returns "([^"]*)" on every server$"#)]
#[then(regex = r#"^GET "([^"]*)" returns "([^"]*)" on every server$"#)]
async fn get_everywhere(world: &mut World, path: String, body: String) {
    for number in world.cluster().healthy() {
        world.cluster().current = number;
        world.get(&path).await;
        let reply = world.reply();
        assert_eq!(
            (reply.status.as_u16(), reply.text()),
            (200, body.clone()),
            "server {number}"
        );
    }
}

#[then(regex = r#"^the feed of "([^"]*)" is the same on every server$"#)]
async fn same_feed(world: &mut World, collection: String) {
    let mut feeds = Vec::new();
    for number in world.cluster().healthy() {
        world.cluster().current = number;
        let feed: Vec<_> = world
            .read_feed(&collection)
            .await
            .into_iter()
            .map(|reply| {
                let headers = ["Revision", "ETag", "Last-Modified", "Tombstone"]
                    .map(|name| reply.header(name).map(str::to_owned));
                (reply.link("canonical"), headers, reply.body)
            })
            .collect();
        feeds.push(feed);
    }
    assert!(!feeds[0].is_empty(), "there is nothing in the feed");
    assert!(feeds.iter().all(|feed| *feed == feeds[0]), "{feeds:?}");
}

/// More than the log keeps, so that a server that was away needs a copy of everything.
#[when(regex = r#"^(\d+) objects of (\d+) MiB are stored in "([^"]*)"$"#)]
async fn store_large_objects(world: &mut World, count: usize, size: usize, collection: String) {
    for number in 1..=count {
        let body = vec![number as u8; size << 20];
        let path = format!("{collection}{number}");
        world.send("PUT", &path, &Vec::new(), body).await;
        assert!(
            world.reply().status.is_success(),
            "{}",
            world.reply().text()
        );
    }
}

#[then(regex = r#"^"([^"]*)" contains (\d+) objects of (\d+) MiB$"#)]
async fn large_objects_are_there(world: &mut World, collection: String, count: usize, size: usize) {
    // Copying everything takes longer than requests wait.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        world.get(&collection).await;
        if world.reply().status.is_success() {
            break;
        }
        assert!(Instant::now() < deadline, "the server never caught up");
    }
    for number in 1..=count {
        world.get(&format!("{collection}{number}")).await;
        let body = &world.reply().body;
        assert!(*body == vec![number as u8; size << 20], "object {number}");
    }
}

// Encryption

#[given(regex = r"^an encrypted cluster of (\d+) servers$")]
async fn encrypted_cluster(world: &mut World, size: u64) {
    incomplete_encrypted_cluster(world, size, size).await;
    world.cluster().leader().await;
}

#[given(
    regex = r"^an encrypted cluster of (\d+) servers, of which only the first (\d+) have been started$"
)]
async fn incomplete_encrypted_cluster(world: &mut World, size: u64, started: u64) {
    let mut cluster = Cluster::new(world.cluster_dir(), size);
    cluster.authority = Some(Authority::new());
    for number in 1..=started {
        cluster.start(number).await;
    }
    world.cluster = Some(cluster);
}

#[when("all servers are killed, and started again with certificates")]
async fn begin_encryption(world: &mut World) {
    world.cluster().authority = Some(Authority::new());
    restart_all(world).await;
}

#[when("each server in turn is restarted with a new certificate")]
async fn renew_certificates(world: &mut World) {
    let cluster = world.cluster();
    let authority = cluster.authority.as_ref().unwrap();
    for number in cluster.servers.keys() {
        authority.issue(&cluster.certificate_dir(*number), "127.0.0.1", false);
    }
    cluster.restart_in_turn().await;
}

#[when("the authority is replaced in three rounds")]
async fn replace_authority(world: &mut World) {
    let cluster = world.cluster();
    let new = Authority::new();
    let old = cluster.authority.as_ref().unwrap();
    let both = old.certificate() + &new.certificate();
    let directories: Vec<_> = cluster
        .servers
        .keys()
        .map(|number| cluster.certificate_dir(*number))
        .collect();

    for directory in &directories {
        std::fs::write(directory.join("ca.pem"), &both).unwrap();
    }
    cluster.restart_in_turn().await;
    for directory in &directories {
        new.issue(directory, "127.0.0.1", false);
        std::fs::write(directory.join("ca.pem"), &both).unwrap();
    }
    cluster.restart_in_turn().await;
    for directory in &directories {
        std::fs::write(directory.join("ca.pem"), new.certificate()).unwrap();
    }
    cluster.restart_in_turn().await;
    cluster.authority = Some(new);
}

#[when(regex = r"^server (\d+) is started with files from another authority$")]
async fn start_stranger(world: &mut World, number: u64) {
    let cluster = world.cluster();
    Authority::new().issue(&cluster.certificate_dir(number), "127.0.0.1", false);
    cluster.start(number).await;
}

#[when(regex = r"^server (\d+) is started without certificates$")]
async fn start_unencrypted(world: &mut World, number: u64) {
    let cluster = world.cluster();
    let authority = cluster.authority.take();
    cluster.start(number).await;
    cluster.authority = authority;
}

#[when(regex = r#"^I try to start server (\d+) with a certificate (.*)$"#)]
async fn try_certificate(world: &mut World, number: u64, kind: String) {
    let cluster = world.cluster();
    let directory = cluster.certificate_dir(number);
    let authority = cluster.authority.as_ref().unwrap();
    match kind.as_str() {
        "that has expired" => {
            authority.issue(&directory, "127.0.0.1", true);
        }
        "from another authority" => {
            Authority::new().issue(&directory, "127.0.0.1", false);
            std::fs::write(directory.join("ca.pem"), authority.certificate()).unwrap();
        }
        "that belongs to another key" => {
            authority.issue(&directory, "127.0.0.1", false);
            let certificate = std::fs::read(directory.join("server.pem")).unwrap();
            authority.issue(&directory, "127.0.0.1", false);
            std::fs::write(directory.join("server.pem"), certificate).unwrap();
        }
        _ => {
            let host = kind
                .strip_prefix("for \"")
                .and_then(|kind| kind.strip_suffix('"'));
            authority.issue(&directory, host.expect("no such certificate"), false);
        }
    }
    world.failure = cluster.try_start(number).await.err();
}

#[when(
    regex = r"^I try to make server (\d+) forget the other servers without giving certificates$"
)]
async fn try_to_forget_unencrypted(world: &mut World, number: u64) {
    let cluster = world.cluster();
    let authority = cluster.authority.take();
    let exit = cluster.forget_others(number).await;
    cluster.authority = authority;
    world.failure = Some(exit);
}

/// Asks for the status, like the servers and `curl` do.
async fn ask(client: reqwest::ClientBuilder, url: String) -> reqwest::Result<reqwest::Response> {
    let client = client.timeout(Duration::from_secs(5)).build().unwrap();
    client.get(url + "/status").send().await
}

#[then(regex = r"^server (\d+) answers somebody with a certificate$")]
async fn answers_with_certificate(world: &mut World, number: u64) {
    let cluster = world.cluster();
    let answer = ask(
        cluster.internal_client(number),
        cluster.internal_url(number),
    )
    .await;
    assert_eq!(answer.unwrap().status(), 200);
}

#[then(regex = r"^server (\d+) doesn't answer somebody without a certificate$")]
async fn refuses_without_certificate(world: &mut World, number: u64) {
    let cluster = world.cluster();
    let authority = std::fs::read(cluster.certificate_dir(number).join("ca.pem")).unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .tls_certs_only([reqwest::Certificate::from_pem(&authority).unwrap()]);
    let answer = ask(client, cluster.internal_url(number)).await;
    assert!(answer.is_err(), "{answer:?}");
}

#[then(regex = r"^server (\d+) doesn't answer somebody who doesn't encrypt$")]
async fn refuses_unencrypted(world: &mut World, number: u64) {
    let cluster = world.cluster();
    let url = format!("http://{}", cluster.addresses[&number]);
    let answer = ask(reqwest::Client::builder().no_proxy(), url).await;
    assert!(answer.is_err(), "{answer:?}");
}

#[when(regex = r"^server (\d+) is told to stop$")]
async fn stop_one(world: &mut World, number: u64) {
    let server = world.cluster().servers.remove(&number).unwrap();
    world.exit = Some(server.stop().await);
}

/// Version 2.0.0 used other paths for the requests between servers.
#[when(regex = r"^a server with version 2\.0\.0 asks server (\d+) for its vote$")]
async fn old_version_asks(world: &mut World, number: u64) {
    let cluster = world.cluster();
    let status = cluster.status(number).await.unwrap();
    let recipient = format!("{number}/{}", status["instance"].as_str().unwrap());
    let request = cluster
        .internal_client(number)
        .build()
        .unwrap()
        .post(cluster.internal_url(number) + "/v1/vote")
        .header("stashdb-recipient", recipient);
    let response = request.send().await.unwrap();
    let reply = Reply {
        status: response.status(),
        headers: response.headers().clone(),
        body: response.bytes().await.unwrap().to_vec(),
    };
    world.receive(reply);
}
