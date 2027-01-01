//! Signing in: passwords, tokens and sessions. Tokens of the original stay valid.
use crate::cfg::{cfg, env, env_num};
use crate::db::{db, now};
use crate::http::{code, json, json_code, redirect, set_cookie, text, Cookie, Fail, Req, Res};
use crate::json::{obj, Obj, J};
use crate::users::{self, User};
use crate::{debug, error, info, oidc, p, settings, warn};
use anyhow::{Context, Result};
use axum::body::Body;
use axum::http::Response;
use base64::Engine;
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, OnceLock};

static SECRET: OnceLock<String> = OnceLock::new();

pub fn secret() -> &'static str {
    SECRET.get().map_or("", String::as_str)
}

fn positive(name: &str, default: i64) -> i64 {
    env_num(name).filter(|v| *v > 0).unwrap_or(default)
}
fn refresh_expiry() -> i64 {
    positive("REFRESH_TOKEN_EXPIRY", 30 * 24 * 3600)
}
fn access_expiry() -> i64 {
    positive("ACCESS_TOKEN_EXPIRY", 3600)
}
fn grace_period() -> i64 {
    positive("REFRESH_TOKEN_GRACE_PERIOD", 600)
}

pub fn init() -> Result<()> {
    let value = if let Some(key) = env("JWT_SECRET_KEY") {
        info!("[TokenManager] JWT secret key set from ENV variable");
        key
    } else if let Some(key) = settings::server().opt("tokenSecret") {
        key.to_string()
    } else {
        info!("[TokenManager] JWT secret key not found, generating one");
        let bytes: Vec<u8> = (0..256).map(|_| rand::random()).collect();
        let key = base64::engine::general_purpose::STANDARD.encode(bytes);
        settings::change_server(|s| s["tokenSecret"] = key.clone().into())?;
        key
    };
    let _ = SECRET.set(value);
    Ok(())
}

fn sign(mut claims: Value, seconds: Option<i64>) -> Result<String> {
    let time = now() / 1000;
    claims["iat"] = time.into();
    if let Some(seconds) = seconds {
        claims["exp"] = (time + seconds).into();
    }
    encode(&Header::default(), &claims, &EncodingKey::from_secret(secret().as_bytes())).context("Failed to make a token")
}

/// A token without an end, as every account has one for old apps
pub fn permanent_token(id: &str, username: &str) -> Result<String> {
    sign(json!({ "userId": id, "username": username }), None)
}

pub fn api_key_token(key_id: &str, name: &str, seconds: Option<i64>) -> Result<String> {
    sign(json!({ "keyId": key_id, "name": name, "type": "api" }), seconds)
}

fn session_token(user: &User, kind: &str, seconds: i64) -> Result<String> {
    sign(json!({ "userId": user.id(), "username": user.name(), "jti": uuid::Uuid::new_v4().to_string(), "type": kind }), Some(seconds))
}

/// The content of a token that was made here. The end date is not checked.
fn read_token(token: &str) -> Option<Value> {
    let mut rules = Validation::new(Algorithm::HS256);
    rules.algorithms = vec![Algorithm::HS256, Algorithm::HS384, Algorithm::HS512];
    rules.validate_exp = false;
    rules.validate_aud = false;
    rules.required_spec_claims.clear();
    decode::<Value>(token, &DecodingKey::from_secret(secret().as_bytes()), &rules).ok().map(|t| t.claims)
}

fn is_expired(token: &Value) -> bool {
    token.b("exp") && token.f("exp") < now() as f64 / 1000.0
}

/// The user that a token is for, or the reason why it is not accepted
pub fn check_token(token: &str) -> Result<Result<Arc<User>, &'static str>> {
    let Some(content) = read_token(token) else { return Ok(Err("Invalid token")) };
    if content.s("type") == "api" {
        let Some(key) = db().get("apiKeys", content.s("keyId"))?.filter(|k| k.b("isActive")) else { return Ok(Err("Invalid API key")) };
        if is_expired(&content) {
            db().update("apiKeys", key.s("id"), obj(json!({ "isActive": false })))?;
            info!("[TokenManager] API key {} is expired - deactivated", key.s("id"));
            return Ok(Err("API key expired"));
        }
        return Ok(users::by_id(key.s("userId"))?.ok_or("Invalid API key"));
    }
    // A refresh token is only for getting new tokens
    if !content.b("userId") || content.s("type") == "refresh" {
        return Ok(Err("Invalid token"));
    }
    if is_expired(&content) {
        return Ok(Err("Token expired"));
    }
    let Some(user) = users::by_id_or_old_id(content.s("userId"))? else { return Ok(Err("Invalid token")) };
    users::mark_old_token(user.id(), !content.b("exp"));
    Ok(Ok(user))
}

