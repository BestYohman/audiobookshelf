//! Statistics: how much was listened to, and how big everything is.
use crate::db::db;
use crate::http::{fail, json, Req, Res};
use crate::json::{num, obj, Obj, J};
use crate::{files, p, playback};
use anyhow::Result;
use rusqlite::types::Value as Sql;
use serde_json::{json, Value};

/// Names with seconds, in the order in which they were found
#[derive(Default)]
struct Times(Vec<(String, f64)>);

impl Times {
    fn add(&mut self, name: &str, seconds: f64) {
        match self.0.iter_mut().find(|(n, _)| n == name) {
            Some((_, sum)) => *sum += seconds,
            None => self.0.push((name.to_string(), seconds)),
        }
    }
    fn top(mut self, key: &str, count: usize) -> Vec<Value> {
        self.0.sort_by(|a, b| b.1.total_cmp(&a.1));
        self.0.into_iter().take(count).map(|(name, time)| json!({ key: name, "time": time.round() as i64 })).collect()
    }
}

/// Everything that a user has listened to
pub fn listening(user_id: &str) -> Result<Value> {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let (mut total, mut of_today) = (0.0, 0.0);
    let (mut days, mut weekdays, mut items) = (Obj::new(), Obj::new(), Obj::new());
    let add = |map: &mut Obj, key: &str, time: f64| {
        let sum = map.f(key) + time;
        map.insert(key.into(), num(sum));
    };
    let columns = "extraData->>'$.libraryItemId' AS item, timeListening, date, dayOfWeek, mediaMetadata, updatedAt";
    db().each(&format!("SELECT {columns} FROM playbackSessions WHERE userId = ? ORDER BY updatedAt DESC"), p![user_id], |mut row| {
        let time = row.f("timeListening");
        if row.b("dayOfWeek") {
            add(&mut weekdays, row.s("dayOfWeek"), time);
        }
        if row.b("date") && time > 0.0 {
            add(&mut days, row.s("date"), time);
            if row.s("date") == today {
                of_today += time;
            }
        }
        let id = row.opt("item").unwrap_or("null").to_string();
        match items.get_mut(&id) {
            Some(item) => item["timeListening"] = num(item.f("timeListening") + time),
            None => {
                let item = json!({ "id": row.g("item"), "timeListening": row.g("timeListening"), "mediaMetadata": row.remove("mediaMetadata") });
                items.insert(id, item);
            }
        }
        total += time;
        Ok(())
    })?;
    let recent = playback::history("WHERE s.userId = ? ORDER BY s.updatedAt DESC LIMIT 10", p![user_id])?;
    Ok(json!({ "totalTime": num(total), "items": items, "days": days, "dayOfWeek": weekdays, "today": num(of_today), "recentSessions": recent }))
}

pub fn year_of(req: &Req) -> Option<i64> {
    req.p("year").parse().ok().filter(|y| (2000..=9999).contains(y))
}

fn between(column: &str) -> String {
    format!("{column} >= ? AND {column} < ?")
}

/// The first moment of a year on the clock of this computer
fn start_of(year: i64) -> String {
    use chrono::TimeZone;
    let ms = chrono::Local.with_ymd_and_hms(year as i32, 1, 1, 0, 0, 0).earliest().map_or(0, |d| d.timestamp_millis());
    crate::db::sql_date(ms)
}

fn bounds(year: i64) -> Vec<Sql> {
    p![start_of(year), start_of(year + 1)]
}

#[derive(Default)]
struct Year {
    sessions: i64,
    total: f64,
    books: f64,
    authors: Times,
    narrators: Times,
    genres: Times,
    titles: Times,
    months: Times,
}

fn year_times(filter: &str, params: Vec<Sql>) -> Result<Year> {
    let mut out = Year::default();
    db().each(&format!("SELECT timeListening, mediaItemType, displayTitle, mediaMetadata, createdAt FROM playbackSessions WHERE {filter}"), params, |row| {
        use chrono::Datelike;
        let time = row.f("timeListening");
        out.sessions += 1;
        out.total += time;
        let date = chrono::DateTime::from_timestamp_millis(row.i("createdAt")).unwrap_or_default().with_timezone(&chrono::Local);
        out.months.add(&date.month0().to_string(), time);
        if row.s("mediaItemType") != "book" {
            return Ok(());
        }
        out.books += time;
        if row.b("displayTitle") {
            out.titles.add(row.s("displayTitle"), time);
        }
        let details = row.g("mediaMetadata");
        for author in details.arr("authors") {
            out.authors.add(author.s("name"), time);
        }
        for narrator in details.strings("narrators") {
            out.narrators.add(&narrator, time);
        }
        for genre in details.strings("genres") {
            let lower = genre.to_lowercase();
            if !genre.is_empty() && !lower.contains("audiobook") && !lower.contains("audio book") {
                out.genres.add(&genre, time);
            }
        }
        Ok(())
    })?;
    Ok(out)
}

/// Some items with a cover, for a picture of the year
fn with_covers(rows: &[Obj], skip: &[Value], count: usize) -> Vec<Value> {
    let mut out: Vec<Value> = vec![];
    for row in rows {
        if out.len() < count && row.b("coverPath") && !out.contains(&row["item"]) && !skip.contains(&row["item"]) && files::exists(row.s("coverPath")) {
            out.push(row["item"].clone());
        }
    }
    out
}

