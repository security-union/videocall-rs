# NixOS module: videocall on one Linux box.
#
#   imports = [ "${videocall-src}/module.nix" ];
#   services.videocall = {
#     enable = true;
#     domain = "meet.example.com";
#     oauth = { issuer = "https://accounts.google.com"; clientId = "…"; };
#     environmentFile = "/run/secrets/videocall.env"; # OAUTH_SECRET=…
#   };
#
# What it runs: meeting-api (REST + login), the WebSocket and WebTransport
# media servers, a dbmate migration oneshot, Caddy in front (TLS, static UI,
# reverse proxy), and by default local PostgreSQL and NATS. Login goes through
# your own OIDC provider (there is no guest login). Guide: docs/SELF_HOSTING_NIXOS.md.
#
# Binaries come only through the package options, whose defaults are this
# repo's own pinned build (default.nix). videocall-rs.cachix.org usually has
# them; when it doesn't, Nix builds them from source. The consumer's nixpkgs
# never builds our Rust.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib)
    concatStringsSep
    filterAttrs
    hasPrefix
    literalExpression
    mkDefault
    mkEnableOption
    mkIf
    mkMerge
    mkOption
    optional
    optionalAttrs
    optionals
    optionalString
    types
    ;

  cfg = config.services.videocall;

  # This repo's pinned build, for the package option defaults.
  videocallPackages =
    (import ../default.nix { system = pkgs.stdenv.hostPlatform.system; }).packages;

  appOrigin = "https://${cfg.domain}";
  # The browser's API base. Single-host layout: /api on the app origin, prefix
  # stripped by Caddy.
  apiBase = if cfg.apiDomain == null then "${appOrigin}/api" else "https://${cfg.apiDomain}";
  # The API *origin*. videocall-cli only accepts a bare origin (--api-url) and
  # signs device registrations for it, so this is DEVICE_TOKEN_AUDIENCE.
  apiOrigin = if cfg.apiDomain == null then appOrigin else "https://${cfg.apiDomain}";

  stateDir = "/var/lib/videocall";
  secretsEnvFile = "${stateDir}/secrets.env";

  # Certificate material shared by Caddy and the WebTransport server.
  certSource =
    if cfg.tls.useACME then
      {
        cert = "/var/lib/acme/${cfg.domain}/fullchain.pem";
        key = "/var/lib/acme/${cfg.domain}/key.pem";
      }
    else
      {
        cert = toString cfg.tls.certFile;
        key = toString cfg.tls.keyFile;
      };
  certUnits = optional cfg.tls.useACME "acme-${cfg.domain}.service";

  isStorePath = p: p != null && hasPrefix builtins.storeDir (toString p);

  natsUrl = "nats://127.0.0.1:${toString config.services.nats.port}";

  # OAuth: one source for meeting-api's OAUTH_* and the UI's button, so they
  # cannot disagree.
  oauthEnv = filterAttrs (_: v: v != null) {
    OAUTH_CLIENT_ID = cfg.oauth.clientId;
    OAUTH_ISSUER = cfg.oauth.issuer;
    OAUTH_AUTH_URL = cfg.oauth.authUrl;
    OAUTH_TOKEN_URL = cfg.oauth.tokenUrl;
    OAUTH_JWKS_URL = cfg.oauth.jwksUrl;
    OAUTH_USERINFO_URL = cfg.oauth.userinfoUrl;
    OAUTH_SCOPES = cfg.oauth.scopes;
  };

  # config.js, written at build time by the same generator the image and the
  # e2e stack run at start. Nothing here is secret.
  uiConfigBody = import ./ui-config.nix { };
  uiRoot =
    pkgs.runCommand "videocall-ui-root"
      {
        API_BASE_URL = apiBase;
        ACTIX_UI_BACKEND_URL = "wss://${cfg.domain}";
        WEBTRANSPORT_HOST = "https://${cfg.domain}:${toString cfg.webtransport.port}";
        ENABLE_OAUTH = "true";
        E2EE_ENABLED = "false";
        WEBTRANSPORT_ENABLED = lib.boolToString cfg.webtransport.enable;
        FIREFOX_ENABLED = lib.boolToString cfg.uiSettings.firefoxEnabled;
        USERS_ALLOWED_TO_STREAM = concatStringsSep "," cfg.uiSettings.usersAllowedToStream;
        SERVER_ELECTION_PERIOD_MS = toString cfg.uiSettings.serverElectionPeriodMs;
        AUDIO_BITRATE_KBPS = toString cfg.uiSettings.audioBitrateKbps;
        VIDEO_BITRATE_KBPS = toString cfg.uiSettings.videoBitrateKbps;
        SCREEN_BITRATE_KBPS = toString cfg.uiSettings.screenBitrateKbps;
        OAUTH_PROVIDER = cfg.oauth.provider;
        VAD_THRESHOLD = cfg.uiSettings.vadThreshold;
      }
      ''
        mkdir -p $out
        cp -r ${cfg.uiPackage}/. $out/
        chmod -R u+w $out
        cat > $out/config.js <<EOF
        ${uiConfigBody}EOF
      '';

  # Headers for the app (mirrors nix/images/dioxus-ui.nix, plus HSTS & co).
  # The CLI device-consent page lives in this app, so it must never be framed.
  securityHeaders = ''
    header {
      Cache-Control "no-store, no-cache, must-revalidate, max-age=0"
      Pragma "no-cache"
      -ETag
      X-Frame-Options "DENY"
      Content-Security-Policy "frame-ancestors 'none'"
      Strict-Transport-Security "max-age=31536000"
      X-Content-Type-Options "nosniff"
      Referrer-Policy "no-referrer"
    }
  '';

  # TLS 1.3 only on the HTTPS vhosts. In ACME mode the caddy module emits its
  # own `tls <cert> <key>` line (useACMEHost); Caddy merges both directives
  # into one connection policy (checked with `caddy adapt`).
  caddyTls =
    optionalString (!cfg.tls.useACME) ''
      tls /run/credentials/caddy.service/videocall-cert /run/credentials/caddy.service/videocall-key
    ''
    + ''
      tls {
        protocols tls1.3
      }
    '';

  # Values the module derives itself, and the one secret it owns. Setting
  # them through `settings` would silently fight the module.
  reservedSettings = [
    "LISTEN_ADDR"
    "CORS_ALLOWED_ORIGIN"
    "AFTER_LOGIN_URL"
    "ALLOWED_REDIRECT_URLS"
    "DEVICE_TOKEN_AUDIENCE"
    "JWT_SECRET"
    "DATABASE_URL"
    "NATS_URL"
    "LISTEN_URL"
    "HEALTH_LISTEN_URL"
    "CERT_PATH"
    "KEY_PATH"
    "ACTIX_PORT"
    "ACTIX_HOST"
    "SESSION_TTL_SECS"
    "SERVICE_VERSION_URLS"
    "SERVICE_TYPE"
  ];
  badSettings = builtins.filter (
    name:
    builtins.elem name reservedSettings
    || hasPrefix "OAUTH_" name
    || hasPrefix "COOKIE_" name
    || builtins.match ".*(SECRET|PASSWORD|TOKEN).*" (lib.toUpper name) != null
  ) (builtins.attrNames cfg.settings);

  # Fail fast instead of signing tokens with a short or empty key, and refuse
  # to start when environmentFile points DATABASE_URL / NATS_URL somewhere
  # other than the local service the module set up (that would split the
  # migrations from the app, or the media servers from each other).
  checkEnv =
    pinned:
    pkgs.writeShellScript "videocall-check-env" (
      ''
        if [ "$(printf '%s' "''${JWT_SECRET:-}" | ${pkgs.coreutils}/bin/wc -c)" -lt 32 ]; then
          echo "JWT_SECRET is missing or shorter than 32 bytes" >&2
          exit 1
        fi
      ''
      + concatStringsSep "" (
        lib.mapAttrsToList (name: value: ''
          if [ "''${${name}:-}" != ${lib.escapeShellArg value} ]; then
            echo "${name} from environmentFile conflicts with the module's local service; set createLocally = false to use an external one" >&2
            exit 1
          fi
        '') pinned
      )
    );

  localDatabaseUrl = "postgres:///videocall?host=/run/postgresql&user=videocall";
  pinnedNats = optionalAttrs cfg.nats.createLocally { NATS_URL = natsUrl; };
  pinnedDb = optionalAttrs cfg.database.createLocally { DATABASE_URL = localDatabaseUrl; };

  # First-boot secrets. Generated once, kept across restarts and upgrades.
  secretsScript = pkgs.writeShellScript "videocall-secrets" ''
    set -eu
    umask 077
    cd ${stateDir}
    if [ ! -s secrets.env ]; then
      printf 'JWT_SECRET=%s\n' "$(${pkgs.openssl}/bin/openssl rand -hex 48)" > secrets.env.tmp
      mv secrets.env.tmp secrets.env
    fi
  '';

  envFiles = [ secretsEnvFile ] ++ optional (cfg.environmentFile != null) (toString cfg.environmentFile);

  hardening = {
    ProtectSystem = "strict";
    ProtectHome = true;
    PrivateTmp = true;
    PrivateDevices = true;
    NoNewPrivileges = true;
    CapabilityBoundingSet = "";
    LockPersonality = true;
    ProtectKernelTunables = true;
    ProtectKernelModules = true;
    ProtectKernelLogs = true;
    ProtectControlGroups = true;
    ProtectClock = true;
    ProtectHostname = true;
    RestrictNamespaces = true;
    RestrictRealtime = true;
    RestrictSUIDSGID = true;
    SystemCallArchitectures = "native";
    ProtectProc = "invisible";
    ProcSubset = "pid";
    # Static Rust binaries with no JIT in Cargo.lock: no W+X mappings needed.
    MemoryDenyWriteExecute = true;
    RemoveIPC = true;
    RestrictAddressFamilies = [
      "AF_INET"
      "AF_INET6"
      "AF_UNIX"
    ];
    SystemCallFilter = [
      "@system-service"
      "~@privileged"
    ];
    UMask = "0077";
    Restart = "on-failure";
    RestartSec = "5s";
  };

  natsDeps = optional cfg.nats.createLocally "nats.service";

  mkPackageOpt =
    attr: description:
    mkOption {
      type = types.package;
      default = videocallPackages.${attr};
      defaultText = literalExpression "(import <videocall-rs> { }).packages.${attr}";
      inherit description;
    };
