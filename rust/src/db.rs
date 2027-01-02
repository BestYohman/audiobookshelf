//! The same SQLite database as the original, so both can open it.
use crate::json::{num, Obj, J};
use crate::{cfg::cfg, error, info, warn, work::blocking};
use anyhow::{bail, Context, Result};
use parking_lot::{ReentrantMutex, ReentrantMutexGuard};
use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{params_from_iter, Connection, Row};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Plain,
    Json,
    Date,
    Bool,
}

fn kind_of(declared: &str) -> Kind {
    match declared {
        "JSON" => Kind::Json,
        "DATETIME" => Kind::Date,
        d if d.starts_with("TINYINT") => Kind::Bool,
        _ => Kind::Plain,
    }
}

pub struct Db {
    // One connection is enough: the original has one too, and a second one only costs memory
    conn: ReentrantMutex<Connection>,
    tables: HashMap<String, HashMap<String, Kind>>,
}

static DB: OnceLock<parking_lot::RwLock<Option<&'static Db>>> = OnceLock::new();

fn slot() -> &'static parking_lot::RwLock<Option<&'static Db>> {
    DB.get_or_init(Default::default)
}

pub fn db() -> &'static Db {
    slot().read().expect("the database is open")
}

// Values for the "?" in a query
pub trait ToSql {
    fn sql(self) -> Sql;
}
impl ToSql for &str {
    fn sql(self) -> Sql {
        Sql::Text(self.to_string())
    }
}
impl ToSql for String {
    fn sql(self) -> Sql {
        Sql::Text(self)
    }
}
impl ToSql for &String {
    fn sql(self) -> Sql {
        Sql::Text(self.clone())
    }
}
impl ToSql for i64 {
    fn sql(self) -> Sql {
        Sql::Integer(self)
    }
}
impl ToSql for f64 {
    fn sql(self) -> Sql {
        Sql::Real(self)
    }
}
impl ToSql for bool {
    fn sql(self) -> Sql {
        Sql::Integer(self as i64)
    }
}
impl ToSql for Sql {
    fn sql(self) -> Sql {
        self
    }
}
impl ToSql for &Value {
    fn sql(self) -> Sql {
        to_sql(self, Kind::Plain)
    }
}
impl<T: ToSql> ToSql for Option<T> {
    fn sql(self) -> Sql {
        self.map_or(Sql::Null, ToSql::sql)
    }
}

#[macro_export]
macro_rules! p { ($($v:expr),* $(,)?) => { vec![$($crate::db::ToSql::sql($v)),*] } }

pub fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The way dates are written in the database
pub fn sql_date(ms: i64) -> String {
    let date = chrono::DateTime::from_timestamp_millis(ms).unwrap_or_default();
    date.format("%Y-%m-%d %H:%M:%S%.3f +00:00").to_string()
}

/// The way dates are written in JSON where the original sends them as a date: "2027-01-01T10:00:00.000Z"
pub fn iso(date: &Value) -> Value {
    let date = date.as_f64().and_then(|ms| chrono::DateTime::from_timestamp_millis(ms as i64));
    date.map_or(Value::Null, |d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string().into())
}

/// Dates written by the original, by SQLite itself, or as ISO text
pub fn parse_date(text: &str) -> Option<i64> {
    use chrono::{DateTime, NaiveDate, NaiveDateTime};
    let text = text.trim();
    if let Ok(date) = DateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f %:z") {
        return Some(date.timestamp_millis());
    }
    if let Ok(date) = DateTime::parse_from_rfc3339(text) {
        return Some(date.timestamp_millis());
    }
    if let Ok(date) = DateTime::parse_from_rfc2822(text) {
        return Some(date.timestamp_millis());
    }
    for format in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"] {
        if let Ok(date) = NaiveDateTime::parse_from_str(text, format) {
            return Some(date.and_utc().timestamp_millis());
        }
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0, 0, 0)).map(|d| d.and_utc().timestamp_millis())
}

/// A date in words of others. Without a time zone it is the time of this computer, as in JavaScript.
pub fn foreign_date(text: &str) -> Option<i64> {
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"] {
        if let Ok(date) = chrono::NaiveDateTime::parse_from_str(text.trim(), format) {
            return date.and_local_timezone(chrono::Local).earliest().map(|d| d.timestamp_millis());
        }
    }
    parse_date(text)
}

