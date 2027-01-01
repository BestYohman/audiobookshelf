//! Signing in with another service (OpenID Connect), with a code and PKCE.
use crate::cfg::cfg;
use crate::db::now;
use crate::http::{redirect, text, Req, Res};
use crate::json::{obj, Obj, J};
use crate::users::{self, User};
use crate::util::encode_uri;
use crate::{debug, error, info, net, settings, socket, warn};
use anyhow::{bail, ensure, Context, Result};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use parking_lot::Mutex;
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use url::Url;

const TEN_MINUTES: i64 = 600_000;
const TIMEOUT: Duration = Duration::from_secs(10);

pub struct Start {
    pub url: String,
    pub is_mobile: bool,
    pub session: String,
}

pub struct Failed {
    pub log: String,
    pub is_mobile: bool,
    pub status: u16,
    pub message: &'static str,
}

struct Session {
    state: String,
    verifier: Option<String>,
    is_mobile: bool,
    redirect_uri: String,
    expires: i64,
}

/// Sign-ins that have begun, by the cookie "openid_session"
static SESSIONS: LazyLock<Mutex<HashMap<String, Session>>> = LazyLock::new(Default::default);
/// Where an app wants to be called, by state
static APPS: LazyLock<Mutex<HashMap<String, (String, i64)>>> = LazyLock::new(Default::default);

fn random() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn scope() -> String {
    let s = settings::server();
    let more = ["authOpenIDGroupClaim", "authOpenIDAdvancedPermsClaim"].into_iter().filter_map(|k| s.opt(k)).map(|c| format!(" {c}"));
    std::iter::once("openid profile email".to_string()).chain(more).collect()
}

pub async fn start(req: &Req) -> Result<Start, (u16, String)> {
    let s = settings::server();
    if !settings::is_openid_valid(&s) {
        error!("[OidcAuth] OpenID Connect settings are not valid");
        return Err((500, "OpenID Connect settings are not valid".into()));
    }
    let bad = |message: &str| (400, message.to_string());
    let is_mobile = req.q("response_type") == "code" || !req.q("redirect_uri").is_empty() || !req.q("code_challenge").is_empty();
    if !["", "code"].contains(&req.q("response_type")) {
        return Err(bad("Invalid response_type, only code supported"));
    }
    let own = |path: &str| format!("{}{}/auth/openid/{path}", req.origin, s.s("authOpenIDSubfolderForRedirectURLs"));
    let (state, redirect_uri, verifier, challenge);
    if is_mobile {
        let app = req.q("redirect_uri");
        let allowed = s.strings("authOpenIDMobileRedirectURIs");
        if app.is_empty() || !(allowed.iter().any(|a| a == app) || allowed == ["*"]) {
            return Err(bad("Invalid redirect_uri"));
        }
        if req.q("code_challenge").is_empty() {
            return Err(bad("code_challenge required for mobile flow (PKCE)"));
        }
        if !["", "S256"].contains(&req.q("code_challenge_method")) {
            return Err(bad("Only S256 code_challenge_method method supported"));
        }
        state = if req.q("state").is_empty() { random() } else { req.q("state").to_string() };
        let mut apps = APPS.lock();
        apps.retain(|_, (_, expires)| *expires > now());
        apps.insert(state.clone(), (app.to_string(), now() + TEN_MINUTES));
        (redirect_uri, verifier, challenge) = (own("mobile-redirect"), None, req.q("code_challenge").to_string());
    } else {
        if !req.q("state").is_empty() {
            return Err(bad("Invalid state, not allowed on web flow"));
        }
        let secret = random();
        state = random();
        challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(secret.as_bytes()));
        (redirect_uri, verifier) = (own("callback"), Some(secret));
    }
    let mut url = Url::parse(s.s("authOpenIDAuthorizationURL")).map_err(|err| (500, err.to_string()))?;
    url.query_pairs_mut()
        .append_pair("client_id", s.s("authOpenIDClientID"))
        .append_pair("scope", &scope())
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");
    let session = random();
    let mut sessions = SESSIONS.lock();
    sessions.retain(|_, s| s.expires > now());
    sessions.insert(session.clone(), Session { state, verifier, is_mobile, redirect_uri, expires: now() + TEN_MINUTES });
    Ok(Start { url: url.into(), is_mobile, session })
}