pub fn token_of_request(req: &Req) -> Option<&str> {
    let header = req.header("authorization");
    let bearer = header.split_once(' ').filter(|(kind, _)| kind.eq_ignore_ascii_case("bearer")).map(|(_, token)| token.trim());
    bearer.or_else(|| Some(req.q("token"))).filter(|t| !t.is_empty())
}

pub fn user_of_request(req: &Req) -> Result<Option<Arc<User>>> {
    let Some(token) = token_of_request(req) else { return Ok(None) };
    Ok(check_token(token)?.ok().filter(|u| u.is_active()))
}

// Passwords

pub fn hash_password(password: &str) -> Result<String> {
    tokio::task::block_in_place(|| bcrypt::hash_with_result(password, 8).map(|h| h.format_for_version(bcrypt::Version::TwoA))).context("Hash failed")
}

pub fn is_password(password: &str, user: &User) -> bool {
    let hash = user.row.s("pash");
    if user.is_root() && password.is_empty() && hash.is_empty() {
        return true;
    }
    if password.is_empty() || hash.is_empty() {
        return false;
    }
    tokio::task::block_in_place(|| bcrypt::verify(password, hash).unwrap_or(false))
}

/// None: changed. Some: what is wrong.
pub fn change_password(user: &User, old: &str, new: &str) -> Result<Option<&'static str>> {
    if !user.is_root() && new.is_empty() {
        return Ok(Some("Invalid new password - Only root can have an empty password"));
    }
    if !is_password(old, user) {
        return Ok(Some("Invalid password"));
    }
    let hash = if new.is_empty() { String::new() } else { hash_password(new)? };
    users::update(user.id(), obj(json!({ "pash": hash })))?;
    info!("[LocalAuth] User \"{}\" changed password", user.name());
    Ok(None)
}

// Too many wrong passwords

pub struct Limiter {
    counts: Mutex<HashMap<String, (i64, i64)>>,
}
pub static LOGIN_LIMIT: LazyLock<Limiter> = LazyLock::new(|| Limiter { counts: Default::default() });
pub static PASSWORD_LIMIT: LazyLock<Limiter> = LazyLock::new(|| Limiter { counts: Default::default() });

impl Limiter {
    /// An answer if there were too many failures
    pub fn check(&self, key: &str) -> Option<Res> {
        let max = env_num("RATE_LIMIT_AUTH_MAX").unwrap_or(40);
        if max == 0 {
            return None;
        }
        let max = if max < 0 { 40 } else { max };
        let counts = self.counts.lock();
        let (count, until) = counts.get(key).copied().unwrap_or((0, 0));
        if until <= now() || count < max {
            return None;
        }
        warn!("[RateLimiter] Rate limit exceeded for {key}");
        let message = env("RATE_LIMIT_AUTH_MESSAGE").unwrap_or_else(|| "Too many authentication requests".into());
        let response = json_code(429, json!({ "error": message }));
        Some(response.map(|r| crate::http::with(r, "retry-after", &((until - now()) / 1000 + 1).to_string())))
    }

    pub fn failed(&self, key: &str) {
        let window = positive("RATE_LIMIT_AUTH_WINDOW", 10 * 60 * 1000);
        let mut counts = self.counts.lock();
        counts.retain(|_, (_, until)| *until > now());
        counts.entry(key.to_string()).or_insert((0, now() + window)).0 += 1;
    }
}

// Sessions

pub struct Tokens {
    pub access: String,
    pub refresh: String,
}

fn refresh_cookie(req: &Req, response: Response<Body>, token: &str) -> Response<Body> {
    let extra = if req.secure { "; HttpOnly; Secure; SameSite=Lax" } else { "; HttpOnly; SameSite=Lax" };
    set_cookie(response, Cookie { name: "refresh_token", value: token, age: refresh_expiry(), extra })
}

fn new_session(user: &User, req: &Req) -> Result<Tokens> {
    let tokens = Tokens { access: session_token(user, "access", access_expiry())?, refresh: session_token(user, "refresh", refresh_expiry())? };
    let row = json!({ "userId": user.id(), "ipAddress": req.ip, "userAgent": req.header("user-agent"), "refreshToken": tokens.refresh, "expiresAt": now() + refresh_expiry() * 1000 });
    db().insert("sessions", obj(row))?;
    Ok(tokens)
}

