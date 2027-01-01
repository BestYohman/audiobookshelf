//! Work that takes a while, as it is shown in the corner of the web page.
use crate::db::now;
use crate::json::J;
use crate::socket;
use crate::users::User;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::LazyLock;

static TASKS: LazyLock<Mutex<Vec<Task>>> = LazyLock::new(Default::default);

#[derive(Clone)]
pub struct Task {
    data: Value,
    /// Only people who may see this item
    item_id: Option<String>,
}

/// Text with the key of its translation
pub fn text(text: impl Into<String>, key: &str, subs: &[&str]) -> Value {
    let subs = if subs.is_empty() { Value::Null } else { json!(subs) };
    json!({ "text": text.into(), "key": key, "subs": subs })
}

fn may_see(user: &User, task: &Task) -> bool {
    if user.is_admin() {
        return true;
    }
    if ["embed-metadata", "encode-m4b"].contains(&task.data.s("action")) {
        return false;
    }
    if let Some(id) = &task.item_id {
        return crate::library::light_items_by_id(&[id.clone()]).ok().and_then(|i| i.into_iter().next()).is_some_and(|i| user.can_see_item(&i));
    }
    task.data["data"].opt("libraryId").is_some_and(|id| user.can_see_library(id))
}

pub fn list(user: &User) -> Vec<Value> {
    let tasks = TASKS.lock().clone();
    tasks.into_iter().filter(|t| may_see(user, t)).map(|t| t.data).collect()
}

fn emit(event: &str, task: &Task) {
    socket::emit_if(event, task.data.clone(), |user| may_see(user, task));
}

impl Task {
    fn new(action: &str, title: Value, description: Value, show_success: bool, data: Value, item_id: Option<&str>) -> Task {
        let data = json!({
            "id": uuid::Uuid::new_v4().to_string(), "action": action, "data": data, "title": title["text"], "titleKey": title["key"], "titleSubs": title["subs"],
            "description": description.g("text"), "descriptionKey": description.g("key"), "descriptionSubs": description.g("subs"), "error": null, "errorKey": null, "errorSubs": null,
            "showSuccess": show_success, "isFailed": false, "isFinished": false, "startedAt": now(), "finishedAt": null
        });
        Task { data, item_id: item_id.map(str::to_string) }
    }

    pub fn start(action: &str, title: Value, description: Value, show_success: bool, data: Value, item_id: Option<&str>) -> Task {
        let task = Task::new(action, title, description, show_success, data, item_id);
        TASKS.lock().push(task.clone());
        emit("task_started", &task);
        task
    }

    pub fn id(&self) -> &str {
        self.data.s("id")
    }
    pub fn started_at(&self) -> i64 {
        self.data.i("startedAt")
    }
    pub fn set(&mut self, key: &str, value: Value) {
        self.data["data"][key] = value;
    }
    pub fn get(&self, key: &str) -> Value {
        self.data["data"].g(key).clone()
    }

    fn end(mut self) {
        self.data["isFinished"] = true.into();
        self.data["finishedAt"] = now().into();
        TASKS.lock().retain(|t| t.id() != self.id());
        emit("task_finished", &self);
    }

    /// Done. Without a text the description disappears.
    pub fn finish(mut self, description: Option<Value>) {
        let description = description.unwrap_or_default();
        for (key, from) in [("description", "text"), ("descriptionKey", "key"), ("descriptionSubs", "subs")] {
            self.data[key] = description.g(from).clone();
        }
        self.end();
    }

    /// Done, and the description stays
    pub fn finish_as_is(self) {
        self.end();
    }

    pub fn fail(mut self, error: Value) {
        for (key, from) in [("error", "text"), ("errorKey", "key"), ("errorSubs", "subs")] {
            self.data[key] = error.g(from).clone();
        }
        self.data["isFailed"] = true.into();
        self.end();
    }
}

/// A message about something that failed before it began
pub fn failed(action: &str, title: Value, description: Value, error: Value) {
    let mut task = Task::new(action, title, description, false, json!({}), None);
    task.data["error"] = error["text"].clone();
    task.data["errorKey"] = error["key"].clone();
    task.data["errorSubs"] = error["subs"].clone();
    task.data["isFailed"] = true.into();
    task.data["isFinished"] = true.into();
    task.data["finishedAt"] = now().into();
    emit("task_started", &task);
}

pub fn general_failure() -> Value {
    text("Failed", "MessageTaskFailed", &[])
}