fn to_sql(value: &Value, kind: Kind) -> Sql {
    match (kind, value) {
        (_, Value::Null) => Sql::Null,
        (Kind::Json, value) => Sql::Text(value.to_string()),
        (Kind::Date, Value::Number(n)) => Sql::Text(sql_date(n.as_f64().unwrap_or(0.0) as i64)),
        (Kind::Date, Value::String(s)) => parse_date(s).map_or(Sql::Null, |ms| Sql::Text(sql_date(ms))),
        (_, Value::Bool(b)) => Sql::Integer(*b as i64),
        (_, Value::Number(n)) => n.as_i64().map(Sql::Integer).unwrap_or_else(|| Sql::Real(n.as_f64().unwrap_or(0.0))),
        (_, Value::String(s)) => Sql::Text(s.clone()),
        (_, value) => Sql::Text(value.to_string()),
    }
}

fn from_sql(value: ValueRef, kind: Kind) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) if kind == Kind::Bool => Value::Bool(i != 0),
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => num(f),
        ValueRef::Text(t) => match kind {
            Kind::Json => serde_json::from_slice(t).unwrap_or(Value::Null),
            Kind::Date => parse_date(&String::from_utf8_lossy(t)).map_or(Value::Null, Value::from),
            _ => Value::String(String::from_utf8_lossy(t).into_owned()),
        },
        ValueRef::Blob(_) => Value::Null,
    }
}

fn row_to_obj(row: &Row, columns: &[(String, Kind)]) -> rusqlite::Result<Obj> {
    let mut out = Obj::with_capacity(columns.len());
    for (i, (name, kind)) in columns.iter().enumerate() {
        out.insert(name.clone(), from_sql(row.get_ref(i)?, *kind));
    }
    Ok(out)
}

/// Letters without accents, for searching
pub fn unaccent(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.nfd().filter(|c| !is_combining_mark(*c)) {
        match c {
            'ß' => out.push_str("ss"),
            'æ' => out.push_str("ae"),
            'Æ' => out.push_str("AE"),
            'œ' => out.push_str("oe"),
            'Œ' => out.push_str("OE"),
            'ø' => out.push('o'),
            'Ø' => out.push('O'),
            'ł' => out.push('l'),
            'Ł' => out.push('L'),
            'đ' => out.push('d'),
            'Đ' => out.push('D'),
            c => out.push(c),
        }
    }
    out
}

fn add_functions(conn: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    // Upper and lower case of all languages, not only of English
    let text = |ctx: &rusqlite::functions::Context| ctx.get_raw(0).as_str_or_null().map(|s| s.map(str::to_string)).unwrap_or(None);
    conn.create_scalar_function("unaccent", 1, flags, move |ctx| Ok(text(ctx).map(|s| unaccent(&s))))?;
    conn.create_scalar_function("lower", 1, flags, move |ctx| Ok(text(ctx).map(|s| s.to_lowercase())))?;
    conn.create_scalar_function("upper", 1, flags, move |ctx| Ok(text(ctx).map(|s| s.to_uppercase())))?;
    // "a LIKE b" calls like(b, a). Like the original, letters match in both cases in every language.
    conn.create_scalar_function("like", 2, flags, |ctx| {
        let (pattern, value) = (ctx.get_raw(0), ctx.get_raw(1));
        let as_text = |v: ValueRef| match v {
            ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
            ValueRef::Integer(i) => Some(i.to_string()),
            ValueRef::Real(f) => Some(f.to_string()),
            _ => None,
        };
        Ok(match (as_text(pattern), as_text(value)) {
            (Some(pattern), Some(value)) => Some(like(&pattern.to_lowercase(), &value.to_lowercase())),
            _ => None,
        })
    })
}

