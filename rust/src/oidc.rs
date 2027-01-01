// STUB
use crate::http::Req;
use crate::users::User;
use serde_json::Value;
use std::sync::Arc;
pub struct Start { pub url: String, pub is_mobile: bool, pub session: String }
pub struct Failed { pub log: String, pub is_mobile: bool, pub status: u16, pub message: &'static str }
pub async fn start(_req: &Req) -> Result<Start, (u16, String)> { Err((500, "todo".into())) }
pub fn is_own_address(_url: &str, _req: &Req) -> bool { false }
pub async fn finish(_req: &Req) -> Result<(Arc<User>, String), Failed> { Err(Failed { log: String::new(), is_mobile: false, status: 500, message: "todo" }) }
pub fn end_session_url(_req: &Req, _token: Option<&str>, _method: &str) -> Option<String> { None }
pub async fn issuer_config(_issuer: &str) -> Result<Value, (u16, String)> { Err((500, "todo".into())) }
