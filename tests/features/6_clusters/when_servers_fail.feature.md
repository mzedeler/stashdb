# Feature: When servers fail

A cluster keeps working while more than half of its servers do. Nothing that has been
acknowledged is lost, because a majority has it on disk before the client gets its answer.

Clients should know about all servers, and try another one when they can't connect. A server
that can't help says what happened to a change:

| Status | Meaning                                                                        |
|--------|--------------------------------------------------------------------------------|
| `503`  | Nothing was changed. It is safe to try again.                                  |
| `504`  | The change may have been made, or not. Look at the object before trying again. |

With [conditional writes](../3_conditional_requests/conditional_writes.feature.md), repeating a
change is always safe: if it was made the first time, the second gets `412`. For `POST`, use an
[`Idempotency-Key`](../4_collections/repeating_a_post.feature.md).

## Background:

* Given a cluster of 3 servers

## Rule: Another server takes over when the leader is gone

The others notice after a second or two that they don't hear from the leader, and elect a new
one. Requests that arrive meanwhile wait, so most clients only notice a delay of about three
seconds.

Broken networks are tried out in a simulation, see
[`nothing_is_lost_whatever_happens`](../../../src/raft/simulation.rs).

A leader that is told to stop hands over first. Then there is hardly any delay, so servers can be
restarted one by one without anybody noticing.

### Scenario Outline: The leader disappears

* Given the object `/a` contains `1`
* When the leader is \<how\>
* Then GET `/a` returns `1` on every server
* And another server leads
* When I PUT `2` to `/a`
* Then the status is 204
* And GET `/a` returns `2` on every server

#### Examples:

| how          |
|--------------|
| killed       |
| told to stop |
| frozen       |

### Scenario: One after the other

* Given the object `/a` contains `1`
* When the leader is killed
* And the object `/a` contains `2`
* And that server is started again
* And the leader is killed
* And the object `/a` contains `3`
* And that server is started again
* Then GET `/a` returns `3` on every server

### Scenario: The outcome of a change can be unknown

The other server has passed the change on to the leader, which doesn't answer anymore.

* When I use a server that doesn't lead
* And the leader is frozen
* And I PUT `hello` to `/a`
* Then the status is 504
* When I PUT `hello` to `/a`
* Then the status is 201

### Scenario: Repeating a POST doesn't create a second object

* When I POST `hello` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* And I remember the header `Location`
* And the leader is killed
* And I POST `hello` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* Then the status is 201
* And the header `Location` is the one I remember

### Scenario: Revisions keep growing

* Given the object `/a` contains `1`
* When I read the feed of `/` to the end
* And the leader is killed
* And the object `/b` contains `2`
* And I follow the `next` link
* Then the body is `2`

## Rule: A cluster without a majority doesn't answer

Without a majority, a server can't know what the other servers have agreed on meanwhile. Wrong
answers would be worse than none.

If the others won't come back, see [Losing most servers](losing_most_servers.feature.md).

`@slow`

### Scenario: Two of three servers are gone

Requests wait for ten seconds before the server gives up on them.

* Given the object `/a` contains `1`
* When server 1 is killed
* And server 2 is killed
* And I GET `/a`
* Then the status is 503
* When that server is started again
* Then GET `/a` returns `1` on every server

## Rule: A server that comes back catches up

It gets what it missed from the leader, and doesn't answer until it has everything. That takes
longer the longer it was away.

### Scenario Outline: Missing a change

* Given the object `/a` contains `1`
* When a server that doesn't lead is \<how\>
* And the object `/a` contains `2`
* And that server is \<back\>
* And I use that server
* Then GET `/a` returns `2`

#### Examples:

| how          | back          |
|--------------|---------------|
| killed       | started again |
| told to stop | started again |
| frozen       | thawed        |

### Scenario: An old leader doesn't return old data

A frozen server doesn't know that time has passed, and still believes that it leads.

* Given the object `/a` contains `1`
* When the leader is frozen
* And another server leads
* And the object `/a` contains `2`
* And that server is thawed
* And I use that server
* Then GET `/a` returns `2`

`@slow @serial`

### Scenario: Missing more than the log contains

The log only goes back a certain number of changes. A server that was away for longer gets a
copy of everything. See also
[`a_snapshot_survives_being_sent`](../../../src/raft/mod.rs).

* When a server that doesn't lead is killed
* And 25 objects of 16 MiB are stored in `/c/`
* And that server is started again
* And I use that server
* Then `/c/` contains 25 objects of 16 MiB

## Rule: A server that has lost its data can't just come back

It has forgotten what it promised to the others. If it took part again as if nothing had
happened, acknowledged changes could be lost. It therefore stops with an explanation.

The other servers go on without it. [Changing the servers](changing_the_servers.feature.md)
explains how to replace it.

**Never start a server of a cluster from a backup.** It would also have forgotten promises, but
can't notice that itself.

### Scenario: The disk was replaced

* Given the object `/a` contains `hello`
* When a server that doesn't lead is killed
* And that server is started again without its data
* Then the server has exited with an error mentioning `this server's data is missing`
* And GET `/a` returns `hello` on every server
