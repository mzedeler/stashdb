//! How long the most common operations take, with one server and with three, and how long the same
//! takes with rqlite. See `benches/README.md`.

mod rqlite;
mod servers;

// It is for the scenarios, which need more of it.
#[allow(dead_code)]
#[path = "../../tests/cucumber/server.rs"]
mod server;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use criterion::{
    BenchmarkId, Criterion, SamplingMode, Throughput, criterion_group, criterion_main,
};
use reqwest::{Method, StatusCode};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::sleep;

use crate::rqlite::{Level, ONE_CHANGED, RESULT, ROWS, Rqlite, first_row, new_id, text};
use crate::servers::{Servers, Through, document, finish};

const ONE: (usize, &str) = (1, "1-server");
const CLUSTER: (usize, &str) = (3, "3-servers");

/// A usual size for JSON documents.
const SMALL: usize = 600;
const LARGE: usize = 1024 * 1024;

/// How many objects there are, unless the benchmark is about their number.
const OBJECTS: usize = 1000;
const LARGE_OBJECTS: usize = 10;
const CLIENTS: usize = 16;

struct Benchmark {
    operation: &'static str,
    variant: String,
    /// What is measured in a cluster only, there is no other server to send it through otherwise.
    through: Through,
    throughput: Throughput,
    /// Criterion needs at least ten.
    samples: usize,
}

impl Benchmark {
    fn new(operation: &'static str, variant: &str) -> Self {
        Self {
            operation,
            variant: variant.to_owned(),
            through: Through::Leader,
            throughput: Throughput::Elements(1),
            samples: 20,
        }
    }

    fn through(self, through: Through) -> Self {
        Self { through, ..self }
    }

    fn throughput(self, throughput: Throughput) -> Self {
        Self { throughput, ..self }
    }

    fn samples(self, samples: usize) -> Self {
        Self { samples, ..self }
    }

    /// Measures the operation with each number of servers. Every time, the servers are new and get
    /// prepared first. `run` does the operation a number of times, and returns how long that took,
    /// without what it had to do in between.
    fn measure<State>(
        &self,
        criterion: &mut Criterion,
        prepare: impl AsyncFn(&Arc<Servers>) -> State,
        run: impl AsyncFn(&Arc<Servers>, &State, u64) -> Duration,
    ) {
        self.measure_system(criterion, "", Servers::start, Servers::stop, prepare, run);
    }

    /// Measures the same operation with rqlite, if it is there.
    fn measure_rqlite<State>(
        &self,
        criterion: &mut Criterion,
        prepare: impl AsyncFn(&Arc<Rqlite>) -> State,
        run: impl AsyncFn(&Arc<Rqlite>, &State, u64) -> Duration,
    ) {
        self.measure_rqlite_as(criterion, "-rqlite", prepare, run);
    }

    fn measure_rqlite_as<State>(
        &self,
        criterion: &mut Criterion,
        system: &str,
        prepare: impl AsyncFn(&Arc<Rqlite>) -> State,
        run: impl AsyncFn(&Arc<Rqlite>, &State, u64) -> Duration,
    ) {
        if rqlite::EXECUTABLE.is_some() {
            self.measure_system(criterion, system, Rqlite::start, Rqlite::stop, prepare, run);
        }
    }

