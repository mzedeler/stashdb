# Feature: Adding objects to a collection

`POST` to a collection stores an object under a name that the server makes up. The answer is
`201`, with the new path in `Location` and in the canonical link.

```sh
curl -i http://127.0.0.1:3000/notes/ -H 'Content-Type: text/plain' -d 'Buy milk'
```

Names begin with the time, so that they sort roughly in order of creation.

The collection doesn't have to exist, but there can't be an object of the same name, see [What a
collection contains](contents.feature.md).

Repeating a `POST` creates another object, unless it has an `Idempotency-Key`. That is the subject of
[Repeating a POST](repeating_a_post.feature.md).

## Background:

* Given a running server

## Rule: The new object is like any other

It has the stored headers, can be replaced and deleted, and appears in the feed.

### Scenario Outline: Posting to a collection

* When I POST `hello` to `<collection>`
* Then the status is 201
* And the `canonical` link is an object in `<collection>`
* When I follow the `canonical` link
* Then the status is 200
* And the body is `hello`

#### Examples:

| collection |
|------------|
| /          |
| /a/        |

### Scenario: The address is also in Location

* When I POST `hello` to `/a/`
* Then the header `Location` is the `canonical` link

### Scenario: POST and GET agree on Last-Modified

* When I POST `hello` to `/a/`
* And I remember the header `Last-Modified`
* And 2 seconds pass
* And I follow the `canonical` link
* Then the header `Last-Modified` is the one I remember

### Scenario: Headers are stored with a posted object

* When I POST `{}` to `/a/` with headers:
  | Header       | Value            |
  |--------------|------------------|
  | Content-Type | application/json |
* And I follow the `canonical` link
* Then the header `Content-Type` is `application/json`

### Scenario: The size limit applies to POST

* Given a running server with `--max-object-size 4`
* When I POST `hello` to `/a/`
* Then the status is 413
* When I GET `/a/`
* Then the status is 404

## Rule: Every POST gets a name of its own

That is also the case when many clients post at the same time.

### Scenario: Simultaneous posts don't collide

* When 10 clients POST to `/a/` at the same time
* Then exactly 10 of them got status 201
* And every posted body can be read from its own `canonical` link
