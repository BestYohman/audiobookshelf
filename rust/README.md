# Audiobookshelf in Rust

The server of this fork, rewritten to use less RAM. It uses the web pages in `client`, and the same database, folders, addresses and live events as the original (`server`), so the web page and the apps do not notice a difference, and it is possible to go back.

- `src` is the server. `main.rs` shows what happens at the start, `routes.rs` has all addresses.
- `tray` is the program next to the clock on Windows.
- `schema.sql` is the form of the database. Older databases are brought into it at the start (`src/migrate.rs`); the old file is kept beside the new one.
- `compare` compares the answers with the original server.
- `../scripts/upgrade-test` replaces the files of books in 13 ways and checks that they stay the same book.

## Building

```
cd client && npm ci && npm run generate        # the web pages, which become part of the program
cd ../rust && cargo build --workspace --release
```

`cargo test --workspace` runs the tests. The Windows installer is described in `../windows/README.md`.
