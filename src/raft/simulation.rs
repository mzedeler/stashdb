//! Clusters on a simulated network, where connections break and servers crash.
//!
//! Clients on every server add numbers to lists, always on the condition that the list hasn't
//! changed since they read it. So a list tells its whole history, and any mistake shows: a list
//! that isn't the continuation of what somebody has seen before means that a change was lost,
//! made twice, or read too late.
//!
//! The network, the clocks and the disks are simulated. A server that crashes also loses what its
//! disk had not written yet, as in a power failure. Threads are real, so a test that fails may not
//! fail the same way when it is repeated with the same seed.
//!
//! Servers that were away for so long that they need a snapshot aren't simulated. While a
//! snapshot is received, a thread waits for the network, and the simulation waits for the
//! thread. `tests/features/6_clusters/when_servers_fail.feature.md` has that case.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use axum::http::header::{IF_MATCH, IF_NONE_MATCH};
use bytes::Bytes;
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{RngExt, SeedableRng};
use tempfile::TempDir;
use tokio::time::sleep;
use turmoil::Sim;

use super::{Error, Node};
use crate::condition::Condition;
use crate::config::Cluster;
use crate::disk::simulation::Disk;
use crate::object::{Metadata, StoredHeaders};
use crate::store::{Command, Next, Outcome, Progress, State, Store};

const SERVERS: [u64; 3] = [1, 2, 3];
const LISTS: [&str; 3] = ["/a", "/b", "/c/d"];
const CLIENTS_PER_SERVER: usize = 4;

/// How much faster simulated time goes. Too fast, and disks seem so slow that servers take
/// each other for dead.
const SPEED: u32 = 10;
const TICK: Duration = Duration::from_millis(2);

/// Longer than it takes to notice a fault, elect a leader, and give up on old connections.
const RECOVERY: Duration = Duration::from_secs(60);

type List = Vec<u32>;

/// What all clients together know.
#[derive(Default)]
struct History {
    /// The longest version of each list that a client has seen. Whoever asks from now on must
    /// see at least this.
    known: HashMap<&'static str, List>,
    /// Numbers that can't be in a list, because the server said that nothing was changed.
    refused: BTreeSet<u32>,
    last_number: u32,
    /// Successful changes and reads by server.
    successes: BTreeMap<u64, usize>,
    /// How many clients of each server are changing something.
    busy: BTreeMap<u64, usize>,
    /// Who believes to lead.
    leading: BTreeSet<u64>,
    violations: Vec<String>,
    /// Tells the clients to stop.
    is_over: bool,
    /// The feeds of `/` and `/c/` on each server at the end.
    feeds: BTreeMap<u64, Vec<(u64, String, List)>>,
}

impl History {
    fn known(&self, path: &str) -> List {
        self.known.get(path).cloned().unwrap_or_default()
    }

    /// A client has seen a list. `before` is what was known when it asked.
    fn saw(&mut self, server: u64, path: &'static str, before: &List, seen: &List) {
        *self.successes.entry(server).or_default() += 1;
        let known = self.known.entry(path).or_default();
        if !seen.starts_with(before) {
            let problem = format!("server {server} has forgotten something: {before:?}, {seen:?}");
            self.violations.push(problem);
        } else if !seen.starts_with(known) && !known.starts_with(seen) {
            let problem = format!("server {server} disagrees: {known:?}, {seen:?}");
            self.violations.push(problem);
        } else if seen.len() > known.len() {
            *known = seen.clone();
        }
    }

    /// Whether all servers have the same, and it is what the clients know.
    fn is_settled(&self) -> bool {
        let feeds = SERVERS.map(|server| self.feeds.get(&server));
        let Some(feed) = feeds[0] else {
            return false;
        };
        self.busy.values().all(|count| *count == 0)
            && feeds.iter().all(|other| *other == Some(feed))
            && feed.len() == LISTS.len()
            && feed
                .iter()
                .all(|(_, path, list)| list.starts_with(&self.known(path)))
    }

    /// Looks for mistakes that don't depend on the order of events.
    fn check(&self) {
        assert!(self.violations.is_empty(), "{:#?}", self.violations);
        for (path, list) in &self.known {
            let numbers: BTreeSet<u32> = list.iter().copied().collect();
            assert_eq!(numbers.len(), list.len(), "{path} has duplicates: {list:?}");
            let wrong: Vec<_> = numbers.intersection(&self.refused).collect();
            assert!(wrong.is_empty(), "{path} has refused changes: {wrong:?}");
        }
    }
}

