@pending
Feature: Long polling
  A reader at the end of a feed can wait for the next change instead of asking again.

  Background:
    Given a running server
    And the object "/c/a" contains "1"
    And I read the feed of "/c/" to the end
    And I long-poll the "next" link

  Scenario: A new object ends the wait
    Then the long-poll is still waiting
    When the object "/c/b" contains "2"
    Then the long-poll returns
    And the status is 200
    And the body is "2"
    And the "canonical" link is "/c/b"

  Scenario: A deletion ends the wait
    Then the long-poll is still waiting
    When I DELETE "/c/a"
    Then the long-poll returns
    And the status is 204
    And the header "Tombstone" is "/c/a"

  Scenario: Changes elsewhere don't end the wait
    When the object "/x" contains "2"
    And the object "/c/a/deeper" contains "3"
    Then the long-poll is still waiting
    When the object "/c/b" contains "4"
    Then the long-poll returns
    And the body is "4"

  Scenario: A change that has already happened is returned at once
    Given the object "/d/a" contains "1"
    When I long-poll "/d/"
    Then the long-poll returns
    And the body is "1"
