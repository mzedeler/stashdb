# Feature: Running a command for each change

`stash each` runs a command for every object in a collection, one after the other. It remembers how far it
has come, so the next time it only runs the command for what has changed since:

```sh
stash each http://127.0.0.1:3000/notes/ -- sh -c 'echo "$STASH_EVENT $STASH_PATH"; cat'
```

With `--follow`, it waits for more at the end. It reads the [change
feed](../4_collections/change_feed.feature.md), and does everything that is needed to do that correctly.

## Background:

* Given a running server

## Rule: The command gets one change at a time

What comes after `--` is the command, with its arguments. The object is its stdin, without compression,
and the rest is in the environment:

- `STASH_EVENT` is `object`, `collection` or `deleted`.
- `STASH_PATH` and `STASH_URL` say what it is about.
- `STASH_TYPE` is the content type of an object, if it has one.

An object is downloaded completely before the command starts, so the command never gets a part of one.

There is no shell, unless you ask for one with `sh -c`. Don't put names from `STASH_PATH` into a command
without quotes.

### Scenario: All objects

* Given the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* When I run `stash each http://server/c/ -- sh -c 'echo $STASH_EVENT $STASH_PATH $(cat)'`
* Then it prints:
  ```text
  object /c/a 1
  object /c/b 2
  ```

### Scenario: Collections and deletions

* Given the object `/c/a` contains `1`
* And the object `/c/d/x` contains `2`
* When I DELETE `/c/a`
* And I run `stash each http://server/c/ -- sh -c 'echo $STASH_EVENT $STASH_URL'`
* Then it prints:
  ```text
  collection http://server/c/d/
  deleted http://server/c/a
  ```

### Scenario: The content type

* When I PUT `hello` to `/c/a` with headers:
  | Header       | Value      |
  |--------------|------------|
  | Content-Type | text/plain |
* And I run `stash each http://server/c/ -- sh -c 'echo $STASH_TYPE'`
* Then it prints:
  ```text
  text/plain
  ```

### Scenario: The command doesn't need the object

* When I PUT 1000000 bytes of text to `/c/a`
* And I run `stash each http://server/c/ -- echo something`
* Then it prints:
  ```text
  something
  ```

### Scenario: A download that breaks off

* Given a server at `http://broken-server` that breaks off every answer halfway
* When I run `stash each http://broken-server/c/ -- echo something`
* Then the exit code is 1
* And stdout is empty
* And stderr mentions `end of file before message length reached`

## Rule: It continues where it was

The position is saved after each change, in a file in `$XDG_STATE_HOME/stash`, which is usually
`~/.local/state/stash`. `--state` names another file.

There is one position for each collection and reader. To do two different things with the same
collection, give the readers names with `--as`. The same reader can't run twice at the same time.

`--restart` begins again with everything that is in the collection now.

### Scenario: Only what is new

* Given the object `/c/a` contains `1`
* When I run `stash each http://server/c/ -- sh -c 'echo $STASH_PATH'`
* And the object `/c/b` contains `2`
* And I run `stash each http://server/c/ -- sh -c 'echo $STASH_PATH'`
* Then it prints:
  ```text
  /c/b
  ```
* When I run `stash each http://server/c/ -- sh -c 'echo $STASH_PATH'`
* Then it prints nothing
* And the exit code is 0

### Scenario Outline: Another reader has another position

* Given the object `/c/a` contains `1`
* When I run `stash each http://server/c/ -- cat`
* And I run `stash each <option> http://server/c/ -- cat`
* Then it prints:
  ```text
  1
  ```

#### Examples:

| option            |
|-------------------|
| --as backup       |
| --state ./my-file |
| --restart         |

### Scenario: Readers with names continue too

* Given the object `/c/a` contains `1`
* When I run `stash each --as backup http://server/c/ -- cat`
* And the object `/c/b` contains `2`
* And I run `stash each --as backup http://server/c/ -- cat`
* Then it prints:
  ```text
  2
  ```

### Scenario: A file for the position

* Given the object `/c/a` contains `1`
* When I run `stash each --state new/position http://server/c/ -- cat`
* And the object `/c/b` contains `2`
* And I run `stash each --state new/position http://server/c/ -- cat`
* Then it prints:
  ```text
  2
  ```

### Scenario: The file is for another collection

* Given the object `/c/a` contains `1`
* And the object `/d/a` contains `2`
* When I run `stash each --state position http://server/c/ -- cat`
* And I run `stash each --state position http://server/d/ -- cat`
* Then the exit code is 1
* And stdout is empty
* And stderr mentions `position is for http://server/c/`

### Scenario: The file is something else

It isn't overwritten.

* Given the object `/c/a` contains `1`
* When I run `echo precious > file; stash each --state file http://server/c/ -- cat`
* Then the exit code is 1
* And stderr mentions `isn't a position that stash has saved`
* When I run `cat file`
* Then it prints:
  ```text
  precious
  ```

### Scenario: The same reader twice at the same time

