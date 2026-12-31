# Feature: Compression

stashdb stores objects compressed, and returns them in a form that the client understands.
Most clients don't have to do anything about it.

```sh
curl http://127.0.0.1:3000/a                  # exactly what was PUT
curl --compressed http://127.0.0.1:3000/a     # the same, but less to transfer
```

The supported encodings are `gzip`, `deflate`, `br` (Brotli) and `zstd`.

## Background:

* Given a running server

## Rule: Clients that don't say what they accept get exactly what was PUT

Simple clients don't send `Accept-Encoding`, and many of them can't decompress. They get the
body, byte for byte, as it was uploaded: plain if it was plain, and gzip if it was gzip.

### Scenario: Uploaded without compression

* When I PUT 100000 bytes of text to `/a`
* And I GET `/a`
* Then the body is exactly what I sent
* And there is no header `Content-Encoding`
* And the header `Content-Length` is `100000`

### Scenario Outline: Uploaded with compression

* When I PUT 100000 bytes of text to `/a` as `<encoding>`
* And I GET `/a`
* Then the body is byte for byte what I sent
* And the header `Content-Encoding` is `<encoding>`

#### Examples:

| encoding |
|----------|
| gzip     |
| deflate  |
| br       |
| zstd     |

## Rule: Objects are compressed when they arrive

A body without `Content-Encoding` is compressed with gzip, which nearly all clients accept. If
that saves less than a tenth, as for images or very short texts, it is stored as it is.

A body that is already compressed is left alone. An object that is returned as it is stored
costs the server nothing to prepare.

### Scenario: A client that accepts gzip gets what is stored

* When I PUT 100000 bytes of text to `/a`
* And I GET `/a` with headers:
  | Header          | Value             |
  |-----------------|-------------------|
  | Accept-Encoding | gzip, deflate, br |
* Then the header `Content-Encoding` is `gzip`
* And the body is the text, compressed with `gzip`

### Scenario: The uploaded compression is kept

* When I PUT 100000 bytes of text to `/a` as `br`
* And I GET `/a` with headers:
  | Header          | Value             |
  |-----------------|-------------------|
  | Accept-Encoding | gzip, deflate, br |
* Then the header `Content-Encoding` is `br`
* And the body is byte for byte what I sent

### Scenario: A short text isn't compressed

* Given the object `/a` contains `hello`
* When I GET `/a` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Accept-Encoding | gzip  |
* Then there is no header `Content-Encoding`
* And the body is `hello`

## Rule: Otherwise the body is converted

If the client doesn't accept the stored encoding, it gets the one that it likes best of those
we support. `q` says how much it likes each, and `q=0` refuses one. When it likes several
equally well, the order is `zstd`, `br`, `gzip`, `deflate`.

Converting is work that is done again for every request. Nothing is kept. Responses that are
converted to another compression often have no `Content-Length`, because it isn't known until the
end.

More examples are in [`the_best_acceptable_coding_is_chosen`](../../../src/coding.rs).

### Scenario Outline: A text that is stored as gzip

* When I PUT 1000000 bytes of text to `/a`
* And I GET `/a` with headers:
  | Header          | Value      |
  |-----------------|------------|
  | Accept-Encoding | \<accept\> |
* Then the status is 200
* And the header `Content-Encoding` is `<encoding>`
* And the body is the text, compressed with `<encoding>`

#### Examples:

| accept            | encoding |
|-------------------|----------|
| br                | br       |
| zstd              | zstd     |
| deflate           | deflate  |
| br;q=0.5, deflate | deflate  |
| deflate, br       | br       |
| gzip;q=0, *       | zstd     |
| *                 | gzip     |

### Scenario Outline: From compressed to plain

* When I PUT 1000000 bytes of text to `/a` as `zstd`
* And I GET `/a` with headers:
  | Header          | Value      |
  |-----------------|------------|
  | Accept-Encoding | \<accept\> |
* Then the body is exactly what I sent
* And there is no header `Content-Encoding`
* And the header `Content-Length` is `1000000`

#### Examples:

| accept          |
|-----------------|
| identity        |
| compress        |
| identity, *;q=0 |

### Scenario: The client refuses everything

* Given the object `/a` contains `hello`
* When I GET `/a` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Accept-Encoding | *;q=0 |
* Then the status is 406

