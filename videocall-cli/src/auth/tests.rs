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
 *
 * Unless you explicitly state otherwise, any contribution intentionally
 * submitted for inclusion in the work by you, as defined in the Apache-2.0
 * license, shall be dual licensed as above, without any additional terms or
 * conditions.
 */

use super::*;
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use secrecy::ExposeSecret;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use videocall_meeting_client::device_session::DeviceKey;
use videocall_meeting_types::device::{base64url_decode, code_challenge_s256};

const OLD_ID: &str = "oLdDeViCe0123456789abc";
const NEW_ID: &str = "nEwDeViCe0123456789abc";

fn origin(s: &str) -> Result<ApiOrigin, AuthError> {
    ApiOrigin::from_url(&Url::parse(s).unwrap())
}

#[test]
fn input_checks() {
    assert_eq!(
        origin("https://API.example.com:443/").unwrap().as_str(),
        "https://api.example.com"
    );
    assert!(origin("http://localhost:8081").is_ok() && origin("http://127.0.0.1:8081").is_ok());
    for bad in [
        "http://api.example.com",
        "https://a.example/api",
        "https://u:p@a.example",
        "https://a.example?x=1",
        "ftp://a.example",
    ] {
        assert!(origin(bad).is_err(), "{bad}");
    }

    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.to_string())
        }
    };
    assert!(browser_expected(env(&[]), "macos"));
    assert!(!browser_expected(env(&[]), "linux"));
    assert!(browser_expected(env(&[("DISPLAY", ":0")]), "linux"));
    assert!(!browser_expected(
        env(&[("DISPLAY", ":0"), ("SSH_CONNECTION", "x")]),
        "linux"
    ));

    assert_eq!(
        device_name(None, "my host;\u{202e}x").unwrap(),
        "videocall-cli on myhostx"
    );
    assert_eq!(
        device_name(None, &"a".repeat(200)).unwrap().len(),
        DEVICE_NAME_MAX_LEN
    );
    assert_eq!(
        device_name(Some("  Kitchen Pi (2) "), "h").unwrap(),
        "Kitchen Pi (2)"
    );
    assert!(device_name(Some("caf\u{e9}"), "h").is_err());

    let api = origin("https://api.example.com").unwrap();
    assert!(check_authorize_url("https://api.example.com/cli/authorize?x=1", &api).is_ok());
    for bad in [
        "https://evil.example.com/x",
        "http://api.example.com/x",
        "https://api.example.com:8443/x",
        "javascript:alert(1)",
    ] {
        assert!(check_authorize_url(bad, &api).is_err(), "{bad}");
    }

    assert_eq!(
        parse_pasted_code("  abc_DEF-1 \r\n")
            .unwrap()
            .expose_secret(),
        "abc_DEF-1"
    );
    for bad in [
        "\n".to_string(),
        "has space".into(),
        "caf\u{e9}".into(),
        "x".repeat(257),
    ] {
        assert!(parse_pasted_code(&bad).is_err(), "{bad:?}");
    }

    let rejected = exchange_error(ApiError::Device {
        status: 400,
        error: "invalid_grant".into(),
        error_description: String::new(),
    });
    assert!(rejected.to_string().contains("Check the browser page"));
}

// A minimal meeting-api whose `Date` is `skew` seconds ahead of ours.

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    iat: Option<i64>,
    kid: Option<String>,
    body: Value,
}

