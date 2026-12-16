# Feature: Listing a collection

`GET /c/?list` returns the objects in a collection as JSON with names and paths, in order of their
names and up to 1,000 at a time:

```json
{"a": "/c/a", "d": "/c/d"}
```

Use it to get an overview. To copy the objects, the change feed is better, because it
returns the contents too.

## Background:

* Given a running server

## Rule: A listing contains the objects that exist now

Deleted objects are not included, and neither is what is further down. A collection exists
or not by the same rules as in [What a collection contains](contents.feature.md).

### Scenario: All objects at once, without tombstones

* Given the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* And the object `/c/d` contains `3`
* When I DELETE `/c/b`
* And I GET `/c/?list`
* Then the status is 200
* And the header `Content-Type` is `application/json`
* And the body is the JSON:
  ```json
  {"a": "/c/a", "d": "/c/d"}
  ```

### Scenario: Only immediate children are listed

* Given the object `/c/a` contains `1`
* And the object `/c/a/b` contains `2`
* And the object `/d` contains `3`
* When I GET `/c/?list`
* Then the body is the JSON:
  ```json
  {"a": "/c/a"}
  ```

### Scenario: Listing the collection of an object without children

* Given the object `/a` contains `1`
* When I GET `/a/?list`
* Then the status is 200
* And the body is the JSON:
  ```json
  {}
  ```

### Scenario: Listing a collection that never had children

* When I GET `/c/?list`
* Then the status is 404

## Rule: Long listings come in pages

If there are more objects, the response has a `next` link to the following page. The last page has
none. `limit` sets another size, from 1 to 10,000. A larger number means 10,000.

```sh
curl -i 'http://127.0.0.1:3000/c/?list&limit=100'
```

Pages are read one after the other, so objects can come and go meanwhile. No object is listed twice,
and one that is there all the time is never left out. To begin after a certain name, use `after`.

Names that are tricky to sort are in
[`pages_skip_what_is_further_down`](../../../src/store.rs).

### Scenario: Reading page after page

* Given the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* And the object `/c/d` contains `3`
* When I GET `/c/?list&limit=2`
* Then the body is the JSON:
  ```json
  {"a": "/c/a", "b": "/c/b"}
  ```
* When I follow the `next` link
* Then the body is the JSON:
  ```json
  {"d": "/c/d"}
  ```
* And there is no `next` link

### Scenario: The last object of a page is deleted meanwhile

* Given the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* When I GET `/c/?list&limit=1`
* And I DELETE `/c/a`
* And I follow the `next` link
* Then the body is the JSON:
  ```json
  {"b": "/c/b"}
  ```

### Scenario: More than 1,000 objects

* Given 1001 objects in `/c/`
* When I GET `/c/?list`
* Then there is a header `Link`
* When I follow the `next` link
* Then there is no `next` link
* When I GET `/c/?list&limit=10000`
* Then there is no `next` link

### Scenario Outline: Limits that make no sense

* When I GET `/?list&limit=<limit>`
* Then the status is 400

#### Examples:

| limit |
|-------|
| 0     |
| -1    |
| many  |

## Rule: A listing is a starting point for the feed

Every page has a `monitor` link. It leads to the first change after the first page was made. A client
that doesn't need the old contents can begin there, and misses nothing, not even what has changed
while it was reading the other pages.

### Scenario: Following changes from a listing

* Given the object `/c/a` contains `1`
* When I GET `/c/?list`
* And the object `/c/b` contains `2`
* And I follow the `monitor` link
* Then the body is `2`

### Scenario: Something changes between two pages

* Given the object `/c/b` contains `1`
* And the object `/c/d` contains `2`
* When I GET `/c/?list&limit=1`
* And the object `/c/a` contains `3`
* And I follow the `next` link
* Then the body is the JSON:
  ```json
  {"d": "/c/d"}
  ```
* When I follow the `monitor` link
* Then the body is `3`

### Scenario: Listings are not cached

* When I GET `/?list`
* Then the header `Cache-Control` is `no-store`
* And there is a header `Revision`

### Scenario: HEAD of a listing

* When I HEAD `/?list`
* Then the status is 200
* And the header `Content-Type` is `application/json`
* And the body is empty
