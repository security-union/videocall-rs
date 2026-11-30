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

use secrecy::SecretString;
use videocall_meeting_client::ApiError;

use crate::auth::{AuthError, Credentials};

/// Network trouble or a 5xx/429 from meeting-api: worth trying again.
pub fn is_transient(error: &AuthError) -> bool {
    match error {
        AuthError::Api(ApiError::Network(_)) => true,
        AuthError::Api(ApiError::ServerError { status, .. }) => *status >= 500 || *status == 429,
        _ => false,
    }
}

/// Longest server-supplied detail quoted in an error message, in characters.
const MAX_SERVER_DETAIL: usize = 300;

/// A user-facing message for a meeting-api error about `meeting_id`.
///
/// A refused display name gets its own message: `INVALID_DISPLAY_NAME`
/// quotes the server's reason, `DISPLAY_NAME_LOOKALIKE` says the name looks
/// like the host's. Server text is stripped of control characters and
/// escape sequences before it reaches the terminal.
pub fn meeting_error_message(error: AuthError, meeting_id: &str) -> String {
    if let AuthError::Api(api) = &error {
        if let Some(server) = api.api_error() {
            match server.code.as_str() {
                "INVALID_DISPLAY_NAME" => {
                    let detail =
                        crate::call::tui::text::sanitize(&server.message, MAX_SERVER_DETAIL);
                    return format!(
                        "the server refused the display name: {detail} \
                         Pick another with --display-name."
                    );
                }
                "DISPLAY_NAME_LOOKALIKE" => {
                    return format!(
                        "the display name looks too much like the host's in meeting \
                         '{meeting_id}'. Add an initial or pick another with --display-name."
                    );
                }
                _ => {}
            }
        }
    }
    match error {
        AuthError::Api(ApiError::NotFound(_)) => format!(
            "meeting '{meeting_id}' doesn't exist or you are not in it. Create it with \
             `videocall-cli meeting create --meeting-id {meeting_id}`, or in a browser."
        ),
        AuthError::Api(ApiError::MeetingNotActive) => {
            format!("meeting '{meeting_id}' has ended")
        }
        other => other.to_string(),
    }
}

/// A room token for the meeting. The call's core reuses it for later
/// connection attempts for most of its life ([`token_lifetime_ms`]).
/// `display_name` is the name the call joined under (`None` for the
/// account's): the token carries it, and the relay shows it to the others,
/// so every fetch, first or after a reconnect, sends it.
pub async fn room_token(
    creds: &Credentials,
    meeting_id: &str,
    display_name: Option<&str>,
) -> Result<SecretString, AuthError> {
    let id = meeting_id.to_string();
    creds
        .call(|client| {
            let id = id.clone();
            async move { client.refresh_room_token_as(&id, display_name).await }
        })
        .await
        .map(SecretString::from)
}

/// Seconds on the wall clock, for [`token_lifetime_ms`].
pub fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Largest JWT payload we decode: a room token's claims are a few hundred
/// bytes.
const MAX_JWT_PAYLOAD: usize = 8 * 1024;

/// How long `token` lives from `now_secs`, from its own `exp` claim, read
/// without verifying the signature (the relay verifies; this only sizes
/// the reuse window, so a forged `exp` can at worst make us fetch sooner
/// or be refused with a 401 later). `None` when the token is not a JWT
/// with a numeric `exp`: the core then uses its conservative default. An
/// `exp` already past gives 0 (use it once, never again).
pub fn token_lifetime_ms(token: &SecretString, now_secs: u64) -> Option<u32> {
    use secrecy::ExposeSecret;
    let payload = token.expose_secret().split('.').nth(1)?;
    if payload.len() > MAX_JWT_PAYLOAD {
        return None;
    }
    let json = base64url_decode(payload)?;
    #[derive(serde::Deserialize)]
    struct Claims {
        exp: Option<serde_json::Number>,
    }
    let claims: Claims = serde_json::from_slice(&json).ok()?;
    let exp = claims.exp?.as_u64()?;
    let lifetime_ms = exp.saturating_sub(now_secs).saturating_mul(1000);
    Some(u32::try_from(lifetime_ms).unwrap_or(u32::MAX))
}

