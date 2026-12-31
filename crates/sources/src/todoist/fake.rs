use super::{TestOptions, TodoistAdapter};
use crate::AdapterRegistry;
use crate::fixture_adapter::mock_server::{MockFixtureServer, MockRequest, MockResponse};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

pub const START_MS: i64 = 1_774_692_000_000; // 2026-03-28T10:00:00Z

#[derive(Default)]
struct Account {
    token: String,
    user: String,
    full: Value,
    changes: BTreeMap<String, Value>,
    known: Vec<String>,
    completed: Vec<Value>,
    failures: Vec<MockResponse>,
    asked: Vec<String>,
    refuses_lookups: bool,
    other: Option<(String, String)>,
}

// A Todoist account that answers from what a test put into it.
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

impl Account {
    fn answer(&mut self, request: &MockRequest) -> MockResponse {
        let (path, query) = request
            .path
            .split_once('?')
            .unwrap_or((request.path.as_str(), ""));
        let checkpoint = parameter(&request.body, "sync_token");
        self.asked.push(match &checkpoint {
            Some(checkpoint) => format!("sync {checkpoint}"),
            None => format!("{} {path}", request.method),
        });
        let Some(user) = self.user_of(request.token.as_deref()) else {
            return MockResponse::status(401, r#"{"error":"Unauthorized","http_code":401}"#);
        };
        if !self.failures.is_empty() {
            return self.failures.remove(0);
        }
        match (request.method.as_str(), path, checkpoint) {
            ("GET", "/api/v1/user", _) => MockResponse::json(&json!({"id": user})),
            ("POST", "/api/v1/sync", Some(checkpoint)) if !request.body.contains("commands=") => {
                self.sync(&user, &checkpoint)
            }
            ("GET", "/api/v1/tasks/completed/by_completion_date", _) if self.refuses_lookups => {
                MockResponse::status(403, r#"{"error":"Forbidden","http_code":403}"#)
            }
            ("GET", "/api/v1/tasks/completed/by_completion_date", _) => self.completed_page(query),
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
        if checkpoint == "*" {
            let full = with(self.full.clone(), json!({"user": {"id": user}}));
            return MockResponse::json(&full);
        }
        if let Some(changes) = self.changes.get(checkpoint) {
            return MockResponse::json(changes);
        }
        if self.known.iter().any(|known| known == checkpoint) {
            return MockResponse::json(&page(&self.user, false, checkpoint, json!({})));
        }
        let body = r#"{"error":"Invalid sync token","error_tag":"INVALID_ARGUMENT_VALUE","http_code":400}"#;
        MockResponse::status(400, body)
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

fn serve(address: &str, account: &Arc<Mutex<Account>>) -> MockFixtureServer {
    let account = Arc::clone(account);
    MockFixtureServer::start_at(address, move |request| {
        account.lock().unwrap().answer(request)
    })
}

impl FakeTodoist {
    pub fn start(token: &str, user: &str) -> Self {
        let account = Arc::new(Mutex::new(Account {
            token: token.to_string(),
            user: user.to_string(),
            ..Default::default()
        }));
        let server = serve("127.0.0.1:0", &account);
        Self {
            account,
            url: server.url.clone(),
            server: Some(server),
            clock: Arc::new(AtomicI64::new(START_MS)),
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
        })));
        adapters
    }

    pub fn advance_clock(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    pub fn set_full(&self, next: &str, content: Value) {
        let mut account = self.account.lock().unwrap();
        account.full = page(&account.user, true, next, content);
        account.known.push(next.to_string());
    }

    pub fn set_changes(&self, from: &str, next: &str, content: Value) {
        let mut account = self.account.lock().unwrap();
        let changes = page(&account.user, false, next, content);
        account.changes.insert(from.to_string(), changes);
        account.known.push(next.to_string());
    }

    pub fn set_completed(&self, items: Vec<Value>) {
        self.account.lock().unwrap().completed = items;
    }

    pub fn expire_checkpoints(&self) {
        let mut account = self.account.lock().unwrap();
        account.changes.clear();
        account.known.clear();
    }

    pub fn fail_next(&self, response: MockResponse) {
        self.account.lock().unwrap().failures.push(response);
    }

    pub fn refuse_lookups(&self) {
        self.account.lock().unwrap().refuses_lookups = true;
    }

    // One server for two accounts with the same content.
    pub fn also_answer_for(&self, token: &str, user: &str) {
        self.account.lock().unwrap().other = Some((token.to_string(), user.to_string()));
    }

    pub fn answer_as(&self, user: &str) {
        self.account.lock().unwrap().user = user.to_string();
    }

    // What was asked since the last call, such as `sync c1` or `GET /api/v1/user`.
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

    // Everything still active after the steps above, for an account that lost its checkpoint.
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
