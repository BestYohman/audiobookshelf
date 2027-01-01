//! The three groups of settings that are kept in the database.
use crate::cfg::{self, env, metadata_path};
use crate::db::db;
use crate::json::{obj, to_f64, truthy, Obj, J};
use crate::{html, info, log};
use anyhow::Result;
use parking_lot::RwLock;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

const PATCHABLE: &[&str] = &[
    "scannerParseSubtitle", "scannerFindCovers", "scannerCoverProvider", "scannerPreferMatchedMetadata", "scannerDisableWatcher", "storeCoverWithItem",
    "storeMetadataWithItem", "allowIframe", "allowedOrigins", "backupSchedule", "backupsToKeep", "maxBackupSize", "logLevel", "homeBookshelfView", "bookshelfView",
    "dateFormat", "timeFormat", "language", "chromecastEnabled", "sortingIgnorePrefix",
];

/// Never sent to the web page
const SECRET: &[&str] = &["tokenSecret", "authOpenIDClientID", "authOpenIDClientSecret", "authOpenIDMobileRedirectURIs", "authOpenIDGroupClaim", "authOpenIDAdvancedPermsClaim"];

#[derive(Default)]
struct All {
    server: Arc<Obj>,
    email: Arc<Obj>,
    notification: Arc<Obj>,
}

fn all() -> &'static RwLock<All> {
    static ALL: OnceLock<RwLock<All>> = OnceLock::new();
    ALL.get_or_init(Default::default)
}

pub fn server() -> Arc<Obj> {
    all().read().server.clone()
}
pub fn email() -> Arc<Obj> {
    all().read().email.clone()
}
pub fn notification() -> Arc<Obj> {
    all().read().notification.clone()
}

fn default_server() -> Obj {
    obj(json!({
        "id": "server-settings", "tokenSecret": null, "scannerFindCovers": false, "scannerCoverProvider": "google", "scannerParseSubtitle": false,
        "scannerPreferMatchedMetadata": false, "scannerDisableWatcher": false, "storeCoverWithItem": false, "storeMetadataWithItem": false, "metadataFileFormat": "json",
        "rateLimitLoginRequests": 10, "rateLimitLoginWindow": 600000, "allowIframe": false, "backupPath": metadata_path(&["backups"]), "backupSchedule": false,
        "backupsToKeep": 2, "maxBackupSize": 1, "loggerDailyLogsToKeep": 7, "loggerScannerLogsToKeep": 2, "homeBookshelfView": 1, "bookshelfView": 1,
        "podcastEpisodeSchedule": "0 * * * *", "sortingIgnorePrefix": false, "sortingPrefixes": ["the", "a"], "chromecastEnabled": false, "dateFormat": "MM/dd/yyyy",
        "timeFormat": "HH:mm", "language": "en-us", "allowedOrigins": [], "logLevel": log::level(), "version": cfg::VERSION, "buildNumber": cfg::BUILD_NUMBER,
        "authLoginCustomMessage": null, "authActiveAuthMethods": ["local"], "authOpenIDIssuerURL": null, "authOpenIDAuthorizationURL": null, "authOpenIDTokenURL": null,
        "authOpenIDUserInfoURL": null, "authOpenIDJwksURL": null, "authOpenIDLogoutURL": null, "authOpenIDClientID": null, "authOpenIDClientSecret": null,
        "authOpenIDTokenSigningAlgorithm": "RS256", "authOpenIDButtonText": "Login with OpenId", "authOpenIDAutoLaunch": false, "authOpenIDAutoRegister": false,
        "authOpenIDMatchExistingBy": null, "authOpenIDMobileRedirectURIs": ["audiobookshelf://oauth"], "authOpenIDGroupClaim": "", "authOpenIDAdvancedPermsClaim": "",
    }))
}

