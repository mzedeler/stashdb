Feature: Listing a collection
  `GET /c/?list` returns all objects in a collection at once, as JSON with names and paths:

  ```json
  {"a": "/c/a", "d": "/c/d"}
  ```

  Use it to get an overview. To copy the objects, the change feed is better, because it returns
  the contents too.

  Background:
    Given a running server

  Rule: A listing contains the objects that exist now
    Deleted objects are not included, and neither is what is further down. A collection exists or
    not by the same rules as in `4_collections/contents.feature`.

    Scenario: All objects at once, without tombstones
      Given the object "/c/a" contains "1"
      And the object "/c/b" contains "2"
      And the object "/c/d" contains "3"
      When I DELETE "/c/b"
      And I GET "/c/?list"
      Then the status is 200
      And the header "Content-Type" is "application/json"
      And the body is the JSON:
        """
        {"a": "/c/a", "d": "/c/d"}
        """

    Scenario: Only immediate children are listed
      Given the object "/c/a" contains "1"
      And the object "/c/a/b" contains "2"
      And the object "/d" contains "3"
      When I GET "/c/?list"
      Then the body is the JSON:
        """
        {"a": "/c/a"}
        """

    Scenario: Listing the collection of an object without children
      Given the object "/a" contains "1"
      When I GET "/a/?list"
      Then the status is 200
      And the body is the JSON:
        """
        {}
        """

    Scenario: Listing a collection that never had children
      When I GET "/c/?list"
      Then the status is 404

  Rule: A listing is a starting point for the feed
    The next link of a listing leads to the first change after it was made. A client that doesn't
    need the old contents can begin there, and misses nothing.

    Scenario: Following changes from a listing
      Given the object "/c/a" contains "1"
      When I GET "/c/?list"
      And the object "/c/b" contains "2"
      And I follow the "next" link
      Then the body is "2"

    Scenario: Listings are not cached
      When I GET "/?list"
      Then the header "Cache-Control" is "no-store"
      And there is a header "Revision"

    Scenario: HEAD of a listing
      When I HEAD "/?list"
      Then the status is 200
      And the header "Content-Type" is "application/json"
      And the body is empty
