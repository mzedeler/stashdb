# The architecture of stashdb

A standalone HTTP server that stores what you `PUT` to a path and serves exactly
the same thing back. Several servers form a Raft cluster with automatic failover.

This file has the design and the reasons behind it. What stashdb does in detail is in
[the documentation](tests/features/README.md), and features that may come later are in `BACKLOG.md`.

## Decisions

- **`GET /foo/` returns the change feed** by default. `GET /foo/?list` returns JSON.
- **A collection contains only its immediate children.** `/a/b` is in `/a/`, not in `/`.
- **Paths work as in a file system.** A name is either an object or a collection, so `/a` and `/a/b`
  can't both be objects. Up to and including version 2.0.0, they could.
- **Collections make themselves.** Unlike directories, they come into being with the first object in
  them, on all levels at once, and go with the last one. If empty ones stayed, their names could never
  be used for objects again, because there is no way to delete a collection.
- **Collections are discovered through the change feed**, in that of the collection above them. There is
  no separate mechanism, so a client can copy everything, or follow it, beginning at `/`.
- **Object bodies travel whole through the Raft log.** The limit is 16 MiB by
  default and can be configured up to 64 MiB. Larger bodies get `413`.

## HTTP behaviour

### Objects: paths that don't end in `/`

- `PUT`, `GET`, `HEAD` and `DELETE`.
- The body, `Content-Type` and `Content-Encoding` come back unchanged, unless the client asks
  for another compression with `Accept-Encoding`. No headers are guessed.
- Plain bodies are stored as gzip if that is worthwhile, and compressed ones as they came. The
  receiving node compresses, so that the log and the other nodes only see the result.
- `PUT` answers `201` when it creates an object and `204` when it replaces one.
  (stashdb3 always answered `201`.)
- `DELETE` answers `204`, or `404` if there was nothing to delete.
- `PUT` and `POST` answer `409` if an object would be below another one, or have the name of a
  collection. That is decided when the write is applied, so it is safe under concurrency. It comes
  before the conditions, and before an `Idempotency-Key` is remembered.
- An object can be in up to 100 collections, because one `PUT` can create all of them. More get `400`.
- The query string is ignored.
- Paths that differ only in needless percent-encoding are the same path: `/%7Ea` is
  `/~a`. `%2F` is not a slash.
- A malformed `If-Match` or `If-None-Match` gets `400`, because ignoring it could
  overwrite data the client meant to protect. So does `PUT` with `Content-Range`.
- `ETag` is strong and the same for `PUT`, `GET` and `HEAD`. It covers the body and
  the stored headers. With another compression than the uploaded one, it has a suffix.
- `If-Match` and `If-None-Match` are evaluated when the write is applied, so
  compare-and-swap is safe under concurrency. So is `If-Unmodified-Since`, which counts if there
  is no `If-Match`.
- `Content-Digest` and `Repr-Digest` are checked on upload, and returned on request.

### Collections: paths that end in `/`

- `/foo` and `/foo/` are never there at the same time. The one that comes second gets `409`.
- `/foo/` exists as long as there is an object in it, directly or further down.
- Every write gets a new, higher revision. An object appears in the feed once, at its
  latest revision.
- `GET /foo/` returns the first change; `?lastRevision=N` returns the first change
  after `N`. Clients should follow `Link: rel=next` and treat `N` as opaque.
- When a collection comes into being, the feed of the one above it gets a `204` with the collection as
  `rel=canonical`. When it goes, there is a tombstone. What happens inside of it is only in its own feed.
- Each feed response carries `Revision` and `Link` with `rel=next`, plus
  `rel=canonical` when it describes an object or a collection.
- What has been deleted appears as `204` with a `Tombstone` header.
- Tombstones are removed after 30 days, or `--keep-tombstones`. A reader that may have missed one
  gets `410`, with a link with `rel=first`.
- At the end of the feed: `204`, with a `next` link that can be retried.
- `Long-Poll: true` holds the request open until there is a change. After 50 seconds, or
  when the server stops, it answers like the end of the feed, and the client can retry.
- `404` if the collection has neither children nor tombstones, also if there is an object `/foo`.
  The root `/` always exists.
