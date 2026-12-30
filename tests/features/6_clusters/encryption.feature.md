# Feature: Encryption between the servers

The servers of a cluster send each other all data. When they are on different machines without a
private network between them, give each of them a certificate. Then their connections are encrypted
with TLS 1.3, and both sides check who the other one is.

You need an authority of your own, which signs the certificates. Make it on a machine that you
trust, and keep `ca.key` there:

```sh
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 3650 \
  -subj "/CN=stashdb cluster" -keyout ca.key -out ca.pem
```

Then make a key and a certificate for each server, with its address from `--cluster`, but without the
port. If that is a name, write `DNS:one.example.org` instead of `IP:10.0.0.1`:

```sh
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 365 \
  -subj "/CN=stashdb 1" -addext "subjectAltName=IP:10.0.0.1" \
  -addext "basicConstraints=critical,CA:FALSE" \
  -CA ca.pem -CAkey ca.key -keyout server1.key -out server1.pem
```

Copy `ca.pem` and the two files of the server to its machine, and start it with them:

```sh
stashdb --listen 10.0.0.1:3000 --cluster $SERVERS --server 1 \
  --cluster-ca ca.pem --cluster-certificate server1.pem --cluster-key server1.key
```

This doesn't encrypt the connections of clients, which use the address in `--listen`. Put a proxy
in front of it if they need that.

## Rule: Only holders of a certificate can talk to the servers

**Whoever has a certificate from the authority can read and change everything**, so don't use an
authority that signs certificates for other purposes. Keep the keys secret.

That includes a server that has been removed: its certificate stays valid until it expires. If a key
has been stolen, replace the authority, as described below.

To use `/status` or [change the servers](changing_the_servers.feature.md), you need a certificate
too. That of a server will do:

```sh
curl --cacert ca.pem --cert server1.pem --key server1.key https://10.0.0.1:4000/status
```

### Scenario: An encrypted cluster

* Given an encrypted cluster of 3 servers
* When I PUT `hello` to `/a`
* Then the status is 201
* And GET `/a` returns `hello` on every server
* And server 1 answers somebody with a certificate
* But server 1 doesn't answer somebody without a certificate
* And server 1 doesn't answer somebody who doesn't encrypt

### Scenario: Adding a server

* Given an encrypted cluster of 3 servers
* And the object `/a` contains `hello`
* When a new server 4 is started
* And I add server 4
* Then the status is 200
* And the cluster consists of servers 1, 2, 3 and 4
* And GET `/a` returns `hello` on every server

`@slow`

### Scenario: A server with files from another authority

It gets no data, and the others don't count it.

* Given an encrypted cluster of 3 servers, of which only the first 2 have been started
* When server 3 is started with files from another authority
* And I PUT `hello` to `/a`
* Then the status is 503
* When server 3 is told to stop
* Then stderr mentions `no encrypted connection`
* When server 1 is told to stop
* Then stderr mentions `no encrypted connection`

`@slow`

### Scenario: A server without certificates

* Given an encrypted cluster of 3 servers, of which only the first 2 have been started
* When server 3 is started without certificates
* And I PUT `hello` to `/a`
* Then the status is 503

## Rule: A server only starts with files that the others will accept

Otherwise it would run, but nobody would talk to it. The server can only check its own files. When
two servers don't accept each other later, both log a warning that begins with `no encrypted
connection`.

### Scenario: A certificate for another address

* Given an encrypted cluster of 3 servers, of which only the first 2 have been started
* When I try to start server 3 with a certificate for `10.0.0.1`
* Then the server has exited with an error mentioning `the other servers wouldn't accept`

### Scenario: An expired certificate

* Given an encrypted cluster of 3 servers, of which only the first 2 have been started
* When I try to start server 3 with a certificate that has expired
* Then the server has exited with an error mentioning `expired`

### Scenario: A certificate from another authority

* Given an encrypted cluster of 3 servers, of which only the first 2 have been started
* When I try to start server 3 with a certificate from another authority
* Then the server has exited with an error mentioning `the other servers wouldn't accept`

### Scenario: The wrong key

* Given an encrypted cluster of 3 servers, of which only the first 2 have been started
* When I try to start server 3 with a certificate that belongs to another key
* Then the server has exited with an error mentioning `can't use the key`

### Scenario: A missing file

* When I try to start the server with `--cluster 1=127.0.0.1:4000 --server 1 --cluster-ca no.pem --cluster-certificate no.pem --cluster-key no.key`
* Then the server has exited with an error mentioning `can't read certificates from no.pem`

### Scenario: Only some of the options

* When I try to start the server with `--cluster 1=127.0.0.1:4000 --server 1 --cluster-ca ca.pem`
* Then the server has exited with an error mentioning `--cluster-key`

### Scenario: A server without a cluster

* When I try to start the server with `--cluster-ca ca.pem --cluster-certificate a.pem --cluster-key a.key`
* Then the server has exited with an error mentioning `only for servers with --cluster`

## Rule: Certificates can be replaced while the cluster is working

**Do it before they expire**, because servers with expired certificates can't make new connections.
The files are only read when a server starts, so restart one server at a time with its new
certificate, and wait until it takes part again.

A server that [moves to another address](changing_the_servers.feature.md) needs a new certificate too.

To replace the authority, `ca.pem` can contain the certificates of several. Restart all servers one by
one in each of three rounds:

1. Put the certificates of the old and the new authority in `ca.pem`.
2. Give each server a certificate from the new authority.
3. Remove the old authority from `ca.pem`.

### Scenario: New certificates

* Given an encrypted cluster of 3 servers
* And the object `/a` contains `hello`
* When each server in turn is restarted with a new certificate
* Then GET `/a` returns `hello` on every server

### Scenario: A new authority

* Given an encrypted cluster of 3 servers
* And the object `/a` contains `hello`
* When the authority is replaced in three rounds
* Then GET `/a` returns `hello` on every server
* When I PUT `still here` to `/a`
* Then the status is 204

## Rule: Encryption is for all servers or none

Servers with certificates never talk to servers without them. To encrypt a cluster that exists,
stop all servers, and start them with certificates. The cluster doesn't work in the meantime, but
keeps its data.

### Scenario: Encrypting a cluster that has data

* Given a cluster of 3 servers
* And the object `/a` contains `hello`
* When all servers are killed, and started again with certificates
* Then GET `/a` returns `hello` on every server
* And server 1 doesn't answer somebody who doesn't encrypt
