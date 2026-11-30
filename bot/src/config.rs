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

use anyhow::{anyhow, Context};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use url::Url;
use videocall_types::validation::parse_display_name;

/// Video bitrate every bot encodes at unless the config says otherwise.
pub const DEFAULT_VIDEO_BITRATE_KBPS: u32 = 500;

/// Video frame rate every bot encodes at unless its client entry says otherwise.
pub const DEFAULT_VIDEO_FPS: u32 = 30;

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct BotConfig {
    pub ramp_up_delay_ms: Option<u64>,
    pub server_url: String,
    pub insecure: Option<bool>, // Skip certificate verification
    /// VP9 target bitrate for every bot's video, in kbps. Defaults to 500.
    #[serde(default)]
    pub video_bitrate_kbps: Option<u32>,
    pub clients: Vec<ClientConfig>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ClientConfig {
    pub user_id: String,
    pub meeting_id: String,
    pub enable_audio: bool,
    pub enable_video: bool,
    /// Name shown to other participants. Defaults to `user_id`. After loading
    /// it holds the normalised form that `parse_display_name` returned.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Animated GIF to loop as this bot's camera. A relative path is resolved
    /// against the config file's directory at load time. Without it the bot
    /// cycles the bundled JPEG frames.
    #[serde(default)]
    pub video: Option<PathBuf>,
    /// Encoder frame rate for this bot's video. Defaults to 30.
    #[serde(default)]
    pub video_fps: Option<u32>,
}

impl ClientConfig {
    /// The name the bot signs into its room token.
    pub fn display_name(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.user_id)
    }

    /// The encoder frame rate for this bot's video.
    pub fn video_fps(&self) -> u32 {
        self.video_fps.unwrap_or(DEFAULT_VIDEO_FPS)
    }
}

impl BotConfig {
    /// Reads a YAML config, resolves each client's `video` path against the
    /// file's directory and validates every display name.
    pub fn from_file(path: &str) -> anyhow::Result<Self> {
        let content =
            fs::read_to_string(path).with_context(|| format!("cannot read config {path}"))?;
        let mut config: BotConfig =
            serde_yaml::from_str(&content).with_context(|| format!("cannot parse {path}"))?;
        let base_dir = Path::new(path).parent().unwrap_or_else(|| Path::new(""));
        config.resolve_video_paths(base_dir);
        config.validate()?;
        Ok(config)
    }

