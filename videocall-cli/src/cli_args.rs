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

use std::str::FromStr;

use clap::{ArgGroup, Args, Parser, Subcommand};
use thiserror::Error;
use url::Url;
use videocall_meeting_types::requests::{DEFAULT_LIST_LIMIT, MAX_LIST_LIMIT};
use videocall_nokhwa::utils::FrameFormat;

/// What `-h` and `--help` print after the command list.
const MODES_HELP: &str = "\
There are two ways to be in a meeting:

  meeting join   The whole call in your terminal. You see everybody's video,
                 you hear them, and you talk back with your mic and camera.
                 Pick this one if a person is sitting at the keyboard.

  stream         Sends this machine's camera and mic to a meeting and that's
                 it. There is no screen, it just logs. Pick this one for a
                 robot, a drone or a server.

So to get into a call:

  videocall-cli auth login
  videocall-cli meeting create
  videocall-cli meeting join --meeting-id <ID>";

/// videocall.rs from your terminal
///
/// Create a meeting with `videocall-cli meeting create` or in a browser at
/// https://videocall.rs. Streaming to your own idle meeting starts it.
///
/// You can watch the video at https://videocall.rs/meeting/{meeting_id}
///
/// Log in once with `videocall-cli auth login` (or `auth login --remote` on a
/// machine without a browser). The CLI joins as the account that approved it.
#[derive(Parser, Debug)]
#[clap(name = "client", after_help = MODES_HELP)]
pub struct Opt {
    #[clap(subcommand)]
    pub mode: Mode,
}

/// Which meeting-api server to use. Device keys are stored per server.
#[derive(Args, Debug, Clone)]
pub struct ApiArgs {
    /// meeting-api origin, e.g. https://api.videocall.rs.
    #[arg(long = "api-url", env = "VIDEOCALL_API_URL", default_value = crate::auth::DEFAULT_API_URL)]
    pub api_url: Url,
}

#[derive(Args, Debug)]
pub struct Auth {
    #[command(subcommand)]
    pub command: AuthCommand,
}

#[derive(Subcommand, Debug)]
pub enum AuthCommand {
    /// Create a key for this machine and approve it in a browser.
    ///
    /// Check that the fingerprint shown in the browser matches the one
    /// printed here before approving. Replaces (and revokes) this machine's
    /// earlier key for the same server.
    Login(LoginArgs),
    /// Revoke this machine's key on the server and delete it locally. The
    /// local key is deleted even if the server can't be reached.
    Logout(ApiArgs),
    /// Show this machine's device and check it with the server. Exits 1
    /// unless the device is valid.
    Status(ApiArgs),
}

#[derive(Subcommand, Debug)]
pub enum MeetingCommand {
    /// The whole call in your terminal: see and hear everybody, talk back
    /// with your mic and camera.
    Join(Box<JoinMeetingArgs>),
    /// Create a meeting owned by this machine's account, waiting room on.
    Create(CreateMeetingArgs),
    /// List the meetings this machine's account owns, newest first.
    List(ListMeetingsArgs),
}

#[derive(Args, Debug)]
pub struct ListMeetingsArgs {
    /// How many meetings to show (1 to 100).
    #[arg(long = "limit", default_value_t = DEFAULT_LIST_LIMIT,
          value_parser = clap::value_parser!(i64).range(1..=MAX_LIST_LIMIT))]
    pub limit: i64,

    /// How many of the newest meetings to skip.
    #[arg(long = "offset", default_value_t = 0, value_parser = clap::value_parser!(i64).range(0..))]
    pub offset: i64,

    #[command(flatten)]
    pub api: ApiArgs,
}

#[derive(Args, Debug)]
pub struct CreateMeetingArgs {
    /// Meeting id to use. Default: the server generates one.
    #[arg(long = "meeting-id")]
    pub meeting_id: Option<String>,

    #[command(flatten)]
    pub api: ApiArgs,
}

#[derive(Args, Debug)]
pub struct LoginArgs {
    /// Approve from another device: open the printed URL in any browser and
    /// paste the code it shows back here. Automatic over SSH or without a
    /// desktop session.
    #[arg(long = "remote")]
    pub remote: bool,

    /// Device name shown on the approval page and the devices list.
    /// Default: "videocall-cli on <hostname>".
    #[arg(long = "name")]
    pub name: Option<String>,

