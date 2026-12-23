use crate::http::{ApiError, AppState};
use axum::extract::{Request, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use cadet_remote_protocol::ErrorCode;

pub async fn require_bearer(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let expected = state.token.as_bytes();
    let authorized = !expected.is_empty()
        && extract_bearer_token(req.headers())
            .is_some_and(|provided| constant_time_eq::constant_time_eq(provided, expected));
    if !authorized {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthorized,
            "unauthorized",
        ));
    }
    Ok(next.run(req).await)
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
}
