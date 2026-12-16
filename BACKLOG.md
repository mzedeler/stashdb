# Backlog

Features for later, in no particular order. None of them has a place in `PLAN.md` yet.

## Body checksums

Let clients send a checksum with an upload (`Content-Digest`, RFC 9530), and refuse the
upload if it doesn't match the body. Return checksums on request.

## Content encoding

Respect `Accept-Encoding`. Today an object stored as gzip is sent as gzip even to clients
that refuse it, such as Python's `urllib`, which sends `Accept-Encoding: identity`.

- Clients that accept the stored encoding, or don't say, still get exactly what was PUT.
- For clients that refuse it, decode gzip and deflate. Answer `406` for encodings that
  can't be decoded.
- Decoded responses need their own ETag and `Vary: Accept-Encoding`. `If-Match` must
  accept either ETag.
- Don't compress objects that were stored uncompressed.

## Date conditions

Support `If-Modified-Since` and `If-Unmodified-Since`. Today they are ignored, so a `PUT`
with `If-Unmodified-Since` overwrites newer data without warning. ETag conditions win when
both are sent. Evaluate them when the write is applied, like the ETag conditions.

## Idempotency-Key

Repeating a `POST` after a timeout creates a second object. With the same
`Idempotency-Key`, return the first result instead. Keys must be part of the replicated
state, to work across a failover, and need to expire.

## CORS

A setting with the origins that may use stashdb from a browser. Answer `OPTIONS`, allow
the `Long-Poll` and conditional headers, and expose `Link`, `ETag`, `Revision`,
`Tombstone` and `Location`.
