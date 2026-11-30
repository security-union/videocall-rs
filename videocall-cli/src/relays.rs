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

//! The relays a call may connect to, from the repeatable `--url`.
//!
//! The scheme picks the transport: `https://` is WebTransport, `wss://`
//! (or `ws://`, for a local relay) is WebSocket. Every URL becomes one
//! candidate the core opens in parallel and elects among, as the browser
//! does with its `webtransport_urls` and `websocket_urls`.
//!
//! Relay identity. The i-th WebTransport URL and the i-th WebSocket URL
//! are the same relay (index i): the default pair is one relay in
//! us-east reached two ways. The core resets its RTT baseline instead of
//! re-electing when only one relay is configured, so two transports to
//! one relay never flap between each other. The browser counts URLs
//! instead, so it treats that pair as two servers; that is the one
//! intended difference.

use url::Url;
use videocall_core::model::{Candidate, RelayIndex, TransportKind};

/// The relays `meeting join` uses without `--url`: us-east
/// over WebSocket and WebTransport, as the browser's defaults.
pub const DEFAULT_RELAY_URLS: [&str; 2] = [
    "wss://websocket-us-east.webtransport.video",
    "https://webtransport-us-east.webtransport.video",
];

/// One candidate and where it connects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayTarget {
    /// The relay and transport, as the core knows it.
    pub candidate: Candidate,
    /// The relay's base URL (the path and query are replaced by `/lobby`).
    pub url: Url,
}

/// Every candidate of a call, in `--url` order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Relays {
    targets: Vec<RelayTarget>,
}

/// Why the `--url` list is unusable.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RelaysError {
    /// No URL at all.
    #[error("at least one --url is needed")]
    Empty,
    /// A scheme other than https, wss or ws.
    #[error("--url {0}: use https:// for WebTransport or wss:// for WebSocket")]
    Scheme(String),
    /// `ws://` to a host that is not this machine: the room token and the
    /// media would cross the network in the clear.
    #[error("--url {0}: ws:// is only for a relay on this machine (a dev stack); use wss://")]
    Plaintext(String),
    /// The same URL twice.
    #[error("--url {0} is given twice")]
    Duplicate(String),
    /// More relays than the core can number.
    #[error("too many --url values (at most 255 per transport)")]
    TooMany,
}

/// The transport `url`'s scheme selects.
pub fn transport_of(url: &Url) -> Option<TransportKind> {
    match url.scheme() {
        "https" => Some(TransportKind::WebTransport),
        "wss" | "ws" => Some(TransportKind::WebSocket),
        _ => None,
    }
}

/// Whether `url` names this machine (`localhost`, 127.0.0.0/8, `::1`),
/// the same test the login's `http://` allowance uses
/// (`auth::ApiOrigin::from_url`).
pub fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Why `url` may not be a relay, if it may not: an unknown scheme, or
/// plaintext `ws://` off this machine.
pub fn refusal(url: &Url) -> Option<RelaysError> {
    match transport_of(url) {
        None => Some(RelaysError::Scheme(url.to_string())),
        Some(_) if url.scheme() == "ws" && !is_loopback(url) => {
            Some(RelaysError::Plaintext(url.to_string()))
        }
        Some(_) => None,
    }
}

impl Relays {
    /// The candidates for `urls` (see the module docs for relay identity).
    pub fn parse(urls: &[Url]) -> Result<Self, RelaysError> {
        if urls.is_empty() {
            return Err(RelaysError::Empty);
        }
        let mut targets: Vec<RelayTarget> = Vec::with_capacity(urls.len());
        let (mut webtransport, mut websocket) = (0usize, 0usize);
        for url in urls {
            if let Some(refused) = refusal(url) {
                return Err(refused);
            }
            let transport =
                transport_of(url).ok_or_else(|| RelaysError::Scheme(url.to_string()))?;
            if targets.iter().any(|target| target.url == *url) {
                return Err(RelaysError::Duplicate(url.to_string()));
            }
            let count = match transport {
                TransportKind::WebTransport => &mut webtransport,
                TransportKind::WebSocket => &mut websocket,
            };
            let relay = u8::try_from(*count).map_err(|_| RelaysError::TooMany)?;
            *count += 1;
            targets.push(RelayTarget {
                candidate: Candidate {
                    relay: RelayIndex(relay),
                    transport,
                },
                url: url.clone(),
            });
        }
        Ok(Self { targets })
    }

    /// [`DEFAULT_RELAY_URLS`].
    pub fn defaults() -> Self {
        let urls: Vec<Url> = DEFAULT_RELAY_URLS
            .iter()
            .filter_map(|url| Url::parse(url).ok())
            .collect();
        Self::parse(&urls).expect("the default relay URLs are valid")
    }

