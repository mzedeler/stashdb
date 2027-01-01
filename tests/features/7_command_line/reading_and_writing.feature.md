# Feature: Reading and writing with stash

`stash` is a command line client for stashdb. It has no settings, and does what you usually want:

```sh
cargo install --path . --bin stash
echo 'Buy milk' | stash put http://127.0.0.1:3000/notes/1
stash get http://127.0.0.1:3000/notes/1
stash get http://127.0.0.1:3000/notes/
```

Everything that it does can also be done with `curl`, which is better for conditional requests and other
details of HTTP. `stash help` lists the commands.

The scenarios run the commands in a shell. `http://server` stands for the address of the server.

## Background:

* Given a running server

## Rule: put stores what comes from stdin

It prints nothing when that has worked. An object that is there already is replaced.

In a pipe, `stash` can't tell whether the program before it has failed. With `set -o pipefail`, a script
notices, but what has come through is stored anyway.

### Scenario: Storing something and getting it back

* When I run `echo hello | stash put http://server/a`
* Then it prints nothing
* And the exit code is 0
* When I run `stash get http://server/a`
* Then it prints:
  ```text
  hello
  ```

### Scenario: The content type

It is `application/octet-stream` unless you say otherwise.

* When I run `echo hello | stash put http://server/a`
* And I GET `/a`
* Then the header `Content-Type` is `application/octet-stream`
* When I run `echo hello | stash put --type text/plain http://server/a`
* And I GET `/a`
* Then the header `Content-Type` is `text/plain`

### Scenario: A collection can't be replaced

* When I run `echo hello | stash put http://server/c/`
* Then the exit code is 1
* And stderr mentions `is a collection`

### Scenario: The server refuses it

* Given a running server with `--max-object-size 1000`
* When I run `head -c 1001 /dev/zero | stash put http://server/a`
* Then the exit code is 1
* And stderr mentions `413 Payload Too Large`

### Scenario: An object is in the way

* Given the object `/a` contains `1`
* When I run `echo hello | stash put http://server/a/b`
* Then the exit code is 1
* And stderr mentions `/a is an object`

## Rule: post adds an object to a collection

The server picks the name. `stash` prints the URL, so that a script can use it.

### Scenario: Adding an object

* When I run `stash get $(echo hello | stash post http://server/c/)`
* Then it prints:
  ```text
  hello
  ```
* When I run `echo hello | stash post --type text/plain http://server/c/`
* Then stdout mentions `http://server/c/`

### Scenario: The content type

* When I run `echo hello | stash post --type text/plain http://server/c/`
* And I GET `/c/`
* Then the header `Content-Type` is `text/plain`

### Scenario: An object isn't a collection

* When I run `echo hello | stash post http://server/c`
* Then the exit code is 1
* And stderr mentions `isn't a collection`

## Rule: get prints an object

It is never compressed, however it was uploaded. So `stash get` can be used in a pipe without thinking
about [compression](../2_objects/compression.feature.md), which is still used for the transfer.

### Scenario Outline: An object that was uploaded with compression

* When I PUT 100000 bytes of text to `/a` as `<encoding>`
* And I run `stash get http://server/a | wc -c`
* Then it prints:
  ```text
  100000
  ```

#### Examples:

| encoding |
|----------|
| identity |
| gzip     |
| br       |

### Scenario: The object doesn't exist

* When I run `stash get http://server/a`
* Then the exit code is 1
* And stdout is empty
* And stderr mentions `404 Not Found`

### Scenario: The encoding isn't supported

`stash` can't undo several encodings on top of each other.

* When I PUT `hello` to `/a` with headers:
  | Header           | Value          |
  |------------------|----------------|
  | Content-Encoding | compress, gzip |
* And I run `stash get http://server/a`
* Then the exit code is 1
* And stderr mentions `406 Not Acceptable`

### Scenario: The connection breaks

What has come before that is printed, so look at the exit code.

* Given a server at `http://broken-server` that breaks off every answer halfway
* When I run `stash get http://broken-server/a`
* Then the exit code is 1
* And stdout mentions `half`
* And stderr mentions `end of file before message length reached`

### Scenario: The reader has seen enough