### Scenario: Feeds follow the same rules

* When I PUT 100000 bytes of text to `/a`
* And I GET `/` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Accept-Encoding | br    |
* Then the header `Content-Encoding` is `br`
* And the body is the text, compressed with `br`

### Scenario: HEAD tells the same as GET

* When I PUT 100000 bytes of text to `/a`
* And I HEAD `/a` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Accept-Encoding | br    |
* Then the header `Content-Encoding` is `br`
* And the body is empty

## Rule: Every encoding has its own ETag

They are different bytes, so they can't share a strong ETag. But they are the same version of the
object: `If-Match` accepts any of them, and so does `If-None-Match` when writing.

For `If-Match`, this goes beyond HTTP on purpose. [RFC
9110](https://www.rfc-editor.org/rfc/rfc9110#section-13.1.1) only lets it match the ETag of the
encoding that the request selects. But the condition is there to protect changes that the client
hasn't seen, and another encoding isn't a change.

When reading, `If-None-Match` only gives `304` if the client would get the same bytes.

### Scenario: Reading with compression, and then replacing

* When I PUT 100000 bytes of text to `/a`
* And I remember the ETag
* And I GET `/a` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Accept-Encoding | gzip  |
* Then the ETag is not the one I remember
* And the ETag is strong
* When I remember the ETag
* And I PUT `new` to `/a` with headers:
  | Header   | Value  |
  |----------|--------|
  | If-Match | {etag} |
* Then the status is 204

### Scenario Outline: Any encoding's ETag can be used to replace

* When I PUT 100000 bytes of text to `/a` as `<stored>`
* And I GET `/a` with headers:
  | Header          | Value    |
  |-----------------|----------|
  | Accept-Encoding | \<read\> |
* And I remember the ETag
* And I PUT `new` to `/a` with headers:
  | Header   | Value  |
  |----------|--------|
  | If-Match | {etag} |
* Then the status is 204

#### Examples:

| stored | read     |
|--------|----------|
| br     | gzip     |
| zstd   | identity |
| gzip   | br       |

### Scenario: Asking again with the same Accept-Encoding

* When I PUT 100000 bytes of text to `/a`
* And I GET `/a` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Accept-Encoding | br    |
* And I remember the ETag
* And I GET `/a` with headers:
  | Header          | Value  |
  |-----------------|--------|
  | Accept-Encoding | br     |
  | If-None-Match   | {etag} |
* Then the status is 304
* And the ETag is the one I remember
* When I GET `/a` with headers:
  | Header        | Value  |
  |---------------|--------|
  | If-None-Match | {etag} |
* Then the status is 200
* And the body is exactly what I sent

### Scenario: If-Match with the ETag of another encoding, when reading

* When I PUT 100000 bytes of text to `/a`
* And I GET `/a` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Accept-Encoding | br    |
* And I remember the ETag
* And I GET `/a` with headers:
  | Header          | Value  |
  |-----------------|--------|
  | Accept-Encoding | gzip   |
  | If-Match        | {etag} |
* Then the status is 200
* And the header `Content-Encoding` is `gzip`

### Scenario: If-None-Match with the ETag of another encoding, when writing

* When I PUT 100000 bytes of text to `/a`
* And I GET `/a` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Accept-Encoding | br    |
* And I remember the ETag
* And I PUT `new` to `/a` with headers:
  | Header        | Value  |
  |---------------|--------|
  | If-None-Match | {etag} |
* Then the status is 412
* When I GET `/a`
* Then the body is exactly what I sent

### Scenario Outline: Writing with the compressed ETag of an older version

* When I PUT 100000 bytes of text to `/a`
* And I GET `/a` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Accept-Encoding | br    |
* And I remember the ETag
* And I PUT `theirs` to `/a`
* And I PUT `mine` to `/a` with headers:
  | Header     | Value  |
  |------------|--------|
  | \<header\> | {etag} |
* Then the status is \<status\>
* And GET `/a` returns `<body>`

#### Examples:

| header        | status | body   |
|---------------|--------|--------|
| If-Match      | 412    | theirs |
| If-None-Match | 204    | mine   |

## Rule: Caches are told to keep the encodings apart

Every response with an object has `Vary: Accept-Encoding`, also if it isn't compressed. Otherwise a
cache could give a compressed body to a client that can't read it. It is there as well when the
body is missing, as for `HEAD`, `304` and `406`.

### Scenario Outline: Whatever the client accepts

* When I PUT 100000 bytes of text to `/a`
* And I \<request\> with headers:
  | Header          | Value      |
  |-----------------|------------|
  | Accept-Encoding | \<accept\> |
* Then the status is \<status\>
* And the header `Vary` is `Accept-Encoding`

#### Examples:

| request   | accept   | status |
|-----------|----------|--------|
| GET "/a"  | gzip     | 200    |
| GET "/a"  | br       | 200    |
| GET "/a"  | identity | 200    |
| GET "/a"  | *;q=0    | 406    |
| HEAD "/a" | br       | 200    |
| GET "/"   | br       | 200    |
| GET "/"   | identity | 200    |

### Scenario Outline: The client doesn't say what it accepts

* Given the object `/a` contains `hello`
* When I \<request\>
* Then the status is 200
* And there is no header `Content-Encoding`
* And the header `Vary` is `Accept-Encoding`

#### Examples:

| request   |
|-----------|
| GET "/a"  |
| HEAD "/a" |
| GET "/"   |

### Scenario: Nothing has changed

* When I PUT `hello` to `/a`
* And I remember the ETag
* And I GET `/a` with headers:
  | Header        | Value  |
  |---------------|--------|
  | If-None-Match | {etag} |
* Then the status is 304
* And the header `Vary` is `Accept-Encoding`

## Rule: A compressed upload has to be what it says

Otherwise it couldn't be converted for anybody. A body that can't be decompressed gets `400`.

The size limit is also for the object without compression. So it makes no difference for what can
be stored, and a small body can't turn into a huge one.

### Scenario: A body that isn't gzip

* When I PUT `hello` to `/a` with headers:
  | Header           | Value |
  |------------------|-------|
  | Content-Encoding | gzip  |
* Then the status is 400

### Scenario: Too large without compression

* Given a running server with `--max-object-size 1000`
* When I PUT 1000 bytes of text to `/a` as `gzip`
* Then the status is 201
* When I PUT 1001 bytes of text to `/a` as `gzip`
* Then the status is 413

## Rule: Other encodings are returned as they are

That goes for encodings that stashdb doesn't know, and for several on top of each other. They
aren't checked. A client that doesn't accept them gets `406`.

Such an object is only available in one form, so it has only one ETag: the one that `PUT` returned.

### Scenario: Several encodings come back in the same order

* When I PUT `hello` to `/a` with headers:
  | Header           | Value    |
  |------------------|----------|
  | Content-Encoding | compress |
  | Content-Encoding | gzip     |
* And I GET `/a`
* Then the header `Content-Encoding` is `compress, gzip`
* And the body is `hello`
* When I GET `/a` with headers:
  | Header          | Value |
  |-----------------|-------|
  | Accept-Encoding | gzip  |
* Then the status is 406

### Scenario: The ETag is the same for everybody who can read it

* When I PUT `hello` to `/a` with headers:
  | Header           | Value          |
  |------------------|----------------|
  | Content-Encoding | compress, gzip |
* And I remember the ETag
* And I GET `/a`
* Then the ETag is the one I remember
* When I GET `/a` with headers:
  | Header          | Value          |
  |-----------------|----------------|
  | Accept-Encoding | gzip, compress |
* Then the status is 200
* And the ETag is the one I remember
* And the ETag is strong

### Scenario Outline: Conditions work as usual

* When I PUT `hello` to `/a` with headers:
  | Header           | Value          |
  |------------------|----------------|
  | Content-Encoding | compress, gzip |
* And I remember the ETag
* And I \<request\> with headers:
  | Header          | Value          |
  |-----------------|----------------|
  | Accept-Encoding | \<accept\>     |
  | \<header\>      | {etag}         |
* Then the status is \<status\>

#### Examples:

| request           | accept         | header        | status |
|-------------------|----------------|---------------|--------|
| GET "/a"          | compress, gzip | If-None-Match | 304    |
| GET "/a"          | gzip           | If-None-Match | 406    |
| PUT "new" to "/a" | gzip           | If-Match      | 204    |
| PUT "new" to "/a" | gzip           | If-None-Match | 412    |
