Feature: Durability
  Once a write has been acknowledged, it is not lost.

  Background:
    Given a running server

  Scenario: Objects survive a restart
    When I PUT "hello" to "/a" with headers:
      | Content-Type | text/plain |
    And the server is restarted
    And I GET "/a"
    Then the status is 200
    And the body is "hello"
    And the header "Content-Type" is "text/plain"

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
