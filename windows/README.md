# Windows program and installer of this fork

The program next to the clock is in `rust/tray`, the server in `rust`. The installer has the same identity as the original [audiobookshelf-windows](https://github.com/audiobookshelf/audiobookshelf-windows), so Windows installs it as an update: same folder, same data folder, same port and settings.

- `installer.iss` is the installer (Inno Setup 6).
  - The database is copied to `update-backups` in the data folder before anything is installed. The copy from before the first change to this fork is kept.
- `test-update.mjs` installs the original, uses it, installs this fork over it and checks that nothing is lost. It also goes back to the version before and forward again, lets the program update itself, and uninstalls it. The build runs it.
- `release-notes.md` is the text of the next release.

Updates only come from the releases of this repository, and only when they are newer.

## Releasing

1. Raise the version in `rust/Cargo.toml` (then run `cargo check` there), `package.json` and `client/package.json` (and their lock files).
2. Change `release-notes.md`.
3. Push to `rust` with `[release]` in the commit message.