struct Mock {
    api: ApiOrigin,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Mock {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn find(&self, method: &str) -> Option<(usize, Seen)> {
        self.seen()
            .into_iter()
            .enumerate()
            .find(|(_, s)| s.method == method)
    }
}

fn jwt_part(head: &str, part: usize) -> Option<Value> {
    let token = head
        .lines()
        .find_map(|l| l.strip_prefix("authorization: Bearer "))?;
    serde_json::from_slice(&base64url_decode(token.split('.').nth(part)?)?).ok()
}

async fn mock(
    skew: i64,
    handler: impl Fn(&Seen, i64) -> (u16, Value) + Send + Sync + 'static,
) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = origin(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (log, handler) = (seen.clone(), Arc::new(handler));
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (log, handler) = (log.clone(), handler.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let (head, body) = loop {
                    let mut chunk = [0u8; 4096];
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some(end) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let len = text[..end]
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
                        .unwrap_or(0usize);
                    if buf.len() >= end + 4 + len {
                        break (
                            text[..end].to_string(),
                            text[end + 4..end + 4 + len].to_string(),
                        );
                    }
                };
                let mut words = head.split_whitespace();
                let seen = Seen {
                    method: words.next().unwrap_or_default().into(),
                    path: words.next().unwrap_or_default().into(),
                    iat: jwt_part(&head, 1).and_then(|c| c["iat"].as_i64()),
                    kid: jwt_part(&head, 0).and_then(|h| h["kid"].as_str().map(String::from)),
                    body: serde_json::from_str(&body).unwrap_or(Value::Null),
                };
                log.lock().unwrap().push(seen.clone());
                let server_now = videocall_meeting_client::device_session::local_now() + skew;
                let (status, body) = handler(&seen, server_now);
                let body = if body.is_null() {
                    String::new()
                } else {
                    body.to_string()
                };
                let date =
                    httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(server_now as u64));
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nDate: {date}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    Mock { api, seen }
}

/// The server's rule: more than 60 s off its clock is rejected.
fn fresh(iat: Option<i64>, server_now: i64) -> bool {
    iat.is_some_and(|iat| (iat - server_now).abs() <= 60)
}

fn ctx_with(
    tmp: &tempfile::TempDir,
    open: impl Fn(&str, bool) -> bool + Send + Sync + 'static,
    pasted: &'static str,
) -> Ctx {
    Ctx {
        store: Store::with_dir(tmp.path().join("videocall")),
        http: reqwest::Client::new(),
        clock: Box::leak(Box::new(Clock::new(|_| {}))),
        show_url: Arc::new(open),
        read_code: Arc::new(move || Ok(format!("{pasted}\n"))),
    }
}

fn save_device(ctx: &Ctx, api: &ApiOrigin, device_id: &str) -> DeviceKey {
    let key = DeviceKey::generate().unwrap();
    let device = StoredDevice {
        origin: api.as_str().into(),
        device_id: device_id.into(),
        fingerprint: key.fingerprint(),
        name: "old".into(),
        user_id: "u".into(),
        user_name: "U".into(),
        private_key: key.seed_b64(),
    };
    ctx.store.save(&device).unwrap();
    key
}

#[tokio::test]
async fn a_401_is_retried_once_only_if_the_clock_explains_it() {
    let me = json!({
        "device_id": OLD_ID, "name": "n", "fingerprint": "f", "user_id": "u", "user_name": "U",
        "created_at": 0, "last_used_at": 0, "idle_expires_at": 0, "abs_expires_at": 0,
    });
    // (server skew, server accepts fresh tokens?, expected signed requests, ok?)
    for (skew, accepts, signed, ok) in [
        (3600, true, 2, true),
        (3600, false, 2, false),
        (0, false, 1, false),
    ] {
        let me = me.clone();
        let server = mock(skew, move |seen, now| {
            match accepts && fresh(seen.iat, now) {
                true => (200, me.clone()),
                false => (401, Value::Null),
            }
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ctx_with(&tmp, |_, _| false, "");
        save_device(&ctx, &server.api, OLD_ID);
        let (device, _) = ctx.store.load(server.api.as_str()).unwrap().unwrap();
        let creds = Credentials::new(&device, &ctx).unwrap();
        let result = creds
            .call(|client| async move { client.device_me().await })
            .await;
        assert_eq!(result.is_ok(), ok, "skew {skew}: {result:?}");
        if !ok {
            assert!(matches!(result, Err(AuthError::DeviceRevoked)));
        }
        assert_eq!(
            server.seen().iter().filter(|s| s.iat.is_some()).count(),
            signed,
            "skew {skew}"
        );
    }
}

#[tokio::test]
async fn logout_deletes_locally_even_if_the_server_refuses_or_is_gone() {
    let server = mock(0, |_, _| (401, Value::Null)).await;
    let tmp = tempfile::tempdir().unwrap();
    let ctx = ctx_with(&tmp, |_, _| false, "");
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let gone = origin(&format!("http://127.0.0.1:{port}")).unwrap();
    for api in [&server.api, &gone] {
        save_device(&ctx, api, OLD_ID);
        let message = logout(&ctx, api).await.unwrap();
        assert!(message.starts_with("Logged out of"), "{message}");
        assert!(ctx.store.load(api.as_str()).unwrap().is_none());
        let again = logout(&ctx, api).await.unwrap();
        assert!(again.starts_with("No key for"), "{again}");
    }
    assert_eq!(
        server.find("DELETE").unwrap().1.kid.as_deref(),
        Some(OLD_ID)
    );
}

fn registration_claims(body: &Value) -> Value {
    let jws = body["registration"].as_str().unwrap();
    serde_json::from_slice(&base64url_decode(jws.split('.').nth(1).unwrap()).unwrap()).unwrap()
}

/// Login meeting-api, an hour ahead; accepts `code`, optionally with a wrong fingerprint.
async fn login_server(code: &'static str, wrong_fingerprint: bool) -> Mock {
    mock(3600, move |seen, now| match (seen.method.as_str(), seen.path.as_str()) {
        ("POST", "/api/v1/devices") => {
            let claims = registration_claims(&seen.body);
            if seen.body["code"] != code || !fresh(claims["iat"].as_i64(), now) {
                return (400, json!({"error": "invalid_grant", "error_description": "x"}));
            }
            let pk = base64url_decode(claims["public_key"].as_str().unwrap()).unwrap();
            let fingerprint = match wrong_fingerprint {
                true => "0000-0000-0000-0000".to_string(),
                false => videocall_meeting_types::device::fingerprint(&pk),
            };
            let body = json!({
                "device_id": NEW_ID, "fingerprint": fingerprint, "name": claims["name"], "user_id": "u",
                "user_name": "U", "idle_expires_at": 0, "abs_expires_at": 0,
            });
            (201, body)
        }
        ("DELETE", "/api/v1/devices/me") if fresh(seen.iat, now) => (204, Value::Null),
        _ => (404, json!({})),
    })
    .await
}

fn query(url: &str, key: &str) -> String {
    Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == key)
        .unwrap()
        .1
        .into_owned()
}

fn browser(
    then: impl Fn(&str) + Send + Sync + 'static,
) -> (
    Arc<Mutex<String>>,
    impl Fn(&str, bool) -> bool + Send + Sync,
) {
    let slot = Arc::new(Mutex::new(String::new()));
    let sink = slot.clone();
    (slot, move |url: &str, _| {
        *sink.lock().unwrap() = url.to_string();
        then(url);
        true
    })
}

fn check_login(server: &Mock, ctx: &Ctx, url: &str, redirect_uri: &str) {
    assert!(url.starts_with(&format!("{}/cli/authorize?", server.api.as_str())));
    let (_, post) = server.find("POST").expect("exchange sent");
    assert!(post.iat.is_none(), "the exchange is unauthenticated");
    assert_eq!(post.body["redirect_uri"], redirect_uri);
    assert_eq!(query(url, "redirect_uri"), redirect_uri);
    let verifier = post.body["code_verifier"].as_str().unwrap();
    assert_eq!(code_challenge_s256(verifier), query(url, "code_challenge"));
    let claims = registration_claims(&post.body);
    assert_eq!(claims["aud"], server.api.as_str());
    assert_eq!(claims["name"], query(url, "device_name"));

    let (device, _) = ctx.store.load(server.api.as_str()).unwrap().unwrap();
    assert_eq!(device.device_id, NEW_ID);
    let key = DeviceKey::from_seed_b64(&device.private_key).unwrap();
    assert_eq!(key.public_key_b64(), query(url, "public_key"));
    assert_eq!(claims["public_key"], query(url, "public_key"));
}

#[tokio::test]
async fn remote_login_fixes_the_clock_saves_then_revokes_the_old_device() {
    let server = login_server("pasted-code", false).await;
    let tmp = tempfile::tempdir().unwrap();
    let (url, open) = browser(|_| {});
    let ctx = ctx_with(&tmp, open, "  pasted-code  ");
    save_device(&ctx, &server.api, OLD_ID);

    login_with(&ctx, &server.api, "Garage Pi", true)
        .await
        .unwrap();

    check_login(&server, &ctx, &url.lock().unwrap(), CLI_REMOTE_REDIRECT_URI);
    assert_eq!(
        server.seen()[0].path,
        "/version",
        "clock checked before signing"
    );
    let (post, _) = server.find("POST").unwrap();
    let (delete, revoke) = server.find("DELETE").expect("old device revoked");
    assert!(post < delete && revoke.kid.as_deref() == Some(OLD_ID));
}

#[tokio::test]
async fn loopback_login_receives_the_code_on_the_callback() {
    let server = login_server("loopback-code", false).await;
    let tmp = tempfile::tempdir().unwrap();
    // Do what the app does after approval: navigate to the callback.
    let (url, open) = browser(|authorize| {
        let port = Url::parse(&query(authorize, "redirect_uri"))
            .unwrap()
            .port()
            .unwrap();
        let state = query(authorize, "state");
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(
                stream,
                "GET /callback?code=loopback-code&state={state} HTTP/1.1\r\n\r\n"
            )
            .unwrap();
            let _ = stream.read_to_string(&mut String::new());
        });
    });
    let ctx = ctx_with(&tmp, open, "");

