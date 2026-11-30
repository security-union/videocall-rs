# Videocall Synthetic Client Bot

Enhanced bot that streams synthetic audio and video to videocall-rs for load testing and scale validation.

## Features

- **WebTransport Client**: Connects using WebTransport instead of WebSocket
- **Audio Streaming**: Loops WAV files and encodes to Opus (50fps, 20ms packets)
- **Video Streaming**: Cycles through JPEG images and sends mock video packets (30fps)
- **Per-Client Configuration**: Individual audio/video settings per client
- **Linear Ramp-up**: Configurable delay between client starts
- **Multi-Client Support**: Run multiple synthetic clients per container

## Authentication

The relay only accepts `/lobby?token=<JWT>`. The bot signs its own room tokens with `JWT_SECRET` from the environment, so it only works against a deployment whose secret you hold, and it exits if the variable is missing.

## Configuration

### Option 1: YAML Configuration File (Recommended)

Create a `config.yaml` file:

```yaml
ramp_up_delay_ms: 1000
server_url: "https://webtransport-us-east.webtransport.video"
clients:
  - user_id: "bot001"
    meeting_id: "test-room"
    enable_audio: true
    enable_video: false
  - user_id: "bot002"
    meeting_id: "test-room"
    enable_audio: false
    enable_video: true
```

Then run:
```bash
BOT_CONFIG_PATH=config.yaml cargo run
```

Setting `ROOM` next to `BOT_CONFIG_PATH` puts every client in that meeting, whatever `meeting_id` the file says.

Two optional settings make a run lighter on CPU and bandwidth:

- `video_bitrate_kbps` (top level): VP9 target bitrate for every bot. Default 500. It is a target, not a cap: at 1280x720 the encoder does not go below roughly 29 kbit per frame (about 290 kbps at 10 fps), so lower values have no effect at that size.
- `video_fps` (per client): encoder frame rate. Default 30.

When a bot's outgoing queue is full its packets are dropped, and the bot logs one line per second with the number it dropped.

### Option 2: Environment Variables (Backwards Compatible)

```bash
N_CLIENTS=3
SERVER_URL="https://webtransport-us-east.webtransport.video"
ROOM="test-room"
CLIENT_0_ENABLE_AUDIO=true
CLIENT_0_ENABLE_VIDEO=false
CLIENT_1_ENABLE_AUDIO=false  
CLIENT_1_ENABLE_VIDEO=true
CLIENT_2_ENABLE_AUDIO=true
CLIENT_2_ENABLE_VIDEO=true
cargo run
```

## Characters with their own video

Each client can have its own display name and its own looping GIF:

```yaml
clients:
  - user_id: "goron-king"
    display_name: "Goron King"
    meeting_id: "demo"
    enable_audio: false
    enable_video: true
    video: "assets/characters/goron-king.gif"
    video_fps: 10
```

- `display_name` is what other people see. It defaults to `user_id` and must pass the same name check the server uses, or the bot refuses to start and names the client.
- `video` is a path to an animated GIF, relative to the config file unless it is absolute. Without it the bot shows the bundled JPEG frames.

The bot decodes every GIF at startup, fits each frame into 1280x720 with black bars where the aspect ratio differs, and loops it. Each GIF frame stays up for its own delay (100 ms when the GIF gives none), so a clip plays at its own speed whatever `video_fps` is, as long as the encoder keeps up with that frame rate. A missing file, an empty GIF, or one that would take more than 256 MB once decoded stops the bot at startup.

`config.characters.yaml` puts five characters in the `demo` meeting. The GIFs are stored in Git LFS, so fetch them first:

```bash
git lfs pull
ROOM=my_meeting BOT_CONFIG_PATH=config.characters.yaml JWT_SECRET=... cargo run --release
```

Without `git lfs pull` the files are small pointer stubs, and the bot says so and exits.

## Assets

The bot includes pre-loaded media assets:

- **Audio**: `BundyBests2.wav` - Looped and encoded to Opus
- **Video**: `output_120.jpg` to `output_124.jpg` - Cycled as mock video frames

## Usage Examples

### Test Audio-Only Clients
```bash
BOT_CONFIG_PATH=config.yaml RUST_LOG=info cargo run
```

### Quick 10-Client Test
```bash
N_CLIENTS=10 ROOM="load-test" cargo run
```

### Docker Build
```bash
docker build -t videocall-synthetic-client .
```

## Media Protocol

- **Audio**: 50fps (20ms Opus packets) following neteq_player.rs pattern
- **Video**: 30fps (~33ms packets) with mock VP9 data
- **Transport**: WebTransport unidirectional streams
- **Format**: videocall-types protobuf MediaPacket

## TODO

- [ ] Add proper VP9 encoding (currently sends mock data)
- [ ] Add Helm chart for Kubernetes deployment  
- [ ] Add metrics collection and Prometheus export
- [ ] Add graceful shutdown handling
- [ ] Add configurable test duration

## Development

Compile and check:
```bash
cargo check
cargo clippy
cargo test
```

Run with debug logging:
```bash
RUST_LOG=debug cargo run
```