    fn measure_system<System, State>(
        &self,
        criterion: &mut Criterion,
        system: &str,
        start: impl AsyncFn(usize) -> Arc<System>,
        stop: impl AsyncFn(Arc<System>),
        prepare: impl AsyncFn(&Arc<System>) -> State,
        run: impl AsyncFn(&Arc<System>, &State, u64) -> Duration,
    ) {
        let runtime = Runtime::new().unwrap();
        let mut group = criterion.benchmark_group(self.operation);
        group.sampling_mode(SamplingMode::Flat);
        group.sample_size(self.samples);
        group.throughput(self.throughput.clone());
        let sizes: &[_] = match self.through {
            Through::Leader => &[ONE, CLUSTER],
            Through::Follower => &[CLUSTER],
        };
        for (count, name) in sizes {
            // Only if this benchmark was asked for.
            let mut prepared = None;
            let id = BenchmarkId::new(&self.variant, format!("{name}{system}"));
            group.bench_function(id, |bencher| {
                let (servers, state) = prepared.get_or_insert_with(|| {
                    runtime.block_on(async {
                        let servers = start(*count).await;
                        let state = prepare(&servers).await;
                        (servers, state)
                    })
                });
                bencher.iter_custom(|times| runtime.block_on(run(servers, state, times)));
            });
            if let Some((servers, _)) = prepared {
                runtime.block_on(stop(servers));
            }
        }
        group.finish();
    }
}

/// Times an operation that is done again and again.
async fn repeat(times: u64, operation: impl AsyncFn(usize)) -> Duration {
    let start = Instant::now();
    for number in 0..times as usize {
        operation(number).await;
    }
    start.elapsed()
}

/// The same, but shared by many clients that work at the same time.
async fn repeat_together<Operation>(times: u64, operation: impl Fn(usize) -> Operation) -> Duration
where
    Operation: Future<Output = ()> + Send + 'static,
{
    let mut waiting = (0..times as usize).map(operation);
    let mut running = JoinSet::new();
    let start = Instant::now();
    for operation in waiting.by_ref().take(CLIENTS) {
        running.spawn(operation);
    }
    while let Some(result) = running.join_next().await {
        result.unwrap();
        if let Some(operation) = waiting.next() {
            running.spawn(operation);
        }
    }
    start.elapsed()
}

async fn nothing<System>(_: &Arc<System>) {}

async fn small_objects(servers: &Arc<Servers>) -> Vec<String> {
    servers.fill("/c/", OBJECTS, SMALL).await
}

async fn large_objects(servers: &Arc<Servers>) -> Vec<String> {
    servers.fill("/c/", LARGE_OBJECTS, LARGE).await
}

async fn small_rows(rqlite: &Arc<Rqlite>) -> Vec<String> {
    rqlite.fill(OBJECTS, SMALL).await
}

async fn large_rows(rqlite: &Arc<Rqlite>) -> Vec<String> {
    rqlite.fill(LARGE_OBJECTS, LARGE).await
}