/// The address to go to after signing in has to be on this server
pub fn is_own_address(address: &str, req: &Req) -> bool {
    let check = || -> Option<bool> {
        if address.is_empty() || address.starts_with("//") || address.starts_with("/\\") {
            return Some(false);
        }
        let own = Url::parse(&req.origin).ok()?;
        let url = if address.starts_with('/') { own.join(address) } else { Url::parse(address) }.ok()?;
        let path = crate::util::decode_uri(url.path());
        Some(url.origin() == own.origin() && !path.starts_with("//") && !path.starts_with("/\\") && url.path().starts_with(&format!("{}/", cfg().base)))
    };
    check().unwrap_or(false)
}

/// The service calls this address, and the app is called from here
pub async fn mobile_redirect(req: Req) -> Res {
    let (state, code) = (req.q("state"), req.q("code"));
    let found = APPS.lock().remove(state).filter(|(_, expires)| *expires > now());
    match found {
        Some((app, _)) => redirect(302, &format!("{app}?code={}&state={}", encode_uri(code), encode_uri(state))),
        None => {
            error!("[OidcAuth] /auth/openid/mobile-redirect route: State parameter mismatch");
            text(400, "State parameter mismatch")
        }
    }
}

/// The person is back from the service. Returns the user and the token for signing out there.
pub async fn finish(req: &Req) -> Result<(Arc<User>, String), Failed> {
    let id = req.cookies.get("openid_session").map_or("", String::as_str);
    let session = SESSIONS.lock().remove(id).filter(|s| s.expires > now());
    let Some(session) = session else {
        let is_mobile = req.cookies.get("auth_method").is_some_and(|m| m == "openid-mobile") || !req.q("code_verifier").is_empty();
        return Err(Failed { log: "No session".into(), is_mobile, status: 400, message: if is_mobile { "No session" } else { "No sign-in session" } });
    };
    let failed = |status: u16, message: &'static str, err: anyhow::Error| Failed { log: format!("{err:#}"), is_mobile: session.is_mobile, status, message };
    let (info, id_token) = ask_service(req, &session).await.map_err(|err| failed(500, "Error in callback", err))?;
    debug!("[OidcAuth] openid callback userinfo={info}");
    let user = user_for(&info).map_err(|err| failed(401, "Unauthorized", err))?;
    Ok((user, id_token))
}

async fn ask_service(req: &Req, session: &Session) -> Result<(Value, String)> {
    let s = settings::server();
    if !req.q("error").is_empty() {
        bail!("{} {}", req.q("error"), req.q("error_description"));
    }
    ensure!(req.q("state") == session.state, "state mismatch");
    ensure!(!req.q("code").is_empty(), "code missing from response");
    let verifier = Some(req.q("code_verifier")).filter(|v| !v.is_empty()).or(session.verifier.as_deref()).context("code_verifier is missing")?;
    let (client, secret) = (s.s("authOpenIDClientID"), s.s("authOpenIDClientSecret"));
    let form_encode = |text: &str| url::form_urlencoded::byte_serialize(text.as_bytes()).collect::<String>();
    let request = net::client()
        .post(s.s("authOpenIDTokenURL"))
        .header("authorization", format!("Basic {}", STANDARD.encode(format!("{}:{}", form_encode(client), form_encode(secret)))))
        .header("accept", "application/json")
        .form(&[("grant_type", "authorization_code"), ("code", req.q("code")), ("redirect_uri", &session.redirect_uri), ("code_verifier", verifier)]);
    let response = request.timeout(TIMEOUT).send().await.map_err(net::short)?;
    let status = response.status();
    let tokens: Value = serde_json::from_slice(&response.bytes().await.map_err(net::short)?).with_context(|| format!("The answer for the token is not JSON ({status})"))?;
    if !status.is_success() {
        bail!("The service has refused the token ({status}): {} {}", tokens.s("error"), tokens.s("error_description"));
    }
    let id_token = tokens.opt("id_token").context("id_token not present in TokenSet")?;
    let claims = check_id_token(id_token, client, secret).await?;
    let access = tokens.opt("access_token").context("access_token not present in TokenSet")?;
    let info = net::json_of(net::client().get(s.s("authOpenIDUserInfoURL")).bearer_auth(access).header("accept", "application/json"), TIMEOUT).await.context("The user information can not be loaded")?;
    ensure!(info.opt("sub").is_some(), "Invalid userinfo, no sub");
    ensure!(info["sub"] == claims["sub"], "userinfo sub mismatch");
    Ok((info, id_token.to_string()))
}