fn like(pattern: &str, value: &str) -> bool {
    // Nearly every search is "%text%"
    if let Some(inner) = pattern.strip_prefix('%').and_then(|p| p.strip_suffix('%')) {
        if !inner.contains(['%', '_']) {
            return value.contains(inner);
        }
    }
    let (p, v): (Vec<char>, Vec<char>) = (pattern.chars().collect(), value.chars().collect());
    let (mut pi, mut vi, mut star, mut mark) = (0, 0, None, 0);
    while vi < v.len() {
        if pi < p.len() && p[pi] == '%' {
            star = Some(pi);
            mark = vi;
            pi += 1;
        } else if pi < p.len() && (p[pi] == '_' || p[pi] == v[vi]) {
            pi += 1;
            vi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            vi = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '%')
}

/// Takes back what was not saved. Without this, everything later would belong to the same changes, and would be lost with them.
struct Unfinished<'a>(&'a Connection);

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if !self.0.is_autocommit() {
            if let Err(error) = self.0.execute_batch("ROLLBACK") {
                error!("[Database] The changes can not be taken back: {error}");
            }
        }
    }
}

/// Numbers that grow with every change, so that an answer can be used again as long as nothing has changed
static BOOK_CHANGES: AtomicU64 = AtomicU64::new(0);
static ALL_CHANGES: AtomicU64 = AtomicU64::new(0);

/// Changes of books, podcasts, authors and series
pub fn book_changes() -> u64 {
    BOOK_CHANGES.load(Ordering::SeqCst)
}

/// All changes that somebody can see in lists
pub fn all_changes() -> u64 {
    ALL_CHANGES.load(Ordering::SeqCst)
}

fn note_change(table: &str) {
    // These are written all the time, and are in no list of books
    if !matches!(table, "playbackSessions" | "sessions" | "devices") {
        ALL_CHANGES.fetch_add(1, Ordering::SeqCst);
    }
    if matches!(table, "books" | "podcasts" | "libraryItems" | "authors" | "series" | "bookAuthors" | "bookSeries") {
        BOOK_CHANGES.fetch_add(1, Ordering::SeqCst);
    }
}

impl Db {
    fn open(path: &str) -> Result<Db> {
        let conn = Connection::open(path).with_context(|| format!("Failed to open the database {path}"))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.set_prepared_statement_cache_capacity(32);
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        for (pragma, var) in [("mmap_size", "SQLITE_MMAP_SIZE"), ("cache_size", "SQLITE_CACHE_SIZE"), ("temp_store", "SQLITE_TEMP_STORE")] {
            if let Some(value) = crate::cfg::env_num(var) {
                info!("[Database] Running \"PRAGMA {pragma} = {value}\"");
                conn.execute_batch(&format!("PRAGMA {pragma} = {value};"))?;
            }
        }
        add_functions(&conn)?;
        conn.update_hook(Some(|_, _: &str, table: &str, _| note_change(table)));
        Ok(Db { conn: ReentrantMutex::new(conn), tables: HashMap::new() })
    }

    fn read_tables(&mut self) -> Result<()> {
        let names: Vec<String> = self.all("SELECT name FROM sqlite_master WHERE type = 'table'", p![])?.iter().map(|r| r.str("name")).collect();
        for table in names {
            let columns = self.all(&format!("SELECT name, type FROM pragma_table_info('{table}')"), p![])?;
            self.tables.insert(table, columns.iter().map(|c| (c.str("name"), kind_of(c.s("type")))).collect());
        }
        Ok(())
    }

