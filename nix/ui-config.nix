# The UI's runtime config: the body of a shell heredoc that writes
# `window.__APP_CONFIG` from env, with a default for every key. One
# definition, three callers:
#
#   nix/images/dioxus-ui.nix  container entrypoint, at container start
#   nix/dev-stack.nix         e2eUiRun, at stack start
#   nix/module.nix            NixOS module, at build time (values from options)
#
# Callers wrap it themselves (`cat > "$FILE" <<EOF` … `EOF`), because the
# image needs its read-only-mount probe around the write. The text ends in a
# newline so `${body}EOF` puts the terminator on its own line.
#
# oauthProviderDefault: what OAUTH_PROVIDER falls back to when unset. The
# image uses "" (generic button) and e2e uses "google"; kept per caller so
# neither changes behavior.
{ oauthProviderDefault ? "" }:
''
  window.__APP_CONFIG = Object.freeze({
    apiBaseUrl: "''${API_BASE_URL:-http://localhost:8081}",
    wsUrl: "''${ACTIX_UI_BACKEND_URL:-ws://localhost:8080}",
    webTransportHost: "''${WEBTRANSPORT_HOST:-https://127.0.0.1:4433}",
    oauthEnabled: "''${ENABLE_OAUTH:-false}",
    e2eeEnabled: "''${E2EE_ENABLED:-false}",
    webTransportEnabled: "''${WEBTRANSPORT_ENABLED:-false}",
    firefoxEnabled: "''${FIREFOX_ENABLED:-false}",
    usersAllowedToStream: "''${USERS_ALLOWED_TO_STREAM:-}",
    serverElectionPeriodMs: ''${SERVER_ELECTION_PERIOD_MS:-2000},
    audioBitrateKbps: ''${AUDIO_BITRATE_KBPS:-65},
    videoBitrateKbps: ''${VIDEO_BITRATE_KBPS:-100},
    screenBitrateKbps: ''${SCREEN_BITRATE_KBPS:-100},
    oauthProvider: "''${OAUTH_PROVIDER:-${oauthProviderDefault}}",
    vadThreshold: ''${VAD_THRESHOLD:-0.02}
  });
''
