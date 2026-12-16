# Feature: Conditional reads

A client that has a copy of an object can ask for it only if it has changed:

```sh
curl -i http://127.0.0.1:3000/a -H 'If-None-Match: "…the ETag…"'
```

The answer is `304` without a body if the copy is still current.

Clients that only know when they got their copy can use dates instead.

## Background:

* Given a running server

## Rule: If-None-Match asks for changes, and If-Match for a certain version

Both accept a list of ETags, or `*` for any version. `If-None-Match` also accepts weak ETags
(`W/"…"`), which proxies may have made of the original ones. `If-Match` doesn't, as HTTP
requires.

ETags may contain commas, see [`tags_may_contain_commas`](../../../src/condition.rs).

### Scenario Outline: With If-Match or If-None-Match

* Given the object `/a` contains `hello`
* When I GET `/a`
* And I remember the ETag
* And I GET `/a` with headers:
  | Header     | Value     |
  |------------|-----------|
  | \<header\> | \<value\> |
* Then the status is \<status\>

#### Examples:

| header        | value              | status |
|---------------|--------------------|--------|
| If-Match      | {etag}             | 200    |
| If-Match      | "other", {etag}    | 200    |
| If-Match      | *                  | 200    |
| If-Match      | "other", "another" | 412    |
| If-Match      | W/{etag}           | 412    |
| If-None-Match | {etag}             | 304    |
| If-None-Match | "other", {etag}    | 304    |
| If-None-Match | W/{etag}           | 304    |
| If-None-Match | *                  | 304    |
| If-None-Match | "other", "another" | 200    |

### Scenario: A response that says nothing has changed has an ETag but no body

* When I PUT `hello` to `/a`
* And I remember the ETag
* And I GET `/a` with headers:
  | Header        | Value  |
  |---------------|--------|
  | If-None-Match | {etag} |
* Then the status is 304
* And the ETag is the one I remember
* And the body is empty

### Scenario Outline: HEAD respects conditions too

* When I PUT `hello` to `/a`
* And I remember the ETag
* And I HEAD `/a` with headers:
  | Header     | Value     |
  |------------|-----------|
  | \<header\> | \<value\> |
* Then the status is \<status\>

#### Examples:

| header        | value   | status |
|---------------|---------|--------|
| If-None-Match | {etag}  | 304    |
| If-Match      | "other" | 412    |

## Rule: Dates work too, but not as well

`If-Modified-Since` gives `304` if the object hasn't changed since a date, which should be the
`Last-Modified` of the copy. `If-Unmodified-Since` gives `412` if it has.

Dates are in whole seconds. If an object changes twice within a second, a client can have the first
version and never learn about the second. So use ETags if you can. When a request has both,
the date is ignored.

`If-Modified-Since` is also ignored if it isn't a date, as HTTP requires. That does no harm: the
client gets the whole object. The three ways to write a date are in
[`etags_win_over_dates`](../../../src/condition.rs).

### Scenario Outline: With the date of the copy, or another one

* Given the object `/a` contains `hello`
* When I GET `/a`
* And I remember the header `Last-Modified`
* And I GET `/a` with headers:
  | Header     | Value     |
  |------------|-----------|
  | \<header\> | \<value\> |
* Then the status is \<status\>

#### Examples:

| header              | value                         | status |
|---------------------|-------------------------------|--------|
| If-Modified-Since   | {Last-Modified}               | 304    |
| If-Modified-Since   | Thu, 01 Jan 1970 00:00:00 GMT | 200    |
| If-Modified-Since   | yesterday                     | 200    |
| If-Unmodified-Since | {Last-Modified}               | 200    |
| If-Unmodified-Since | Thu, 01 Jan 1970 00:00:00 GMT | 412    |

### Scenario: The ETag counts if there are both

* Given the object `/a` contains `hello`
* When I GET `/a`
* And I remember the header `Last-Modified`
* And I GET `/a` with headers:
  | Header            | Value           |
  |-------------------|-----------------|
  | If-None-Match     | "other"         |
  | If-Modified-Since | {Last-Modified} |
* Then the status is 200
