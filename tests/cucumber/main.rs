//! Runs `tests/features` against the real executable.
//!
//! Features tagged `@pending` describe behaviour that isn't implemented yet. They are
//! skipped unless `STASHDB_PENDING=1` is set.

mod server;
mod steps;
mod world;

use cucumber::{World as _, writer::Stats as _};
use world::World;

const FEATURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/features");

#[tokio::main]
async fn main() {
    let run_pending = std::env::var("STASHDB_PENDING").is_ok_and(|value| value == "1");

    let report = World::cucumber()
        .fail_on_skipped() // a step without a definition is a mistake, not a pass
        .max_concurrent_scenarios(16)
        .filter_run(FEATURES, move |feature, rule, scenario| {
            let pending = feature
                .tags
                .iter()
                .chain(rule.iter().flat_map(|rule| &rule.tags))
                .chain(&scenario.tags)
                .any(|tag| tag == "pending");
            run_pending || !pending
        })
        .await;

    if !run_pending {
        println!("Features tagged @pending were left out. Set STASHDB_PENDING=1 to run them.");
    }
    if report.execution_has_failed() {
        std::process::exit(1);
    }
}
