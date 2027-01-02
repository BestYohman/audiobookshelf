**Rewritten in Rust to use less RAM**

The server and the program next to the clock are new. In a test with 1,800 books on Linux the server used about 20 MB where the version before used 110 to 150 MB, and about 30 MB instead of 320 MB during a scan.

Everything works as before: web page, apps, users, listening positions, book upgrades, podcasts, e-books, backups and share links. The database keeps its form, so you can go back to v2.39.1 with its installer.

**Small improvements**

- "Server Messages" keeps its place while you read.
- The settings say what is wrong and warn before you choose an empty data folder.
- An update is checked before it is installed.
- Episodes in M4A format get their tags when they are downloaded.
- Before a backup is restored, it is checked, and the present database is kept in the `config` folder as `absdatabase-before-restore-<date>.sqlite` (the last three).
- Making an M4B file or writing tags does not begin if the drive has too little space. If the PC stops in the middle, the file is finished at the next start.
- When tags are written with a backup, or an M4B file is made, originals with equal names in different folders (CD 1, CD 2) are all kept.
- "Re-scan" right after a file was changed no longer loses own chapters, the order of tracks or the progress of podcast episodes. They also stay if only tags were written into the files.
- After an M4B file was made, the book can be played at once.
- If the PC stops during a scan, or a file can not be read for a moment, the next scan makes it good.
- Downloads as ZIP can have more than 4 GB.
- If the server should crash, it is started again.

**Installing**

Run the installer over the Audiobookshelf that is installed now, or choose "Check for Updates" in the menu of its icon. The data folder, port and settings stay, and the database is copied to `update-backups` in the data folder first.
