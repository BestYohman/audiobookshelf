//! Messages to other services by way of an Apprise server.
use crate::cfg::VERSION;
use crate::db::now;
use crate::http::{code, json, ok, text, Fail, Req, Res};
use crate::json::{to_f64, truthy, Obj, J};
use crate::{debug, error, libraries, net, settings, socket, warn};
use anyhow::Result;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::LazyLock;
use std::time::Duration;

static EVENTS: LazyLock<Value> = LazyLock::new(|| {
    let text = include_str!("../notifications.json").replace("{VERSION}", &format!("v{VERSION}"));
    serde_json::from_str(&text).expect("the file in the program is valid")
});

struct Queue {
    busy: bool,
    waiting: VecDeque<(String, Value)>,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue { busy: false, waiting: VecDeque::new() });

fn is_active(event: &str) -> bool {
    let s = settings::notification();
    s.b("appriseApiUrl") && s.arr("notifications").iter().any(|n| n.s("eventName") == event && n.b("enabled"))
}

/// Puts an event in line. The data is made only if somebody wants the event.
pub fn fire(event: &str, data: impl FnOnce() -> Value) {
    if !is_active(event) {
        return;
    }
    {
        let mut queue = QUEUE.lock();
        if queue.busy {
            if queue.waiting.len() as i64 >= settings::notification().i("maxNotificationQueue") {
                return warn!("[NotificationManager] Notification queue is full - ignoring event {event}");
            }
            queue.waiting.push_back((event.to_string(), data()));
            return;
        }
        queue.busy = true;
    }
    let first = (event.to_string(), data());
    crate::work::spawn(async move {
        let mut next = Some(first);
        while let Some((event, data)) = next {
            let _ = crate::work::spawn(async move { send_all(&event, &data, false).await }).await;
            tokio::time::sleep(Duration::from_millis(settings::notification().i("notificationDelay").max(0) as u64)).await;
            let mut queue = QUEUE.lock();
            next = queue.waiting.pop_front();
            queue.busy = next.is_some();
        }
    });
}

async fn send_all(event: &str, data: &Value, fail: bool) {
    let all = settings::notification();
    for notification in all.arr("notifications").iter().filter(|n| n.s("eventName") == event && n.b("enabled")) {
        let success = !fail && send(notification, data).await;
        let id = notification.s("id");
        let saved = change(|s| {
            let limit = s.i("maxFailedAttempts");
            if let Some(n) = s["notifications"].as_array_mut().and_then(|l| l.iter_mut().find(|n| n.s("id") == id)) {
                let failed = if success { 0 } else { n.i("numConsecutiveFailedAttempts") + 1 };
                n["lastFiredAt"] = now().into();
                n["lastAttemptFailed"] = (!success).into();
                n["numConsecutiveFailedAttempts"] = failed.into();
                n["numTimesFired"] = (n.i("numTimesFired") + 1).into();
                if failed >= limit {
                    error!("[NotificationManager] triggerNotification: {event}/{id} reached max failed attempts");
                    n["enabled"] = false.into();
                }
            }
        });
        if let Err(err) = saved {
            error!("[NotificationManager] {err:#}");
        }
    }
    socket::emit_admins("notifications_updated", Value::Object((*settings::notification()).clone()));
}