* Given the object `/c/a` contains `1`
* When I run `stash each http://server/c/ -- stash each http://server/c/ -- cat`
* Then the exit code is 1
* And stderr mentions `already running`

## Rule: A change is done when the command succeeds

If the command fails, `stash` stops, and the command gets the same change the next time. So nothing is left
out. But if `stash` itself is killed at a bad moment, a command that has succeeded can be run again for the
same change. Use commands that don't mind.

### Scenario: The command fails

* Given the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* When I run `stash each http://server/c/ -- grep 1`
* Then it prints:
  ```text
  1
  ```
* And the exit code is 1
* And stderr mentions `grep failed for http://server/c/b`
* When I run `stash each http://server/c/ -- cat`
* Then it prints:
  ```text
  2
  ```

### Scenario: The command doesn't exist

* Given the object `/c/a` contains `1`
* When I run `stash each http://server/c/ -- no-such-program`
* Then the exit code is 1
* And stderr mentions `can't run no-such-program`
* When I run `stash each http://server/c/ -- cat`
* Then it prints:
  ```text
  1
  ```

## Rule: It says when it may have missed something

Deletions are only remembered [for a while](../4_collections/deletions.feature.md). If `stash` comes back too
late, it stops with the exit code 3 instead of continuing as if nothing had happened. Every time, until you
begin again with `--restart`.

If you keep a copy, delete what you don't come across then.

### Scenario: Coming back too late

* Given a running server with `--keep-tombstones 1s`
* And the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* When I run `stash each http://server/c/ -- cat`
* And I DELETE `/c/a`
* And 2 seconds pass
* And I run `stash each http://server/c/ -- cat`
* Then the exit code is 3
* And stderr mentions `deletions may have been missed`
* When I run `stash each --restart http://server/c/ -- cat`
* Then it prints:
  ```text
  2
  ```

### Scenario: The collection doesn't exist

* When I run `stash each http://server/c/ -- cat`
* Then the exit code is 1
* And stderr mentions `404 Not Found`

### Scenario Outline: The URL isn't just a collection

* When I run `stash each <url> -- cat`
* Then the exit code is 1
* And stderr mentions `<problem>`

#### Examples:

| url                            | problem                  |
|--------------------------------|--------------------------|
| http://server/c                | isn't a collection       |
| http://server/c/?lastRevision=7 | something after the path |

## Rule: With --follow it waits for more

It uses [long polling](../4_collections/long_polling.feature.md), so changes arrive at once. If the server
can't be reached for a while, it tries again. But it gives up if the first request fails, because the URL is
probably wrong then.

### Scenario: Changes arrive when they happen

* Given the object `/c/a` contains `1`
* When I run `stash each --follow http://server/c/ -- sh -c 'echo $STASH_EVENT $STASH_PATH'` in the background
* Then it has soon printed:
  ```text
  object /c/a
  ```
* When I DELETE `/c/a`
* And the object `/c/b` contains `2`
* Then it has soon printed:
  ```text
  object /c/a
  deleted /c/a
  object /c/b
  ```

### Scenario: The server is away for a while

* Given the object `/c/a` contains `1`
* When I run `stash each --follow http://server/c/ -- sh -c 'echo $STASH_EVENT $STASH_PATH'` in the background
* Then it has soon printed:
  ```text
  object /c/a
  ```
* When the server is killed, and started again at the same address after a second
* Then stderr soon mentions `Trying again in 1 s`
* When the object `/c/b` contains `2`
* Then it has soon printed:
  ```text
  object /c/a
  object /c/b
  ```

`@slow`

### Scenario: Nothing happens for a long time

* Given the object `/c/a` contains `1`
* When I run `stash each --follow http://server/c/ -- sh -c 'echo $STASH_EVENT $STASH_PATH'` in the background
* And 52 seconds pass
* And the object `/c/b` contains `2`
* Then it has soon printed:
  ```text
  object /c/a
  object /c/b
  ```

### Scenario: It is killed, and continues later

* Given the object `/c/a` contains `1`
* When I run `stash each --follow http://server/c/ -- sh -c 'echo $STASH_EVENT $STASH_PATH'` in the background
* Then it has soon printed:
  ```text
  object /c/a
  ```
* When 1 seconds pass
* And the command in the background is killed
* And the object `/c/b` contains `2`
* And I run `stash each http://server/c/ -- sh -c 'echo $STASH_EVENT $STASH_PATH'`
* Then it prints:
  ```text
  object /c/b
  ```

### Scenario: The command fails while following

* Given the object `/c/a` contains `1`
* When I run `stash each --follow http://server/c/ -- false`
* Then the exit code is 1
* And stderr mentions `false failed for http://server/c/a`

### Scenario Outline: The first request fails

* When I run `stash each --follow <url> -- cat`
* Then the exit code is 1
* And stderr mentions `<problem>`

#### Examples:

| url                   | problem            |
|-----------------------|--------------------|
| http://127.0.0.1:1/c/ | Connection refused |
| http://server/c/      | 404 Not Found      |
