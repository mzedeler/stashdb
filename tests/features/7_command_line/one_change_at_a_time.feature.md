# Feature: Printing one change at a time

`stash next` prints the next object in a collection, and remembers that it did. Run it again for the one
after that:

```sh
stash next http://127.0.0.1:3000/notes/
```

It is good for looking around. In scripts, [`stash each`](following_changes.feature.md) is
usually better: `stash next` can't know whether you have really used what it printed, and goes on anyway.

## Background:

* Given a running server

## Rule: The object goes to stdout, and the rest to stderr

On stderr is a line with what has happened, `object`, `collection` or `deleted`, and the path. So
`stash next … > file` stores just the object.

### Scenario: One object after the other

* Given the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* When I run `stash next http://server/c/`
* Then it prints:
  ```text
  1
  ```
* And stderr mentions `object /c/a`
* When I run `stash next http://server/c/`
* Then it prints:
  ```text
  2
  ```
* And stderr mentions `object /c/b`

### Scenario: An object that was uploaded with compression

* When I PUT 100000 bytes of text to `/c/a` as `br`
* And I run `stash next http://server/c/ | wc -c`
* Then it prints:
  ```text
  100000
  ```

## Rule: The exit code says what it was

Nothing on stdout can mean several things, also that the object is empty. So scripts should look at the exit
code:

- 0: an object
- 1: something went wrong, and the position is the same as before
- 2: the arguments are wrong
- 3: deletions may have been missed. Begin again with `--restart`
- 4: there is nothing new
- 5: something was deleted
- 6: there is a new collection

### Scenario: Everything but an object

* Given the object `/c/a` contains `1`
* And the object `/c/b/x` contains `2`
* When I DELETE `/c/a`
* And I run `stash next http://server/c/`
* Then the exit code is 6
* And stdout is empty
* And stderr mentions `collection /c/b/`
* When I run `stash next http://server/c/`
* Then the exit code is 5
* And stdout is empty
* And stderr mentions `deleted /c/a`
* When I run `stash next http://server/c/`
* Then the exit code is 4
* And it prints nothing

### Scenario: An empty object

* Given the object `/c/a` contains ""
* When I run `stash next http://server/c/`
* Then the exit code is 0
* And stdout is empty

### Scenario: Coming back too late

* Given a running server with `--keep-tombstones 1s`
* And the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* When I run `stash next http://server/c/`
* And I run `stash next http://server/c/`
* And I DELETE `/c/a`
* And 2 seconds pass
* And I run `stash next http://server/c/`
* Then the exit code is 3
* And stderr mentions `deletions may have been missed`
* When I run `stash next --restart http://server/c/`
* Then it prints:
  ```text
  2
  ```

### Scenario: The object can't be written

* Given the object `/c/a` contains `1`
* When I run `stash next http://server/c/ > /dev/full`
* Then the exit code is 1
* And stderr mentions `No space left on device`
* When I run `stash next http://server/c/`
* Then it prints:
  ```text
  1
  ```

### Scenario: A download that breaks off

* Given a server at `http://broken-server` that breaks off every answer halfway
* When I run `stash next http://broken-server/c/`
* Then the exit code is 1
* And stdout is empty

### Scenario Outline: There is no such collection

* When I run `stash next <url>`
* Then the exit code is 1
* And stderr mentions `<problem>`

#### Examples:

| url              | problem            |
|------------------|--------------------|
| http://server/c/ | 404 Not Found      |
| http://server/c  | isn't a collection |

## Rule: The position is the one that stash each uses

`--as`, `--state` and `--restart` work [in the same way](following_changes.feature.md). So you can
look at a few changes with `stash next`, and handle the rest with `stash each`. Use `--as` if you only
want to look, without taking a change away from a script.

### Scenario: Continuing with stash each

* Given the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* When I run `stash next http://server/c/`
* And I run `stash each http://server/c/ -- cat`
* Then it prints:
  ```text
  2
  ```

### Scenario Outline: Another position

* Given the object `/c/a` contains `1`
* And the object `/c/b` contains `2`
* When I run `stash next http://server/c/`
* And I run `stash next <option> http://server/c/`
* Then it prints:
  ```text
  1
  ```
* When I run `stash next <again> http://server/c/`
* Then it prints:
  ```text
  2
  ```

#### Examples:

| option        | again         |
|---------------|---------------|
| --as visitor  | --as visitor  |
| --state file  | --state file  |
| --restart     | --as default  |