fn put(criterion: &mut Criterion) {
    for (variant, through) in [
        ("new", Through::Leader),
        ("new-through-follower", Through::Follower),
    ] {
        let benchmark = Benchmark::new("put", variant).through(through);
        benchmark.measure(criterion, nothing, async |servers, (), times| {
            let body = document(SMALL);
            repeat(times, async |_| {
                let path = servers.new_path("/c/");
                let request = servers.put_new(through, &path, body.clone());
                finish(request, StatusCode::CREATED).await;
            })
            .await
        });
        benchmark.measure_rqlite(criterion, nothing, async |rqlite, (), times| {
            let body = document(SMALL);
            repeat(times, async |_| {
                let request = rqlite.insert(through, &new_id(), text(&body));
                rqlite::finish(request, ONE_CHANGED).await;
            })
            .await
        });
    }
    let benchmark = Benchmark::new("put", "new-16-clients");
    benchmark.measure(criterion, nothing, async |servers, (), times| {
        let body = document(SMALL);
        repeat_together(times, |_| {
            let path = servers.new_path("/c/");
            let request = servers.put_new(Through::Leader, &path, body.clone());
            async move {
                finish(request, StatusCode::CREATED).await;
            }
        })
        .await
    });
    benchmark.measure_rqlite(criterion, nothing, async |rqlite, (), times| {
        let body = document(SMALL);
        repeat_together(times, |_| {
            let request = rqlite.insert(Through::Leader, &new_id(), text(&body));
            async move {
                rqlite::finish(request, ONE_CHANGED).await;
            }
        })
        .await
    });
    let benchmark = Benchmark::new("put", "refused");
    benchmark.measure(criterion, small_objects, async |servers, paths, times| {
        let body = document(SMALL);
        repeat(times, async |number| {
            let path = &paths[number % paths.len()];
            let request = servers.put_new(Through::Leader, path, body.clone());
            finish(request, StatusCode::PRECONDITION_FAILED).await;
        })
        .await
    });
    benchmark.measure_rqlite(criterion, small_rows, async |rqlite, ids, times| {
        let body = document(SMALL);
        repeat(times, async |number| {
            let id = &ids[number % ids.len()];
            let request = rqlite.insert(Through::Leader, id, text(&body));
            let answer = rqlite::finish(request, RESULT).await;
            let is_new = answer.beginning.contains(ONE_CHANGED);
            assert!(!is_new, "the row didn't exist");
        })
        .await
    });
    let replace = async |servers: &Arc<Servers>, paths: &Vec<String>, size, times| {
        // Different each time, like real changes.
        let bodies = [document(size), document(size)];
        repeat(times, async |number| {
            let path = &paths[number % paths.len()];
            let body = bodies[number / paths.len() % 2].clone();
            finish(servers.put(path, body), StatusCode::NO_CONTENT).await;
        })
        .await
    };
    let replace_rows = async |rqlite: &Arc<Rqlite>, ids: &Vec<String>, size, times| {
        let bodies = [document(size), document(size)];
        repeat(times, async |number| {
            let id = &ids[number % ids.len()];
            let body = &bodies[number / ids.len() % 2];
            rqlite::finish(rqlite.replace(id, text(body)), ONE_CHANGED).await;
        })
        .await
    };
    let benchmark = Benchmark::new("put", "existing");
    benchmark.measure(criterion, small_objects, async |servers, paths, times| {
        replace(servers, paths, SMALL, times).await
    });
    benchmark.measure_rqlite(criterion, small_rows, async |rqlite, ids, times| {
        replace_rows(rqlite, ids, SMALL, times).await
    });
    // Not new ones, because they would need too much space.
    let benchmark =
        Benchmark::new("put", "existing-1MiB").throughput(Throughput::Bytes(LARGE as u64));
    benchmark.measure(criterion, large_objects, async |servers, paths, times| {
        replace(servers, paths, LARGE, times).await
    });
    benchmark.measure_rqlite(criterion, large_rows, async |rqlite, ids, times| {
        replace_rows(rqlite, ids, LARGE, times).await
    });
}

fn post(criterion: &mut Criterion) {
    Benchmark::new("post", "new").measure(criterion, nothing, async |servers, (), times| {
        let body = document(SMALL);
        repeat(times, async |_| {
            let request = servers.request(Method::POST, "/c/").body(body.clone());
            finish(request, StatusCode::CREATED).await;
        })
        .await
    });
}

fn delete(criterion: &mut Criterion) {
    let benchmark = Benchmark::new("delete", "existing");
    benchmark.measure(
        criterion,
        // So that the collection never becomes empty, which would be more work.
        small_objects,
        async |servers, _, times| {
            let paths = servers.fill("/c/", times as usize, SMALL).await;
            repeat(times, async |number| {
                let request = servers.request(Method::DELETE, &paths[number]);
                finish(request, StatusCode::NO_CONTENT).await;
            })
            .await
        },
    );
    benchmark.measure_rqlite(criterion, small_rows, async |rqlite, _, times| {
        let ids = rqlite.fill(times as usize, SMALL).await;
        repeat(times, async |number| {
            rqlite::finish(rqlite.delete(&ids[number]), ONE_CHANGED).await;
        })
        .await
    });
}

