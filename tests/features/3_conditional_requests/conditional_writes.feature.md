# Feature: Conditional writes

Conditions keep clients from overwriting each other's changes. The usual way to change an
object safely is:

1. `GET` it, and remember the `ETag`.
2. `PUT` the new version with `If-Match` and that `ETag`.
3. If the answer is `412`, somebody else was faster. Start again.

The condition is checked at the moment of writing, so it holds however many clients write at
the same time.

## Background:

* Given a running server

## Rule: Replacing only the version I have seen

`If-Match` with an ETag protects changes that the client doesn't know about.

### Scenario: Replacing the version I have seen

* When I PUT `old` to `/a`
* And I remember the ETag
* And I PUT `new` to `/a` with headers:
  | Header   | Value  |
  |----------|--------|
  | If-Match | {etag} |
* Then the status is 204
* And GET `/a` returns `new`

### Scenario: Not overwriting somebody else's change

* When I PUT `mine` to `/a`
* And I remember the ETag
* And I PUT `theirs` to `/a`
* And I PUT `mine again` to `/a` with headers:
  | Header   | Value  |
  |----------|--------|
  | If-Match | {etag} |
* Then the status is 412
* And GET `/a` returns `theirs`

### Scenario: Only one of many simultaneous replacements succeeds

* When I PUT `old` to `/a`
* And I remember the ETag
* And 10 clients PUT to `/a` at the same time with headers:
  | Header   | Value  |
  |----------|--------|
  | If-Match | {etag} |
* Then exactly 1 of them got status 204
* And exactly 9 of them got status 412

### Scenario: A refused write leaves no trace in the feed

* Given the object `/a` contains `1`
* And I read the feed of `/` to the end
* When I PUT `2` to `/a` with headers:
  | Header   | Value   |
  |----------|---------|
  | If-Match | "other" |
* Then the status is 412
* When I follow the `next` link
* Then the status is 204
* And there is no `canonical` link

## Rule: Creating an object only if it doesn't exist

`If-None-Match: *` works as a lock or a reservation: exactly one client gets `201`.

### Scenario: Creating an object only if it doesn't exist

* When I PUT `first` to `/a` with headers:
  | Header        | Value |
  |---------------|-------|
  | If-None-Match | *     |
* Then the status is 201
* When I PUT `second` to `/a` with headers:
  | Header        | Value |
  |---------------|-------|
  | If-None-Match | *     |
* Then the status is 412
* And GET `/a` returns `first`

### Scenario: Only one of many simultaneous creations succeeds

* When 10 clients PUT to `/a` at the same time with headers:
  | Header        | Value |
  |---------------|-------|
  | If-None-Match | *     |
* Then exactly 1 of them got status 201
* And exactly 9 of them got status 412

## Rule: Deleting only the version I have seen

The same conditions work for `DELETE`.

### Scenario: Deleting the version I have seen

* When I PUT `hello` to `/a`
* And I remember the ETag
* And I DELETE `/a` with headers:
  | Header   | Value  |
  |----------|--------|
  | If-Match | {etag} |
* Then the status is 204

### Scenario: Not deleting a version I haven't seen

* Given the object `/a` contains `hello`
* When I DELETE `/a` with headers:
  | Header   | Value   |
  |----------|---------|
  | If-Match | "other" |
* Then the status is 412
* And GET `/a` returns `hello`

## Rule: If-Unmodified-Since is a weaker If-Match

It takes the `Last-Modified` that the client has seen. That is in whole seconds, so **a change within
the same second goes unnoticed, and is overwritten**. Use `If-Match` if you can. When a request has
both, the date is ignored.

It has no effect if the object doesn't exist, so a `PUT` creates the object again if somebody has
deleted it. HTTP requires that. `If-Match` would refuse it.

Dates of newer versions are never earlier than those of older ones, even if a server with a slow
clock takes over. See [`newer_versions_never_seem_older`](../../../src/store.rs).