    /// One WebTransport relay, as `--url https://...` alone.
    pub fn single(url: Url) -> Result<Self, RelaysError> {
        Self::parse(&[url])
    }

    /// The candidates, for the core's `Config`.
    pub fn candidates(&self) -> Vec<Candidate> {
        self.targets.iter().map(|target| target.candidate).collect()
    }

    /// Where `candidate` connects, if it is one of these.
    pub fn url(&self, candidate: Candidate) -> Option<&Url> {
        self.targets
            .iter()
            .find(|target| target.candidate == candidate)
            .map(|target| &target.url)
    }

    /// The host `candidate` connects to, for the stats overlay.
    pub fn host(&self, candidate: Candidate) -> Option<String> {
        let url = self.url(candidate)?;
        let host = url.host_str()?;
        Some(match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        })
    }

    /// Every target.
    pub fn targets(&self) -> &[RelayTarget] {
        &self.targets
    }
}

/// Proxy variables in the environment. Proxies are not supported: every
/// connection goes direct (WebTransport is UDP, which an HTTP proxy cannot
/// carry; the WebSocket path does not tunnel through one either).
pub fn proxy_variables() -> Vec<&'static str> {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .into_iter()
    .filter(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plaintext WebSocket only to this machine; TLS anywhere.
    #[test]
    fn ws_is_only_for_loopback() {
        for ok in [
            "ws://localhost:8080",
            "ws://127.0.0.1:8080",
            "ws://127.9.9.9",
            "ws://[::1]:8080",
            "wss://relay.example.com",
            "https://relay.example.com:4433",
        ] {
            assert_eq!(refusal(&url(ok)), None, "{ok}");
        }
        for plain in [
            "ws://relay.example.com",
            "ws://10.0.0.5:8080",
            "ws://localhost.example.com",
            "ws://[::ffff:127.0.0.1]",
        ] {
            assert!(
                matches!(refusal(&url(plain)), Some(RelaysError::Plaintext(_))),
                "{plain}"
            );
        }
        assert!(matches!(
            refusal(&url("http://localhost:4433")),
            Some(RelaysError::Scheme(_))
        ));
        assert!(matches!(
            Relays::parse(&[url("ws://relay.example.com")]),
            Err(RelaysError::Plaintext(_))
        ));
    }

    fn url(text: &str) -> Url {
        Url::parse(text).expect("url")
    }

    fn wt(relay: u8) -> Candidate {
        Candidate {
            relay: RelayIndex(relay),
            transport: TransportKind::WebTransport,
        }
    }

    fn ws(relay: u8) -> Candidate {
        Candidate {
            relay: RelayIndex(relay),
            transport: TransportKind::WebSocket,
        }
    }

    #[test]
    fn the_default_pair_is_one_relay_two_ways() {
        let relays = Relays::defaults();
        assert_eq!(relays.candidates(), vec![ws(0), wt(0)]);
        assert_eq!(
            relays.host(wt(0)).as_deref(),
            Some("webtransport-us-east.webtransport.video")
        );
        assert_eq!(
            relays.host(ws(0)).as_deref(),
            Some("websocket-us-east.webtransport.video")
        );
    }

    #[test]
    fn a_single_https_url_is_one_webtransport_candidate() {
        let relays = Relays::single(url("https://relay.example:4433")).expect("relays");
        assert_eq!(relays.candidates(), vec![wt(0)]);
        assert_eq!(relays.host(wt(0)).as_deref(), Some("relay.example:4433"));
    }

    #[test]
    fn the_scheme_picks_the_transport_and_order_pairs_relays() {
        let relays = Relays::parse(&[
            url("https://a.example"),
            url("wss://a-ws.example"),
            url("https://b.example"),
            url("ws://localhost:8080"),
        ])
        .expect("relays");
        assert_eq!(relays.candidates(), vec![wt(0), ws(0), wt(1), ws(1)]);
        assert_eq!(
            relays.url(ws(1)).map(Url::as_str),
            Some("ws://localhost:8080/")
        );
        assert_eq!(relays.url(wt(2)), None);
    }

    #[test]
    fn bad_lists_are_refused() {
        assert_eq!(Relays::parse(&[]), Err(RelaysError::Empty));
        assert!(matches!(
            Relays::parse(&[url("http://relay.example")]),
            Err(RelaysError::Scheme(_))
        ));
        assert!(matches!(
            Relays::parse(&[url("https://a.example"), url("https://a.example")]),
            Err(RelaysError::Duplicate(_))
        ));
    }
}
