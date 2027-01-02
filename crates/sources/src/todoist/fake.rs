use super::writes::{DEDUP_WINDOW_MS, WriteField};
use super::{TestOptions, TodoistAdapter};
use crate::AdapterRegistry;
use crate::fixture_adapter::mock_server::{MockFixtureServer, MockRequest, MockResponse};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

pub const START_MS: i64 = 1_774_692_000_000;

#[derive(Debug, Clone, PartialEq)]
pub struct RecordedWrite {
    pub user: String,
    pub raw_body: String,
    pub command_type: String,
    pub uuid: String,
    pub args: Value,
}

#[derive(Debug, Clone)]
enum WriteAction {
    StatusOverride(Value),
    OmitSyncStatus,
    OmitTempIdMapping,
    BlankTempIdMapping,
    LoseReply {
        apply_before_drop: bool,
        hide_from_next_pull: bool,
    },
}

#[derive(Debug, Clone)]
enum DeferredOp {
    Upsert(Value),
    Delete(String),
}

#[derive(Default, Clone)]
struct UserStore {
    full: Value,
    current_token: String,
    changes: BTreeMap<String, Value>,
    known: Vec<String>,
    write_deltas: Vec<(String, Value)>,
    deferred_ops: Vec<DeferredOp>,
}

struct Account {
    token: String,
    user: String,
    inbox_project_id: Option<String>,
    clock: Arc<AtomicI64>,
    default_store: UserStore,
    per_user: BTreeMap<String, UserStore>,
    completed: Vec<Value>,
    failures: Vec<MockResponse>,
    write_actions: Vec<WriteAction>,
    asked: Vec<String>,
    recorded_writes: Vec<RecordedWrite>,
    applied_uuids: BTreeMap<(String, String), i64>,
    temp_id_mappings: BTreeMap<(String, String), (String, String)>,
    apply_counts: BTreeMap<(String, String), usize>,
    delete_counts: BTreeMap<(String, String), usize>,
    write_seq: u64,
    add_seq: u64,
    refuses_lookups: bool,
    other: Option<(String, String)>,
}

pub struct FakeTodoist {
    account: Arc<Mutex<Account>>,
    server: Option<MockFixtureServer>,
    url: String,
    clock: Arc<AtomicI64>,
}

pub fn item(id: &str, project: &str, content: &str) -> Value {
    json!({
        "id": id, "project_id": project, "content": content, "description": "", "priority": 1,
        "labels": [], "due": null, "deadline": null, "duration": null, "parent_id": null,
        "section_id": null, "responsible_uid": null, "checked": false, "is_deleted": false,
        "added_at": "2026-03-01T08:00:00.000000Z", "updated_at": "2026-03-27T08:00:00.000000Z",
        "completed_at": null,
    })
}

pub fn with(mut value: Value, changes: Value) -> Value {
    if let (Some(target), Some(changes)) = (value.as_object_mut(), changes.as_object()) {
        target.extend(changes.clone());
    }
    value
}

pub fn project(id: &str, name: &str) -> Value {
    json!({"id": id, "name": name, "is_deleted": false, "is_archived": false})
}

pub fn water_plants(due_utc: &str) -> Value {
    with(
        item("t-03", "p-B", "Water plants"),
        json!({"due": {
            "date": due_utc, "timezone": "Europe/Berlin", "string": "every day at 08:00",
            "lang": "en", "is_recurring": true,
        }}),
    )
}

fn parent(project: &str) -> Value {
    item("t-01", project, "Plan the week")
}

fn child(project: &str) -> Value {
    with(
        item("t-02", project, "Write the list"),
        json!({"parent_id": "t-01"}),
    )
}

fn page(user: &str, full: bool, next: &str, rest: Value) -> Value {
    let base = json!({"sync_token": next, "full_sync": full});
    let base = if full {
        with(
            base,
            json!({"user": {"id": user}, "full_sync_date_utc": "2026-03-28T10:00:00Z"}),
        )
    } else {
        base
    };
    with(base, rest)
}

