# Backlog

Features for later, in no particular order. `ARCHITECTURE.md` describes what there is.

## Access control and encryption for clients

TLS and bearer tokens at the address in `--listen`. The servers of a cluster can encrypt what they send
each other already.

## Metrics

## Backup

Copying the data while the server is running.

## Caching headers for objects

## CORS

A setting with the origins that may use stashdb from a browser. Answer `OPTIONS`, allow
the `Long-Poll` and conditional headers, and expose `Link`, `ETag`, `Revision`,
`Tombstone` and `Location`.