type Shared = Arc<Mutex<History>>;

fn name(server: u64) -> String {
    format!("server-{server}")
}

/// What runs on each server.
async fn serve(server: u64, data_dir: PathBuf, history: Shared) -> turmoil::Result {
    // After a crash, the threads of the old server may take a moment to let go of the files.
    let store = loop {
        match Store::open(&data_dir) {
            Ok(store) => break Arc::new(store),
            Err(_) => sleep(Duration::from_millis(100)).await,
        }
    };
    let cluster = Cluster {
        server,
        addresses: SERVERS.map(|n| (n, format!("{}:4000", name(n)))).into(),
        certificates: None,
    };
    let node = loop {
        match Node::start(&data_dir, Arc::clone(&store), Some(&cluster)).await {
            Ok(node) => break Arc::new(node),
            Err(error) => {
                tracing::info!("server {server} can't start yet: {error:#}");
                sleep(Duration::from_millis(100)).await;
            }
        }
    };
    history.lock().unwrap().busy.insert(server, 0);
    for number in 0..CLIENTS_PER_SERVER {
        let client = Client {
            server,
            node: Arc::clone(&node),
            store: Arc::clone(&store),
            history: Arc::clone(&history),
        };
        tokio::spawn(client.run(number));
    }
    loop {
        let is_leading = node.is_leading();
        let is_over = {
            let mut history = history.lock().unwrap();
            if is_leading {
                history.leading.insert(server);
            } else {
                history.leading.remove(&server);
            }
            history.is_over
        };
        if is_over && node.catch_up().await.is_ok() {
            let feed = feed(&store);
            history.lock().unwrap().feeds.insert(server, feed);
        }
        tokio::select! {
            failure = node.failure() => {
                let problem = format!("server {server} failed: {failure:#}");
                history.lock().unwrap().violations.push(problem);
                return Ok(());
            }
            () = sleep(Duration::from_millis(50)) => {}
        }
    }
}

fn feed(store: &Store) -> Vec<(u64, String, List)> {
    let mut feed = Vec::new();
    for collection in ["/", "/c/"] {
        let mut progress = Progress::default();
        while let Next::Change(change, next) =
            store.next_change(collection, progress, true).unwrap()
        {
            progress = next;
            match change.state {
                State::Object(_, body) => {
                    feed.push((next.read, change.path, decode(&body.unwrap())));
                }
                State::Collection => assert_eq!(change.path, "/c/"),
                State::Deleted => panic!("nobody deletes anything"),
            }
        }
    }
    feed
}

fn decode(body: &Bytes) -> List {
    postcard::from_bytes(body).unwrap()
}

struct Client {
    server: u64,
    node: Arc<Node>,
    store: Arc<Store>,
    history: Shared,
}

impl Client {
    fn history(&self) -> MutexGuard<'_, History> {
        self.history.lock().unwrap()
    }

    async fn run(self, number: usize) {
        for round in number.. {
            let path = LISTS[round % LISTS.len()];
            if self.history().is_over {
                return;
            }
            if let Some((list, etag)) = self.read(path).await
                && round % 2 == 0
            {
                *self.history().busy.entry(self.server).or_default() += 1;
                self.extend(path, list, etag).await;
                *self.history().busy.entry(self.server).or_default() -= 1;
            }
            sleep(Duration::from_millis(20)).await;
        }
    }

    async fn read(&self, path: &'static str) -> Option<(List, Option<String>)> {
        let before = self.history().known(path);
        self.node.catch_up().await.ok()?;
        let (list, etag) = match self.store.get(path, |_| true).unwrap() {
            Some((metadata, body)) => (decode(&body.unwrap()), Some(metadata.etag)),
            None => (List::new(), None),
        };
        self.history().saw(self.server, path, &before, &list);
        Some((list, etag))
    }

    /// Adds a number to a list if it is still the same.
    async fn extend(&self, path: &'static str, mut list: List, etag: Option<String>) {
        let (number, before) = {
            let mut history = self.history();
            history.last_number += 1;
            (history.last_number, history.known(path))
        };
        list.push(number);
        let mut headers = HeaderMap::new();
        match etag {
            Some(etag) => headers.insert(IF_MATCH, etag.parse().unwrap()),
            None => headers.insert(IF_NONE_MATCH, "*".parse().unwrap()),
        };
        let body = Bytes::from(postcard::to_stdvec(&list).unwrap());
        let now = std::time::SystemTime::now();
        let command = Command::Put {
            path: path.to_owned(),
            metadata: Metadata::new(StoredHeaders::default(), &body, now),
            body,
            condition: Condition::from_headers(&headers).unwrap(),
            idempotency_key: None,
        };
        match self.node.submit(command).await {
            Ok(Outcome::Created { .. } | Outcome::Replaced { .. }) => {
                self.history().saw(self.server, path, &before, &list);
            }
            Ok(_) | Err(Error::NoLeader) => {
                self.history().refused.insert(number);
            }
            Err(Error::Unknown) => {}
        }
    }
}

