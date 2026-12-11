# NixOS VM test: the services.videocall module on one box.
#
# One VM imports nix/module.nix with a self-signed certificate (tls.certFile)
# and a dummy OAuth provider given by explicit authUrl/tokenUrl/jwksUrl, so
# meeting-api starts without fetching anything (no OAUTH_ISSUER, no OIDC
# discovery). No environmentFile: the JWT secret is the generated one. The
# script checks the units, the generated secret (mode, idempotence, kept out
# of unit files), Caddy's routing (UI, config.js, /api prefix strip, the
# CLI's root routes, /lobby), TLS 1.3 only, security headers on proxied
# answers, that the API rejects anonymous calls, that /api/login redirects to
# the provider with PKCE S256, that room tokens stay out of the journal, and
# that the internal ports get no answer on the external address even with
# the firewall off.
#
# Run (Linux with KVM only):  nix-build release.nix -A tests.single-box
{ p }:
let
  inherit (p) pkgs;

  domain = "videocall.test";
  authUrl = "https://idp.invalid/authorize";

  # A throwaway CA and a leaf for `domain`, made at build time. The module
  # refuses a key in the store, so the node copies it to /run at boot.
  certs = pkgs.runCommand "videocall-test-certs" { nativeBuildInputs = [ pkgs.openssl ]; } ''
    mkdir -p $out
    cd $out
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
      -keyout ca.key -out ca.pem -days 3650 -subj "/CN=videocall test CA"
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
      -keyout key.pem -out leaf.csr -subj "/CN=${domain}"
    printf 'subjectAltName=DNS:${domain}\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' > ext
    openssl x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial \
      -days 3650 -extfile ext -out leaf.pem
    cat leaf.pem ca.pem > fullchain.pem
    rm ca.key leaf.csr ext
  '';
  tlsDir = "/run/videocall-test-tls";
in
if !pkgs.stdenv.isLinux then
  throw "tests.single-box is a NixOS VM test: evaluate it on a Linux system (CI), or with --argstr system x86_64-linux / aarch64-linux."
