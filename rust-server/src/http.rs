//! What every handler needs: errors as `{"error": …}`, lenient query and body
//! extractors, and the caller of a request.

use std::str::FromStr;

use axum::Json;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::auth::Identity;

#[derive(Debug)]
pub struct ApiError(pub StatusCode, pub String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

pub type ApiResult<T = Response> = Result<T, ApiError>;

pub fn error<T>(status: StatusCode, msg: impl ToString) -> ApiResult<T> {
    Err(ApiError(status, msg.to_string()))
}

pub fn bad_request(msg: impl ToString) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.to_string())
}
pub fn not_found(msg: impl ToString) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, msg.to_string())
}
pub fn bad_gateway(msg: impl ToString) -> ApiError {
    ApiError(StatusCode::BAD_GATEWAY, msg.to_string())
}
pub fn internal(msg: impl ToString) -> ApiError {
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, msg.to_string())
}

pub fn json(v: impl Serialize) -> ApiResult {
    Ok(Json(v).into_response())
}

pub fn success() -> ApiResult {
    json(json!({ "success": true }))
}

/// The query string. Values that do not parse count as absent.
#[derive(Default)]
pub struct Params(Vec<(String, String)>);

impl Params {
    pub fn parse(query: Option<&str>) -> Self {
        let pairs = url::form_urlencoded::parse(query.unwrap_or("").as_bytes());
        Params(pairs.into_owned().collect())
    }

    /// The first value of that name, or "".
    pub fn get(&self, name: &str) -> &str {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map_or("", |(_, v)| v)
    }

    pub fn is_on(&self, name: &str) -> bool {
        self.get(name) == "1"
    }

    pub fn num<T: FromStr + Default>(&self, name: &str) -> T {
        self.get(name).parse().unwrap_or_default()
    }

    pub fn limit(&self, name: &str, default: usize, max: usize) -> usize {
        match self.num(name) {
            0 => default,
            n => n.min(max),
        }
    }

    pub fn conn(&self) -> &str {
        self.get("connId")
    }
}

impl<S: Sync> FromRequestParts<S> for Params {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Params::parse(parts.uri.query()))
    }
}

/// A JSON object as the body, whatever its content type says. A `null` member
/// counts as absent.
pub struct Body<T>(pub T);

/// A JSON array as the body.
pub struct List<T>(pub Vec<T>);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for List<T> {
    type Rejection = ApiError;
    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        let data = Bytes::from_request(req, state)
            .await
            .map_err(|e| ApiError(e.status(), e.body_text()))?;
        serde_json::from_slice(&data).map(List).map_err(bad_request)
    }
}

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = ApiError;
    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        let data = Bytes::from_request(req, state)
            .await
            .map_err(|e| ApiError(e.status(), e.body_text()))?;
        parse_body(&data).map(Body)
    }
}

/// Only an object: serde fills a struct from an array as well, by position, and
/// the check of the connection a body names (`auth::Named`) goes by the keys.
pub fn parse_body<T: DeserializeOwned>(data: &[u8]) -> ApiResult<T> {
    let mut m: Map<String, Value> = serde_json::from_slice(data).map_err(bad_request)?;
    m.retain(|_, v| !v.is_null());
    serde_json::from_value(Value::Object(m)).map_err(bad_request)
}

/// Who sent the request, put there by [`crate::auth::require`].
pub struct Caller(pub Identity);

impl<S: Sync> FromRequestParts<S> for Caller {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Caller(parts.extensions.get().cloned().unwrap_or_default()))
    }
}

pub fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// Whether the browser reached us over TLS, as the proxy in front says.
pub fn is_https(headers: &HeaderMap) -> bool {
    header(headers, "x-forwarded-proto").eq_ignore_ascii_case("https")
}

pub fn host(headers: &HeaderMap) -> &str {
    header(headers, header::HOST.as_str())
}

pub fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let all = headers.get_all(header::COOKIE).iter();
    all.filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(name)?.strip_prefix('='))
}

/// A Set-Cookie value; without a value the cookie is removed.
pub fn set_cookie(
    headers: &HeaderMap,
    name: &str,
    value: &str,
    max_age: u64,
) -> (header::HeaderName, String) {
    let secure = if is_https(headers) { "; Secure" } else { "" };
    let v = format!("{name}={value}; Path=/; Max-Age={max_age}; HttpOnly{secure}; SameSite=Lax");
    (header::SET_COOKIE, v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_object_is_a_body() {
        #[derive(Debug, Default, serde::Deserialize)]
        #[serde(rename_all = "camelCase", default)]
        struct Named {
            conn_id: String,
        }
        let read = |body: &str| parse_body::<Named>(body.as_bytes()).map(|b| b.conn_id);
        assert_eq!(read(r#"{"connId":"prod"}"#).ok().as_deref(), Some("prod"));
        assert_eq!(read(r#"{"connId":null}"#).ok().as_deref(), Some(""));
        for body in [r#"["prod"]"#, "null", "1", ""] {
            assert!(read(body).is_err(), "{body}");
        }
    }
}
