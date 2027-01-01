# Comparison with the original server

Runs about 1,100 steps on the original server (Node, in `server/`) and on this one, with the same books, podcasts and a pretend internet, and compares the answers, live events, files and databases. Only for Linux, as root, on a computer that is not needed for anything else: it writes to `/tmp/cmp` and adds names to `/etc/hosts`.

It needs `ffmpeg` in `/usr/local/bin`, `ffprobe` in `/usr/bin`, `zip`, `unzip` and `openssl`.

```
npm ci && npx tsc -p tsconfig.server.json      # the original server, in the main folder
cargo build --release                          # this server, in rust
cd rust/compare && npm install
node lib.mjs                                   # makes the books and podcasts
node run.mjs node && node run.mjs rust
node diff.mjs 100                              # the first 100 steps that differ
```

What still differs is on purpose, or depends on the moment: random shelves, the order of books that were added in the same millisecond, and mistakes of the original that are not repeated here (the year from Google Books, feed addresses after matching a podcast, text that is encoded twice in an OPML file, feed dates in the wrong time zone).
