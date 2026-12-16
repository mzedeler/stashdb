# stashdb documentation

These files describe what stashdb does. They are also its tests: every scenario is run against
the real server, so what they say is true.

**New here? Read [First steps](1_getting_started/first_steps.feature).** After that, read the
chapters in order, or pick what you need.

## 1. Getting started

- [First steps](1_getting_started/first_steps.feature): a tour of the most important features
- [Running the server](1_getting_started/running_the_server.feature): settings, starting and
  stopping

## 2. Objects

- [Storing objects](2_objects/storing.feature): `PUT` and `DELETE`, and what is stored
- [Reading objects](2_objects/reading.feature): `GET` and `HEAD`
- [Paths](2_objects/paths.feature): percent-encoding and slashes
- [Uploads](2_objects/uploads.feature): broken connections, and many uploads at once
- [The size limit](2_objects/size_limit.feature)

## 3. Conditional requests

- [ETags](3_conditional_requests/etags.feature): what identifies a version
- [Conditional reads](3_conditional_requests/conditional_reads.feature): avoiding needless
  downloads
- [Conditional writes](3_conditional_requests/conditional_writes.feature): not overwriting each
  other's changes

## 4. Collections

- [What a collection contains](4_collections/contents.feature)
- [The change feed](4_collections/change_feed.feature): copying a collection and following it
- [Deletions](4_collections/deletions.feature): tombstones
- [Long polling](4_collections/long_polling.feature): waiting for the next change
- [Listing a collection](4_collections/listing.feature): an overview as JSON
- [Adding objects to a collection](4_collections/adding_objects.feature): `POST`

## 5. Operations

- [Durability](5_operations/durability.feature): what a restart or a crash can do
- [Protecting the data directory](5_operations/protecting_the_data.feature): what is in it, and
  when the server refuses to start

## For developers

| What                                           | Where                        |
|------------------------------------------------|------------------------------|
| The meaning of each step in the scenarios      | `tests/cucumber/steps.rs`    |
| The state of a scenario, and its HTTP client   | `tests/cucumber/world.rs`    |
| Details that are hard to see from the outside  | the tests in each `src` file |
| Checks that this documentation is complete     | `tests/documentation.rs`     |

```sh
cargo test                                     # everything, except for slow scenarios
STASHDB_SLOW=1 cargo test                      # everything, like CI
cargo test --test cucumber                     # only the scenarios
cargo test --test cucumber -- --name 'tombstone'   # scenarios with a name that matches
```

[DOCUMENTING.md](../../DOCUMENTING.md) has the principles for changing these files.