fn get(criterion: &mut Criterion) {
    let read = async |servers: &Arc<Servers>, paths: &Vec<String>, times| {
        repeat(times, async |number| {
            let request = servers.request(Method::GET, &paths[number % paths.len()]);
            finish(request, StatusCode::OK).await;
        })
        .await
    };
    let read_rows = async |rqlite: &Arc<Rqlite>, ids: &Vec<String>, times| {
        repeat(times, async |number| {
            rqlite::finish(rqlite.get(&ids[number % ids.len()]), ROWS).await;
        })
        .await
    };
    let benchmark = Benchmark::new("get", "existing");
    benchmark.measure(criterion, small_objects, read);
    benchmark.measure_rqlite(criterion, small_rows, read_rows);
    let benchmark =
        Benchmark::new("get", "existing-1MiB").throughput(Throughput::Bytes(LARGE as u64));
    benchmark.measure(criterion, large_objects, read);
    benchmark.measure_rqlite(criterion, large_rows, read_rows);
    let benchmark = Benchmark::new("get", "existing-16-clients");
    benchmark.measure(criterion, small_objects, async |servers, paths, times| {
        repeat_together(times, |number| {
            let request = servers.request(Method::GET, &paths[number % paths.len()]);
            async move {
                finish(request, StatusCode::OK).await;
            }
        })
        .await
    });
    benchmark.measure_rqlite(criterion, small_rows, async |rqlite, ids, times| {
        repeat_together(times, |number| {
            let request = rqlite.get(&ids[number % ids.len()]);
            async move {
                rqlite::finish(request, ROWS).await;
            }
        })
        .await
    });
    Benchmark::new("get", "not-modified").measure(
        criterion,
        async |servers| {
            let path = servers.fill("/c/", 1, SMALL).await.remove(0);
            let response = finish(servers.request(Method::GET, &path), StatusCode::OK).await;
            (path, response.headers()["ETag"].clone())
        },
        async |servers, (path, etag), times| {
            repeat(times, async |_| {
                let request = servers.request(Method::GET, path);
                let request = request.header("If-None-Match", etag);
                finish(request, StatusCode::NOT_MODIFIED).await;
            })
            .await
        },
    );
}

/// The target of the `next` link of a feed.
fn next(response: &reqwest::Response) -> String {
    let links = response.headers().get_all("Link").iter();
    let mut links = links.map(|link| link.to_str().unwrap());
    let link = links.find(|link| link.ends_with("rel=next"));
    let (target, _) = link.expect("no next link").split_once('>').unwrap();
    target.trim_start_matches('<').to_owned()
}

/// Reads a feed from the beginning to the end. Returns the link to what comes after it.
async fn traverse(servers: &Servers, method: Method, collection: &str, objects: usize) -> String {
    let mut url = collection.to_owned();
    for _ in 0..objects {
        let request = servers.request(method.clone(), &url);
        url = next(&finish(request, StatusCode::OK).await);
    }
    let request = servers.request(method, &url);
    next(&finish(request, StatusCode::NO_CONTENT).await)
}

/// Reads a feed in streams, and puts the objects in the order of their revisions. Returns their
/// number.
async fn read_streams(servers: &Arc<Servers>, collection: &str, count: usize) -> usize {
    let request = servers.request(Method::GET, &format!("{collection}?streams={count}"));
    let response = finish(request, StatusCode::OK).await;
    let links = response.headers()["Link"].to_str().unwrap().split(", ");
    let links = links.filter(|link| link.contains("rel=first"));
    let mut streams: Vec<_> = links
        .map(|link| {
            let (url, _) = link.split_once('>').unwrap();
            let mut url = url.trim_start_matches('<').to_owned();
            // How many objects of a stream can wait for those of the others.
            let (sender, receiver) = mpsc::channel(16);
            let servers = Arc::clone(servers);
            tokio::spawn(async move {
                loop {
                    let response = servers.request(Method::GET, &url).send().await.unwrap();
                    if response.status() == StatusCode::NO_CONTENT {
                        return;
                    }
                    assert_eq!(response.status(), StatusCode::OK);
                    url = next(&response);
                    let revision = response.headers()["Revision"].to_str().unwrap();
                    let revision: u64 = revision.parse().unwrap();
                    let body = response.bytes().await.unwrap();
                    sender.send((revision, body)).await.unwrap();
                }
            });
            receiver
        })
        .collect();
    // The next object of each stream, by revision.
    let mut offers = BTreeMap::new();
    let mut taken: Vec<_> = (0..streams.len()).collect();
    let mut objects = 0;
    loop {
        for number in taken.drain(..) {
            if let Some((revision, body)) = streams[number].recv().await {
                offers.insert(revision, (number, body));
            }
        }
        let Some((_, (number, _))) = offers.pop_first() else {
            return objects;
        };
        objects += 1;
        taken.push(number);
    }
}