    login_with(&ctx, &server.api, "Laptop", false)
        .await
        .unwrap();

    let url = url.lock().unwrap().clone();
    let redirect = query(&url, "redirect_uri");
    assert!(redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"));
    check_login(&server, &ctx, &url, &redirect);
}

#[tokio::test]
async fn a_failed_login_saves_and_revokes_nothing() {
    // Wrong code, wrong fingerprint, and a store that can't be written (its
    // parent is a file): the last one revokes the new device, nothing else.
    for (code, wrong_fingerprint, broken_store) in [
        ("other", false, false),
        ("code", true, false),
        ("code", false, true),
    ] {
        let server = login_server(code, wrong_fingerprint).await;
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = ctx_with(&tmp, |_, _| false, "code");
        let old = save_device(&ctx, &server.api, OLD_ID);
        if broken_store {
            std::fs::write(tmp.path().join("file"), b"").unwrap();
            ctx.store = Store::with_dir(tmp.path().join("file").join("videocall"));
        }

        let err = login_with(&ctx, &server.api, "n", true).await.unwrap_err();

        let revoked = server.find("DELETE").map(|(_, s)| s.kid);
        if broken_store {
            assert!(matches!(err, AuthError::Store(_)), "{err}");
            assert_eq!(revoked, Some(Some(NEW_ID.to_string())));
        } else {
            assert!(matches!(err, AuthError::Login(_)), "{err}");
            assert_eq!(revoked, None);
            let (device, _) = ctx.store.load(server.api.as_str()).unwrap().unwrap();
            assert_eq!(
                device.private_key.expose_secret(),
                old.seed_b64().expose_secret()
            );
        }
    }
}

// Keychain doubles and the key store choice.

const FILE_ID: &str = "fIlEdEvIcE0123456789abc";

/// A keychain in memory.
#[derive(Default)]
struct FakeKeychain {
    items: Mutex<std::collections::HashMap<String, String>>,
}

impl FakeKeychain {
    fn has(&self, account: &str) -> bool {
        self.items.lock().unwrap().contains_key(account)
    }
}

impl store::Keychain for FakeKeychain {
    fn get(&self, account: &str) -> Result<Option<String>, StoreError> {
        Ok(self.items.lock().unwrap().get(account).cloned())
    }

