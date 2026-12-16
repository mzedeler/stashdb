//! Clusters on a real network, where every server has its own address and its own cable.
//!
//! When a server on the same machine dies, the others are told at once that nobody is listening.
//! That isn't so when a cable is pulled: what is sent just disappears, and every timeout has to
//! be right. This also shows what happens on connections that are slow or that lose packets.
//!
//! It takes network namespaces, which Linux lets ordinary users create in a user namespace. The
//! test starts itself again in there, so nothing of it is visible outside, and nothing is left
//! behind. Where that isn't allowed, the test is left out, unless `STASHDB_NETWORK=1` demands it.
//! It is also left out unless `STASHDB_SLOW=1` is set.

use std::collections::HashSet;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::StatusCode;
use tempfile::TempDir;
use tokio::process::Child;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

const INSIDE: &str = "STASHDB_INSIDE_NAMESPACE";
const SERVERS: [u64; 3] = [1, 2, 3];
const PATIENCE: Duration = Duration::from_secs(60);

/// A command that runs in namespaces of its own, in which we are root.
fn isolated(program: &std::ffi::OsStr) -> Command {
    let mut command = Command::new("unshare");
    command
        .args(["--user", "--map-root-user", "--net", "--mount", "--pid"])
        .args(["--fork", "--kill-child", "--mount-proc", "--"])
        .arg(program);
    command
}

/// Runs a test again in namespaces, unless it already is there.
fn run(name: &str, test: impl Future<Output = ()>) {
    if std::env::var_os(INSIDE).is_some() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        return runtime.block_on(test);
    }
    let is_set = |name| std::env::var(name).is_ok_and(|value| value == "1");
    if !is_set("STASHDB_SLOW") {
        eprintln!("{name} was left out. Set STASHDB_SLOW=1 to run it.");
        return;
    }
    let probe = "ip link add name a type veth peer name b && tc qdisc add dev a root netem loss 1%";
    let probe = isolated("sh".as_ref()).args(["-c", probe]).output();
    if !probe.as_ref().is_ok_and(|probe| probe.status.success()) {
        assert!(!is_set("STASHDB_NETWORK"), "no namespaces: {probe:?}");
        eprintln!("{name} was left out, because it can't create networks here: {probe:?}");
        return;
    }
    let status = isolated(std::env::current_exe().unwrap().as_os_str())
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(INSIDE, "1")
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "{name} failed, see above");
}

fn shell(script: &str) {
    let output = Command::new("sh").args(["-ec", script]).output().unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{script}\n{error}");
}

/// Where the other servers reach a server.
fn internal_address(server: u64) -> String {
    format!("10.99.0.{server}:3001")
}

/// Where clients reach it.
fn address(server: u64) -> String {
    format!("10.99.0.{server}:3000")
}

struct Cluster {
    directory: TempDir,
    servers: Vec<(u64, Child)>,
    client: reqwest::Client,
}

impl Cluster {
    /// Connects three machines and this one to a switch. `quality` is how bad the cables of the
    /// servers are, in both directions, in the words of `tc netem`.
    async fn new(quality: &str) -> Self {
        shell(
            "mount -t tmpfs tmpfs /run
             ip link set lo up
             ip link add name switch type bridge
             ip addr add 10.99.0.254/24 dev switch
             ip link set switch up",
        );
        for server in SERVERS {
            shell(&format!(
                "ip netns add s{server}
                 ip link add name cable{server} type veth peer name eth0 netns s{server}
                 ip link set cable{server} master switch
                 ip link set cable{server} up
                 nsenter --net=/run/netns/s{server} sh -ec '
                     ip link set lo up
                     ip addr add 10.99.0.{server}/24 dev eth0
                     ip link set eth0 up
                     tc qdisc add dev eth0 root netem {quality}'
                 tc qdisc add dev cable{server} root netem {quality}"
            ));
        }
        let mut cluster = Self {
            directory: TempDir::new().unwrap(),
            servers: Vec::new(),
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
        };
        for server in SERVERS {
            cluster.start(server);
        }
        cluster.leader_among(&SERVERS).await;
        cluster
    }

    fn start(&mut self, server: u64) {
        let members = SERVERS.map(|server| format!("{server}={}", internal_address(server)));
        let log = self.directory.path().join(format!("{server}.log"));
        let log = std::fs::File::options().create(true).append(true).open(log);
        let process = tokio::process::Command::new("nsenter")
            .arg(format!("--net=/run/netns/s{server}"))
            .arg(env!("CARGO_BIN_EXE_stashdb"))
            .args(["--listen", &address(server)])
            .args(["--cluster", &members.join(",")])
            .args(["--server", &server.to_string()])
            .arg("--data-dir")
            .arg(self.directory.path().join(server.to_string()))
            .stdout(Stdio::null())
            .stderr(log.unwrap())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        self.servers.push((server, process));
    }

