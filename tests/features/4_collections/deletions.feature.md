# Feature: Deletions

A reader must also learn that an object is gone. A deleted object therefore stays in the
feed as a *tombstone*: a `204` with a `Tombstone` header that has the path.

The end of the feed is also a `204`, but without `Tombstone` and without a canonical link.

Tombstones are removed after 30 days, so that they don't pile up.

## Background:

* Given a running server

## Rule: Deleted objects leave a tombstone

A deletion is a change like any other: it gets a revision, and comes last in the feed. There
is either an object or a tombstone for a path, never both.

### Scenario: A reader learns about a deletion

* Given the object `/a` contains `1`
* When I GET `/`
* And I DELETE `/a`
* And I follow the `next` link
* Then the status is 204
* And the header `Tombstone` is `/a`
* And the `canonical` link is `/a`

### Scenario: A revived object has no tombstone

* Given the object `/a` contains `old`
* When I DELETE `/a`
* And I PUT `new` to `/a`
* Then the feed of `/` is:
  | Path | Body |
  |------|------|
  | /a   | new  |

### Scenario: A deletion after more than ten changes comes last

* Given 12 objects in `/c/`
* When I read the feed of `/c/` to the end
* And I DELETE `/c/1`
* And I follow the `next` link
* Then the header `Tombstone` is `/c/1`

### Scenario: Deleting something that doesn't exist leaves no tombstone

* Given the object `/a` contains `1`
* And I read the feed of `/` to the end
* When I DELETE `/b`
* And I follow the `next` link
* Then the status is 204
* And there is no header `Tombstone`

## Rule: Collections leave a tombstone too

A collection is gone when nothing is left in it. The feed of the one above it tells.

### Scenario: The last object is deleted

* Given the object `/a/b/c` contains `1`
* And the object `/a/d` contains `2`
* When I read the feed of `/a/` to the end
* And I DELETE `/a/b/c`
* And I follow the `next` link
* Then the status is 204
* And the header `Tombstone` is `/a/b/`
* And the `canonical` link is `/a/b/`

### Scenario: A collection comes back

* Given the object `/a/b/c` contains `1`
* When I DELETE `/a/b/c`
* And the object `/a/b/d` contains `2`
* Then the feed of `/a/` is:
  | Path  | Body |
  |-------|------|
  | /a/b/ |      |

## Rule: The feed of a collection stays longer than its objects

Otherwise its readers would miss the last deletions. It can be read until its last tombstone is
removed, even if there is an object with the name of the collection by then.

### Scenario: The feed can still be read when everything has been deleted

* Given the object `/c/a` contains `1`
* When I DELETE `/c/a`
* And I GET `/c/`
* Then the status is 204
* And the header `Tombstone` is `/c/a`
* When I GET `/c/?list`
* Then the status is 200
* And the body is the JSON:
  ```json
  {}
  ```

### Scenario: An object has taken the name of the collection

* Given the object `/c/a` contains `1`
* When I read the feed of `/c/` to the end
* And I DELETE `/c/a`
* And I PUT `2` to `/c`
* Then the status is 201
* When I follow the `next` link
* Then the status is 204
* And the header `Tombstone` is `/c/a`

## Rule: Old tombstones are removed

`--keep-tombstones` says when: a number with `s`, `m`, `h` or `d`, like `12h`, or `forever`.
Choose more than the longest time that a client can be away.

A client that was away for longer may have missed a deletion. It gets `410`, and a link with
`rel=first` to the beginning of the feed. It should read the feed from there to the end, and
then remove the objects of its copy that it hasn't come across.

Clients that have read everything, and those that are just beginning, notice nothing. That is
checked with long random sequences in [`readers_never_miss_a_deletion`](../../../src/store.rs).

In a cluster, the setting of the server that leads counts. Give all servers the same.

### Scenario: A reader that was away for too long

* Given a running server with `--keep-tombstones 1s`
* And the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* When I read the feed of `/c/` to the end
* And I DELETE `/c/a`
* And 2 seconds pass
* And I follow the `next` link
* Then the status is 410
* And the `first` link is `/c/`
* When I follow the `first` link
* Then the body is `2`
* When I follow the `next` link
* Then the status is 204
* And there is no header `Tombstone`

### Scenario: There are new objects before the missing tombstone

The reader is told at once. If it got the new objects first, nothing would be left at the end of
the feed to warn it.

* Given a running server with `--keep-tombstones 1s`
* And the object `/c/a` contains `1`
* When I read the feed of `/c/` to the end
* And the object `/c/b` contains `2`
* And the object `/c/c` contains `3`
* And I DELETE `/c/a`
* And 2 seconds pass
* And I follow the `next` link
* Then the status is 410
* When I follow the `first` link
* Then the body is `2`
* When I follow the `next` link
* Then the body is `3`
* When I follow the `next` link
* Then the status is 204
* And there is no header `Tombstone`

### Scenario: A reader that knows about the deletion

* Given a running server with `--keep-tombstones 1s`
* And the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* When I DELETE `/c/a`
* And I read the feed of `/c/` to the end
* And 2 seconds pass
* And the object `/c/c` contains `3`
* And I follow the `next` link
* Then the body is `3`

### Scenario: The feed disappears with its last tombstone

* Given a running server with `--keep-tombstones 1s`
* And the object `/c/a` contains `1`
* When I read the feed of `/c/` to the end
* And I DELETE `/c/a`
* And 2 seconds pass
* And I follow the `next` link
* Then the status is 404
* When the object `/c/b` contains `2`
* And I GET `/c/`
* Then the body is `2`

### Scenario: The time has to make sense

* When I try to start the server with `--keep-tombstones soon`
* Then the server has exited with an error mentioning `isn't like 90s`
