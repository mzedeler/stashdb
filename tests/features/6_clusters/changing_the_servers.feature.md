# Feature: Changing the servers

Servers can be added, removed and replaced while the cluster is working. This is done at the
address that is for the servers, not at the one for clients. Any server of the cluster will do:

```sh
curl http://10.0.0.1:4000/status                                  # which servers there are
curl -X PUT http://10.0.0.1:4000/servers/4 -d 10.0.0.4:4000       # add server 4
curl -X DELETE http://10.0.0.1:4000/servers/2                     # remove server 2
```

If the cluster is encrypted, use `https` and
[give `curl` a certificate](encryption.feature.md).

Both commands can be repeated without harm, for example after a `503` or `504`.

Change one server at a time. To replace one that is broken, remove it first, and then add the
new one.

## Rule: A new server is started first, and then added

Start it with an empty data directory, its own number, and a list of all servers including
itself. It finds the cluster and waits. The other servers don't need a new list, but give them
one when you restart them for another reason.

`PUT` answers `200` when the server takes part. While it is still copying the data, it has no vote
and doesn't count when servers fail. If that takes more than five seconds, the answer is `202`,
and the server gets its vote later by itself. `votes` in `/status` tells when.

### Scenario: Adding a fourth server

* Given a cluster of 3 servers
* And the object `/a` contains `hello`
* When a new server 4 is started
* And I add server 4
* Then the status is 200
* And the cluster consists of servers 1, 2, 3 and 4
* And GET `/a` returns `hello` on every server
* And the feed of `/` is the same on every server

`@slow @serial`

### Scenario: Adding a server to a cluster with much data

* Given a cluster of 3 servers
* When 25 objects of 16 MiB are stored in `/c/`
* And a new server 4 is started
* And I add server 4
* And I use server 4
* Then `/c/` contains 25 objects of 16 MiB
* And the cluster consists of servers 1, 2, 3 and 4

### Scenario: The server isn't running

* Given a cluster of 3 servers
* When a new server 4 is started
* And server 4 is killed
* And I add server 4
* Then the status is 409
* And the cluster consists of servers 1, 2 and 3

### Scenario: The server has been added already

* Given a cluster of 3 servers
* When I add server 2
* Then the status is 200
* And the cluster consists of servers 1, 2 and 3

## Rule: A single server can become a cluster

Start it again with `--cluster` and `--server 1`. It keeps its data, and is a cluster of one until
you add others. A server that has always been alone has number 1.

Add two servers soon: with two, the cluster stops when either of them fails.

### Scenario: From one server to three

* Given a running server
* And the object `/a` contains `hello`
* When the server is told to stop
* And its data is used for server 1 of a cluster of 3 servers
* Then GET `/a` returns `hello`
* When I add server 2
* And I add server 3
* Then the cluster consists of servers 1, 2 and 3
* And GET `/a` returns `hello` on every server
* When the leader is killed
* And I PUT `still here` to `/a`
* Then the status is 204

## Rule: A removed server stops

It notices within a few seconds, and refuses to start again with the data it has. To use it
again, empty its data directory and add it like a new one.

When the leader is removed, another server takes over first.

### Scenario: Removing a server

* Given a cluster of 3 servers
* And the object `/a` contains `hello`
* When I use server 1
* And I remove server 3
* Then the status is 200
* And the cluster consists of servers 1 and 2
* When that server stops by itself
* Then the server has exited with an error mentioning `removed from the cluster`
* And GET `/a` returns `hello` on every server

### Scenario: Removing the leader

* Given a cluster of 3 servers
* When I remove the leader
* Then the status is 200
* When that server stops by itself
* And I PUT `hello` to `/a`
* Then the status is 201

### Scenario: A server that was away when it was removed

* Given a cluster of 3 servers
* When server 1 is killed
* And I remove that server
* Then the status is 200
* And the cluster consists of servers 2 and 3
* When that server is started again
* And that server stops by itself
* Then the server has exited with an error mentioning `removed from the cluster`

### Scenario: There is no such server

* Given a cluster of 3 servers
* When I remove server 7
* Then the status is 404

## Rule: A broken server can be replaced

The new one may have the same number and address, or others. Until the old one has been removed,
the cluster takes a server without data for an accident, and it stops. See
[When servers fail](when_servers_fail.feature.md).

### Scenario: Replacing the disk

* Given a cluster of 3 servers
* And the object `/a` contains `hello`
* When server 1 is killed
* And I remove that server
* And that server is started with an empty data directory
* And I add that server
* Then the status is 200
* And the cluster consists of servers 1, 2 and 3
* And GET `/a` returns `hello` on every server

### Scenario: Replacing the machine

* Given a cluster of 3 servers
* And the object `/a` contains `hello`
* When server 2 is killed
* And I remove that server
* And a new server 4 is started
* And I add server 4
* Then the status is 200
* And the cluster consists of servers 1, 3 and 4
* And GET `/a` returns `hello` on every server

## Rule: The cluster doesn't let itself be broken

A removal is refused with `409` if too few of the remaining servers are running. It would stop
the cluster, which could then not even undo it.

### Scenario: Removing one server while another one is away

* Given a cluster of 3 servers
* When server 1 is killed
* And I remove server 2
* Then the status is 409
* When I PUT `hello` to `/a`
* Then the status is 201

### Scenario: Removing the last server

* Given a cluster of 1 servers
* When I remove server 1
* Then the status is 409

## Rule: Servers can move to other addresses

Start the server with a list that has its new address. It tells the others, which don't need a
new list. If all servers move at once, give all of them the new list.

### Scenario: One server moves

* Given a cluster of 3 servers
* And the object `/a` contains `1`
* When server 1 is killed
* And the object `/a` contains `2`
* And that server is started again at another address
* Then GET `/a` returns `2` on every server

### Scenario: All servers move

* Given a cluster of 3 servers
* And the object `/a` contains `hello`
* When all servers are stopped, and started at other addresses
* Then GET `/a` returns `hello` on every server
