# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [2.1.0](https://github.com/security-union/videocall-rs/compare/bot-v2.0.0...bot-v2.1.0) - 2026-11-30

### Added

- *(cli)* terminal meeting client (videocall-cli meeting join) ([#974](https://github.com/security-union/videocall-rs/pull/974))

## [2.0.0](https://github.com/security-union/videocall-rs/compare/bot-v1.3.2...bot-v2.0.0) - 2026-11-27

### Added

- [**breaking**] close the relay path; videocall-cli logs in with a device key ([#956](https://github.com/security-union/videocall-rs/pull/956))

### Other

- env vars added by device login live in constants.rs ([#967](https://github.com/security-union/videocall-rs/pull/967))

## [1.3.2](https://github.com/security-union/videocall-rs/compare/bot-v1.3.1...bot-v1.3.2) - 2026-11-22

### Other

- update Cargo.lock dependencies

## [1.3.1](https://github.com/security-union/videocall-rs/compare/bot-v1.3.0...bot-v1.3.1) - 2026-11-18

### Other

- update Cargo.lock dependencies

## [1.3.0](https://github.com/security-union/videocall-rs/compare/bot-v1.2.0...bot-v1.3.0) - 2026-08-13

### Added

- pure-Rust VP9 codec (encoder + decoder) — remove C libvpx from videocall-cli & bot ([#884](https://github.com/security-union/videocall-rs/pull/884))

### Other

- Classic Nix everywhere: no flakes, no Dockerfiles, and a native dev stack ([#897](https://github.com/security-union/videocall-rs/pull/897))

## [1.2.0](https://github.com/security-union/videocall-rs/compare/bot-v1.1.3...bot-v1.2.0) - 2026-06-30

### Added

- remove C libopus (audiopus-sys) across the board — pure-Rust ropus codec ([#872](https://github.com/security-union/videocall-rs/pull/872))

### Fixed

- resolve clippy warnings and fmt issues across workspace ([#794](https://github.com/security-union/videocall-rs/pull/794))

## [1.1.3](https://github.com/security-union/videocall-rs/compare/bot-v1.1.2...bot-v1.1.3) - 2026-02-23

### Other

- updated the following local packages: videocall-types

## [1.1.2](https://github.com/security-union/videocall-rs/compare/bot-v1.1.1...bot-v1.1.2) - 2026-02-19

### Other

- update Cargo.lock dependencies

## [1.1.1](https://github.com/security-union/videocall-rs/compare/bot-v1.1.0...bot-v1.1.1) - 2026-02-19

### Other

- update Cargo.lock dependencies

## [1.1.0](https://github.com/security-union/videocall-rs/compare/bot-v1.0.15...bot-v1.1.0) - 2026-02-04

### Added

- *(actix-api)* Consolidate WebTransport to use actor model ([#551](https://github.com/security-union/videocall-rs/pull/551))

## [1.0.15](https://github.com/security-union/videocall-rs/compare/bot-v1.0.14...bot-v1.0.15) - 2026-01-27

### Other

- update Cargo.lock dependencies

## [1.0.14](https://github.com/security-union/videocall-rs/compare/bot-v1.0.13...bot-v1.0.14) - 2025-11-30

### Other

- Delete commented code and address clippy warnings ([#489](https://github.com/security-union/videocall-rs/pull/489))

## [1.0.13](https://github.com/security-union/videocall-rs/compare/bot-v1.0.12...bot-v1.0.13) - 2025-10-30

### Other

- Fix matomo ([#454](https://github.com/security-union/videocall-rs/pull/454))

## [1.0.12](https://github.com/security-union/videocall-rs/compare/bot-v1.0.11...bot-v1.0.12) - 2025-10-13

### Other

- update Cargo.toml dependencies

## [1.0.11](https://github.com/security-union/videocall-rs/compare/bot-v1.0.10...bot-v1.0.11) - 2025-08-22

### Other

- breaking change: Axe raw QUIC api and use webtransport for videocall-cli ([#410](https://github.com/security-union/videocall-rs/pull/410))

## [1.0.10](https://github.com/security-union/videocall-rs/compare/bot-v1.0.9...bot-v1.0.10) - 2025-08-20

### Other

- Superbot and get rid of the should_run cancellation token ([#407](https://github.com/security-union/videocall-rs/pull/407))

## [1.0.9](https://github.com/security-union/videocall-rs/compare/bot-v1.0.8...bot-v1.0.9) - 2025-08-18

### Other

- updated the following local packages: videocall-types

## [1.0.8](https://github.com/security-union/videocall-rs/compare/bot-v1.0.7...bot-v1.0.8) - 2025-08-15

### Other

- updated the following local packages: videocall-types

## [1.0.7](https://github.com/security-union/videocall-rs/compare/bot-v1.0.6...bot-v1.0.7) - 2025-08-10

### Other

- updated the following local packages: videocall-types

## [1.0.6](https://github.com/security-union/videocall-rs/compare/bot-v1.0.5...bot-v1.0.6) - 2025-08-08

### Other

- updated the following local packages: videocall-types

## [1.0.5](https://github.com/security-union/videocall-rs/compare/bot-v1.0.4...bot-v1.0.5) - 2025-07-20

### Other

- Add High availability ([#325](https://github.com/security-union/videocall-rs/pull/325))

## [1.0.4](https://github.com/security-union/videocall-rs/compare/bot-v1.0.3...bot-v1.0.4) - 2025-06-29

### Other

- updated the following local packages: videocall-types

## [1.0.3](https://github.com/security-union/videocall-rs/compare/bot-v1.0.2...bot-v1.0.3) - 2025-06-23

### Other

- Add new decoder and Add MIT - Apache 2 license to all files ([#285](https://github.com/security-union/videocall-rs/pull/285))
- move audio, video and speaker settings under a modal #273 ([#278](https://github.com/security-union/videocall-rs/pull/278))

## [1.0.2](https://github.com/security-union/videocall-rs/compare/bot-v1.0.1...bot-v1.0.2) - 2025-03-28

### Other

- updated the following local packages: videocall-types

## [1.0.1](https://github.com/security-union/videocall-rs/compare/bot-v1.0.0...bot-v1.0.1) - 2025-03-26

### Other

- update Cargo.lock dependencies

## [0.1.0](https://github.com/security-union/videocall-rs/releases/tag/bot-v0.1.0) - 2025-03-24

### Added

- bot dotenv ([#54](https://github.com/security-union/videocall-rs/pull/54))

### Other

- Diagnostics P2 ([#208](https://github.com/security-union/videocall-rs/pull/208))
- Release video call daemon ([#176](https://github.com/security-union/videocall-rs/pull/176))
- updating base images ([#160](https://github.com/security-union/videocall-rs/pull/160))
- Video daemon ([#144](https://github.com/security-union/videocall-rs/pull/144))
- Implement allow list ([#143](https://github.com/security-union/videocall-rs/pull/143))
- Use cargo workspace ([#113](https://github.com/security-union/videocall-rs/pull/113))
- Video 2 version ([#42](https://github.com/security-union/videocall-rs/pull/42))
- Add bots ([#21](https://github.com/security-union/videocall-rs/pull/21))
