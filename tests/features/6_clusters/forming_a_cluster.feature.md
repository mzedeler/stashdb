# Feature: Forming a cluster

Several servers can work together as a cluster. Each of them has a complete copy of the data,
and the cluster keeps working as long as more than half of them do:

| Servers | Can fail |
|---------|----------|
| 1       | 0        |
| 2       | 0        |
| 3       | 1        |
| 5       | 2        |

Three servers are right for most purposes. An even number doesn't help, and more servers make
writing slower.

Give every server the same list, and tell it which one it is:

```sh
SERVERS=1=10.0.0.1:4000,2=10.0.0.2:4000,3=10.0.0.3:4000
stashdb --listen 10.0.0.1:3000 --cluster $SERVERS --server 1   # on the first machine
stashdb --listen 10.0.0.2:3000 --cluster $SERVERS --server 2   # on the second
stashdb --listen 10.0.0.3:3000 --cluster $SERVERS --server 3   # on the third
```

The addresses in the list are for the servers to talk to each other. **Unless you give the servers
certificates, anybody who can reach these addresses can read and change everything.** Use a private
network, or see [Encryption between the servers](encryption.feature.md). Clients use the addresses
in `--listen`.

The leader sends every object to all other servers, and the next change waits until enough of them
have it. So the connections decide how fast you can write. They need at least 1 Mbit/s for each server
that the leader sends to. `a_large_object_on_a_very_slow_connection` in `tests/network.rs` shows
what happens on slow ones: after 30 seconds the client gets `504`, but the object is stored later.

`curl http://10.0.0.1:4000/status` tells which server leads, among other things.

## Rule: All servers have to be there when a cluster is formed

The cluster remembers which servers belong to it. When it has been formed, it no longer needs
all of them, and the list is only used to find them. Changing the list doesn't change the
cluster, see [Changing the servers](changing_the_servers.feature.md).

### Scenario: A cluster of three

* Given a cluster of 3 servers
* When I PUT `hello` to `/a`
* Then the status is 201
* And GET `/a` returns `hello` on every server

`@slow`

### Scenario: One server is still missing

Requests wait for ten seconds before the server gives up on them.

* Given a cluster of 3 servers, of which only the first 2 have been started
* When I PUT `hello` to `/a`
* Then the status is 503
* When server 3 is started
* And I PUT `hello` to `/a`
* Then the status is 201

### Scenario: A cluster that has been formed survives a restart of all servers

* Given a cluster of 3 servers
* And the object `/a` contains `hello`
* When all servers are killed and started again
* Then GET `/a` returns `hello` on every server

## Rule: All servers need versions that fit together

Every server carries out the same changes. If a new version does that in another way, the servers would
end up with different data. Such versions refuse each other's requests, so a server with the wrong one
doesn't take part. Version 2.0.0 doesn't fit together with later ones.

### Scenario: A server with an older version

* Given a cluster of 1 servers
* When a server with version 2.0.0 asks server 1 for its vote
* Then the status is 500
* And the body contains `/v1/vote is not known`

## Rule: A server only starts with its own data and number

The data directory belongs to one server of one cluster. The list must contain the server
itself.

### Scenario: The data of another server

* Given a cluster of 3 servers
* When I try to use the data of server 2 for server 3
* Then the server has exited with an error mentioning `the data belongs to server 2`

### Scenario: A server that isn't in the list

More examples of wrong lists are in
[`servers_have_a_number_and_an_address`](../../../src/config.rs).

* When I try to start the server with `--cluster 1=127.0.0.1:4000 --server 2`
* Then the server has exited with an error mentioning `server 2 isn't one of the servers`
