use crate::Telegram;
use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Unauthorized,
    Forbidden,
    Invalid,
    NotFound,
    TooLarge,
    Busy,
    Unavailable,
    Upstream,
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "invalid_token"),
            Self::Forbidden => (StatusCode::FORBIDDEN, "access_denied"),
            Self::Invalid => (StatusCode::BAD_REQUEST, "invalid_request"),
            Self::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            Self::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
            Self::Busy => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            Self::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
            Self::Upstream => (StatusCode::BAD_GATEWAY, "telegram_error"),
        };
        let mut response = (status, Json(json!({"error":{"code":code}}))).into_response();
        if self == Self::Unauthorized {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"octogram\""),
            );
        }
        response
    }
}

/// Upstream error messages can contain private text and filesystem paths.
pub async fn call(t: &dyn Telegram, request: Value) -> Result<Value, Error> {
    let reply = t.request(request).await.map_err(|_| Error::Unavailable)?;
    if reply["@type"] != "error" {
        return Ok(reply);
    }
    Err(match reply["code"].as_i64() {
        Some(400) => Error::Invalid,
        Some(401 | 500..=599) => Error::Unavailable,
        Some(403) => Error::Forbidden,
        Some(404) => Error::NotFound,
        Some(429) => Error::Busy,
        _ => Error::Upstream,
    })
}
