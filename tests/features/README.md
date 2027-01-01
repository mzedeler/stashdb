# stashdb documentation

These files describe what stashdb does. They are also its tests: every scenario is run against
the real server, so what they say is true.

**New here? Read [First steps](1_getting_started/first_steps.feature.md).** After that, read the
chapters in order, or pick what you need.

## 1. Getting started

- [First steps](1_getting_started/first_steps.feature.md): a tour of the most important features
- [Running the server](1_getting_started/running_the_server.feature.md): settings, starting and
  stopping

## 2. Objects

- [Storing objects](2_objects/storing.feature.md): `PUT` and `DELETE`, and what is stored
- [Reading objects](2_objects/reading.feature.md): `GET` and `HEAD`
- [Compression](2_objects/compression.feature.md): what is compressed, and what clients get
- [Checksums](2_objects/checksums.feature.md): noticing damaged transfers
- [Paths](2_objects/paths.feature.md): percent-encoding and slashes
- [Uploads](2_objects/uploads.feature.md): broken connections, and many uploads at once
- [The size limit](2_objects/size_limit.feature.md)

## 3. Conditional requests

- [ETags](3_conditional_requests/etags.feature.md): what identifies a version
- [Conditional reads](3_conditional_requests/conditional_reads.feature.md): avoiding needless
  downloads
- [Conditional writes](3_conditional_requests/conditional_writes.feature.md): not overwriting each
  other's changes

## 4. Collections

- [What a collection contains](4_collections/contents.feature.md)
- [The change feed](4_collections/change_feed.feature.md): copying a collection and following it
- [Deletions](4_collections/deletions.feature.md): tombstones
- [Long polling](4_collections/long_polling.feature.md): waiting for the next change
- [Listing a collection](4_collections/listing.feature.md): an overview as JSON
- [Adding objects to a collection](4_collections/adding_objects.feature.md): `POST`
- [Repeating a POST](4_collections/repeating_a_post.feature.md): `Idempotency-Key`

## 5. Operations

- [Durability](5_operations/durability.feature.md): what a restart or a crash can do
- [Protecting the data directory](5_operations/protecting_the_data.feature.md): what is in it, and
  when the server refuses to start

## 6. Clusters

- [Forming a cluster](6_clusters/forming_a_cluster.feature.md): how to start several servers that
  work together
- [Encryption between the servers](6_clusters/encryption.feature.md): certificates, for servers
  that don't share a private network
- [Using a cluster](6_clusters/using_a_cluster.feature.md): every server gives the same answers
- [Changing the servers](6_clusters/changing_the_servers.feature.md): adding, removing and
  replacing them
- [When servers fail](6_clusters/when_servers_fail.feature.md): what happens, and what clients
  should do
- [Losing most servers](6_clusters/losing_most_servers.feature.md): how to continue with the rest

## 7. The command line client

- [Reading and writing with stash](7_command_line/reading_and_writing.feature.md): `stash get`,
  `put`, `post` and `delete`
- [Running a command for each change](7_command_line/following_changes.feature.md): `stash each`
- [Printing one change at a time](7_command_line/one_change_at_a_time.feature.md): `stash next`

## For developers

| What                                          | Where                         |
|-----------------------------------------------|-------------------------------|
| The meaning of each step in the scenarios     | `tests/cucumber/steps.rs`     |
| Clusters, and what can happen to them         | `tests/cucumber/cluster.rs`   |
| The `stash` command in the scenarios           | `tests/cucumber/command.rs`   |
| Certificates for the scenarios                | `tests/cucumber/authority.rs` |
| The state of a scenario, and its HTTP client  | `tests/cucumber/world.rs`     |
| Details that are hard to see from the outside | the tests in each `src` file  |
| Broken networks, and crashes at bad moments   | `src/raft/simulation.rs`      |
| How Markdown becomes Gherkin                  | `tests/cucumber/markdown.rs`  |
| Checks that this documentation is complete    | `tests/documentation.rs`      |

```sh
cargo test                                     # everything, except for slow scenarios
STASHDB_SLOW=1 cargo test                      # everything
cargo test --test cucumber                     # only the scenarios
cargo test --test cucumber -- --name 'tombstone'   # scenarios with a name that matches
```

[DOCUMENTING.md](../../DOCUMENTING.md) has the principles for changing these files.