* When I PUT 1000000 bytes of text to `/a`
* And I run `stash get http://server/a | head -c 9`
* Then it prints:
  ```text
  The quick
  ```
* And stderr is empty

## Rule: get prints the paths of what is in a collection

There is one on each line, in order of the names. Those of collections end in `/`. It comes from a
[listing](../4_collections/listing.feature.md), and all its pages are read.

To get the objects themselves, use [`stash each`](following_changes.feature.md) or
[`stash next`](one_change_at_a_time.feature.md).

### Scenario: Objects and collections

* Given the object `/c/b` contains `1`
* And the object `/c/a/x` contains `2`
* When I run `stash get http://server/c/`
* Then it prints:
  ```text
  /c/a/
  /c/b
  ```

### Scenario: The server alone means the root

* Given the object `/a` contains `1`
* When I run `stash get http://server`
* Then it prints:
  ```text
  /a
  ```

### Scenario: The collection doesn't exist

* When I run `stash get http://server/c/`
* Then the exit code is 1
* And stderr mentions `404 Not Found`

`@slow`

### Scenario: More objects than there are on a page

* Given 10001 objects in `/c/`
* When I run `stash get http://server/c/ | wc -l`
* Then it prints:
  ```text
  10001
  ```

## Rule: delete removes an object

It prints nothing when that has worked. If there is no such object, that is an error.

### Scenario: Deleting an object

* Given the object `/a` contains `1`
* When I run `stash delete http://server/a`
* Then it prints nothing
* And the exit code is 0
* When I GET `/a`
* Then the status is 404

### Scenario: There is nothing to delete

* When I run `stash delete http://server/a`
* Then the exit code is 1
* And stderr mentions `404 Not Found`

### Scenario: A collection can't be deleted as a whole

* Given the object `/c/a` contains `1`
* When I run `stash delete http://server/c/`
* Then the exit code is 1
* And stderr mentions `is a collection`
* And GET `/c/a` returns `1`

## Rule: Errors go to stderr, and the exit code tells

It is 0 when everything has worked, 1 if not, and 2 if the arguments are wrong. Then nothing has been sent
to the server. [`stash each`](following_changes.feature.md) and
[`stash next`](one_change_at_a_time.feature.md) have some more.

### Scenario Outline: The server can't be reached

* When I run `echo hello | stash <command>`
* Then the exit code is 1
* And stdout is empty
* And stderr mentions `Connection refused`

#### Examples:

| command                            |
|------------------------------------|
| get http://127.0.0.1:1/a           |
| get http://127.0.0.1:1/c/          |
| put http://127.0.0.1:1/a           |
| post http://127.0.0.1:1/c/         |
| delete http://127.0.0.1:1/a        |
| next http://127.0.0.1:1/c/         |
| each http://127.0.0.1:1/c/ -- cat  |

### Scenario Outline: The URL has to be complete

`http://` is easy to forget.

* When I run `echo hello | stash <command>`
* Then the exit code is 2
* And stdout is empty
* And stderr mentions `begins with http://`

#### Examples:

| command                      |
|------------------------------|
| get localhost:3000/a         |
| put localhost:3000/a         |
| post localhost:3000/c/       |
| delete localhost:3000/a      |
| next localhost:3000/c/       |
| each localhost:3000/c/ -- cat |

### Scenario Outline: Arguments that make no sense

* When I run `stash <arguments>`
* Then the exit code is 2
* And stdout is empty
* And stderr mentions `Usage: stash`

#### Examples:

| arguments                                       |
|-------------------------------------------------|
| steal http://server/a                           |
| get                                             |
| get --type text/plain http://server/a           |
| each http://server/c/                           |
| each --as me --state file http://server/c/ -- cat |
| next --as me --state file http://server/c/      |

### Scenario: No arguments at all

* When I run `stash`
* Then the exit code is 2
* And stderr mentions `Usage: stash`

### Scenario Outline: Help

* When I run `stash <option>`
* Then the exit code is 0
* And stdout mentions `<text>`

#### Examples:

| option      | text                |
|-------------|---------------------|
| help        | Usage: stash        |
| each --help | STASH_EVENT         |
| next --help | The exit code is 0  |
| --version   | stash 3             |
