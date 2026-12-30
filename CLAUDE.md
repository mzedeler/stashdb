# stashdb

An HTTP data store in Rust. `README.md` is the overview, `ARCHITECTURE.md` has the design and the
reasons behind it, and `BACKLOG.md` has features for later.

## Documentation and tests

The feature files in `tests/features` are the documentation as well as the tests. Follow
`DOCUMENTING.md` whenever you add or change behaviour or touch those files:

@DOCUMENTING.md

## Checks

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
STASHDB_SLOW=1 cargo test
```
