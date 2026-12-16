Feature: Conditional requests
  ETags let clients avoid needless downloads and overwriting each other's changes.

  Background:
    Given a running server

  Rule: ETags identify what is stored

    Scenario: PUT and GET agree on the ETag
      When I PUT "hello" to "/a"
      And I remember the ETag
      And I GET "/a"
      Then the ETag is the one I remember

    Scenario: HEAD and GET agree on the ETag
      Given the object "/a" contains "hello"
      When I HEAD "/a"
      And I remember the ETag
      And I GET "/a"
      Then the ETag is the one I remember

    Scenario: A new body gets a new ETag
      When I PUT "old" to "/a"
      And I remember the ETag
      And I PUT "new" to "/a"
      Then the ETag is not the one I remember

    Scenario: A new Content-Type gets a new ETag
      When I PUT "{}" to "/a" with headers:
        | Content-Type | text/plain |
      And I remember the ETag
      And I PUT "{}" to "/a" with headers:
        | Content-Type | application/json |
      Then the ETag is not the one I remember

  Rule: GET

    Scenario Outline: With If-Match or If-None-Match
      Given the object "/a" contains "hello"
      When I GET "/a"
      And I remember the ETag
      And I GET "/a" with headers:
        | <header> | <value> |
      Then the status is <status>

      Examples:
        | header        | value                  | status |
        | If-Match      | {etag}                 | 200    |
        | If-Match      | "other", {etag}        | 200    |
        | If-Match      | *                      | 200    |
        | If-Match      | "other", "another"     | 412    |
        | If-Match      | W/{etag}               | 412    |
        | If-None-Match | {etag}                 | 304    |
        | If-None-Match | "other", {etag}        | 304    |
        | If-None-Match | W/{etag}               | 304    |
        | If-None-Match | *                      | 304    |
        | If-None-Match | "other", "another"     | 200    |

  Rule: PUT

    Scenario: Replacing the version I have seen
      When I PUT "old" to "/a"
      And I remember the ETag
      And I PUT "new" to "/a" with headers:
        | If-Match | {etag} |
      Then the status is 204
      And GET "/a" returns "new"

    Scenario: Not overwriting somebody else's change
      When I PUT "mine" to "/a"
      And I remember the ETag
      And I PUT "theirs" to "/a"
      And I PUT "mine again" to "/a" with headers:
        | If-Match | {etag} |
      Then the status is 412
      And GET "/a" returns "theirs"

    Scenario: Creating an object only if it doesn't exist
      When I PUT "first" to "/a" with headers:
        | If-None-Match | * |
      Then the status is 201
      When I PUT "second" to "/a" with headers:
        | If-None-Match | * |
      Then the status is 412
      And GET "/a" returns "first"

    Scenario: Only one of many simultaneous creations succeeds
      When 10 clients PUT to "/a" at the same time with headers:
        | If-None-Match | * |
      Then exactly 1 of them got status 201
      And exactly 9 of them got status 412

  Rule: DELETE

    Scenario: Deleting the version I have seen
      When I PUT "hello" to "/a"
      And I remember the ETag
      And I DELETE "/a" with headers:
        | If-Match | {etag} |
      Then the status is 204

    Scenario: Not deleting a version I haven't seen
      Given the object "/a" contains "hello"
      When I DELETE "/a" with headers:
        | If-Match | "other" |
      Then the status is 412
      And GET "/a" returns "hello"