    async fn kill(&mut self, server: u64) {
        let index = self.servers.iter().position(|(other, _)| *other == server);
        let (_, mut process) = self.servers.remove(index.unwrap());
        process.kill().await.unwrap();
    }

    /// The switch stops passing anything on. The server itself doesn't notice.
    fn pull_cable(&self, server: u64) {
        shell(&format!("ip link set cable{server} nomaster"));
    }

    fn plug_cable_in(&self, server: u64) {
        shell(&format!("ip link set cable{server} master switch"));
    }

    async fn opinion(&self, server: u64) -> Option<u64> {
        let request = self
            .client
            .get(format!("http://{}/status", internal_address(server)));
        let answer = request.timeout(Duration::from_secs(2)).send().await.ok()?;
        let status: serde_json::Value = serde_json::from_slice(&answer.bytes().await.ok()?).ok()?;
        status["leader"].as_u64()
    }

    /// Waits until some servers agree on one of them.
    async fn leader_among(&self, servers: &[u64]) -> u64 {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let mut opinions = HashSet::new();
            for server in servers {
                opinions.insert(self.opinion(*server).await);
            }
            if let [Some(leader)] = opinions.iter().copied().collect::<Vec<_>>()[..]
                && servers.contains(&leader)
            {
                return leader;
            }
            assert!(Instant::now() < deadline, "no leader: {opinions:?}");
            sleep(Duration::from_millis(100)).await;
        }
    }

    /// Waits until a server returns an object.
    async fn wait_for(&self, server: u64, path: &str, body: &[u8]) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let request = self.client.get(format!("http://{}{path}", address(server)));
            if let Ok(answer) = request.timeout(PATIENCE).send().await
                && answer.status() == StatusCode::OK
                && let Ok(found) = answer.bytes().await
            {
                assert!(
                    found == body,
                    "server {server} has something else in {path}"
                );
                return;
            }
            assert!(Instant::now() < deadline, "server {server} has no {path}");
            sleep(Duration::from_millis(200)).await;
        }
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        for server in SERVERS {
            let log = self.directory.path().join(format!("{server}.log"));
            let log = std::fs::read_to_string(log).unwrap_or_default();
            let lines: Vec<_> = log.lines().collect();
            let last = &lines[lines.len().saturating_sub(30)..];
            eprintln!("Server {server}:\n{}", last.join("\n"));
        }
    }
}

/// Numbers that are in the list for certain.
type Acknowledged = Arc<Mutex<HashSet<u64>>>;

/// Clients that add numbers to one list, each with its own server. Whatever happens, the list must
/// have every number that was acknowledged before it was read, and none twice.
struct Writers {
    stopping: Arc<AtomicBool>,
    acknowledged: Acknowledged,
    tasks: Vec<JoinHandle<()>>,
    /// How many times each server has answered.
    answers: [Arc<AtomicUsize>; 3],
}

impl Writers {
    fn start() -> Self {
        let mut writers = Self {
            stopping: Arc::default(),
            acknowledged: Arc::default(),
            tasks: Vec::new(),
            answers: Default::default(),
        };
        for (index, server) in SERVERS.into_iter().enumerate() {
            let stopping = Arc::clone(&writers.stopping);
            let acknowledged = Arc::clone(&writers.acknowledged);
            let answers = Arc::clone(&writers.answers[index]);
            writers.tasks.push(tokio::spawn(async move {
                let timeout = Duration::from_secs(5);
                let client = reqwest::Client::builder().no_proxy().timeout(timeout);
                let client = client.build().unwrap();
                let url = format!("http://{}/list", address(server));
                let mut number = server;
                while !stopping.load(Ordering::Relaxed) {
                    if add(&client, &url, number, &acknowledged).await.is_some() {
                        answers.fetch_add(1, Ordering::Relaxed);
                    } else {
                        sleep(Duration::from_millis(50)).await;
                    }
                    // Never the same again, because it may have been added without an answer.
                    number += 10;
                }
            }));
        }
        writers
    }

    fn answers_of(&self, server: u64) -> usize {
        self.answers[server as usize - 1].load(Ordering::Relaxed)
    }

    /// Waits until a server has answered a few more times.
    async fn wait_for_progress(&self, server: u64) {
        let goal = self.answers_of(server) + 3;
        let deadline = Instant::now() + PATIENCE;
        while self.answers_of(server) < goal {
            assert!(Instant::now() < deadline, "server {server} doesn't answer");
            sleep(Duration::from_millis(50)).await;
        }
    }