/// Unpadded base64url (RFC 4648 §5), as JWT segments are; `None` on any
/// byte outside the alphabet or an impossible length.
fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        Some(match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        } as u32)
    }
    let bytes = text.trim_end_matches('=').as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut bits = 0u32;
        for (index, byte) in chunk.iter().enumerate() {
            bits |= value(*byte)? << (18 - 6 * index);
        }
        let take = chunk.len() - 1;
        for index in 0..take {
            out.push((bits >> (16 - 8 * index)) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bad_request(code: &str, message: &str) -> AuthError {
        let body = serde_json::json!({
            "success": false,
            "result": { "code": code, "message": message },
        });
        AuthError::Api(ApiError::ServerError {
            status: 400,
            body: body.to_string(),
        })
    }

    /// A name the server's rule refuses is reported with the server's
    /// reason, cleaned for the terminal.
    #[test]
    fn invalid_display_name_quotes_the_reason() {
        let text = meeting_error_message(
            bad_request("INVALID_DISPLAY_NAME", "Symbols are not allowed\u{1b}[2J."),
            "m1",
        );
        assert!(
            text.starts_with("the server refused the display name: "),
            "{text}"
        );
        assert!(text.contains("Symbols are not allowed"), "{text}");
        assert!(text.contains("--display-name"), "{text}");
        assert!(!text.chars().any(char::is_control), "{text:?}");
    }

    /// A name that looks like the host's says so and names the meeting.
    #[test]
    fn lookalike_display_name_says_so() {
        let text = meeting_error_message(bad_request("DISPLAY_NAME_LOOKALIKE", "x"), "m1");
        assert!(text.contains("looks too much like the host's"), "{text}");
        assert!(text.contains("'m1'"), "{text}");
        assert!(text.contains("--display-name"), "{text}");
    }

    /// Other 400s keep the generic message.
    #[test]
    fn other_bad_requests_keep_the_generic_message() {
        let text = meeting_error_message(bad_request("SOMETHING_ELSE", "m"), "m1");
        assert!(text.starts_with("Server error (400)"), "{text}");
    }
    use crate::auth::store::{Store, StoredDevice};
    use crate::auth::ApiOrigin;
    use secrecy::ExposeSecret;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use videocall_meeting_client::device_session::DeviceKey;

    /// A meeting-api that admits everyone and logs each request line.
    async fn admitting_api() -> (ApiOrigin, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let api = ApiOrigin::from_url(&url::Url::parse(&url).expect("url")).expect("origin");
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = lines.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0u8; 1];
                    if sock.read(&mut byte).await.unwrap_or(0) == 0 {
                        break;
                    }
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).to_string();
                if let Ok(mut log) = log.lock() {
                    log.push(head.lines().next().unwrap_or_default().to_string());
                }
                let body = r#"{"success":true,"result":{"user_id":"u","status":"admitted",
                    "is_host":false,"joined_at":0,"room_token":"tok"}}"#;
                let date = httpdate::fmt_http_date(std::time::SystemTime::now());
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nDate: {date}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        (api, lines)
    }

    /// Every room token, the first and each refresh (a reconnect fetches a
    /// new one), asks meeting-api for the name the call joined under, so
    /// the relay shows it to the others.
    #[tokio::test]
    async fn every_room_token_carries_the_joined_name() {
        let (api, lines) = admitting_api().await;
        let tmp = tempfile::tempdir().expect("tmp");
        let store = Store::with_dir(tmp.path().join("videocall"));
        let key = DeviceKey::generate().expect("key");
        store
            .save(&StoredDevice {
                origin: api.as_str().into(),
                device_id: "dEvIcE0123456789abcdef".into(),
                fingerprint: key.fingerprint(),
                name: "pi".into(),
                user_id: "u".into(),
                user_name: "U".into(),
                private_key: key.seed_b64(),
            })
            .expect("saved");
        let creds = Credentials::load(store, api).await.expect("creds");
        for _ in 0..2 {
            let token = room_token(&creds, "m-1", Some("Terminal Dario"))
                .await
                .expect("token");
            assert_eq!(token.expose_secret(), "tok");
        }
        room_token(&creds, "m-1", None).await.expect("token");
        let lines = lines.lock().expect("lines").clone();
        assert_eq!(
            lines,
            vec![
                "GET /api/v1/meetings/m-1/status?display_name=Terminal+Dario HTTP/1.1",
                "GET /api/v1/meetings/m-1/status?display_name=Terminal+Dario HTTP/1.1",
                "GET /api/v1/meetings/m-1/status HTTP/1.1",
            ]
        );
    }

    /// A JWT with these claims (header and signature are not read).
    fn jwt(claims: &str) -> SecretString {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut encoded = String::new();
        for chunk in claims.as_bytes().chunks(3) {
            let mut bits = 0u32;
            for (index, byte) in chunk.iter().enumerate() {
                bits |= u32::from(*byte) << (16 - 8 * index);
            }
            for index in 0..=chunk.len() {
                encoded.push(ALPHABET[((bits >> (18 - 6 * index)) & 63) as usize] as char);
            }
        }
        SecretString::from(format!("eyJhbGciOiJIUzI1NiJ9.{encoded}.c2ln"))
    }

    #[test]
    fn a_token_lifetime_is_read_from_its_exp() {
        let now = 1_700_000_000;
        let token = jwt(&format!(r#"{{"sub":"u","room":"m","exp":{}}}"#, now + 60));
        assert_eq!(token_lifetime_ms(&token, now), Some(60_000));
        let token = jwt(&format!(
            r#"{{"exp":{},"display_name":"Dario ✓"}}"#,
            now + 300
        ));
        assert_eq!(token_lifetime_ms(&token, now), Some(300_000));
        assert_eq!(
            token_lifetime_ms(&jwt(&format!(r#"{{"exp":{}}}"#, now - 5)), now),
            Some(0),
            "already past"
        );
        assert_eq!(
            token_lifetime_ms(&jwt(r#"{"sub":"u"}"#), now),
            None,
            "no exp"
        );
        assert_eq!(token_lifetime_ms(&jwt(r#"{"exp":"soon"}"#), now), None);
        assert_eq!(token_lifetime_ms(&jwt(r#"{"exp":-3}"#), now), None);
        assert_eq!(token_lifetime_ms(&jwt("not json"), now), None);
        assert_eq!(token_lifetime_ms(&SecretString::from("tok"), now), None);
        assert_eq!(
            token_lifetime_ms(&SecretString::from("a.b*c.d"), now),
            None,
            "outside the alphabet"
        );
        assert_eq!(
            token_lifetime_ms(&jwt(&format!(r#"{{"exp":{}}}"#, u64::MAX)), now),
            Some(u32::MAX),
            "clamped"
        );
    }

    #[test]
    fn base64url_matches_known_vectors() {
        assert_eq!(base64url_decode("").as_deref(), Some(&b""[..]));
        assert_eq!(base64url_decode("Zg").as_deref(), Some(&b"f"[..]));
        assert_eq!(base64url_decode("Zm8").as_deref(), Some(&b"fo"[..]));
        assert_eq!(base64url_decode("Zm9v").as_deref(), Some(&b"foo"[..]));
        assert_eq!(base64url_decode("Zm9vYg==").as_deref(), Some(&b"foob"[..]));
        assert_eq!(base64url_decode("-_8").as_deref(), Some(&[0xfb, 0xff][..]));
        assert_eq!(base64url_decode("Z"), None);
    }

    #[test]
    fn transient_errors() {
        let server = |status| {
            AuthError::Api(ApiError::ServerError {
                status,
                body: String::new(),
            })
        };
        assert!(is_transient(&server(502)));
        assert!(is_transient(&server(429)));
        assert!(!is_transient(&server(400)));
        assert!(!is_transient(&AuthError::DeviceRevoked));
        assert!(!is_transient(&AuthError::Api(ApiError::NotFound(
            String::new()
        ))));
    }
}
