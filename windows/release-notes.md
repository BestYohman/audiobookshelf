**Pages open faster**

Every click in the web page waited for a list of all authors, genres and series. Version 2.40.0 read the whole database for it each time, which took seconds with a large library on Windows. Now this list and the home page are ready until something changes.

In a test on Windows with 20,000 books:

| | 2.40.0 | 2.40.1, first time | 2.40.1, after that |
|---|---|---|---|
| The list that every click waits for | 1.7 s | 0.1 s | 0.02 s |
| Search | 1.4 s | 0.2 s | 0.2 s |
| Books of one genre | 0.6 s | 0.1 s | 0.1 s |

It does not need more RAM. The first start takes a few seconds longer, as the database gets two small indexes. You can still go back to v2.39.1 with its installer.

If a page takes more than a second, "Server Messages" says which one.

**Installing**

Choose "Check for Updates" in the menu of the icon, or run the installer over the Audiobookshelf that is installed now. The data folder, port and settings stay, and the database is copied to `update-backups` in the data folder first.
