# Service binaries and the UI dist as Nix derivations, built with crane so
# dependency compilation is a SEPARATE, cached derivation:
#
#   nativeDeps  — every workspace dependency compiled for musl Linux, once.
#                 Shared by videocall-api-bins, meeting-api and bot; cached by
#                 the CI nix cache and only rebuilt when Cargo.lock/toml move.
#   wasmDeps    — dependencies of the wasm crates (ui, codecs, neteq, mic encoder,
#                 theme gallery), shared by the trunk builds.
#
# Without this split every buildRustPackage recompiled the full dependency
# graph per package (the role the old `actix-base` docker image played).
{ p
, rust
, inputs
  # Build metadata baked into /version endpoints. The build.rs files prefer
  # these env vars over shelling out to git (which is absent in the sandbox).
  # Fixed defaults keep derivations reproducible; CI overrides via release.nix.
, gitSha ? "unknown"
, gitBranch ? "nix"
, buildTimestamp ? "unknown"
}:
let
  inherit (p) pkgs pkgsLinux pkgsLinuxStatic muslTarget;
  lib = pkgs.lib;

  # crane, flake-free: default.nix is { pkgs ? … }: callPackage ./lib { }
  mkCraneLib = pkgsForLib: import inputs.crane { pkgs = pkgsForLib; };

  # Cross/native musl builds: crane over the Linux package set (so cc/stdenv
  # are the musl cross toolchain) driving the host rustc that targets musl.
  craneLibNative = (mkCraneLib pkgsLinux).overrideToolchain rust.rustCross;

  # wasm builds run entirely on the host (arch-neutral output).
  craneLibWasm = (mkCraneLib pkgs).overrideToolchain rust.frontendRustMinimal;

  # plain host builds (native tools), default nixpkgs rustc
  craneLibHost = mkCraneLib pkgs;

  # Workspace source, filtered to what cargo actually needs. Cargo resolves
  # every workspace member's manifest (and their path deps), so crate dirs
  # stay; only build outputs, VCS state and non-Rust trees are dropped.
  src = lib.cleanSourceWith {
    name = "videocall-rs-src";
    src = ../.;
    filter = path: type:
      let
        rel = lib.removePrefix (toString ../. + "/") (toString path);
        topLevel = builtins.elemAt (lib.splitString "/" rel) 0;
        base = baseNameOf path;
      in
      # dirs excluded anywhere in the tree
      !(builtins.elem base [ "target" "dist" "node_modules" ".git" ])
      # non-Rust / non-build trees excluded at the top level
      && !(builtins.elem topLevel [
        ".github"
        ".vscode"
        ".cursor"
        ".claude"
        "apps"
        "devices"
        "docker"
        "docs"
        "e2e"
        "engineering-vlog"
        "helm"
        "helm-videocall-deployment"
        "leptos-website"
        "src-tauri"
        "scripts"
        # the nix build system itself: cargo never reads it, and including it
        # would rebuild every member derivation on any nix refactor
        "nix"
        "default.nix"
        "release.nix"
        "shell.nix"
        "module.nix"
        "Makefile"
        ".gitignore"
      ]);
  };

  buildMetaEnv = {
    GIT_SHA = gitSha;
    GIT_BRANCH = gitBranch;
    BUILD_TIMESTAMP = buildTimestamp;
  };

  # ---- native (musl) pipeline ----------------------------------------------

  # NOTE 1: buildMetaEnv is deliberately NOT part of these args — it changes
  # per commit in the publish workflows (--argstr gitSha …) and would churn the
  # deps-only derivation, defeating the dependency cache. It is applied only
  # to the (cheap) member builds below.
  # NOTE 2: no hand-rolled CARGO_BUILD_TARGET / CARGO_TARGET_*_LINKER here —
  # craneLibNative sits on the musl cross set, so crane's cross-toolchain env
  # supplies both (with an absolute store-path linker, immune to PATH games).
  nativeCommonArgs = {
    inherit src;
    version = "0.1.0";
    strictDeps = true;
    doCheck = false; # integration tests need postgres/nats; `make tests_run`

    nativeBuildInputs = [
      pkgs.cmake # aws-lc-sys
      pkgs.nasm
      pkgs.perl # aws-lc-sys / openssl-sys
      pkgs.pkg-config
    ];
    # Static openssl on purpose (not pkgsLinux.openssl): openssl-sys links the
    # .a and the images ship no libssl.so. Same-arch pkg-config makes the
    # cross-set reach safe here.
    buildInputs = [ pkgsLinuxStatic.openssl ];
  };

  # Dependencies of the three members we ship, compiled once for musl. THE
  # cache unit. Scoped with -p on purpose: the full workspace would drag in
  # videocall-cli's native capture stack (alsa/libvpx via cpal/nokhwa), which
  # is never shipped in an image and doesn't cross-compile to musl.
  nativeDeps = craneLibNative.buildDepsOnly (nativeCommonArgs // {
    pname = "videocall-native-deps";
    cargoExtraArgs = "-p videocall-api -p meeting-api -p bot";
  });

  # One workspace package's binaries on top of the shared dep artifacts.
  mkNativePackage = { pname, cargoExtraArgs, mainProgram }:
    craneLibNative.buildPackage (nativeCommonArgs // buildMetaEnv // {
      inherit pname cargoExtraArgs;
      cargoArtifacts = nativeDeps;
      # only this member compiles here; deps come from nativeDeps
      meta = { inherit mainProgram; };
    });

  # ---- wasm pipeline --------------------------------------------------------

  wasmCommonArgs = {
    inherit src;
    version = "0.1.0";
    doCheck = false;
    CARGO_BUILD_TARGET = "wasm32-unknown-unknown";
  };

  # Trunk runs FOUR cargo invocations for the UI (index.html: the UI crate + three worker
  # bins) and one more for the theme gallery, each resolving features per-invocation — so the deps artifacts must
  # contain each invocation's exact dependency variants (e.g. three different
  # web-sys feature sets) or cargo recompiles them inside the dist build.
  #
  # One derivation, four builds into one target dir. NOT a chain of
  # buildDepsOnly calls: buildDepsOnly hard-codes `cargoArtifacts = null`
  # (crane lib/buildDepsOnly.nix), so chained stages silently discard their
  # predecessor and only the last invocation's graph survives.
  wasmDeps = craneLibWasm.buildDepsOnly (wasmCommonArgs // {
    pname = "wasm-deps";
    doCheck = false;
    buildPhaseCargoCommand = ''
      cargoWithProfile build --locked -p videocall-ui
      cargoWithProfile build --locked -p videocall-codecs --no-default-features --features wasm
      cargoWithProfile build --locked -p neteq --no-default-features --features web
      cargoWithProfile build --locked -p videocall-mic-encoder
      cargoWithProfile build --locked -p videocall-theme --features gallery --bin videocall-theme-gallery
    '';
  });
  # ---- videocall-cli --------------------------------------------------------

  # Native capture client (camera/audio) — a host binary, not a container:
  # there is no docker anywhere in its path anymore. Linux-only under nix
  # (alsa/v4l); on macOS the AVFoundation capture layer shells out to the
  # system Swift toolchain, which the nix sandbox cannot use — build with
  # `cargo build -p videocall-cli` there. Pure-Rust VP9 is the default; the
  # C libvpx backend stays opt-in via the crate's `libvpx` feature.
  videocall-cli =
    if pkgs.stdenv.isLinux then
      craneLibHost.buildPackage {
        pname = "videocall-cli";
        version = "4.0.0";
        inherit src;
        cargoExtraArgs = "-p videocall-cli";
        doCheck = false;
        nativeBuildInputs = [ pkgs.pkg-config pkgs.cmake pkgs.nasm pkgs.perl ];
        buildInputs = [ pkgs.alsa-lib pkgs.openssl ];
        LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
        # bindgen for v4l2-sys-mit (nokhwa) parses linux/videodev2.h; clang in
        # the sandbox sees no kernel or libc headers unless they are passed in.
        BINDGEN_EXTRA_CLANG_ARGS = "-isystem ${pkgs.linuxHeaders}/include -isystem ${pkgs.glibc.dev}/include";
        meta.mainProgram = "videocall-cli";
      }
    else
      throw "videocall-cli under nix is Linux-only; on macOS run `cargo build -p videocall-cli` (needs the system Xcode toolchain for AVFoundation)";

  # ---- leptos website -------------------------------------------------------

  # cargo-leptos drives its own cargo invocations (wasm lib + musl server bin),
  # so this is one mkCargoDerivation over the website's OWN workspace/lockfile.
  # Tailwind runs as a pre-step with the pinned binary (3.4.17, exactly what
  # package.json asked npm for) — the tailwind-* metadata keys are stripped so
  # cargo-leptos does not try to download its own tailwind in the sandbox.
  craneLibLeptos = (mkCraneLib pkgsLinux).overrideToolchain rust.leptosRustBuild;

  websiteSrc = lib.cleanSource ../leptos-website;

  website = craneLibLeptos.mkCargoDerivation {
    pname = "leptos-website";
    version = "0.1.0";
    src = websiteSrc;
    cargoArtifacts = null;
    cargoVendorDir = craneLibLeptos.vendorCargoDeps { src = websiteSrc; };
    doCheck = false;
    # mkCargoDerivation defaults to tarring target/ into $out (target.tar.zst),
    # which bloats the output by hundreds of MB and drags the whole cargo
    # vendor dir into the image closure. This output is terminal — nothing
    # chains off its artifacts.
    doInstallCargoArtifacts = false;

    nativeBuildInputs = [
      p.pkgsLeptos.cargo-leptos
      pkgs.tailwindcss
      pkgs.binaryen
      pkgs.cmake
      pkgs.nasm
      pkgs.perl
      pkgs.pkg-config
      pkgs.nukeReferences
    ];
    buildInputs = [ pkgsLinuxStatic.openssl ];

    LEPTOS_HASH_FILES = "false";
    # tree-sitter's C (via femark) compiles with gcc's outline-atomics helpers
    # (__aarch64_ldadd4_sync), which rustc's musl link cannot satisfy without
    # libgcc — compile the C without them instead (aarch64-musl only).
    "CFLAGS_${builtins.replaceStrings ["-"] ["_"] muslTarget}" =
      lib.optionalString (muslTarget == "aarch64-unknown-linux-musl") "-mno-outline-atomics";

    postPatch = ''
      # tailwind runs below with the pinned binary, not via cargo-leptos
      sed -i -e '/^tailwind-input-file/d' -e '/^tailwind-config-file/d' Cargo.toml
      # cross-target the server bin to musl so the image works from any build
      # host. cargo-leptos 0.2.x only reads this from Cargo.toml metadata —
      # a LEPTOS_BIN_TARGET_TRIPLE env var is silently ignored (verified: the
      # server came out Mach-O on a darwin host without this).
      sed -i 's|^\[package.metadata.leptos\]|[package.metadata.leptos]\nbin-target-triple = "${muslTarget}"|' Cargo.toml
    '';

    buildPhaseCargoCommand = ''
      export HOME="$TMPDIR"
      tailwindcss -i input.css --config tailwind.config.js --minify -o style/output.css
      cargo-leptos build --release
    '';

    installPhaseCommand = ''
      mkdir -p $out/bin $out/site
      # the exact triple path — a loose `find` once grabbed a host-built stray
      cp target/${muslTarget}/release/leptos_website $out/bin/leptos_website
      cp -r target/site/. $out/site/
      # rustc embeds vendor-dir paths in panic-location strings, which nix
      # scans into the runtime closure — dragging every vendored crate into
      # the image. This output needs no closure; scrub the refs.
      find $out -type f -exec nuke-refs {} +
    '';
  };

  # wasm-bindgen CLI matching the `wasm-bindgen` crate in Cargo.lock. The CLI
  # and the library must be the exact same version or trunk rejects the wasm,
  # and the pinned nixpkgs stops at 0.2.108. Built with crane from the
  # crate's own published Cargo.lock (nixpkgs' fetchCargoVendor gets 403'd by
  # crates.io; crane vendors from the static CDN). Bump `version` + `hash`
  # (in pkgs.nix) whenever Cargo.lock moves wasm-bindgen.
  wasmBindgenCli = craneLibHost.buildPackage {
    pname = "wasm-bindgen-cli";
    version = "0.2.130";
    src = p.wasmBindgenCliSrc;
    doCheck = false;
    meta.mainProgram = "wasm-bindgen";
  };

  # protoc plugin for `protoc --rs_out=…` — must match the protobuf runtime
  # crate version pinned in videocall-types (generated files assert the
  # runtime version). The crate tarball ships no Cargo.lock; ours is
  # generated once per bump and checked in.
  protobufCodegen = craneLibHost.buildPackage {
    pname = "protobuf-codegen";
    version = "3.7.2";
    src = p.protobufCodegenSrc;
    cargoLock = ./protobuf-codegen.Cargo.lock;
    postPatch = "cp ${./protobuf-codegen.Cargo.lock} Cargo.lock";
    doCheck = false;
  };

  # All four actix-api server binaries in one compile — mirrors the old
  # Dockerfile.actix, and lets the per-service images share one derivation:
  # websocket_server, webtransport_server, metrics_server, metrics_server_snapshot.
  videocall-api-bins = mkNativePackage {
    pname = "videocall-api-bins";
    cargoExtraArgs = "-p videocall-api";
    mainProgram = "websocket_server";
  };

  # Per-service views of videocall-api-bins: a symlink to one binary, no extra
  # cargo build. Keys match the image names in nix/images/.
  mkApiServicePackage = name: bin:
    pkgs.runCommandLocal name { meta.mainProgram = bin; } ''
      mkdir -p $out/bin
      ln -s ${videocall-api-bins}/bin/${bin} $out/bin/${bin}
    '';

  apiServicePackages = lib.mapAttrs mkApiServicePackage {
    websocket-server = "websocket_server";
    webtransport-server = "webtransport_server";
    metrics-server = "metrics_server";
    server-stats = "metrics_server_snapshot";
  };
