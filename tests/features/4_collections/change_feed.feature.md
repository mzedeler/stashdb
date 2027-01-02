# Feature: The change feed

`GET` of a collection returns its changes, one per request and oldest first. With it, a
client can make a copy of a collection and keep it up to date. There is no separate way to
do the first copy: an empty client just starts from the beginning.

Most responses describe one object, with the same body and headers as a `GET` of the object
itself. Others tell that there is a collection, see below. They add:

| Header                | Meaning                                           |
|-----------------------|---------------------------------------------------|
| `Link`, rel=canonical | the path of the object or collection              |
| `Link`, rel=next      | where to find the following change                |
| `Revision`            | the number of this change                         |
| `Tombstone`           | this path is gone                                 |

At the end of the feed the status is `204`, and there is no canonical link. The client keeps
the next link and tries it again later, or waits with [Long
polling](long_polling.feature.md).

A client that reads many changes can do that faster in several [streams](streams.feature.md).

## Background:

* Given a running server

## Rule: The next link leads through all changes

Clients should follow the links instead of making them up, because they may look different
in the future.

### Scenario: The first change

* Given the object `/a` contains `1`
* And the object `/b` contains `2`
* When I GET `/`
* Then the status is 200
* And the body is `1`
* And the `canonical` link is `/a`
* And there is a header `Revision`

### Scenario: Following the next link to the end

* Given the object `/a` contains `1`
* And the object `/b` contains `2`
* When I GET `/`
* And I follow the `next` link
* Then the status is 200
* And the body is `2`
* And the `canonical` link is `/b`
* When I follow the `next` link
* Then the status is 204
* And there is no `canonical` link

### Scenario: The end of the feed can be retried

* Given the object `/a` contains `1`
* When I read the feed of `/` to the end
* And the object `/b` contains `2`
* And I follow the `next` link
* Then the body is `2`
* And the `canonical` link is `/b`

### Scenario: The feed returns an object's own headers

* When I PUT `{}` to `/a` with headers:
  | Header       | Value            |
  |--------------|------------------|
  | Content-Type | application/json |
* And I GET `/`
* Then the header `Content-Type` is `application/json`

### Scenario: HEAD describes a change without its body

* Given the object `/a` contains `1`
* When I HEAD `/`
* Then the status is 200
* And the `canonical` link is `/a`
* And the body is empty

### Scenario: Posted objects appear in the feed

* When I POST `1` to `/a/`
* And I POST `2` to `/a/`
* And I GET `/a/`
* Then the body is `1`
* When I follow the `next` link
* Then the body is `2`

## Rule: Collections are announced where they are

When a collection comes into being, the feed of the one above it says so: a `204` with the path of the
collection in the canonical link. That is how a client discovers everything there is. It begins with `/`,
and follows the feed of each collection that it learns about.

What happens inside of the collection is only in its own feed. When the collection is gone, there is a
[tombstone](deletions.feature.md) for it.

These three have the status `204`:

| Meaning                | Canonical link            | `Tombstone` |
|------------------------|---------------------------|-------------|
| there is a collection  | its path, ending in `/`   | no          |
| something is gone      | its path                  | yes         |
| the end of the feed    | no                        | no          |

### Scenario: Discovering a collection

* Given the object `/a/b/c` contains `1`
* When I GET `/a/`
* Then the status is 204
* And the `canonical` link is `/a/b/`
* And there is no header `Tombstone`
* And there is a header `Revision`
* When I follow the `canonical` link
* Then the body is `1`
* And the `canonical` link is `/a/b/c`

### Scenario: Changes inside of a collection are not announced

* Given the object `/a/b/c` contains `1`
* When I read the feed of `/a/` to the end
* And the object `/a/b/d` contains `2`
* And I DELETE `/a/b/c`
* And I follow the `next` link
* Then the status is 204
* And there is no `canonical` link

## Rule: Every object appears once, at its latest change

The feed is not a history. When an object changes, it moves to the end, and the old version
is gone. A client that is far behind therefore never reads more than there is.

The order is checked with long random sequences of writes in
[`behaves_like_a_simple_model`](../../../src/store.rs).

### Scenario: A replaced object appears once, at its latest revision

* Given the object `/a` contains `old`
* And the object `/b` contains `other`
* And the object `/a` contains `new`
* Then the feed of `/` is:
  | Path | Body  |
  |------|-------|
  | /b   | other |
  | /a   | new   |

### Scenario: Order is kept beyond ten changes

* Given 12 objects in `/c/`
* Then the feed of `/c/` lists all 12 objects in the order they were written

## Rule: Revisions only grow

Every change gets a number higher than all earlier ones, anywhere on the server. The numbers
in one collection have gaps, because changes elsewhere use numbers too.

Revisions survive a restart. A client can stay away and carry on from its next link later, until
[old tombstones are removed](deletions.feature.md).

### Scenario: Every change gets a higher revision

* Given the object `/a` contains `1`
* When I GET `/`
* And I remember the header `Revision`
* And the object `/a` contains `2`
* And I GET `/`
* Then the header `Revision` is higher than the one I remember
* When I remember the header `Revision`
* And I DELETE `/a`
* And I GET `/`
* Then the header `Revision` is higher than the one I remember

### Scenario Outline: A reader continues where it left off

* Given the object `/a` contains `1`
* And the object `/b` contains `2`
* When I read the feed of `/` to the end
* And the server is \<stopped\>
* And the object `/c` contains `3`
* And I follow the `next` link
* Then the body is `3`
* And the `canonical` link is `/c`

#### Examples:

| stopped                  |
|--------------------------|
| restarted                |
| killed and started again |

## Rule: Details of the requests

Feeds are never cached, because an old answer could hide a change. [Unknown parameters are
refused](contents.feature.md#rule-unknown-query-parameters-are-refused).

### Scenario: Feeds are not cached

* When I GET `/`
* Then the header `Cache-Control` is `no-store`

### Scenario Outline: A revision that isn't a number

* When I GET `/?lastRevision=<value>`
* Then the status is 400

#### Examples:

| value |
|-------|
| x     |
| -1    |
|       |