struct Simulation {
    sim: Sim<'static>,
    history: Shared,
    /// Two for each server.
    disks: Vec<(u64, Arc<Disk>)>,
    random: StdRng,
    began: Instant,
    _directory: TempDir,
}

impl Simulation {
    fn new(seed: u64) -> Self {
        // Shown with `RUST_LOG=info` when a test fails, or with `--nocapture`.
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
        let directory = tempfile::tempdir().unwrap();
        let history = Shared::default();
        let mut sim = turmoil::Builder::new()
            .rng_seed(seed)
            .tick_duration(TICK)
            .simulation_duration(Duration::from_secs(24 * 60 * 60))
            .min_message_latency(Duration::from_millis(1))
            .max_message_latency(Duration::from_millis(20))
            .tcp_capacity(1 << 16)
            .build();
        let mut disks = Vec::new();
        for server in SERVERS {
            let data_dir = directory.path().join(server.to_string());
            std::fs::create_dir(&data_dir).unwrap();
            for file in ["stashdb.redb", "log.redb"] {
                disks.push((server, Disk::new(data_dir.join(file))));
            }
            let history = Arc::clone(&history);
            sim.host(name(server), move || {
                serve(server, data_dir.clone(), Arc::clone(&history))
            });
        }
        let mut simulation = Self {
            sim,
            history,
            disks,
            random: StdRng::seed_from_u64(seed),
            began: Instant::now(),
            _directory: directory,
        };
        // Before that, the cluster may not have been formed everywhere.
        simulation.wait_for_answers_from(&SERVERS);
        simulation
    }

    fn history(&self) -> MutexGuard<'_, History> {
        self.history.lock().unwrap()
    }

    fn step(&mut self) {
        self.sim.step().unwrap();
        let ahead = (self.sim.elapsed() / SPEED).saturating_sub(self.began.elapsed());
        if ahead > Duration::from_millis(1) {
            std::thread::sleep(ahead);
        }
    }

    fn run(&mut self, time: Duration) {
        let end = self.sim.elapsed() + time;
        while self.sim.elapsed() < end {
            self.step();
        }
    }

    fn run_until(&mut self, what: &str, is_true: impl Fn(&History) -> bool) {
        let end = self.sim.elapsed() + RECOVERY;
        while !is_true(&self.history()) {
            assert!(self.sim.elapsed() < end, "{what} took too long");
            self.step();
        }
    }

    /// Waits until exactly one of these servers leads, and returns it.
    fn wait_for_leader_among(&mut self, servers: &[u64]) -> u64 {
        let leaders = |history: &History| -> Vec<u64> {
            let leading = history.leading.iter().copied();
            leading.filter(|server| servers.contains(server)).collect()
        };
        self.run_until("an election", |history| leaders(history).len() == 1);
        leaders(&self.history())[0]
    }

    fn successes(&self, server: u64) -> usize {
        *self.history().successes.get(&server).unwrap_or(&0)
    }

    /// Waits until clients of these servers get answers.
    fn wait_for_answers_from(&mut self, servers: &[u64]) {
        let before: Vec<usize> = servers.iter().map(|s| self.successes(*s)).collect();
        self.run_until("getting answers", |history| {
            servers.iter().zip(&before).all(|(server, before)| {
                history.successes.get(server).copied().unwrap_or_default() >= before + 10
            })
        });
    }

    /// Stops a server and its disks in the middle of whatever they are doing.
    fn crash(&mut self, server: u64) {
        for (owner, disk) in &self.disks {
            if *owner == server {
                disk.lose_power(&mut self.random);
            }
        }
        self.sim.crash(name(server));
        self.history().leading.remove(&server);
    }

    fn repair(&mut self) {
        for (one, other) in [(1, 2), (1, 3), (2, 3)] {
            self.sim.release(name(one), name(other));
            self.sim.repair(name(one), name(other));
        }
    }

    /// Repairs everything, and checks that all servers agree and nothing went wrong.
    fn finish(mut self) {
        self.repair();
        self.wait_for_answers_from(&SERVERS);
        self.history().is_over = true;
        // The last changes may still be on their way. If one is lost, this never becomes true.
        self.run_until(
            "agreeing on everything that clients know",
            History::is_settled,
        );
        self.history().check();
    }
}