    async fn finish(self) -> usize {
        self.stopping.store(true, Ordering::Relaxed);
        for task in self.tasks {
            task.await.unwrap();
        }
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for server in SERVERS {
            let url = format!("http://{}/list", address(server));
            let deadline = Instant::now() + PATIENCE;
            while read(&client, &url, &self.acknowledged).await.is_none() {
                assert!(Instant::now() < deadline, "server {server} doesn't answer");
                sleep(Duration::from_millis(200)).await;
            }
        }
        self.acknowledged.lock().unwrap().len()
    }
}

/// Returns the list and its ETag, if there was an answer.
async fn read(
    client: &reqwest::Client,
    url: &str,
    acknowledged: &Acknowledged,
) -> Option<(String, Option<String>)> {
    let before = acknowledged.lock().unwrap().clone();
    let answer = client.get(url).send().await.ok()?;
    let (etag, list) = match answer.status() {
        StatusCode::OK => {
            let etag = answer.headers()["etag"].to_str().unwrap().to_owned();
            (Some(etag), answer.text().await.ok()?)
        }
        StatusCode::NOT_FOUND => (None, String::new()),
        _ => return None,
    };
    let numbers: Vec<u64> = list.lines().map(|line| line.parse().unwrap()).collect();
    let distinct: HashSet<u64> = numbers.iter().copied().collect();
    assert_eq!(
        distinct.len(),
        numbers.len(),
        "{url} has added something twice"
    );
    let lost: Vec<_> = before.difference(&distinct).collect();
    assert!(lost.is_empty(), "{url} doesn't know about {lost:?}");
    Some((list, etag))
}

/// Adds a number to the list. Returns nothing if it isn't known whether that has worked.
async fn add(
    client: &reqwest::Client,
    url: &str,
    number: u64,
    acknowledged: &Acknowledged,
) -> Option<()> {
    let (list, etag) = read(client, url, acknowledged).await?;
    let request = client.put(url).body(format!("{list}{number}\n"));
    let request = match etag {
        Some(etag) => request.header("If-Match", etag),
        None => request.header("If-None-Match", "*"),
    };
    let status = request.send().await.ok()?.status();
    match status {
        StatusCode::CREATED | StatusCode::NO_CONTENT => {
            acknowledged.lock().unwrap().insert(number);
        }
        StatusCode::PRECONDITION_FAILED => {}
        _ => return None,
    }
    Some(())
}

/// The distance between two continents, on a bad day.
#[test]
fn slow_connections_that_lose_packets() {
    run("slow_connections_that_lose_packets", async {
        let cluster = Cluster::new("delay 25ms 5ms loss 1%").await;
        let writers = Writers::start();
        sleep(Duration::from_secs(20)).await;
        for server in SERVERS {
            writers.wait_for_progress(server).await;
        }
        let count = writers.finish().await;
        eprintln!("{count} changes");
        cluster.leader_among(&SERVERS).await;
    });
}

/// The old leader still believes that it leads, and nobody tells it that its messages don't
/// arrive. It must not answer with what it remembers.
#[test]
fn the_cable_of_the_leader_is_pulled() {
    run("the_cable_of_the_leader_is_pulled", async {
        let cluster = Cluster::new("delay 1ms").await;
        let writers = Writers::start();
        for _ in 0..4 {
            let leader = cluster.leader_among(&SERVERS).await;
            let others: Vec<u64> = SERVERS.into_iter().filter(|s| *s != leader).collect();
            for server in SERVERS {
                writers.wait_for_progress(server).await;
            }
            cluster.pull_cable(leader);
            let pulled = Instant::now();
            let refused = tokio::spawn(ask_locally(leader));
            for server in &others {
                writers.wait_for_progress(*server).await;
            }
            eprintln!("working again after {:?}", pulled.elapsed());
            assert_eq!(
                refused.await.unwrap(),
                503,
                "nobody has confirmed the answer"
            );
            cluster.plug_cable_in(leader);
        }
        let count = writers.finish().await;
        eprintln!("{count} changes");
    });
}

/// Asks a server for the list from its own machine, without using the cable.
async fn ask_locally(server: u64) -> u16 {
    let output = tokio::process::Command::new("nsenter")
        .arg(format!("--net=/run/netns/s{server}"))
        .args(["curl", "-s", "-o", "/dev/null", "-w", "%{http_code}"])
        .args(["--noproxy", "*", "-m", "30"])
        .arg(format!("http://{}/list", address(server)))
        .output()
        .await
        .unwrap();
    String::from_utf8(output.stdout).unwrap().parse().unwrap()
}