    fn set(&self, account: &str, value: &str) -> Result<(), StoreError> {
        self.items
            .lock()
            .unwrap()
            .insert(account.into(), value.into());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), StoreError> {
        self.items.lock().unwrap().remove(account);
        Ok(())
    }
}

/// A keychain that fails the test on any call, and counts them in case a
/// panic is caught somewhere.
#[derive(Default)]
struct ForbiddenKeychain {
    calls: std::sync::atomic::AtomicUsize,
}

impl ForbiddenKeychain {
    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn called(&self, method: &str) -> ! {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        panic!("file mode called Keychain::{method}");
    }
}

impl store::Keychain for ForbiddenKeychain {
    fn get(&self, _: &str) -> Result<Option<String>, StoreError> {
        self.called("get")
    }

    fn set(&self, _: &str, _: &str) -> Result<(), StoreError> {
        self.called("set")
    }

    fn delete(&self, _: &str) -> Result<(), StoreError> {
        self.called("delete")
    }
}

fn as_keychain<K: store::Keychain + 'static>(
    keychain: &Arc<K>,
) -> Option<Arc<dyn store::Keychain>> {
    Some(keychain.clone() as Arc<dyn store::Keychain>)
}

/// A config directory opened the way `ConfigDir::locate` does: `dir` as
/// `VIDEOCALL_CONFIG_DIR`, or `<tmp>/home/.videocall` when `None`.
fn config_dir(tmp: &tempfile::TempDir, dir: Option<std::path::PathBuf>) -> ConfigDir {
    let env = move |key: &str| match key {
        store::CONFIG_DIR_ENV => dir.as_ref().map(|d| d.display().to_string()),
        _ => None,
    };
    ConfigDir::from_env(env, Some(tmp.path().join("home"))).unwrap()
}

fn ctx_over(tmp: &tempfile::TempDir, store: Store) -> Ctx {
    let mut ctx = ctx_with(tmp, |_, _| false, "pasted-code");
    ctx.store = store;
    ctx
}

/// A keychain-mode context in `dir` (see [`config_dir`]).
fn keychain_mode(
    tmp: &tempfile::TempDir,
    keychain: &Arc<FakeKeychain>,
    dir: Option<std::path::PathBuf>,
) -> Ctx {
    let store = config_dir(tmp, dir)
        .store(KeyStore::Keychain, true, "test", as_keychain(keychain))
        .unwrap();
    ctx_over(tmp, store)
}

