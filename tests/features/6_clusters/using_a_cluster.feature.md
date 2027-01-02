# Feature: Using a cluster

Clients can use any server of a cluster, and it makes no difference which. Everything in the
other chapters works the same way on all of them.

Behind the scenes, one server is the leader. It decides about the order of all changes. The
other servers pass writes on to it, and ask it whether they are up to date before they answer
a read.

## Background:

* Given a cluster of 3 servers

## Rule: Every server gives the latest answer

When a write has been acknowledged, every server returns it from then on. That costs a short
question to the leader for each read.

The answer is only given if a majority confirms who leads. A server that has lost contact with
the others therefore doesn't return old data, but an error. See
[When servers fail](when_servers_fail.feature.md).

### Scenario: Writing to one server and reading from all

* When I use the leader
* And I PUT `one` to `/a`
* Then GET `/a` returns `one` on every server
* When I use a server that doesn't lead
* And I PUT `two` to `/a`
* Then GET `/a` returns `two` on every server

### Scenario: Deleting on one server

* Given the object `/a` contains `hello`
* When I use a server that doesn't lead
* And I DELETE `/a`
* Then the status is 204
* When I use the leader
* And I GET `/a`
* Then the status is 404

### Scenario: Conditions hold across servers

* When I use server 1
* And I PUT `first` to `/a` with headers:
  | Header        | Value |
  |---------------|-------|
  | If-None-Match | *     |
* Then the status is 201
* When I use server 2
* And I PUT `second` to `/a` with headers:
  | Header        | Value |
  |---------------|-------|
  | If-None-Match | *     |
* Then the status is 412
* And GET `/a` returns `first` on every server

## Rule: Feeds are the same on every server

Revisions, ETags and dates are part of what the servers agree on. A reader can follow a `next`
link on another server than the one it got it from, and misses nothing.

### Scenario: The date of a write

The server that leads decides about it, and the others pass it on.

* When I use a server that doesn't lead
* And I PUT `hello` to `/a`
* And I remember the header `Last-Modified`
* And 2 seconds pass
* And I use the leader
* And I GET `/a`
* Then the header `Last-Modified` is the one I remember

### Scenario: Comparing the servers

* Given 5 objects in `/c/`
* When I DELETE `/c/2`
* Then the feed of `/c/` is the same on every server

### Scenario: Continuing on another server

* Given the object `/a` contains `1`
* When I use server 1
* And I read the feed of `/` to the end
* And I use server 2
* And the object `/b` contains `2`
* And I use server 3
* And I follow the `next` link
* Then the body is `2`

### Scenario: Reading streams from another server

* Given 12 objects in `/c/`
* When I use server 1
* And I GET `/c/?streams=4`
* And I use server 2
* And I read all streams to the end
* Then together, they had all 12 objects in `/c/` in the order they were written
* When I use server 3
* And the object `/c/new` contains `2`
* And I follow the `next` link
* Then the body is `2`

### Scenario: Waiting on one server for a change on another

* Given the object `/a` contains `1`
* When I use server 1
* And I read the feed of `/` to the end
* And I long-poll the `next` link
* Then the long-poll is still waiting
* When I use server 2
* And the object `/b` contains `2`
* Then the long-poll returns
* And the body is `2`
