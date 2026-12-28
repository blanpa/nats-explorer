//! Single sign-on: the identity provider decides who may in, and a claim of
//! the ID token decides the role and the connections. The authorization code
//! flow with PKCE and a nonce; it ends in the same session cookie as a login.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header as names};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ring::signature::{self as sig, RsaPublicKeyComponents, UnparsedPublicKey};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::form_urlencoded;

use super::{Identity, Role, split_list};
use crate::http::{ApiResult, Params, cookie, header, host, is_https, not_found, set_cookie};
use crate::message::now_ms;
use crate::server::App;

const STATE_COOKIE: &str = "ne_oidc";
const FLOW_TTL: u64 = 600;
/// How far the provider's clock may be ahead.
const LEEWAY_MS: f64 = 5.0 * 60e3;

#[derive(Debug, Default)]
pub struct Config {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// Where the provider sends the browser back; empty derives it from the
    /// request, which is right behind most proxies.
    pub redirect_url: String,
    /// The claim the values below are looked for in; empty is "groups".
    pub role_claim: String,
    /// These make an admin; anyone else who gets in is a viewer.
    pub admin_values: Vec<String>,
    /// When set, a login needs one of these or of the admin values.
    pub allowed_values: Vec<String>,
    /// The claim that narrows the connections; empty sees every one.
    pub connections_claim: String,
    pub base_path: String,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    id_token_signing_alg_values_supported: Vec<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
}

pub struct Provider {
    cfg: Config,
    meta: Discovery,
    http: reqwest::Client,
}

impl Provider {
    /// Fails when the issuer cannot be reached: a server told to use single
    /// sign-on must not start without it.
    pub async fn discover(mut cfg: Config) -> Result<Self, String> {
        if cfg.role_claim.is_empty() {
            cfg.role_claim = "groups".into();
        }
        crate::install_crypto();
        let fail = |e: &dyn std::fmt::Display| format!("OIDC discovery at {}: {e}", cfg.issuer);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| fail(&e))?;
        let url = format!(
            "{}/.well-known/openid-configuration",
            cfg.issuer.trim_end_matches('/')
        );
        let meta: Discovery = get(&http, &url).await.map_err(|e| fail(&e))?;
        if meta.issuer != cfg.issuer {
            return Err(fail(&format!(
                "the provider calls itself {:?}",
                meta.issuer
            )));
        }
        Ok(Provider { cfg, meta, http })
    }

    fn redirect_url(&self, headers: &HeaderMap) -> String {
        if !self.cfg.redirect_url.is_empty() {
            return self.cfg.redirect_url.clone();
        }
        let scheme = if is_https(headers) { "https" } else { "http" };
        let host = match header(headers, "x-forwarded-host") {
            "" => host(headers),
            h => h,
        };
        format!("{scheme}://{host}{}/api/oidc/callback", self.cfg.base_path)
    }

    /// Exchanges the code for the ID token.
    async fn exchange(&self, code: &str, verifier: &str, redirect: &str) -> Result<String, String> {
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect),
            ("code_verifier", verifier),
        ];
        let methods = &self.meta.token_endpoint_auth_methods_supported;
        let in_body = !methods.is_empty() && !methods.iter().any(|m| m == "client_secret_basic");
        let mut req = self.http.post(&self.meta.token_endpoint);
        if in_body || self.cfg.client_secret.is_empty() {
            form.push(("client_id", &self.cfg.client_id));
            if !self.cfg.client_secret.is_empty() {
                form.push(("client_secret", &self.cfg.client_secret));
            }
        } else {
            let esc = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
            req = req.basic_auth(esc(&self.cfg.client_id), Some(esc(&self.cfg.client_secret)));
        }
        let form = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let res = req
            .header(names::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(names::ACCEPT, "application/json")
            .body(form)
            .send()
            .await
            .map_err(|e| format!("the code exchange failed: {e}"))?;
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("the code exchange failed: {status}: {body}"));
        }
        let doc: Value = serde_json::from_str(&body).unwrap_or_default();
        let token = doc["id_token"].as_str().map(str::to_string);
        token.ok_or_else(|| "the provider sent no ID token".into())
    }

    /// Checks signature, issuer, audience and lifetime, and answers the claims.
    async fn verify(&self, token: &str) -> Result<Value, String> {
        let keys: Keys = get(&self.http, &self.meta.jwks_uri).await?;
        let supported = &self.meta.id_token_signing_alg_values_supported;
        let claims = verify_signature(token, &keys.keys, supported)?;
        self.check_claims(&claims, now_ms() as f64)?;
        Ok(claims)
    }

    fn check_claims(&self, claims: &Value, now: f64) -> Result<(), String> {
        if claims["iss"].as_str() != Some(&self.meta.issuer) {
            return Err(format!("it was issued by {}", claims["iss"]));
        }
        let id = self.cfg.client_id.as_str();
        let for_us = match &claims["aud"] {
            Value::Array(list) => list.iter().any(|a| a.as_str() == Some(id)),
            aud => aud.as_str() == Some(id),
        };
        if !for_us {
            return Err(format!("it is meant for {}", claims["aud"]));
        }
        if claims["exp"].as_f64().is_none_or(|exp| exp * 1e3 <= now) {
            return Err("it has expired".into());
        }
        match &claims["nbf"] {
            Value::Null => Ok(()),
            nbf if nbf.as_f64().is_some_and(|t| t * 1e3 <= now + LEEWAY_MS) => Ok(()),
            _ => Err("it is not valid yet".into()),
        }
    }

    /// Maps the claims onto an identity, or says why the login is refused.
    fn identity(&self, claims: &Value) -> Result<Identity, String> {
        let name = ["preferred_username", "email", "sub"]
            .iter()
            .filter_map(|k| claims[k].as_str())
            .find(|s| !s.is_empty())
            .unwrap_or("");
        let values = claim_values(&claims[self.cfg.role_claim.as_str()]);
        let holds = |want: &[String]| values.iter().any(|v| want.contains(v));
        let role = if holds(&self.cfg.admin_values) {
            Role::Admin
        } else if self.cfg.allowed_values.is_empty() || holds(&self.cfg.allowed_values) {
            Role::Viewer
        } else {
            return Err(format!(
                "{name} is not in a group allowed in (claim {:?})",
                self.cfg.role_claim
            ));
        };
        let connections = match self.cfg.connections_claim.as_str() {
            "" => Vec::new(),
            // Without a value the account sees every connection, which only an
            // admin may.
            claim => match claim_values(&claims[claim]) {
                list if list.is_empty() && role != Role::Admin => {
                    return Err(format!("{name} has no connections (claim {claim:?})"));
                }
                list => list,
            },
        };
        Ok(Identity {
            name: name.into(),
            role,
            connections,
        })
    }
}

