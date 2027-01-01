// STUB
use crate::json::Obj;
use serde_json::Value;
pub fn minified_of(_e: &str) -> anyhow::Result<Option<Value>> { Ok(None) }
pub fn of_entity(_e: &str) -> anyhow::Result<Option<Obj>> { Ok(None) }
pub fn feed_json(_f: &Obj, _e: &[Obj]) -> Value { Value::Null }
pub fn close_of(_e: &str) -> anyhow::Result<()> { Ok(()) }
