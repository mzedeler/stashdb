Feature: Uploads
  An object is stored whole or not at all, whatever happens to the connection. That needs no
  help from the client: an upload that breaks off changes nothing, and can simply be repeated.

  Background:
    Given a running server

  Rule: Uploads that break off change nothing
    The server knows how long a body is, either from `Content-Length` or from the last chunk, so
    it can tell half a body from a whole one. Until it has everything, the old object remains.

    A client that is silent for 30 seconds is given up on, and gets `408`.

    Scenario Outline: Nothing is created
      When I PUT "hello" to "/a" <how> but the connection breaks halfway
      And I GET "/a"
      Then the status is 404
      And the feed of "/" is empty

      Examples:
        | how                    |
        | with a Content-Length  |
        | in chunks              |

    Scenario Outline: The existing object is kept
      Given the object "/a" contains "original"
      When I PUT "hello" to "/a" <how> but the connection breaks halfway
      Then GET "/a" returns "original"

      Examples:
        | how                    |
        | with a Content-Length  |
        | in chunks              |

    Scenario: An object isn't visible until it has been received
      Given the object "/a" contains "old"
      When I begin to PUT "new" to "/a"
      Then GET "/a" returns "old"
      When I finish the upload
      Then the status is 204
      And GET "/a" returns "new"

    @slow
    Scenario: The server gives up on a client that stops sending
      When I begin to PUT "hello" to "/a"
      Then the server answers the upload after about 30 seconds
      And the status is 408
      When I GET "/a"
      Then the status is 404

  Rule: The size doesn't have to be known in advance
    Clients that generate the body while they send it can use chunked encoding.

    Scenario: A body sent in chunks
      When I PUT 100000 bytes to "/a" in chunks
      Then the status is 201
      When I GET "/a"
      Then the body is exactly what I sent
      And the header "Content-Length" is "100000"

  Rule: An object can only be replaced as a whole
    `Content-Range` on a `PUT` means that the body is only a part. Storing it as if it were the
    whole object would lose data, so it is refused.

    Scenario: A partial PUT is refused, so that it doesn't replace the whole object
      Given the object "/a" contains "hello"
      When I PUT "J" to "/a" with headers:
        | Content-Range | bytes 0-0/5 |
      Then the status is 400
      And GET "/a" returns "hello"

  Rule: Many large uploads don't exhaust the server
    Bodies are kept in memory while they are received, but never more than 256 MiB of them. Other
    uploads wait for their turn, and the client only notices that it takes longer. See also
    `src/upload.rs::uploads_wait_when_memory_is_used_up`.

    @slow
    Scenario: More uploads than fit in memory take turns
      Given a running server with "--max-object-size 67108864"
      When 8 clients each PUT 67108864 bytes to "/c/" at the same time
      Then exactly 8 of them got status 201
      And every client can read back what it sent
