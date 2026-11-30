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

mod audio_producer;
mod config;
mod constants;
mod gif_clip;
mod send_drops;
mod token;
mod video_encoder; // VP9 encoder from videocall-cli
mod video_producer;
mod webtransport_client;

use anyhow::Context;
use audio_producer::AudioProducer;
use config::{BotConfig, ClientConfig};
use gif_clip::GifClip;
use std::sync::Arc;
use std::time::Duration;
use token::RoomTokenSigner;
use tokio::sync::mpsc;
use tokio::time;
use tracing::{error, info, warn};
use video_producer::{VideoProducer, VideoSettings, VideoSource, VIDEO_HEIGHT, VIDEO_WIDTH};
use webtransport_client::WebTransportClient;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Initialize logging
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    info!("Starting videocall synthetic client bot");

    // Load configuration
    let config = BotConfig::from_env_or_default()?;
    info!("Loaded configuration for {} clients", config.clients.len());

    let signer = RoomTokenSigner::from_env()?;

    let server_url = config.server_url()?;
    let ramp_up_delay = Duration::from_millis(config.ramp_up_delay_ms.unwrap_or(1000));
    let insecure = config.insecure.unwrap_or(false);

    let video_bitrate_kbps = config.video_bitrate_kbps();

    if insecure {
        warn!("WARNING: Certificate verification disabled - connection is insecure!");
    }

    // Decode every client's GIF before any client connects, so a bad file
    // stops the bot at startup.
    let mut clips = Vec::with_capacity(config.clients.len());
    for client_config in &config.clients {
        let clip = match (&client_config.video, client_config.enable_video) {
            (Some(path), true) => {
                let clip = GifClip::load(path, VIDEO_WIDTH, VIDEO_HEIGHT)
                    .with_context(|| format!("client {}", client_config.user_id))?;
                info!(
                    "Loaded {} ({} frames, {} ms loop) for {}",
                    path.display(),
                    clip.frame_count(),
                    clip.duration_ms(),
                    client_config.user_id
                );
                Some(Arc::new(clip))
            }
            _ => None,
        };
        clips.push(clip);
    }

    // Start clients with linear ramp-up
    let mut client_handles = Vec::new();
    let total_clients = config.clients.len();

    for (index, (client_config, clip)) in config.clients.into_iter().zip(clips).enumerate() {
        info!(
            "Starting client {} ({}, \"{}\") - audio: {}, video: {}",
            index,
            client_config.user_id,
            client_config.display_name(),
            client_config.enable_audio,
            client_config.enable_video
        );

        let server_url_clone = server_url.clone();
        let signer = signer.clone();
        let video_source = match clip {
            Some(clip) => VideoSource::Clip(clip),
            // The bundled JPEGs sit in the bot's working directory.
            None => VideoSource::JpegSequence(".".to_string()),
        };
        let video_settings = VideoSettings {
            fps: client_config.video_fps(),
            bitrate_kbps: video_bitrate_kbps,
        };
        let handle = tokio::spawn(async move {
            if let Err(e) = run_client(
                client_config,
                server_url_clone,
                insecure,
                signer,
                video_source,
                video_settings,
            )
            .await
            {
                error!("Client failed: {}", e);
            }
        });

        client_handles.push(handle);

        // Linear ramp-up delay between client starts
        if index < total_clients - 1 {
            info!(
                "Waiting {}ms before starting next client",
                ramp_up_delay.as_millis()
            );
            time::sleep(ramp_up_delay).await;
        }
    }

    info!("All clients started, waiting for completion");

    // Wait for all clients to complete
    for handle in client_handles {
        let _ = handle.await;
    }

    info!("All clients finished");
    Ok(())
}

async fn run_client(
    config: ClientConfig,
    server_url: url::Url,
    insecure: bool,
    signer: RoomTokenSigner,
    video_source: VideoSource,
    video_settings: VideoSettings,
) -> anyhow::Result<()> {
    info!("Initializing client: {}", config.user_id);

    // Create WebTransport client and connect
    let mut client = WebTransportClient::new(config.clone());
    client.connect(&server_url, insecure, &signer).await?;

    // Create packet channel for media producers
    let (packet_tx, packet_rx) = mpsc::channel::<Vec<u8>>(100);

    // Start packet sender task
    client.start_packet_sender(packet_rx).await;

    // Start media producers based on configuration
    let mut audio_producer: Option<AudioProducer> = None;
    let mut video_producer: Option<VideoProducer> = None;

    if config.enable_audio {
        info!("Starting audio producer for {}", config.user_id);
        match AudioProducer::from_wav_file(
            config.user_id.clone(),
            "BundyBests2.wav",
            packet_tx.clone(),
        ) {
            Ok(producer) => {
                audio_producer = Some(producer);
                info!("Audio producer started for {}", config.user_id);
            }
            Err(e) => {
                warn!(
                    "Failed to start audio producer for {}: {}",
                    config.user_id, e
                );
            }
        }
    }

    if config.enable_video {
        info!("Starting video producer for {}", config.user_id);
        match VideoProducer::new(
            config.user_id.clone(),
            video_source,
            video_settings,
            packet_tx.clone(),
        ) {
            Ok(producer) => {
                video_producer = Some(producer);
                info!("Video producer started for {}", config.user_id);
            }
            Err(e) => {
                warn!(
                    "Failed to start video producer for {}: {}",
                    config.user_id, e
                );
            }
        }
    }

    info!(
        "Client {} running with audio: {}, video: {}",
        config.user_id,
        audio_producer.is_some(),
        video_producer.is_some()
    );

    // Keep the client running
    // In a real scenario, you might want to run for a specific duration or until a signal
    tokio::signal::ctrl_c().await?;

    info!("Shutting down client: {}", config.user_id);

    // Clean shutdown
    client.stop();
    if let Some(mut audio) = audio_producer {
        audio.stop();
    }
    if let Some(mut video) = video_producer {
        video.stop();
    }

    info!("Client {} shut down cleanly", config.user_id);
    Ok(())
}
