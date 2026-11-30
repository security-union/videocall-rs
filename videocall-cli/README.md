
# videocall-cli

<a href="https://crates.io/crates/videocall-cli"><img src="https://img.shields.io/crates/v/videocall-cli.svg" alt="Crates.io" height="28"></a>
<a href="https://github.com/security-union/videocall-rs"><img src="https://img.shields.io/badge/GitHub-videocall--rs-blue?logo=github" alt="GitHub" height="28"></a>

This is the terminal client for [videocall.rs](https://github.com/security-union/videocall-rs). It does two jobs, and both are first class. `videocall-cli stream` sends a camera and microphone, or a test pattern, into a meeting with no screen at all. `videocall-cli meeting join` is a whole meeting client in the terminal: you see and hear everyone, talk, turn your camera on and run the meeting if it's yours.

Both connect the way the browser at [app.videocall.rs](https://app.videocall.rs) does, so people in a browser and people in a terminal end up in the same meeting.

## Install

Every path below needs the Rust toolchain. The easy way is [rustup](https://rustup.rs); restart your shell afterwards so `cargo` is on your `PATH`.

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Then the native libraries. On Linux (I test on Ubuntu 22 and 24):

```sh
sudo apt install build-essential pkg-config libclang-dev libasound2-dev libv4l-dev cmake libssl-dev
```

On macOS, install the Xcode Command Line Tools first (`xcode-select --install`). The camera layer is Swift on AVFoundation and `cargo` builds it, so that toolchain is required. Then:

```sh
brew install pkg-config llvm cmake openssl
```

And the client itself:

```sh
cargo install videocall-cli
```

Nothing here needs C libvpx. Video is encoded and decoded in pure Rust, so there's no codec library to install. If you want the C libvpx encoder to compare against, build with `--features libvpx` and add `libvpx-dev` (apt) or `libvpx` (brew) to the lists above.

### With Nix (Linux)

The repo uses classic Nix with pinned inputs (see [docs/nix-architecture.md](../docs/nix-architecture.md)), and it provides ALSA, OpenSSL and the clang setup for you. From the repo root, `nix-build -A packages.videocall-cli` builds the binary, and `nix-shell -A shells.backend` gives you a shell where `cargo build -p videocall-cli` works. The Nix build is Linux-only, since the macOS camera layer needs the system Swift toolchain; on a Mac use `cargo` directly.

## Log in once

The CLI makes a key for this machine and opens your browser. Sign in, check the fingerprint matches your terminal, and approve.

```sh
videocall-cli auth login
```

With no browser on the machine (a Raspberry Pi, an SSH session), use `--remote`. It's automatic over SSH or without a desktop session. Open the printed URL on your laptop or phone, approve, and paste the code it shows back into the terminal.

```sh
videocall-cli auth login --remote --name "Garage Pi"
```

`videocall-cli auth status` shows this machine's device and checks it with the server; it exits 1 unless the device is valid. `videocall-cli auth logout` revokes this machine's key and deletes it locally, even if the server can't be reached.

### Where the key lives

Each machine has its own key, and the private key never leaves it. You can see and revoke them all at [app.videocall.rs/devices](https://app.videocall.rs/devices). Revoking stops new joins within five minutes but doesn't cut a relay session that's already connected. A machine expires after 90 days unused or a year after approval; then run `auth login` again.

The key lives in a file under `~/.videocall/` on every OS, the way ssh keeps its keys under `~/.ssh/`. On macOS and Linux the directory is 0700 and the file 0600, and the CLI refuses to use a key file that another user owns or can read. Keys are stored per server, one file each, so `--api-url` (or `VIDEOCALL_API_URL`) picks which login you use.

On macOS and Windows you can keep the key in the OS keychain instead. The first `auth login` on a terminal asks which one you want, and Enter means the file. `auth login --key-store keychain` (or `file`) picks without asking, and the choice is saved in `~/.videocall/config.toml`:

```toml
version = 1
key_store = "keychain"
```

Every other command reads that file, and with no file it uses the key file. In file mode the CLI never touches the keychain, so macOS never pops a keychain dialog. If the keychain refuses to save a key, it lands in the file instead and is used from there. Changing `key_store` doesn't move a key: log in again after you change it, and the old store's key stays valid until you revoke it (`auth logout` before switching does that, or the devices page after). The choice is saved only when a login succeeds. `auth status` shows which store is in use.

`VIDEOCALL_CONFIG_DIR` moves the config directory, and each directory is its own login, a profile, with its own `config.toml`. Logging in or out with it set never reads, replaces or revokes the default login, keychain item included.

## Meetings

```sh
videocall-cli meeting create --meeting-id standup
videocall-cli meeting list
```

Leave out `--meeting-id` and the server picks one. The waiting room is always on for a meeting made this way. `meeting list` shows the meetings your account owns, newest first (`--limit` up to 100, `--offset` to page). Joining or streaming into your own meeting that hasn't started starts it; an ended one stays ended.

## `stream`: send, don't watch

`stream` is the headless sender. It captures, encodes and sends, and never draws anything or plays audio. I use it for robots and Pis, for load tests, and as the fastest check that a relay and a meeting work.

The quickest test needs no camera, no microphone and no files:

```sh
videocall-cli stream --meeting-id standup --debug-send-test-pattern
```

With a real camera, find it first with `videocall-cli info --list-cameras`, then its formats with `info --list-formats 0`. `info --list-audio-devices` gives the names `-a` takes.

```sh
videocall-cli stream --meeting-id standup -v 0 -a default \
  --resolution 1280x720 --fps 30 --frame-format NV12 --bitrate-kbps 500
```

Without `-a` there's no audio; `-a none` says the same thing out loud. Without `-v` (and no test pattern) it lists the cameras and stops. `--vp9-cpu-used` trades encode speed for quality, from 4 to 15, default 5.

On macOS two things differ. Pass the camera's UUID (the "Extra" field of `info --list-cameras`) to `-v`, not its name. And the resolution must be one the camera really has, since the backend fails with a clear error instead of picking another size.

In a browser, the same meeting is at `https://app.videocall.rs/meeting/<meeting-id>`.

## `meeting join`: the call in a terminal

```sh
videocall-cli meeting join --meeting-id standup -v 0 --display-name "Dario"
```

The microphone starts muted (`--unmuted` changes that) and the camera starts off. `c` turns on the first camera the system lists, or the one `-v` names. Each participant gets a tile, a shared screen takes the stage the way it does in the browser, and the speaker plays everyone through the system default output (`--audio-output-device` picks another).

`--display-name` (or `VIDEOCALL_DISPLAY_NAME`) is the name others see, up to 50 characters. It follows the same rule as the browser and the server: letters in any script, digits, spaces and name punctuation such as apostrophes and hyphens; no symbols, emoji or words that mix scripts. Without it the server uses your account's name. A name that breaks the rule is a usage error before the CLI touches the network, and a name the server refuses (for example one that looks like the host's) ends the join with a message that says why.

Press `?` in the call for this list. The footer shows the common ones and drops the rest when the terminal is narrow.

| Key | What it does |
|---|---|
| `m` / `c` | mic on/off, camera on/off |
| `v` | your own camera on/off screen |
| `d` | pick mic, camera, speaker |
| `h j k l` (or arrows) | move the selection |
| `f` or `enter` / `esc` | focus the selected peer / back to the grid |
| `g` | layout: grid, speaker, list |
| `[` `]` | previous / next page |
| `i` | stats on the video, and which relay and transport won |
| `/` | find by name; it filters tiles and rows, `esc` clears |
| `y` | invite link (copied to the clipboard with `--osc52`) |
| `ctrl-l` | redraw |
| `q` | leave (asks first); `ctrl-c` leaves now, twice to quit |

The flags that only `join` has:

| Flag | What it does |
|---|---|
| `--max-decoded-peers N` | decode video for at most N visible peers at once (default 2 on 64-bit ARM Linux boards, 4 elsewhere) |
| `--app-url` | web origin for the invite link; default is the API host with `api.` swapped for `app.` |
| `--bell` | ring the terminal bell when someone joins the waiting room (host only) |
| `--osc52` | let `y` copy through the terminal; some terminals ignore or ask about it |
| `--color auto\|truecolor\|256\|never`, `--ascii`, `--no-anim` | for terminals that draw less |
| `--log-file` | where the log goes; default `$XDG_STATE_HOME/videocall-cli/meeting.log`, or `~/Library/Logs/videocall-cli/meeting.log` on macOS |

### Names in square brackets

Every tag in square brackets is drawn by the client, never typed by a person: `[you]`, `[you, other device]` for your account on another machine, `[host]`, and `[Unverified participant]` for a session the relay hasn't announced, so the client has no verified identity to show. `[host]` comes only from a relay-verified user id matching the host meeting-api named, and "other device" only from your own verified user id.

A typed name can never contain a square bracket: the name check refuses one, and the screen turns any bracket that arrives from the network into a parenthesis. So nobody can call themselves `Bob [host]` and look like the host, even with `--color never`. A name that imitates `you`, `host` or another participant's name gets its own user id as a tag.

### Hosting from the terminal

The meeting's creator can host it from here. `w` opens the waiting room: `j` `k` to move, `a` to admit, `x` to reject, `A` to admit everyone (it asks), and `t` to turn the room on or off. `E` ends the meeting for everyone, after asking. Someone who doesn't host gets `only the host can do that`.

Host controls need a meeting-api new enough to take them from a device key. Against an older one the call says `This server doesn't allow host controls from the terminal; use a browser` and carries on; everything else works.

### What it can't do yet

- Send a screen share. It shows other people's shares, but can't share yours.
- Show fine detail. Video is drawn with half-block characters, two pixels per cell, so small text in a shared screen isn't readable.
- Show VP8 video. The decoder reads VP9 only, so a VP8 sender's tile says the video can't be decoded.
- Go through a proxy. If `HTTPS_PROXY`, `HTTP_PROXY` or `ALL_PROXY` is set, the log says so and the CLI connects directly anyway.

## Relays and blocked UDP

`meeting join` and `stream` connect the way the browser does. `--url` can be repeated or take a comma-separated list (`--url a,b`), and the scheme picks the transport: `https://` is WebTransport and `wss://` is WebSocket. With no `--url` you get the us-east pair over both, so a network that blocks UDP still works over WebSocket.

Every URL you give is opened at once. With two or more, start-up waits for a two-second election: round-trip probes run on each, the fastest one carries the call, and the rest are closed. A single `--url` skips that. Press `i` in a call to see which link won.

The i-th `https://` URL and the i-th `wss://` URL count as the same relay, so give them in matching order. Plain `ws://` is only accepted for a relay on this machine (`localhost`, `127.x`, `::1`), since the room token would otherwise cross the network in the clear.

`--insecure-skip-verify` is for a dev stack. With it, `meeting join` puts `TLS NOT VERIFIED` in red at the front of its header for the whole call, and `stream` prints a warning.

## Run against the local dev stack

To use the stack from `make dev`, log in to your local meeting-api first. That needs OAuth configured on it, since approving means signing in. From `videocall-cli/`:

```sh
cargo run --release -- auth login --api-url http://localhost:8081
cargo run --release -- meeting join --api-url http://localhost:8081 \
  --app-url http://localhost:3001 --url https://127.0.0.1:4433 \
  --insecure-skip-verify --meeting-id standup
```

`stream` takes the same `--api-url`, `--url` and `--insecure-skip-verify`. To try the call screen with no network at all, `cargo run -p videocall-cli --example call_tui_demo -- --peers 6` runs it against fake peers; see [examples/call_tui_demo.rs](examples/call_tui_demo.rs) for its flags.

## Upgrading from a version with `--user-id`

The relays now need a room token from the meeting API, so older versions can't connect. Install the latest, run `videocall-cli auth login` once, and drop `--user-id`.

## Build a `.deb`

```sh
cargo install cargo-deb
cargo deb
sudo dpkg -i target/debian/videocall-cli_*.deb
```

The binary needs ALSA, V4L and OpenSSL. `dpkg-deb -I` on the file lists what the package declares.

## Platforms

| Platform | Builds | Tested |
|---|---|---|
| Ubuntu 24 / 22 | yes | yes |
| macOS 15.3.1+ | yes (experimental) | yes |
| Debian, Alpine | yes | no |
| Windows | no | no |

For how the pieces fit together, see [docs/ARCHITECTURE.md](../docs/ARCHITECTURE.md) and [docs/MEETING_API.md](../docs/MEETING_API.md). Issues go on [GitHub](https://github.com/security-union/videocall-rs/issues).