/// The year in review of a user
pub fn user_year(user_id: &str, year: i64) -> Result<Value> {
    let mut params = p![user_id];
    params.extend(bounds(year));
    let finished = db().all(
        &format!("SELECT mp.duration, mp.finishedAt, b.id, b.title, b.coverPath, li.id AS item FROM mediaProgresses mp JOIN books b ON b.id = mp.mediaItemId LEFT JOIN libraryItems li ON li.mediaId = b.id \
            WHERE mp.userId = ? AND mp.mediaItemType = 'book' AND {} ORDER BY RANDOM()", between("mp.finishedAt")),
        params.clone(),
    )?;
    let covers = db().all(
        &format!("SELECT DISTINCT b.coverPath, li.id AS item FROM playbackSessions s JOIN books b ON b.id = s.mediaItemId JOIN libraryItems li ON li.mediaId = b.id WHERE s.userId = ? AND {} ORDER BY RANDOM()", between("s.createdAt")),
        params.clone(),
    )?;
    let longest = finished.iter().filter(|f| f.b("duration")).max_by(|a, b| a.f("duration").total_cmp(&b.f("duration")));
    let longest = longest.map(|l| json!({ "id": l["id"], "title": l.g("title"), "duration": l.f("duration").round() as i64, "finishedAt": crate::db::iso(l.g("finishedAt")) }));
    let times = year_times(&format!("userId = ? AND {}", between("createdAt")), params)?;
    let finished_covers = with_covers(&finished, &[], 5);
    let month = times.months.top("month", 1).pop().map(|m| json!({ "month": m.s("month").parse::<i64>().unwrap_or(0), "time": m["time"] }));
    Ok(json!({
        "totalListeningSessions": times.sessions, "totalListeningTime": times.total.round() as i64, "totalBookListeningTime": times.books.round() as i64,
        "totalPodcastListeningTime": (times.total - times.books).round() as i64, "topAuthors": times.authors.top("name", 3), "topGenres": times.genres.top("genre", 3),
        "mostListenedNarrator": times.narrators.top("name", 1).pop(), "mostListenedMonth": month, "numBooksFinished": finished.len(), "numBooksListened": times.titles.0.len(),
        "longestAudiobookFinished": longest, "booksWithCovers": with_covers(&covers, &finished_covers, 25), "finishedBooksWithCovers": finished_covers
    }))
}

pub async fn server(req: Req) -> Res {
    req.need_admin()?;
    let sizes = |kind: &str| -> Result<Obj> { Ok(db().one("SELECT coalesce(SUM(size), 0) AS totalSize, COUNT(*) AS numItems FROM libraryItems WHERE mediaType = ?", p![kind])?.unwrap_or_default()) };
    let (mut books, mut podcasts) = (sizes("book")?, sizes("podcast")?);
    books.insert("numAudioFiles".into(), db().count("SELECT SUM(json_array_length(audioFiles)) FROM books", p![])?.into());
    podcasts.insert("numAudioFiles".into(), db().count("SELECT COUNT(*) FROM podcastEpisodes", p![])?.into());
    let total: Obj = books.iter().map(|(key, value)| (key.clone(), num(value.as_f64().unwrap_or(0.0) + podcasts.f(key)))).collect();
    json(json!({ "books": books, "podcasts": podcasts, "total": total }))
}

pub async fn admin_year(req: Req) -> Res {
    req.need_admin()?;
    let Some(year) = year_of(&req) else { return fail(400, "Invalid year") };
    let added = db().all(
        &format!("SELECT b.coverPath, b.duration, li.id AS item, li.size FROM books b JOIN libraryItems li ON li.mediaId = b.id WHERE {} ORDER BY RANDOM()", between("b.createdAt")),
        bounds(year),
    )?;
    let times = year_times(&between("createdAt"), bounds(year))?;
    let all = db()
        .one(
            "SELECT SUM(li.size) AS size, SUM(b.duration) AS duration, COUNT(*) AS count FROM libraryItems li, books b WHERE b.id = li.mediaId AND li.mediaType = 'book' AND li.createdAt < ?",
            p![start_of(year + 1)],
        )?
        .unwrap_or_default();
    let authors = db().count(&format!("SELECT COUNT(*) FROM authors WHERE {}", between("createdAt")), bounds(year))?;
    json(obj(json!({
        "numListeningSessions": times.sessions, "numBooksAdded": added.len(), "numAuthorsAdded": authors, "totalBooksAddedSize": num(added.iter().map(|b| b.f("size")).sum()),
        "totalBooksAddedDuration": added.iter().map(|b| b.f("duration")).sum::<f64>().round() as i64, "booksAddedWithCovers": with_covers(&added, &[], 25), "totalBooksSize": num(all.f("size")),
        "totalBooksDuration": num(all.f("duration")), "totalListeningTime": num(times.total), "numBooks": all.i("count"), "topAuthors": times.authors.top("name", 3),
        "topNarrators": times.narrators.top("name", 3), "topGenres": times.genres.top("genre", 3)
    })))
}
