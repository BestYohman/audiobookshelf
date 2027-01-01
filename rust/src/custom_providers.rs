//! Sources of book details that an admin has added.
use crate::db::db;
use crate::http::{code, json, ok, text, Req, Res};
use crate::json::{obj, Obj, J};
use crate::{p, socket};
use anyhow::Result;
use serde_json::{json, Value};

/// `slug`: "custom-<id>"
pub fn find(slug: &str) -> Result<Option<Obj>> {
    match slug.strip_prefix("custom-") {
        Some(id) => db().get("customMetadataProviders", id),
        None => Ok(None),
    }
}

pub fn exists(slug: &str) -> Result<bool> {
    Ok(find(slug)?.is_some())
}

pub fn all() -> Result<Vec<Obj>> {
    db().all("SELECT * FROM customMetadataProviders", p![])
}

fn short(provider: &Obj) -> Value {
    json!({ "id": provider["id"], "name": provider.g("name"), "mediaType": provider.g("mediaType"), "slug": format!("custom-{}", provider.s("id")) })
}

fn full(provider: &Obj) -> Value {
    let mut out = Value::Object(provider.clone());
    for date in ["createdAt", "updatedAt"] {
        out[date] = crate::db::iso(provider.g(date));
    }
    out
}

pub async fn list(req: Req) -> Res {
    req.need_admin()?;
    json(json!({ "providers": all()?.iter().map(full).collect::<Vec<_>>() }))
}

pub async fn create(req: Req) -> Res {
    req.need_admin()?;
    let (Some(name), Some(url), Some(media_type)) = (req.body.opt("name"), req.body.opt("url"), req.body.opt("mediaType")) else { return text(400, "Invalid request body") };
    if url::Url::parse(url).is_err() {
        return text(400, "Invalid url");
    }
    let row = json!({ "name": name, "mediaType": media_type, "url": url, "authHeaderValue": req.body.opt("authHeaderValue") });
    let provider = db().insert("customMetadataProviders", obj(row))?;
    socket::emit("custom_metadata_provider_added", short(&provider));
    json(json!({ "provider": full(&provider) }))
}

pub async fn delete(req: Req) -> Res {
    req.need_admin()?;
    let Some(provider) = db().get("customMetadataProviders", req.p("id"))? else { return code(404) };
    let other = if provider.s("mediaType") == "book" { "google" } else { "itunes" };
    db().delete("customMetadataProviders", provider.s("id"))?;
    db().exec("UPDATE libraries SET provider = ? WHERE provider = ?", p![other, format!("custom-{}", provider.s("id"))])?;
    socket::emit("custom_metadata_provider_removed", short(&provider));
    ok()
}
