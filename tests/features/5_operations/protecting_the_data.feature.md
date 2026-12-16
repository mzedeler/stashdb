# Feature: Protecting the data directory

The data directory contains two files that belong together: `stashdb.redb` with the objects,
and `log.redb` with the latest changes. Always copy both, and only while the server is
stopped.

The log doesn't grow forever. It is cleaned up after 10,000 changes or 256 MiB, see
[`large_bodies_dont_pile_up_in_the_log`](../../../src/raft/mod.rs). The file doesn't shrink,
and may be larger than that: reserve 1 GB for it, or 4 GB if you allow objects of 64 MiB.

Both files begin with a header that says what they are, so the server never takes another file for one
of its own. The first 8 bytes are `\x89stashdb`, the next 4 are `data` or `log` with a space, and
then comes the version of the format, a number of 4 bytes with the most significant one first. Use
`head -c 16 stashdb.redb | xxd` to see it. After 4,096 bytes follows a database of
[redb](https://www.redb.org), so its tools can only read the file without the header. See
[`files_begin_with_the_header`](../../../src/disk.rs).

These are the rules for a single server. Never restore a server of a cluster from a copy, see
[When servers fail](../6_clusters/when_servers_fail.feature.md).

## Background:

* Given a running server

## Rule: The server refuses to start when that would endanger data

A server that stops with an explanation is better than one that starts with something
missing.

If the objects are older than the log, the server brings them up to date as long as the log
goes back far enough. See
[`entries_are_applied_after_the_data_was_lost`](../../../src/raft/mod.rs).

### Scenario: Two servers can't use the same data directory

* Given a running server
* And the object `/a` contains `hello`
* When I try to start a second server with the same data directory
* Then the server has exited with an error mentioning `can't open the database`
* And GET `/a` returns `hello`

### Scenario: Data written by a different version

* Given a running server
* When the server is told to stop
* And the data is marked as written by a different version
* And I try to start the server
* Then the server has exited with an error mentioning `different version`

### Scenario: A file that isn't from stashdb

* Given a running server
* When the server is told to stop
* And the objects are replaced by a file of another program
* And I try to start the server
* Then the server has exited with an error mentioning `it isn't a stashdb file`

### Scenario: Data without its log

* Given a running server
* And the object `/a` contains `hello`
* When the server is told to stop
* And the log is removed
* And I try to start the server
* Then the server has exited with an error mentioning `the log is missing`