async fn get<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    url: &str,
) -> Result<T, String> {
    let res = http
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status());
    res.map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// A claim that is a string or a list of strings.
fn claim_values(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => split_list(&s.replace(' ', ",")),
        Value::Array(a) => {
            let strings = a.iter().filter_map(Value::as_str).filter(|s| !s.is_empty());
            strings.map(str::to_string).collect()
        }
        _ => Vec::new(),
    }
}

#[derive(Deserialize)]
struct Keys {
    keys: Vec<Key>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Key {
    kty: String,
    crv: String,
    kid: String,
    #[serde(rename = "use")]
    usage: String,
    n: String,
    e: String,
    x: String,
    y: String,
}

impl Key {
    /// Whether the key signed this. The algorithm must fit the key's type, so
    /// a token cannot choose how its key is read.
    fn verifies(&self, alg: &str, msg: &[u8], signature: &[u8]) -> bool {
        let part = |s: &str| B64.decode(s.trim_end_matches('=')).unwrap_or_default();
        let raw = |alg: &'static dyn sig::VerificationAlgorithm, key: Vec<u8>| {
            UnparsedPublicKey::new(alg, key)
                .verify(msg, signature)
                .is_ok()
        };
        let point = || [vec![4], part(&self.x), part(&self.y)].concat();
        let rsa: &'static sig::RsaParameters = match (self.kty.as_str(), alg, self.crv.as_str()) {
            ("RSA", "RS256", _) => &sig::RSA_PKCS1_2048_8192_SHA256,
            ("RSA", "RS384", _) => &sig::RSA_PKCS1_2048_8192_SHA384,
            ("RSA", "RS512", _) => &sig::RSA_PKCS1_2048_8192_SHA512,
            ("RSA", "PS256", _) => &sig::RSA_PSS_2048_8192_SHA256,
            ("RSA", "PS384", _) => &sig::RSA_PSS_2048_8192_SHA384,
            ("RSA", "PS512", _) => &sig::RSA_PSS_2048_8192_SHA512,
            ("EC", "ES256", "P-256") => return raw(&sig::ECDSA_P256_SHA256_FIXED, point()),
            ("EC", "ES384", "P-384") => return raw(&sig::ECDSA_P384_SHA384_FIXED, point()),
            ("OKP", "EdDSA", "Ed25519") => return raw(&sig::ED25519, part(&self.x)),
            _ => return false,
        };
        let key = RsaPublicKeyComponents {
            n: part(&self.n),
            e: part(&self.e),
        };
        key.verify(rsa, msg, signature).is_ok()
    }
}

