# Feature: Reading a feed in streams

With a [feed](change_feed.feature.md), a client can only ask for the next change when it has the answer with the
link to it. So it spends most of the time waiting. If there is much to read, it can split the feed into streams,
and read all of them at the same time:

```sh
curl -i 'http://127.0.0.1:3000/notes/?streams=4'
```

The answer has no body, only headers:

| Header                              | Meaning                                                  |
|-------------------------------------|----------------------------------------------------------|
| `Link`, rel=first, title="stream 0" | where the first stream begins, and so on for each        |
| `Link`, rel=next                    | the feed of everything that comes after the streams      |
| `Max-Revision`                      | the last revision that the streams can have              |

1. Follow the link to each stream, and then its `next` links, until there is none.
2. When all streams have ended, go on with the `next` link of the first answer, as with any feed.

**When to use it:** for the first copy of a large collection, or after a `410`. The normal feed is simpler, and it is
enough for small collections and for keeping a copy up to date. There is nothing to gain when only a few changes
are new.

**How many streams:** as many as the requests that you want to make at the same time. 16 is a good start for a
program. With HTTP/1.1, which is what stashdb speaks, each stream needs a connection of its own. Browsers only open
about six to the same server, and the other streams would have to wait for those. So use fewer there, and leave some
for the rest of the page.

## Background:

* Given a running server

## Rule: Together, the streams have everything up to Max-Revision

Each change is in exactly one of them, no matter how many there are. That is checked with long random sequences
of writes in [`behaves_like_a_simple_model`](../../../src/store.rs).

### Scenario: Asking for streams

* Given the object `/a` contains `1`
* And the object `/b` contains `2`
* When I GET `/?streams=2`
* Then the status is 200
* And the body is empty
* And the header `Max-Revision` is `2`
* And the header `Cache-Control` is `no-store`
* When I read all streams to the end
* Then together, they had:
  | Path | Body |
  |------|------|
  | /a   | 1    |
  | /b   | 2    |

### Scenario Outline: Any number of streams

* Given 12 objects in `/c/`
* When I GET `/c/?streams=<count>`
* And I read all streams to the end
* Then together, they had all 12 objects in `/c/` in the order they were written

#### Examples:

| count |
|-------|
| 1     |
| 5     |
| 64    |

### Scenario: HEAD gives the links too

* Given the object `/a` contains `1`
* When I HEAD `/?streams=1`
* Then the status is 200
* And the header `Max-Revision` is `1`
* When I follow the `stream 0` link
* Then the body is `1`

## Rule: A stream ends without a next link

The answer is a `204`, like at the end of the feed. Nothing is ever added to a stream, so there is no point in
trying again. For the same reason, [`Long-Poll`](long_polling.feature.md) makes no difference.

### Scenario: Reading a stream to its end

* Given the object `/a` contains `1`
* When I GET `/?streams=1`
* And I follow the `stream 0` link
* Then the status is 200
* And the body is `1`
* And the `canonical` link is `/a`
* And the header `Revision` is `1`
* When I follow the `next` link
* Then the status is 204
* And there is no `canonical` link
* And there is no `next` link

### Scenario: Waiting at the end of a stream is useless

* Given the object `/a` contains `1`
* When I GET `/?streams=1`
* And I follow the `stream 0` link
* And I long-poll the `next` link
* Then the long-poll returns
* And the status is 204
* And there is no `next` link

### Scenario: There is nothing to read

* When I GET `/?streams=2`
* Then the status is 200
* And the header `Max-Revision` is `0`
* When I follow the `stream 0` link
* Then the status is 204
* And there is no `next` link
* When the object `/a` contains `1`
* And I GET `/?streams=2`
* And I read all streams to the end
* Then together, they had:
  | Path | Body |
  |------|------|
  | /a   | 1    |

## Rule: The order is that of the revisions

Often the order doesn't matter, and a client can store the objects as they come. If it does matter, put the streams
together again:

1. Get the next change of every stream.
2. Use the one with the lowest `Revision`, and get the next one from its stream.
3. Repeat that until all streams have ended.