async fn check_id_token(token: &str, client: &str, secret: &str) -> Result<Value> {
    let s = settings::server();
    let wanted = s.s("authOpenIDTokenSigningAlgorithm");
    let algorithm: Algorithm = wanted.parse().ok().with_context(|| format!("The algorithm \"{wanted}\" is not supported"))?;
    let header = decode_header(token)?;
    ensure!(header.alg == algorithm, "unexpected JWT alg received, expected {wanted}, got: {:?}", header.alg);
    let keys = if matches!(algorithm, Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512) {
        vec![DecodingKey::from_secret(secret.as_bytes())]
    } else {
        let set = net::json_of(net::client().get(s.s("authOpenIDJwksURL")), TIMEOUT).await.context("The keys of the service can not be loaded")?;
        // Keys of a kind that is not known are passed over
        let all: Vec<_> = set.arr("keys").iter().filter_map(|k| serde_json::from_value::<JwkSet>(json!({ "keys": [k] })).ok()).flat_map(|s| s.keys).collect();
        let fits = all.iter().filter(|k| header.kid.is_none() || k.common.key_id == header.kid);
        fits.filter_map(|k| DecodingKey::from_jwk(k).ok()).collect()
    };
    let mut rules = Validation::new(algorithm);
    rules.set_audience(&[client]);
    rules.set_issuer(&[s.s("authOpenIDIssuerURL")]);
    let mut result = Err(anyhow::Error::msg("no valid key found in issuer's jwks_uri for key parameters"));
    for key in &keys {
        result = decode::<Value>(token, key, &rules).map(|t| t.claims).map_err(|err| anyhow::Error::from(err).context("The token of the service is not valid"));
        if result.is_ok() {
            break;
        }
    }
    result
}

/// The user that belongs to an identity of the service
fn user_for(info: &Value) -> Result<Arc<User>> {
    let s = settings::server();
    let claim = s.opt("authOpenIDGroupClaim");
    if let Some(claim) = claim {
        ensure!(info.b(claim), "Group claim {claim} not found or empty in userinfo");
    }
    let mut is_new = false;
    let user = match find_user(info)? {
        Some(user) => user,
        None => {
            ensure!(s.b("authOpenIDAutoRegister"), "User not found and auto-register is disabled");
            info!("[User] openid: Auto-registering user with sub \"{}\"", info.s("sub"));
            is_new = true;
            register(info)?
        }
    };
    ensure!(user.is_active(), "User not active or not found");
    let result = (|| {
        let user = set_group(user.clone(), info, claim)?;
        set_permissions(user, info, s.opt("authOpenIDAdvancedPermsClaim"))
    })();
    if result.is_err() && is_new {
        users::remove(user.id())?;
    }
    result
}

fn find_user(info: &Value) -> Result<Option<Arc<User>>> {
    let sub = info.s("sub");
    if let Some(user) = users::by_openid_sub(sub)? {
        return Ok(Some(user));
    }
    let found = match settings::server().s("authOpenIDMatchExistingBy") {
        "email" => {
            let email = info.opt("email").context("No email in userinfo")?;
            ensure!(info.g("email_verified") != &Value::Bool(false), "User not found and email \"{email}\" is not verified");
            users::by_email(email)?
        }
        "username" => users::by_name(info.opt("preferred_username").or(info.opt("username")).context("No username in userinfo")?)?,
        _ => None,
    };
    let Some(user) = found else { return Ok(None) };
    if let Some(other) = user.openid_sub() {
        bail!("User \"{}\" is already linked to another OpenID subject \"{other}\"", user.name());
    }
    if !user.is_active() {
        return Ok(Some(user));
    }
    let user = users::change(user.id(), "extraData", |extra| {
        *extra = Value::Object(obj(extra.take()));
        extra["authOpenIDSub"] = sub.into();
    })?;
    Ok(Some(user))
}

fn register(info: &Value) -> Result<Arc<User>> {
    let name = ["preferred_username", "name", "sub"].iter().find_map(|k| info.opt(k)).unwrap_or("");
    let email = info.opt("email").filter(|_| info.b("email_verified"));
    let extra = json!({ "authOpenIDSub": info["sub"], "seriesHideFromContinueListening": [] });
    let user = users::create("user", name, email.into(), Value::Null, users::default_permissions("user"), extra)?;
    socket::emit_admins("user_added", user.browser_json(false, false)?);
    Ok(user)
}

