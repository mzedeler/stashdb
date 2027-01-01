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

## A script that builds a release

The release notes promise a Linux binary that works with glibc 2.34, such as on Ubuntu 22.04. Built on a
newer system it needs a newer glibc, and nothing warns about that. So far, releases are built by hand.

The script should:

- build in an `ubuntu:22.04` container with `--locked`, and the source mounted read-only,
- fail if the binary needs a glibc newer than 2.34,
- start the binary there, and check that a `PUT` and a `GET` work,
- pack it with `stash` and `LICENSE` as `stashdb-<version>-x86_64-linux.tar.gz`.

Tagging, pushing and publishing stay manual. A short text should list these steps.
