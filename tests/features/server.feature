Feature: Running the server
  stashdb is one executable that serves HTTP.

  Scenario: The server answers HTTP requests
    Given a running server
    When I GET "/"
    Then I get a response

  Scenario: The server creates its data directory
    Given a running server
    Then the data directory exists

  Scenario: The server stops cleanly when asked to
    Given a running server
    When the server is told to stop
    Then the server has exited successfully

  Scenario: The server refuses to start without a usable data directory
    Given a file where the data directory should be
    When I try to start the server
    Then the server has exited with an error mentioning "data directory"
