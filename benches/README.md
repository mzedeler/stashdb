# Benchmarks

They show how long the most common operations take, with one server and with a cluster of three. They send
HTTP requests to the real executable, as it is released, with new servers for every benchmark.

```sh
cargo bench --bench operations                  # everything, in about five minutes
cargo bench --bench operations -- put           # names that contain "put"
cargo bench --bench operations -- 3-servers
cargo bench --bench operations -- --test        # everything once, to see whether it works
```

## Comparing two versions

Every run is compared with the one before. To compare with a certain version instead, give its results a
name:

```sh
git switch main
cargo bench --bench operations -- --save-baseline main
git switch my-branch
cargo bench --bench operations -- --baseline main
```

Don't use the computer for anything else meanwhile, and don't trust small differences. Run it twice without
changing anything to see how much the results vary.

Single clients that read from a cluster can vary much more than the rest, by half or so. On processors with
more than one L3 cache, it makes a difference which of them the servers happen to run on. Keep everything
on one to get steady results. `lscpu -e=CPU,CACHE` shows which numbers share the last one:

```sh
taskset -c 0-2,6-8 cargo bench --bench operations -- get
```

Compare only with results that were made in the same way.

## What is measured

The objects are JSON with 600 bytes, their names are random, and there is one client, unless the name of
the benchmark says otherwise.

| Benchmark                       | One operation is                                                   |
|---------------------------------|--------------------------------------------------------------------|
| `put/new`                       | a `PUT` with `If-None-Match: *` to a path that wasn't used before  |
| `put/new-through-follower`      | the same, sent to a server that doesn't lead                       |
| `put/new-16-clients`            | the same by one of 16 clients that write at the same time          |
| `put/refused`                   | the same to a path that is in use, which gets `412`                |
| `put/existing`                  | a `PUT` that replaces one of 1,000 objects                         |
| `put/existing-1MiB`             | the same with large objects                                        |
| `post/new`                      | a `POST` to a collection                                           |
| `delete/existing`               | a `DELETE` of an object                                            |
| `get/existing`                  | a `GET` of one of 1,000 objects                                    |
| `get/existing-1MiB`             | the same with large objects                                        |
| `get/existing-16-clients`       | a `GET` by one of 16 clients that read at the same time            |
| `get/not-modified`              | a `GET` with `If-None-Match` that gets `304`                       |
| `feed/all-10000`                | reading a feed with 10,000 objects to the end, one after the other |
| `feed/all-1000-with-head`       | the same with `HEAD` and 1,000 objects, for the paths alone        |
| `feed/one-new`                  | following the `next` link right after something was stored         |
| `feed/one-new-through-follower` | the same, read from a server that doesn't lead                     |
| `feed/one-new-16-clients`       | the same by one of 16 clients that all want the same object        |
| `feed/long-poll`                | the time from the beginning of a `PUT` until a waiting reader has it |
| `mixed/16-clients`              | a `GET`, or for one in ten a `PUT`, by one of 16 clients           |

`feed/one-new` is only the time for reading. The throughput of large objects is that without compression,
although they are sent with it.

With 16 clients, the time is for all operations divided by their number. A single client waits longer
than that. The throughput (`thrpt`) is the number of operations per second then. For a feed, it is that of
objects.

## More objects

Whether a feed gets slower when it is longer isn't part of the usual run, because it takes long:

```sh
STASHDB_BENCH_OBJECTS=50000 cargo bench --bench operations -- feed/all-50000
```

## How much of it is the disk

Writes wait until the data is safely on the disk. Keep it in memory to see how long they take without that:

```sh
cargo bench --bench operations -- --save-baseline disk
STASHDB_BENCH_DIR=/dev/shm cargo bench --bench operations -- --baseline disk
```

`STASHDB_BENCH_DIR` can be any directory, also one on another disk. Without it, the data is in
`target/tmp`. In memory it needs some hundred MiB at a time.

## What to keep in mind

- **All servers are on this computer.** They share its processor and disk, and there is no network
  between them. Three servers on three computers behave differently.
- **In a cluster, requests go to the leader**, unless the name says otherwise. The others pass writes on to
  it, and ask it before they answer reads.
- **Writes depend on the disk**, so they can't be compared with results from another computer.
- **The client and its work are included.**
- **Large objects are mostly about compression** when they are stored. Objects that are uploaded with
  compression aren't measured.
- **The servers don't encrypt** what they send each other.