    pub fn from_env_or_default() -> anyhow::Result<Self> {
        // Try to load from config file first
        if let Ok(config_path) = std::env::var("BOT_CONFIG_PATH") {
            let mut config = Self::from_file(&config_path)?;
            config.override_room(std::env::var("ROOM").ok().as_deref());
            return Ok(config);
        }

        // Fallback to environment variables (backwards compatibility)
        let server_url = std::env::var("SERVER_URL")
            .unwrap_or_else(|_| "https://webtransport-us-east.webtransport.video".to_string());

        let n_clients = std::env::var("N_CLIENTS")
            .unwrap_or_else(|_| "1".to_string())
            .parse::<usize>()
            .unwrap_or(1);

        let default_meeting_id = std::env::var("ROOM").unwrap_or_else(|_| "test-room".to_string());

        // Each client gets individual settings - audio, video, and meeting_id
        let mut clients = Vec::new();
        for i in 0..n_clients {
            // Check for per-client env vars first, then default to global/defaults
            let client_enable_audio = std::env::var(format!("CLIENT_{i}_ENABLE_AUDIO"))
                .unwrap_or_else(|_| "true".to_string())
                .parse::<bool>()
                .unwrap_or(true);
            let client_enable_video = std::env::var(format!("CLIENT_{i}_ENABLE_VIDEO"))
                .unwrap_or_else(|_| "true".to_string())
                .parse::<bool>()
                .unwrap_or(true);
            let client_meeting_id = std::env::var(format!("CLIENT_{i}_MEETING_ID"))
                .unwrap_or_else(|_| default_meeting_id.clone());

            clients.push(ClientConfig {
                user_id: format!("bot{i:03}"),
                meeting_id: client_meeting_id,
                enable_audio: client_enable_audio,
                enable_video: client_enable_video,
                display_name: None,
                video: None,
                video_fps: None,
            });
        }

        // Check for insecure flag
        let insecure = std::env::var("INSECURE")
            .unwrap_or_else(|_| "false".to_string())
            .parse::<bool>()
            .unwrap_or(false);

        let mut config = BotConfig {
            ramp_up_delay_ms: Some(1000),
            server_url,
            insecure: Some(insecure),
            video_bitrate_kbps: None,
            clients,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn server_url(&self) -> anyhow::Result<Url> {
        Url::parse(&self.server_url).map_err(|e| anyhow::anyhow!("Invalid server URL: {e}"))
    }

    /// The VP9 target bitrate for every bot's video, in kbps.
    pub fn video_bitrate_kbps(&self) -> u32 {
        self.video_bitrate_kbps
            .unwrap_or(DEFAULT_VIDEO_BITRATE_KBPS)
    }

    /// Puts every client in `room` when it is set and not blank.
    pub fn override_room(&mut self, room: Option<&str>) {
        if let Some(room) = room.map(str::trim).filter(|room| !room.is_empty()) {
            for client in &mut self.clients {
                client.meeting_id = room.to_string();
            }
        }
    }

    /// Makes every relative `video` path relative to `base_dir` instead.
    fn resolve_video_paths(&mut self, base_dir: &Path) {
        for client in &mut self.clients {
            if let Some(video) = client.video.as_mut() {
                if video.is_relative() {
                    *video = base_dir.join(&*video);
                }
            }
        }
    }

    /// Checks the numeric settings and replaces each display name with the
    /// normalised form the server would store, failing on the first client
    /// whose name `parse_display_name` refuses.
    fn validate(&mut self) -> anyhow::Result<()> {
        if self.video_bitrate_kbps == Some(0) {
            return Err(anyhow!("video_bitrate_kbps must be greater than 0"));
        }
        for client in &mut self.clients {
            if client.video_fps == Some(0) {
                return Err(anyhow!(
                    "client {}: video_fps must be greater than 0",
                    client.user_id
                ));
            }
            let name = parse_display_name(client.display_name()).map_err(|e| {
                anyhow!(
                    "client {}: display name {:?} is refused: {e}",
                    client.user_id,
                    client.display_name()
                )
            })?;
            client.display_name = Some(name.as_str().to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> anyhow::Result<BotConfig> {
        let mut config: BotConfig = serde_yaml::from_str(yaml)?;
        config.resolve_video_paths(Path::new("/configs"));
        config.validate()?;
        Ok(config)
    }

    const TWO_CLIENTS: &str = r#"
server_url: "https://example.test"
video_bitrate_kbps: 150
clients:
  - user_id: "goron-king"
    meeting_id: "demo"
    enable_audio: false
    enable_video: true
    display_name: "Goron King"
    video: "assets/characters/goron-king.gif"
    video_fps: 10
  - user_id: "bot001"
    meeting_id: "demo"
    enable_audio: true
    enable_video: true
"#;

    #[test]
    fn optional_fields_parse_and_default() {
        let config = parse(TWO_CLIENTS).expect("config");
        assert_eq!(config.video_bitrate_kbps(), 150);

        let character = &config.clients[0];
        assert_eq!(character.display_name(), "Goron King");
        assert_eq!(character.video_fps(), 10);
        assert_eq!(
            character.video.as_deref(),
            Some(Path::new("/configs/assets/characters/goron-king.gif"))
        );

        let plain = &config.clients[1];
        assert_eq!(plain.display_name(), "bot001");
        assert_eq!(plain.video_fps(), DEFAULT_VIDEO_FPS);
        assert!(plain.video.is_none());
    }

    #[test]
    fn bitrate_defaults_to_500() {
        let config = parse(
            r#"
server_url: "https://example.test"
clients: []
"#,
        )
        .expect("config");
        assert_eq!(config.video_bitrate_kbps(), DEFAULT_VIDEO_BITRATE_KBPS);
    }

    #[test]
    fn absolute_video_path_is_kept() {
        let config = parse(
            r#"
server_url: "https://example.test"
clients:
  - user_id: "link"
    meeting_id: "demo"
    enable_audio: false
    enable_video: true
    video: "/srv/link.gif"
"#,
        )
        .expect("config");
        assert_eq!(
            config.clients[0].video.as_deref(),
            Some(Path::new("/srv/link.gif"))
        );
    }

    #[test]
    fn refused_display_name_names_the_client() {
        let err = parse(
            r#"
server_url: "https://example.test"
clients:
  - user_id: "zelda"
    meeting_id: "demo"
    enable_audio: false
    enable_video: true
    display_name: "   "
"#,
        )
        .expect_err("blank name must be refused");
        assert!(err.to_string().contains("client zelda"), "{}", err);
    }

    #[test]
    fn zero_fps_is_refused() {
        let err = parse(
            r#"
server_url: "https://example.test"
clients:
  - user_id: "saria"
    meeting_id: "demo"
    enable_audio: false
    enable_video: true
    video_fps: 0
"#,
        )
        .expect_err("zero fps must be refused");
        assert!(err.to_string().contains("client saria"), "{}", err);
    }

    #[test]
    fn room_override_replaces_every_meeting_id() {
        let mut config = parse(TWO_CLIENTS).expect("config");
        config.override_room(None);
        config.override_room(Some(""));
        config.override_room(Some("  \t"));
        assert!(config.clients.iter().all(|c| c.meeting_id == "demo"));
        config.override_room(Some("standup"));
        assert!(config.clients.iter().all(|c| c.meeting_id == "standup"));
    }

    #[test]
    fn shipped_configs_load() {
        let dir = env!("CARGO_MANIFEST_DIR");
        for name in ["config.yaml", "config.characters.yaml"] {
            let path = format!("{dir}/{name}");
            let config = BotConfig::from_file(&path)
                .unwrap_or_else(|e| panic!("{} does not load: {:#}", name, e));
            assert!(!config.clients.is_empty(), "{} has no clients", name);
        }
        let characters =
            BotConfig::from_file(&format!("{dir}/config.characters.yaml")).expect("characters");
        let names: Vec<&str> = characters
            .clients
            .iter()
            .map(ClientConfig::display_name)
            .collect();
        assert_eq!(names, ["Link", "Ganon", "Zelda", "Saria", "Goron King"]);
        assert!(characters.clients.iter().all(|c| c
            .video
            .as_deref()
            .is_some_and(|video| video.starts_with(dir))));
    }
}