    pub fn lock(&self) -> ReentrantMutexGuard<'_, Connection> {
        blocking(|| self.conn.lock())
    }

    /// Calls `f` with every row, so that a long list does not have to be in memory at once
    pub fn each(&self, sql: &str, params: Vec<Sql>, mut f: impl FnMut(Obj) -> Result<()>) -> Result<()> {
        blocking(|| {
            let conn = self.conn.lock();
            let mut statement = conn.prepare_cached(sql).with_context(|| format!("In query {sql}"))?;
            let columns: Vec<(String, Kind)> = statement.columns().iter().map(|c| (c.name().to_string(), c.decl_type().map_or(Kind::Plain, kind_of))).collect();
            let mut rows = statement.query(params_from_iter(params))?;
            while let Some(row) = rows.next().with_context(|| format!("In query {sql}"))? {
                f(row_to_obj(row, &columns)?)?;
            }
            Ok(())
        })
    }

    pub fn all(&self, sql: &str, params: Vec<Sql>) -> Result<Vec<Obj>> {
        let mut out = Vec::new();
        self.each(sql, params, |row| {
            out.push(row);
            Ok(())
        })?;
        Ok(out)
    }

    pub fn one(&self, sql: &str, params: Vec<Sql>) -> Result<Option<Obj>> {
        Ok(self.all(sql, params)?.into_iter().next())
    }

    /// The first column of the first row as a number
    pub fn count(&self, sql: &str, params: Vec<Sql>) -> Result<i64> {
        Ok(self.one(sql, params)?.and_then(|r| r.values().next().and_then(crate::json::to_f64)).unwrap_or(0.0) as i64)
    }

    /// The first column of all rows as text
    pub fn texts(&self, sql: &str, params: Vec<Sql>) -> Result<Vec<String>> {
        Ok(self.all(sql, params)?.into_iter().filter_map(|r| r.into_iter().next().and_then(|(_, v)| v.as_str().map(str::to_string))).collect())
    }

    pub fn get(&self, table: &str, id: &str) -> Result<Option<Obj>> {
        self.one(&format!("SELECT * FROM `{table}` WHERE id = ?"), p![id])
    }

    pub fn exists(&self, table: &str, id: &str) -> Result<bool> {
        Ok(self.count(&format!("SELECT COUNT(*) FROM `{table}` WHERE id = ?"), p![id])? > 0)
    }

    pub fn exec(&self, sql: &str, params: Vec<Sql>) -> Result<usize> {
        blocking(|| {
            let conn = self.conn.lock();
            let mut statement = conn.prepare_cached(sql).with_context(|| format!("In query {sql}"))?;
            statement.execute(params_from_iter(params)).with_context(|| format!("In query {sql}"))
        })
    }

    fn columns(&self, table: &str) -> Result<&HashMap<String, Kind>> {
        self.tables.get(table).with_context(|| format!("No table {table}"))
    }

    /// Adds a row. The id and the dates are made here unless they are given. Returns the complete row.
    pub fn insert(&self, table: &str, mut row: Obj) -> Result<Obj> {
        let columns = self.columns(table)?;
        if columns.contains_key("id") && !row.has("id") {
            row.insert("id".into(), uuid::Uuid::new_v4().to_string().into());
        }
        for key in ["createdAt", "updatedAt"] {
            if columns.contains_key(key) && !row.has(key) {
                row.insert(key.into(), now().into());
            }
        }
        row.retain(|key, _| columns.contains_key(key));
        let names: Vec<String> = row.keys().map(|k| format!("`{k}`")).collect();
        let values = row.iter().map(|(k, v)| to_sql(v, columns[k])).collect();
        self.exec(&format!("INSERT INTO `{table}` ({}) VALUES ({})", names.join(", "), vec!["?"; names.len()].join(", ")), values)?;
        let id = row.str("id");
        if id.is_empty() {
            return Ok(row);
        }
        self.get(table, &id)?.context("The new row is gone")
    }

    /// Changes some columns of a row, and its date
    pub fn update(&self, table: &str, id: &str, changes: Obj) -> Result<usize> {
        let mut changes = changes;
        if self.columns(table)?.contains_key("updatedAt") && !changes.contains_key("updatedAt") {
            changes.insert("updatedAt".into(), now().into());
        }
        self.update_silent(table, id, changes)
    }

    /// Changes some columns of a row and leaves its date
    pub fn update_silent(&self, table: &str, id: &str, changes: Obj) -> Result<usize> {
        let columns = self.columns(table)?;
        if changes.is_empty() {
            return Ok(0);
        }
        let mut sets = Vec::new();
        let mut values = Vec::new();
        for (key, value) in &changes {
            let Some(kind) = columns.get(key) else { bail!("No column {key} in {table}") };
            sets.push(format!("`{key}` = ?"));
            values.push(to_sql(value, *kind));
        }
        values.push(Sql::Text(id.to_string()));
        self.exec(&format!("UPDATE `{table}` SET {} WHERE id = ?", sets.join(", ")), values)
    }

    pub fn delete(&self, table: &str, id: &str) -> Result<usize> {
        self.exec(&format!("DELETE FROM `{table}` WHERE id = ?"), p![id])
    }

    /// All or nothing. Other queries wait until it is done.
    pub fn transaction<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        blocking(|| {
            let conn = self.conn.lock();
            if !conn.is_autocommit() {
                // A part of another one, which ends it
                return f();
            }
            conn.execute_batch("BEGIN IMMEDIATE").context("The database can not be changed")?;
            let _unfinished = Unfinished(&conn);
            let value = f()?;
            conn.execute_batch("COMMIT").context("The changes can not be saved in the database")?;
            Ok(value)
        })
    }
}

