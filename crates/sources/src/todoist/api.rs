use cadet_core::BackendError;
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;
use std::time::Duration;

const RESOURCE_TYPES: &str = r#"["user","projects","sections","items","collaborators"]"#;
const PROJECTS_ONLY: &str = r#"["user","projects"]"#;
const FULL_SYNC: &str = "*";
pub(crate) const REQUEST_TIMEOUT_MS: i64 = 30_000;
const REQUEST_TIMEOUT: Duration = Duration::from_millis(REQUEST_TIMEOUT_MS as u64);
const MAX_ANSWER_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_WAIT_MS: u64 = 60_000;
const COMPLETED_PAGE: &str = "200";

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SyncAnswer {
    pub sync_token: String,
    pub full_sync: bool,
    #[serde(default)]
    pub user: Option<UserDto>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub projects: Vec<ProjectDto>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub sections: Vec<SectionDto>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub items: Vec<ItemDto>,
    #[serde(
        default,
        alias = "collaborators_states",
        deserialize_with = "null_as_default"
    )]
    pub collaborator_states: Vec<CollaboratorStateDto>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct UserDto {
    pub id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ProjectDto {
    pub id: String,
    pub name: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_deleted: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_archived: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SectionDto {
    pub id: String,
    pub name: Option<String>,
    pub project_id: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_deleted: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ItemDto {
    pub id: String,
    pub project_id: Option<String>,
    pub content: Option<String>,
    pub description: Option<String>,
    pub priority: Option<u8>,
    pub due: Option<DueDto>,
    pub deadline: Option<DeadlineDto>,
    pub duration: Option<DurationDto>,
    pub parent_id: Option<String>,
    pub section_id: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub labels: Vec<String>,
    pub responsible_uid: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub checked: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_deleted: bool,
    pub added_at: Option<String>,
    pub updated_at: Option<String>,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DueDto {
    pub date: String,
    pub timezone: Option<String>,
    pub string: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_recurring: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DeadlineDto {
    pub date: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DurationDto {
    pub amount: u32,
    pub unit: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CollaboratorStateDto {
    pub project_id: String,
    pub user_id: String,
    pub state: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_deleted: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CompletedPage {
    pub items: Vec<ItemDto>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ErrorBody {
    error: Option<String>,
    error_tag: Option<String>,
    error_extra: Option<ErrorExtra>,
}

#[derive(Debug, Default, Deserialize)]
struct ErrorExtra {
    retry_after: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CommandError {
    pub error: Option<String>,
    pub error_tag: Option<String>,
    pub error_code: Option<i64>,
    pub http_code: Option<u16>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum CommandStatus {
    Ok(String),
    Err(CommandError),
}

impl CommandStatus {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok(value) if value == "ok")
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct WriteAnswer {
    #[serde(default)]
    pub sync_status: BTreeMap<String, CommandStatus>,
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug)]
pub(crate) struct ApiError {
    pub error: BackendError,
    pub wait_ms: Option<u64>,
    pub stale_checkpoint: bool,
    // Todoist answered and declined this request, unlike an outage or a limit.
    pub is_refusal: bool,
}

impl From<BackendError> for ApiError {
    fn from(error: BackendError) -> Self {
        Self {
            error,
            wait_ms: None,
            stale_checkpoint: false,
            is_refusal: false,
        }
    }
}

// A type error quotes the value it found, which can be a task's text.
fn without_content(err: &serde_json::Error) -> String {
    let text = err.to_string();
    if text.starts_with("missing field") {
        return text;
    }
    format!(
        "unexpected data at line {} column {}",
        err.line(),
        err.column()
    )
}

fn names_the_sync_token(body: &ErrorBody) -> bool {
    [&body.error, &body.error_tag]
        .into_iter()
        .flatten()
        .map(|text| text.to_ascii_lowercase().replace(['_', '-'], " "))
        .any(|text| text.contains("sync token"))
}

fn classify(status: u16, retry_after_header: Option<&str>, body: &str) -> ApiError {
    let parsed: ErrorBody = serde_json::from_str(body).unwrap_or_default();
    let asked_wait_ms = parsed
        .error_extra
        .as_ref()
        .and_then(|extra| extra.retry_after)
        .or_else(|| retry_after_header.and_then(|raw| raw.trim().parse().ok()))
        .filter(|secs| *secs > 0.0)
        .map(|secs| (secs * 1000.0) as u64);
    let reason = parsed
        .error
        .clone()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| format!("Todoist answered with HTTP {status}"));
    let stale_checkpoint = status == 400 && names_the_sync_token(&parsed);
    let is_refusal = (400..500).contains(&status) && !matches!(status, 401 | 408 | 425 | 429);
    let (error, wait_ms) = match status {
        401 => (BackendError::TokenRejected, None),
        429 => {
            let wait_ms = asked_wait_ms.unwrap_or(DEFAULT_WAIT_MS);
            let error = BackendError::RateLimited {
                reason,
                retry_after_ms: Some(wait_ms),
            };
            (error, Some(wait_ms))
        }
        500..=599 => (BackendError::Unavailable(reason), asked_wait_ms),
        _ => (
            BackendError::Unavailable(format!("Todoist refused the request ({status}): {reason}")),
            asked_wait_ms.filter(|_| !stale_checkpoint),
        ),
    };
    ApiError {
        error,
        wait_ms,
        stale_checkpoint,
        is_refusal,
    }
}

#[derive(Clone)]
pub(crate) struct Client {
    agent: ureq::Agent,
    endpoint: String,
    token: String,
}

impl Client {
    pub fn new(endpoint: String, token: String) -> Self {
        Self {
            agent: cadet_backend_remote::https_agent(&endpoint),
            endpoint,
            token,
        }
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn user_id(&self) -> Result<String, ApiError> {
        let user: UserDto = self.read(self.get("/api/v1/user", &[]))?;
        Ok(user.id)
    }

    pub fn sync(&self, checkpoint: Option<&str>) -> Result<SyncAnswer, ApiError> {
        self.post_sync(checkpoint.unwrap_or(FULL_SYNC), RESOURCE_TYPES)
    }

    pub fn list_projects(&self) -> Result<SyncAnswer, ApiError> {
        self.post_sync(FULL_SYNC, PROJECTS_ONLY)
    }

    pub fn send_commands(&self, commands_json: &str) -> Result<WriteAnswer, ApiError> {
        let sent = self
            .agent
            .post(format!("{}/api/v1/sync", self.endpoint))
            .header("Authorization", format!("Bearer {}", self.token))
            .config()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build()
            .send_form([("commands", commands_json)]);
        self.read(sent)
    }

    pub fn completed(
        &self,
        since: &str,
        until: &str,
        cursor: Option<&str>,
    ) -> Result<CompletedPage, ApiError> {
        let mut query = vec![
            ("since", since),
            ("until", until),
            ("limit", COMPLETED_PAGE),
        ];
        query.extend(cursor.map(|cursor| ("cursor", cursor)));
        self.read(self.get("/api/v1/tasks/completed/by_completion_date", &query))
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Answer, ureq::Error> {
        self.agent
            .get(format!("{}{path}", self.endpoint))
            .query_pairs(query.iter().copied())
            .header("Authorization", format!("Bearer {}", self.token))
            .config()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build()
            .call()
    }

    fn post_sync(&self, checkpoint: &str, resources: &str) -> Result<SyncAnswer, ApiError> {
        let sent = self
            .agent
            .post(format!("{}/api/v1/sync", self.endpoint))
            .header("Authorization", format!("Bearer {}", self.token))
            .config()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build()
            .send_form([("sync_token", checkpoint), ("resource_types", resources)]);
        self.read(sent)
    }

    fn read<T: serde::de::DeserializeOwned>(
        &self,
        sent: Result<Answer, ureq::Error>,
    ) -> Result<T, ApiError> {
        let unreachable =
            |err: ureq::Error| BackendError::Unavailable(self.redact(&err.to_string()));
        let mut answer = sent.map_err(unreachable)?;
        let status = answer.status().as_u16();
        let retry_after = answer
            .headers()
            .get("Retry-After")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = answer
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER_BYTES)
            .read_to_string()
            .map_err(unreachable)?;
        if status != 200 {
            return Err(classify(
                status,
                retry_after.as_deref(),
                &self.redact(&body),
            ));
        }
        serde_json::from_str(&body).map_err(|err| {
            BackendError::Io(format!(
                "Todoist sent an answer Cadet cannot read: {}",
                without_content(&err)
            ))
            .into()
        })
    }

    fn redact(&self, text: &str) -> String {
        text.replace(&self.token, "[token]")
    }
}

type Answer = ureq::http::Response<ureq::Body>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_limit_waits_as_long_as_the_body_asks() {
        let body = r#"{"error":"Too many","error_tag":"LIMITS","error_extra":{"retry_after":7}}"#;
        let answer = classify(429, Some("99"), body);
        assert_eq!(answer.wait_ms, Some(7_000));
        assert!(matches!(answer.error, BackendError::RateLimited { .. }));
    }

    #[test]
    fn a_rate_limit_without_a_duration_waits_a_minute() {
        assert_eq!(classify(429, None, "").wait_ms, Some(60_000));
    }

    #[test]
    fn an_outage_with_a_retry_header_waits_for_it() {
        let answer = classify(503, Some("30"), "down");
        assert_eq!(answer.wait_ms, Some(30_000));
        assert!(matches!(answer.error, BackendError::Unavailable(_)));
    }

    #[test]
    fn a_rejected_token_is_never_retried_after_a_wait() {
        let answer = classify(401, Some("30"), "");
        assert_eq!(answer.wait_ms, None);
        assert!(matches!(answer.error, BackendError::TokenRejected));
    }

    #[test]
    fn a_refusal_says_so_and_waits_as_long_as_it_asks() {
        let body = r#"{"error":"Forbidden","error_extra":{"retry_after":3}}"#;
        let answer = classify(403, None, body);
        assert!(answer.is_refusal);
        assert_eq!(answer.wait_ms, Some(3_000));
        assert!(
            matches!(&answer.error, BackendError::Unavailable(reason)
                if reason == "Todoist refused the request (403): Forbidden"),
            "{:?}",
            answer.error
        );
    }

    #[test]
    fn a_timeout_is_no_refusal() {
        assert!(!classify(408, None, "").is_refusal);
    }

    #[test]
    fn a_stale_checkpoint_does_not_hold_back_the_request_that_replaces_it() {
        let body = r#"{"error":"Invalid sync token","error_extra":{"retry_after":3}}"#;
        assert_eq!(classify(400, None, body).wait_ms, None);
    }

    #[test]
    fn an_unreadable_answer_is_reported_without_its_content() {
        let err = serde_json::from_str::<UserDto>(r#"{"id": {"secret": 1}}"#).unwrap_err();
        assert_eq!(without_content(&err), "unexpected data at line 1 column 7");
        let err = serde_json::from_str::<UserDto>("{}").unwrap_err();
        assert!(without_content(&err).starts_with("missing field `id`"));
    }

    #[test]
    fn only_a_bad_request_that_names_the_sync_token_marks_the_checkpoint_stale() {
        let naming = r#"{"error":"Invalid sync_token","error_tag":"INVALID_ARGUMENT_VALUE"}"#;
        let other = r#"{"error":"Invalid argument value","error_tag":"INVALID_ARGUMENT_VALUE"}"#;
        assert!(classify(400, None, naming).stale_checkpoint);
        assert!(!classify(400, None, other).stale_checkpoint);
        assert!(!classify(500, None, naming).stale_checkpoint);
    }
}
