# stashdb in Rust: plan

A standalone HTTP server that stores what you `PUT` to a path and serves exactly
the same thing back. Several servers form a Raft cluster with automatic failover.

## Decisions

- **`GET /foo/` returns the change feed** by default. `GET /foo/?list` returns JSON.
- **A collection contains only its immediate children.** `/a/b` is in `/a/`, not in `/`.
- **Object bodies travel whole through the Raft log.** The limit is 16 MiB by
  default and can be configured up to 64 MiB. Larger bodies get `413`.

## HTTP behaviour

### Objects: paths that don't end in `/`

- `PUT`, `GET`, `HEAD` and `DELETE`.
- The body, `Content-Type` and `Content-Encoding` come back unchanged. Nothing is
  recompressed and no headers are guessed.
- `PUT` answers `201` when it creates an object and `204` when it replaces one.
  (stashdb3 always answered `201`.)
- `DELETE` answers `204`, or `404` if there was nothing to delete.
- The query string is ignored.
- Paths that differ only in needless percent-encoding are the same path: `/%7Ea` is
  `/~a`. `%2F` is not a slash.
- A malformed `If-Match` or `If-None-Match` gets `400`, because ignoring it could
  overwrite data the client meant to protect. So does `PUT` with `Content-Range`.
- `ETag` is strong and the same for `PUT`, `GET` and `HEAD`. It covers the body and
  the stored headers.
- `If-Match` and `If-None-Match` are evaluated when the write is applied, so
  compare-and-swap is safe under concurrency.

### Collections: paths that end in `/`

- `/foo` and `/foo/` are independent. Deleting `/foo` leaves `/foo/` alone.
- Every write gets a new, higher revision. An object appears in the feed once, at its
  latest revision.
- `GET /foo/` returns the first change; `?lastRevision=N` returns the first change
  after `N`. Clients should follow `Link: rel=next` and treat `N` as opaque.
- Each feed response carries `Revision` and `Link` with `rel=next`, plus
  `rel=canonical` when it describes an object.
- A deleted object appears as `204` with a `Tombstone` header.
- At the end of the feed: `204`, with a `next` link that can be retried.
- `Long-Poll: true` holds the request open until there is a change. After 50 seconds, or
  when the server stops, it answers like the end of the feed, and the client can retry.
- `404` if the collection has never had children and `/foo` doesn't exist. If only
  `/foo` exists, the collection is empty: `204`. The root `/` always exists.
- `GET /foo/?list` returns `{"name": "/foo/name", ...}` without deleted objects. It has
  a `next` link too, so a reader can start from a listing and follow changes from there.
- Feeds and listings are sent with `Cache-Control: no-store`.
- `PUT` and `DELETE` on a collection get `405`.
- `POST /foo/` creates an object with a generated name and returns it as
  `rel=canonical` and in `Location`.

### Left out on purpose

- stashdb3's `/^` metadata paths and `/^/dump`. No data path is reserved; admin and
  cluster traffic get their own port.
- WebDAV `LOCK`/`UNLOCK`, which stashdb3 listed as todos but never implemented.

Features that may come later are in `BACKLOG.md`.

## Stack

| Need | Choice |
|---|---|
| HTTP | `axum` on `tokio` |
| Raft | `openraft` 0.10, pinned and kept inside one module (pre-1.0 API) |
| Raft log and state | `redb` |
| Node-to-node | `axum` + `reqwest` + `rustls`, on a separate port |
| Tests | `cucumber`, `proptest`, `turmoil`, `tempfile` |

Dependencies are added in the step that first needs them.

## Cluster design

1. A single server is a one-member cluster, so there is only one write path.
2. Any node accepts requests. Followers proxy to the leader.
3. The leader picks timestamps and `POST` names before proposing a write. The revision
   counter is part of the replicated state.
4. Object metadata records how the body is stored. Today that is always "whole"; later
   it can be "split into chunks" without an API change or a data migration.
5. Total bytes of uploads in flight are capped at 256 MiB, because bodies are buffered
   whole. Further uploads wait.
6. Log cleanup goes by bytes as well as by number of entries.
7. Reads are confirmed with a majority by default.
8. redb runs in "quick repair" mode. Commits are a little slower, but a server that
   crashed starts at once instead of reading its whole database first.

Three nodes survive one failure. Two nodes survive none.

## Steps

1. **Skeleton (done).** Crate, CI, Cucumber harness, and stashdb3's tests as feature files.
2. **Objects (done)** on one node, with crash safety and the size limit. All writes go through
   one "apply command" interface.
3. **Collections (done).** Feed, tombstones, listing, `POST`, long polling.
4. **Raft with one member (done).** Every scenario stays green.
5. **Three nodes.** Elections, proxying, failover. Benchmark body sizes against
   election timeouts and settle the defaults.
6. **Snapshots and membership.** Adding, removing and replacing nodes.
7. **Hardening.** TLS, bearer auth, metrics, backup, fault tests with `turmoil`, caching
   headers for objects, paging of large listings, and removal of old tombstones (they are
   kept forever until then).

## Old bugs to guard against

| Bug | Where | Guarded by |
|---|---|---|
| Revision counter restarts at 0 with the server | stashdb3 | `4_collections/change_feed.feature` |
| Revisions written in base 10 on save, base 36 on delete | stashdb3 | `4_collections/deletions.feature` |
| `GET /a/` returns items from `/b/` | stashdb3 | `4_collections/contents.feature` |
| ETag from `GET` never matches `If-None-Match` | stashdb3 | `3_conditional_requests/conditional_reads.feature` |
| Response sent before the write is stored | stashdb3 | `5_operations/durability.feature` |
| Overwriting an object leaks its old body | stashdb3 | `src/store.rs::replaced_bodies_are_not_kept` |
| Interrupted upload saved as a success | stashdb4 | `2_objects/uploads.feature` |

## Tests

- `tests/features` is the documentation and the specification. It runs against the real
  executable over HTTP. `DOCUMENTING.md` has the principles.
- Features that aren't implemented yet are tagged `@pending` and skipped. Each step of
  the plan removes the tag from the features it delivers.

```sh
cargo test                                     # everything that should pass
cargo test --test cucumber                     # only the feature files
STASHDB_PENDING=1 cargo test --test cucumber   # include pending features
STASHDB_SLOW=1 cargo test                      # include scenarios tagged @slow, like CI
```