/// Gives a session new tokens. With `grace` the old one works a little longer, for a second tab that asks at the same moment.
fn rotate(session: &Obj, user: &User, grace: bool) -> Result<Tokens> {
    let previous = session.s("refreshToken");
    let refresh = session_token(user, "refresh", refresh_expiry())?;
    let (last, until) = if grace { (Some(previous), Some(crate::db::sql_date(now() + grace_period() * 1000))) } else { (None, None) };
    let changed = db().exec(
        "UPDATE sessions SET refreshToken = ?, expiresAt = ?, lastRefreshToken = ?, lastRefreshTokenExpiresAt = ?, updatedAt = ? WHERE id = ? AND refreshToken = ?",
        p![&refresh, crate::db::sql_date(now() + refresh_expiry() * 1000), last, until, crate::db::sql_date(now()), session.s("id"), previous],
    )?;
    let refresh = if changed > 0 { refresh } else { db().get("sessions", session.s("id"))?.context("The session is gone")?.str("refreshToken") };
    Ok(Tokens { access: session_token(user, "access", access_expiry())?, refresh })
}

fn session_of_token(token: &str) -> Result<Option<Obj>> {
    db().one("SELECT * FROM sessions WHERE refreshToken = ? OR lastRefreshToken = ?", p![token, token])
}

fn use_refresh_token(token: &str) -> Result<Result<(Arc<User>, Tokens), &'static str>> {
    let Some(content) = read_token(token) else {
        error!("[TokenManager] Invalid refresh token format");
        return Ok(Err("Invalid refresh token"));
    };
    if is_expired(&content) {
        info!("[TokenManager] Refresh token expired, cleaning up session");
        db().exec("DELETE FROM sessions WHERE refreshToken = ?", p![token])?;
        return Ok(Err("Refresh token expired"));
    }
    if content.s("type") != "refresh" {
        error!("[TokenManager] Failed to refresh token. Invalid token type: {}", content.s("type"));
        return Ok(Err("Invalid token type"));
    }
    let Some(session) = session_of_token(token)? else {
        error!("[TokenManager] Failed to refresh token. Session not found");
        return Ok(Err("Invalid refresh token"));
    };
    let is_current = session.s("refreshToken") == token;
    if is_current && session.i("expiresAt") < now() {
        db().delete("sessions", session.s("id"))?;
        return Ok(Err("Refresh token expired"));
    }
    if !is_current && session.i("lastRefreshTokenExpiresAt") <= now() {
        return Ok(Err("Invalid refresh token"));
    }
    let Some(user) = users::by_id(content.s("userId"))?.filter(|u| u.is_active()) else {
        error!("[TokenManager] Failed to refresh token. User not found or inactive for user id: {}", content.s("userId"));
        return Ok(Err("User not found or inactive"));
    };
    let tokens = if is_current { rotate(&session, &user, true)? } else { Tokens { access: session_token(&user, "access", access_expiry())?, refresh: session.str("refreshToken") } };
    Ok(Ok((user, tokens)))
}

fn refresh_token_of(req: &Req) -> Option<&str> {
    req.cookies.get("refresh_token").map(String::as_str).or_else(|| Some(req.header("x-refresh-token"))).filter(|t| !t.is_empty())
}

/// Signs a user out everywhere. If it is the user of this request, this session goes on with new tokens.
pub fn end_sessions(user: &User, req: &Req) -> Result<Option<Tokens>> {
    if req.user().id() == user.id() {
        if let Some(session) = refresh_token_of(req).map(session_of_token).transpose()?.flatten().filter(|s| s.s("userId") == user.id()) {
            let tokens = rotate(&session, user, false)?;
            db().exec("DELETE FROM sessions WHERE userId = ? AND id != ?", p![user.id(), session.s("id")])?;
            return Ok(Some(tokens));
        }
    }
    db().exec("DELETE FROM sessions WHERE userId = ?", p![user.id()])?;
    Ok(None)
}

pub fn with_refresh_cookie(req: &Req, response: Response<Body>, tokens: &Tokens) -> Response<Body> {
    refresh_cookie(req, response, &tokens.refresh)
}