    /// Where to keep this machine's device keys. A successful login
    /// remembers the choice in config.toml in the config directory
    /// (~/.videocall, or VIDEOCALL_CONFIG_DIR) for every later command.
    /// Without the flag, a saved choice is kept; with none saved, the
    /// first login asks on a terminal on macOS or Windows (Enter means
    /// file) and otherwise uses the file.
    #[arg(long = "key-store", value_enum)]
    pub key_store: Option<crate::auth::store::KeyStore>,

    #[command(flatten)]
    pub api: ApiArgs,
}

#[derive(Clone, Debug)]
pub enum IndexKind {
    String(String),
    Index(u32),
}

#[derive(Error, Debug)]
pub enum ParseIndexKindError {
    #[error("Invalid index value: {0}")]
    InvalidIndex(String),
}

impl FromStr for IndexKind {
    type Err = ParseIndexKindError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Ok(index) = s.parse::<u32>() {
            Ok(IndexKind::Index(index))
        } else {
            Ok(IndexKind::String(s.to_string()))
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum Mode {
    /// Send this machine's camera and mic to a meeting. No screen (robots, servers).
    ///
    /// It doesn't show anybody else, it just logs what it is doing. If you
    /// want to see the call, use `videocall-cli meeting join`.
    ///
    /// The meeting must exist: create it with `videocall-cli meeting create` or
    /// in a browser. Streaming to your own idle meeting starts it.
    Stream(Stream),

    /// Log in, log out, or check this machine's login.
    Auth(Auth),

    /// Join a meeting in the terminal (the TUI), or create and list meetings.
    #[command(subcommand)]
    Meeting(MeetingCommand),

    /// List cameras, microphones, formats and resolutions.
    Info(Info),
}

#[derive(Args, Debug, Clone)]
pub struct Stream {
    /// Relay URL; repeat it or separate with commas. https:// connects over
    /// WebTransport, wss:// over WebSocket (the fallback when UDP is
    /// blocked). Every URL is tried at once and the fastest one carries the
    /// call, as in the browser. The i-th https and i-th wss URL are the same
    /// relay. Default: us-east over WebTransport.
    /// US: https://webtransport-us-east.webtransport.video
    ///     wss://websocket-us-east.webtransport.video
    /// SG: https://webtransport-singapore.webtransport.video
    #[clap(
        long = "url",
        value_parser = parse_relay_url,
        value_delimiter = ',',
        default_value = "https://webtransport-us-east.webtransport.video"
    )]
    pub url: Vec<Url>,

    #[command(flatten)]
    pub api: ApiArgs,

    /// Meeting (call) ID to join.
    ///
    /// The meeting must already exist: create it with `videocall-cli meeting
    /// create` or in a browser. Joining your own idle meeting starts it.
    #[clap(long = "meeting-id")]
    pub meeting_id: String,

    /// Specify which camera to use, either by index number or name.
    ///
    /// Examples:
    ///   --video-device-index 0    # Use first camera
    ///   --video-device-index "HD WebCam"  # Use camera by name
    ///
    /// If not provided, the program will list all available cameras.
    /// You can also see available cameras by running:
    ///   videocall-cli info --list-cameras
    ///
    /// Note for MacOS users: You must use the device UUID instead of the human-readable name.
    /// The UUID can be found in the "Extras" field when listing cameras.
    #[clap(long = "video-device-index", short = 'v')]
    pub video_device_index: Option<IndexKind>,

    /// Microphone to capture, by exact device name. Use `default` for the
    /// system default input device, or `none` for no microphone.
    ///
    /// List available names with:
    ///   videocall-cli info --list-audio-devices
    ///
    /// If omitted, no audio is captured (video-only).
    #[clap(long = "audio-device", short = 'a')]
    pub audio_device: Option<String>,

    #[command(flatten)]
    pub camera: CameraArgs,

    /// Perform NSS-compatible TLS key logging to the file specified in `SSLKEYLOGFILE`.
    #[clap(long = "debug-keylog")]
    pub keylog: bool,

    /// Send a test pattern instead of camera video. Opens no camera, so
    /// `--video-device-index` is not needed.
    #[clap(long = "debug-send-test-pattern")]
    pub send_test_pattern: bool,

    /// This is for ensuring that we can open the camera and encode video
    #[clap(long = "debug-offline-streaming-test")]
    pub local_streaming_test: bool,

    /// Skip TLS certificate verification for QUIC connections.
    /// Warning: This makes connections insecure and should only be used for testing.
    #[clap(long = "insecure-skip-verify")]
    pub insecure_skip_verify: bool,
}