fn feed(criterion: &mut Criterion) {
    let count = std::env::var("STASHDB_BENCH_OBJECTS");
    let count = count.map_or(10_000, |count| count.parse().expect("not a number"));
    // HEAD is for clients that only want to know what there is.
    for (variant, method, count) in [
        (format!("all-{count}"), Method::GET, count),
        ("all-1000-with-head".to_owned(), Method::HEAD, 1000),
    ] {
        let benchmark = Benchmark::new("feed", &variant)
            .throughput(Throughput::Elements(count as u64))
            .samples(10);
        benchmark.measure(
            criterion,
            async |servers| {
                servers.fill("/c/", count, SMALL).await;
            },
            async |servers, (), times| {
                repeat(times, async |_| {
                    traverse(servers, method.clone(), "/c/", count).await;
                })
                .await
            },
        );
        if method == Method::GET {
            benchmark.measure_rqlite(
                criterion,
                async |rqlite| {
                    rqlite.fill(count, SMALL).await;
                },
                async |rqlite, (), times| {
                    repeat(times, async |_| {
                        let request = rqlite.after(Through::Leader, Level::Linearizable, 0);
                        let answer = rqlite::finish(request, &first_row(1)).await;
                        assert!(answer.size > count * SMALL, "there are rows missing");
                    })
                    .await
                },
            );
        }
    }

    let variant = format!("all-{count}-in-16-streams");
    Benchmark::new("feed", &variant)
        .throughput(Throughput::Elements(count as u64))
        .samples(10)
        .measure(
            criterion,
            async |servers| {
                servers.fill("/c/", count, SMALL).await;
            },
            async |servers, (), times| {
                repeat(times, async |_| {
                    assert_eq!(read_streams(servers, "/c/", CLIENTS).await, count);
                })
                .await
            },
        );

    // Each round continues where the one before has ended.
    let begin = async |servers: &Arc<Servers>| {
        servers.fill("/c/", OBJECTS, SMALL).await;
        RefCell::new(traverse(servers, Method::GET, "/c/", OBJECTS).await)
    };
    let begin_rows = async |rqlite: &Arc<Rqlite>| {
        rqlite.fill(OBJECTS, SMALL).await;
        Cell::new(OBJECTS)
    };
    for (variant, through) in [
        ("one-new", Through::Leader),
        ("one-new-through-follower", Through::Follower),
    ] {
        let benchmark = Benchmark::new("feed", variant).through(through);
        benchmark.measure(criterion, begin, async |servers, position, times| {
            let mut url = position.take();
            let mut total = Duration::ZERO;
            for _ in 0..times {
                servers.fill("/c/", 1, SMALL).await;
                let start = Instant::now();
                let request = servers.request_through(through, Method::GET, &url);
                let response = finish(request, StatusCode::OK).await;
                total += start.elapsed();
                url = next(&response);
            }
            position.replace(url);
            total
        });
        for (system, level) in [
            ("-rqlite", Level::Linearizable),
            ("-rqlite-strong", Level::Strong),
        ] {
            benchmark.measure_rqlite_as(
                criterion,
                system,
                begin_rows,
                async |rqlite, last, times| {
                    let mut total = Duration::ZERO;
                    for _ in 0..times {
                        rqlite.fill(1, SMALL).await;
                        let position = last.get();
                        last.set(position + 1);
                        let start = Instant::now();
                        let request = rqlite.after(through, level, position);
                        rqlite::finish(request, &first_row(position + 1)).await;
                        total += start.elapsed();
                    }
                    total
                },
            );
        }
    }
    // Many readers want the same change.
    let benchmark = Benchmark::new("feed", "one-new-16-clients");
    benchmark.measure(criterion, begin, async |servers, position, times| {
        let url = position.take();
        servers.fill("/c/", 1, SMALL).await;
        let elapsed = repeat_together(times, |_| {
            let request = servers.request(Method::GET, &url);
            async move {
                finish(request, StatusCode::OK).await;
            }
        })
        .await;
        let request = servers.request(Method::GET, &url);
        position.replace(next(&finish(request, StatusCode::OK).await));
        elapsed
    });
    benchmark.measure_rqlite(criterion, begin_rows, async |rqlite, last, times| {
        rqlite.fill(1, SMALL).await;
        let position = last.get();
        last.set(position + 1);
        repeat_together(times, |_| {
            let request = rqlite.after(Through::Leader, Level::Linearizable, position);
            async move {
                rqlite::finish(request, &first_row(position + 1)).await;
            }
        })
        .await
    });
    // From the beginning of a PUT until a reader that was waiting has the object.
    Benchmark::new("feed", "long-poll").measure(
        criterion,
        begin,
        async |servers, position, times| {
            let body = document(SMALL);
            let mut url = position.take();
            let mut total = Duration::ZERO;
            for _ in 0..times {
                let request = servers.request(Method::GET, &url);
                let request = request.header("Long-Poll", "true");
                let reader = tokio::spawn(finish(request, StatusCode::OK));
                // The request has to arrive first.
                sleep(Duration::from_millis(5)).await;
                assert!(!reader.is_finished(), "the reader didn't wait");
                let request = servers.put(&servers.new_path("/c/"), body.clone());
                let start = Instant::now();
                let read = async {
                    let response = reader.await.unwrap();
                    (start.elapsed(), next(&response))
                };
                let (_, (elapsed, following)) =
                    tokio::join!(finish(request, StatusCode::CREATED), read);
                total += elapsed;
                url = following;
            }
            position.replace(url);
            total
        },
    );
}