- `GET /foo/?list` returns `{"name": "/foo/name", "sub/": "/foo/sub/", ...}` without what has been
  deleted, up to 1,000 at a time. Collections are included, because a reader that continues with the feed
  would never hear of them otherwise. `rel=next` leads to the next page, and `rel=monitor` to the
  changes since the first page, so a reader can start from a listing.
- Feeds and listings are sent with `Cache-Control: no-store`.
- `PUT` and `DELETE` on a collection get `405`.
- `POST /foo/` creates an object with a generated name and returns it as
  `rel=canonical` and in `Location`. The same `Idempotency-Key` gives the same object. Keys are part
  of the replicated state, and are kept for a day.

### Left out on purpose

- stashdb3's `/^` metadata paths and `/^/dump`. No data path is reserved; admin and
  cluster traffic get their own port.
- WebDAV `LOCK`/`UNLOCK`, which stashdb3 listed as todos but never implemented.

## The command line client

`stash` is a second program in this package, in `src/bin/stash/main.rs`. It only uses HTTP.

- **`get` doesn't remember anything.** Otherwise it would print something else each time, and two scripts
  would take changes away from each other. Only `next` and `each` have a position, and share it.
- **`each` runs a command instead of printing.** In a pipe, `stash` couldn't tell whether the next
  program has succeeded, so a change could be lost.
- **The position is the `next` link**, as the server sent it. It is saved after the command, so a change can
  be handled twice, but is never left out.
- **`put` and `post` don't stand in for each other.** The wrong kind of URL is an error.
- Bodies are uploaded without `Content-Encoding`. The server compresses them, and would return gzip to
  clients that don't send `Accept-Encoding` if they came as gzip.

## Stack

| Need | Choice |
|---|---|
| HTTP | `axum` on `tokio` |
| Raft | `openraft` 0.10, pinned and kept inside one module (pre-1.0 API) |
| Raft log and state | `redb` |
| Node-to-node | `axum` and `hyper-util`, on a separate port, and `rustls` with `aws-lc-rs` |
| Tests | `cucumber`, `proptest`, `turmoil`, `tempfile` |

## Cluster design

1. A single server is a one-member cluster, so there is only one write path.
2. Any node accepts requests. Followers pass the command on to the leader, not the HTTP request,
   so conditions, headers and limits are handled in one way. `503` means that nothing was done,
   `504` that the outcome is unknown.
3. The leader picks timestamps and `POST` names before proposing a write. The revision
   counter is part of the replicated state.
4. Object metadata records how the body is stored. Today that is always "whole"; later
   it can be "split into chunks" without an API change or a data migration.
5. Total bytes of uploads in flight are capped at 256 MiB, because bodies are buffered
   whole. Further uploads wait.
6. Log cleanup goes by bytes as well as by number of entries. A follower that needs older
   entries gets a snapshot, which is a consistent copy of the store.
7. Reads are confirmed with a majority. A follower asks the leader how far it has to be, waits
   until it is, and answers from its own copy.
8. redb runs in "quick repair" mode. Commits are a little slower, but a server that
   crashed starts at once instead of reading its whole database first.

9. Every log has a random instance ID, which is part of the membership. A node that has lost its
   data gets another ID, and refuses to take part, because it has forgotten its votes.
10. The node with the lowest number forms the cluster, once it has reached all others.
11. A leader that stops hands over to a follower first.
12. The members and their addresses are in the replicated log. `--cluster` is only used to form a
    cluster, and to find it. When an address fails, the other known one is tried. That is safe,
    because every request between nodes names the instance it is for.
13. A new node gets no vote until it has the data. The leader takes care of that, and finishes
    what an earlier leader had begun.
14. A change of the members is refused if it would leave the cluster without a running majority.
15. Old tombstones are removed by a replicated command that the leader proposes, so all nodes
    remove the same ones. Each collection remembers the last revision that it has removed. Readers
    who haven't come that far get `410`.
16. `--forget-other-servers` makes one node the only member by adding an entry to its log that
    nobody has agreed to. It also gives the log a new instance ID, so the old members and this one
    refuse each other's requests.
17. Both database files begin with a header of 4 KiB that has a magic constant and the version of the
    format. redb gets the rest of the file, by way of its `StorageBackend`. See `src/disk.rs`.