/// "?, ?, ?" for a list of values
pub fn marks(count: usize) -> String {
    vec!["?"; count].join(", ")
}

pub fn list<S: AsRef<str>>(values: &[S]) -> Vec<Sql> {
    values.iter().map(|v| Sql::Text(v.as_ref().to_string())).collect()
}

pub fn path() -> String {
    format!("{}/absdatabase.sqlite", cfg().config.trim_end_matches('/'))
}

/// Opens the database, and makes a new one if there is none
pub fn init() -> Result<()> {
    let path = path();
    crate::migrate::finish(&path)?;
    let is_new = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) == 0;
    info!("[Database] Initializing db at \"{path}\"");
    if is_new {
        let before = format!("{}/users/data", cfg().config.trim_end_matches('/'));
        anyhow::ensure!(!std::path::Path::new(&before).exists(), "\"{before}\" is from a version before 2.0. Start Audiobookshelf 2.39.1 once, it brings the data into the new form");
        info!("[Database] absdatabase.sqlite not found at {path}. A new one is made");
        let conn = Connection::open(&path).with_context(|| format!("Failed to make the database {path}"))?;
        conn.execute_batch(&format!("BEGIN; {} COMMIT;", crate::migrate::SCHEMA)).context("Failed to make the database")?;
        conn.execute("INSERT INTO migrationsMeta (key, value) VALUES ('version', ?1), ('maxVersion', ?1)", [crate::migrate::FORM_VERSION])?;
    } else {
        crate::migrate::run(&path).context("Failed to update the database")?;
    }
    let mut db = Db::open(&path)?;
    db.read_tables()?;
    *slot().write() = Some(Box::leak(Box::new(db)));
    add_light_indexes()?;
    clean_up()
}

/// The rows of books and items have long lists of files in the middle. Whatever comes after them can only be read by going
/// through the whole list, which means the whole database for a question about all books. These indexes have the short
/// columns once more, so such questions need only a few MB. SQLite keeps them up to date, and the original does not mind them.
/// Lists use them with "INDEXED BY".
fn add_light_indexes() -> Result<()> {
    let indexes = [
        (
            "books_light",
            "books (id, title, subtitle, publishedYear, publisher, language, isbn, asin, explicit, abridged, coverPath, duration, narrators, tags, genres, createdAt, updatedAt)",
        ),
        (
            "library_items_light",
            "libraryItems (libraryId, mediaId, mediaType, id, isMissing, isInvalid, size, title, titleIgnorePrefix, authorNamesFirstLast, authorNamesLastFirst, birthtime, mtime, createdAt)",
        ),
    ];
    for (name, columns) in indexes {
        let wanted = format!("CREATE INDEX {name} ON {columns}");
        let present = db().one("SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?", p![name])?;
        if present.as_ref().is_some_and(|row| row.s("sql") == wanted) {
            continue;
        }
        info!("[Database] Adding the index {name}, which makes lists faster. This is done once");
        if present.is_some() {
            db().exec(&format!("DROP INDEX {name}"), p![])?;
        }
        db().exec(&wanted, p![]).context("An index for the lists can not be added. Is there enough space on the drive?")?;
    }
    Ok(())
}