/// Settings of any version, completed and checked
fn read_server(saved: &Obj) -> Obj {
    let mut s = default_server();
    let booleans = [
        "scannerFindCovers", "scannerPreferMatchedMetadata", "scannerDisableWatcher", "storeCoverWithItem", "storeMetadataWithItem", "allowIframe", "sortingIgnorePrefix",
        "chromecastEnabled", "authOpenIDAutoLaunch", "authOpenIDAutoRegister", "scannerParseSubtitle",
    ];
    for key in booleans {
        s[key] = saved.b(key).into();
    }
    // Empty and 0 mean the default here
    let or_default = [
        "scannerCoverProvider", "backupPath", "backupSchedule", "backupsToKeep", "loggerDailyLogsToKeep", "loggerScannerLogsToKeep", "dateFormat", "timeFormat", "language",
        "allowedOrigins", "logLevel", "authActiveAuthMethods", "authOpenIDIssuerURL", "authOpenIDAuthorizationURL", "authOpenIDTokenURL", "authOpenIDUserInfoURL",
        "authOpenIDJwksURL", "authOpenIDLogoutURL", "authOpenIDClientID", "authOpenIDClientSecret", "authOpenIDTokenSigningAlgorithm", "authOpenIDButtonText",
        "authOpenIDMatchExistingBy", "authOpenIDMobileRedirectURIs", "authOpenIDGroupClaim", "authOpenIDAdvancedPermsClaim",
    ];
    for key in or_default {
        if saved.b(key) {
            s[key] = saved[key].clone();
        }
    }
    s["tokenSecret"] = saved.g("tokenSecret").clone();
    s["sortingPrefixes"] = if saved.b("sortingPrefixes") { saved["sortingPrefixes"].clone() } else { json!(["the"]) };
    s["version"] = saved.g("version").clone();
    s["buildNumber"] = saved.i("buildNumber").into();
    for key in ["rateLimitLoginRequests", "rateLimitLoginWindow", "maxBackupSize"] {
        if let Some(value) = to_f64(saved.g(key)) {
            s[key] = crate::json::num(value);
        }
    }
    s["bookshelfView"] = saved.i("bookshelfView").into();
    s["homeBookshelfView"] = if saved.has("homeBookshelfView") { saved.i("homeBookshelfView") } else { saved.i("bookshelfView") }.into();
    let message = html::sanitize(saved.s("authLoginCustomMessage"));
    s["authLoginCustomMessage"] = if message.is_empty() { Value::Null } else { message.into() };
    if let Some(value) = saved.get("authOpenIDSubfolderForRedirectURLs") {
        s.insert("authOpenIDSubfolderForRedirectURLs".into(), value.clone());
    }
    // Names of versions before 2.1
    for (old, new) in [("storeCoverWithBook", "storeCoverWithItem"), ("storeMetadataWithBook", "storeMetadataWithItem")] {
        if saved.has(old) {
            s[new] = saved.b(old).into();
        }
    }
    let mut methods: Vec<String> = s.strings("authActiveAuthMethods");
    if !is_openid_valid(&s) {
        methods.retain(|m| m != "openid");
    }
    if methods.is_empty() {
        methods.push("local".into());
    }
    s["authActiveAuthMethods"] = methods.into();
    log::set_level(s.i("logLevel"));
    if let Some(path) = env("BACKUP_PATH").filter(|p| p != s.s("backupPath")) {
        info!("[ServerSettings] Using backup path from environment variable {path}");
        s["backupPath"] = path.into();
    }
    if env("ALLOW_IFRAME").as_deref() == Some("1") && !s.b("allowIframe") {
        info!("[ServerSettings] Using allowIframe from environment variable");
        s["allowIframe"] = true.into();
    }
    s
}

pub fn is_openid_valid(s: &Obj) -> bool {
    ["authOpenIDIssuerURL", "authOpenIDAuthorizationURL", "authOpenIDTokenURL", "authOpenIDUserInfoURL", "authOpenIDJwksURL", "authOpenIDClientID", "authOpenIDClientSecret", "authOpenIDTokenSigningAlgorithm"]
        .iter()
        .all(|key| s.b(key))
}

fn read_email(saved: &Obj) -> Obj {
    let mut s = obj(json!({ "id": "email-settings", "host": null, "port": 465, "secure": true, "rejectUnauthorized": true, "user": null, "pass": null, "testAddress": null, "fromAddress": null, "ereaderDevices": [] }));
    if saved.is_empty() {
        return s;
    }
    for key in ["host", "port", "user", "pass", "testAddress", "fromAddress"] {
        s[key] = saved.g(key).clone();
    }
    s["secure"] = saved.b("secure").into();
    s["rejectUnauthorized"] = (!saved.contains_key("rejectUnauthorized") || saved.b("rejectUnauthorized")).into();
    s["ereaderDevices"] = saved.arr("ereaderDevices").to_vec().into();
    s
}

fn read_notification(saved: &Obj) -> Obj {
    let read_one = |n: &Value| {
        json!({
            "id": n.g("id"), "libraryId": n.opt("libraryId"), "eventName": n.g("eventName"), "urls": n.arr("urls"), "titleTemplate": n.s("titleTemplate"), "bodyTemplate": n.s("bodyTemplate"),
            "enabled": n.b("enabled"), "type": n.opt("type").unwrap_or("info"), "lastFiredAt": if n.b("lastFiredAt") { n["lastFiredAt"].clone() } else { Value::Null },
            "lastAttemptFailed": n.b("lastAttemptFailed"), "numConsecutiveFailedAttempts": n.i("numConsecutiveFailedAttempts"), "numTimesFired": n.i("numTimesFired"), "createdAt": n.g("createdAt")
        })
    };
    let or = |key: &str, default: i64| if saved.b(key) { saved[key].clone() } else { default.into() };
    obj(json!({
        "id": "notification-settings",
        "appriseType": if saved.is_empty() { json!("api") } else { saved.g("appriseType").clone() },
        "appriseApiUrl": saved.opt("appriseApiUrl"),
        "notifications": saved.arr("notifications").iter().map(read_one).collect::<Vec<_>>(),
        "maxFailedAttempts": or("maxFailedAttempts", 5),
        "maxNotificationQueue": or("maxNotificationQueue", 20),
        "notificationDelay": or("notificationDelay", 1000),
    }))
}

