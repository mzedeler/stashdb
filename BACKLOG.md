# Backlog

Features for later, in no particular order. `ARCHITECTURE.md` describes what there is.

## Access control and encryption for clients

TLS and bearer tokens at the address in `--listen`. The servers of a cluster can encrypt what they send
each other already.

## Metrics

## Backup

Copying the data while the server is running.

## Caching headers for objects

## Objects that expire

`PUT` and `POST` with `TTL: 3600` store an object for an hour. `TTL` is a request header from RFC 8030, in
seconds. Responses with the object tell the time in `Sunset`, from RFC 8594. `Expires` and `Cache-Control`
don't fit, because they are about copies in caches.

- Expiry is a deletion like any other, with a tombstone. The leader proposes it, as for old tombstones, so an
  object can still be there shortly after `Sunset`.
- Every `PUT` sets the lifetime again. Without `TTL`, the object stays.
- `TTL: 0` and values that can't be understood get `400`.
- With conditional requests, this makes locks that release themselves.

To decide: whether a new `TTL` changes the `ETag` (probably not), and what to do about the tombstones of
many objects with a short life. The format of the data changes, so this needs a new major version.

## Other ways to read and query collections

Version 4 has no listings any more, only the feed. To be designed together:

- listing and querying what is in a collection,
- following only what is new, without reading what is there already. Up to version 3, listings had a link with
  `rel=monitor` for that, which led to the changes since. The beginning of a feed could have one too. The
  server knows that position already, because it is what `begun` in the `next` links says.

## Prefer: wait for long polling

`Prefer: wait=25`, from RFC 7240, would be a standard way to ask for long polling, where the client says how long
it can wait. More than 50 seconds are shortened to 50, and `Preference-Applied` tells the time that counts.
`Long-Poll: true` means the same as `wait=50`, and can go in a later major version.

## CORS

A setting with the origins that may use stashdb from a browser. Answer `OPTIONS`, allow
the `Long-Poll` and conditional headers, and expose `Link`, `ETag`, `Revision`,
`Tombstone` and `Location`.