fn revoked_kids(server: &Mock) -> Vec<String> {
    server
        .seen()
        .into_iter()
        .filter(|seen| seen.method == "DELETE")
        .filter_map(|seen| seen.kid)
        .collect()
}

/// File mode makes no keychain call in `login` (both ways of choosing
/// it), `status`, a credential load, or `logout`.
#[tokio::test]
async fn file_mode_never_calls_the_keychain() {
    let server = login_server("pasted-code", false).await;
    let tmp = tempfile::tempdir().unwrap();
    let keychain = Arc::new(ForbiddenKeychain::default());
    let config = config_dir(&tmp, None);
    let mut never_asked = |_: &str| -> std::io::Result<String> { panic!("asked") };

    // Chosen with the flag, then remembered.
    let chosen = login_store(
        &config,
        Some(KeyStore::File),
        true,
        &mut never_asked,
        as_keychain(&keychain),
    )
    .unwrap();
    let ctx = ctx_over(&tmp, chosen.store.clone());
    login_with(&ctx, &server.api, "Garage Pi", true)
        .await
        .unwrap();
    chosen.remember().unwrap();
    let chosen = login_store(
        &config,
        None,
        true,
        &mut never_asked,
        as_keychain(&keychain),
    )
    .unwrap();
    let ctx = ctx_over(&tmp, chosen.store.clone());
    login_with(&ctx, &server.api, "Garage Pi", true)
        .await
        .unwrap();
    assert!(
        chosen.remember().unwrap().is_empty(),
        "the saved choice stays"
    );

    let ctx = ctx_over(&tmp, config.open(as_keychain(&keychain)).unwrap());
    assert!(
        !status(&ctx, &server.api).await.unwrap(),
        "the mock has no /me"
    );
    Credentials::load(ctx.store.clone(), server.api.clone())
        .await
        .unwrap();
    let message = logout(&ctx, &server.api).await.unwrap();
    assert!(message.starts_with("Logged out of"), "{message}");
    assert!(!message.contains("keychain"), "{message}");

    // With no config at all (a command before any login), still file.
    std::fs::remove_file(config.config_path()).unwrap();
    let ctx = ctx_over(&tmp, config.open(as_keychain(&keychain)).unwrap());
    save_device(&ctx, &server.api, FILE_ID);
    status(&ctx, &server.api).await.unwrap();
    logout(&ctx, &server.api).await.unwrap();

    assert_eq!(keychain.calls(), 0);
}

/// The first `auth login` with no config: the flag, the question, or the
/// file default, and the choice is written.
#[test]
fn first_login_chooses_and_remembers_the_key_store() {
    let keychain = Arc::new(FakeKeychain::default());
    let first = |flag, can_ask, answers: &[&'static str], keychain| {
        let tmp = tempfile::tempdir().unwrap();
        let config = config_dir(&tmp, Some(tmp.path().join("cfg")));
        let mut answers = answers.iter();
        let mut asked = Vec::new();
        let mut ask = |question: &str| {
            asked.push(question.to_string());
            Ok(answers.next().expect("asked too often").to_string())
        };
        let chosen = login_store(&config, flag, can_ask, &mut ask, keychain).unwrap();
        assert_eq!(
            config.read_key_store().unwrap(),
            None,
            "not before the login"
        );
        let lines = chosen.remember().unwrap();
        let kind = chosen.store.kind();
        assert_eq!(config.read_key_store().unwrap(), Some(kind));
        assert_eq!(lines.len(), 1, "no warning on a first login: {lines:?}");
        (kind, asked.len(), tmp)
    };
    let chain = || as_keychain(&keychain);
    let (kind, asked, _) = first(Some(KeyStore::Keychain), true, &[], chain());
    assert_eq!((kind, asked), (KeyStore::Keychain, 0), "the flag");
    let (kind, asked, _) = first(None, false, &[], chain());
    assert_eq!((kind, asked), (KeyStore::File, 0), "no terminal");
    let (kind, asked, _) = first(None, true, &[], None);
    assert_eq!((kind, asked), (KeyStore::File, 0), "no keychain here");
    let (kind, asked, _) = first(None, true, &["k\n"], chain());
    assert_eq!((kind, asked), (KeyStore::Keychain, 1));
    let (kind, asked, _) = first(None, true, &["\n"], chain());
    assert_eq!((kind, asked), (KeyStore::File, 1), "Enter is file");
    let (kind, asked, _) = first(None, true, &[""], chain());
    assert_eq!((kind, asked), (KeyStore::File, 1), "end of input is file");
    let (kind, asked, _) = first(None, true, &["maybe\n", " Keychain \n"], chain());
    assert_eq!((kind, asked), (KeyStore::Keychain, 2), "asked again");

    let tmp = tempfile::tempdir().unwrap();
    let config = config_dir(&tmp, None);
    let question = key_store_question(&config);
    assert_eq!(
        question,
        format!(
            "Where should this machine's key be kept? [f]ile in {} (default) or the OS \
             [k]eychain: ",
            tmp.path().join("home").join(".videocall").display()
        )
    );
}