in
{
  options.services.videocall = {
    enable = mkEnableOption "videocall, a video conferencing server";

    mediaServerPackage = mkPackageOpt "videocall-api-bins" "Package with the `websocket_server` and `webtransport_server` binaries.";
    meetingApiPackage = mkPackageOpt "meeting-api" "Package with the `meeting-api` binary.";
    uiPackage = mkPackageOpt "dioxus-ui-dist" "The built web UI (static files).";
    migrationsPackage = mkPackageOpt "migrations" "The dbmate migrations tree (PostgreSQL migrations in `db/migrations`).";

    domain = mkOption {
      type = types.strMatching "[A-Za-z0-9.-]+";
      example = "meet.example.com";
      description = "Public hostname of the app. Needs a DNS record pointing at this machine.";
    };

    apiDomain = mkOption {
      type = types.nullOr (types.strMatching "[A-Za-z0-9.-]+");
      default = null;
      example = "api.meet.example.com";
      description = ''
        Hostname for meeting-api. `null` serves the API on {option}`domain`
        under `/api` (one DNS record, one certificate). When set it must be
        same-site with {option}`domain` (share the registrable domain), because
        the session cookie is `SameSite=Lax`.
      '';
    };

    environmentFile = mkOption {
      type = types.nullOr types.path;
      default = null;
      example = "/run/secrets/videocall.env";
      description = ''
        Optional EnvironmentFile for meeting-api, both media servers and the
        migration unit. It is loaded after the generated secrets and
        overrides every value the module sets, so keep it to secrets:
        `OAUTH_SECRET`, optionally your own `JWT_SECRET`, and `DATABASE_URL`
        / `NATS_URL` when {option}`database.createLocally` /
        {option}`nats.createLocally` is false (with createLocally = true the
        units refuse to start if this file points elsewhere). Must not be in
        the Nix store.
      '';
    };

    sessionTtlSecs = mkOption {
      type = types.ints.positive;
      default = 30 * 24 * 3600;
      description = "Lifetime of a browser session in seconds.";
    };

    settings = mkOption {
      type = types.attrsOf types.str;
      default = { };
      example = {
        RUST_LOG = "info";
      };
      description = ''
        Extra environment for meeting-api and both media servers (e.g.
        `RUST_LOG`, default `info`). Values land in the unit files in the
        Nix store and are world-readable, so secrets are rejected: put
        secrets in {option}`environmentFile`. Keys the module derives
        (`OAUTH_*`, `COOKIE_*`, `DATABASE_URL`, `NATS_URL`, listen
        addresses, ...) are rejected too.
      '';
    };

    uiSettings = {
      firefoxEnabled = mkOption {
        type = types.bool;
        default = false;
        description = "Allow Firefox clients.";
      };
      usersAllowedToStream = mkOption {
        type = types.listOf (types.strMatching "[^\"\\\\,\n\r]+");
        default = [ ];
        description = "If non-empty, only these users may publish media.";
      };
      serverElectionPeriodMs = mkOption {
        type = types.ints.positive;
        default = 2000;
        description = "How long the client measures servers before picking one.";
      };
      audioBitrateKbps = mkOption {
        type = types.ints.positive;
        default = 65;
        description = "Audio bitrate in kbit/s.";
      };
      videoBitrateKbps = mkOption {
        type = types.ints.positive;
        default = 100;
        description = "Camera bitrate in kbit/s.";
      };
      screenBitrateKbps = mkOption {
        type = types.ints.positive;
        default = 100;
        description = "Screen share bitrate in kbit/s.";
      };
      vadThreshold = mkOption {
        type = types.strMatching "[0-9]+(\\.[0-9]+)?";
        default = "0.02";
        description = "Voice activity threshold (a JS number literal).";
      };
    };

    oauth = {
      clientId = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "OAuth client id at your OIDC provider. Required: there is no guest login.";
      };
      issuer = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "https://accounts.google.com";
        description = "OIDC issuer. When set, meeting-api discovers the endpoints at startup and checks `iss`.";
      };
      authUrl = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Authorization endpoint. Required without {option}`oauth.issuer`.";
      };
      tokenUrl = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Token endpoint. Required without {option}`oauth.issuer`.";
      };
      jwksUrl = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "JWKS endpoint. Required without {option}`oauth.issuer`, so ID tokens are always verified.";
      };
      userinfoUrl = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "UserInfo endpoint (optional).";
      };
      scopes = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Space-separated scopes. meeting-api defaults to `openid email profile`.";
      };
      provider = mkOption {
        type = types.enum [
          ""
          "google"
          "okta"
        ];
        default = "";
        description = "Sign-in button style in the UI. `\"\"` is a generic button.";
      };
    };

    tls = {
      useACME = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Get one certificate for both hostnames through
          {option}`security.acme` (HTTP-01 via Caddy). You still need
          {option}`security.acme.acceptTerms` and
          {option}`security.acme.defaults.email`.
        '';
      };
      certFile = mkOption {
        type = types.nullOr types.path;
        default = null;
        example = "/var/lib/videocall-tls/fullchain.pem";
        description = ''
          PEM certificate chain covering every hostname, when
          {option}`tls.useACME` is false. An absolute path string outside
          the Nix store; read by root through systemd credentials.
        '';
      };
      keyFile = mkOption {
        type = types.nullOr types.path;
        default = null;
        example = "/var/lib/videocall-tls/key.pem";
        description = ''
          PEM private key for {option}`tls.certFile`. An absolute path string
          outside the Nix store (a key in the store is world-readable).
        '';
      };
    };

    webtransport = {
      enable = mkOption {
        type = types.bool;
        default = true;
        description = "Run the WebTransport (QUIC) media server. Clients fall back to WebSocket without it.";
      };
      port = mkOption {
        type = types.port;
        default = 4433;
        description = "UDP port for WebTransport. Not 443: Caddy's HTTP/3 uses 443/udp.";
      };
    };

    openFirewall = mkOption {
      type = types.bool;
      default = false;
      description = ''
        Open TCP 80 (ACME challenges, redirect to https), TCP 443 (HTTPS and
        WebSocket), UDP 443 (Caddy's HTTP/3) and, with
        {option}`webtransport.enable`, the UDP {option}`webtransport.port`.
      '';
    };

    database.createLocally = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Create a local PostgreSQL database `videocall` reached over the unix
        socket with peer auth. With true, the local database is always used:
        a `DATABASE_URL` in {option}`environmentFile` that points elsewhere
        makes meeting-api refuse to start. To use an external database, set
        this to false and put `DATABASE_URL` in {option}`environmentFile`;
        the migration unit and meeting-api both read it from there.
      '';
    };

    nats.createLocally = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Run NATS on 127.0.0.1 without JetStream. It has no authentication,
        so the box should not host untrusted local users. With true, the
        local NATS is always used: a `NATS_URL` in {option}`environmentFile`
        that points elsewhere makes the units refuse to start. To use an
        external NATS, set this to false and put `NATS_URL` in
        {option}`environmentFile`. Either way the WebSocket server binds
        127.0.0.1 only; with local NATS it also gets a loopback-only IP
        filter as a second fence.
      '';
    };
  };

  config = mkIf cfg.enable (mkMerge [
    {
      assertions = [
        {
          assertion = !isStorePath cfg.environmentFile && !builtins.isPath cfg.environmentFile;
          message = "services.videocall.environmentFile must be an absolute path string outside the Nix store (secrets in the store are world-readable).";
        }
        {
          assertion = cfg.oauth.clientId != null;
          message = "services.videocall.oauth.clientId is required: there is no guest login, so meeting-api needs an OIDC provider.";
        }
        {
          assertion =
            cfg.oauth.issuer != null
            || (cfg.oauth.authUrl != null && cfg.oauth.tokenUrl != null && cfg.oauth.jwksUrl != null);
          message = "services.videocall.oauth: set issuer, or all of authUrl, tokenUrl and jwksUrl (without a JWKS URL meeting-api would accept unverified ID tokens).";
        }
        {
          assertion = cfg.tls.useACME || (cfg.tls.certFile != null && cfg.tls.keyFile != null);
          message = "services.videocall.tls: set useACME = true, or both certFile and keyFile.";
        }
        {
          assertion =
            !isStorePath cfg.tls.keyFile
            && !builtins.isPath cfg.tls.keyFile
            && !isStorePath cfg.tls.certFile
            && !builtins.isPath cfg.tls.certFile;
          message = "services.videocall.tls: certFile and keyFile must be absolute path strings outside the Nix store (a key in the store is world-readable).";
        }
        {
          assertion = badSettings == [ ];
          message = "services.videocall.settings: ${concatStringsSep ", " badSettings} not allowed. settings end up world-readable in the Nix store, so put secrets in environmentFile; the other reserved keys are set by the module's own options.";
        }
        {
          assertion = cfg.database.createLocally || cfg.environmentFile != null;
          message = "services.videocall: with database.createLocally = false, DATABASE_URL must come from environmentFile.";
        }
        {
          assertion = cfg.nats.createLocally || cfg.environmentFile != null;
          message = "services.videocall: with nats.createLocally = false, NATS_URL must come from environmentFile.";
        }
      ];

      users.users.videocall = {
        isSystemUser = true;
        group = "videocall";
        description = "videocall meeting-api";
      };
      users.groups.videocall = { };

      services.postgresql = mkIf cfg.database.createLocally {
        enable = true;
        ensureDatabases = [ "videocall" ];
        ensureUsers = [
          {
            name = "videocall";
            ensureDBOwnership = true;
          }
        ];
      };

      services.nats = mkIf cfg.nats.createLocally {
        enable = true;
        # nothing on the box uses JetStream (no `jetstream` in actix-api,
        # meeting-api or the videocall-* crates)
        jetstream = false;
        settings.host = "127.0.0.1";
      };

      networking.firewall = mkIf cfg.openFirewall {
        allowedTCPPorts = [
          80
          443
        ];
        allowedUDPPorts = [ 443 ] ++ optional cfg.webtransport.enable cfg.webtransport.port;
      };

      systemd.services.videocall-secrets = {
        description = "videocall: generate first-boot secrets";
        wantedBy = [ "multi-user.target" ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          ExecStart = secretsScript;
          StateDirectory = "videocall";
          StateDirectoryMode = "0700";
          PrivateNetwork = true;
          ProtectSystem = "strict";
          ProtectHome = true;
          PrivateTmp = true;
          NoNewPrivileges = true;
        };
      };

      systemd.services.videocall-migrate = {
        description = "videocall: database migrations";
        wantedBy = [ "multi-user.target" ];
        after = [ "network-online.target" ] ++ optional cfg.database.createLocally "postgresql.target";
        wants = [ "network-online.target" ];
        requires = optional cfg.database.createLocally "postgresql.target";
        serviceConfig = hardening // {
          Type = "oneshot";
          RemainAfterExit = true;
          Restart = "no";
          User = "videocall";
          Group = "videocall";
          EnvironmentFile = optional (cfg.environmentFile != null) (toString cfg.environmentFile);
          # `migrate`, not `up`: the database already exists, and the store
          # is read-only so no schema dump.
          ExecStart = concatStringsSep " " (
            [
              "${pkgs.dbmate}/bin/dbmate"
              "--no-dump-schema"
              "--wait"
              "--migrations-dir"
              "${cfg.migrationsPackage}/db/migrations"
            ]
            ++ optionals cfg.database.createLocally [
              "--url"
              "postgres://videocall@/videocall?socket=/run/postgresql"
            ]
            ++ [ "migrate" ]
          );
        };
      };

      systemd.services.videocall-meeting-api = {
        description = "videocall meeting-api";
        wantedBy = [ "multi-user.target" ];
        after = [
          "network-online.target"
          "videocall-secrets.service"
          "videocall-migrate.service"
        ]
        ++ natsDeps;
        wants = [ "network-online.target" ] ++ natsDeps;
        requires = [
          "videocall-secrets.service"
          "videocall-migrate.service"
        ];
        # OIDC discovery runs once at startup; keep retrying while the
        # provider is unreachable (e.g. the network is still coming up).
        startLimitIntervalSec = 0;
        environment = {
          RUST_LOG = "info";
          LISTEN_ADDR = "127.0.0.1:8081";
          COOKIE_SECURE = "true";
          # Must be set: empty means mirror any origin, with credentials.
          CORS_ALLOWED_ORIGIN = appOrigin;
          AFTER_LOGIN_URL = appOrigin;
          ALLOWED_REDIRECT_URLS = appOrigin;
          DEVICE_TOKEN_AUDIENCE = apiOrigin;
          OAUTH_REDIRECT_URL = "${apiBase}/login/callback";
          SESSION_TTL_SECS = toString cfg.sessionTtlSecs;
          SERVICE_VERSION_URLS = concatStringsSep "," (
            [ "http://127.0.0.1:8080/version" ]
            ++ optional cfg.webtransport.enable "http://127.0.0.1:5321/version"
          );
        }
        // pinnedDb
        // pinnedNats
        // oauthEnv
        // cfg.settings;
        serviceConfig = hardening // {
          User = "videocall";
          Group = "videocall";
          EnvironmentFile = envFiles;
          ExecStartPre = checkEnv (pinnedDb // pinnedNats);
          ExecStart = "${cfg.meetingApiPackage}/bin/meeting-api";
          RestartSec = "10s";
        };
      };

      systemd.services.videocall-websocket = {
        description = "videocall WebSocket media server";
        wantedBy = [ "multi-user.target" ];
        after = [
          "network-online.target"
          "videocall-secrets.service"
        ]
        ++ natsDeps;
        wants = [ "network-online.target" ] ++ natsDeps;
        requires = [ "videocall-secrets.service" ];
        environment = {
          RUST_LOG = "info";
          # Only Caddy talks to it; the loopback bind is the fence that holds
          # with remote NATS too.
          ACTIX_HOST = "127.0.0.1";
          ACTIX_PORT = "8080";
          SERVICE_TYPE = "websocket";
        }
        // pinnedNats
        // cfg.settings;
        serviceConfig = hardening // {
          DynamicUser = true;
          EnvironmentFile = envFiles;
          ExecStartPre = checkEnv pinnedNats;
          ExecStart = "${cfg.mediaServerPackage}/bin/websocket_server";
          LimitNOFILE = 1048576;
        }
        # Defence in depth on top of the loopback bind. Only with local NATS:
        # a remote NATS needs outbound traffic this filter would block.
        // optionalAttrs cfg.nats.createLocally {
          IPAddressDeny = "any";
          IPAddressAllow = "localhost";
        };
      };

      systemd.services.videocall-webtransport = mkIf cfg.webtransport.enable {
        description = "videocall WebTransport media server";
        wantedBy = [ "multi-user.target" ];
        after = [
          "network-online.target"
          "videocall-secrets.service"
        ]
        ++ natsDeps
        ++ certUnits;
        wants = [ "network-online.target" ] ++ natsDeps ++ certUnits;
        requires = [ "videocall-secrets.service" ];
        environment = {
          RUST_LOG = "info";
          LISTEN_URL = "0.0.0.0:${toString cfg.webtransport.port}";
          HEALTH_LISTEN_URL = "127.0.0.1:5321";
          CERT_PATH = "/run/credentials/videocall-webtransport.service/cert";
          KEY_PATH = "/run/credentials/videocall-webtransport.service/key";
          SERVICE_TYPE = "webtransport";
        }
        // pinnedNats
        // cfg.settings;
        # No ExecReload on purpose: the server loads its certificate once,
        # and the ACME hook's `try-reload-or-restart` restarts a unit that
        # cannot reload. That happens on every renewal, and once on first
        # boot when the real certificate replaces the self-signed placeholder.
        serviceConfig = hardening // {
          DynamicUser = true;
          EnvironmentFile = envFiles;
          LoadCredential = [
            "cert:${certSource.cert}"
            "key:${certSource.key}"
          ];
          ExecStartPre = checkEnv pinnedNats;
          ExecStart = "${cfg.mediaServerPackage}/bin/webtransport_server";
          LimitNOFILE = 1048576;
        };
      };

      services.caddy = {
        enable = true;
        # Caddy's default error log (level ERROR) records the full request
        # URI, so a 502 on /lobby?token=... would put a room token in the
        # journal. Strip the token from logged URIs.
        logFormat = ''
          level ERROR
          format filter {
            wrap json
            fields {
              request>uri query {
                delete token
              }
            }
          }
        '';
        virtualHosts = {
          ${cfg.domain} = {
            useACMEHost = mkIf cfg.tls.useACME cfg.domain;
            # no access logs: room tokens ride in ?token=
            logFormat = null;
            extraConfig =
              caddyTls
              + securityHeaders
              + optionalString (cfg.apiDomain == null) ''
                # videocall-cli talks to a bare origin, so meeting-api's
                # device and meeting routes also answer at the root.
                handle /api/v1/* {
                  reverse_proxy 127.0.0.1:8081
                }
                handle /cli/* {
                  reverse_proxy 127.0.0.1:8081
                }
                handle_path /api/* {
                  reverse_proxy 127.0.0.1:8081
                }
              ''
              + ''
                handle /lobby {
                  reverse_proxy 127.0.0.1:8080
                }
                handle {
                  root * ${uiRoot}
                  try_files {path} /index.html
                  file_server
                }
              '';
          };
        }
        // optionalAttrs (cfg.apiDomain != null) {
          ${cfg.apiDomain} = {
            useACMEHost = mkIf cfg.tls.useACME cfg.domain;
            logFormat = null;
            extraConfig = caddyTls + securityHeaders + ''
              reverse_proxy 127.0.0.1:8081
            '';
          };
        }
        // optionalAttrs cfg.tls.useACME {
          # HTTP-01 challenges for security.acme, everything else to https.
          "http://${cfg.domain}" = {
            serverAliases = optional (cfg.apiDomain != null) "http://${cfg.apiDomain}";
            logFormat = null;
            extraConfig = ''
              handle /.well-known/acme-challenge/* {
                root * /var/lib/acme/acme-challenge
                file_server
              }
              handle {
                redir https://{host}{uri} permanent
              }
            '';
          };
        };
      };
    }

    (mkIf (!cfg.tls.useACME) {
      systemd.services.caddy.serviceConfig.LoadCredential = [
        "videocall-cert:${certSource.cert}"
        "videocall-key:${certSource.key}"
      ];
    })

    (mkIf cfg.tls.useACME {
      security.acme.certs.${cfg.domain} = {
        extraDomainNames = optional (cfg.apiDomain != null) cfg.apiDomain;
        webroot = mkDefault "/var/lib/acme/acme-challenge";
        # restarts videocall-webtransport (see the comment on that unit)
        reloadServices = optional cfg.webtransport.enable "videocall-webtransport.service";
      };
    })

  ]);

  meta.maintainers = [ ];
}
