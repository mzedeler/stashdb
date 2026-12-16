@pending
Feature: Collections
  A path that ends in "/" is a collection. GET returns its changes one at a time, oldest
  first, and the "next" link leads to the following change.

  Background:
    Given a running server

  Rule: Reading the feed

    Scenario: The first change
      Given the object "/a" contains "1"
      And the object "/b" contains "2"
      When I GET "/"
      Then the status is 200
      And the body is "1"
      And the "canonical" link is "/a"
      And there is a header "Revision"

    Scenario: Following the next link to the end
      Given the object "/a" contains "1"
      And the object "/b" contains "2"
      When I GET "/"
      And I follow the "next" link
      Then the status is 200
      And the body is "2"
      And the "canonical" link is "/b"
      When I follow the "next" link
      Then the status is 204
      And there is no "canonical" link

    Scenario: The end of the feed can be retried
      Given the object "/a" contains "1"
      When I read the feed of "/" to the end
      And the object "/b" contains "2"
      And I follow the "next" link
      Then the body is "2"
      And the "canonical" link is "/b"

    Scenario: The feed returns an object's own headers
      When I PUT "{}" to "/a" with headers:
        | Content-Type | application/json |
      And I GET "/"
      Then the header "Content-Type" is "application/json"

    Scenario: A replaced object appears once, at its latest revision
      Given the object "/a" contains "old"
      And the object "/b" contains "other"
      And the object "/a" contains "new"
      Then the feed of "/" is:
        | /b | other |
        | /a | new   |

    Scenario: Order is kept beyond ten changes
      Given 12 objects in "/c/"
      Then the feed of "/c/" lists all 12 objects in the order they were written

  Rule: Deleted objects leave a tombstone

    Scenario: A reader learns about a deletion
      Given the object "/a" contains "1"
      When I GET "/"
      And I DELETE "/a"
      And I follow the "next" link
      Then the status is 204
      And the header "Tombstone" is "/a"
      And the "canonical" link is "/a"

    Scenario: A revived object has no tombstone
      Given the object "/a" contains "old"
      When I DELETE "/a"
      And I PUT "new" to "/a"
      Then the feed of "/" is:
        | /a | new |

    Scenario: A deletion after more than ten changes comes last
      Given 12 objects in "/c/"
      When I read the feed of "/c/" to the end
      And I DELETE "/c/1"
      And I follow the "next" link
      Then the header "Tombstone" is "/c/1"

  Rule: A collection contains its immediate children only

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

    Scenario: A collection that never had children
      Given the object "/b" contains "1"
      When I GET "/a/"
      Then the status is 404

    Scenario: The collection of an object without children is empty
      Given the object "/a" contains "1"
      When I GET "/a/"
      Then the status is 204
      When the object "/a/b" contains "2"
      And I follow the "next" link
      Then the body is "2"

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

  Rule: Listing as JSON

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

  Rule: POST adds an object with a generated name

    Scenario Outline: Posting to a collection
      When I POST "hello" to "<collection>"
      Then the status is 201
      And the "canonical" link is an object in "<collection>"
      When I follow the "canonical" link
      Then the status is 200
      And the body is "hello"

      Examples:
        | collection |
        | /          |
        | /a/        |

    Scenario: Simultaneous posts don't collide
      When 10 clients POST to "/a/" at the same time
      Then exactly 10 of them got status 201
      And every posted body can be read from its own "canonical" link

  Rule: Revisions survive a restart

    Scenario: A reader continues where it left off
      Given the object "/a" contains "1"
      And the object "/b" contains "2"
      When I read the feed of "/" to the end
      And the server is restarted
      And the object "/c" contains "3"
      And I follow the "next" link
      Then the body is "3"
      And the "canonical" link is "/c"