/// A saved choice is used without asking; `--key-store` replaces it,
/// even a broken one, and only a switch from the keychain to the file
/// warns that the keychain's key stays valid.
#[test]
fn the_flag_overrides_and_rewrites_a_saved_choice() {
    let tmp = tempfile::tempdir().unwrap();
    let keychain = Arc::new(FakeKeychain::default());
    let config = config_dir(&tmp, None);
    let mut never_asked = |_: &str| -> std::io::Result<String> { panic!("asked") };
    let mut login = |flag, keychain: Option<Arc<dyn store::Keychain>>| {
        let chosen = login_store(&config, flag, true, &mut never_asked, keychain)?;
        let lines = chosen.remember()?;
        Ok::<_, AuthError>((chosen.store.kind(), lines))
    };
    let chain = || as_keychain(&keychain);
    config.write_key_store(KeyStore::Keychain).unwrap();

    let (kind, lines) = login(None, chain()).unwrap();
    assert_eq!(kind, KeyStore::Keychain);
    assert!(lines.is_empty(), "nothing rewritten: {lines:?}");

    let (kind, lines) = login(Some(KeyStore::File), chain()).unwrap();
    assert_eq!(kind, KeyStore::File);
    assert_eq!(config.read_key_store().unwrap(), Some(KeyStore::File));
    assert_eq!(lines[1..], [KEYCHAIN_KEY_STAYS_VALID.to_string()]);

    let (_, lines) = login(Some(KeyStore::File), chain()).unwrap();
    assert_eq!(lines.len(), 1, "file to file: {lines:?}");

    std::fs::write(config.config_path(), "version = 9\n").unwrap();
    assert!(login(None, None).is_err());
    let (kind, lines) = login(Some(KeyStore::File), None).unwrap();
    assert_eq!(kind, KeyStore::File);
    assert_eq!(lines.len(), 1, "an unreadable choice is not the keychain");
    assert_eq!(config.read_key_store().unwrap(), Some(KeyStore::File));

    // Keychain asked for where there is none: an error, and no config change.
    let err = login(Some(KeyStore::Keychain), None).unwrap_err();
    assert!(err.to_string().contains("--key-store keychain"), "{err}");
    assert_eq!(config.read_key_store().unwrap(), Some(KeyStore::File));
}

/// A login that fails leaves the config as it was, absent or not, for a
/// choice from the flag or from the question; one that succeeds writes it.
#[tokio::test]
async fn only_a_successful_login_remembers_the_choice() {
    let server = login_server("pasted-code", false).await;
    let keychain = Arc::new(FakeKeychain::default());
    for (flag, answer, saved) in [
        (Some(KeyStore::Keychain), "", None),
        (None, "k\n", None),
        (Some(KeyStore::Keychain), "", Some(KeyStore::File)),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let config = config_dir(&tmp, None);
        if let Some(kind) = saved {
            config.write_key_store(kind).unwrap();
        }
        let mut ask = |_: &str| Ok(answer.to_string());
        let mut login = |pasted| {
            let chosen =
                login_store(&config, flag, true, &mut ask, as_keychain(&keychain)).unwrap();
            let mut ctx = ctx_with(&tmp, |_, _| false, pasted);
            ctx.store = chosen.store.clone();
            (chosen, ctx)
        };

        let (_, ctx) = login("wrong-code");
        assert!(login_with(&ctx, &server.api, "n", true).await.is_err());
        assert_eq!(
            config.read_key_store().unwrap(),
            saved,
            "{flag:?} {answer:?}"
        );

        let (chosen, ctx) = login("pasted-code");
        login_with(&ctx, &server.api, "n", true).await.unwrap();
        chosen.remember().unwrap();
        assert_eq!(
            config.read_key_store().unwrap(),
            Some(KeyStore::Keychain),
            "{flag:?} {answer:?}"
        );
    }
}