fn verify_signature(token: &str, keys: &[Key], supported: &[String]) -> Result<Value, String> {
    #[derive(Deserialize)]
    struct Header {
        alg: String,
        #[serde(default)]
        kid: String,
    }
    let decode = |part: &str| B64.decode(part).map_err(|_| "it is malformed");
    let (signed, signature) = token.rsplit_once('.').ok_or("it is malformed")?;
    let (head, payload) = signed.split_once('.').ok_or("it is malformed")?;
    let head: Header = serde_json::from_slice(&decode(head)?).map_err(|e| e.to_string())?;
    let allowed = match supported {
        [] => head.alg == "RS256",
        list => list.contains(&head.alg),
    };
    if !allowed {
        return Err(format!(
            "it is signed with {}, which the provider does not announce",
            head.alg
        ));
    }
    let signature = decode(signature)?;
    let good = keys
        .iter()
        .filter(|k| k.usage != "enc" && (head.kid.is_empty() || k.kid == head.kid))
        .any(|k| k.verifies(&head.alg, signed.as_bytes(), &signature));
    if !good {
        return Err("no key of the provider matches its signature".into());
    }
    serde_json::from_slice(&decode(payload)?).map_err(|e| e.to_string())
}

fn redirect(to: &str) -> (StatusCode, [(names::HeaderName, String); 1]) {
    (StatusCode::FOUND, [(names::LOCATION, to.to_string())])
}

/// GET /api/oidc/login: off to the provider, with the state, the nonce and
/// the PKCE verifier in a short-lived cookie.
pub async fn login(State(app): State<Arc<App>>, headers: HeaderMap) -> ApiResult {
    let p = app
        .auth
        .oidc
        .as_ref()
        .ok_or_else(|| not_found("single sign-on is not configured"))?;
    let random = || hex::encode(rand::random::<[u8; 16]>());
    let (state, nonce, verifier) = (random(), random(), random() + &random());
    let mut url = url::Url::parse(&p.meta.authorization_endpoint).map_err(crate::http::internal)?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &p.cfg.client_id)
        .append_pair("redirect_uri", &p.redirect_url(&headers))
        .append_pair("scope", "openid profile email")
        .append_pair("state", &state)
        .append_pair("nonce", &nonce)
        .append_pair("code_challenge", &B64.encode(Sha256::digest(&verifier)))
        .append_pair("code_challenge_method", "S256");
    let flow = set_cookie(
        &headers,
        STATE_COOKIE,
        &format!("{state}.{nonce}.{verifier}"),
        FLOW_TTL,
    );
    Ok(([flow], redirect(url.as_str())).into_response())
}

/// GET /api/oidc/callback: back from the provider, on to the UI.
pub async fn callback(State(app): State<Arc<App>>, headers: HeaderMap, q: Params) -> ApiResult {
    let p = app
        .auth
        .oidc
        .as_ref()
        .ok_or_else(|| not_found("single sign-on is not configured"))?;
    let done = set_cookie(&headers, STATE_COOKIE, "", 0);
    Ok(match finish(p, &headers, &q).await {
        Ok(id) => {
            let session = app.auth.session_cookie(&headers, id);
            let mut res = redirect(&format!("{}/", p.cfg.base_path)).into_response();
            for (name, value) in [done, session] {
                res.headers_mut()
                    .append(name, value.parse().expect("a cookie is ASCII"));
            }
            res
        }
        Err((status, msg)) => fail(status, done, &msg),
    })
}

fn fail(status: StatusCode, done: (names::HeaderName, String), msg: &str) -> Response {
    (status, [done], format!("Sign-in failed: {msg}\n")).into_response()
}

