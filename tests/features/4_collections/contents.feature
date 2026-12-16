Feature: What a collection contains
  A path that ends in `/` is a collection. It contains the objects directly below it: `/a/b` is
  in `/a/`, but not in `/`.

  Collections are not created or deleted. They follow from the objects that are stored.

  - `GET` returns the changes, see `4_collections/change_feed.feature`.
  - `GET` with `?list` returns an overview, see `4_collections/listing.feature`.
  - `POST` adds an object, see `4_collections/adding_objects.feature`.

  Background:
    Given a running server

  Rule: A collection contains its immediate children only
    What is further down has a collection of its own.

    Scenario: Grandchildren are not included
      Given the object "/a" contains "1"
      And the object "/a/b" contains "2"
      And the object "/a/b/c" contains "3"
      Then the feed of "/" is:
        | /a | 1 |
      And the feed of "/a/" is:
        | /a/b | 2 |

    Scenario: Other collections are not included
      Given the object "/a/1" contains "1"
      And the object "/b/1" contains "2"
      And the object "/ab/1" contains "3"
      Then the feed of "/a/" is:
        | /a/1 | 1 |

  Rule: Collections and objects are independent
    `/a` and `/a/` have similar names, but neither needs the other.

    There is one connection: a collection exists from the moment there is something that could
    have children. That is why a client may begin to follow `/a/` as soon as `/a` exists.

    Scenario: A collection doesn't need an object of the same name
      Given the object "/a/b" contains "1"
      Then GET "/a/" returns "1"
      When I GET "/a"
      Then the status is 404

    Scenario: Deleting an object keeps its collection
      Given the object "/a" contains "1"
      And the object "/a/b" contains "2"
      When I DELETE "/a"
      Then GET "/a/b" returns "2"
      And GET "/a/" returns "2"

    Scenario: The collection of an object without children is empty
      Given the object "/a" contains "1"
      When I GET "/a/"
      Then the status is 204
      When the object "/a/b" contains "2"
      And I follow the "next" link
      Then the body is "2"

    Scenario: A collection that never had children
      Given the object "/b" contains "1"
      When I GET "/a/"
      Then the status is 404

    Scenario: The root exists from the start
      When I GET "/"
      Then the status is 204
      When the object "/a" contains "1"
      And I follow the "next" link
      Then the body is "1"

  Rule: Collections can't be replaced or deleted as a whole
    Delete the objects in it instead, one by one.

    Scenario Outline: Unsupported methods
      Given the object "/a/b" contains "1"
      When I <request>
      Then the status is 405
      And the header "Allow" is "GET, HEAD, POST"
      And GET "/a/b" returns "1"

      Examples:
        | request          |
        | PUT "x" to "/a/" |
        | DELETE "/a/"     |
        | PATCH "/a/"      |
