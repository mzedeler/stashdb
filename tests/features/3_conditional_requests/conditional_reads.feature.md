# Feature: Conditional reads

A client that has a copy of an object can ask for it only if it has changed:

```sh
curl -i http://127.0.0.1:3000/a -H 'If-None-Match: "…the ETag…"'
```

The answer is `304` without a body if the copy is still current.

`If-Modified-Since` is not supported yet, see [BACKLOG.md](../../../BACKLOG.md). It is
ignored, so the client gets the whole object.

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
