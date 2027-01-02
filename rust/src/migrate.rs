//! Brings a database of an older version into the form of today. It is compared with the form that this program makes,
//! so the steps of every single version in between are not needed.
use crate::{error, info, warn};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub const SCHEMA: &str = include_str!("../schema.sql");
/// The newest version of the original that has this form. It stays in the database, so that the original opens it too.
pub const FORM_VERSION: &str = "2.39.1";

/// Kind and name of every table, index and trigger, and how it is made
fn parts(conn: &Connection) -> Result<Vec<(String, String, String)>> {
    let mut statement = conn.prepare("SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'index' THEN 1 ELSE 2 END")?;
    let rows = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn columns(conn: &Connection, schema: &str, table: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare(&format!("SELECT name FROM pragma_table_info('{table}', '{schema}')"))?;
    let rows = statement.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn count(conn: &Connection, sql: &str) -> Result<i64> {
    Ok(conn.query_row(sql, [], |r| r.get(0))?)
}

/// Called before the database is opened
pub fn run(path: &str) -> Result<()> {
    let model = Connection::open_in_memory()?;
    model.execute_batch(SCHEMA).context("The form in the program is not valid")?;
    let wanted = parts(&model)?;
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    let known: HashMap<String, String> = parts(&conn).context("The file is not a database")?.into_iter().map(|(kind, name, _)| (name, kind)).collect();
    ensure!(known.contains_key("libraryItems") && known.contains_key("users"), "The file \"{path}\" is not a database of Audiobookshelf");
    let mut is_old = false;
    for (_, table, _) in wanted.iter().filter(|(kind, name, _)| kind == "table" && known.contains_key(name)) {
        let has = columns(&conn, "main", table)?;
        is_old |= columns(&model, "main", table)?.iter().any(|c| !has.contains(c));
    }
    if is_old {
        drop(conn);
        return rebuild(path, &wanted);
    }
    for (kind, name, sql) in wanted.iter().filter(|(_, name, _)| !known.contains_key(name)) {
        info!("[Database] Adding {kind} {name}");
        if let Err(err) = conn.execute_batch(sql) {
            warn!("[Database] {kind} {name} can not be added: {err}");
        }
    }
    Ok(())
}

/// The computer may have stopped after the old database got its other name, and before the new one got its own
pub fn finish(path: &str) -> Result<()> {
    let folder = Path::new(path).parent().context("no folder")?;
    let new = folder.join("absdatabase.new.sqlite");
    if Path::new(path).exists() || !new.exists() {
        return Ok(());
    }
    let is_complete = Connection::open_with_flags(&new, OpenFlags::SQLITE_OPEN_READ_ONLY).is_ok_and(|conn| {
        let works = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get::<_, String>(0)).is_ok_and(|check| check == "ok");
        works && count(&conn, "SELECT COUNT(*) FROM users").is_ok_and(|n| n > 0)
    });
    ensure!(is_complete, "The database \"{path}\" is gone, and \"{}\" is not complete. The database from before is beside it, its name starts with \"absdatabase.v\"", new.display());
    warn!("[Database] The change to the form of today was not finished the last time. It is finished now");
    std::fs::rename(&new, path).context("Failed to put the new database in place")
}

/// Writes everything into a new file. The old file is kept beside it.
fn rebuild(path: &str, wanted: &[(String, String, String)]) -> Result<()> {
    let folder = Path::new(path).parent().context("no folder")?;
    let new = folder.join("absdatabase.new.sqlite");
    let _ = std::fs::remove_file(&new);
    let version = {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.query_row("SELECT value FROM migrationsMeta WHERE key = 'version'", [], |r| r.get::<_, String>(0)).unwrap_or_else(|_| "2.0".into())
    };
    info!("[Database] The database is from version {version}. It is brought into the form of today");
    let result = fill(path, &new.to_string_lossy(), wanted);
    if let Err(err) = result {
        let _ = std::fs::remove_file(&new);
        return Err(err.context("The old database was not changed"));
    }
    // It has to be on the drive completely before the old one goes away
    std::fs::OpenOptions::new().write(true).open(&new).and_then(|f| f.sync_all()).context("The new database can not be saved")?;
    let old = folder.join(format!("absdatabase.v{}.sqlite", version.replace(|c: char| !c.is_ascii_alphanumeric() && c != '.', "")));
    std::fs::rename(path, &old).with_context(|| format!("Failed to rename the old database to \"{}\"", old.display()))?;
    if let Err(err) = std::fs::rename(&new, path) {
        std::fs::rename(&old, path)?;
        bail!("Failed to put the new database in place: {err}");
    }
    info!("[Database] Done. The old database is \"{}\"", old.display());
    Ok(())
}

fn fill(old: &str, new: &str, wanted: &[(String, String, String)]) -> Result<()> {
    let conn = Connection::open(new)?;
    conn.execute_batch("PRAGMA foreign_keys = OFF; PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY;")?;
    let make = |kinds: &[&str]| -> Result<()> {
        for (kind, name, sql) in wanted.iter().filter(|(kind, _, _)| kinds.contains(&kind.as_str())) {
            conn.execute_batch(sql).with_context(|| format!("{kind} {name}"))?;
        }
        Ok(())
    };
    make(&["table"])?;
    conn.execute("ATTACH DATABASE ? AS old", [old])?;
    let old_tables: HashSet<String> = {
        let mut statement = conn.prepare("SELECT name FROM old.sqlite_master WHERE type = 'table'")?;
        let rows = statement.query_map([], |r| r.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    conn.execute_batch("BEGIN")?;
    for (_, table, _) in wanted.iter().filter(|(kind, name, _)| kind == "table" && old_tables.contains(name) && name != "migrationsMeta") {
        let has = columns(&conn, "old", table)?;
        let common: Vec<String> = columns(&conn, "main", table)?.into_iter().filter(|c| has.contains(c)).map(|c| format!("`{c}`")).collect();
        let list = common.join(", ");
        conn.execute(&format!("INSERT OR IGNORE INTO main.`{table}` ({list}) SELECT {list} FROM old.`{table}` ORDER BY rowid"), []).with_context(|| format!("Failed to copy the table {table}"))?;
        let (before, after) = (count(&conn, &format!("SELECT COUNT(*) FROM old.`{table}`"))?, count(&conn, &format!("SELECT COUNT(*) FROM main.`{table}`"))?);
        if before != after {
            warn!("[Database] {} entries of {table} are not valid and were left out", before - after);
        }
    }
    one_series_per_name(&conn)?;
    no_lost_links(&conn)?;
    conn.execute_batch(
        "UPDATE libraryItems SET title = m.title, titleIgnorePrefix = m.titleIgnorePrefix FROM books m WHERE m.id = libraryItems.mediaId;
         UPDATE libraryItems SET title = m.title, titleIgnorePrefix = m.titleIgnorePrefix FROM podcasts m WHERE m.id = libraryItems.mediaId;
         UPDATE libraryItems SET (authorNamesFirstLast, authorNamesLastFirst) = (
             SELECT GROUP_CONCAT(a.name, ', ' ORDER BY ba.createdAt), GROUP_CONCAT(a.lastFirst, ', ' ORDER BY ba.createdAt) FROM authors a JOIN bookAuthors ba ON a.id = ba.authorId WHERE ba.bookId = libraryItems.mediaId)
             WHERE mediaType = 'book';
         UPDATE podcasts SET numEpisodes = (SELECT COUNT(*) FROM podcastEpisodes e WHERE e.podcastId = podcasts.id);
         UPDATE mediaProgresses SET podcastId = (SELECT podcastId FROM podcastEpisodes e WHERE e.id = mediaProgresses.mediaItemId) WHERE mediaItemType = 'podcastEpisode';
         UPDATE mediaItemShares SET isDownloadable = 0 WHERE isDownloadable IS NULL;
         UPDATE feedEpisodes SET siteURL = replace(feedEpisodes.siteURL, f.serverAddress, ''), enclosureURL = replace(feedEpisodes.enclosureURL, f.serverAddress, '') FROM feeds f WHERE f.id = feedEpisodes.feedId AND coalesce(f.serverAddress, '') != '';
         UPDATE feeds SET feedURL = replace(feedURL, serverAddress, ''), imageURL = replace(imageURL, serverAddress, ''), siteURL = replace(siteURL, serverAddress, '') WHERE coalesce(serverAddress, '') != '';
         UPDATE settings SET value = json_set(value, '$.authOpenIDSubfolderForRedirectURLs', '') WHERE `key` = 'server-settings' AND json_type(value, '$.authOpenIDSubfolderForRedirectURLs') IS NULL
             AND EXISTS (SELECT 1 FROM json_each(value, '$.authActiveAuthMethods') m WHERE m.value = 'openid');",
    )
    .context("Failed to fill in new columns")?;
    conn.execute("DELETE FROM migrationsMeta", [])?;
    conn.execute("INSERT INTO migrationsMeta (key, value) VALUES ('version', ?1), ('maxVersion', ?1)", params![FORM_VERSION])?;
    make(&["index", "trigger"])?;
    conn.execute_batch("COMMIT; DETACH DATABASE old;")?;
    let check: String = conn.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
    ensure!(check == "ok", "The new database is damaged: {check}");
    Ok(())
}

/// Older versions could have a series twice in a library
fn one_series_per_name(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TEMP TABLE double AS SELECT s.id, (SELECT k.id FROM series k WHERE k.name = s.name AND k.libraryId IS s.libraryId ORDER BY k.updatedAt DESC, k.rowid LIMIT 1) AS keep FROM series s;
         DELETE FROM double WHERE id = keep;
         UPDATE bookSeries SET sequence = (SELECT o.sequence FROM bookSeries o JOIN double d ON d.id = o.seriesId WHERE d.keep = bookSeries.seriesId AND o.bookId = bookSeries.bookId AND o.sequence IS NOT NULL LIMIT 1)
             WHERE sequence IS NULL AND seriesId IN (SELECT keep FROM double);
         UPDATE OR IGNORE bookSeries SET seriesId = (SELECT keep FROM double d WHERE d.id = bookSeries.seriesId) WHERE seriesId IN (SELECT id FROM double);
         DELETE FROM bookSeries WHERE seriesId IN (SELECT id FROM double);
         DELETE FROM bookSeries WHERE rowid NOT IN (SELECT rowid FROM (SELECT rowid, ROW_NUMBER() OVER (PARTITION BY bookId, seriesId ORDER BY sequence IS NULL, rowid) AS n FROM bookSeries) WHERE n = 1);
         DELETE FROM series WHERE id IN (SELECT id FROM double);
         DROP TABLE double;",
    )
    .context("Failed to join series")
}

/// Links to things that do not exist any more
fn no_lost_links(conn: &Connection) -> Result<()> {
    for _ in 0..10 {
        let lost: Vec<(String, i64, i64)> = {
            let mut statement = conn.prepare("SELECT \"table\", rowid, fkid FROM pragma_foreign_key_check()")?;
            let rows = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        if lost.is_empty() {
            return Ok(());
        }
        for (table, row, link) in lost {
            let (column, action): (String, String) =
                conn.query_row(&format!("SELECT \"from\", on_delete FROM pragma_foreign_key_list('{table}') WHERE id = ?"), [link], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if action == "SET NULL" {
                conn.execute(&format!("UPDATE `{table}` SET `{column}` = NULL WHERE rowid = ?"), [row])?;
            } else {
                conn.execute(&format!("DELETE FROM `{table}` WHERE rowid = ?"), [row])?;
            }
        }
    }
    error!("[Database] Some links in the database are still not valid");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_database() {
        let folder = std::env::temp_dir().join(format!("abs-migrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("absdatabase.sqlite").to_string_lossy().into_owned();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.execute_batch(
                "DROP INDEX unique_series_name_per_library; DROP TRIGGER update_library_items_title; ALTER TABLE mediaItemShares DROP COLUMN isDownloadable; DROP TABLE sessions;
                 INSERT INTO migrationsMeta VALUES ('version', '2.14.0'), ('maxVersion', '2.14.0');
                 INSERT INTO libraries (id, name, createdAt, updatedAt) VALUES ('l', 'L', '1', '1');
                 INSERT INTO books (id, title, createdAt, updatedAt) VALUES ('b', 'Book', '1', '1');
                 INSERT INTO libraryItems (id, mediaId, mediaType, title, libraryId, createdAt, updatedAt) VALUES ('i', 'b', 'book', NULL, 'l', '1', '1');
                 INSERT INTO series (id, name, libraryId, createdAt, updatedAt) VALUES ('s1', 'S', 'l', '1', '1'), ('s2', 'S', 'l', '1', '2');
                 INSERT INTO bookSeries (id, bookId, seriesId, sequence, createdAt) VALUES ('x1', 'b', 's1', '3', '1'), ('x2', 'b', 's2', NULL, '1');
                 PRAGMA foreign_keys = OFF;
                 INSERT INTO bookAuthors (id, bookId, authorId, createdAt) VALUES ('y', 'b', 'nobody', '1');",
            )
            .unwrap();
        }
        run(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        let text = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(text("SELECT title FROM libraryItems"), "Book");
        assert_eq!(text("SELECT group_concat(id) FROM series"), "s2");
        assert_eq!(text("SELECT seriesId || ifnull(sequence, '') FROM bookSeries"), "s23");
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM bookAuthors").unwrap(), 0);
        assert_eq!(text("SELECT value FROM migrationsMeta WHERE key = 'version'"), FORM_VERSION);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('sessions', 'update_library_items_title', 'unique_series_name_per_library')").unwrap(), 3);
        assert!(folder.join("absdatabase.v2.14.0.sqlite").exists());
        // A second time there is nothing to do
        drop(conn);
        run(&path).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }
}
