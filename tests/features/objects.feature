Feature: Objects
  A path that doesn't end in "/" is an object. GET returns exactly what was PUT.

  Background:
    Given a running server

  Rule: What you PUT is what you GET

    Scenario: The body comes back
      When I PUT "hello" to "/a"
      Then the status is 201
      When I GET "/a"
      Then the status is 200
      And the body is "hello"

    Scenario: Binary bodies are not altered
      When I PUT every possible byte to "/a"
      And I GET "/a"
      Then the body is every possible byte

    Scenario: An empty body is still an object
      When I PUT "" to "/a"
      And I GET "/a"
      Then the status is 200
      And the body is empty

    Scenario Outline: Content-Type comes back exactly as sent
      When I PUT "hello" to "/a" with headers:
        | Content-Type | <type> |
      And I GET "/a"
      Then the header "Content-Type" is "<type>"

      Examples:
        | type                          |
        | application/stashdb-test-type |
        | text/plain; charset=ISO-8859-1 |
        | text/plain                    |

    Scenario: A missing Content-Type is not guessed
      When I PUT "hello" to "/a"
      And I GET "/a"
      Then there is no header "Content-Type"

    Scenario: Encoded bodies are neither decoded nor re-encoded
      When I PUT every possible byte to "/a" with headers:
        | Content-Encoding | gzip |
      And I GET "/a"
      Then the header "Content-Encoding" is "gzip"
      And the body is every possible byte

    Scenario: Accept-Encoding doesn't change what is returned
      Given the object "/a" contains "hello"
      When I GET "/a" with headers:
        | Accept-Encoding | gzip |
      Then there is no header "Content-Encoding"
      And the body is "hello"

  Rule: Objects can be replaced and deleted

    Scenario: PUT replaces an existing object
      Given the object "/a" contains "old"
      When I PUT "new" to "/a"
      Then the status is 204
      When I GET "/a"
      Then the body is "new"

    Scenario: Replacing an object replaces its headers too
      When I PUT "old" to "/a" with headers:
        | Content-Type | text/plain |
      And I PUT "new" to "/a"
      And I GET "/a"
      Then there is no header "Content-Type"

    Scenario: DELETE removes an object
      Given the object "/a" contains "hello"
      When I DELETE "/a"
      Then the status is 204
      When I GET "/a"
      Then the status is 404

    Scenario: Deleting something that doesn't exist
      When I DELETE "/a"
      Then the status is 404

    Scenario: Deleting something twice
      Given the object "/a" contains "hello"
      When I DELETE "/a"
      And I DELETE "/a"
      Then the status is 404

  Rule: Objects don't affect each other

    Scenario: Several objects, some on top of others
      Given the object "/a" contains "1"
      And the object "/b" contains "2"
      And the object "/b/1" contains "3"
      And the object "/b/2" contains "4"
      Then GET "/a" returns "1"
      And GET "/b" returns "2"
      And GET "/b/1" returns "3"
      And GET "/b/2" returns "4"

    Scenario: Objects with equal bodies are separate
      Given the object "/a" contains "same"
      And the object "/b" contains "same"
      When I DELETE "/a"
      Then GET "/b" returns "same"
      When I DELETE "/b"
      And I GET "/b"
      Then the status is 404

  Rule: Details of HTTP

    Scenario: GET of an object that doesn't exist
      When I GET "/a"
      Then the status is 404

    Scenario: The query string is ignored
      When I PUT "hello" to "/a?one=1"
      Then GET "/a?two=2" returns "hello"

    Scenario: HEAD returns the headers without the body
      When I PUT "hello" to "/a" with headers:
        | Content-Type | text/plain |
      And I HEAD "/a"
      Then the status is 200
      And the header "Content-Type" is "text/plain"
      And the header "Content-Length" is "5"
      And the body is empty

    Scenario: Last-Modified is the time of the PUT
      Given the object "/a" contains "hello"
      When I GET "/a"
      Then the header "Last-Modified" is within 5 seconds of now

    Scenario: Objects don't accept POST
      When I POST "hello" to "/a"
      Then the status is 405

  Rule: Object size is limited

    Scenario: A body of exactly the limit is accepted
      Given a running server with "--max-object-size 1024"
      When I PUT 1024 bytes to "/a"
      Then the status is 201

    Scenario: A body over the limit is refused
      Given a running server with "--max-object-size 1024"
      When I PUT 1025 bytes to "/a"
      Then the status is 413
      When I GET "/a"
      Then the status is 404
