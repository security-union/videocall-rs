# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [6.0.0](https://github.com/security-union/videocall-rs/compare/videocall-cli-v5.0.0...videocall-cli-v6.0.0) - 2026-11-30

### Added

- *(cli)* terminal meeting client (videocall-cli meeting join) ([#974](https://github.com/security-union/videocall-rs/pull/974))
- *(cli)* create, start and list meetings with a device key ([#970](https://github.com/security-union/videocall-rs/pull/970))

### Other

- *(cli)* [**breaking**] NixOS VM test for device enrollment against a mock backend ([#960](https://github.com/security-union/videocall-rs/pull/960))

## [5.0.0](https://github.com/security-union/videocall-rs/compare/videocall-cli-v4.1.2...videocall-cli-v5.0.0) - 2026-11-27

### Added

- [**breaking**] close the relay path; videocall-cli logs in with a device key ([#956](https://github.com/security-union/videocall-rs/pull/956))

### Other

- env vars added by device login live in constants.rs ([#967](https://github.com/security-union/videocall-rs/pull/967))

## [4.1.2](https://github.com/security-union/videocall-rs/compare/videocall-cli-v4.1.1...videocall-cli-v4.1.2) - 2026-11-22

### Other

- update Cargo.lock dependencies

## [4.1.1](https://github.com/security-union/videocall-rs/compare/videocall-cli-v4.1.0...videocall-cli-v4.1.1) - 2026-11-18

### Other

- update Cargo.lock dependencies

## [4.1.0](https://github.com/security-union/videocall-rs/compare/videocall-cli-v4.0.0...videocall-cli-v4.1.0) - 2026-08-13

### Added

- pure-Rust VP9 codec (encoder + decoder) — remove C libvpx from videocall-cli & bot ([#884](https://github.com/security-union/videocall-rs/pull/884))

### Other

- macOS camera integration rewrite: Swift AVFoundation capture layer replacing objc nokhwa bindings ([#890](https://github.com/security-union/videocall-rs/pull/890))

### Security

- patch all open high-severity Dependabot alerts in one sweep ([#906](https://github.com/security-union/videocall-rs/pull/906))

## [4.0.0](https://github.com/security-union/videocall-rs/compare/videocall-cli-v3.0.9...videocall-cli-v4.0.0) - 2026-06-30

### Added

- remove C libopus (audiopus-sys) across the board — pure-Rust ropus codec ([#872](https://github.com/security-union/videocall-rs/pull/872))

### Fixed

- email, userid, session usage confusion ([#724](https://github.com/security-union/videocall-rs/pull/724))

### Other

- *(videocall-cli)* add Rust prerequisite and macOS deps to README ([#871](https://github.com/security-union/videocall-rs/pull/871))

## [3.0.9](https://github.com/security-union/videocall-rs/compare/videocall-cli-v3.0.8...videocall-cli-v3.0.9) - 2026-02-23

### Other

- updated the following local packages: videocall-types

## [3.0.8](https://github.com/security-union/videocall-rs/compare/videocall-cli-v3.0.7...videocall-cli-v3.0.8) - 2026-02-23

### Other

- update Cargo.lock dependencies

## [3.0.7](https://github.com/security-union/videocall-rs/compare/videocall-cli-v3.0.6...videocall-cli-v3.0.7) - 2026-02-19

### Other

- update Cargo.lock dependencies

## [3.0.6](https://github.com/security-union/videocall-rs/compare/videocall-cli-v3.0.5...videocall-cli-v3.0.6) - 2026-02-19

### Other

- SEO improvement ([#630](https://github.com/security-union/videocall-rs/pull/630))

## [3.0.5](https://github.com/security-union/videocall-rs/compare/videocall-cli-v3.0.4...videocall-cli-v3.0.5) - 2026-01-27

### Other

- Fix firefox support by sending vp8 instead of vp9 ([#535](https://github.com/security-union/videocall-rs/pull/535))

### Changed

- **BREAKING**: Updated protobuf enums with `_UNKNOWN = 0` variants. Enum values shifted by 1. Must update server simultaneously.

## [3.0.4](https://github.com/security-union/videocall-rs/compare/videocall-cli-v3.0.3...videocall-cli-v3.0.4) - 2025-11-30

### Other

- Delete commented code and address clippy warnings ([#489](https://github.com/security-union/videocall-rs/pull/489))

## [3.0.3](https://github.com/security-union/videocall-rs/compare/videocall-cli-v3.0.2...videocall-cli-v3.0.3) - 2025-11-02

### Other

- update Cargo.lock dependencies

## [3.0.2](https://github.com/security-union/videocall-rs/compare/videocall-cli-v3.0.1...videocall-cli-v3.0.2) - 2025-10-13

### Other

- update Cargo.toml dependencies

## [3.0.1](https://github.com/security-union/videocall-rs/compare/videocall-cli-v3.0.0...videocall-cli-v3.0.1) - 2025-09-24

### Other

- update Cargo.lock dependencies

## [3.0.0](https://github.com/security-union/videocall-rs/compare/videocall-cli-v2.0.1...videocall-cli-v3.0.0) - 2025-08-22

### Other

- breaking change: Axe raw QUIC api and use webtransport for videocall-cli ([#410](https://github.com/security-union/videocall-rs/pull/410))

## [2.0.1](https://github.com/security-union/videocall-rs/compare/videocall-cli-v2.0.0...videocall-cli-v2.0.1) - 2025-08-20

### Other

- update Cargo.lock dependencies

## [2.0.0](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.39...videocall-cli-v2.0.0) - 2025-08-18

### Other

- Add server stats ([#399](https://github.com/security-union/videocall-rs/pull/399))

## [1.0.39](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.38...videocall-cli-v1.0.39) - 2025-08-15

### Other

- update Cargo.lock dependencies

## [1.0.38](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.37...videocall-cli-v1.0.38) - 2025-08-15

### Other

- Add videocall-cli to the copy ([#386](https://github.com/security-union/videocall-rs/pull/386))

## [1.0.37](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.36...videocall-cli-v1.0.37) - 2025-08-10

### Other

- Add config.js to version control along with instructions ([#381](https://github.com/security-union/videocall-rs/pull/381))

## [1.0.36](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.35...videocall-cli-v1.0.36) - 2025-08-10

### Other

- update Cargo.lock dependencies

## [1.0.35](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.34...videocall-cli-v1.0.35) - 2025-08-10

### Other

- update Cargo.lock dependencies

## [1.0.34](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.33...videocall-cli-v1.0.34) - 2025-08-08

### Other

- update Cargo.lock dependencies

## [1.0.33](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.32...videocall-cli-v1.0.33) - 2025-08-07

### Other

- update Cargo.lock dependencies

## [1.0.32](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.31...videocall-cli-v1.0.32) - 2025-08-05

### Other

- update Cargo.lock dependencies

## [1.0.31](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.30...videocall-cli-v1.0.31) - 2025-08-04

### Other

- update Cargo.lock dependencies

## [1.0.30](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.29...videocall-cli-v1.0.30) - 2025-08-02

### Other

- update Cargo.lock dependencies

## [1.0.29](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.28...videocall-cli-v1.0.29) - 2025-08-02

### Other

- update Cargo.lock dependencies

## [1.0.28](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.27...videocall-cli-v1.0.28) - 2025-08-02

### Other

- update Cargo.lock dependencies

## [1.0.27](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.26...videocall-cli-v1.0.27) - 2025-08-02

### Other

- update Cargo.lock dependencies

## [1.0.26](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.25...videocall-cli-v1.0.26) - 2025-07-31

### Other

- update Cargo.lock dependencies

## [1.0.25](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.24...videocall-cli-v1.0.25) - 2025-07-31

### Other

- update Cargo.lock dependencies

## [1.0.24](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.23...videocall-cli-v1.0.24) - 2025-07-25

### Other

- update Cargo.lock dependencies

## [1.0.23](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.22...videocall-cli-v1.0.23) - 2025-07-25

### Other

- Fix pin icon positioning and visibility on iOS and desktop ([#324](https://github.com/security-union/videocall-rs/pull/324)) ([#338](https://github.com/security-union/videocall-rs/pull/338))

## [1.0.22](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.21...videocall-cli-v1.0.22) - 2025-07-22

### Other

- update Cargo.lock dependencies

## [1.0.21](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.20...videocall-cli-v1.0.21) - 2025-07-21

### Other

- update Cargo.lock dependencies

## [1.0.20](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.19...videocall-cli-v1.0.20) - 2025-07-20

### Other

- update Cargo.lock dependencies

## [1.0.19](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.18...videocall-cli-v1.0.19) - 2025-07-20

### Other

- Add High availability ([#325](https://github.com/security-union/videocall-rs/pull/325))

## [1.0.18](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.17...videocall-cli-v1.0.18) - 2025-07-11

### Other

- update Cargo.lock dependencies

## [1.0.17](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.16...videocall-cli-v1.0.17) - 2025-07-10

### Other

- update Cargo.lock dependencies

## [1.0.16](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.15...videocall-cli-v1.0.16) - 2025-07-07

### Other

- update Cargo.lock dependencies

## [1.0.15](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.14...videocall-cli-v1.0.15) - 2025-07-05

### Other

- update Cargo.lock dependencies

## [1.0.14](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.13...videocall-cli-v1.0.14) - 2025-07-03

### Other

- update Cargo.lock dependencies

## [1.0.13](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.12...videocall-cli-v1.0.13) - 2025-06-23

### Other

- Add new decoder and Add MIT - Apache 2 license to all files ([#285](https://github.com/security-union/videocall-rs/pull/285))
- Test media track stream processor add wasm opus encoder to support Safari for realz ([#266](https://github.com/security-union/videocall-rs/pull/266))

## [1.0.12](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.11...videocall-cli-v1.0.12) - 2025-04-20

### Other

- update Cargo.lock dependencies

## [1.0.11](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.10...videocall-cli-v1.0.11) - 2025-04-07

### Other

- update Cargo.lock dependencies

## [1.0.10](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.9...videocall-cli-v1.0.10) - 2025-03-31

### Other

- update Cargo.lock dependencies

## [1.0.9](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.8...videocall-cli-v1.0.9) - 2025-03-30

### Other

- update Cargo.lock dependencies

## [1.0.8](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.7...videocall-cli-v1.0.8) - 2025-03-29

### Other

- update Cargo.lock dependencies

## [1.0.7](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.6...videocall-cli-v1.0.7) - 2025-03-29

### Other

- Show correct aspect ratio, disable screen while not streaming ([#238](https://github.com/security-union/videocall-rs/pull/238))

## [1.0.6](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.5...videocall-cli-v1.0.6) - 2025-03-28

### Other

- update Cargo.lock dependencies

## [1.0.5](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.4...videocall-cli-v1.0.5) - 2025-03-28

### Other

- update Cargo.lock dependencies

## [1.0.4](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.3...videocall-cli-v1.0.4) - 2025-03-27

### Other

- update Cargo.lock dependencies

## [1.0.3](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.2...videocall-cli-v1.0.3) - 2025-03-26

### Other

- update Cargo.lock dependencies

## [1.0.2](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.1...videocall-cli-v1.0.2) - 2025-03-26

### Other

- update Cargo.lock dependencies

## [1.0.1](https://github.com/security-union/videocall-rs/compare/videocall-cli-v1.0.0...videocall-cli-v1.0.1) - 2025-03-26

### Other

- release ([#223](https://github.com/security-union/videocall-rs/pull/223))