/// One of ten operations is a write.
fn mixed(criterion: &mut Criterion) {
    let benchmark = Benchmark::new("mixed", "16-clients");
    benchmark.measure(criterion, small_objects, async |servers, paths, times| {
        let body = document(SMALL);
        repeat_together(times, |number| {
            let (request, expected) = if number % 10 == 0 {
                let path = servers.new_path("/c/");
                let request = servers.put_new(Through::Leader, &path, body.clone());
                (request, StatusCode::CREATED)
            } else {
                let path = &paths[number % paths.len()];
                (servers.request(Method::GET, path), StatusCode::OK)
            };
            async move {
                finish(request, expected).await;
            }
        })
        .await
    });
    benchmark.measure_rqlite(criterion, small_rows, async |rqlite, ids, times| {
        let body = document(SMALL);
        repeat_together(times, |number| {
            let (request, expected) = if number % 10 == 0 {
                let request = rqlite.insert(Through::Leader, &new_id(), text(&body));
                (request, ONE_CHANGED)
            } else {
                (rqlite.get(&ids[number % ids.len()]), ROWS)
            };
            async move {
                rqlite::finish(request, expected).await;
            }
        })
        .await
    });
}

criterion_group! {
    name = operations;
    // Enough to notice a difference of some percent, in a few minutes for everything.
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3));
    targets = put, post, delete, get, feed, mixed
}
criterion_main!(operations);