/// Keychain mode uses a key file it finds (the keychain's fallback, or a
/// key saved in file mode) without a keychain call, and the next login
/// moves the key into the keychain, revoking the file's device.
#[tokio::test]
async fn keychain_mode_uses_then_replaces_a_key_file() {
    let server = login_server("pasted-code", false).await;
    let tmp = tempfile::tempdir().unwrap();
    let config = config_dir(&tmp, None);
    let file_ctx = ctx_over(&tmp, config.open(None).unwrap());
    save_device(&file_ctx, &server.api, FILE_ID);

    let forbidden = Arc::new(ForbiddenKeychain::default());
    let store = config
        .store(KeyStore::Keychain, true, "test", as_keychain(&forbidden))
        .unwrap();
    let (device, location) = store.load(server.api.as_str()).unwrap().unwrap();
    assert_eq!(device.device_id, FILE_ID);
    assert_eq!(
        location,
        store::Location::File(store.path(server.api.as_str()))
    );
    assert_eq!(forbidden.calls(), 0);

    let keychain = Arc::new(FakeKeychain::default());
    let ctx = keychain_mode(&tmp, &keychain, None);
    login_with(&ctx, &server.api, "Garage Pi", true)
        .await
        .unwrap();
    let (device, location) = ctx.store.load(server.api.as_str()).unwrap().unwrap();
    assert_eq!(
        (device.device_id.as_str(), location),
        (NEW_ID, store::Location::Keychain)
    );
    assert!(!ctx.store.path(server.api.as_str()).exists());
    assert_eq!(revoked_kids(&server), vec![FILE_ID.to_string()]);
}

/// Keychain-mode logout with a key file and an older keychain item for
/// different devices revokes and deletes both.
#[tokio::test]
async fn a_keychain_mode_logout_revokes_and_deletes_both_keys() {
    let server = mock(0, |_, _| (204, Value::Null)).await;
    let tmp = tempfile::tempdir().unwrap();
    let keychain = Arc::new(FakeKeychain::default());
    let ctx = keychain_mode(&tmp, &keychain, None);
    save_device(&ctx, &server.api, OLD_ID);
    assert!(keychain.has(server.api.as_str()));
    save_device(
        &ctx_over(&tmp, config_dir(&tmp, None).open(None).unwrap()),
        &server.api,
        FILE_ID,
    );

    let message = logout(&ctx, &server.api).await.unwrap();

    let mut kids = revoked_kids(&server);
    kids.sort();
    assert_eq!(kids, vec![FILE_ID.to_string(), OLD_ID.to_string()]);
    assert!(ctx.store.load(server.api.as_str()).unwrap().is_none());
    assert!(!keychain.has(server.api.as_str()));
    assert!(message.contains(" and the OS keychain"), "{message}");
}

/// A key file other users can access is refused for use but still
/// revoked by `logout` and by a fresh `login` before it goes.
#[cfg(unix)]
#[tokio::test]
async fn an_insecure_key_file_is_revoked_before_it_is_replaced_or_deleted() {
    use std::os::unix::fs::PermissionsExt;
    let loosen = |ctx: &Ctx, api: &ApiOrigin| {
        let path = ctx.store.path(api.as_str());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            ctx.store.load(api.as_str()),
            Err(StoreError::Insecure(..))
        ));
    };

    let server = login_server("pasted-code", false).await;
    let tmp = tempfile::tempdir().unwrap();
    let ctx = ctx_with(&tmp, |_, _| false, "pasted-code");
    save_device(&ctx, &server.api, OLD_ID);
    loosen(&ctx, &server.api);
    login_with(&ctx, &server.api, "Garage Pi", true)
        .await
        .unwrap();
    assert_eq!(revoked_kids(&server), vec![OLD_ID.to_string()]);
    let (device, _) = ctx.store.load(server.api.as_str()).unwrap().unwrap();
    assert_eq!(device.device_id, NEW_ID);

    let server = mock(0, |_, _| (204, Value::Null)).await;
    save_device(&ctx, &server.api, FILE_ID);
    loosen(&ctx, &server.api);
    logout(&ctx, &server.api).await.unwrap();
    assert_eq!(revoked_kids(&server), vec![FILE_ID.to_string()]);
    assert!(!ctx.store.path(server.api.as_str()).exists());
}

/// A key that cannot be read is deleted with nothing revoked (the user is
/// told to use the devices page).
#[tokio::test]
async fn a_corrupt_key_is_deleted_without_a_revoke() {
    let server = mock(0, |_, _| (204, Value::Null)).await;
    let tmp = tempfile::tempdir().unwrap();
    let ctx = ctx_with(&tmp, |_, _| false, "");
    save_device(&ctx, &server.api, OLD_ID);
    std::fs::write(ctx.store.path(server.api.as_str()), "broken").unwrap();

    let message = logout(&ctx, &server.api).await.unwrap();

    assert!(revoked_kids(&server).is_empty());
    assert!(!ctx.store.path(server.api.as_str()).exists());
    assert!(message.starts_with("Logged out of"), "{message}");
}