/// Entries that do not belong to anything
fn clean_up() -> Result<()> {
    let steps = [
        ("podcasts without an item", "DELETE FROM podcasts WHERE NOT EXISTS (SELECT 1 FROM libraryItems li WHERE li.mediaId = podcasts.id)"),
        ("books without an item", "DELETE FROM books WHERE NOT EXISTS (SELECT 1 FROM libraryItems li WHERE li.mediaId = books.id)"),
        ("items without a book or podcast", "DELETE FROM libraryItems WHERE mediaId IS NULL OR NOT (EXISTS (SELECT 1 FROM books b WHERE b.id = mediaId) OR EXISTS (SELECT 1 FROM podcasts p WHERE p.id = mediaId))"),
        ("entries of playlists", "DELETE FROM playlistMediaItems WHERE NOT (EXISTS (SELECT 1 FROM books b WHERE b.id = mediaItemId) OR EXISTS (SELECT 1 FROM podcastEpisodes e WHERE e.id = mediaItemId))"),
        ("entries of collections", "DELETE FROM collectionBooks WHERE NOT EXISTS (SELECT 1 FROM books b WHERE b.id = bookId)"),
        ("series without books", "DELETE FROM series WHERE NOT EXISTS (SELECT 1 FROM bookSeries bs WHERE bs.seriesId = series.id)"),
        ("sessions of 3 seconds or less", "DELETE FROM playbackSessions WHERE timeListening <= 3"),
        (
            "double entries for progress",
            "DELETE FROM mediaProgresses WHERE EXISTS (SELECT 1 FROM mediaProgresses o WHERE o.mediaItemId = mediaProgresses.mediaItemId AND o.userId = mediaProgresses.userId \
             AND (o.updatedAt > mediaProgresses.updatedAt OR (o.updatedAt = mediaProgresses.updatedAt AND o.id < mediaProgresses.id)))",
        ),
    ];
    for (what, sql) in steps {
        let count = db().exec(sql, p![])?;
        if count > 0 {
            warn!("[Database] Removed {count} {what}");
        }
    }
    Ok(())
}

/// Replaces everything in the database with the content of another file, which may be from an older version.
/// The file is checked and brought into the form of today before anything changes.
pub fn restore(from: &str) -> Result<()> {
    crate::migrate::run(from).context("The database in the backup can not be used")?;
    let source = Connection::open_with_flags(from, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let check: String = source.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    anyhow::ensure!(check == "ok", "The database in the backup is damaged: {check}");

    let guard = db().lock();
    keep_copy(&guard)?;
    let mut target = Connection::open(path())?;
    target.busy_timeout(std::time::Duration::from_secs(10))?;
    {
        use rusqlite::backup::{Backup, StepResult};
        let copy = Backup::new(&source, &mut target)?;
        let start = std::time::Instant::now();
        loop {
            match copy.step(10_000)? {
                StepResult::Done => break,
                StepResult::More => {}
                _ if start.elapsed().as_secs() > 60 => bail!("Another program uses the database"),
                _ => std::thread::sleep(std::time::Duration::from_millis(100)),
            }
        }
    }
    info!("[Database] The content of the backup is in place");
    note_change("books");
    add_light_indexes()?;
    clean_up()
}

/// The database before a backup is restored, in case that it was the wrong one. The last three are kept.
fn keep_copy(conn: &Connection) -> Result<()> {
    const START: &str = "absdatabase-before-restore-";
    let folder = cfg().config.trim_end_matches('/');
    let name = format!("{START}{}.sqlite", chrono::Local::now().format("%Y-%m-%dT%H%M%S"));
    conn.backup(rusqlite::MAIN_DB, format!("{folder}/{name}"), None).context("The present database can not be copied")?;
    info!("[Database] The database from before is kept as \"{folder}/{name}\"");
    let mut names: Vec<String> = std::fs::read_dir(folder)?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(START)).collect();
    names.sort();
    for old in names.iter().rev().skip(3) {
        let _ = std::fs::remove_file(format!("{folder}/{old}"));
    }
    Ok(())
}

/// Closes the file, so that it can be replaced. Nothing may use the database until `init`.
pub fn close() -> ReentrantMutexGuard<'static, Connection> {
    let guard = db().lock();
    // The connection object stays, without the file
    if let Err(error) = guard.execute_batch("PRAGMA optimize;") {
        error!("[Database] {error}");
    }
    guard
}