18. Nodes can encrypt their connections with TLS 1.3, where both sides show a certificate from an
    authority that only serves this cluster. Every holder of a certificate is trusted fully, and
    the certificate has to fit the address. With certificates, there is no way back to plain
    connections, so nobody can force one. TLS wraps the transport in `src/raft/tls.rs`, and
    the simulated clusters do without it.

19. The paths of requests between nodes begin with a version. It changes when nodes would come to
    different results from the same log, so that they refuse to work together instead.

Three nodes survive one failure. Two nodes survive none.

### Timing

Heartbeats are sent every 250 ms. An election starts after 1 to 2 seconds of silence. Measured
with three nodes on one machine and a shared disk:

| Event | Result |
|---|---|
| Leader killed | writes continue after about 3 s |
| Cable of the leader pulled | writes continue after about 4 s (`tests/network.rs`) |
| Leader told to stop | writes continue after less than 0.1 s |
| `PUT` of 1 kB | 270/s with one client, 5,400/s with 64 |
| `GET` of 1 kB | 1,900/s with one client, 10,600/s with 64 |
| 4 clients storing 16 MiB each | 50 MiB/s; small writes wait up to 1.5 s |
| 4 clients storing 64 MiB each | 40 MiB/s; small writes wait up to 9 s |
| Memory during the latter | about 1.5 GB |

Even bodies of 64 MiB caused no elections. They make everybody else wait, though, so 16 MiB
remains the default.

## The store

Each change gets a revision from one counter. All tables are changed in one transaction.

| Table         | Content                                                                   |
|---------------|---------------------------------------------------------------------------|
| `objects`     | path to metadata. The bodies are in a table of their own                   |
| `collections` | path of a collection to the revision of its creation. Only those with objects |
| `tombstones`  | path to the revision of its deletion, for objects and collections          |
| `changes`     | collection and revision to the path that changed. This is the feed         |

- A `PUT` first looks for objects above it and for a collection of its name. Then it adds the missing
  collections from the outside to the inside, each with a revision of its own, and the object last.
- A `DELETE` removes the object, and then each collection above it that has nothing left.
- Looking whether anything is left is one lookup, because paths are sorted. So there are no counters.
- Data in an older format isn't converted. The server refuses to start with it.

## Old bugs to guard against

| Bug | Where | Guarded by |
|---|---|---|
| Revision counter restarts at 0 with the server | stashdb3 | [The change feed](tests/features/4_collections/change_feed.feature.md) |
| Revisions written in base 10 on save, base 36 on delete | stashdb3 | [Deletions](tests/features/4_collections/deletions.feature.md) |
| `GET /a/` returns items from `/b/` | stashdb3 | [What a collection contains](tests/features/4_collections/contents.feature.md) |
| ETag from `GET` never matches `If-None-Match` | stashdb3 | [Conditional reads](tests/features/3_conditional_requests/conditional_reads.feature.md) |
| Response sent before the write is stored | stashdb3 | [Durability](tests/features/5_operations/durability.feature.md) |
| Overwriting an object leaks its old body | stashdb3 | `src/store.rs::replaced_bodies_are_not_kept` |
| Interrupted upload saved as a success | stashdb4 | [Uploads](tests/features/2_objects/uploads.feature.md) |

## Tests

- `tests/features` is the documentation and the specification. It runs against the real
  executable over HTTP. `DOCUMENTING.md` has the principles.
- `src/raft/simulation.rs` runs clusters on a simulated network, where connections break and
  servers crash.
- `src/disk/simulation.rs` is a disk that loses power. Whatever hasn't been synced may be lost, in part
  and in any order. Crashes in the simulated clusters use it, and so does
  `nothing_is_lost_when_the_power_fails` in `src/store.rs`.
- `tests/network.rs` runs clusters on a real network in Linux network namespaces: slow connections,
  lost packets, and pulled cables. It is left out where namespaces aren't allowed, unless
  `STASHDB_NETWORK=1` is set. On Ubuntu, they may need
  `sysctl kernel.apparmor_restrict_unprivileged_userns=0`.
- Features that are being worked on can be tagged `@pending`, and are skipped then.

```sh
cargo test                                     # everything that should pass
cargo test --test cucumber                     # only the feature files
STASHDB_PENDING=1 cargo test --test cucumber   # include pending features
STASHDB_SLOW=1 cargo test                      # include scenarios tagged @slow
```