/// `-a` as a device to open: `none` (any case) is no microphone, as in
/// `meeting join`.
pub fn microphone_device(name: &str) -> Option<String> {
    (!name.eq_ignore_ascii_case("none")).then(|| name.to_string())
}

/// What `stream` does first, decided from its flags alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamStart {
    /// `--debug-send-test-pattern`: no camera is opened, so no camera
    /// permission is asked for and no `-v` is needed.
    TestPattern,
    /// `-v` names a camera: ask for camera access, then stream.
    Camera,
    /// Neither: ask for camera access, list the cameras and stop.
    ListCameras,
}

impl Stream {
    /// What `stream` does first. The test pattern wins over `-v`: it
    /// never opens the camera.
    pub fn start(&self) -> StreamStart {
        match (self.send_test_pattern, &self.video_device_index) {
            (true, _) => StreamStart::TestPattern,
            (false, Some(_)) => StreamStart::Camera,
            (false, None) => StreamStart::ListCameras,
        }
    }

    /// The microphone to open, if any: `-a` unless it says `none`, and none
    /// without `-a`.
    pub fn microphone(&self) -> Option<String> {
        self.audio_device.as_deref().and_then(microphone_device)
    }

    /// The camera to open. The test pattern opens none, so without `-v` it
    /// gets index 0, which nothing reads.
    pub fn camera_device(&self) -> Result<IndexKind, String> {
        match (&self.video_device_index, self.send_test_pattern) {
            (Some(index), _) => Ok(index.clone()),
            (None, true) => Ok(IndexKind::Index(0)),
            (None, false) => Err(
                "no camera selected: pass --video-device-index, or --debug-send-test-pattern"
                    .to_string(),
            ),
        }
    }
}

fn parse_frame_format(s: &str) -> Result<FrameFormat, String> {
    match s {
        "NV12" => Ok(FrameFormat::NV12),
        // TODO: Merge MR with MacOS BGRA support
        // "BGRA" => Ok(FrameFormat::BGRA),
        "YUYV" => Ok(FrameFormat::YUYV),
        _ => Err("Invalid frame format, please use one of [NV12, BGRA, YUYV]".to_string()),
    }
}

#[derive(Args, Debug)]
#[clap(group = ArgGroup::new("info").required(true))]
pub struct Info {
    /// List available cameras.
    #[clap(long = "list-cameras", group = "info")]
    pub list_cameras: bool,

    /// List available audio input devices (names usable with `stream --audio-device`).
    #[clap(long = "list-audio-devices", group = "info")]
    pub list_audio_devices: bool,

    /// List supported formats for a specific camera using the index from `list-cameras`
    #[clap(long = "list-formats", group = "info")]
    pub list_formats: Option<IndexKind>, // Camera index

    /// List supported resolutions for a specific camera using the index from `list-cameras`
    #[clap(long = "list-resolutions", group = "info")]
    pub list_resolutions: Option<IndexKind>, // Camera index
}

#[derive(Args, Debug, Clone)]
pub struct TestCamera {
    #[clap(long = "video-device-index")]
    pub video_device_index: IndexKind,
}

/// Camera capture and encoding settings shared by `stream` and `meeting join`.
#[derive(Args, Debug, Clone)]
pub struct CameraArgs {
    /// Resolution in WIDTHxHEIGHT format (e.g., 1920x1080)
    #[clap(long = "resolution", short = 'r')]
    #[clap(default_value = "1280x720")]
    pub resolution: String,

    /// Frame rate for the video stream.
    #[clap(long = "fps")]
    #[clap(default_value = "30")]
    pub fps: u32,

    #[clap(long = "bitrate-kbps")]
    #[clap(default_value = "500")]
    pub bitrate_kbps: u32,

    /// Controls the speed vs. quality tradeoff for VP9 encoding.
    ///
    /// The value ranges from `0` (slowest, best quality) to `15` (fastest, lowest quality).
    ///
    /// The cli does not allow selecting values below 4 because they are useless for realtime streaming.
    ///
    /// ## Valid Values:
    /// - `4` to `8`: **Fast encoding**, lower quality (good for real-time streaming, live video).
    /// - `9` to `15`: **Very fast encoding**, lowest quality, largest files (for ultra-low-latency applications).
    ///
    /// videocall-cli --vp9-cpu-used 5  # Fast encoding, good for live streaming
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u8).range(4..=15))]
    pub vp9_cpu_used: u8,

    /// Frame format to use for the video stream.
    /// Different cameras support different formats.
    /// Please use the `info` subcommand to list supported formats for a specific camera.
    #[arg(long, default_value_t = FrameFormat::NV12, value_parser = parse_frame_format)]
    pub frame_format: FrameFormat,
}