fn decode(raw: &str) -> String {
    let mut bytes = Vec::with_capacity(raw.len());
    let mut rest = raw.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        let hex = (first == b'%')
            .then(|| tail.get(..2))
            .flatten()
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        match hex {
            Some(byte) => {
                bytes.push(byte);
                rest = &tail[2..];
            }
            None => {
                bytes.push(if first == b'+' { b' ' } else { first });
                rest = tail;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn parameter(form: &str, name: &str) -> Option<String> {
    form.split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| decode(value))
}

fn format_timestamp(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .to_string()
}

impl UserStore {
    fn reveal_deferred(&mut self, write_seq: &mut u64) {
        let ops = std::mem::take(&mut self.deferred_ops);
        for op in ops {
            match op {
                DeferredOp::Upsert(item) => {
                    let id = item.get("id").and_then(Value::as_str);
                    if id.is_some_and(|id| self.find_item(id).is_some()) {
                        self.apply_updated_item(item, write_seq);
                    } else {
                        self.apply_added_item(item, write_seq);
                    }
                }
                DeferredOp::Delete(id) => {
                    self.apply_deleted_item(&id, write_seq);
                }
            }
        }
    }

    fn bump_token(&mut self, write_seq: &mut u64) -> String {
        let prev = self.current_token.clone();
        *write_seq += 1;
        let next = format!("w{}", *write_seq);
        if let Some(obj) = self.full.as_object_mut() {
            obj.insert("sync_token".into(), Value::String(next.clone()));
        }
        self.known.push(next.clone());
        self.current_token = next;
        prev
    }

    fn apply_added_item(&mut self, new_item: Value, write_seq: &mut u64) {
        if let Some(obj) = self.full.as_object_mut() {
            let items = obj
                .entry("items".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = items.as_array_mut() {
                arr.push(new_item.clone());
            }
        }
        let prev = self.bump_token(write_seq);
        if !prev.is_empty() {
            self.write_deltas.push((prev, new_item));
        }
    }

    fn apply_updated_item(&mut self, updated_item: Value, write_seq: &mut u64) {
        let Some(id) = updated_item.get("id").and_then(Value::as_str) else {
            return;
        };
        if let Some(items) = self.full.get_mut("items").and_then(Value::as_array_mut)
            && let Some(existing) = items
                .iter_mut()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
        {
            *existing = updated_item.clone();
        }
        let prev = self.bump_token(write_seq);
        if !prev.is_empty() {
            self.write_deltas.push((prev, updated_item));
        }
    }

    fn apply_deleted_item(&mut self, item_id: &str, write_seq: &mut u64) -> bool {
        let removed = self
            .full
            .get_mut("items")
            .and_then(Value::as_array_mut)
            .is_some_and(|items| {
                let before = items.len();
                items.retain(|entry| entry.get("id").and_then(Value::as_str) != Some(item_id));
                items.len() != before
            });
        if removed {
            let prev = self.bump_token(write_seq);
            if !prev.is_empty() {
                self.write_deltas
                    .push((prev, json!({"id": item_id, "is_deleted": true})));
            }
        }
        removed
    }

    fn find_project(&self, project_id: &str) -> Option<&Value> {
        self.full
            .get("projects")
            .and_then(Value::as_array)
            .and_then(|projects| {
                projects
                    .iter()
                    .find(|entry| entry.get("id").and_then(Value::as_str) == Some(project_id))
            })
    }

    fn descendant_ids(&self, root_id: &str) -> Vec<String> {
        let Some(items) = self.full.get("items").and_then(Value::as_array) else {
            return vec![root_id.to_string()];
        };
        let mut ids = vec![root_id.to_string()];
        let mut cursor = 0;
        while cursor < ids.len() {
            let parent = ids[cursor].clone();
            cursor += 1;
            for item in items {
                if item.get("parent_id").and_then(Value::as_str) == Some(parent.as_str())
                    && let Some(id) = item.get("id").and_then(Value::as_str)
                    && !ids.iter().any(|seen| seen == id)
                {
                    ids.push(id.to_string());
                }
            }
        }
        ids
    }

    fn write_delta_since(&self, user: &str, checkpoint: &str) -> Option<Value> {
        let start = self
            .write_deltas
            .iter()
            .position(|(from, _)| from == checkpoint)?;
        let mut by_id: BTreeMap<String, Value> = BTreeMap::new();
        for (_, item) in &self.write_deltas[start..] {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                by_id.insert(id.to_string(), item.clone());
            }
        }
        let items: Vec<Value> = by_id.into_values().collect();
        Some(page(
            user,
            false,
            &self.current_token,
            json!({"items": items}),
        ))
    }

    fn find_item(&self, item_id: &str) -> Option<&Value> {
        self.full
            .get("items")
            .and_then(Value::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .find(|entry| entry.get("id").and_then(Value::as_str) == Some(item_id))
            })
    }
}

impl Account {
    fn store_for(&self, user: &str) -> &UserStore {
        self.per_user.get(user).unwrap_or(&self.default_store)
    }

    fn store_for_mut(&mut self, user: &str) -> &mut UserStore {
        if self.per_user.contains_key(user) {
            self.per_user.get_mut(user).unwrap()
        } else {
            &mut self.default_store
        }
    }

    fn answer(&mut self, request: &MockRequest) -> MockResponse {
        let (path, query) = request
            .path
            .split_once('?')
            .unwrap_or((request.path.as_str(), ""));
        let checkpoint = parameter(&request.body, "sync_token");
        let commands = parameter(&request.body, "commands");
        self.asked.push(match (&checkpoint, &commands) {
            (_, Some(_)) => "sync commands".to_string(),
            (Some(checkpoint), None) => format!("sync {checkpoint}"),
            (None, None) => format!("{} {path}", request.method),
        });
        let Some(user) = self.user_of(request.token.as_deref()) else {
            return MockResponse::status(401, r#"{"error":"Unauthorized","http_code":401}"#);
        };
        if !self.failures.is_empty() {
            return self.failures.remove(0);
        }
        match (request.method.as_str(), path, checkpoint, commands) {
            ("GET", "/api/v1/user", _, _) => match &self.inbox_project_id {
                Some(inbox) => MockResponse::json(&json!({"id": user, "inbox_project_id": inbox})),
                None => MockResponse::json(&json!({"id": user})),
            },
            ("POST", "/api/v1/sync", _, Some(commands_json)) => {
                self.handle_commands(&user, &request.body, &commands_json)
            }
            ("POST", "/api/v1/sync", Some(checkpoint), None) => self.sync(&user, &checkpoint),
            ("GET", "/api/v1/tasks/completed/by_completion_date", _, _) if self.refuses_lookups => {
                MockResponse::status(403, r#"{"error":"Forbidden","http_code":403}"#)
            }
            ("GET", "/api/v1/tasks/completed/by_completion_date", _, _) => {
                self.completed_page(query)
            }
            _ => MockResponse::status(404, r#"{"error":"Not found","http_code":404}"#),
        }
    }

    fn user_of(&self, token: Option<&str>) -> Option<String> {
        if token? == self.token {
            return Some(self.user.clone());
        }
        self.other
            .as_ref()
            .filter(|(other, _)| Some(other.as_str()) == token)
            .map(|(_, user)| user.clone())
    }

    fn sync(&self, user: &str, checkpoint: &str) -> MockResponse {
        let store = self.store_for(user);
        if checkpoint == "*" {
            let full = with(store.full.clone(), json!({"user": {"id": user}}));
            return MockResponse::json(&full);
        }
        if let Some(changes) = store.write_delta_since(user, checkpoint) {
            return MockResponse::json(&changes);
        }
        if let Some(changes) = store.changes.get(checkpoint) {
            return MockResponse::json(changes);
        }
        if store.known.iter().any(|known| known == checkpoint) {
            return MockResponse::json(&page(user, false, checkpoint, json!({})));
        }
        let body = r#"{"error":"Invalid sync token","error_tag":"INVALID_ARGUMENT_VALUE","http_code":400}"#;
        MockResponse::status(400, body)
    }

    fn handle_commands(&mut self, user: &str, raw_body: &str, commands_json: &str) -> MockResponse {
        let Ok(Value::Array(commands)) = serde_json::from_str::<Value>(commands_json) else {
            return MockResponse::status(
                400,
                r#"{"error":"Invalid commands JSON","error_tag":"INVALID_ARGUMENT_VALUE","http_code":400}"#,
            );
        };
        let action = if self.write_actions.is_empty() {
            None
        } else {
            Some(self.write_actions.remove(0))
        };
        let now_ms = self.clock.load(Ordering::SeqCst);
        let mut sync_status = serde_json::Map::new();
        let mut temp_id_mapping = serde_json::Map::new();

        for cmd in &commands {
            let cmd_type = cmd
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let uuid = cmd
                .get("uuid")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let temp_id = cmd
                .get("temp_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let args = cmd.get("args").cloned().unwrap_or(Value::Null);
            self.recorded_writes.push(RecordedWrite {
                user: user.to_string(),
                raw_body: raw_body.to_string(),
                command_type: cmd_type.clone(),
                uuid: uuid.clone(),
                args: args.clone(),
            });

            if let Some(WriteAction::StatusOverride(status)) = &action {
                sync_status.insert(uuid, status.clone());
                continue;
            }
            if matches!(action, Some(WriteAction::OmitSyncStatus)) {
                continue;
            }
            if matches!(
                action,
                Some(WriteAction::LoseReply {
                    apply_before_drop: false,
                    ..
                })
            ) {
                continue;
            }

            let dedup_key = (user.to_string(), uuid.clone());
            let already_succeeded = self
                .applied_uuids
                .get(&dedup_key)
                .is_some_and(|applied_at| now_ms.saturating_sub(*applied_at) < DEDUP_WINDOW_MS);
            if already_succeeded {
                let mut seq = self.write_seq;
                self.store_for_mut(user).reveal_deferred(&mut seq);
                self.write_seq = seq;
                if let Some((saved_temp, real_id)) = self.temp_id_mappings.get(&dedup_key) {
                    temp_id_mapping.insert(saved_temp.clone(), Value::String(real_id.clone()));
                }
                sync_status.insert(uuid, Value::String("ok".into()));
                continue;
            }

            let hide_from_next_pull = matches!(
                action,
                Some(WriteAction::LoseReply {
                    apply_before_drop: true,
                    hide_from_next_pull: true
                })
            );

            if cmd_type == "item_add" {
                let Some(temp_id) = temp_id.filter(|id| !id.trim().is_empty()) else {
                    sync_status
                        .insert(uuid, cmd_err("INVALID_TEMP_ID", 15, "Invalid temporary id"));
                    continue;
                };
                let Some(content) = args.get("content").and_then(Value::as_str) else {
                    sync_status.insert(
                        uuid,
                        cmd_err("INVALID_ARGUMENT_VALUE", 21, "Missing content"),
                    );
                    continue;
                };
                let project_id = args
                    .get("project_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| self.inbox_project_id.clone())
                    .or_else(|| {
                        self.store_for(user)
                            .full
                            .get("projects")
                            .and_then(Value::as_array)
                            .and_then(|projects| projects.first())
                            .and_then(|p| p.get("id"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    });
                let Some(project_id) = project_id else {
                    sync_status.insert(
                        uuid,
                        cmd_err("INVALID_ARGUMENT_VALUE", 21, "Missing project_id"),
                    );
                    continue;
                };
                let valid_project =
                    self.store_for(user)
                        .find_project(&project_id)
                        .is_some_and(|proj| {
                            !proj
                                .get("is_deleted")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                        });
                if !valid_project {
                    sync_status.insert(uuid, cmd_err("PROJECT_NOT_FOUND", 22, "Project not found"));
                    continue;
                }
                self.add_seq += 1;
                let real_id = format!("synth-{}", self.add_seq);
                let ts = format_timestamp(now_ms);
                let due = args.get("due").cloned().map(|mut due_val| {
                    if let Some(obj) = due_val.as_object_mut() {
                        obj.entry("timezone".to_string()).or_insert(Value::Null);
                        obj.entry("is_recurring".to_string())
                            .or_insert(Value::Bool(false));
                        obj.entry("lang".to_string())
                            .or_insert(Value::String("en".into()));
                    }
                    due_val
                });
                let new_item = json!({
                    "id": real_id,
                    "project_id": project_id,
                    "content": content,
                    "description": args.get("description").and_then(Value::as_str).unwrap_or(""),
                    "priority": args.get("priority").and_then(Value::as_u64).unwrap_or(1),
                    "labels": args.get("labels").cloned().unwrap_or_else(|| json!([])),
                    "due": due.unwrap_or(Value::Null),
                    "deadline": args.get("deadline").cloned().unwrap_or(Value::Null),
                    "duration": args.get("duration").cloned().unwrap_or(Value::Null),
                    "parent_id": args.get("parent_id").cloned().unwrap_or(Value::Null),
                    "section_id": args.get("section_id").cloned().unwrap_or(Value::Null),
                    "responsible_uid": args.get("responsible_uid").cloned().unwrap_or(Value::Null),
                    "checked": false,
                    "is_deleted": false,
                    "added_at": ts,
                    "updated_at": ts,
                    "completed_at": null,
                });
                if hide_from_next_pull {
                    self.store_for_mut(user)
                        .deferred_ops
                        .push(DeferredOp::Upsert(new_item));
                } else {
                    let mut seq = self.write_seq;
                    self.store_for_mut(user)
                        .apply_added_item(new_item, &mut seq);
                    self.write_seq = seq;
                }
                self.applied_uuids.insert(dedup_key.clone(), now_ms);
                self.temp_id_mappings
                    .insert(dedup_key, (temp_id.clone(), real_id.clone()));
                *self
                    .apply_counts
                    .entry((user.to_string(), real_id.clone()))
                    .or_insert(0) += 1;
                match &action {
                    Some(WriteAction::OmitTempIdMapping) => {}
                    Some(WriteAction::BlankTempIdMapping) => {
                        temp_id_mapping.insert(temp_id, Value::String(String::new()));
                    }
                    _ => {
                        temp_id_mapping.insert(temp_id, Value::String(real_id));
                    }
                }
                sync_status.insert(uuid, Value::String("ok".into()));
                continue;
            }
            if cmd_type == "item_delete" {
                let Some(item_id) = args.get("id").and_then(Value::as_str) else {
                    sync_status.insert(
                        uuid,
                        cmd_err("INVALID_ARGUMENT_VALUE", 21, "Missing item id"),
                    );
                    continue;
                };
                if self.store_for(user).find_item(item_id).is_none() {
                    sync_status.insert(uuid, cmd_err("ITEM_NOT_FOUND", 22, "Item not found"));
                    continue;
                }
                let doomed = self.store_for(user).descendant_ids(item_id);
                if hide_from_next_pull {
                    let store = self.store_for_mut(user);
                    for id in &doomed {
                        store.deferred_ops.push(DeferredOp::Delete(id.clone()));
                    }
                } else {
                    let mut seq = self.write_seq;
                    let store = self.store_for_mut(user);
                    for id in &doomed {
                        store.apply_deleted_item(id, &mut seq);
                    }
                    self.write_seq = seq;
                }
                self.applied_uuids.insert(dedup_key, now_ms);
                for id in doomed {
                    *self
                        .delete_counts
                        .entry((user.to_string(), id))
                        .or_insert(0) += 1;
                }
                sync_status.insert(uuid, Value::String("ok".into()));
                continue;
            }

            if cmd_type != "item_update" {
                sync_status.insert(
                    uuid,
                    json!({
                        "error_tag": "INVALID_COMMAND",
                        "error_code": 20,
                        "error": format!("Unsupported command `{cmd_type}`"),
                        "http_code": 400
                    }),
                );
                continue;
            }

            let Some(item_id) = args.get("id").and_then(Value::as_str) else {
                sync_status.insert(
                    uuid,
                    json!({
                        "error_tag": "INVALID_ARGUMENT_VALUE",
                        "error_code": 21,
                        "error": "Missing item id",
                        "http_code": 400
                    }),
                );
                continue;
            };
            let new_content = match args.get("content") {
                None => None,
                Some(Value::String(value)) => Some(value.as_str()),
                Some(_) => {
                    sync_status.insert(
                        uuid,
                        json!({
                            "error_tag": "INVALID_ARGUMENT_VALUE",
                            "error_code": 21,
                            "error": "Invalid content",
                            "http_code": 400
                        }),
                    );
                    continue;
                }
            };
            let new_description = match args.get("description") {
                None => None,
                Some(Value::String(value)) => Some(value.as_str()),
                Some(_) => {
                    sync_status.insert(
                        uuid,
                        json!({
                            "error_tag": "INVALID_ARGUMENT_VALUE",
                            "error_code": 21,
                            "error": "Invalid description",
                            "http_code": 400
                        }),
                    );
                    continue;
                }
            };
            let new_priority = match args.get("priority") {
                None => None,
                Some(value) if value.as_u64().is_some_and(|n| (1..=4).contains(&n)) => Some(value),
                Some(_) => {
                    sync_status.insert(
                        uuid,
                        json!({
                            "error_tag": "INVALID_ARGUMENT_VALUE",
                            "error_code": 21,
                            "error": "Invalid priority",
                            "http_code": 400
                        }),
                    );
                    continue;
                }
            };
            let new_labels = match args.get("labels") {
                None => None,
                Some(value) if serde_json::from_value::<Vec<String>>(value.clone()).is_ok() => {
                    Some(value)
                }
                Some(_) => {
                    sync_status.insert(
                        uuid,
                        json!({
                            "error_tag": "INVALID_ARGUMENT_VALUE",
                            "error_code": 21,
                            "error": "Invalid labels",
                            "http_code": 400
                        }),
                    );
                    continue;
                }
            };
            if new_content.is_none()
                && new_description.is_none()
                && new_priority.is_none()
                && new_labels.is_none()
            {
                sync_status.insert(
                    uuid,
                    json!({
                        "error_tag": "INVALID_ARGUMENT_VALUE",
                        "error_code": 21,
                        "error": "Missing content, description, priority or labels",
                        "http_code": 400
                    }),
                );
                continue;
            }

            let Some(mut updated_item) = self.store_for(user).find_item(item_id).cloned() else {
                sync_status.insert(
                    uuid,
                    json!({
                        "error_tag": "ITEM_NOT_FOUND",
                        "error_code": 22,
                        "error": "Item not found",
                        "http_code": 400
                    }),
                );
                continue;
            };
            if let Some(obj) = updated_item.as_object_mut() {
                if let Some(content) = new_content {
                    obj.insert("content".into(), Value::String(content.to_string()));
                }
                if let Some(description) = new_description {
                    obj.insert("description".into(), Value::String(description.to_string()));
                }
                if let Some(priority) = new_priority {
                    obj.insert("priority".into(), priority.clone());
                }
                if let Some(labels) = new_labels {
                    obj.insert("labels".into(), labels.clone());
                }
                obj.insert("updated_at".into(), Value::String(format_timestamp(now_ms)));
            }

            if hide_from_next_pull {
                self.store_for_mut(user)
                    .deferred_ops
                    .push(DeferredOp::Upsert(updated_item));
            } else {
                let mut seq = self.write_seq;
                self.store_for_mut(user)
                    .apply_updated_item(updated_item, &mut seq);
                self.write_seq = seq;
            }
            self.applied_uuids.insert(dedup_key, now_ms);
            *self
                .apply_counts
                .entry((user.to_string(), item_id.to_string()))
                .or_insert(0) += 1;
            sync_status.insert(uuid, Value::String("ok".into()));
        }

        if matches!(action, Some(WriteAction::LoseReply { .. })) {
            return MockResponse::status(
                503,
                r#"{"error":"Service temporarily unavailable","http_code":503}"#,
            );
        }

        let current_token = self.store_for(user).current_token.clone();
        let mut response = json!({
            "sync_token": current_token,
            "full_sync": false,
            "sync_status": sync_status,
        });
        if !temp_id_mapping.is_empty()
            && let Some(obj) = response.as_object_mut()
        {
            obj.insert("temp_id_mapping".into(), Value::Object(temp_id_mapping));
        }
        MockResponse::json(&response)
    }

    fn completed_page(&self, query: &str) -> MockResponse {
        let since = parameter(query, "since").unwrap_or_default();
        let until = parameter(query, "until").unwrap_or_default();
        let items: Vec<_> = self
            .completed
            .iter()
            .filter(|item| {
                let at = item["completed_at"].as_str().unwrap_or_default();
                at >= since.as_str() && at <= until.as_str()
            })
            .collect();
        MockResponse::json(&json!({"items": items, "next_cursor": null}))
    }
}

fn cmd_err(error_tag: &str, error_code: i64, error: &str) -> Value {
    json!({
        "error_tag": error_tag,
        "error_code": error_code,
        "error": error,
        "http_code": 400
    })
}

fn serve(address: &str, account: &Arc<Mutex<Account>>) -> MockFixtureServer {
    let account = Arc::clone(account);
    MockFixtureServer::start_at(address, move |request| {
        account.lock().unwrap().answer(request)
    })
}

impl FakeTodoist {
    pub fn start(token: &str, user: &str) -> Self {
        let clock = Arc::new(AtomicI64::new(START_MS));
        let account = Arc::new(Mutex::new(Account {
            token: token.to_string(),
            user: user.to_string(),
            inbox_project_id: None,
            clock: Arc::clone(&clock),
            default_store: UserStore::default(),
            per_user: BTreeMap::new(),
            completed: Vec::new(),
            failures: Vec::new(),
            write_actions: Vec::new(),
            asked: Vec::new(),
            recorded_writes: Vec::new(),
            applied_uuids: BTreeMap::new(),
            temp_id_mappings: BTreeMap::new(),
            apply_counts: BTreeMap::new(),
            delete_counts: BTreeMap::new(),
            write_seq: 0,
            add_seq: 0,
            refuses_lookups: false,
            other: None,
        }));
        let server = serve("127.0.0.1:0", &account);
        Self {
            account,
            url: server.url.clone(),
            server: Some(server),
            clock,
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn go_offline(&mut self) {
        self.server = None;
    }

    pub fn go_online(&mut self) {
        let address = self.url.trim_start_matches("http://");
        self.server = Some(serve(address, &self.account));
    }

    pub fn adapters(&self) -> AdapterRegistry {
        self.adapters_with(0, None)
    }

    pub fn adapters_with(
        &self,
        fresh_ms: i64,
        before_commit: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> AdapterRegistry {
        let clock = Arc::clone(&self.clock);
        let mut adapters = AdapterRegistry::default();
        adapters.register(Arc::new(TodoistAdapter::for_test(TestOptions {
            url: self.url().to_string(),
            fresh_ms,
            now: Arc::new(move || clock.load(Ordering::SeqCst)),
            before_commit,
            allow_title_write: false,
            before_write_send: None,
        })));
        adapters
    }

    pub fn adapters_writable(&self) -> AdapterRegistry {
        self.adapters_writable_with(0, None)
    }

    pub fn adapters_writable_with(
        &self,
        fresh_ms: i64,
        before_write_send: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> AdapterRegistry {
        self.adapters_with_writes(fresh_ms, true, false, before_write_send)
    }

    pub fn adapters_description_writable(&self) -> AdapterRegistry {
        self.adapters_with_writes(0, false, true, None)
    }

    pub fn adapters_description_writable_with(
        &self,
        fresh_ms: i64,
        before_write_send: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> AdapterRegistry {
        self.adapters_with_writes(fresh_ms, false, true, before_write_send)
    }

    pub fn adapters_title_and_description_writable(&self) -> AdapterRegistry {
        self.adapters_with_writes(0, true, true, None)
    }

    pub fn adapters_with_writes(
        &self,
        fresh_ms: i64,
        allow_title_write: bool,
        allow_description_write: bool,
        before_write_send: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> AdapterRegistry {
        let title = allow_title_write.then_some(WriteField::Title);
        let description = allow_description_write.then_some(WriteField::Description);
        let fields: Vec<_> = title.into_iter().chain(description).collect();
        self.adapters_with_fields(fresh_ms, &fields, before_write_send)
    }

    pub fn adapters_with_fields(
        &self,
        fresh_ms: i64,
        fields: &[WriteField],
        before_write_send: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> AdapterRegistry {
        let clock = Arc::clone(&self.clock);
        let mut adapters = AdapterRegistry::default();
        adapters.register(Arc::new(TodoistAdapter::for_test_with_fields(
            TestOptions {
                url: self.url().to_string(),
                fresh_ms,
                now: Arc::new(move || clock.load(Ordering::SeqCst)),
                before_commit: None,
                allow_title_write: false,
                before_write_send,
            },
            fields.iter().copied(),
        )));
        adapters
    }

    pub fn advance_clock(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    pub fn set_clock(&self, ms: i64) {
        self.clock.store(ms, Ordering::SeqCst);
    }

    pub fn set_full(&self, next: &str, content: Value) {
        let mut account = self.account.lock().unwrap();
        let user = account.user.clone();
        account.default_store.full = page(&user, true, next, content);
        account.default_store.current_token = next.to_string();
        account.default_store.known.push(next.to_string());
    }

    pub fn set_user_full(&self, user: &str, next: &str, content: Value) {
        let mut account = self.account.lock().unwrap();
        let store = account.per_user.entry(user.to_string()).or_default();
        store.full = page(user, true, next, content);
        store.current_token = next.to_string();
        store.known.push(next.to_string());
    }

    pub fn set_changes(&self, from: &str, next: &str, content: Value) {
        let mut account = self.account.lock().unwrap();
        let user = account.user.clone();
        let changes = page(&user, false, next, content);
        account
            .default_store
            .changes
            .insert(from.to_string(), changes);
        account.default_store.current_token = next.to_string();
        account.default_store.known.push(next.to_string());
    }

    pub fn set_item_content(&self, user: &str, item_id: &str, new_content: &str) {
        self.set_item_field(
            user,
            item_id,
            "content",
            Value::String(new_content.to_string()),
        );
    }

    pub fn set_item_description(&self, user: &str, item_id: &str, new_description: &str) {
        self.set_item_field(
            user,
            item_id,
            "description",
            Value::String(new_description.to_string()),
        );
    }

    pub fn set_item_priority(&self, user: &str, item_id: &str, priority: u8) {
        self.set_item_field(user, item_id, "priority", Value::from(priority));
    }

    pub fn set_item_labels(&self, user: &str, item_id: &str, labels: &[&str]) {
        self.set_item_field(user, item_id, "labels", json!(labels));
    }

    fn set_item_field(&self, user: &str, item_id: &str, field: &str, value: Value) {
        let mut account = self.account.lock().unwrap();
        let now_ms = account.clock.load(Ordering::SeqCst);
        let mut item = account
            .store_for(user)
            .find_item(item_id)
            .cloned()
            .unwrap_or_else(|| panic!("missing item `{item_id}` for user `{user}`"));
        if let Some(obj) = item.as_object_mut() {
            obj.insert(field.into(), value);
            obj.insert("updated_at".into(), Value::String(format_timestamp(now_ms)));
        }
        let mut seq = account.write_seq;
        account
            .store_for_mut(user)
            .apply_updated_item(item, &mut seq);
        account.write_seq = seq;
    }

    pub fn raw_item(&self, user: &str, item_id: &str) -> Option<Value> {
        self.account
            .lock()
            .unwrap()
            .store_for(user)
            .find_item(item_id)
            .cloned()
    }

    pub fn take_write_commands(&self) -> Vec<RecordedWrite> {
        std::mem::take(&mut self.account.lock().unwrap().recorded_writes)
    }

    pub fn apply_count(&self, user: &str, item_id: &str) -> usize {
        self.account
            .lock()
            .unwrap()
            .apply_counts
            .get(&(user.to_string(), item_id.to_string()))
            .copied()
            .unwrap_or(0)
    }

    pub fn fail_next_write_status(&self, status: Value) {
        self.account
            .lock()
            .unwrap()
            .write_actions
            .push(WriteAction::StatusOverride(status));
    }

    pub fn omit_next_sync_status(&self) {
        self.account
            .lock()
            .unwrap()
            .write_actions
            .push(WriteAction::OmitSyncStatus);
    }

    pub fn omit_next_temp_id_mapping(&self) {
        self.account
            .lock()
            .unwrap()
            .write_actions
            .push(WriteAction::OmitTempIdMapping);
    }

    pub fn blank_next_temp_id_mapping(&self) {
        self.account
            .lock()
            .unwrap()
            .write_actions
            .push(WriteAction::BlankTempIdMapping);
    }

    pub fn set_inbox_project(&self, project_id: &str) {
        self.account.lock().unwrap().inbox_project_id = Some(project_id.to_string());
    }

    pub fn delete_count(&self, user: &str, item_id: &str) -> usize {
        self.account
            .lock()
            .unwrap()
            .delete_counts
            .get(&(user.to_string(), item_id.to_string()))
            .copied()
            .unwrap_or(0)
    }

    pub fn raw_items(&self, user: &str) -> Vec<Value> {
        self.account
            .lock()
            .unwrap()
            .store_for(user)
            .full
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    pub fn add_raw_item(&self, user: &str, item: Value) {
        let mut account = self.account.lock().unwrap();
        let mut seq = account.write_seq;
        account.store_for_mut(user).apply_added_item(item, &mut seq);
        account.write_seq = seq;
    }

    pub fn remove_raw_item(&self, user: &str, item_id: &str) {
        let mut account = self.account.lock().unwrap();
        let mut seq = account.write_seq;
        account
            .store_for_mut(user)
            .apply_deleted_item(item_id, &mut seq);
        account.write_seq = seq;
    }

    pub fn set_completed_info(&self, user: &str, entries: Vec<Value>) {
        let mut account = self.account.lock().unwrap();
        let store = account.store_for_mut(user);
        if let Some(obj) = store.full.as_object_mut() {
            obj.insert("completed_info".into(), Value::Array(entries));
        }
    }

    pub fn set_collaborator_states(&self, user: &str, entries: Vec<Value>) {
        let mut account = self.account.lock().unwrap();
        let store = account.store_for_mut(user);
        if let Some(obj) = store.full.as_object_mut() {
            obj.insert("collaborator_states".into(), Value::Array(entries));
        }
    }

    pub fn lose_next_write_reply(&self, apply_before_drop: bool, hide_from_next_pull: bool) {
        self.account
            .lock()
            .unwrap()
            .write_actions
            .push(WriteAction::LoseReply {
                apply_before_drop,
                hide_from_next_pull,
            });
    }

    pub fn set_completed(&self, items: Vec<Value>) {
        self.account.lock().unwrap().completed = items;
    }

    pub fn expire_checkpoints(&self) {
        let mut account = self.account.lock().unwrap();
        account.default_store.changes.clear();
        account.default_store.write_deltas.clear();
        account.default_store.known.clear();
        for store in account.per_user.values_mut() {
            store.changes.clear();
            store.write_deltas.clear();
            store.known.clear();
        }
    }

    pub fn fail_next(&self, response: MockResponse) {
        self.account.lock().unwrap().failures.push(response);
    }

    pub fn refuse_lookups(&self) {
        self.account.lock().unwrap().refuses_lookups = true;
    }

    pub fn also_answer_for(&self, token: &str, user: &str) {
        self.account.lock().unwrap().other = Some((token.to_string(), user.to_string()));
    }

    pub fn answer_as(&self, user: &str) {
        self.account.lock().unwrap().user = user.to_string();
    }

    pub fn take_asked(&self) -> Vec<String> {
        std::mem::take(&mut self.account.lock().unwrap().asked)
    }

    pub fn first_snapshot(&self) {
        self.set_full(
            "c1",
            json!({
                "projects": [project("p-A", "Home"), project("p-B", "Garden")],
                "sections": [],
                "items": [
                    parent("p-A"), child("p-A"), water_plants("2026-03-28T07:00:00Z"),
                    item("t-04", "p-A", "Pay rent"), item("t-05", "p-A", "Old errand"),
                    item("t-06", "p-A", "Read book"),
                ],
            }),
        );
    }

    pub fn rename_and_move(&self) {
        self.set_changes(
            "c1",
            "c2",
            json!({
                "projects": [project("p-A", "House")],
                "items": [parent("p-B"), child("p-B")],
            }),
        );
    }

    pub fn complete_delete_and_recur(&self) {
        let paid = with(
            item("t-04", "p-A", "Pay rent"),
            json!({"checked": true, "completed_at": "2026-03-28T11:00:00.000000Z"}),
        );
        self.set_changes(
            "c2",
            "c3",
            json!({"items": [
                paid,
                {"id": "t-05", "is_deleted": true},
                water_plants("2026-03-29T06:00:00Z"),
            ]}),
        );
    }

    pub fn leave_home(&self) {
        self.set_changes(
            "c3",
            "c4",
            json!({"collaborator_states": [
                {"project_id": "p-A", "user_id": "u-alpha", "state": "deleted", "is_deleted": true}
            ]}),
        );
    }

    pub fn fresh_snapshot(&self) {
        self.set_full(
            "c9",
            json!({
                "projects": [project("p-A", "House"), project("p-B", "Garden")],
                "items": [
                    parent("p-B"), child("p-B"), water_plants("2026-03-29T06:00:00Z"),
                ],
            }),
        );
    }
}