in
{
  inherit protobufCodegen website videocall-cli wasmBindgenCli;

  # The cache units, exposed so CI can warm them serially before fanning out
  # (and so `nix-build release.nix -A packages.nativeDeps` works by hand).
  inherit nativeDeps wasmDeps;

  # EVERYTHING the image legs need except the per-commit member builds: the
  # crane deps artifacts plus the image runtime payloads (go/dbmate, busybox,
  # caddy, musl tzdata/cacert). Without warming these, every leg rebuilds them
  # on each run and never saves them (they exact-hit the warm key, skipping save).
  ciWarm = pkgs.linkFarm "ci-warm" [
    { name = "native-deps"; path = nativeDeps; }
    { name = "wasm-deps"; path = wasmDeps; }
    { name = "caddy"; path = p.caddyStatic; }
    { name = "busybox"; path = pkgsLinuxStatic.busybox; }
    { name = "dbmate"; path = pkgsLinuxStatic.dbmate; }
    { name = "tzdata"; path = pkgsLinux.tzdata; }
    { name = "cacert"; path = pkgsLinux.dockerTools.caCertificates; }
    { name = "wasm-bindgen-cli"; path = wasmBindgenCli; }
  ];

  inherit videocall-api-bins;

  # One attr per actix-api service, named like its image (images.<name>), so
  # `nix-build release.nix -A packages.websocket-server` gives just that binary
  # with the right meta.mainProgram.
  inherit (apiServicePackages)
    websocket-server webtransport-server metrics-server server-stats;

  meeting-api = mkNativePackage {
    pname = "meeting-api";
    cargoExtraArgs = "-p meeting-api --bin meeting-api";
    mainProgram = "meeting-api";
  };

  # The dbmate tree as one derivation: PostgreSQL migrations in db/migrations
  # (sqlite ones under sqlite/), schema dumps, startup.sh. The images' /app/dbmate
  # and the NixOS module both use it. Its own source, not `src`, so editing a
  # migration doesn't rebuild any Rust.
  migrations = pkgs.runCommandLocal "videocall-migrations" { } ''
    cp -r ${../dbmate} $out
  '';

  bot = mkNativePackage {
    pname = "bot";
    cargoExtraArgs = "-p bot";
    mainProgram = "bot";
  };

  # Dioxus UI static site: trunk build of the main crate + the three wasm
  # worker bins wired in index.html (videocall-codecs worker_decoder, neteq
  # neteq_worker, videocall-mic-encoder mic_encoder), and version.json — replicating the old
  # Dockerfile.dioxus builder stage on top of the shared wasm dep artifacts.
  dioxus-ui-dist = craneLibWasm.mkCargoDerivation (buildMetaEnv // wasmCommonArgs // {
    pname = "dioxus-ui-dist";
    cargoArtifacts = wasmDeps;
    # terminal output (static site) — don't install target.tar.zst; see the
    # website derivation note.
    doInstallCargoArtifacts = false;

    nativeBuildInputs = [
      pkgs.trunk
      wasmBindgenCli
      pkgs.binaryen
      pkgs.nukeReferences
    ];

    buildPhaseCargoCommand = ''
      # trunk 0.21.x reads NO_COLOR but chokes on the value "1"; it also
      # wants a writable HOME for its cache.
      unset NO_COLOR
      export HOME="$TMPDIR"
      pushd dioxus-ui
      trunk build --release --offline --skip-version-check --locked
      # mic_encoder_worklet.js stubs exactly one wasm-bindgen import. If a
      # dependency bump adds another, fail here instead of in the browser.
      mic_imports=$(wasm-dis dist/mic_encoder_bg.wasm | grep '(import ')
      if [ "$(printf '%s\n' "$mic_imports" | grep -c .)" != 1 ] \
        || ! printf '%s' "$mic_imports" | grep -q '"__wbindgen_init_externref_table"'; then
        echo "mic_encoder_bg.wasm imports changed; update mic_encoder_worklet.js:" >&2
        echo "$mic_imports" >&2
        exit 1
      fi
      version=$(grep '^version' Cargo.toml | head -1 | cut -d'"' -f2)
      printf '{"service":"dioxus-ui","version":"%s","git_sha":"%s","git_branch":"%s","build_timestamp":"%s"}\n' \
        "$version" "$(echo "$GIT_SHA" | cut -c1-8)" "$GIT_BRANCH" "$BUILD_TIMESTAMP" \
        > dist/version.json
      popd
    '';

    installPhaseCommand = ''
      mkdir -p $out
      cp -r dioxus-ui/dist/. $out/
      # wasm panic-location strings embed the vendor dir path; scrub so the
      # static site has zero runtime closure (see the website note).
      find $out -type f -exec nuke-refs {} +
    '';
  });
  # The design-system gallery (videocall-theme/gallery), built as a static site
  # with the public URL /theme/ so it can be served from a sub-path of the UI
  # image (see nix/images/dioxus-ui.nix). Same shape as dioxus-ui-dist.
  videocall-theme-gallery = craneLibWasm.mkCargoDerivation (wasmCommonArgs // {
    pname = "videocall-theme-gallery";
    cargoArtifacts = wasmDeps;
    doInstallCargoArtifacts = false;

    nativeBuildInputs = [
      pkgs.trunk
      wasmBindgenCli
      pkgs.binaryen
      pkgs.nukeReferences
    ];

    buildPhaseCargoCommand = ''
      unset NO_COLOR
      export HOME="$TMPDIR"
      pushd videocall-theme/gallery
      trunk build --release --offline --skip-version-check --locked --public-url /theme/
      popd
    '';

    installPhaseCommand = ''
      mkdir -p $out
      cp -r videocall-theme/gallery/dist/. $out/
      find $out -type f -exec nuke-refs {} +
    '';
  });
}
