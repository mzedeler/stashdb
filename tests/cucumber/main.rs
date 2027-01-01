//! Runs `tests/features` against the real executable.
//!
//! Features tagged `@pending` describe behaviour that isn't implemented yet. They are
//! skipped unless `STASHDB_PENDING=1` is set. Scenarios tagged `@slow` take up to a minute
//! or need a lot of memory, and are skipped unless `STASHDB_SLOW=1` is set.

mod authority;
mod cluster;
mod command;
mod connection;
mod markdown;
mod parser;
mod server;
mod steps;
mod world;

use std::sync::atomic::{AtomicBool, Ordering};

use cucumber::{World as _, writer::Stats as _};
use world::World;

const FEATURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/features");

static PENDING_LEFT_OUT: AtomicBool = AtomicBool::new(false);
static SLOW_LEFT_OUT: AtomicBool = AtomicBool::new(false);

fn is_set(variable: &str) -> bool {
    std::env::var(variable).is_ok_and(|value| value == "1")
}

#[tokio::main]
async fn main() {
    let run_pending = is_set("STASHDB_PENDING");
    let run_slow = is_set("STASHDB_SLOW");

    let report = World::cucumber::<&str>()
        .with_parser(parser::MarkdownParser)
        .fail_on_skipped() // a step without a definition is a mistake, not a pass
        .max_concurrent_scenarios(16)
        .filter_run(FEATURES, move |feature, rule, scenario| {
            let has_tag = |name: &str| {
                feature
                    .tags
                    .iter()
                    .chain(rule.iter().flat_map(|rule| &rule.tags))
                    .chain(&scenario.tags)
                    .any(|tag| tag == name)
            };
            if has_tag("pending") && !run_pending {
                PENDING_LEFT_OUT.store(true, Ordering::Relaxed);
                return false;
            }
            if has_tag("slow") && !run_slow {
                SLOW_LEFT_OUT.store(true, Ordering::Relaxed);
                return false;
            }
            true
        })
        .await;

    if PENDING_LEFT_OUT.load(Ordering::Relaxed) {
        println!("Features tagged @pending were left out. Set STASHDB_PENDING=1 to run them.");
    }
    if SLOW_LEFT_OUT.load(Ordering::Relaxed) {
        println!("Scenarios tagged @slow were left out. Set STASHDB_SLOW=1 to run them.");
    }
    if report.execution_has_failed() {
        std::process::exit(1);
    }
}
