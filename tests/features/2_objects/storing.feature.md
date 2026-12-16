# Feature: Storing objects

A path that doesn't end in `/` is an object.

- `PUT` creates it and answers `201`, or replaces it and answers `204`.
- `GET` returns it.
- `DELETE` removes it and answers `204`, or `404` if there was nothing to delete.

When the answer arrives, the change is safely on disk.

## Background:

* Given a running server

## Rule: What you PUT is what you GET

The server stores the body, `Content-Type` and `Content-Encoding`, and returns them as they
were. It guesses nothing, converts nothing and compresses nothing. Other request headers are
not stored.

This also means that an object stored as gzip is returned as gzip, whatever the client says
in `Accept-Encoding`. [BACKLOG.md](../../../BACKLOG.md) has a plan for clients that can't
handle that.

### Scenario: The body comes back

* When I PUT `hello` to `/a`
* Then the status is 201
* When I GET `/a`
* Then the status is 200
* And the body is `hello`

### Scenario: Binary bodies are not altered

* When I PUT every possible byte to `/a`
* And I GET `/a`
* Then the body is every possible byte

### Scenario: An empty body is still an object

* When I PUT "" to `/a"
* And I GET `/a`
* Then the status is 200
* And the body is empty

### Scenario Outline: Content-Type comes back exactly as sent

* When I PUT `hello` to `/a` with headers:
  | Header       | Value  |
  |--------------|--------|
  | Content-Type | \<type\> |
* And I GET `/a`
* Then the header `Content-Type` is `<type>`

#### Examples:

| type                           |
|--------------------------------|
| application/stashdb-test-type  |
| text/plain; charset=ISO-8859-1 |
| text/plain                     |

### Scenario: A missing Content-Type is not guessed

* When I PUT `hello` to `/a`
* And I GET `/a`
* Then there is no header `Content-Type`

### Scenario: Encoded bodies are neither decoded nor re-encoded

* When I PUT every possible byte to `/a` with headers:
  | Header           | Value |
  |------------------|-------|
  | Content-Encoding | gzip  |
* And I GET `/a`
* Then the header `Content-Encoding` is `gzip`
* And the body is every possible byte

### Scenario: Several encodings come back in the same order

* When I PUT `hello` to `/a` with headers:
  | Header           | Value   |
  |------------------|---------|
  | Content-Encoding | deflate |
  | Content-Encoding | gzip    |
* And I GET `/a`
* Then the header `Content-Encoding` is `deflate, gzip`

### Scenario: Accept-Encoding doesn't change what is returned

* Given the object `/a` contains `hello`
* When I GET `/a` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Accept-Encoding | gzip  |
* Then there is no header `Content-Encoding`
* And the body is `hello`

## Rule: Objects can be replaced and deleted

Replacing an object replaces all of it. Nothing is left of the old body and headers.

To find out about deletions, read the collection. See
[Deletions](../4_collections/deletions.feature.md).

That the old body is removed from the disk too is checked by
[`replaced_bodies_are_not_kept`](../../../src/store.rs).

### Scenario: PUT replaces an existing object

* Given the object `/a` contains `old`
* When I PUT `new` to `/a`
* Then the status is 204
* When I GET `/a`
* Then the body is `new`

### Scenario: Replacing an object replaces its headers too

* When I PUT `old` to `/a` with headers:
  | Header       | Value      |
  |--------------|------------|
  | Content-Type | text/plain |
* And I PUT `new` to `/a`
* And I GET `/a`
* Then there is no header `Content-Type`

### Scenario: DELETE removes an object

* Given the object `/a` contains `hello`
* When I DELETE `/a`
* Then the status is 204
* When I GET `/a`
* Then the status is 404

### Scenario: Deleting something that doesn't exist

* When I DELETE `/a`
* Then the status is 404

### Scenario: Deleting something twice

* Given the object `/a` contains `hello`
* When I DELETE `/a`
* And I DELETE `/a`
* Then the status is 404

## Rule: Objects don't affect each other

Paths look like a directory tree, but objects don't contain each other: both `/b` and `/b/1`
can exist, with or without the other.

Long random sequences of writes are compared with a much simpler model of the store in
[`behaves_like_a_simple_model`](../../../src/store.rs).

### Scenario: Several objects, some on top of others

* Given the object `/a` contains `1`
* And the object `/b` contains `2`
* And the object `/b/1` contains `3`
* And the object `/b/2` contains `4`
* Then GET `/a` returns `1`
* And GET `/b` returns `2`
* And GET `/b/1` returns `3`
* And GET `/b/2` returns `4`

### Scenario: Objects with equal bodies are separate

* Given the object `/a` contains `same`
* And the object `/b` contains `same`
* When I DELETE `/a`
* Then GET `/b` returns `same`
* When I DELETE `/b`
* And I GET `/b`
* Then the status is 404
