# Feature: Checksums

A checksum shows whether an object was damaged on its way. Clients can send one with an upload,
and ask for one when reading. stashdb follows [RFC 9530](https://www.rfc-editor.org/rfc/rfc9530),
and supports `sha-256` and `sha-512`.

```sh
digest=$(openssl dgst -sha256 -binary photo.jpg | base64)
curl -T photo.jpg http://127.0.0.1:3000/photo -H "Content-Digest: sha-256=:$digest:"
curl -i http://127.0.0.1:3000/photo -H 'Want-Content-Digest: sha-256=1'
```

The colons around the value are part of the format.

## Background:

* Given a running server

## Rule: An upload has to match its checksum

Otherwise the answer is `400`, and nothing is changed. `Content-Digest` is the checksum of the body
as it is sent, so compress first and calculate then. `Repr-Digest` means the same here.

This works for `POST` as well. Other algorithms are ignored as long as one of the two is there. If
there is none, the upload is refused, because the client would otherwise rely on a check that
never took place. See [`all_known_checksums_have_to_match`](../../../src/digest.rs).

### Scenario Outline: Uploading with a checksum

* When I PUT `hello` to `/a` with headers:
  | Header     | Value     |
  |------------|-----------|
  | \<header\> | \<value\> |
* Then the status is \<status\>

#### Examples:

| header         | value                                                  | status |
|----------------|--------------------------------------------------------|--------|
| Content-Digest | sha-256=:LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=: | 201    |
| Repr-Digest    | sha-256=:LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=: | 201    |
| Content-Digest | sha-256=:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=: | 400    |
| Content-Digest | sha-256=LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=   | 400    |
| Content-Digest | md5=:XUFAKrxLKna5cZ2REBfFkg==:                         | 400    |

### Scenario: A damaged upload changes nothing

* Given the object `/a` contains `old`
* When I PUT `hellp` to `/a` with headers:
  | Header         | Value                                                  |
  |----------------|--------------------------------------------------------|
  | Content-Digest | sha-256=:LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=: |
* Then the status is 400
* And GET `/a` returns `old`

## Rule: Clients can ask for a checksum

`Want-Content-Digest` and `Want-Repr-Digest` list algorithms with a number from 1 to 10, which says
how much the client likes each. The answer has the checksum of the body that is sent, with the
compression that it has. `HEAD` tells the same as `GET`.

The checksum is calculated for each request, from what is on the server's disk at that time.

### Scenario: Asking for a checksum

* Given the object `/a` contains `hello`
* When I GET `/a` with headers:
  | Header              | Value                |
  |---------------------|----------------------|
  | Want-Content-Digest | sha-256=5, sha-512=1 |
* Then the header `Content-Digest` is `sha-256=:LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=:`
* And the body is `hello`

### Scenario: Nobody has asked

* Given the object `/a` contains `hello`
* When I GET `/a`
* Then there is no header `Content-Digest`
* And there is no header `Repr-Digest`

### Scenario: HEAD has a checksum but no body

* Given the object `/a` contains `hello`
* When I HEAD `/a` with headers:
  | Header           | Value     |
  |------------------|-----------|
  | Want-Repr-Digest | sha-256=1 |
* Then the header `Repr-Digest` is `sha-256=:LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=:`
* And the header `Content-Length` is `5`
* And the body is empty

### Scenario Outline: The checksum is for what is sent

* When I PUT 1000000 bytes of text to `/a`
* And I GET `/a` with headers:
  | Header              | Value        |
  |---------------------|--------------|
  | Want-Content-Digest | sha-256=1    |
  | Accept-Encoding     | \<encoding\> |
* Then the checksum in `Content-Digest` is that of the body

#### Examples:

| encoding |
|----------|
| identity |
| gzip     |
| zstd     |

### Scenario: Feeds have checksums too

* Given the object `/a` contains `hello`
* When I GET `/` with headers:
  | Header           | Value     |
  |------------------|-----------|
  | Want-Repr-Digest | sha-256=1 |
* Then the header `Repr-Digest` is `sha-256=:LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=:`
