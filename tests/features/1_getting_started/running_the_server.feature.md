# Feature: Running the server

stashdb is a single executable. Once it is ready, it prints a line like `listening on
http://127.0.0.1:3000`.

Every setting is an option and an environment variable. The option wins.

| Option                    | Variable                        | Default          |
|---------------------------|---------------------------------|------------------|
| `--listen`                | `STASHDB_LISTEN`                | `127.0.0.1:3000` |
| `--data-dir`              | `STASHDB_DATA_DIR`              | `data`           |
| `--max-object-size`       | `STASHDB_MAX_OBJECT_SIZE`       | 16 MiB, in bytes |
| `--keep-tombstones`       | `STASHDB_KEEP_TOMBSTONES`       | `30d`            |
| `--keep-idempotency-keys` | `STASHDB_KEEP_IDEMPOTENCY_KEYS` | `1d`             |
| `--cluster`               | `STASHDB_CLUSTER`               | a single server  |
| `--server`                | `STASHDB_SERVER`                |                  |
| `--cluster-ca`            | `STASHDB_CLUSTER_CA`            | no encryption    |
| `--cluster-certificate`   | `STASHDB_CLUSTER_CERTIFICATE`   |                  |
| `--cluster-key`           | `STASHDB_CLUSTER_KEY`           |                  |

`--keep-tombstones` is explained in [Deletions](../4_collections/deletions.feature.md), and
`--keep-idempotency-keys` in [Repeating a POST](../4_collections/repeating_a_post.feature.md).

The others are for several servers that work together, see [Forming a
cluster](../6_clusters/forming_a_cluster.feature.md) and [Encryption between the
servers](../6_clusters/encryption.feature.md).

With port 0 the system picks a free port. Set `RUST_LOG` to change how much is logged.

There is no encryption or access control for clients yet, which is why only the same machine can
reach the server by default.

## Rule: Starting

The data directory is created if it doesn't exist. When there is something wrong with it,
the server refuses to start. See also [Protecting the data
directory](../5_operations/protecting_the_data.feature.md).

### Scenario: The server answers HTTP requests

* Given a running server
* When I GET `/`
* Then I get a response

### Scenario: The server creates its data directory

* Given a running server
* Then the data directory exists

### Scenario: The server refuses to start without a usable data directory

* Given a file where the data directory should be
* When I try to start the server
* Then the server has exited with an error mentioning `data directory`

### Scenario: The server can be configured with environment variables

* Given the environment variable `STASHDB_MAX_OBJECT_SIZE` is `10`
* And a running server
* When I PUT 10 bytes to `/a`
* Then the status is 201
* When I PUT 11 bytes to `/a`
* Then the status is 413

## Rule: Stopping

SIGTERM and SIGINT (Ctrl+C) stop the server cleanly: it takes no new connections, but
finishes the requests that are open. Readers that are waiting for a change are answered at
once, see [Long polling](../4_collections/long_polling.feature.md).

Stopping it in any other way is safe too, see
[Durability](../5_operations/durability.feature.md).

### Scenario: The server stops cleanly when asked to

* Given a running server
* When the server is told to stop
* Then the server has exited successfully

### Scenario: Open requests are finished before the server stops

* Given a running server
* When I begin to PUT `hello` to `/a`
* And the server is told to stop in the meantime
* And I finish the upload
* Then the status is 201
* And the server has exited successfully
* When the server is started again
* Then GET `/a` returns `hello`

### Scenario: Ctrl+C stops the server cleanly too

* Given a running server
* When the server is interrupted with Ctrl+C
* Then the server has exited successfully

## Rule: Errors and warnings go to stderr, and everything else to stdout

So an empty stderr means that nothing has gone wrong. A warning is about a problem that the
server can deal with itself, such as another server of the cluster that doesn't answer.

The line with the address doesn't have to be the first one, but always begins with `listening
on`, also when `RUST_LOG` turns off all logging.

### Scenario: Nothing has gone wrong

* Given a running server
* When the server is told to stop
* Then stdout mentions `listening on http://`
* And stdout mentions `shutting down`
* And stderr is empty

### Scenario: The server can't start

* Given a file where the data directory should be
* When I try to start the server
* Then stderr mentions `data directory`
* And stdout is empty