fn set_group(user: Arc<User>, info: &Value, claim: Option<&str>) -> Result<Arc<User>> {
    let Some(claim) = claim else { return Ok(user) };
    let groups: Vec<String> = match info.g(claim) {
        Value::String(one) => vec![one.to_lowercase()],
        list => list.as_array().context("The groups are not a list")?.iter().filter_map(Value::as_str).map(str::to_lowercase).collect(),
    };
    let kind = ["admin", "user", "guest"].into_iter().find(|k| groups.iter().any(|g| g == k)).with_context(|| format!("No valid group found in userinfo: {}", info[claim]))?;
    if user.is_root() {
        ensure!(kind == "admin", "Root user \"{}\" cannot be downgraded to {kind}. Denying login.", user.name());
        return Ok(user);
    }
    if user.kind() == kind {
        return Ok(user);
    }
    info!("[OidcAuth] openid callback: Updating user \"{}\" type to \"{kind}\" from \"{}\"", user.name(), user.kind());
    users::update(user.id(), obj(json!({ "type": kind })))
}

fn set_permissions(user: Arc<User>, info: &Value, claim: Option<&str>) -> Result<Arc<User>> {
    let Some(claim) = claim.filter(|_| !user.is_admin()) else { return Ok(user) };
    let wanted = info.g(claim).as_object().with_context(|| format!("Advanced permissions claim {claim} not found in userinfo"))?;
    let mut next: Obj = obj(user.row.g("permissions").clone());
    for (name, value) in wanted {
        let Some((_, own)) = users::PERMISSION_NAMES.iter().find(|(n, _)| n == name) else { bail!("Unexpected permission property: {name}") };
        if *own == "librariesAccessible" || *own == "itemTagsSelected" {
            ensure!(value.is_null() || crate::json::is_string_list(value), "Invalid permission property \"{name}\", expecting array of strings");
        } else {
            next.insert(own.to_string(), crate::json::truthy(value).into());
        }
    }
    for (all, list, from) in [("accessAllLibraries", "librariesAccessible", "allowedLibraries"), ("accessAllTags", "itemTagsSelected", "allowedTags")] {
        if next.b(all) {
            next.insert(list.into(), json!([]));
        } else if !wanted.arr(from).is_empty() {
            next.insert(list.into(), wanted[from].clone());
        }
    }
    if Value::Object(next.clone()) == *user.row.g("permissions") {
        return Ok(user);
    }
    info!("[OidcAuth] openid callback: Updating advanced perms for user \"{}\"", user.name());
    users::update(user.id(), obj(json!({ "permissions": next })))
}

/// Where a person goes to sign out of the service too
pub fn end_session_url(req: &Req, id_token: Option<&str>, method: &str) -> Option<String> {
    let s = settings::server();
    if !settings::is_openid_valid(&s) {
        warn!("[OidcAuth] Cannot build end session URL - the settings are not valid");
        return None;
    }
    let mut url = Url::parse(s.opt("authOpenIDLogoutURL")?).ok()?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("client_id", s.s("authOpenIDClientID"));
        if let Some(token) = id_token {
            query.append_pair("id_token_hint", token);
        }
        if method == "openid" {
            query.append_pair("post_logout_redirect_uri", &format!("{}{}/login", req.origin, cfg().base));
        }
    }
    Some(url.into())
}

/// The addresses of a service, for filling in the settings page
pub async fn issuer_config(issuer: &str) -> Result<Value, (u16, String)> {
    const PATH: &str = "/.well-known/openid-configuration";
    let url = Url::parse(&format!("{}{PATH}", issuer.trim_end_matches('/'))).ok().filter(|u| u.path().ends_with(PATH)).ok_or((400, "Invalid request. Query param 'issuer' is invalid".to_string()))?;
    let found = net::json_of(net::client().get(url.clone()), TIMEOUT).await.map_err(|err| {
        error!("[OidcAuth] Failed to get openid configuration at \"{url}\": {err:#}");
        (400, "Failed to get openid configuration".to_string())
    })?;
    let keys = ["issuer", "authorization_endpoint", "token_endpoint", "userinfo_endpoint", "end_session_endpoint", "jwks_uri", "id_token_signing_alg_values_supported"];
    Ok(keys.iter().filter_map(|k| Some((k.to_string(), found.get(*k)?.clone()))).collect::<Obj>().into())
}
