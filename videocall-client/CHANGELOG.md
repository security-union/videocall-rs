# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [7.0.0](https://github.com/security-union/videocall-rs/compare/videocall-client-v6.0.1...videocall-client-v7.0.0) - 2026-11-30

### Other

- move rate-control client glue and RTP ingest out of videocall-client ([#977](https://github.com/security-union/videocall-rs/pull/977))

## [6.0.1](https://github.com/security-union/videocall-rs/compare/videocall-client-v6.0.0...videocall-client-v6.0.1) - 2026-11-27

### Other

- updated the following local packages: videocall-types, videocall-codecs, neteq, videocall-transport

## [6.0.0](https://github.com/security-union/videocall-rs/compare/videocall-client-v5.0.0...videocall-client-v6.0.0) - 2026-11-22

### Added

- *(videocall-client)* viewer-driven camera rate control and traffic shaping ([#941](https://github.com/security-union/videocall-rs/pull/941))
- *(videocall-client)* encode the mic with ropus inside the AudioWorklet ([#935](https://github.com/security-union/videocall-rs/pull/935))

### Fixed

- *(videocall-client)* upright iPhone camera video and no more stretched frames ([#940](https://github.com/security-union/videocall-rs/pull/940))
- *(videocall-client)* bump pidgeon to 1.0.1 and fix the bitrate controller's inputs ([#938](https://github.com/security-union/videocall-rs/pull/938))

### Other

- community health files and accurate encryption docs ([#950](https://github.com/security-union/videocall-rs/pull/950))

## [5.0.0](https://github.com/security-union/videocall-rs/compare/videocall-client-v4.0.7...videocall-client-v5.0.0) - 2026-11-18

### Added

- *(neteq)* [**breaking**] bit-exact port of WebRTC NetEQ with C++ parity harness ([#925](https://github.com/security-union/videocall-rs/pull/925))

### Fixed

- *(deps)* build against js-sys/web-sys 0.3.107 and wasm-bindgen 0.2.130 ([#927](https://github.com/security-union/videocall-rs/pull/927))

## [4.0.7](https://github.com/security-union/videocall-rs/compare/videocall-client-v4.0.6...videocall-client-v4.0.7) - 2026-08-13

### Other

- updated the following local packages: videocall-types, videocall-codecs, neteq, videocall-transport

## [4.0.6](https://github.com/security-union/videocall-rs/compare/videocall-client-v4.0.5...videocall-client-v4.0.6) - 2026-06-30

### Added

- refine speaker highlight ([#746](https://github.com/security-union/videocall-rs/pull/746))

### Fixed

- resolve clippy warnings and fmt issues across workspace ([#794](https://github.com/security-union/videocall-rs/pull/794))
- stop media tracks after permission check to release camera/mic hardware ([#764](https://github.com/security-union/videocall-rs/pull/764))
- email, userid, session usage confusion ([#724](https://github.com/security-union/videocall-rs/pull/724))
- performance improvements ([#705](https://github.com/security-union/videocall-rs/pull/705))

### Other

- Update share screen functionality ([#817](https://github.com/security-union/videocall-rs/pull/817))
- Disable RED audio ([#787](https://github.com/security-union/videocall-rs/pull/787))
- Misc fixes from full review of webtransport and websocket video conferencing app ([#793](https://github.com/security-union/videocall-rs/pull/793))
- Revert "Revert "perf 05: encoder adaptation, client wiring, and UI integratio…" ([#773](https://github.com/security-union/videocall-rs/pull/773))
- Revert "Revert "Perf stack ([#767](https://github.com/security-union/videocall-rs/pull/767))" ([#772](https://github.com/security-union/videocall-rs/pull/772))" ([#774](https://github.com/security-union/videocall-rs/pull/774))
- Revert "Perf stack ([#767](https://github.com/security-union/videocall-rs/pull/767))" ([#772](https://github.com/security-union/videocall-rs/pull/772))
- Revert "perf 05: encoder adaptation, client wiring, and UI integration ([#762](https://github.com/security-union/videocall-rs/pull/762))" ([#771](https://github.com/security-union/videocall-rs/pull/771))
- Perf stack ([#767](https://github.com/security-union/videocall-rs/pull/767))
- perf 05: encoder adaptation, client wiring, and UI integration ([#762](https://github.com/security-union/videocall-rs/pull/762))
- perf 04: decoder improvements - PLI keyframe requests, RED audio unpack, visibility skip ([#761](https://github.com/security-union/videocall-rs/pull/761))
- perf 01: adaptive quality foundation - constants, quality manager, PID integration ([#758](https://github.com/security-union/videocall-rs/pull/758))
- Feature/highlight speaker refinement ([#750](https://github.com/security-union/videocall-rs/pull/750))
- Feature/highlight speaker refinement ([#748](https://github.com/security-union/videocall-rs/pull/748))
- Upgrade PID controller (pidgeon 0.3.1) and fix adaptive bitrate control ([#747](https://github.com/security-union/videocall-rs/pull/747))
- Feature/UI tile 594 ([#730](https://github.com/security-union/videocall-rs/pull/730)) ([#745](https://github.com/security-union/videocall-rs/pull/745))
- Fix display name input suggestions and validation ([#642](https://github.com/security-union/videocall-rs/pull/642))
- Feature/highlighting speaker ([#704](https://github.com/security-union/videocall-rs/pull/704))
- Revert NIX backend images from prod ([#668](https://github.com/security-union/videocall-rs/pull/668))
- Revert "Publish all images for both arm and amd ([#663](https://github.com/security-union/videocall-rs/pull/663))" ([#665](https://github.com/security-union/videocall-rs/pull/665))
- Publish all images for both arm and amd ([#663](https://github.com/security-union/videocall-rs/pull/663))
- Fix phantom user appears in meeting ([#658](https://github.com/security-union/videocall-rs/pull/658))

## [4.0.5](https://github.com/security-union/videocall-rs/compare/videocall-client-v4.0.4...videocall-client-v4.0.5) - 2026-02-23

### Other

- Same-display-name peers can't see each other (Closes #412) ([#649](https://github.com/security-union/videocall-rs/pull/649))
- Fix dioxus crate name and lint ([#652](https://github.com/security-union/videocall-rs/pull/652))

## [4.0.4](https://github.com/security-union/videocall-rs/compare/videocall-client-v4.0.3...videocall-client-v4.0.4) - 2026-02-23

### Other

- dioxus UI client ([#646](https://github.com/security-union/videocall-rs/pull/646))

## [4.0.3](https://github.com/security-union/videocall-rs/compare/videocall-client-v4.0.2...videocall-client-v4.0.3) - 2026-02-19

### Other

- update Cargo.toml dependencies

## [4.0.2](https://github.com/security-union/videocall-rs/compare/videocall-client-v4.0.1...videocall-client-v4.0.2) - 2026-02-19

### Other

- Decouple yew from videocall client ([#633](https://github.com/security-union/videocall-rs/pull/633))
- SEO improvement ([#630](https://github.com/security-union/videocall-rs/pull/630))

## [4.0.1](https://github.com/security-union/videocall-rs/compare/videocall-client-v4.0.0...videocall-client-v4.0.1) - 2026-02-16

### Other

- updated the following local packages: neteq

## [4.0.0](https://github.com/security-union/videocall-rs/compare/videocall-client-v3.0.0...videocall-client-v4.0.0) - 2026-02-15

### Other

- add UI integration to the new meetings API ([#550](https://github.com/security-union/videocall-rs/pull/550)) ([#609](https://github.com/security-union/videocall-rs/pull/609))
- Add component and integration testing for yew-ui ([#568](https://github.com/security-union/videocall-rs/pull/568))
- Fix device selection ([#566](https://github.com/security-union/videocall-rs/pull/566))
- Fix/screenshare integration branch ([#563](https://github.com/security-union/videocall-rs/pull/563))
- Fix/ci cargo registry cache ([#559](https://github.com/security-union/videocall-rs/pull/559))

## [3.0.0](https://github.com/security-union/videocall-rs/compare/videocall-client-v2.0.0...videocall-client-v3.0.0) - 2026-02-04

### Other

- Add screen share state callback to videocall-client ([#546](https://github.com/security-union/videocall-rs/pull/546))

## [2.0.0](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.29...videocall-client-v2.0.0) - 2026-01-27

### Other

- breaking change: Protobuf enums should always have an _UNSPECIFIED = 0 variant ([#537](https://github.com/security-union/videocall-rs/pull/537))
- Fix firefox support by sending vp8 instead of vp9 ([#535](https://github.com/security-union/videocall-rs/pull/535))
- Revert "Revert "Firefox support ([#522](https://github.com/security-union/videocall-rs/pull/522))" ([#533](https://github.com/security-union/videocall-rs/pull/533))" ([#534](https://github.com/security-union/videocall-rs/pull/534))
- Revert "Firefox support ([#522](https://github.com/security-union/videocall-rs/pull/522))" ([#533](https://github.com/security-union/videocall-rs/pull/533))
- Firefox support ([#522](https://github.com/security-union/videocall-rs/pull/522))
- Meeting Ownership Project (behind feature flag) ([#503](https://github.com/security-union/videocall-rs/pull/503))

## [1.1.29](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.28...videocall-client-v1.1.29) - 2025-11-30

### Other

- Delete commented code and address clippy warnings ([#489](https://github.com/security-union/videocall-rs/pull/489))
- Optimize videocallclient and canvas integration via Yew Context ([#486](https://github.com/security-union/videocall-rs/pull/486))
- Fix Critical Audio Worklet Message Serialization Bug ([#482](https://github.com/security-union/videocall-rs/pull/482))

## [1.1.28](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.27...videocall-client-v1.1.28) - 2025-11-02

### Other

- Add OAuth ([#471](https://github.com/security-union/videocall-rs/pull/471))

## [1.1.27](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.26...videocall-client-v1.1.27) - 2025-10-30

### Other

- NetEQ Overhaul: WebCodecs Support, Critical Bug Fixes, and CI Improvements ([#466](https://github.com/security-union/videocall-rs/pull/466))
- Fix matomo ([#454](https://github.com/security-union/videocall-rs/pull/454))

## [1.1.26](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.25...videocall-client-v1.1.26) - 2025-10-13

### Other

- Optimize diagnostics, get them out of attendants ([#432](https://github.com/security-union/videocall-rs/pull/432))
- *(neteq)* release v0.6.1 ([#430](https://github.com/security-union/videocall-rs/pull/430))

## [1.1.25](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.24...videocall-client-v1.1.25) - 2025-09-24

### Other

- refactor to use a single context ([#428](https://github.com/security-union/videocall-rs/pull/428))
- Fix #415: Failed to enqueue PCM Data ([#417](https://github.com/security-union/videocall-rs/pull/417))

## [1.1.24](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.23...videocall-client-v1.1.24) - 2025-08-20

### Fixed

- *(codecs)* route worker diag messages to health bus; refs #397 ([#400](https://github.com/security-union/videocall-rs/pull/400))

## [1.1.23](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.22...videocall-client-v1.1.23) - 2025-08-18

### Other

- updated the following local packages: videocall-types

## [1.1.22](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.21...videocall-client-v1.1.22) - 2025-08-15

### Other

- Disable caching and create blog post, also downgrade many messages to debug  ([#395](https://github.com/security-union/videocall-rs/pull/395))

## [1.1.21](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.20...videocall-client-v1.1.21) - 2025-08-15

### Other

- Add packets per sec, and matomo logs to debug system, handle mic errors more gracefully ([#385](https://github.com/security-union/videocall-rs/pull/385))

## [1.1.20](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.19...videocall-client-v1.1.20) - 2025-08-10

### Other

- Reduce RTT freq, add RTT to stats,  ([#376](https://github.com/security-union/videocall-rs/pull/376))

## [1.1.19](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.18...videocall-client-v1.1.19) - 2025-08-08

### Other

- (feature) Add diagnostics with Prometheus and Grafana ([#365](https://github.com/security-union/videocall-rs/pull/365))

## [1.1.18](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.17...videocall-client-v1.1.18) - 2025-08-05

### Other

- Fix website hash and local yew not connecting to single server ([#366](https://github.com/security-union/videocall-rs/pull/366))

## [1.1.17](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.16...videocall-client-v1.1.17) - 2025-08-02

### Other

- updated the following local packages: neteq

## [1.1.16](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.15...videocall-client-v1.1.16) - 2025-08-02

### Other

- updated the following local packages: neteq

## [1.1.15](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.14...videocall-client-v1.1.15) - 2025-08-02

### Other

- updated the following local packages: neteq

## [1.1.14](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.13...videocall-client-v1.1.14) - 2025-07-31

### Other

- updated the following local packages: neteq

## [1.1.13](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.12...videocall-client-v1.1.13) - 2025-07-31

### Other

- speaker selection, neteq worker audio reproduction ([#345](https://github.com/security-union/videocall-rs/pull/345))

## [1.1.12](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.11...videocall-client-v1.1.12) - 2025-07-25

### Other

- Fix net eq 2 ([#340](https://github.com/security-union/videocall-rs/pull/340))
- Fix pin icon positioning and visibility on iOS and desktop ([#324](https://github.com/security-union/videocall-rs/pull/324)) ([#338](https://github.com/security-union/videocall-rs/pull/338))

## [1.1.11](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.10...videocall-client-v1.1.11) - 2025-07-20

### Other

- Add High availability ([#325](https://github.com/security-union/videocall-rs/pull/325))

## [1.1.10](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.9...videocall-client-v1.1.10) - 2025-07-10

### Other

- release ([#316](https://github.com/security-union/videocall-rs/pull/316))

## [1.1.9](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.8...videocall-client-v1.1.9) - 2025-07-07

### Other

- add neteq behind a feature flag ([#310](https://github.com/security-union/videocall-rs/pull/310))

## [1.1.8](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.7...videocall-client-v1.1.8) - 2025-07-03

### Other

- Reset decoder and jitter buffer when there's a decoder error ([#298](https://github.com/security-union/videocall-rs/pull/298))

## [1.1.7](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.6...videocall-client-v1.1.7) - 2025-06-23

### Other

- Add new decoder and Add MIT - Apache 2 license to all files ([#285](https://github.com/security-union/videocall-rs/pull/285))
- Fix rotation ios image aspect ratio ([#282](https://github.com/security-union/videocall-rs/pull/282))
- Hide screen share safari and fix selector ([#281](https://github.com/security-union/videocall-rs/pull/281))
- Test media track stream processor add wasm opus encoder to support Safari for realz ([#266](https://github.com/security-union/videocall-rs/pull/266))

## [1.1.6](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.5...videocall-client-v1.1.6) - 2025-03-31

### Added

- Subscribe to device changes and enable clippy in videocall-client ([#245](https://github.com/security-union/videocall-rs/pull/245))

## [1.1.5](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.4...videocall-client-v1.1.5) - 2025-03-30

### Added

- Added multipeer bitrate control ([#242](https://github.com/security-union/videocall-rs/pull/242))

## [1.1.4](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.3...videocall-client-v1.1.4) - 2025-03-29

### Fixed

- UI Prevent constant updates due to minor bitrate changes. ([#240](https://github.com/security-union/videocall-rs/pull/240))

## [1.1.3](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.2...videocall-client-v1.1.3) - 2025-03-29

### Other

- Show correct aspect ratio, disable screen while not streaming ([#238](https://github.com/security-union/videocall-rs/pull/238))

## [1.1.2](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.1...videocall-client-v1.1.2) - 2025-03-28

### Added

- Add video, screen and mic state to heartbeat and to peer state ([#234](https://github.com/security-union/videocall-rs/pull/234))

## [1.1.1](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.1.0...videocall-client-v1.1.1) - 2025-03-27

### Fixed

- screenshare and reduce gap of initial video frame ([#231](https://github.com/security-union/videocall-rs/pull/231))

## [1.1.0](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.0.1...videocall-client-v1.1.0) - 2025-03-26

### Added

- Publish UI as a standalone crate and incorporate into single videocall workspace ([#228](https://github.com/security-union/videocall-rs/pull/228))

## [1.0.1](https://github.com/security-union/videocall-rs/compare/videocall-client-v1.0.0...videocall-client-v1.0.1) - 2025-03-26

### Fixed

- bring back audio playback ([#226](https://github.com/security-union/videocall-rs/pull/226))

## [0.1.1](https://github.com/security-union/videocall-rs/compare/videocall-client-v0.1.0...videocall-client-v0.1.1) - 2025-03-25

### Other

- Try to get release plz to work ([#216](https://github.com/security-union/videocall-rs/pull/216))
- add release-plz.toml ([#212](https://github.com/security-union/videocall-rs/pull/212))

## [0.1.0](https://github.com/security-union/videocall-rs/releases/tag/videocall-client-v0.1.0) - 2025-03-24

### Fixed

- fix instructions ([#161](https://github.com/security-union/videocall-rs/pull/161))

### Other

- Diagnostics P2 ([#208](https://github.com/security-union/videocall-rs/pull/208))
- Diagnostics P1 (UI tweaks) ([#207](https://github.com/security-union/videocall-rs/pull/207))
- Diagnostics Part 1 ([#206](https://github.com/security-union/videocall-rs/pull/206))
- yew-ui enhance error handling for unable to access camera ([#200](https://github.com/security-union/videocall-rs/pull/200))
- Fix ci ([#191](https://github.com/security-union/videocall-rs/pull/191))
- Release video call daemon ([#176](https://github.com/security-union/videocall-rs/pull/176))
- Fix webtransport ([#165](https://github.com/security-union/videocall-rs/pull/165))
- updating base images ([#160](https://github.com/security-union/videocall-rs/pull/160))
- Add peer heartbeat monitor ([#157](https://github.com/security-union/videocall-rs/pull/157))
- Video daemon ([#144](https://github.com/security-union/videocall-rs/pull/144))
- Revert "Revert "Move `VideoCallClient` into its own crate ([#142](https://github.com/security-union/videocall-rs/pull/142))" ([#147](https://github.com/security-union/videocall-rs/pull/147))" ([#150](https://github.com/security-union/videocall-rs/pull/150))
- Revert "Move `VideoCallClient` into its own crate ([#142](https://github.com/security-union/videocall-rs/pull/142))" ([#147](https://github.com/security-union/videocall-rs/pull/147))
- Move `VideoCallClient` into its own crate ([#142](https://github.com/security-union/videocall-rs/pull/142))
