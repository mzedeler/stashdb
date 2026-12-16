Feature: The size limit
  Objects can be up to 16 MiB. `--max-object-size` sets another limit, up to 64 MiB. Larger
  bodies are refused with `413`.

  The reason for the limit is that a body is written in one piece, and holds up all other writes
  meanwhile. `PLAN.md` has more about this.

  Background:
    Given a running server

  Rule: Bodies over the limit are refused
    A refused body leaves everything as it was. Whether the client announces the size makes no
    difference.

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

    Scenario: A body over the limit leaves the existing object alone
      Given a running server with "--max-object-size 10"
      And the object "/a" contains "hello"
      When I PUT 11 bytes to "/a"
      Then the status is 413
      And GET "/a" returns "hello"

    Scenario: The limit also applies to bodies sent in chunks
      Given a running server with "--max-object-size 1024"
      When I PUT 1024 bytes to "/a" in chunks
      Then the status is 201
      When I PUT 1025 bytes to "/b" in chunks
      Then the status is 413
      When I GET "/b"
      Then the status is 404

  Rule: The limit can be configured
    The limit only applies to new objects. Existing ones can be read even if it is lowered.

    Scenario: The limit is 16 MiB by default
      When I PUT 16777216 bytes to "/a"
      Then the status is 201
      When I GET "/a"
      Then the body is exactly what I sent
      When I PUT 16777217 bytes to "/a"
      Then the status is 413

    Scenario: The limit can be raised to 64 MiB
      Given a running server with "--max-object-size 67108864"
      When I PUT 67108864 bytes to "/a"
      Then the status is 201
      When I GET "/a"
      Then the body is exactly what I sent

    Scenario: The limit can't be raised further
      When I try to start the server with "--max-object-size 67108865"
      Then the server has exited with an error mentioning "67108865 is not in 1..=67108864"

    Scenario: Lowering the limit keeps larger objects
      Given a running server with "--max-object-size 1000"
      When I PUT 1000 bytes to "/a"
      Then the status is 201
      Given a running server with "--max-object-size 10"
      When I GET "/a"
      Then the body is exactly what I sent

  Rule: Clients are told when a body is too large
    Many clients don't look at the answer until they have sent everything. The server therefore
    reads a refused body to its end, so that the client gets `413` and not a broken connection.
    It gives up after 64 MiB.

    A client that sends `Expect: 100-continue` avoids sending the body in vain. `curl` does that
    by itself for large bodies.

    Scenario: A client that sends everything before it reads the answer
      When I PUT 20000000 bytes to "/a"
      Then the status is 413

    Scenario: A client that asks first doesn't have to send the body
      When I ask whether I may PUT 20000000 bytes to "/a"
      Then the status is 413

    Scenario: A client that asks first and may go on
      When I ask whether I may PUT 5 bytes to "/a"
      Then the status is 100