impl CameraArgs {
    /// `--resolution` as `(width, height)`.
    pub fn dimensions(&self) -> Result<(u32, u32), String> {
        parse_resolution(&self.resolution)
    }
}

/// Parses `WIDTHxHEIGHT` (both positive and even, as the VP9 encoder needs).
pub fn parse_resolution(text: &str) -> Result<(u32, u32), String> {
    let (w, h) = text
        .split_once('x')
        .ok_or_else(|| format!("invalid resolution '{text}': expected WIDTHxHEIGHT"))?;
    let parse = |s: &str| {
        s.trim()
            .parse::<u32>()
            .ok()
            .filter(|v| *v > 0 && v % 2 == 0)
            .ok_or_else(|| format!("invalid resolution '{text}': sides must be even and positive"))
    };
    Ok((parse(w)?, parse(h)?))
}

/// The stderr line for `--insecure-skip-verify`, if set: the relay's
/// certificate is not checked, so anyone on the path can be the relay.
pub fn insecure_warning(insecure_skip_verify: bool) -> Option<&'static str> {
    insecure_skip_verify.then_some(
        "warning: --insecure-skip-verify: the relay's TLS certificate is not checked; \
         anyone on the network path can read or change this call",
    )
}

/// Frame rates the camera path supports.
pub const VALID_FRAMERATES: [u32; 4] = [10, 15, 30, 60];

/// The default for `meeting join --max-decoded-peers`: 2 on 64-bit ARM boards
/// (Raspberry Pi class), 4 elsewhere.
pub const fn default_max_decoded_peers() -> usize {
    if cfg!(target_arch = "aarch64") && !cfg!(target_os = "macos") {
        2
    } else {
        4
    }
}

/// Parses one `--url`: an https:// (WebTransport) or wss:// (WebSocket)
/// URL, or ws:// to a relay on this machine (a dev stack). Anything else is
/// a usage error before any network call.
pub fn parse_relay_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|e| format!("not a URL: {e}"))?;
    match crate::relays::refusal(&url) {
        Some(crate::relays::RelaysError::Plaintext(_)) => {
            return Err(
                "ws:// is only for a relay on this machine (a dev stack); use wss://".into(),
            );
        }
        Some(_) => {
            return Err(format!(
                "unsupported scheme {}: use https:// for WebTransport or wss:// for WebSocket",
                url.scheme()
            ));
        }
        None => {}
    }
    if url.host_str().is_none() {
        return Err("the URL has no host".into());
    }
    Ok(url)
}

/// Checks a `--display-name` with the rule the browser and the server use
/// (`videocall_types::validation::validate_display_name`: a name in any
/// script, normalized, spaces collapsed, 1 to 50 characters, no symbols,
/// controls or mixed-script words) and returns the normalized name. A failure is a clap usage error
/// (exit 2) raised before any network call.
pub fn parse_display_name(raw: &str) -> Result<String, String> {
    videocall_types::validation::validate_display_name(raw)
}