fn others(server: u64) -> Vec<u64> {
    SERVERS.into_iter().filter(|n| *n != server).collect()
}

#[test]
fn a_leader_without_contact_gives_no_answers() {
    let mut simulation = Simulation::new(1);
    let old = simulation.wait_for_leader_among(&SERVERS);
    let rest = others(old);
    for other in &rest {
        simulation.sim.partition(name(old), name(*other));
    }
    simulation.wait_for_leader_among(&rest);
    let before = simulation.successes(old);
    simulation.wait_for_answers_from(&rest);
    assert_eq!(simulation.successes(old), before);
    simulation.finish();
}

/// Messages get lost in one direction only. The others can't hear one of the servers.
#[test]
fn a_server_that_nobody_hears_doesnt_disturb_the_others() {
    for is_leader in [true, false] {
        let mut simulation = Simulation::new(2);
        let leader = simulation.wait_for_leader_among(&SERVERS);
        let mute = if is_leader { leader } else { others(leader)[0] };
        let rest = others(mute);
        for other in &rest {
            simulation.sim.partition_oneway(name(mute), name(*other));
        }
        let new = simulation.wait_for_leader_among(&rest);
        assert_eq!(new == leader, !is_leader);
        simulation.wait_for_answers_from(&rest);
        simulation.finish();
    }
}

/// Two servers have no contact with each other, but both have contact with the third.
#[test]
fn a_broken_link_between_two_servers_stops_nobody_for_long() {
    let mut simulation = Simulation::new(3);
    let leader = simulation.wait_for_leader_among(&SERVERS);
    let [one, other] = others(leader)[..] else {
        unreachable!()
    };
    simulation.sim.partition(name(leader), name(one));
    simulation.wait_for_answers_from(&[other]);
    simulation.run(Duration::from_secs(20));
    simulation.wait_for_answers_from(&[other]);
    simulation.finish();
}

/// Then only what is on the disks counts.
#[test]
fn nothing_is_lost_when_all_servers_lose_power() {
    let mut simulation = Simulation::new(4);
    for _ in 0..15 {
        for server in SERVERS {
            simulation.crash(server);
        }
        for server in SERVERS {
            simulation.sim.bounce(name(server));
        }
        simulation.wait_for_answers_from(&SERVERS);
    }
    simulation.finish();
}

/// One thing after the other goes wrong, with and without time to recover.
#[test]
fn nothing_is_lost_whatever_happens() {
    let seeds = if std::env::var_os("STASHDB_SLOW").is_some() {
        6
    } else {
        2
    };
    std::thread::scope(|scope| {
        for seed in 0..seeds {
            let test = std::thread::Builder::new().name(format!("seed {seed}"));
            test.spawn_scoped(scope, move || random_faults(seed))
                .unwrap();
        }
    });
}

fn random_faults(seed: u64) {
    let mut random = StdRng::seed_from_u64(seed);
    let mut simulation = Simulation::new(seed);
    for _ in 0..25 {
        let leader = simulation.history().leading.first().copied();
        let victim = match leader {
            Some(leader) if random.random_bool(0.5) => leader,
            _ => *SERVERS.choose(&mut random).unwrap(),
        };
        let rest = others(victim);
        let other = *rest.choose(&mut random).unwrap();
        let sim = &mut simulation.sim;
        match random.random_range(0..8) {
            0 => rest
                .iter()
                .for_each(|n| sim.partition(name(victim), name(*n))),
            1 => rest
                .iter()
                .for_each(|n| sim.partition_oneway(name(victim), name(*n))),
            2 => rest
                .iter()
                .for_each(|n| sim.partition_oneway(name(*n), name(victim))),
            3 => sim.partition(name(victim), name(other)),
            // Nothing arrives for a while, and then everything at once.
            4 => rest.iter().for_each(|n| sim.hold(name(victim), name(*n))),
            5 => {
                simulation.crash(victim);
                simulation.run(Duration::from_millis(random.random_range(0..5000)));
                simulation.sim.bounce(name(victim));
            }
            // Together with the faults before, there may be no majority.
            _ => simulation.repair(),
        }
        simulation.run(Duration::from_millis(random.random_range(100..8000)));
    }
    simulation.finish();
}
