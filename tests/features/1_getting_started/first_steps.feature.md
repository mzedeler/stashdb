# Feature: First steps

stashdb stores whatever you `PUT` to a path, and returns exactly the same thing when you
`GET` it. This is a tour of the most important features, and the best place to start.

Start a server, and try the examples below with `curl`:

```sh
cargo run --release -- --data-dir /tmp/stash
curl -i -X PUT http://127.0.0.1:3000/notes/1 -H 'Content-Type: text/plain' -d 'Buy milk'
curl -i http://127.0.0.1:3000/notes/1
curl -i http://127.0.0.1:3000/notes/
```

There is also [a client](../7_command_line/reading_and_writing.feature.md) that is easier to use than `curl`.

There are two kinds of paths:

- `/notes/1` doesn't end in a slash, so it is an **object**: something that you store.
- `/notes/` ends in a slash, so it is a **collection**: the changes to the objects in it. It is like a
  directory, but appears by itself when there is something in it.

## Background:

* Given a running server

## Rule: Objects are stored with PUT and read with GET

There is nothing to set up first. Any path will do, and the content can be anything. The
chapter [Objects](../README.md#2-objects) has the details.

### Scenario: Storing something and getting it back

* When I PUT `Buy milk` to `/notes/1` with headers:
  | Header       | Value      |
  |--------------|------------|
  | Content-Type | text/plain |
* Then the status is 201
* When I GET `/notes/1`
* Then the status is 200
* And the body is `Buy milk`
* And the header `Content-Type` is `text/plain`

### Scenario: Replacing and deleting it

* Given the object `/notes/1` contains `Buy milk`
* When I PUT `Buy oat milk` to `/notes/1`
* Then GET `/notes/1` returns `Buy oat milk`
* When I DELETE `/notes/1`
* And I GET `/notes/1`
* Then the status is 404

## Rule: ETags keep clients from overwriting each other

Every version of an object has its own `ETag`. Send it back in `If-Match` to replace the
version that you have seen, and no other. See the chapter [Conditional
requests](../README.md#3-conditional-requests).

### Scenario: Somebody else was faster

* When I PUT `Buy milk` to `/notes/1`
* And I remember the ETag
* And the object `/notes/1` contains `Buy bread`
* And I PUT `Buy oat milk` to `/notes/1` with headers:
  | Header   | Value  |
  |----------|--------|
  | If-Match | {etag} |
* Then the status is 412
* And GET `/notes/1` returns `Buy bread`

## Rule: Collections tell what has changed

A `GET` of a collection returns one change at a time, oldest first. The `Link` header with
`rel=next` leads to the following one, so a client can copy a collection and keep the copy
up to date. See the chapter [Collections](../README.md#4-collections).

### Scenario: Reading everything in a collection

* Given the object `/notes/1` contains `Buy milk`
* And the object `/notes/2` contains `Call home`
* When I GET `/notes/`
* Then the body is `Buy milk`
* And the `canonical` link is `/notes/1`
* When I follow the `next` link
* Then the body is `Call home`
* And the `canonical` link is `/notes/2`

### Scenario: Waiting for the next change

* Given the object `/notes/1` contains `Buy milk`
* And I read the feed of `/notes/` to the end
* When I long-poll the `next` link
* Then the long-poll is still waiting
* When the object `/notes/2` contains `Call home`
* Then the long-poll returns
* And the body is `Call home`