pub fn remove_expired() -> Result<()> {
    let time = crate::db::sql_date(now());
    let sessions = db().exec("DELETE FROM sessions WHERE expiresAt < ?", p![&time])?;
    let keys = db().exec("UPDATE apiKeys SET isActive = 0 WHERE isActive = 1 AND expiresAt < ?", p![&time])?;
    if sessions + keys > 0 {
        info!("[Auth] Removed {sessions} expired sessions and deactivated {keys} expired API keys");
    }
    Ok(())
}

/// What the web page and the phone apps get after signing in
pub fn login_payload(user: &User) -> Result<Value> {
    Ok(json!({
        "user": user.browser_json(false, false)?, "userDefaultLibraryId": user.default_library()?, "serverSettings": settings::server_for_browser(),
        "ereaderDevices": settings::ereader_devices(user), "Source": cfg().source
    }))
}

/// `return_tokens`: the app keeps the token itself. Otherwise it is a cookie.
pub fn login_success(req: &Req, user: &User, return_tokens: bool) -> Result<(Value, Tokens)> {
    let tokens = new_session(user, req)?;
    let mut payload = login_payload(user)?;
    payload["user"]["refreshToken"] = if return_tokens { tokens.refresh.clone().into() } else { Value::Null };
    payload["user"]["accessToken"] = tokens.access.clone().into();
    Ok((payload, tokens))
}

fn find_login(req: &Req) -> Result<Option<Arc<User>>> {
    let (Some(name), Some(password)) = (req.body["username"].as_str(), req.body["password"].as_str()) else { return Ok(None) };
    let refused = |name: &str, reason: &str| error!("[LocalAuth] Failed login attempt for username \"{name}\" from ip {} ({reason})", req.ip);
    let user = match users::by_name(name)? {
        None => {
            refused(name, "User not found");
            return Ok(None);
        }
        Some(user) => user,
    };
    let reason = if !user.is_active() {
        "User is not active"
    } else if user.row.s("pash").is_empty() && !user.is_root() {
        "User has no password set. Might have been created with OpenID"
    } else if user.row.s("pash").is_empty() && !password.is_empty() {
        "Root user has no password set"
    } else if !is_password(password, &user) {
        "Invalid password"
    } else {
        info!("[LocalAuth] User \"{}\" logged in from ip {}", user.name(), req.ip);
        return Ok(Some(user));
    };
    refused(user.name(), reason);
    Ok(None)
}

pub async fn login(req: Req) -> Res {
    if let Some(refused) = LOGIN_LIMIT.check("local-login") {
        return refused;
    }
    if !settings::server().arr("authActiveAuthMethods").iter().any(|m| m == "local") {
        return code(401);
    }
    if !req.body.has("username") || !req.body.has("password") {
        LOGIN_LIMIT.failed("local-login");
        return code(400);
    }
    let Some(user) = find_login(&req)? else {
        LOGIN_LIMIT.failed("local-login");
        return code(401);
    };
    let return_tokens = req.header("x-return-tokens") == "true";
    let (payload, tokens) = login_success(&req, &user, return_tokens)?;
    let response = json(payload)?;
    Ok(if return_tokens { response } else { refresh_cookie(&req, response, &tokens.refresh) })
}

pub async fn refresh(req: Req) -> Res {
    let header = Some(req.header("x-refresh-token")).filter(|t| !t.is_empty());
    let Some(token) = header.or(req.cookies.get("refresh_token").map(String::as_str)).filter(|t| !t.is_empty()) else {
        error!("[Auth] Failed to refresh token. No refresh token provided");
        return json_code(401, json!({ "error": "No refresh token provided" }));
    };
    debug!("[Auth] refreshing token");
    match use_refresh_token(token)? {
        Err(reason) => json_code(401, json!({ "error": reason })),
        Ok((user, tokens)) => {
            let mut payload = login_payload(&user)?;
            payload["user"]["accessToken"] = tokens.access.into();
            payload["user"]["refreshToken"] = if header.is_some() { tokens.refresh.clone().into() } else { Value::Null };
            Ok(refresh_cookie(&req, json(payload)?, &tokens.refresh))
        }
    }
}

