# Windows installer of this fork

The installer has the same identity as the original [audiobookshelf-windows](https://github.com/audiobookshelf/audiobookshelf-windows), so Windows installs it as an update: same folder, same data folder, same port and settings.

- `tray.patch` holds the changes to the original tray program and installer. They are applied to the commit named in `.github/workflows/release-fork.yml` when a release is built.
  - Updates only come from the releases of this repository, and only when they are newer.
  - The database is copied to `update-backups` in the data folder before anything is installed. The copy from before the first change to this fork is kept.
- `test-update.mjs` installs the original, uses it, installs this fork over it and checks that nothing is lost. The build runs it.
- `release-notes.md` is the text of the next release.

## Releasing

1. Raise the version in `package.json` and `client/package.json` (and both lock files).
2. Change `release-notes.md`.
3. Push to `book-upgrades` with `[release]` in the commit message.
