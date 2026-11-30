/*
 * Copyright 2025 Security Union LLC
 *
 * Licensed under either of
 *
 * * Apache License, Version 2.0
 *   (http://www.apache.org/licenses/LICENSE-2.0)
 * * MIT license
 *   (http://opensource.org/licenses/MIT)
 *
 * at your option.
 */

//! A local OIDC issuer for the browser-login tests.
//!
//! It serves a JWKS, a token endpoint and a UserInfo endpoint on a random
//! loopback port. The token endpoint signs an RS256 ID token from the claims
//! the test set, adding `iss`, `aud`, `exp` and the `nonce`. The mock never
//! sees the nonce `/login` generated, so the tests send it back as the
//! authorization `code` and the mock copies the code into the token.
//!
//! Lives in a directory so cargo doesn't build it as a test target of its own.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::Body;
use axum::extract::{Form, State};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use http_body_util::BodyExt;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use meeting_api::config::{OAuthConfig, OAuthProviders};
use meeting_api::db::DbPool;
use meeting_api::oauth::JwksCaches;
use meeting_api::state::AppState;
use meeting_api::token::decode_session_token;
use rsa::pkcs8::EncodePrivateKey;
use rsa::traits::PublicKeyParts;
use rsa::RsaPrivateKey;
use serde_json::{json, Value};
use tower::ServiceExt;
use url::form_urlencoded;

use crate::test_helpers::{build_app_with_state, build_state, TEST_JWT_SECRET, TEST_UI_ORIGIN};

pub const MOCK_CLIENT_ID: &str = "test-client";
pub const MOCK_KID: &str = "mock-kid";
pub const GOOGLE_ISSUER: &str = "https://accounts.google.com";

struct SigningKey {
    encoding: EncodingKey,
    n: String,
    e: String,
}

/// One RSA key per test binary: generating it takes a while in debug builds.
fn signing_key() -> &'static SigningKey {
    static KEY: OnceLock<SigningKey> = OnceLock::new();
    KEY.get_or_init(|| {
        let private = RsaPrivateKey::new(&mut rand::thread_rng(), 2048).expect("RSA key");
        let pem = private
            .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
            .expect("PKCS#8");
        let public = private.to_public_key();
        SigningKey {
            encoding: EncodingKey::from_rsa_pem(pem.as_bytes()).expect("encoding key"),
            n: URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
            e: URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
        }
    })
}

#[derive(Clone, Default)]
struct Behaviour {
    /// Claims of the next ID token; `iss`, `aud`, `exp` and `nonce` are
    /// added unless the test set them.
    claims: Value,
    /// Body of `GET /userinfo`; `None` answers 404.
    userinfo: Option<Value>,
    /// Hand back an unsigned token instead of a signed one.
    unsigned: bool,
    /// UserInfo accepts the request and never answers.
    userinfo_stalls: bool,
}

#[derive(Clone)]
struct MockState {
    issuer: String,
    behaviour: Arc<Mutex<Behaviour>>,
    userinfo_calls: Arc<AtomicUsize>,
}

/// A running mock issuer.
#[derive(Clone)]
pub struct MockIdp {
    pub issuer: String,
    pub base_url: String,
    state: MockState,
}

impl MockIdp {
    /// Start an issuer whose `iss` is `issuer`.
    pub async fn start(issuer: &str) -> Self {
        // Make the key now: a 2048-bit keygen in a debug build takes
        // seconds, and inside the first token request it would eat the
        // short client timeouts some tests set.
        signing_key();
        let state = MockState {
            issuer: issuer.to_string(),
            behaviour: Arc::new(Mutex::new(Behaviour {
                claims: json!({
                    "sub": "mock-subject",
                    "email": "alice@example.com",
                    "email_verified": true,
                    "name": "Alice Example",
                }),
                ..Behaviour::default()
            })),
            userinfo_calls: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/token", post(token))
            .route("/jwks", get(jwks))
            .route("/userinfo", get(userinfo))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            issuer: issuer.to_string(),
            base_url: format!("http://{addr}"),
            state,
        }
    }

    pub fn token_url(&self) -> String {
        format!("{}/token", self.base_url)
    }

    pub fn jwks_url(&self) -> String {
        format!("{}/jwks", self.base_url)
    }

    pub fn userinfo_url(&self) -> String {
        format!("{}/userinfo", self.base_url)
    }

    /// Replace the claims of every following ID token.
    pub fn set_claims(&self, claims: Value) {
        self.state.behaviour.lock().unwrap().claims = claims;
    }

    pub fn set_userinfo(&self, body: Option<Value>) {
        self.state.behaviour.lock().unwrap().userinfo = body;
    }