pub async fn logout(req: Req) -> Res {
    if let Some(token) = refresh_token_of(&req) {
        if req.flag("allDevices") {
            if let Some(session) = session_of_token(token)? {
                let count = db().exec("DELETE FROM sessions WHERE userId = ?", p![session.s("userId")])?;
                info!("[TokenManager] Invalidated all JWT sessions for user {}, {count} deleted", session.s("userId"));
            }
        } else {
            db().exec("DELETE FROM sessions WHERE refreshToken = ?", p![token])?;
        }
    } else {
        info!("[Auth] logout: No refresh token on request");
    }
    let method = req.cookies.get("auth_method").map_or("", String::as_str);
    let mut url = Value::Null;
    let mut gone = vec!["refresh_token", "auth_method"];
    if method == "openid" || method == "openid-mobile" {
        url = oidc::end_session_url(&req, req.cookies.get("openid_id_token").map(String::as_str), method).map_or(Value::Null, Value::from);
        gone.push("openid_id_token");
    }
    let mut response = json(json!({ "redirect_url": url }))?;
    for name in gone {
        response = set_cookie(response, Cookie { name, value: "", age: 0, extra: "" });
    }
    Ok(response)
}

// Signing in with another service. The steps of the service itself are in oidc.rs.

const TEN_MINUTES: i64 = 600;
const TEN_YEARS: i64 = 10 * 365 * 24 * 3600;

pub async fn openid_start(req: Req) -> Res {
    let start = match oidc::start(&req).await {
        Ok(start) => start,
        Err((status, message)) => return text(status, message),
    };
    let mut response = redirect(302, &start.url)?;
    if !start.is_mobile {
        let callback = if req.q("redirect_uri").is_empty() { req.q("callback") } else { req.q("redirect_uri") };
        if callback.is_empty() {
            return json_code(400, json!({ "message": "No callback parameter" }));
        }
        if !oidc::is_own_address(callback, &req) {
            warn!("[Auth] Rejected invalid callback URL: {callback}");
            return json_code(400, json!({ "message": "Invalid callback URL - must be same-origin" }));
        }
        if !req.q("state").is_empty() {
            response = set_cookie(response, Cookie { name: "auth_state", value: req.q("state"), age: TEN_MINUTES, extra: "; HttpOnly" });
        }
        response = set_cookie(response, Cookie { name: "auth_cb", value: callback, age: TEN_MINUTES, extra: "; HttpOnly" });
    }
    let method = if start.is_mobile { "openid-mobile" } else { "openid" };
    response = set_cookie(response, Cookie { name: "auth_method", value: method, age: TEN_YEARS, extra: "; HttpOnly" });
    Ok(set_cookie(response, Cookie { name: "openid_session", value: &start.session, age: TEN_MINUTES, extra: "; HttpOnly" }))
}

pub async fn openid_callback(req: Req) -> Res {
    let method = req.cookies.get("auth_method").map_or("", String::as_str).to_string();
    let by_app = method == "api" || method == "openid-mobile";
    let (user, id_token) = match oidc::finish(&req).await {
        Ok(found) => found,
        Err(failed) => {
            error!("[Auth] Error in openid callback - {}", failed.log);
            if failed.is_mobile {
                return text(failed.status, failed.message);
            }
            return redirect(302, &format!("{}/login?error={}&autoLaunch=0", base_of(&req), crate::util::encode_uri(failed.message)));
        }
    };
    let (payload, tokens) = login_success(&req, &user, by_app)?;
    let mut response = if by_app {
        json(&payload)?
    } else if let Some(callback) = req.cookies.get("auth_cb").filter(|c| !c.is_empty()) {
        let state = req.cookies.get("auth_state").map(|s| format!("&state={s}")).unwrap_or_default();
        let to = format!("{callback}?setToken={}&accessToken={}{state}", payload["user"].s("token"), payload["user"].s("accessToken"));
        refresh_cookie(&req, redirect(302, &to)?, &tokens.refresh)
    } else {
        error!("[Auth] No callback or already expired");
        redirect(302, &format!("{}/login?error={}&autoLaunch=0", base_of(&req), crate::util::encode_uri("No callback or already expired")))?
    };
    response = set_cookie(response, Cookie { name: "openid_id_token", value: &id_token, age: TEN_YEARS, extra: "; HttpOnly; Secure; SameSite=Strict" });
    Ok(response)
}

fn base_of(req: &Req) -> &str {
    &req.prefix[req.origin.len()..]
}

pub async fn openid_config(req: Req) -> Res {
    req.need_admin()?;
    if req.q("issuer").is_empty() {
        return Err(Fail::Text(400, "Invalid request. Query param 'issuer' is required".into()));
    }
    match oidc::issuer_config(req.q("issuer")).await {
        Ok(config) => json(config),
        Err((status, message)) => text(status, message),
    }
}