/// `meeting join`: see and hear the other participants from the terminal,
/// and send your microphone and, if you pick one, your camera.
///
/// The meeting must exist: create it with `videocall-cli meeting create` or
/// in a browser. The microphone starts muted (unless `--unmuted`) and the
/// camera starts off.
#[derive(Args, Debug, Clone)]
pub struct JoinMeetingArgs {
    /// Relay URL; repeat it or separate with commas. https:// connects over
    /// WebTransport, wss:// over WebSocket (the fallback when UDP is
    /// blocked). Every URL is tried at once and the fastest one carries the
    /// call. The i-th https and i-th wss URL are the same relay. Default:
    /// us-east over both.
    #[clap(
        long = "url",
        value_parser = parse_relay_url,
        value_delimiter = ',',
        default_values = crate::relays::DEFAULT_RELAY_URLS
    )]
    pub url: Vec<Url>,

    #[command(flatten)]
    pub api: ApiArgs,

    /// Web app origin for the invite link, e.g. https://app.videocall.rs.
    /// Default: the API origin with a leading `api.` swapped for `app.`;
    /// without one there is no link to show.
    #[clap(long = "app-url", env = "VIDEOCALL_APP_URL")]
    pub app_url: Option<Url>,

    /// Meeting (call) ID to join.
    #[clap(long = "meeting-id")]
    pub meeting_id: String,

    /// Name other participants see: letters in any script, digits, spaces
    /// and name punctuation (apostrophes, hyphens, periods, underscores), up
    /// to 50 characters. Without it the server uses your account's name.
    #[clap(
        long = "display-name",
        env = "VIDEOCALL_DISPLAY_NAME",
        value_parser = parse_display_name
    )]
    pub display_name: Option<String>,

    /// Microphone to capture, by exact device name. `default` is the system
    /// default input; `none` disables the microphone.
    ///
    /// List names with `videocall-cli info --list-audio-devices`.
    #[clap(long = "audio-device", short = 'a', default_value = "default")]
    pub audio_device: String,

    /// Start with the microphone on instead of muted.
    #[clap(long = "unmuted")]
    pub unmuted: bool,

    /// Camera to offer, by index or name (see `videocall-cli info
    /// --list-cameras`). Without it the first camera the system lists is
    /// offered. The camera always starts off.
    #[clap(long = "video-device-index", short = 'v')]
    pub video_device_index: Option<IndexKind>,

    #[command(flatten)]
    pub camera: CameraArgs,

    /// Speaker or headphones, by exact device name. Default: the system
    /// default output.
    #[clap(long = "audio-output-device")]
    pub audio_output_device: Option<String>,

    /// Skip TLS certificate verification (testing only).
    #[clap(long = "insecure-skip-verify")]
    pub insecure_skip_verify: bool,

    /// Write the log here instead of the default
    /// (`$XDG_STATE_HOME/videocall-cli/meeting.log`, or
    /// `~/Library/Logs/videocall-cli/meeting.log` on macOS).
    #[clap(long = "log-file")]
    pub log_file: Option<std::path::PathBuf>,

    /// Decode video for at most this many visible peers at once.
    #[clap(long = "max-decoded-peers", default_value_t = default_max_decoded_peers())]
    pub max_decoded_peers: usize,

    /// Perform NSS-compatible TLS key logging to the file in `SSLKEYLOGFILE`.
    #[clap(long = "debug-keylog", hide = true)]
    pub keylog: bool,

    #[command(flatten)]
    pub tui: crate::call::tui::TuiArgs,

    /// Print the call state as plain lines instead of the terminal UI
    /// (for testing over ssh and in logs).
    #[clap(long = "debug-no-tui", hide = true)]
    pub debug_no_tui: bool,
}

impl JoinMeetingArgs {
    /// The invite link, `<app origin>/meeting/<id>`, or `None` when no app
    /// origin is known (see `--app-url`).
    pub fn invite_url(&self) -> Option<String> {
        invite_url(&self.api.api_url, self.app_url.as_ref(), &self.meeting_id)
    }
}

