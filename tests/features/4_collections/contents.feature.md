# Feature: What a collection contains

A path that ends in `/` is a collection. It is like a directory, and contains the objects and
collections directly below it: `/a/b` and `/a/c/` are in `/a/`, but `/a/c/d` is not.

Collections are not created or deleted. They follow from the objects that are stored.

- `GET` returns the changes, see [The change feed](change_feed.feature.md).
- `POST` adds an object, see [Adding objects to a collection](adding_objects.feature.md).

There is no way to get all names at once. A client that only needs the paths, and not the objects, can read
the changes with `HEAD`.

## Background:

* Given a running server

## Rule: A collection contains its immediate children only

What is further down has a collection of its own.

### Scenario: Grandchildren are not included

* Given the object `/a` contains `1`
* And the object `/b/c` contains `2`
* And the object `/b/d/e` contains `3`
* Then the feed of `/` is:
  | Path | Body |
  |------|------|
  | /a   | 1    |
  | /b/  |      |
* And the feed of `/b/` is:
  | Path  | Body |
  |-------|------|
  | /b/c  | 2    |
  | /b/d/ |      |

### Scenario: Other collections are not included

* Given the object `/a/1` contains `1`
* And the object `/b/1` contains `2`
* And the object `/ab/1` contains `3`
* Then the feed of `/a/` is:
  | Path | Body |
  |------|------|
  | /a/1 | 1    |

## Rule: Collections come with their first object, and go with their last one

There is no need to create `/a/` and `/a/b/` before storing `/a/b/c`: they come into being with it. When
the last object in them is deleted, directly or further down, they are gone too.

Collections that come and go are in the feed of the collection above them, so clients can discover
them. See [The change feed](change_feed.feature.md).

### Scenario: Storing something deep down

* Given the object `/a/b/c` contains `1`
* Then GET `/a/b/` returns `1`
* And the feed of `/a/` is:
  | Path  | Body |
  |-------|------|
  | /a/b/ |      |
* And the feed of `/` is:
  | Path | Body |
  |------|------|
  | /a/  |      |

### Scenario: A collection is gone when its last object is

* Given the object `/a/b/c` contains `1`
* And the object `/a/d` contains `2`
* And I read the feed of `/a/` to the end
* When I DELETE `/a/b/c`
* And I follow the `next` link
* Then the header `Tombstone` is `/a/b/`
* When I read the feed of `/` to the end
* And I DELETE `/a/d`
* And I follow the `next` link
* Then the header `Tombstone` is `/a/`

### Scenario: A collection that never had children

* Given the object `/b` contains `1`
* When I GET `/a/`
* Then the status is 404
* When I GET `/b/`
* Then the status is 404

### Scenario: The root exists from the start

* When I GET `/`
* Then the status is 204
* When the object `/a` contains `1`
* And I follow the `next` link
* Then the body is `1`

## Rule: A name is either an object or a collection

As in a file system, `/a` and `/a/` can't exist at the same time. Whatever comes second is refused with
`409`, and the answer says what is in the way. Delete that first. This way, everything can be copied to
a directory of files.

The conflict is found before conditions such as `If-None-Match` are looked at.

### Scenario: There can't be anything below an object

* Given the object `/a` contains `1`
* When I PUT `2` to `/a/b`
* Then the status is 409
* And the body contains `/a is an object`
* When I PUT `2` to `/a/b/c`
* Then the status is 409
* When I GET `/a/`
* Then the status is 404
* And GET `/a` returns `1`

### Scenario: There can't be an object with the name of a collection

* Given the object `/a/b/c` contains `1`
* When I PUT `2` to `/a/b`
* Then the status is 409
* And the body contains `There is a collection /a/b/`
* When I PUT `2` to `/a`
* Then the status is 409
* When I GET `/a`
* Then the status is 404
* And GET `/a/b/c` returns `1`

### Scenario: Conditions don't matter when there is a conflict

* Given the object `/a/b` contains `1`
* When I PUT `2` to `/a` with headers:
  | Header   | Value |
  |----------|-------|
  | If-Match | *     |
* Then the status is 409
* When I PUT `2` to `/a/b/c` with headers:
  | Header        | Value |
  |---------------|-------|
  | If-None-Match | *     |
* Then the status is 409

### Scenario: POST needs a collection too

A refused request doesn't use up its [`Idempotency-Key`](repeating_a_post.feature.md).

* Given the object `/a` contains `1`
* When I POST `2` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* Then the status is 409
* When I DELETE `/a`
* And I POST `2` to `/a/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Idempotency-Key | k1    |
* Then the status is 201
* When I follow the `canonical` link
* Then the body is `2`

### Scenario: An object becomes a collection, and an object again

* Given the object `/a` contains `1`
* When I DELETE `/a`
* And I PUT `2` to `/a/b`
* Then the status is 201
* When I DELETE `/a/b`
* And I PUT `3` to `/a`
* Then the status is 201
* And GET `/a` returns `3`

### Scenario: Similar names are not in the way

* Given the object `/a/b` contains `1`
* When I PUT `2` to `/a/bc`
* Then the status is 201
* When I PUT `3` to `/a-`
* Then the status is 201

## Rule: Collections can't be replaced or deleted as a whole

Delete the objects in it instead, one by one.

### Scenario Outline: Unsupported methods

* Given the object `/a/b` contains `1`
* When I \<request\>
* Then the status is 405
* And the header `Allow` is `GET, HEAD, POST`
* And GET `/a/b` returns `1`

#### Examples:

| request          |
|------------------|
| PUT "x" to "/a/" |
| DELETE "/a/"     |
| PATCH "/a/"      |

## Rule: Unknown query parameters are refused

Clients may use [`streams`](streams.feature.md). The others are those in the links of a feed, and clients
don't make them up. Anything else gets `400`. If it was ignored, a typo like `?lastrevision=7` would begin the
feed again without a warning. `POST` takes no parameters at all.

For objects, the query string is ignored, see [Reading objects](../2_objects/reading.feature.md).

### Scenario Outline: Parameters that don't exist

* Given the object `/c/a` contains `1`
* When I \<request\>
* Then the status is 400
* And the body contains `Unknown parameter: <name>`

#### Examples:

| request                                | name         |
|----------------------------------------|--------------|
| GET "/c/?unknown=1"                    | unknown      |
| GET "/c/?lastrevision=7"               | lastrevision |
| GET "/c/?lastRevision=1&unknown"       | unknown      |
| GET "/c/?list"                         | list         |
| POST "2" to "/c/?unknown=1"            | unknown      |
| POST "2" to "/c/?lastRevision=1"       | lastRevision |

### Scenario: HEAD refuses them too

* When I HEAD `/?unknown=1`
* Then the status is 400

### Scenario: A refused POST stores nothing

* When I POST `1` to `/c/?unknown=1`
* Then the status is 400
* When I GET `/c/`
* Then the status is 404

### Scenario: An empty query is no parameter

* Given the object `/a` contains `1`
* Then GET `/?` returns `1`