To be fast, each stream should read ahead a little while the others catch up. A few objects are enough. Limit their
number, so that the client doesn't need much memory. The revisions are dealt out to the streams like cards, so none
of them gets far ahead or is much longer than the others, see
[`streams_are_about_equally_long`](../../../src/store.rs).

### Scenario: Revisions grow within a stream

* Given the object `/a` contains `1`
* And the object `/b` contains `2`
* When I GET `/?streams=1`
* And I follow the `stream 0` link
* Then the header `Revision` is `1`
* When I follow the `next` link
* Then the header `Revision` is `2`
* And the body is `2`

## Rule: What changes in the meantime comes after the streams

An object that changes gets a new revision, so it disappears from its stream. The feed behind the `next` link has it
instead. Nothing is missed, but a client only has the state from one moment when it has read that too.

### Scenario: An object is replaced before its stream gets to it

* Given the object `/a` contains `old`
* And the object `/b` contains `2`
* When I GET `/?streams=2`
* And the object `/a` contains `new`
* And I read all streams to the end
* Then together, they had:
  | Path | Body |
  |------|------|
  | /b   | 2    |
* When I follow the `next` link
* Then the body is `new`
* And the `canonical` link is `/a`

### Scenario: An object is deleted after it was read

* Given the object `/a` contains `1`
* And the object `/b` contains `2`
* When I GET `/?streams=2`
* And I read all streams to the end
* And I DELETE `/a`
* And I follow the `next` link
* Then the status is 204
* And the header `Tombstone` is `/a`

### Scenario: Something was deleted before

Like the feed, streams have the tombstones that there are.

* Given the object `/a` contains `1`
* When I DELETE `/a`
* And I GET `/?streams=1`
* And I follow the `stream 0` link
* Then the status is 204
* And the header `Tombstone` is `/a`

## Rule: A reader that is too slow has to begin again

[Old tombstones are removed](deletions.feature.md#rule-old-tombstones-are-removed). If that happens to one from
after the beginning, the client may have missed a deletion. All of its streams answer `410` then, and so does the
`next` link of the first answer. It is checked with random sequences in
[`readers_never_miss_a_deletion`](../../../src/store.rs).

### Scenario: A tombstone is removed while the streams are read

* Given a running server with `--keep-tombstones 1s`
* And the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* When I GET `/c/?streams=1`
* And I follow the `stream 0` link
* And I DELETE `/c/a`
* And 2 seconds pass
* And I follow the `next` link
* Then the status is 410
* And the `first` link is `/c/`

### Scenario: The tombstone was there from the beginning

* Given a running server with `--keep-tombstones 1s`
* And the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* When I DELETE `/c/a`
* And I GET `/c/?streams=1`
* And I follow the `stream 0` link
* Then the body is `2`
* When 2 seconds pass
* And I follow the `next` link
* Then the status is 204
* And there is no header `Tombstone`

### Scenario: The collection is gone, and comes back

* Given a running server with `--keep-tombstones 1s`
* And the object `/c/a` contains `1`
* When I GET `/c/?streams=1`
* And I DELETE `/c/a`
* And 2 seconds pass
* And I follow the `stream 0` link
* Then the status is 404
* When the object `/c/b` contains `2`
* And I follow the `stream 0` link
* Then the status is 410

## Rule: There can be 1 to 64 streams

More links would make the answer too long. `streams` can't be used together with the parameters of other links.

### Scenario Outline: Requests that don't make sense

* Given the object `/c/a` contains `1`
* When I GET `/c/?<parameters>`
* Then the status is 400

#### Examples:

| parameters                                  |
|---------------------------------------------|
| streams=0                                   |
| streams=65                                  |
| streams=x                                   |
| streams                                     |
| streams=4&lastRevision=1                    |
| stream=1&begun=1                            |
| streams=4&stream=1                          |
| streams=4&stream=4&begun=1                  |

### Scenario: POST has no streams

* When I POST `1` to `/c/?streams=4`
* Then the status is 400

### Scenario: A collection that doesn't exist

* When I GET `/c/?streams=4`
* Then the status is 404