### Scenario: Nobody has changed the object

* Given the object `/a` contains `old`
* When I GET `/a`
* And I remember the header `Last-Modified`
* And I PUT `new` to `/a` with headers:
  | Header              | Value           |
  |---------------------|-----------------|
  | If-Unmodified-Since | {Last-Modified} |
* Then the status is 204

### Scenario: Changing an object again without reading it

The date comes from the answer to the first `PUT`.

* When I PUT `old` to `/a`
* And I remember the header `Last-Modified`
* And I PUT `new` to `/a` with headers:
  | Header              | Value           |
  |---------------------|-----------------|
  | If-Unmodified-Since | {Last-Modified} |
* Then the status is 204
* When 2 seconds pass
* And the object `/a` contains `theirs`
* And I PUT `newer` to `/a` with headers:
  | Header              | Value           |
  |---------------------|-----------------|
  | If-Unmodified-Since | {Last-Modified} |
* Then the status is 412

### Scenario: Somebody has changed the object

* Given the object `/a` contains `mine`
* When I GET `/a`
* And I remember the header `Last-Modified`
* And 2 seconds pass
* And the object `/a` contains `theirs`
* And I PUT `mine again` to `/a` with headers:
  | Header              | Value           |
  |---------------------|-----------------|
  | If-Unmodified-Since | {Last-Modified} |
* Then the status is 412
* When I DELETE `/a` with headers:
  | Header              | Value           |
  |---------------------|-----------------|
  | If-Unmodified-Since | {Last-Modified} |
* Then the status is 412
* And GET `/a` returns `theirs`

### Scenario: The object doesn't exist

* When I PUT `hello` to `/a` with headers:
  | Header              | Value                         |
  |---------------------|-------------------------------|
  | If-Unmodified-Since | Thu, 01 Jan 1970 00:00:00 GMT |
* Then the status is 201

## Rule: Conditions on objects that don't exist

An object that doesn't exist matches no ETag, not even `*`. When a condition doesn't hold,
`PUT` and `DELETE` answer `412`. Otherwise they do what they always do.

### Scenario Outline: If-Match never holds and If-None-Match always does

* When I \<request\> with headers:
  | Header     | Value     |
  |------------|-----------|
  | \<header\> | \<value\> |
* Then the status is \<status\>

#### Examples:

| request         | header        | value   | status |
|-----------------|---------------|---------|--------|
| GET "/a"        | If-Match      | *       | 404    |
| GET "/a"        | If-None-Match | *       | 404    |
| PUT "x" to "/a" | If-Match      | *       | 412    |
| PUT "x" to "/a" | If-Match      | "other" | 412    |
| PUT "x" to "/a" | If-None-Match | "other" | 201    |
| DELETE "/a"     | If-Match      | *       | 412    |
| DELETE "/a"     | If-None-Match | "other" | 404    |

## Rule: Conditions that can't be understood are refused, not ignored

Forgotten quotes are an easy mistake. Ignoring the condition could overwrite the very data
that it should protect, so the answer is `400`. This applies to `GET` as well, except for
`If-Modified-Since`.

More examples are in [`malformed_headers_are_refused`](../../../src/condition.rs).

### Scenario Outline: A malformed condition

* Given the object `/a` contains `hello`
* When I \<request\> with headers:
  | Header     | Value     |
  |------------|-----------|
  | \<header\> | \<value\> |
* Then the status is 400
* And GET `/a` returns `hello`

#### Examples:

| request         | header              | value     |
|-----------------|---------------------|-----------|
| GET "/a"        | If-None-Match       | unquoted  |
| PUT "x" to "/a" | If-Match            | unquoted  |
| PUT "x" to "/a" | If-None-Match       | "unclosed |
| DELETE "/a"     | If-Match            | unquoted  |
| PUT "x" to "/a" | If-Unmodified-Since | yesterday |