    /// Make UserInfo hang: it counts the call, then never responds.
    pub fn set_userinfo_stalls(&self, stalls: bool) {
        self.state.behaviour.lock().unwrap().userinfo_stalls = stalls;
    }

    pub fn set_unsigned(&self, unsigned: bool) {
        self.state.behaviour.lock().unwrap().unsigned = unsigned;
    }

    pub fn userinfo_calls(&self) -> usize {
        self.state.userinfo_calls.load(Ordering::SeqCst)
    }

    /// The `OAuthConfig` a deployment pointing at this issuer would load.
    pub fn oauth_config(&self, provider_name: &str) -> OAuthConfig {
        OAuthConfig {
            provider_name: provider_name.to_string(),
            display_name: provider_name.to_string(),
            env_prefix: "OAUTH_".to_string(),
            prompt: None,
            authoritative_domains: Vec::new(),
            client_id: MOCK_CLIENT_ID.to_string(),
            client_secret: None,
            redirect_url: "http://localhost:8081/login/callback".to_string(),
            issuer: self.issuer.clone(),
            auth_url: "https://idp.example/authorize".to_string(),
            token_url: self.token_url(),
            jwks_url: Some(self.jwks_url()),
            userinfo_url: None,
            scopes: "openid email profile".to_string(),
            after_login_url: TEST_UI_ORIGIN.to_string(),
            allowed_redirect_urls: Vec::new(),
            assume_email_verified: false,
            http: meeting_api::oauth::idp_http_client(),
        }
    }

    /// Test state with OAuth pointed at this issuer and its JWKS.
    pub fn state(&self, pool: &DbPool, provider_name: &str) -> AppState {
        self.state_with(pool, self.oauth_config(provider_name))
    }

    pub fn state_with(&self, pool: &DbPool, oauth: OAuthConfig) -> AppState {
        state_with_providers(pool, vec![oauth], None)
    }
}

/// Test state with several providers, in this order, each verified with
/// its own JWKS cache.
pub fn state_with_providers(
    pool: &DbPool,
    providers: Vec<OAuthConfig>,
    legacy_issuer: Option<String>,
) -> AppState {
    let providers = OAuthProviders::new(providers, legacy_issuer).expect("valid providers");
    let mut state = build_state(pool.clone());
    state.jwks_cache = Some(Arc::new(JwksCaches::for_providers(&providers)));
    state.oauth = Some(Arc::new(providers));
    state
}

// ---------------------------------------------------------------------------
// Driving a login through meeting-api
// ---------------------------------------------------------------------------

/// What one `/login` produced.
pub struct Started {
    /// The OAuth `state` sent to the IdP.
    pub csrf_state: String,
    /// The nonce sent to the IdP; pass it as the `code` so the mock signs it.
    pub nonce: String,
    /// `name=value` of the pre-login cookie, ready for a `Cookie` header.
    pub cookie: String,
    /// The full `Set-Cookie` line.
    pub set_cookie: String,
}

pub async fn send(state: &AppState, req: Request<Body>) -> Response {
    build_app_with_state(state.clone())
        .oneshot(req)
        .await
        .unwrap()
}

pub fn set_cookies(resp: &Response) -> Vec<String> {
    resp.headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect()
}

pub fn location(resp: &Response) -> String {
    resp.headers()
        .get("location")
        .expect("Location")
        .to_str()
        .unwrap()
        .to_string()
}

