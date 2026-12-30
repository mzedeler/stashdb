# Feature: Losing most servers

When more than half of the servers are lost forever, the cluster stops. One of the survivors can
then be told to forget the others and continue alone:

```sh
curl http://10.0.0.3:4000/status                                  # compare the survivors
stashdb --data-dir data --forget-other-servers                    # while the server is stopped
```

**This can lose changes.** A change is acknowledged when a majority has it, and perhaps only the
lost servers did. Use it only if they, or their disks, can't be brought back. If a majority still
works, [remove the lost servers](changing_the_servers.feature.md) instead.

1. Compare `newest` in the `/status` of all survivors. It consists of two numbers, of which the
   first counts most. Choose the server where it is highest, because it has the latest changes.
2. Stop all survivors.
3. Run the command above on the chosen one. It does its work and exits.
4. Start that server as usual. It is a cluster of one now.
5. Empty the data directories of the other survivors, start them, and
   [add them](changing_the_servers.feature.md) one by one.

## Rule: The chosen server continues with the data it has

It has the same number and address as before, and the old list in `--cluster` does no harm.

The server can be interrupted at any time meanwhile, see
[`separating_a_server_can_be_interrupted`](../../../src/raft/mod.rs).

### Scenario: From three servers to one, and back to three

* Given a cluster of 3 servers
* And the object `/a` contains `hello`
* And GET `/a` returns `hello` on every server
* When servers 1 and 2 are lost forever
* And server 3 is stopped, and forgets the other servers
* Then stdout mentions `have been forgotten`
* When server 3 is started
* Then GET `/a` returns `hello` on every server
* And the cluster consists of server 3
* When I PUT `still here` to `/a`
* Then the status is 204
* When a new server 4 is started
* And I add server 4
* And a new server 5 is started
* And I add server 5
* Then the cluster consists of servers 3, 4 and 5
* And GET `/a` returns `still here` on every server

## Rule: The forgotten servers can't come back

They may have changes that the chosen server doesn't have, and the other way round. A forgotten
server that starts with its old data notices that it doesn't belong to the cluster anymore, and
stops.

**Don't start several forgotten servers with their old data.** If they are a majority of the old
cluster, they can't tell that it has ended, and go on as a second one.

### Scenario: A server turns up again

* Given a cluster of 3 servers
* And the object `/a` contains `old`
* And GET `/a` returns `old` on every server
* When server 1 is killed
* And server 2 is killed
* And server 3 is stopped, and forgets the other servers
* And server 3 is started
* And I use server 3
* And I PUT `new` to `/a`
* Then the status is 204
* When that server is started again
* And that server stops by itself
* Then the server has exited with an error mentioning `removed from the cluster`
* And GET `/a` returns `new`

## Rule: It is refused when it isn't necessary

The command asks the other servers whether the cluster works. It can only ask those that it can
reach, so don't rely on that. An [encrypted cluster](encryption.feature.md) only answers if the
command gets the same certificates as the server. When something accepts connections at the address
of another server, but doesn't answer, the command refuses to go on.

### Scenario: The other servers still work

* Given a cluster of 3 servers
* And the object `/a` contains `hello`
* And GET `/a` returns `hello` on every server
* When server 3 is killed
* And another server leads
* And I try to make server 3 forget the other servers
* Then the server has exited with an error mentioning `the cluster works`
* When that server is started again
* Then the cluster consists of servers 1, 2 and 3

### Scenario: The certificates are missing

* Given an encrypted cluster of 3 servers
* When server 3 is killed
* And another server leads
* And I try to make server 3 forget the other servers without giving certificates
* Then the server has exited with an error mentioning `this needs the same certificates as usual`
* When I try to make server 3 forget the other servers
* Then the server has exited with an error mentioning `the cluster works`

### Scenario: The server is still running

* Given a cluster of 3 servers
* When I try to make server 3 forget the other servers
* Then the server has exited with an error mentioning `can't open the database`