/// One direction of the leader's cable breaks: the others hear it, but it hears nothing.
#[test]
fn a_cable_works_in_one_direction_only() {
    run("a_cable_works_in_one_direction_only", async {
        let cluster = Cluster::new("delay 1ms").await;
        let writers = Writers::start();
        for (device, is_outside) in [("to the leader", true), ("from the leader", false)] {
            let leader = cluster.leader_among(&SERVERS).await;
            let others: Vec<u64> = SERVERS.into_iter().filter(|s| *s != leader).collect();
            let set = |quality: &str| {
                shell(&if is_outside {
                    format!("tc qdisc change dev cable{leader} root netem {quality}")
                } else {
                    format!(
                        "nsenter --net=/run/netns/s{leader} \
                         tc qdisc change dev eth0 root netem {quality}"
                    )
                });
            };
            set("loss 100%");
            let broken = Instant::now();
            for server in &others {
                writers.wait_for_progress(*server).await;
            }
            eprintln!("{device}: working again after {:?}", broken.elapsed());
            set("delay 1ms loss 0%");
            writers.wait_for_progress(leader).await;
        }
        let count = writers.finish().await;
        eprintln!("{count} changes");
    });
}

/// 20 Mbit/s, like a small office. The largest objects take several seconds to copy, and a server
/// that has missed a lot needs a minute to catch up. That must not be mistaken for a failure.
#[test]
fn large_objects_on_a_narrow_connection() {
    run("large_objects_on_a_narrow_connection", async {
        let mut cluster = Cluster::new("delay 5ms rate 20mbit").await;
        let leader = cluster.leader_among(&SERVERS).await;
        let absent = SERVERS.into_iter().find(|s| *s != leader).unwrap();
        cluster.kill(absent).await;
        let mut bodies = Vec::new();
        for number in 0..5_u64 {
            let mut random = <rand::rngs::StdRng as rand::SeedableRng>::seed_from_u64(number);
            let mut body = vec![0; 16 * 1024 * 1024];
            rand::Rng::fill_bytes(&mut random, &mut body);
            let url = format!("http://{}/large/{number}", address(leader));
            let began = Instant::now();
            let request = cluster.client.put(url).body(body.clone());
            let status = request.send().await.unwrap().status();
            eprintln!("object {number}: {status} after {:?}", began.elapsed());
            assert_eq!(status, StatusCode::CREATED);
            bodies.push(body);
        }
        cluster.start(absent);
        let began = Instant::now();
        for (number, body) in bodies.iter().enumerate() {
            cluster
                .wait_for(absent, &format!("/large/{number}"), body)
                .await;
            eprintln!("object {number} is there after {:?}", began.elapsed());
        }
    });
}

/// An object that takes so long to copy that the client gets no answer in time. The changes after
/// it have to wait, but not forever.
#[test]
fn a_large_object_on_a_very_slow_connection() {
    run("a_large_object_on_a_very_slow_connection", async {
        // With a short queue, like in most routers. Other messages still get through.
        let cluster = Cluster::new("delay 5ms rate 5mbit limit 100").await;
        let leader = cluster.leader_among(&SERVERS).await;
        let mut body = vec![0; 16 * 1024 * 1024];
        let mut random = <rand::rngs::StdRng as rand::SeedableRng>::seed_from_u64(1);
        rand::Rng::fill_bytes(&mut random, &mut body);
        // From the leader's own machine, so that the upload is fast.
        let file = cluster.directory.path().join("large");
        std::fs::write(&file, &body).unwrap();
        let began = Instant::now();
        let output = tokio::process::Command::new("nsenter")
            .arg(format!("--net=/run/netns/s{leader}"))
            .args(["curl", "-s", "-w", "%{http_code}", "--noproxy", "*", "-T"])
            .arg(file)
            .arg(format!("http://{}/large", address(leader)))
            .output()
            .await
            .unwrap();
        let answer = String::from_utf8_lossy(&output.stdout).replace('\n', " ");
        eprintln!("{answer} after {:?}", began.elapsed());
        let deadline = began + 3 * PATIENCE;
        loop {
            let url = format!("http://{}/small", address(leader));
            let request = cluster.client.put(url).body("hello");
            let status = request.send().await.map(|answer| answer.status());
            eprintln!("small: {status:?} after {:?}", began.elapsed());
            if status.is_ok_and(|status| status.is_success()) {
                break;
            }
            assert!(Instant::now() < deadline, "changes are blocked");
            sleep(Duration::from_secs(1)).await;
        }
    });
}