async fn finish(
    p: &Provider,
    headers: &HeaderMap,
    q: &Params,
) -> Result<Identity, (StatusCode, String)> {
    let refused = |msg: String| (StatusCode::UNAUTHORIZED, msg);
    if !q.get("error").is_empty() {
        return Err(refused(format!(
            "{}: {}",
            q.get("error"),
            q.get("error_description")
        )));
    }
    let flow = cookie(headers, STATE_COOKIE).ok_or((
        StatusCode::BAD_REQUEST,
        "the sign-in took too long or started in another browser; start it again".to_string(),
    ))?;
    let parts: Vec<_> = flow.split('.').collect();
    let &[state, nonce, verifier] = &parts[..] else {
        return Err((
            StatusCode::BAD_REQUEST,
            "the state does not match; start the sign-in again".into(),
        ));
    };
    if state != q.get("state") {
        return Err((
            StatusCode::BAD_REQUEST,
            "the state does not match; start the sign-in again".into(),
        ));
    }
    let token = p
        .exchange(q.get("code"), verifier, &p.redirect_url(headers))
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    let claims = p
        .verify(&token)
        .await
        .map_err(|e| refused(format!("the ID token does not verify: {e}")))?;
    if claims["nonce"].as_str() != Some(nonce) {
        return Err(refused("the nonce does not match".into()));
    }
    p.identity(&claims).map_err(|e| (StatusCode::FORBIDDEN, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::json;

    fn provider(cfg: Config) -> Provider {
        crate::install_crypto();
        Provider {
            meta: Discovery {
                issuer: "https://idp".into(),
                authorization_endpoint: String::new(),
                token_endpoint: String::new(),
                jwks_uri: String::new(),
                id_token_signing_alg_values_supported: vec![],
                token_endpoint_auth_methods_supported: vec![],
            },
            cfg,
            http: reqwest::Client::new(),
        }
    }

    #[test]
    fn signatures_and_algorithms() {
        let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let keys = [Key {
            kty: "OKP".into(),
            crv: "Ed25519".into(),
            kid: "k1".into(),
            x: B64.encode(pair.public_key()),
            ..Default::default()
        }];
        let sign = |head: Value| {
            let signed = format!(
                "{}.{}",
                B64.encode(head.to_string()),
                B64.encode(r#"{"sub":"x"}"#)
            );
            let s = B64.encode(pair.sign(signed.as_bytes()));
            format!("{signed}.{s}")
        };
        let eddsa = ["EdDSA".to_string()];
        let good = sign(json!({"alg":"EdDSA","kid":"k1"}));
        assert_eq!(verify_signature(&good, &keys, &eddsa).unwrap()["sub"], "x");
        assert!(
            verify_signature(&good, &keys, &[]).is_err(),
            "only RS256 unless announced"
        );
        assert!(verify_signature(&sign(json!({"alg":"EdDSA","kid":"k2"})), &keys, &eddsa).is_err());
        let all = ["none", "HS256", "RS256", "ES256"].map(String::from);
        for alg in &all {
            assert!(
                verify_signature(&sign(json!({"alg":alg,"kid":"k1"})), &keys, &all).is_err(),
                "{alg}"
            );
        }
        let forged = good.replace(&B64.encode(r#"{"sub":"x"}"#), &B64.encode(r#"{"sub":"y"}"#));
        assert!(verify_signature(&forged, &keys, &eddsa).is_err());
        assert!(verify_signature("a.b", &keys, &eddsa).is_err());
    }

    #[test]
    fn claims() {
        let p = provider(Config {
            client_id: "ne".into(),
            ..Default::default()
        });
        let check = |c: Value| p.check_claims(&c, 1_000_000.0).is_ok();
        assert!(check(json!({"iss":"https://idp","aud":"ne","exp":1001})));
        assert!(check(
            json!({"iss":"https://idp","aud":["x","ne"],"exp":1001,"nbf":1100})
        ));
        assert!(!check(json!({"iss":"https://evil","aud":"ne","exp":1001})));
        assert!(!check(
            json!({"iss":"https://idp","aud":"other","exp":1001})
        ));
        assert!(!check(json!({"iss":"https://idp","aud":"ne","exp":1000})));
        assert!(!check(json!({"iss":"https://idp","aud":"ne"})));
        assert!(!check(
            json!({"iss":"https://idp","aud":"ne","exp":1001,"nbf":2000})
        ));
        assert!(!check(
            json!({"iss":"https://idp","aud":"ne","exp":1001,"nbf":"soon"})
        ));
    }

    #[test]
    fn roles_from_groups() {
        let p = provider(Config {
            role_claim: "groups".into(),
            admin_values: vec!["ops".into()],
            allowed_values: vec!["plant".into()],
            connections_claim: "conns".into(),
            ..Default::default()
        });
        let id = p
            .identity(&json!({"email":"a@b","sub":"1","groups":["ops"],"conns":"x y"}))
            .unwrap();
        assert_eq!((id.name.as_str(), id.role), ("a@b", Role::Admin));
        assert_eq!(id.connections, ["x", "y"]);
        assert_eq!(
            p.identity(&json!({"sub":"1","groups":"plant","conns":["x"]}))
                .unwrap()
                .role,
            Role::Viewer
        );
        assert!(
            p.identity(&json!({"sub":"1","groups":["other"],"conns":"x"}))
                .is_err()
        );
        for conns in [json!(null), json!([]), json!("")] {
            assert!(
                p.identity(&json!({"sub":"1","groups":["plant"],"conns":conns}))
                    .is_err()
            );
        }
    }
}
