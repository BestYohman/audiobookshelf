// STUB
use crate::json::Obj;
use serde_json::Value;
pub async fn find_covers(_p: &str, _t: &str, _a: &str) -> Vec<String> { vec![] }
pub async fn search_covers_live(_o: Value, _send: impl Fn(&str, Value)) {}
pub fn cancel_cover_search(_id: &str) -> bool { false }
pub async fn match_library(_l: Obj) {}
pub async fn quick_match(_i: &Obj, _o: &Obj) -> anyhow::Result<Value> { Ok(Value::Null) }
pub async fn author_by_asin(_a: &str, _r: &str) -> Option<Value> { None }
pub async fn author_by_name(_a: &str, _r: &str) -> Option<Value> { None }
