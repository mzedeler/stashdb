Feature: Deletions
  A reader must also learn that an object is gone. A deleted object therefore stays in the feed
  as a *tombstone*: a `204` with a `Tombstone` header that has the path.

  The end of the feed is also a `204`, but without `Tombstone` and without a canonical link.

  Tombstones are kept forever for now.

  Background:
    Given a running server

  Rule: Deleted objects leave a tombstone
    A deletion is a change like any other: it gets a revision, and comes last in the feed. There
    is either an object or a tombstone for a path, never both.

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

    Scenario: Deleting something that doesn't exist leaves no tombstone
      Given the object "/a" contains "1"
      And I read the feed of "/" to the end
      When I DELETE "/b"
      And I follow the "next" link
      Then the status is 204
      And there is no header "Tombstone"

  Rule: A collection doesn't disappear with its objects
    Otherwise its readers would miss the last deletions.

    Scenario: A collection still exists when everything in it has been deleted
      Given the object "/c/a" contains "1"
      When I DELETE "/c/a"
      And I GET "/c/"
      Then the status is 204
      And the header "Tombstone" is "/c/a"
      When I GET "/c/?list"
      Then the status is 200
      And the body is the JSON:
        """
        {}
        """