// Keychain mode: a config directory is a profile.

fn accounts(keychain: &FakeKeychain) -> Vec<String> {
    let mut accounts: Vec<String> = keychain.items.lock().unwrap().keys().cloned().collect();
    accounts.sort();
    accounts
}

fn item(keychain: &FakeKeychain, account: &str) -> Option<String> {
    keychain.items.lock().unwrap().get(account).cloned()
}

#[test]
fn only_a_set_config_dir_counts_as_overridden() {
    let with = |value: Option<&'static str>| {
        store::config_dir_overridden(move |k| {
            assert_eq!(k, store::CONFIG_DIR_ENV);
            value.map(String::from)
        })
    };
    assert!(with(Some("/somewhere")));
    assert!(!with(Some("")));
    assert!(!with(None));
}

/// With `VIDEOCALL_CONFIG_DIR` set, keychain-mode login and logout use the
/// directory's own account, `<origin>#<absolute dir>`, and never read,
/// overwrite, revoke or delete the default profile's key.
#[tokio::test]
async fn an_overridden_dir_keychain_login_and_logout_touch_only_its_own_account() {
    let server = login_server("pasted-code", false).await;
    let tmp = tempfile::tempdir().unwrap();
    let keychain = Arc::new(FakeKeychain::default());
    save_device(&keychain_mode(&tmp, &keychain, None), &server.api, OLD_ID);
    let default_item = item(&keychain, server.api.as_str());
    assert!(default_item.is_some());
    let profile = tmp.path().join("profile-a");
    let ctx = keychain_mode(&tmp, &keychain, Some(profile.clone()));

    login_with(&ctx, &server.api, "Garage Pi", true)
        .await
        .unwrap();

    let scoped = format!(
        "{}#{}",
        server.api.as_str(),
        std::path::absolute(&profile).unwrap().display()
    );
    assert_eq!(
        accounts(&keychain),
        vec![server.api.as_str().to_string(), scoped.clone()]
    );
    assert_eq!(item(&keychain, server.api.as_str()), default_item);
    assert!(
        revoked_kids(&server).is_empty(),
        "the default key stays valid"
    );
    let (device, location) = ctx.store.load(server.api.as_str()).unwrap().unwrap();
    assert_eq!(device.device_id, NEW_ID);
    assert_eq!(location, store::Location::Keychain);

    let message = logout(&ctx, &server.api).await.unwrap();
    assert_eq!(revoked_kids(&server), vec![NEW_ID.to_string()]);
    assert_eq!(accounts(&keychain), vec![server.api.as_str().to_string()]);
    assert_eq!(item(&keychain, server.api.as_str()), default_item);
    assert!(message.contains("deleted this machine's key"), "{message}");
}

/// The default directory keeps the bare origin as its account.
#[tokio::test]
async fn the_default_dir_keychain_account_is_the_origin() {
    let server = login_server("pasted-code", false).await;
    let tmp = tempfile::tempdir().unwrap();
    let keychain = Arc::new(FakeKeychain::default());
    let ctx = keychain_mode(&tmp, &keychain, None);
    save_device(&ctx, &server.api, OLD_ID);

    login_with(&ctx, &server.api, "Garage Pi", true)
        .await
        .unwrap();

    assert_eq!(accounts(&keychain), vec![server.api.as_str().to_string()]);
    assert_eq!(revoked_kids(&server), vec![OLD_ID.to_string()]);
}

/// Two override directories are two profiles.
#[tokio::test]
async fn two_override_dirs_do_not_see_each_others_keys() {
    let server = login_server("pasted-code", false).await;
    let tmp = tempfile::tempdir().unwrap();
    let keychain = Arc::new(FakeKeychain::default());
    let a = keychain_mode(&tmp, &keychain, Some(tmp.path().join("a")));
    let b = keychain_mode(&tmp, &keychain, Some(tmp.path().join("b")));

    login_with(&a, &server.api, "Garage Pi", true)
        .await
        .unwrap();

    assert!(b.store.load(server.api.as_str()).unwrap().is_none());
    let message = logout(&b, &server.api).await.unwrap();
    assert!(message.starts_with("No key for"), "{message}");
    assert!(revoked_kids(&server).is_empty());
    assert!(a.store.load(server.api.as_str()).unwrap().is_some());
    assert_eq!(accounts(&keychain).len(), 1);
}

#[test]
fn printed_network_text_is_sanitized() {
    assert_eq!(clean("Eve\u{1b}]0;owned\u{7}\u{1b}[2J"), "Eve");
    assert!(!clean("a\r\nb").chars().any(char::is_control));
}
