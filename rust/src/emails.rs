//! E-mail: a test message, and e-books for reading devices.
use crate::http::{code, json, ok, text, Fail, Req, Res};
use crate::json::{num, obj, same, to_f64, truthy, Obj, J};
use crate::{error, info, library, settings, socket, util};
use anyhow::{Context, Result};
use lettre::message::{header::ContentType, Attachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde_json::{json, Value};

/// Changes the settings. Returns false if everything was already that way.
pub fn update_settings(changes: &Obj) -> Result<bool> {
    let current = settings::email();
    let mut next = (*current).clone();
    for (key, value) in changes {
        let value = match key.as_str() {
            "port" => num(to_f64(value).unwrap_or(465.0)),
            "secure" | "rejectUnauthorized" => truthy(value).into(),
            "ereaderDevices" => match value.as_array() {
                Some(devices) => devices.iter().filter_map(clean_device).collect(),
                None => continue,
            },
            "host" | "user" | "pass" | "testAddress" | "fromAddress" => value.clone(),
            _ => continue,
        };
        next.insert(key.clone(), value);
    }
    if next.iter().all(|(k, v)| same(current.g(k), v)) {
        return Ok(false);
    }
    settings::set_email(next)?;
    Ok(true)
}

fn clean_device(device: &Value) -> Option<Value> {
    if device.opt("name").is_none() || device.opt("email").is_none() {
        error!("[EmailSettings] Update ereader device is invalid {device}");
        return None;
    }
    let mut device = device.clone();
    let for_some = device.s("availabilityOption") == "specificUsers";
    let known = ["adminOrUp", "userOrUp", "guestOrUp"].contains(&device.s("availabilityOption"));
    if !known && !(for_some && !device.arr("users").is_empty()) {
        device["availabilityOption"] = "adminOrUp".into();
    }
    if device.s("availabilityOption") != "specificUsers" && !device.arr("users").is_empty() {
        device["users"] = json!([]);
    }
    Some(device)
}

fn transport() -> Result<AsyncSmtpTransport<Tokio1Executor>> {
    let s = settings::email();
    let host = s.opt("host").context("No host")?;
    let port = to_f64(s.g("port")).filter(|p| *p > 0.0).unwrap_or(465.0) as u16;
    let tls = TlsParameters::builder(host.to_string()).dangerous_accept_invalid_certs(!s.b("rejectUnauthorized")).build()?;
    // Other ports begin without encryption and change to it if the server can
    let tls = if port == 465 && s.b("secure") { Tls::Wrapper(tls) } else { Tls::Opportunistic(tls) };
    let mut builder = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host).port(port).tls(tls).timeout(Some(std::time::Duration::from_secs(60)));
    if let Some(user) = s.opt("user") {
        builder = builder.credentials(Credentials::new(user.to_string(), s.str("pass")));
    }
    Ok(builder.build())
}

/// The address of the sender can have a name: "Books <books@example.com>"
fn message(to: &str, subject: &str) -> Result<lettre::message::MessageBuilder> {
    let from: Mailbox = settings::email().s("fromAddress").parse().context("Invalid address of the sender")?;
    let mut message = Message::builder().from(from).subject(subject).message_id(None);
    for address in to.split(',').map(str::trim).filter(|a| !a.is_empty()) {
        message = message.to(address.parse().with_context(|| format!("Invalid address \"{address}\""))?);
    }
    Ok(message)
}

async fn send(build: impl FnOnce() -> Result<Message>, problem: &str) -> Res {
    let connection = match transport() {
        Ok(transport) => transport.test_connection().await.map_err(anyhow::Error::from).and_then(|works| works.then_some(transport).context("The server does not answer")),
        Err(err) => Err(err),
    };
    let transport = match connection {
        Ok(transport) => transport,
        Err(err) => {
            error!("[EmailManager] Failed to verify SMTP connection config: {err:#}");
            return text(400, "Failed to verify SMTP connection configuration");
        }
    };
    let result = match build() {
        Ok(message) => transport.send(message).await.map_err(anyhow::Error::from),
        Err(err) => Err(err),
    };
    match result {
        Ok(_) => ok(),
        Err(err) => {
            error!("[EmailManager] {problem}: {err:#}");
            text(400, format!("{err:#}"))
        }
    }
}

// API. Other users are told that there is nothing here.

fn need_admin(req: &Req) -> Result<(), Fail> {
    if req.user().is_admin() { Ok(()) } else { Err(Fail::Code(404)) }
}

pub async fn get_settings(req: Req) -> Res {
    need_admin(&req)?;
    json(json!({ "settings": *settings::email() }))
}

pub async fn patch_settings(req: Req) -> Res {
    need_admin(&req)?;
    update_settings(&req.fields())?;
    json(json!({ "settings": *settings::email() }))
}

pub async fn send_test(req: Req) -> Res {
    need_admin(&req)?;
    info!("[EmailManager] Sending test email");
    let s = settings::email();
    let to = s.opt("testAddress").unwrap_or(s.s("fromAddress"));
    send(|| Ok(message(to, "Test email from Audiobookshelf")?.body("Success!".to_string())?), "Failed to send test email").await
}

pub async fn update_devices(req: Req) -> Res {
    need_admin(&req)?;
    let Some(devices) = req.body.g("ereaderDevices").as_array() else { return text(400, "Invalid payload. ereaderDevices array required") };
    if devices.iter().any(|d| d.opt("name").is_none() || d.opt("email").is_none()) {
        return text(400, "Invalid payload. ereaderDevices array items must have name and email");
    }
    let updated = update_settings(&obj(json!({ "ereaderDevices": devices })))?;
    let out = json!({ "ereaderDevices": settings::email()["ereaderDevices"] });
    if updated {
        socket::emit_admins("ereader-devices-updated", out.clone());
    }
    json(out)
}

pub async fn send_ebook(req: Req) -> Res {
    let name = req.body.s("deviceName");
    let s = settings::email();
    let Some(device) = s.arr("ereaderDevices").iter().find(|d| d.s("name") == name) else { return text(404, "Ereader device not found") };
    if !settings::can_use_device(device, req.user()) {
        return code(403);
    }
    let Some(item) = library::load_item(req.body.s("libraryItemId"))? else { return text(404, "Library item not found") };
    if !req.user().can_see_item(&item) {
        return code(403);
    }
    let file = item["media"].g("ebookFile").g("metadata");
    if file.is_null() {
        return text(404, "Ebook file not found");
    }
    let (file_name, path) = (file.str("filename"), file.str("path"));
    info!("[EmailManager] Sending ebook \"{file_name}\" to device \"{}\"/\"{}\"", device.s("name"), device.s("email"));
    let build = || {
        let content = std::fs::read(&path).with_context(|| format!("Failed to read \"{path}\""))?;
        let kind = ContentType::parse(util::mime_type(&path)).unwrap_or(ContentType::parse("application/octet-stream")?);
        let page = SinglePart::builder().header(ContentType::TEXT_HTML).body("<div dir=\"auto\"></div>".to_string());
        Ok(message(device.s("email"), "Here is your Ebook!")?.multipart(MultiPart::mixed().singlepart(page).singlepart(Attachment::new(file_name).body(content, kind)))?)
    };
    send(build, "Failed to send ebook to device").await
}
