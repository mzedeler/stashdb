# Feature: Repeating a POST

When the answer to a `POST` doesn't arrive, the client can't know whether the object was stored. With
an `Idempotency-Key` it can simply send the request again, as often as it likes:

```sh
curl -i http://127.0.0.1:3000/notes/ -d 'Buy milk' -H 'Idempotency-Key: 5f2b9c1e'
```

The client makes up a new key for every object that it wants to create, such as a UUID, and uses the
same one when it repeats the request. A key is 1 to 255 ASCII characters.

`PUT` and `DELETE` don't need this, and ignore the header. Repeating them does no harm, or can be
made safe with [conditions](../3_conditional_requests/conditional_writes.feature.md).

## Background:

* Given a running server

## Rule: The same key creates one object

A repeated request gets the same answer as the first one: `201`, with the same path, `ETag` and
`Last-Modified`. This is also the case if the object has been changed or deleted since.

Keys are on disk before the first answer is sent. In a cluster, all servers know them.

### Scenario: Sending a request twice

* When I POST `hello` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* Then the status is 201
* When I remember the header `Location`
* And I remember the ETag
* And I remember the header `Last-Modified`
* And 2 seconds pass
* And the server is killed and started again
* And I POST `hello` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* Then the status is 201
* And the header `Location` is the one I remember
* And the ETag is the one I remember
* And the header `Last-Modified` is the one I remember
* And the `canonical` link is an object in `/a/`
* When I GET `/a/`
* And I follow the `next` link
* Then the status is 204

### Scenario: Sending a request many times at once

* When 10 clients POST `hello` to `/a/` at the same time with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* Then exactly 10 of them got status 201
* And all of them got the same header `Location`

### Scenario: Another key creates another object

* When I POST `hello` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* And I remember the header `Location`
* And I POST `hello` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k2    |
* Then the header `Location` is not the one I remember

### Scenario: Every collection has its own keys

* When I POST `hello` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* And I POST `hello` to `/b/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* Then the status is 201
* And the `canonical` link is an object in `/b/`

## Rule: A key can't be used for something else

The same key with another body, `Content-Type` or `Content-Encoding` is a mistake in the client.
Returning the first object would hide it, so the answer is `422`, and nothing is stored.

### Scenario: The same key with another body

* When I POST `hello` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* And I POST `goodbye` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* Then the status is 422

### Scenario: An empty key

* When I POST `hello` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key |       |
* Then the status is 400

## Rule: Keys are forgotten after a day

After that, the same key creates a new object. `--keep-idempotency-keys` sets another time, in the
same form as [`--keep-tombstones`](deletions.feature.md). Choose more than the longest time that
a client keeps trying.

### Scenario: Repeating a request much later

* Given a running server with `--keep-idempotency-keys 1s`
* When I POST `hello` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* And I remember the header `Location`
* And 3 seconds pass
* And I POST `hello` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* Then the status is 201
* And the header `Location` is not the one I remember
