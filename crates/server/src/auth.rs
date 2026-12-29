use crate::http::{ApiError, AppState};
use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, VARY};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use cadet_registry::validate_token_env;
use cadet_remote_protocol::{ActorKindDto, ErrorCode, validate_actor_id};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActorKind {
    Individual,
    Automated,
}

impl ActorKind {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "individual" => Ok(Self::Individual),
            "automated" => Ok(Self::Automated),
            _ => Err("identity `kind` must be \"individual\" or \"automated\"".into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AuthenticatedActor {
    LegacyShared,
    Identified { id: String, kind: ActorKind },
}

impl AuthenticatedActor {
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::LegacyShared => None,
            Self::Identified { id, .. } => Some(id.as_str()),
        }
    }

    pub fn kind_dto(&self) -> ActorKindDto {
        match self {
            Self::LegacyShared => ActorKindDto::Shared,
            Self::Identified {
                kind: ActorKind::Individual,
                ..
            } => ActorKindDto::Individual,
            Self::Identified {
                kind: ActorKind::Automated,
                ..
            } => ActorKindDto::Automated,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityRule {
    pub id: String,
    pub kind: ActorKind,
    pub token_envs: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdentitiesPolicy {
    pub retired: Vec<String>,
    pub identities: Vec<IdentityRule>,
}

struct CredentialEntry {
    label: String,
    token: Box<str>,
    actor: AuthenticatedActor,
}

impl fmt::Debug for CredentialEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialEntry")
            .field("label", &self.label)
            .field("token", &"[REDACTED]")
            .field("actor", &self.actor)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct AuthRegistry {
    entries: Arc<[CredentialEntry]>,
}

impl AuthRegistry {
    pub fn from_legacy_raw(token: String) -> Self {
        if token.is_empty() {
            return Self {
                entries: Arc::from([]),
            };
        }
        Self {
            entries: Arc::from([CredentialEntry {
                label: "CADET_SERVER_TOKEN (or --token)".into(),
                token: token.into_boxed_str(),
                actor: AuthenticatedActor::LegacyShared,
            }]),
        }
    }

    pub fn legacy_token(token: &str) -> Result<Self, String> {
        validate_bearer_secret(token, "CADET_SERVER_TOKEN (or --token)")?;
        Ok(Self::from_legacy_raw(token.to_string()))
    }

    pub fn from_policy(
        legacy_token: Option<&str>,
        policy: &IdentitiesPolicy,
        get_env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let mut entries: Vec<(String, CredentialEntry)> = Vec::new();
        if let Some(token) = legacy_token {
            validate_bearer_secret(token, "CADET_SERVER_TOKEN (or --token)")?;
            entries.push((
                "CADET_SERVER_TOKEN".into(),
                CredentialEntry {
                    label: "CADET_SERVER_TOKEN (or --token)".into(),
                    token: token.into(),
                    actor: AuthenticatedActor::LegacyShared,
                },
            ));
        }

        let mut retired = BTreeSet::new();
        for id in &policy.retired {
            validate_actor_id(id)?;
            if !retired.insert(id.as_str()) {
                return Err(format!("duplicate retired identity `{id}`"));
            }
        }

        let mut seen_ids = BTreeSet::new();
        let mut seen_vars: BTreeMap<&str, &str> = BTreeMap::new();
        for rule in &policy.identities {
            validate_actor_id(&rule.id)?;
            if retired.contains(rule.id.as_str()) {
                return Err(format!(
                    "identity `{}` is retired and cannot be reassigned",
                    rule.id
                ));
            }
            if !seen_ids.insert(rule.id.as_str()) {
                return Err(format!("duplicate identity `{}`", rule.id));
            }
            for var in &rule.token_envs {
                validate_token_env(var)?;
                if var == "CADET_SERVER_TOKEN" {
                    return Err(format!(
                        "identity `{}` cannot use `CADET_SERVER_TOKEN` — use a dedicated environment variable",
                        rule.id
                    ));
                }
                if let Some(other) = seen_vars.insert(var.as_str(), rule.id.as_str()) {
                    let shown = shown_env_name(var);
                    return Err(if other == rule.id {
                        format!("identity `{}` lists {shown} more than once", rule.id)
                    } else {
                        format!(
                            "ambiguous identity config: `{other}` and `{}` both reference {shown}",
                            rule.id
                        )
                    });
                }
                let shown = shown_env_name(var);
                let raw = get_env(var).ok_or_else(|| {
                    format!(
                        "environment variable {shown} for identity `{}` is not set",
                        rule.id
                    )
                })?;
                let label = format!("identity `{}` ({shown})", rule.id);
                validate_bearer_secret(&raw, &label)?;
                entries.push((
                    label.clone(),
                    CredentialEntry {
                        label,
                        token: raw.into_boxed_str(),
                        actor: AuthenticatedActor::Identified {
                            id: rule.id.clone(),
                            kind: rule.kind,
                        },
                    },
                ));
            }
        }

        for (i, (left_label, left)) in entries.iter().enumerate() {
            for (right_label, right) in &entries[i + 1..] {
                if constant_time_eq::constant_time_eq(left.token.as_bytes(), right.token.as_bytes())
                {
                    return Err(format!(
                        "ambiguous credentials: {left_label} and {right_label} resolve to the same token"
                    ));
                }
            }
        }

        if entries.is_empty() {
            return Err(
                "CADET_SERVER_TOKEN (or --token) must be set and non-empty, or configure at least one active identity in server.toml"
                    .into(),
            );
        }

        Ok(Self {
            entries: entries.into_iter().map(|(_, entry)| entry).collect(),
        })
    }

    pub fn authenticate(&self, provided: &[u8]) -> Option<AuthenticatedActor> {
        if provided.is_empty() || self.entries.is_empty() {
            return None;
        }
        let mut matched: Option<usize> = None;
        for (idx, entry) in self.entries.iter().enumerate() {
            if constant_time_eq::constant_time_eq(provided, entry.token.as_bytes()) {
                matched = Some(idx);
            }
        }
        matched.map(|idx| self.entries[idx].actor.clone())
    }

    pub fn weak_token_labels(&self, min_len: usize) -> Vec<String> {
        self.entries
            .iter()
            .filter(|entry| entry.token.chars().count() < min_len)
            .map(|entry| entry.label.clone())
            .collect()
    }
}

fn validate_bearer_secret(raw: &str, label: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Err(format!("{label} must be set and non-empty"));
    }
    if raw != raw.trim() {
        return Err(format!(
            "{label} must not have leading or trailing whitespace"
        ));
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "{label} must not contain whitespace or control characters"
        ));
    }
    Ok(())
}

pub(crate) fn shown_env_name(var: &str) -> String {
    let is_name = var.len() < 40
        && !var.starts_with(|c: char| c.is_ascii_digit())
        && var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if is_name {
        format!("`{var}`")
    } else {
        "the configured token environment variable".into()
    }
}

pub async fn require_bearer(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(actor) =
        extract_bearer_token(req.headers()).and_then(|provided| state.auth.authenticate(provided))
    else {
        let mut resp = ApiError::new(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthorized,
            "unauthorized",
        )
        .into_response();
        resp.headers_mut()
            .insert(VARY, HeaderValue::from_static("Authorization"));
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return resp;
    };
    req.extensions_mut().insert(actor);
    next.run(req).await
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&[u8]> {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let raw = values.next()?.as_bytes();
    if values.next().is_some() {
        return None;
    }
    let prefix = raw.get(..6)?;
    if !prefix.eq_ignore_ascii_case(b"bearer") || raw.get(6) != Some(&b' ') {
        return None;
    }
    let token = &raw[7..];
    if token.is_empty()
        || token.first().is_some_and(u8::is_ascii_whitespace)
        || token.last().is_some_and(u8::is_ascii_whitespace)
    {
        return None;
    }
    Some(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn env_map<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn extract_bearer_token_enforces_rfc6750_whitespace_and_scheme() {
        for ok in ["Bearer tok", "bearer tok", "BeArEr tok"] {
            let mut h = HeaderMap::new();
            h.insert(AUTHORIZATION, HeaderValue::from_str(ok).unwrap());
            assert_eq!(extract_bearer_token(&h), Some(b"tok".as_slice()), "{ok:?}");
        }

        for bad in [
            "Basic tok",
            "Bearer ",
            "Bearer\ttok",
            "Bearer  tok",
            "Bearer tok ",
            "Bearer tok\t",
            "Bearertok",
        ] {
            let mut h = HeaderMap::new();
            h.insert(AUTHORIZATION, HeaderValue::from_str(bad).unwrap());
            assert_eq!(extract_bearer_token(&h), None, "{bad:?}");
        }

        let mut dup = HeaderMap::new();
        dup.append(AUTHORIZATION, HeaderValue::from_static("Bearer tok"));
        dup.append(AUTHORIZATION, HeaderValue::from_static("Bearer tok"));
        assert_eq!(extract_bearer_token(&dup), None);
    }

    #[test]
    fn auth_registry_resolves_multi_device_individual_automated_and_legacy() {
        let policy = IdentitiesPolicy {
            retired: vec!["former".into()],
            identities: vec![
                IdentityRule {
                    id: "alice".into(),
                    kind: ActorKind::Individual,
                    token_envs: vec!["TOK_ALICE_LAPTOP".into(), "TOK_ALICE_DESKTOP".into()],
                },
                IdentityRule {
                    id: "sync-bot".into(),
                    kind: ActorKind::Automated,
                    token_envs: vec!["TOK_BOT".into()],
                },
            ],
        };
        let env = env_map(&[
            ("TOK_ALICE_LAPTOP", "secret-alice-1"),
            ("TOK_ALICE_DESKTOP", "secret-alice-2"),
            ("TOK_BOT", "secret-bot"),
        ]);
        let reg = AuthRegistry::from_policy(Some("secret-legacy"), &policy, env).unwrap();

        let alice = AuthenticatedActor::Identified {
            id: "alice".into(),
            kind: ActorKind::Individual,
        };
        let bot = AuthenticatedActor::Identified {
            id: "sync-bot".into(),
            kind: ActorKind::Automated,
        };
        assert_eq!(reg.authenticate(b"secret-alice-1"), Some(alice.clone()));
        assert_eq!(reg.authenticate(b"secret-alice-2"), Some(alice));
        assert_eq!(reg.authenticate(b"secret-bot"), Some(bot));
        assert_eq!(
            reg.authenticate(b"secret-legacy"),
            Some(AuthenticatedActor::LegacyShared)
        );
        assert_eq!(reg.authenticate(b"wrong"), None);
        assert_eq!(reg.authenticate(b""), None);

        let dbg = format!("{reg:?}");
        assert!(dbg.contains("[REDACTED]"), "{dbg}");
        assert!(!dbg.contains("secret-alice-1"), "{dbg}");
        assert!(!dbg.contains("secret-legacy"), "{dbg}");
    }

    #[test]
    fn auth_registry_refuses_ambiguity_retired_reuse_and_missing_secrets() {
        let retired_clash = IdentitiesPolicy {
            retired: vec!["alice".into()],
            identities: vec![IdentityRule {
                id: "alice".into(),
                kind: ActorKind::Individual,
                token_envs: vec!["TOK_A".into()],
            }],
        };
        let err = AuthRegistry::from_policy(None, &retired_clash, env_map(&[("TOK_A", "tok-a")]))
            .unwrap_err();
        assert!(err.contains("retired"), "{err}");

        let dup_secret = IdentitiesPolicy {
            retired: vec![],
            identities: vec![
                IdentityRule {
                    id: "alice".into(),
                    kind: ActorKind::Individual,
                    token_envs: vec!["TOK_A".into()],
                },
                IdentityRule {
                    id: "bob".into(),
                    kind: ActorKind::Individual,
                    token_envs: vec!["TOK_B".into()],
                },
            ],
        };
        let err = AuthRegistry::from_policy(
            None,
            &dup_secret,
            env_map(&[("TOK_A", "same-secret"), ("TOK_B", "same-secret")]),
        )
        .unwrap_err();
        assert!(err.contains("ambiguous credentials"), "{err}");
        assert!(!err.contains("same-secret"), "{err}");

        let legacy_clash = IdentitiesPolicy {
            retired: vec![],
            identities: vec![IdentityRule {
                id: "alice".into(),
                kind: ActorKind::Individual,
                token_envs: vec!["TOK_A".into()],
            }],
        };
        let err = AuthRegistry::from_policy(
            Some("shared-tok"),
            &legacy_clash,
            env_map(&[("TOK_A", "shared-tok")]),
        )
        .unwrap_err();
        assert!(err.contains("ambiguous credentials"), "{err}");
        assert!(!err.contains("shared-tok"), "{err}");

        let missing = AuthRegistry::from_policy(None, &legacy_clash, env_map(&[])).unwrap_err();
        assert!(missing.contains("TOK_A"), "{missing}");

        let empty = AuthRegistry::from_policy(None, &IdentitiesPolicy::default(), env_map(&[]))
            .unwrap_err();
        assert!(empty.contains("CADET_SERVER_TOKEN"), "{empty}");
    }
}
