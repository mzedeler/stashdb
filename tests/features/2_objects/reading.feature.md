# Feature: Reading objects

`GET` returns an object and `HEAD` only its headers. Besides the headers that were stored
with it, an object has:

- `ETag`, which identifies the version. See
  [ETags](../3_conditional_requests/etags.feature.md).
- `Last-Modified`, which is the time of the `PUT` by the server's clock.
- `Content-Length`.

## Background:

* Given a running server

## Rule: HEAD returns the headers that GET would

Use it to find out whether an object exists, how large it is, or whether it has changed.

### Scenario: HEAD returns the headers without the body

* When I PUT `hello` to `/a` with headers:
  | Header       | Value      |
  |--------------|------------|
  | Content-Type | text/plain |
* And I HEAD `/a`
* Then the status is 200
* And the header `Content-Type` is `text/plain`
* And the header `Content-Length` is `5`
* And the body is empty

### Scenario: GET of an object that doesn't exist

* When I GET `/a`
* Then the status is 404

### Scenario: HEAD of an object that doesn't exist

* When I HEAD `/a`
* Then the status is 404
* And the body is empty

## Rule: Last-Modified is the time of the latest PUT

HTTP dates have a resolution of one second, so use the `ETag` to detect changes. Dates can be used in
[conditions](../3_conditional_requests/conditional_reads.feature.md) too.

The answers to `PUT` and [`POST`](../4_collections/adding_objects.feature.md) have it as well, so there is no
need for a `GET` to learn it. Refused requests have no such header.

### Scenario: Last-Modified is the time of the PUT

* Given the object `/a` contains `hello`
* When I GET `/a`
* Then the header `Last-Modified` is within 5 seconds of now

### Scenario: Replacing an object updates Last-Modified

* Given the object `/a` contains `old`
* When I GET `/a`
* And I remember the header `Last-Modified`
* And 2 seconds pass
* And the object `/a` contains `new`
* And I GET `/a`
* Then the header `Last-Modified` is not the one I remember

### Scenario: PUT and GET agree on Last-Modified

* When I PUT `old` to `/a`
* Then the status is 201
* And the header `Last-Modified` is within 5 seconds of now
* When 2 seconds pass
* And I PUT `new` to `/a`
* Then the status is 204
* When I remember the header `Last-Modified`
* And 2 seconds pass
* And I GET `/a`
* Then the header `Last-Modified` is the one I remember

### Scenario: A refused PUT has no Last-Modified

* Given the object `/a` contains `old`
* When I PUT `new` to `/a` with headers:
  | Header        | Value |
  |---------------|-------|
  | If-None-Match | *     |
* Then the status is 412
* And there is no header `Last-Modified`

## Rule: Requests that mean nothing special to stashdb

Query strings say nothing about an object, so they are ignored. Parts of objects can't be
requested. A server may ignore `Range` according to HTTP, and the status `200` tells the
client that it got everything.

### Scenario: The query string is ignored

* When I PUT `hello` to `/a?one=1`
* Then GET `/a?two=2` returns `hello`

### Scenario: Asking for a part returns the whole object

* Given the object `/a` contains `hello`
* When I GET `/a` with headers:
  | Header | Value     |
  |--------|-----------|
  | Range  | bytes=0-1 |
* Then the status is 200
* And the body is `hello`

### Scenario Outline: Unsupported methods

* When I \<request\>
* Then the status is 405
* And the header `Allow` is `GET, HEAD, PUT, DELETE`

#### Examples:

| request              |
|----------------------|
| POST "hello" to "/a" |
| PATCH "/a"           |
