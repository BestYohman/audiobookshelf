// STUB
use crate::json::Obj;
use serde_json::Value;
pub fn queue_details(_l: &str) -> Value { Value::Null }
pub fn opml(_rows: &[Obj]) -> String { String::new() }
pub fn downloads_of(_i: &str) -> (Vec<Value>, Option<Value>) { (vec![], None) }
pub fn remove_episode_row(_e: &str) -> anyhow::Result<()> { Ok(()) }
pub async fn check_all(_schedule: &str) {}