pub async fn body_text(resp: Response) -> String {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

pub async fn start_login(
    state: &AppState,
    return_to: Option<&str>,
    cookie: Option<&str>,
) -> Started {
    start_login_with(state, None, return_to, cookie).await
}

/// `/login` with a `provider` parameter when given.
pub async fn start_login_with(
    state: &AppState,
    provider: Option<&str>,
    return_to: Option<&str>,
    cookie: Option<&str>,
) -> Started {
    let mut query = form_urlencoded::Serializer::new(String::new());
    if let Some(provider) = provider {
        query.append_pair("provider", provider);
    }
    if let Some(target) = return_to {
        query.append_pair("returnTo", target);
    }
    let query = query.finish();
    let uri = if query.is_empty() {
        "/login".to_string()
    } else {
        format!("/login?{query}")
    };
    let mut req = Request::builder().uri(uri);
    if let Some(cookie) = cookie {
        req = req.header("cookie", cookie);
    }
    let resp = send(state, req.body(Body::empty()).unwrap()).await;
    assert!(resp.status().is_redirection(), "{}", resp.status());
    let idp = url::Url::parse(&location(&resp)).unwrap();
    let param = |name: &str| {
        idp.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
            .unwrap_or_else(|| panic!("{name} sent to the IdP"))
    };
    let set_cookie = set_cookies(&resp)
        .into_iter()
        .find(|c| c.contains("-login="))
        .expect("pre-login cookie");
    let cookie = set_cookie.split(';').next().unwrap().to_string();
    Started {
        csrf_state: param("state"),
        nonce: param("nonce"),
        cookie,
        set_cookie,
    }
}

pub async fn finish_login(
    state: &AppState,
    csrf_state: &str,
    code: &str,
    cookie: Option<&str>,
) -> Response {
    finish_login_with(state, csrf_state, code, cookie, &[], &[]).await
}

/// The callback with extra query parameters and request headers.
pub async fn finish_login_with(
    state: &AppState,
    csrf_state: &str,
    code: &str,
    cookie: Option<&str>,
    extra_query: &[(&str, &str)],
    headers: &[(&str, &str)],
) -> Response {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query
        .append_pair("state", csrf_state)
        .append_pair("code", code);
    for (key, value) in extra_query {
        query.append_pair(key, value);
    }
    let query = query.finish();
    let mut req = Request::builder().uri(format!("/login/callback?{query}"));
    if let Some(cookie) = cookie {
        req = req.header("cookie", cookie);
    }
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    send(state, req.body(Body::empty()).unwrap()).await
}

/// A whole login with `provider`, in one browser.
pub async fn sign_in_with(state: &AppState, provider: &str) -> Response {
    let started = start_login_with(state, Some(provider), None, None).await;
    finish_login(
        state,
        &started.csrf_state,
        &started.nonce,
        Some(&started.cookie),
    )
    .await
}

/// A whole login in one browser: `/login`, then the callback with its cookie.
pub async fn sign_in(state: &AppState) -> Response {
    let started = start_login(state, None, None).await;
    finish_login(
        state,
        &started.csrf_state,
        &started.nonce,
        Some(&started.cookie),
    )
    .await
}

/// The session JWT the response set, if any.
pub fn session_jwt(resp: &Response) -> Option<String> {
    set_cookies(resp).into_iter().find_map(|c| {
        c.strip_prefix("session=")
            .and_then(|rest| rest.split(';').next())
            .filter(|jwt| !jwt.is_empty())
            .map(str::to_string)
    })
}

/// The `sub` of the session the response set; panics if there is none.
pub fn session_sub(resp: &Response) -> String {
    let jwt = session_jwt(resp).expect("session cookie set");
    decode_session_token(TEST_JWT_SECRET, &jwt)
        .expect("session JWT verifies")
        .sub
}

// ---------------------------------------------------------------------------
// Mock endpoints
// ---------------------------------------------------------------------------

async fn token(
    State(state): State<MockState>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let behaviour = state.behaviour.lock().unwrap().clone();
    let mut claims = behaviour.claims;
    let object = claims.as_object_mut().expect("claims are a JSON object");
    let now = chrono::Utc::now().timestamp();
    object
        .entry("iss")
        .or_insert_with(|| Value::String(state.issuer.clone()));
    object
        .entry("aud")
        .or_insert_with(|| Value::String(MOCK_CLIENT_ID.to_string()));
    object.entry("exp").or_insert_with(|| json!(now + 300));
    object.entry("iat").or_insert_with(|| json!(now));
    if let Some(code) = form.get("code") {
        object
            .entry("nonce")
            .or_insert_with(|| Value::String(code.clone()));
    }
    let id_token = if behaviour.unsigned {
        format!(
            "{}.{}.sig",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        )
    } else {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(MOCK_KID.to_string());
        encode(&header, &claims, &signing_key().encoding).expect("sign ID token")
    };
    Json(json!({
        "access_token": "idp-access-token",
        "refresh_token": "idp-refresh-token",
        "token_type": "Bearer",
        "id_token": id_token,
    }))
    .into_response()
}

async fn jwks() -> Json<Value> {
    let key = signing_key();
    Json(json!({
        "keys": [{
            "kty": "RSA",
            "kid": MOCK_KID,
            "alg": "RS256",
            "use": "sig",
            "n": key.n,
            "e": key.e,
        }]
    }))
}

async fn userinfo(State(state): State<MockState>) -> Response {
    state.userinfo_calls.fetch_add(1, Ordering::SeqCst);
    let (stalls, body) = {
        let behaviour = state.behaviour.lock().unwrap();
        (behaviour.userinfo_stalls, behaviour.userinfo.clone())
    };
    if stalls {
        std::future::pending::<()>().await;
    }
    match body {
        Some(body) => Json(body).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
