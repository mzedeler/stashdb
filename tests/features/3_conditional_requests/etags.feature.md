# Feature: ETags

An ETag identifies one version of an object. It is a fingerprint of everything that is
stored: the body, `Content-Type` and `Content-Encoding`. Clients should treat it as an
opaque text and send it back unchanged, including the quotes.

What to use them for is described in [Conditional reads](conditional_reads.feature.md) and
[Conditional writes](conditional_writes.feature.md).

## Background:

* Given a running server

## Rule: Every response about an object has the same ETag

The exception is a client that gets the object with [another
compression](../2_objects/compression.feature.md). Otherwise, a client can use the `ETag` from whichever response it got. After a `PUT` there is no need
for a `GET` to learn it.

### Scenario: PUT and GET agree on the ETag

* When I PUT `hello` to `/a`
* And I remember the ETag
* And I GET `/a`
* Then the ETag is the one I remember

### Scenario: HEAD and GET agree on the ETag

* Given the object `/a` contains `hello`
* When I HEAD `/a`
* And I remember the ETag
* And I GET `/a`
* Then the ETag is the one I remember

### Scenario: POST returns the ETag of the new object

* When I POST `hello` to `/c/`
* And I remember the ETag
* And I follow the `canonical` link
* Then the ETag is the one I remember

### Scenario: The feed has the same ETag as the object

* When I PUT `hello` to `/a`
* And I remember the ETag
* And I GET `/`
* Then the ETag is the one I remember

## Rule: The ETag follows the content

It changes when anything that is stored changes, and only then. When an object was stored
doesn't matter.

ETags are *strong*, which means that equal ETags promise equal bytes.

### Scenario: A new body gets a new ETag

* When I PUT `old` to `/a`
* And I remember the ETag
* And I PUT `new` to `/a`
* Then the ETag is not the one I remember

### Scenario: A new Content-Type gets a new ETag

* When I PUT `{}` to `/a` with headers:
  | Header       | Value      |
  |--------------|------------|
  | Content-Type | text/plain |
* And I remember the ETag
* And I PUT `{}` to `/a` with headers:
  | Header       | Value            |
  |--------------|------------------|
  | Content-Type | application/json |
* Then the ETag is not the one I remember

### Scenario: A new Content-Encoding gets a new ETag

* When I PUT `hello` to `/a`
* And I remember the ETag
* And I PUT `hello` to `/a` with headers:
  | Header           | Value    |
  |------------------|----------|
  | Content-Encoding | identity |
* Then the ETag is not the one I remember

### Scenario: Storing the same thing again keeps the ETag

* When I PUT `hello` to `/a`
* And I remember the ETag
* And I PUT `hello` to `/a`
* Then the ETag is the one I remember

### Scenario: ETags are strong

* When I PUT `hello` to `/a`
* Then the ETag is strong