/// `<app origin>/meeting/<id>`: `app` when given, else `api` with a leading
/// `api.` host label swapped for `app.` (same scheme and port). Any other
/// API host gives `None` rather than a guess. The id is percent-encoded as
/// one path segment.
pub fn invite_url(api: &Url, app: Option<&Url>, meeting_id: &str) -> Option<String> {
    let mut origin = match app {
        Some(app) => app.clone(),
        None => {
            let host = api.host_str()?.strip_prefix("api.")?;
            if host.is_empty() {
                return None;
            }
            let mut url = api.clone();
            url.set_host(Some(&format!("app.{host}"))).ok()?;
            url
        }
    };
    if origin.cannot_be_a_base() || origin.host_str().is_none() {
        return None;
    }
    origin.set_query(None);
    origin.set_fragment(None);
    origin.set_path("");
    origin
        .path_segments_mut()
        .ok()?
        .clear()
        .push("meeting")
        .push(meeting_id);
    Some(origin.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `stream --insecure-skip-verify` says so on stderr.
    #[test]
    fn skipping_verification_is_said_out_loud() {
        assert_eq!(insecure_warning(false), None);
        assert!(insecure_warning(true).is_some_and(|line| line.contains("not checked")));
    }

    /// `--url ws://` off this machine is a usage error.
    #[test]
    fn a_plaintext_relay_url_must_be_loopback() {
        assert!(parse_relay_url("ws://127.0.0.1:8080").is_ok());
        assert!(parse_relay_url("wss://relay.example.com").is_ok());
        let refused = parse_relay_url("ws://relay.example.com").expect_err("plaintext");
        assert!(
            refused.contains("only for a relay on this machine"),
            "{refused}"
        );
        assert!(parse_relay_url("http://localhost:4433").is_err());
    }

    #[test]
    fn the_invite_link_follows_the_configured_server() {
        let url = |s: &str| Url::parse(s).expect("url");
        assert_eq!(
            invite_url(&url("https://api.videocall.rs"), None, "standup").as_deref(),
            Some("https://app.videocall.rs/meeting/standup")
        );
        assert_eq!(
            invite_url(&url("http://api.staging.example:8081/x"), None, "a b").as_deref(),
            Some("http://app.staging.example:8081/meeting/a%20b")
        );
        assert_eq!(
            invite_url(&url("http://localhost:8081"), None, "m"),
            None,
            "an overridden API without `api.` never falls back to production"
        );
        assert_eq!(
            invite_url(
                &url("http://localhost:8081"),
                Some(&url("http://localhost:3001/ignored?q=1")),
                "m/../x"
            )
            .as_deref(),
            Some("http://localhost:3001/meeting/m%2F..%2Fx")
        );
    }

    #[test]
    fn resolution_parses_and_rejects() {
        assert_eq!(parse_resolution("1280x720"), Ok((1280, 720)));
        assert!(parse_resolution("1280").is_err());
        assert!(parse_resolution("0x720").is_err());
        assert!(parse_resolution("641x480").is_err());
        assert!(parse_resolution("axb").is_err());
    }

    /// The relay URLs `stream` or `meeting join` parsed from `urls`.
    fn relay_urls(command: &[&str], urls: &[&str]) -> Result<Vec<String>, clap::Error> {
        let mut argv = vec!["videocall-cli"];
        argv.extend_from_slice(command);
        argv.extend_from_slice(&["--meeting-id", "m1"]);
        argv.extend_from_slice(urls);
        let opt = Opt::try_parse_from(argv)?;
        let urls = match opt.mode {
            Mode::Stream(stream) => stream.url,
            Mode::Meeting(MeetingCommand::Join(call)) => call.url,
            _ => panic!("expected stream or meeting join"),
        };
        Ok(urls.iter().map(|url| url.to_string()).collect())
    }

    /// `--url` takes a comma list, repetition, or both, on both commands.
    #[test]
    fn relay_urls_accept_commas_and_repetition() {
        let two = vec!["wss://a.example/", "https://b.example/"];
        for command in [&["stream"][..], &["meeting", "join"][..]] {
            let listed = relay_urls(command, &["--url", "wss://a.example,https://b.example"]);
            assert_eq!(listed.expect("comma list"), two);
            let repeated = relay_urls(
                command,
                &["--url", "wss://a.example", "--url", "https://b.example"],
            );
            assert_eq!(repeated.expect("repeated"), two);
            let mixed = relay_urls(
                command,
                &[
                    "--url",
                    "wss://a.example,https://b.example",
                    "--url",
                    "wss://c.example",
                ],
            );
            assert_eq!(
                mixed.expect("mixed"),
                ["wss://a.example/", "https://b.example/", "wss://c.example/"]
            );
        }
    }

    /// Every element of a comma list goes through `parse_relay_url`, and a
    /// comma can no longer hide inside one value.
    #[test]
    fn a_bad_element_in_a_url_list_is_a_usage_error() {
        for command in [&["stream"][..], &["meeting", "join"][..]] {
            let bad_scheme = relay_urls(command, &["--url", "wss://a.example,http://b.example"]);
            assert!(bad_scheme.is_err(), "http:// element must be refused");
            let comma_in_path = relay_urls(command, &["--url", "wss://a.example/x,y"]);
            assert!(comma_in_path.is_err(), "`y` alone is not a URL");
        }
    }

    /// Without `--url` both commands get the default pair.
    #[test]
    fn relay_urls_default_when_absent() {
        let defaults: Vec<String> = crate::relays::DEFAULT_RELAY_URLS
            .iter()
            .map(|url| Url::parse(url).expect("url").to_string())
            .collect();
        assert_eq!(
            relay_urls(&["meeting", "join"], &[]).expect("defaults"),
            defaults
        );
        assert_eq!(
            relay_urls(&["stream"], &[]).expect("default"),
            ["https://webtransport-us-east.webtransport.video/"]
        );
    }

    #[test]
    fn meeting_join_flags_parse() {
        let opt = Opt::try_parse_from([
            "videocall-cli",
            "meeting",
            "join",
            "--meeting-id",
            "m1",
            "--debug-no-tui",
        ])
        .expect("parses");
        let Mode::Meeting(MeetingCommand::Join(call)) = opt.mode else {
            panic!("expected meeting join");
        };
        assert_eq!(call.meeting_id, "m1");
        assert_eq!(call.audio_device, "default");
        assert!(!call.unmuted);
        assert!(call.video_device_index.is_none());
        assert!(call.debug_no_tui);
        assert_eq!(call.max_decoded_peers, default_max_decoded_peers());
        assert_eq!(call.camera.resolution, "1280x720");
    }

    fn join_name(args: &[&str]) -> Result<Option<String>, clap::Error> {
        let mut argv = vec!["videocall-cli", "meeting", "join", "--meeting-id", "m1"];
        argv.extend_from_slice(args);
        let opt = Opt::try_parse_from(argv)?;
        let Mode::Meeting(MeetingCommand::Join(join)) = opt.mode else {
            panic!("expected meeting join");
        };
        Ok(join.display_name)
    }

    #[test]
    fn display_name_flag_is_optional_and_normalized() {
        // The env var is read by clap; keep this test the only one using it.
        std::env::remove_var("VIDEOCALL_DISPLAY_NAME");
        assert_eq!(join_name(&[]).expect("parses"), None);
        assert_eq!(
            join_name(&["--display-name", "  Ana   O'Neil "]).expect("parses"),
            Some("Ana O'Neil".to_string())
        );
        std::env::set_var("VIDEOCALL_DISPLAY_NAME", "Env_Name-1");
        let from_env = join_name(&[]);
        let flag_wins = join_name(&["--display-name", "Flag"]);
        std::env::remove_var("VIDEOCALL_DISPLAY_NAME");
        assert_eq!(from_env.expect("parses"), Some("Env_Name-1".to_string()));
        assert_eq!(flag_wins.expect("parses"), Some("Flag".to_string()));
    }

    #[test]
    fn display_name_validation_table() {
        let ok = [
            "Ana",
            "a",
            "Ana O'Neil",
            "x-y_z 9",
            "dot.name",
            "Jos\u{e9}",
            "\u{674e}\u{660e}",
            "\u{41e}\u{43b}\u{435}\u{43d}\u{430} Smith",
            &"n".repeat(50),
        ];
        for name in ok {
            assert_eq!(parse_display_name(name).as_deref(), Ok(name), "{name:?}");
        }
        let too_long = "n".repeat(51);
        let bad = [
            "",
            "   ",
            "\t\n",
            too_long.as_str(),
            "a@b",
            "emoji \u{1f600}",
            "esc\u{1b}[2J",
            // A Cyrillic A in a Latin word.
            "\u{410}lice",
        ];
        for name in bad {
            assert!(parse_display_name(name).is_err(), "{name:?} must fail");
        }
        // A rejected name is a usage error and one line.
        let err = join_name(&["--display-name", "a@b"]).expect_err("rejected");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert_eq!(err.exit_code(), 2);
        assert!(join_name(&["--display-name", "   "]).is_err());
    }

    #[test]
    fn meeting_join_takes_the_call_flags_and_needs_a_meeting() {
        let opt = Opt::try_parse_from([
            "videocall-cli",
            "meeting",
            "join",
            "--meeting-id",
            "m1",
            "-a",
            "none",
            "--unmuted",
            "-v",
            "0",
            "--max-decoded-peers",
            "1",
            "--color",
            "never",
            "--ascii",
        ])
        .expect("parses");
        let Mode::Meeting(MeetingCommand::Join(join)) = opt.mode else {
            panic!("expected meeting join");
        };
        assert_eq!(join.audio_device, "none");
        assert!(join.unmuted && join.tui.ascii);
        assert!(matches!(join.video_device_index, Some(IndexKind::Index(0))));
        assert_eq!(join.max_decoded_peers, 1);
        assert!(Opt::try_parse_from(["videocall-cli", "meeting", "join"]).is_err());
        // There is no top-level `call`.
        assert!(Opt::try_parse_from(["videocall-cli", "call", "--meeting-id", "m1"]).is_err());
    }

    #[test]
    fn stream_keeps_its_flags() {
        let opt = Opt::try_parse_from([
            "videocall-cli",
            "stream",
            "--meeting-id",
            "m1",
            "-v",
            "0",
            "-r",
            "640x480",
            "--fps",
            "15",
            "--bitrate-kbps",
            "300",
            "--vp9-cpu-used",
            "6",
            "--frame-format",
            "YUYV",
        ])
        .expect("parses");
        let Mode::Stream(stream) = opt.mode else {
            panic!("expected stream");
        };
        assert_eq!(stream.camera.resolution, "640x480");
        assert_eq!(stream.camera.fps, 15);
        assert_eq!(stream.camera.bitrate_kbps, 300);
        assert_eq!(stream.camera.vp9_cpu_used, 6);
        assert!(matches!(stream.camera_device(), Ok(IndexKind::Index(0))));
    }

    fn stream(args: &[&str]) -> Stream {
        let mut argv = vec!["videocall-cli", "stream", "--meeting-id", "m1"];
        argv.extend_from_slice(args);
        let Mode::Stream(stream) = Opt::try_parse_from(argv).expect("parses").mode else {
            panic!("expected stream");
        };
        stream
    }

    /// `-a none` turns the microphone off as in `meeting join`; leaving
    /// `-a` out means no microphone.
    #[test]
    fn stream_takes_none_for_no_microphone() {
        assert_eq!(stream(&["-a", "none"]).microphone(), None);
        assert_eq!(stream(&["-a", "NONE"]).microphone(), None);
        assert_eq!(stream(&[]).microphone(), None, "omitted: video only");
        assert_eq!(
            stream(&["-a", "default"]).microphone().as_deref(),
            Some("default")
        );
        assert_eq!(
            stream(&["-a", "MacBook Pro Microphone"])
                .microphone()
                .as_deref(),
            Some("MacBook Pro Microphone")
        );
    }

    /// The test pattern opens no camera, so it needs no `-v`; a camera
    /// still does.
    #[test]
    fn the_test_pattern_needs_no_camera_index() {
        assert!(stream(&["--debug-send-test-pattern"])
            .camera_device()
            .is_ok());
        assert!(stream(&[]).camera_device().is_err());
        assert!(matches!(
            stream(&["-v", "2"]).camera_device(),
            Ok(IndexKind::Index(2))
        ));
    }

    /// `stream --debug-send-test-pattern` without `-v` streams the pattern
    /// without asking for a camera at all.
    #[test]
    fn the_test_pattern_streams_without_a_camera() {
        assert_eq!(
            stream(&["--debug-send-test-pattern"]).start(),
            StreamStart::TestPattern
        );
        assert_eq!(
            stream(&["--debug-send-test-pattern", "-v", "1"]).start(),
            StreamStart::TestPattern
        );
        assert_eq!(stream(&["-v", "1"]).start(), StreamStart::Camera);
        assert_eq!(stream(&[]).start(), StreamStart::ListCameras);
    }

    /// `--url` repeats; one https URL is a single WebTransport
    /// relay; nothing given is us-east over WebTransport.
    #[test]
    fn url_repeats_and_its_scheme_picks_the_transport() {
        use crate::relays::Relays;
        use videocall_core::model::TransportKind;
        let defaults = stream(&[]).url;
        assert_eq!(
            defaults.iter().map(Url::as_str).collect::<Vec<_>>(),
            vec!["https://webtransport-us-east.webtransport.video/"]
        );
        let single = stream(&["--url", "https://127.0.0.1:4433"]).url;
        let candidates = Relays::parse(&single).expect("relays").candidates();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].transport, TransportKind::WebTransport);
        let both = stream(&["--url", "https://a.example", "--url", "wss://b.example"]).url;
        assert_eq!(both.len(), 2);
        let mut argv = vec!["videocall-cli", "meeting", "join", "--meeting-id", "m1"];
        argv.extend(["--url", "wss://ws.example", "--url", "https://wt.example"]);
        let Mode::Meeting(MeetingCommand::Join(join)) =
            Opt::try_parse_from(argv).expect("parses").mode
        else {
            panic!("expected meeting join");
        };
        assert_eq!(join.url.len(), 2);
        for bad in ["http://relay.example", "ftp://relay.example", "not a url"] {
            assert!(
                Opt::try_parse_from(["videocall-cli", "stream", "--meeting-id", "m", "--url", bad])
                    .is_err(),
                "{bad}"
            );
        }
    }
}
