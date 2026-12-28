//! Personal API tokens for scripts and scrapers, each with a name and a role,
//! revoked one at a time. Only the hash is kept.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::{Auth, Identity, Role, split_list};
use crate::http::{
    ApiError, ApiResult, Body, Caller, bad_request, error, json as answer, not_found,
};
use crate::message::now_ms;
use crate::server::App;

pub const SETTINGS_KEY: &str = "ne.auth.tokens.v1";
const PREFIX: &str = "ne_";
/// "Last used" is written at most this often: a scraper asks every few seconds.
const USED_EVERY_MS: i64 = 60_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Token {
    pub id: String,
    pub name: String,
    pub role: Role,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<String>,
    pub created: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used: Option<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hash: String,
}

fn hash(plain: &str) -> String {
    hex::encode(Sha256::digest(plain))
}

impl Auth {
    fn keeps_tokens(&self) -> bool {
        self.mode() != "none" && self.settings.is_some()
    }

    /// Makes a token and answers it in the clear, once.
    pub fn create_token(
        &self,
        name: &str,
        role: Role,
        connections: Vec<String>,
    ) -> ApiResult<(String, Token)> {
        if self.mode() == "none" {
            return error(
                StatusCode::CONFLICT,
                "no authentication is configured, so there is nothing a token would stand in for: set AUTH_TOKEN or AUTH_USERS",
            );
        }
        if self.settings.is_none() {
            return error(
                StatusCode::CONFLICT,
                "personal tokens need a server with STORAGE_DIR, where they survive a restart",
            );
        }
        let name = name.trim();
        if name.is_empty() {
            return Err(bad_request("a token needs a name"));
        }
        let plain = format!("{PREFIX}{}", hex::encode(rand::random::<[u8; 24]>()));
        let mut token = Token {
            id: hex::encode(rand::random::<[u8; 8]>()),
            name: name.into(),
            role,
            connections,
            created: now_ms(),
            last_used: None,
            hash: hash(&plain),
        };
        let mut kept = self.kept.lock();
        kept.tokens.push(token.clone());
        self.save(SETTINGS_KEY, &kept.tokens);
        token.hash.clear();
        Ok((plain, token))
    }

    pub fn delete_token(&self, id: &str) -> bool {
        let mut kept = self.kept.lock();
        let before = kept.tokens.len();
        kept.tokens.retain(|t| t.id != id);
        let gone = kept.tokens.len() < before;
        if gone {
            self.save(SETTINGS_KEY, &kept.tokens);
        }
        gone
    }

    /// Whom a personal token stands for.
    pub(super) fn personal(&self, plain: &str) -> Option<Identity> {
        if !plain.starts_with(PREFIX) {
            return None;
        }
        let h = hash(plain);
        let mut kept = self.kept.lock();
        let t = kept
            .tokens
            .iter_mut()
            .find(|t| t.hash.as_bytes().ct_eq(h.as_bytes()).into())?;
        let id = Identity {
            name: format!("token:{}", t.name),
            role: t.role,
            connections: t.connections.clone(),
        };
        let now = now_ms();
        if t.last_used.is_none_or(|at| now - at > USED_EVERY_MS) {
            t.last_used = Some(now);
            self.save(SETTINGS_KEY, &kept.tokens);
        }
        Some(id)
    }
}

/// Reading the list is for admins as well: who may do what is not a viewer's
/// business.
fn admin(id: &Identity) -> ApiResult<()> {
    if id.role == Role::Admin {
        return Ok(());
    }
    Err(ApiError(
        StatusCode::FORBIDDEN,
        "tokens are managed by an admin".into(),
    ))
}

pub async fn list(State(app): State<Arc<App>>, Caller(id): Caller) -> ApiResult {
    admin(&id)?;
    let mut tokens = app.auth.kept.lock().tokens.clone();
    tokens.retain(|t| manages(&id, t));
    tokens.iter_mut().for_each(|t| t.hash.clear());
    tokens.sort_by_key(|t| std::cmp::Reverse(t.created));
    answer(json!({ "tokens": tokens, "supported": app.auth.keeps_tokens() }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct NewToken {
    name: String,
    role: String,
    connections: Vec<String>,
}

/// The connections of a new token: no more than whoever makes it may use. A
/// pattern of its own could match more than theirs, so it has to be one of
/// theirs or a plain name they cover.
fn narrowed(id: &Identity, wanted: &[String]) -> Result<Vec<String>, String> {
    // Split first: what is checked is what is kept.
    let list = split_list(&wanted.join(","));
    if !id.is_restricted() {
        return Ok(list);
    }
    if list.is_empty() {
        return Ok(id.connections.clone());
    }
    let within = |c: &String| {
        id.connections.contains(c) || !c.contains(['*', '?', '[', '\\']) && id.allows(c, "")
    };
    match list.iter().find(|c| !within(c)) {
        Some(c) => Err(format!("this account may not use the connection {c}")),
        None => Ok(list),
    }
}

/// Whether a token is one the caller could have made.
fn manages(id: &Identity, t: &Token) -> bool {
    !id.is_restricted() || !t.connections.is_empty() && narrowed(id, &t.connections).is_ok()
}

pub async fn create(
    State(app): State<Arc<App>>,
    Caller(id): Caller,
    Body(b): Body<NewToken>,
) -> ApiResult {
    admin(&id)?;
    let role = match b.role.as_str() {
        "" => Role::Viewer,
        r => Role::parse(r)
            .ok_or_else(|| bad_request(format!("role {r:?} is not admin or viewer")))?,
    };
    let connections = narrowed(&id, &b.connections).map_err(bad_request)?;
    let (token, info) = app.auth.create_token(&b.name, role, connections)?;
    answer(json!({ "token": token, "info": info }))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    Caller(id): Caller,
    Path(token): Path<String>,
) -> ApiResult {
    admin(&id)?;
    let foreign = |t: &Token| t.id == token && !manages(&id, t);
    let foreign = app.auth.kept.lock().tokens.iter().any(foreign);
    if foreign || !app.auth.delete_token(&token) {
        return Err(not_found("no such token"));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_sees_no_more_than_its_maker() {
        let maker = Identity {
            connections: vec!["plant-?".into(), "lab*".into()],
            ..Default::default()
        };
        let made = |list: &[&str]| {
            let list: Vec<_> = list.iter().map(|s| s.to_string()).collect();
            narrowed(&maker, &list)
        };
        assert_eq!(made(&[]).unwrap(), maker.connections);
        assert_eq!(made(&[" , "]).unwrap(), maker.connections);
        assert_eq!(made(&["lab*", "plant-1"]).unwrap(), ["lab*", "plant-1"]);
        for bad in ["prod", "lab,*", "lab1,prod", "plant-*", "plant-[!x]"] {
            assert!(made(&[bad]).is_err(), "{bad}");
        }
        for (list, want) in [
            (vec![], false),
            (vec!["lab1".to_string(), "prod".into()], false),
            (vec!["lab1".into()], true),
        ] {
            let t = Token {
                connections: list,
                ..Default::default()
            };
            assert_eq!(manages(&maker, &t), want, "{:?}", t.connections);
        }
        assert_eq!(
            narrowed(&Identity::default(), &["a,b".into()]).unwrap(),
            ["a", "b"]
        );
    }
}
