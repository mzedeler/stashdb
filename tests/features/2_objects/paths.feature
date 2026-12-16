Feature: Paths
  No path is reserved, and every path can be used for an object, except that those ending in
  `/` are collections.

  Unusual cases, such as `%` without digits after it, are covered by the tests in
  `src/target.rs`.

  Background:
    Given a running server

  Rule: Paths are compared after removing needless percent-encoding
    Clients disagree about which characters to escape. `/~a` and `/%7Ea` mean the same thing
    according to RFC 3986, so they are the same object. Characters outside ASCII are escaped as
    UTF-8.

    `%2F` is different: it is a slash that is *part of a name*, so it doesn't separate anything.

    Scenario Outline: Different ways to write the same path
      Given the object "<one>" contains "hello"
      Then GET "<other>" returns "hello"

      Examples:
        | one     | other     |
        | /~a     | /%7Ea     |
        | /%61/b  | /a/b      |
        | /%c3%a6 | /%C3%A6   |
        | /æ      | /%C3%A6   |

    Scenario: An encoded slash is part of the name
      Given the object "/a%2Fb" contains "1"
      And the object "/a/b" contains "2"
      Then GET "/a%2Fb" returns "1"
      And GET "/a%2fb" returns "1"
      And GET "/a/b" returns "2"
      And the feed of "/" is:
        | /a%2Fb | 1 |

  Rule: Slashes are never merged
    `/a//b` is in the collection `/a//`, not in `/a/`.

    A link that starts with two slashes would lead to another server, so for such paths the
    server writes `/.//a` instead. Clients that resolve links in the usual way end up in the
    right place. See also `src/target.rs::urls_never_start_with_two_slashes`.

    Scenario: Repeated slashes are kept
      Given the object "/a//b" contains "1"
      And the object "/a/b" contains "2"
      Then GET "/a//b" returns "1"
      And GET "/a/b" returns "2"

    Scenario: Links lead to the right place when a path starts with two slashes
      Given the object "//a" contains "1"
      And the object "//b" contains "2"
      When I GET "//"
      And I follow the "canonical" link
      Then the body is "1"
      When I follow the "next" link
      Then the body is "2"
