# stashdb

An HTTP server that stores what you `PUT` to a path, and returns exactly the same thing when
you `GET` it. Paths that end in `/` are collections, which tell what has changed. Several
servers can form a cluster that survives the failure of one of them.

```sh
cargo run --release -- --data-dir /tmp/stash
curl -i -X PUT http://127.0.0.1:3000/notes/1 -H 'Content-Type: text/plain' -d 'Buy milk'
curl -i http://127.0.0.1:3000/notes/1
```

[`stash`](tests/features/7_command_line/reading_and_writing.feature.md) is a command line client, for when
`curl` is too much trouble.

- **[Documentation](tests/features/README.md)**: what stashdb does, and how to use it. Start
  here, also if you are going to change the code.
- [DOCUMENTING.md](DOCUMENTING.md): how the documentation is written and kept correct.
- [ARCHITECTURE.md](ARCHITECTURE.md): the design, and the reasons behind it.
- [BACKLOG.md](BACKLOG.md): features for later.

## License

[MIT](LICENSE)