else
  pkgs.testers.runNixOSTest {
    name = "videocall-single-box";
    globalTimeout = 600;

    nodes.machine =
      { pkgs, ... }:
      {
        imports = [ ../module.nix ];

        # Install the certificate outside the store before any service
        # starts (systemd-tmpfiles-setup runs before sysinit.target).
        systemd.tmpfiles.rules = [
          "d ${tlsDir} 0700 root root -"
          "C ${tlsDir}/fullchain.pem - - - - ${certs}/fullchain.pem"
          "C ${tlsDir}/key.pem - - - - ${certs}/key.pem"
          "z ${tlsDir}/fullchain.pem 0644 root root -"
          "z ${tlsDir}/key.pem 0600 root root -"
        ];

        services.videocall = {
          enable = true;
          inherit domain;
          tls = {
            useACME = false;
            certFile = "${tlsDir}/fullchain.pem";
            keyFile = "${tlsDir}/key.pem";
          };
          # Nothing here is ever contacted: no issuer means no discovery.
          oauth = {
            clientId = "videocall-test";
            inherit authUrl;
            tokenUrl = "https://idp.invalid/token";
            jwksUrl = "https://idp.invalid/jwks";
          };
        };

        # Off on purpose: the internal ports must be confined by their own
        # binds and filters, not by the firewall.
        networking.firewall.enable = false;

        virtualisation.memorySize = 2048;
        environment.systemPackages = [
          pkgs.curl
          pkgs.jq
        ];
      };

    testScript = ''
      import json

      DOMAIN = "${domain}"
      AUTH_URL = "${authUrl}"
      # Through Caddy on loopback, verifying the test CA.
      CURL = f"curl -sS --cacert ${certs}/ca.pem --resolve {DOMAIN}:443:127.0.0.1"
      BASE = f"https://{DOMAIN}"
      UNITS = ["videocall-meeting-api", "videocall-websocket", "videocall-webtransport"]
      SECURITY_HEADERS = [
          "x-frame-options: deny",
          "content-security-policy: frame-ancestors 'none'",
          "strict-transport-security:",
          "x-content-type-options: nosniff",
          "referrer-policy: no-referrer",
      ]
      SENTINEL = "SENTINEL7f3a9c"


      def status(path):
          return machine.succeed(f"{CURL} -o /dev/null -w '%{{http_code}}' '{BASE}{path}'").strip()


      def assert_security_headers(path):
          headers = machine.succeed(f"{CURL} -D - -o /dev/null '{BASE}{path}'").lower()
          for h in SECURITY_HEADERS:
              assert h in headers, (path, h, headers)


      machine.wait_for_unit("multi-user.target")

      with subtest("migrations ran"):
          machine.wait_for_unit("videocall-migrate.service")
          machine.succeed("test \"$(systemctl show -p Result --value videocall-migrate.service)\" = success")
          machine.succeed("runuser -u videocall -- psql -d videocall -tAc 'select count(*) from schema_migrations' | grep -qv '^0$'")

      with subtest("services are up"):
          for unit in UNITS + ["caddy"]:
              machine.wait_for_unit(f"{unit}.service")
          machine.wait_until_succeeds("curl -sf http://127.0.0.1:8081/version", timeout=60)
          machine.wait_until_succeeds("curl -sf http://127.0.0.1:8080/version", timeout=60)
          machine.wait_until_succeeds("curl -sf http://127.0.0.1:5321/healthz | grep -qx Ok", timeout=60)

      with subtest("JWT secret was generated, root-only"):
          machine.succeed("test \"$(stat -c '%a %U' /var/lib/videocall)\" = '700 root'")
          machine.succeed("test \"$(stat -c '%a %U' /var/lib/videocall/secrets.env)\" = '600 root'")
          machine.succeed("grep -Eqx 'JWT_SECRET=[0-9a-f]{96}' /var/lib/videocall/secrets.env")

      with subtest("JWT secret stays out of the unit definitions"):
          for unit in UNITS:
              env = machine.succeed(f"systemctl show -p Environment {unit}.service")
              assert "JWT_SECRET" not in env, (unit, env)
          machine.succeed("ls /etc/systemd/system/videocall-meeting-api.service")
          machine.fail("grep -Rs 'JWT_SECRET=' /etc/systemd/system/videocall-*")

      with subtest("JWT secret generation is idempotent"):
          before = machine.succeed("sha256sum /var/lib/videocall/secrets.env")
          machine.succeed("systemctl restart videocall-secrets.service")
          after = machine.succeed("sha256sum /var/lib/videocall/secrets.env")
          assert before == after, (before, after)

      with subtest("Caddy serves the UI with its headers"):
          machine.wait_until_succeeds(f"{CURL} -sf {BASE}/ -o /dev/null", timeout=60)
          index = machine.succeed(f"{CURL} -f {BASE}/")
          assert '<script src="/config.js">' in index, index
          assert_security_headers("/")

      with subtest("HTTPS is TLS 1.3 only"):
          machine.succeed(f"{CURL} --tlsv1.3 -f -o /dev/null {BASE}/")
          machine.fail(f"{CURL} --tlsv1.2 --tls-max 1.2 -o /dev/null {BASE}/")

      with subtest("config.js carries the derived URLs"):
          config = machine.succeed(f"{CURL} -f {BASE}/config.js")
          for line in [
              f'apiBaseUrl: "https://{DOMAIN}/api"',
              f'wsUrl: "wss://{DOMAIN}"',
              f'webTransportHost: "https://{DOMAIN}:4433"',
              'oauthEnabled: "true"',
              'e2eeEnabled: "false"',
              'webTransportEnabled: "true"',
              'oauthProvider: ""',
          ]:
              assert line in config, (line, config)

      with subtest("/api is meeting-api with the prefix stripped"):
          via_caddy = json.loads(machine.succeed(f"{CURL} -f {BASE}/api/version"))
          direct = json.loads(machine.succeed("curl -sf http://127.0.0.1:8081/version"))
          assert via_caddy == direct, (via_caddy, direct)

      with subtest("anonymous API calls are rejected, with the security headers"):
          # the UI's path (prefix) and the CLI's path (origin root)
          for path in ["/api/session", "/api/api/v1/meetings", "/api/v1/meetings"]:
              assert status(path) == "401", path
          assert_security_headers("/api/session")
          assert_security_headers("/api/v1/meetings")

      with subtest("/cli/authorize reaches meeting-api"):
          out = machine.succeed(f"{CURL} -o /dev/null -w '%{{http_code}} %{{redirect_url}}' '{BASE}/cli/authorize?client=test'")
          code, location = out.split(" ", 1)
          assert code == "302", out
          assert location.startswith(f"{BASE}/devices/authorize?request="), location

      with subtest("/login is the SPA, /api/login starts OAuth with PKCE"):
          assert '<script src="/config.js">' in machine.succeed(f"{CURL} -f {BASE}/login")
          out = machine.succeed(f"{CURL} -o /dev/null -w '%{{http_code}} %{{redirect_url}}' {BASE}/api/login")
          code, location = out.split(" ", 1)
          assert code in ("302", "303", "307"), out
          assert location.startswith(AUTH_URL + "?"), location
          assert "code_challenge_method=S256" in location, location
          assert "client_id=videocall-test" in location, location
          assert f"redirect_uri=https://{DOMAIN}/api/login/callback" in location, location

      with subtest("the WebSocket route goes to the media server"):
          # no token: actix's query extractor answers 400 (the SPA would be 200)
          assert status("/lobby") == "400"
          # a bad token: the relay's own 403 (TokenError::Invalid)
          assert status(f"/lobby?token={SENTINEL}") == "403"

      with subtest("room tokens stay out of the journal"):
          # upstream down: Caddy answers 502 and writes an error log line
          # that includes the request URI
          machine.succeed("systemctl stop videocall-websocket.service")
          assert status(f"/lobby?token={SENTINEL}") == "502"
          machine.succeed("systemctl start videocall-websocket.service")
          machine.wait_until_succeeds("curl -sf http://127.0.0.1:8080/version", timeout=60)
          machine.succeed("journalctl --sync")
          machine.succeed("journalctl -b -u caddy.service | grep -q 'http.log.error'")
          machine.fail(f"journalctl -b | grep -q {SENTINEL}")

      with subtest("internal ports get no answer on the external address"):
          # This covers eth1 only, with the firewall off: 8080 and 5321 are
          # bound to loopback (8080 also has an IP filter), 8081 too.
          ip = machine.succeed("ip -4 -o addr show eth1 | awk '{print $4}' | cut -d/ -f1").strip()
          machine.fail(f"curl -sS --max-time 5 http://{ip}:8080/version")
          machine.fail(f"curl -sS --max-time 5 http://{ip}:8081/version")
          machine.fail(f"curl -sS --max-time 5 http://{ip}:5321/healthz")
          # and Caddy itself is reachable there
          machine.succeed(f"curl -sS --cacert ${certs}/ca.pem --resolve {DOMAIN}:443:{ip} -f -o /dev/null {BASE}/")

      with subtest("no access logs"):
          machine.fail("ls /var/log/caddy/access-*")
    '';
  }