fn fill(template: &str, data: &Value) -> String {
    static NAME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\{\{ ?([a-zA-Z]+) ?\}\}").expect("fixed pattern"));
    let value = |found: &regex::Captures| match data.g(&found[1]) {
        v if !truthy(v) => found[0].to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    NAME.replace_all(template, value).into_owned()
}

async fn send(notification: &Value, data: &Value) -> bool {
    let payload = json!({ "urls": notification.g("urls"), "title": fill(notification.s("titleTemplate"), data), "body": fill(notification.s("bodyTemplate"), data) });
    let url = settings::notification().str("appriseApiUrl");
    let (event, id) = (notification.s("eventName"), notification.s("id"));
    let answer = net::client().post(&url).json(&payload).timeout(Duration::from_secs(6)).send().await.and_then(|r| r.error_for_status());
    match answer {
        Ok(_) => debug!("[NotificationManager] sendNotification: {event}/{id} sent"),
        Err(err) => {
            error!("[NotificationManager] sendNotification: {event}/{id} error={:#}", net::short(err));
            return false;
        }
    }
    true
}

fn change(f: impl FnOnce(&mut Obj)) -> Result<()> {
    let mut next = (*settings::notification()).clone();
    f(&mut next);
    settings::set_notification(next)
}

pub fn episode_downloaded(item: &Obj, episode: &Value) {
    fire("onPodcastEpisodeDownloaded", || {
        let podcast = &item["media"];
        let library = libraries::get(item.s("libraryId")).ok().flatten().map(|l| l.str("name")).unwrap_or("Unknown".into());
        json!({
            "libraryItemId": item["id"], "libraryId": item["libraryId"], "libraryName": library, "mediaTags": podcast.strings("tags").join(", "), "podcastTitle": podcast.g("title"),
            "podcastAuthor": podcast.s("author"), "podcastDescription": podcast.s("description"), "podcastGenres": podcast.strings("genres").join(", "), "episodeId": episode.g("id"),
            "episodeTitle": episode.g("title"), "episodeSubtitle": episode.s("subtitle"), "episodeDescription": episode.s("description")
        })
    });
}

pub fn feed_failed(url: &str, count: i64, title: &str, disabled: bool) {
    let title = if title.is_empty() { "Unknown Title" } else { title };
    fire(if disabled { "onRSSFeedDisabled" } else { "onRSSFeedFailed" }, || json!({ "feedUrl": url, "numFailed": count, "title": title }));
}

// API

fn answer() -> Res {
    json(Value::Object((*settings::notification()).clone()))
}

fn wanted(req: &Req) -> Result<Value, Fail> {
    req.need_admin()?;
    settings::notification().arr("notifications").iter().find(|n| n.s("id") == req.p("id")).cloned().ok_or(Fail::Code(404))
}

pub async fn get(req: Req) -> Res {
    req.need_admin()?;
    json(json!({ "data": *EVENTS, "settings": *settings::notification() }))
}

pub async fn data(req: Req) -> Res {
    req.need_admin()?;
    json(&*EVENTS)
}

pub async fn update(req: Req) -> Res {
    req.need_admin()?;
    change(|s| {
        s.insert("appriseApiUrl".into(), req.body.opt("appriseApiUrl").into());
        for (key, default) in [("maxFailedAttempts", 5.0), ("maxNotificationQueue", 20.0)] {
            s.insert(key.into(), crate::json::num(to_f64(req.body.g(key)).unwrap_or(default)));
        }
    })?;
    ok()
}

pub async fn fire_test(req: Req) -> Res {
    req.need_admin()?;
    if settings::notification().b("appriseApiUrl") {
        send_all("onTest", &json!({ "version": format!("v{VERSION}") }), req.flag("fail")).await;
    }
    ok()
}

pub async fn create(req: Req) -> Res {
    req.need_admin()?;
    let body = &req.body;
    if body.opt("eventName").is_some() && !body.arr("urls").is_empty() {
        let row = json!({
            "id": uuid::Uuid::new_v4().to_string(), "libraryId": body.opt("libraryId"), "eventName": body["eventName"], "urls": body["urls"], "titleTemplate": body.s("titleTemplate"),
            "bodyTemplate": body.s("bodyTemplate"), "enabled": body.b("enabled"), "type": body.opt("type"), "lastFiredAt": null, "lastAttemptFailed": false, "numConsecutiveFailedAttempts": 0,
            "numTimesFired": 0, "createdAt": now()
        });
        change(|s| s["notifications"].as_array_mut().into_iter().for_each(|l| l.push(row.clone())))?;
    }
    answer()
}

pub async fn remove(req: Req) -> Res {
    let id = wanted(&req)?.str("id");
    change(|s| s["notifications"].as_array_mut().into_iter().for_each(|l| l.retain(|n| n.s("id") != id)))?;
    answer()
}

pub async fn update_one(req: Req) -> Res {
    wanted(&req)?;
    let id = req.body.str("id");
    change(|s| {
        let Some(n) = s["notifications"].as_array_mut().and_then(|l| l.iter_mut().find(|n| n.s("id") == id)) else { return };
        if !n.b("enabled") && req.body.b("enabled") {
            n["lastFiredAt"] = Value::Null;
            n["lastAttemptFailed"] = false.into();
            n["numConsecutiveFailedAttempts"] = 0.into();
        }
        for key in ["libraryId", "eventName", "urls", "titleTemplate", "bodyTemplate", "enabled", "type"] {
            if let Some(value) = req.body.get(key).filter(|v| key != "urls" || v.is_array()) {
                n[key] = value.clone();
            }
        }
    })?;
    answer()
}

pub async fn test_one(req: Req) -> Res {
    let notification = wanted(&req)?;
    if !settings::notification().b("appriseApiUrl") {
        return text(400, "Apprise is not configured");
    }
    let Some(event) = EVENTS.arr("events").iter().find(|e| e["name"] == notification["eventName"]) else { return code(500) };
    if send(&notification, event.g("testData")).await { ok() } else { code(500) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates() {
        assert_eq!(fill("New {{title}} in {{ library }}: {{other}} {{n}}", &json!({ "title": "A", "library": "B", "n": 3 })), "New A in B: {{other}} 3");
        assert!(EVENTS.arr("events").len() == 6);
    }
}
