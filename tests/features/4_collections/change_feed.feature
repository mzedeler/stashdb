Feature: The change feed
  `GET` of a collection returns its changes, one per request and oldest first. With it, a
  client can make a copy of a collection and keep it up to date. There is no separate way to
  do the first copy: an empty client just starts from the beginning.

  Each response describes one object, with the same body and headers as a `GET` of the object
  itself, and adds:

  | Header                | Meaning                                          |
  |-----------------------|--------------------------------------------------|
  | `Link`, rel=canonical | the path of the object                           |
  | `Link`, rel=next      | where to find the following change               |
  | `Revision`            | the number of this change                        |
  | `Tombstone`           | the object has been deleted, and this is its path |

  At the end of the feed the status is `204`, and there is no canonical link. The client keeps
  the next link and tries it again later, or waits with `4_collections/long_polling.feature`.

  Background:
    Given a running server

  Rule: The next link leads through all changes
    Clients should follow the links instead of making them up, because they may look different in
    the future.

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

    Scenario: HEAD describes a change without its body
      Given the object "/a" contains "1"
      When I HEAD "/"
      Then the status is 200
      And the "canonical" link is "/a"
      And the body is empty

    Scenario: Posted objects appear in the feed
      When I POST "1" to "/a/"
      And I POST "2" to "/a/"
      And I GET "/a/"
      Then the body is "1"
      When I follow the "next" link
      Then the body is "2"

  Rule: Every object appears once, at its latest change
    The feed is not a history. When an object changes, it moves to the end, and the old version
    is gone. A client that is far behind therefore never reads more than there is.

    The order is checked with long random sequences of writes in
    `src/store.rs::behaves_like_a_simple_model`.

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

  Rule: Revisions only grow
    Every change gets a number higher than all earlier ones, anywhere on the server. The numbers
    in one collection have gaps, because changes elsewhere use numbers too.

    Revisions survive a restart. A client can stay away for as long as it likes and carry on from
    its next link.

    Scenario: Every change gets a higher revision
      Given the object "/a" contains "1"
      When I GET "/"
      And I remember the header "Revision"
      And the object "/a" contains "2"
      And I GET "/"
      Then the header "Revision" is higher than the one I remember
      When I remember the header "Revision"
      And I DELETE "/a"
      And I GET "/"
      Then the header "Revision" is higher than the one I remember

    Scenario Outline: A reader continues where it left off
      Given the object "/a" contains "1"
      And the object "/b" contains "2"
      When I read the feed of "/" to the end
      And the server is <stopped>
      And the object "/c" contains "3"
      And I follow the "next" link
      Then the body is "3"
      And the "canonical" link is "/c"

      Examples:
        | stopped                  |
        | restarted                |
        | killed and started again |

  Rule: Details of the requests
    Feeds are never cached, because an old answer could hide a change.

    Scenario: Feeds are not cached
      When I GET "/"
      Then the header "Cache-Control" is "no-store"

    Scenario Outline: A revision that isn't a number
      When I GET "/?lastRevision=<value>"
      Then the status is 400

      Examples:
        | value |
        | x     |
        | -1    |
        |       |

    Scenario: Unknown parameters are ignored
      Given the object "/a" contains "1"
      Then GET "/?unknown=1" returns "1"
