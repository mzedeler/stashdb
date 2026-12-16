Feature: Durability
  Once a write has been acknowledged, it is not lost. The server answers only after the change
  is on disk, so it doesn't need to be stopped in any special way.

  Writes go through a Raft log first, `log.redb`, and then into the store, `stashdb.redb`. For
  now the cluster has just one member. `PLAN.md` describes how several servers will work.
  Simultaneous writes share disk operations, so many clients together can write much faster
  than one.

  These scenarios kill the server, but they can't cut the power.

  Background:
    Given a running server

  Rule: Everything survives a restart
    That includes the stored headers, and not just the bodies.

    Scenario: Objects survive a restart
      When I PUT "hello" to "/a" with headers:
        | Content-Type | text/plain |
      And the server is restarted
      And I GET "/a"
      Then the status is 200
      And the body is "hello"
      And the header "Content-Type" is "text/plain"

    Scenario: ETags and dates survive a crash
      When I PUT "hello" to "/a"
      And I GET "/a"
      And I remember the ETag
      And I remember the header "Last-Modified"
      And the server is killed and started again
      And I GET "/a"
      Then the ETag is the one I remember
      And the header "Last-Modified" is the one I remember

  Rule: Everything that was acknowledged survives a crash
    A write that was going on during the crash may have been stored or not, but never in part.

    Scenario: Objects survive a crash
      Given 20 objects in "/c/"
      When the server is killed and started again
      Then all 20 objects in "/c/" are intact

    Scenario: Deletions survive a crash
      Given the object "/a" contains "hello"
      When I DELETE "/a"
      And the server is killed and started again
      And I GET "/a"
      Then the status is 404

    Scenario: Tombstones survive a crash
      Given the object "/a" contains "hello"
      When I DELETE "/a"
      And the server is killed and started again
      And I GET "/"
      Then the status is 204
      And the header "Tombstone" is "/a"

    Scenario: The largest object survives a crash
      Given a running server with "--max-object-size 67108864"
      When I PUT 67108864 bytes to "/a"
      And the server is killed and started again
      And I GET "/a"
      Then the status is 200
      And the body is exactly what I sent

    Scenario: Everything that was acknowledged survives a crash during heavy writing
      When 8 clients write to "/c/" until the server is killed
      And the server is started again
      Then every acknowledged write is intact
      And every acknowledged write is in the feed of "/c/"

    Scenario: Crashes can follow each other
      Given the object "/a" contains "1"
      When the server is killed and started again
      And the object "/b" contains "2"
      And the server is killed and started again
      Then the feed of "/" is:
        | /a | 1 |
        | /b | 2 |