/// Reads all settings from the database. Changes the saved version to this one.
pub fn load() -> Result<()> {
    let rows = db().all("SELECT value FROM settings", vec![])?;
    let find = |id: &str| rows.iter().map(|r| r.g("value")).find(|v| v.s("id") == id).and_then(Value::as_object).cloned().unwrap_or_default();
    let saved = find("server-settings");
    let server = if saved.is_empty() { default_server() } else { read_server(&saved) };
    let previous = saved.str("version");
    *all().write() = All { server: Arc::new(server), email: Arc::new(read_email(&find("email-settings"))), notification: Arc::new(read_notification(&find("notification-settings"))) };
    if previous != cfg::VERSION || saved.i("buildNumber") != cfg::BUILD_NUMBER {
        if !previous.is_empty() {
            info!("[Database] Server upgrade detected from {previous} to {}", cfg::VERSION);
        }
        change_server(|s| {
            s["version"] = cfg::VERSION.into();
            s["buildNumber"] = cfg::BUILD_NUMBER.into();
        })?;
    }
    Ok(())
}

pub fn save(value: &Obj) -> Result<()> {
    let date = crate::db::sql_date(crate::db::now());
    db().exec(
        "INSERT INTO settings (`key`, value, createdAt, updatedAt) VALUES (?, ?, ?, ?) ON CONFLICT (`key`) DO UPDATE SET value = excluded.value, updatedAt = excluded.updatedAt",
        crate::p![value.s("id"), Value::Object(value.clone()).to_string(), &date, &date],
    )?;
    Ok(())
}

pub fn change_server(f: impl FnOnce(&mut Obj)) -> Result<()> {
    let mut next = (*server()).clone();
    f(&mut next);
    save(&next)?;
    all().write().server = Arc::new(next);
    Ok(())
}

pub fn set_email(next: Obj) -> Result<()> {
    save(&next)?;
    all().write().email = Arc::new(next);
    Ok(())
}

pub fn set_notification(next: Obj) -> Result<()> {
    save(&next)?;
    all().write().notification = Arc::new(next);
    Ok(())
}

/// Changes the settings of the settings page. Returns false if everything was already that way.
pub fn patch_server(payload: &Obj) -> Result<bool> {
    let current = server();
    let changes: Vec<(&String, &Value)> = payload.iter().filter(|(k, v)| PATCHABLE.contains(&k.as_str()) && current.g(k) != *v).collect();
    if changes.is_empty() {
        return Ok(false);
    }
    change_server(|s| {
        for (key, value) in changes {
            if key == "logLevel" {
                log::set_level(to_f64(value).unwrap_or(log::INFO as f64) as i64);
            }
            s.insert(key.clone(), value.clone());
        }
    })?;
    Ok(true)
}

pub fn server_for_browser() -> Value {
    let mut s = (*server()).clone();
    for key in SECRET {
        s.remove(*key);
    }
    s.insert("timeZone".into(), crate::util::time_zone().into());
    Value::Object(s)
}

/// What the sign-in page needs
pub fn auth_form_data() -> Value {
    let s = server();
    let mut out = json!({ "authLoginCustomMessage": html::sanitize(s.s("authLoginCustomMessage")) });
    if s.arr("authActiveAuthMethods").iter().any(|m| m == "openid") {
        out["authOpenIDButtonText"] = s["authOpenIDButtonText"].clone();
        out["authOpenIDAutoLaunch"] = s["authOpenIDAutoLaunch"].clone();
    }
    out
}

/// Settings of the page for sign-in methods, for admins only
pub fn authentication() -> Value {
    let s = server();
    let mut out: Obj = s.iter().filter(|(k, _)| k.starts_with("auth")).map(|(k, v)| (k.clone(), v.clone())).collect();
    out.insert("authOpenIDSamplePermissions".into(), crate::users::sample_permissions().into());
    Value::Object(out)
}

/// Devices for "send e-book" that this user may use
pub fn ereader_devices(user: &crate::users::User) -> Vec<Value> {
    email().arr("ereaderDevices").iter().filter(|d| can_use_device(d, user)).cloned().collect()
}

pub fn can_use_device(device: &Value, user: &crate::users::User) -> bool {
    match device.opt("availabilityOption").unwrap_or("adminOrUp") {
        "adminOrUp" => user.is_admin(),
        "userOrUp" => user.is_admin() || user.kind() == "user",
        "guestOrUp" => true,
        "specificUsers" => device.arr("users").iter().any(|id| id == user.id()),
        _ => false,
    }
}
