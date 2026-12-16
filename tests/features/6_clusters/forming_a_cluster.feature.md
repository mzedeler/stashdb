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

The addresses in the list are for the servers to talk to each other. **They are not protected
yet: anybody who can reach them can read and change everything.** Use a private network.
Clients use the addresses in `--listen`.

`curl http://10.0.0.1:4000/status` tells which server leads, among other things.

## Rule: All servers have to be there when a cluster is formed

The cluster remembers which servers belong to it. When it has been formed, it no longer needs
all of them.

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

## Rule: The servers of a cluster can't be changed yet

That includes making a cluster of a single server with data. [PLAN.md](../../../PLAN.md) has
more about what is coming. The addresses may change: stop all servers, and start them with the
new list.

### Scenario: The data of a single server

* Given a running server
* And the object `/a` contains `hello`
* When the server is told to stop
* And I try to use its data for a cluster of 3 servers
* Then the server has exited with an error mentioning `not supported yet`

### Scenario: A server that isn't in the list

More examples of wrong lists are in
[`servers_have_a_number_and_an_address`](../../../src/config.rs).

* When I try to start the server with `--cluster 1=127.0.0.1:4000 --server 2`
* Then the server has exited with an error mentioning `server 2 isn't one of the servers`
