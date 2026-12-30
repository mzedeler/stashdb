# Feature: Long polling

A reader at the end of a feed can wait for the next change instead of asking again and
again. With the header `Long-Poll: true`, the server doesn't answer until there is a change:

```sh
curl -i 'http://127.0.0.1:3000/notes/?lastRevision=7' -H 'Long-Poll: true'
```

A client that always sends the header and always follows the next link gets every change,
almost as soon as it happens.

## Background:

* Given a running server
* And the object `/c/a` contains `1`
* And I read the feed of `/c/` to the end
* And I long-poll the `next` link

## Rule: Any change in the collection ends the wait

The answer is the same as without `Long-Poll`.

### Scenario: A new object ends the wait

* Then the long-poll is still waiting
* When the object `/c/b` contains `2`
* Then the long-poll returns
* And the status is 200
* And the body is `2`
* And the `canonical` link is `/c/b`

### Scenario: A deletion ends the wait

* Then the long-poll is still waiting
* When I DELETE `/c/a`
* Then the long-poll returns
* And the status is 204
* And the header `Tombstone` is `/c/a`

### Scenario: A new collection ends the wait

The answer leads to the collection, not to the object in it.

* Then the long-poll is still waiting
* When the object `/c/b/d` contains `2`
* Then the long-poll returns
* And the status is 204
* And the `canonical` link is `/c/b/`
* And there is no header `Tombstone`

### Scenario: The end of a collection ends the wait

* Given the object `/c/b/d` contains `2`
* And I read the feed of `/c/` to the end
* When I long-poll the `next` link
* And I DELETE `/c/b/d`
* Then the long-poll returns
* And the status is 204
* And the header `Tombstone` is `/c/b/`

### Scenario: Changes elsewhere don't end the wait

* Given the object `/c/d/1` contains `1`
* And I read the feed of `/c/` to the end
* When I long-poll the `next` link
* And the object `/x` contains `2`
* And the object `/c/d/2` contains `3`
* Then the long-poll is still waiting
* When the object `/c/b` contains `4`
* Then the long-poll returns
* And the body is `4`

### Scenario: One change wakes every reader

* Given 20 readers long-poll the `next` link
* When the object `/c/b` contains `2`
* Then all 20 readers get `2`

## Rule: There is only a wait when there is nothing to tell

Changes can't slip through between two requests, because the next link says what the client
already has.

### Scenario: A change that has already happened is returned at once

* Given the object `/d/a` contains `1`
* When I long-poll `/d/`
* Then the long-poll returns
* And the body is `1`

### Scenario: Waiting in a collection that doesn't exist makes no sense

* When I long-poll `/d/`
* Then the long-poll returns
* And the status is 404

### Scenario: Readers only wait when they ask for it

* When I GET `/c/?lastRevision=2` with headers:
  | Header    | Value |
  |-----------|-------|
  | Long-Poll | false |
* Then the status is 204

## Rule: A wait can end without a change

After 50 seconds the server answers as at the end of the feed, because many proxies break
connections that are silent for a minute. It does the same when it is told to stop. Either
way the client just follows the next link again.

The same is checked with a shorter time in
[`a_long_poll_ends_when_nothing_happens`](../../../src/server.rs).

`@slow`

### Scenario: A reader is told to ask again when nothing happens for a long time

* Then the long-poll returns after about 50 seconds
* And the status is 204
* And there is no `canonical` link
* When the object `/c/b` contains `2`
* And I follow the `next` link
* Then the body is `2`

### Scenario: Stopping the server ends the wait

* Then the long-poll is still waiting
* When the server is told to stop
* Then the server has exited successfully
* And the long-poll returns
* And the status is 204
* And there is no `canonical` link

### Scenario: A crashed server doesn't make a reader miss anything

* When the server is killed and started again
* And the object `/c/b` contains `2`
* And I long-poll the `next` link
* Then the long-poll returns
* And the body is `2`
