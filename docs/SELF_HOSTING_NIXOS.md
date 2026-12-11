# Self-hosting videocall on NixOS

One Linux box running NixOS and a domain name are enough to run videocall, with about a dozen lines of config. The NixOS module wires up everything: the meeting API, both media servers, the database, the message bus, TLS, and the web UI.

The way I think about it is a microwave. Nobody who owns one wires the magnetron, the transformer and the door switch. That wiring ships inside the box. The module is that wiring, and the config below is the plug and the buttons.

## What you get

- **meeting-api** on `127.0.0.1:8081`: meetings, login, sessions, device sign-in for the CLI.
- **WebSocket media server** on `127.0.0.1:8080`, reachable only through Caddy.
- **WebTransport media server** on UDP `4433`, QUIC with TLS 1.3.
- **PostgreSQL** and **NATS** on the same box, loopback only.
- **Caddy** in front: HTTPS, the static UI, and the reverse proxy.
- A migration step that runs before meeting-api on every deploy.

Media is encrypted in transit. Caddy only accepts TLS 1.3 for HTTPS and WebSocket, and WebTransport runs on QUIC, which is always TLS 1.3. Port 80 only answers certificate challenges and redirects to HTTPS. Metrics, Prometheus and Grafana are not part of the module.

## The one thing you must bring: a login provider

videocall has no guest login. Every session comes from an OpenID Connect provider, so the module refuses to build without one. Any provider works if it supports the authorization code flow with PKCE (`S256`). If your client has a secret, meeting-api sends it in the token request body (`client_secret_post`), so the provider has to accept that.

At your provider, create a web client with this redirect URI:

```
https://meet.example.com/api/login/callback
```

Google is the worked example in this repo; its client setup is in [docs/OAUTH_HELM_CONFIGURATION.md](https://github.com/security-union/videocall-rs/blob/main/docs/OAUTH_HELM_CONFIGURATION.md). The values are the same here, only the redirect URI changes.

Then give the module the issuer and the client id. With an issuer, meeting-api reads the provider's discovery document at startup and checks the `iss` of every ID token. If your provider has no discovery document, set `authUrl`, `tokenUrl` and `jwksUrl` instead. The module won't let you skip the JWKS URL, because without it ID tokens would be accepted unverified.

## Get the module

Pin a commit from the `main` branch:

```nix
{ config, pkgs, ... }:
let
  videocall = builtins.fetchTarball {
    url = "https://github.com/security-union/videocall-rs/archive/<commit-sha>.tar.gz";
    sha256 = "…"; # nix-prefetch-url --unpack <url>
  };
in
{
  imports = [ "${videocall}/module.nix" ];
}
```

If your system config is a flake, take the repo as a plain input, `inputs.videocall = { url = "github:security-union/videocall-rs/<commit-sha>"; flake = false; };`, and import `"${inputs.videocall}/module.nix"`.

The binaries come from the repo's own pinned build, not from your nixpkgs. The project's public cache usually has them, so add it and you'll mostly download instead of compiling Rust. When the cache doesn't have a path, Nix builds it from source:

```nix
nix.settings.substituters = [ "https://videocall-rs.cachix.org" ];
nix.settings.trusted-public-keys = [ "videocall-rs.cachix.org-1:pNFbnnExLIMZjaUobuE0SlymDCjtJDFd3pmA4ZeKE2w=" ];
```

## Configure it

```nix
services.videocall = {
  enable = true;
  domain = "meet.example.com";
  openFirewall = true;
  environmentFile = "/run/secrets/videocall.env";
  oauth = {
    issuer = "https://accounts.google.com";
    clientId = "1234.apps.googleusercontent.com";
    provider = "google"; # button style: "google", "okta", or "" for a plain one
  };
};
security.acme.acceptTerms = true;
security.acme.defaults.email = "you@example.com";
```

The environment file holds your provider's secret. It is a plain `KEY=value` file, root-only, and never in the Nix store (the module checks):

```
OAUTH_SECRET=the-secret-from-your-provider
```

There's no need for a `JWT_SECRET`. On first boot the box generates one into `/var/lib/videocall/secrets.env` (mode 600, root) and keeps it. If you put your own `JWT_SECRET` in the environment file, yours wins. It must be at least 32 bytes, or the services refuse to start.

The environment file loads last and overrides every value the module derives, so keep it to secrets. Non-secret tweaks such as `RUST_LOG` go in `services.videocall.settings`. That option ends up world-readable in the Nix store, so the module rejects anything there that looks like a secret or that it sets itself.

## External database or NATS

By default PostgreSQL and NATS run on the box, and with `database.createLocally = true` (or `nats.createLocally = true`) the local one is always used. A `DATABASE_URL` or `NATS_URL` in the environment file that points elsewhere makes the services refuse to start, so the migrations and the app can't end up on different databases.

To use your own, set `database.createLocally = false` and put `DATABASE_URL` in the environment file. The migration unit and meeting-api both read it from there. NATS works the same way with `nats.createLocally = false` and `NATS_URL`.

## DNS and ports

One A (and AAAA) record for `meet.example.com` pointing at the box. The API lives on the same name under `/api`, so one record and one certificate cover everything. If you'd rather give the API its own name, set `apiDomain`; it must share the registrable domain with `domain`, because the session cookie is `SameSite=Lax`.

`openFirewall = true` opens TCP 80 and 443, UDP 443 (Caddy's HTTP/3) and UDP 4433 (WebTransport). Nothing else needs to be public. The WebSocket server binds 127.0.0.1, so it stays loopback-only even with the firewall down.

## Certificates

By default the module asks Let's Encrypt for the certificate through `security.acme`, answering the HTTP challenge through Caddy. If you have your own certificate, set `tls.useACME = false` and point `tls.certFile` and `tls.keyFile` at it, as path strings outside the Nix store.

Here's the honest bit. The WebTransport server reads its certificate once, at startup. So the module restarts that server every time the certificate renews, and once on first boot, when the real certificate replaces the self-signed placeholder. Calls in progress lose their WebTransport connection. The client handles that: it retries with backoff, without a limit, and re-elects a server across the WebSocket and WebTransport URLs. The VM test doesn't cover that part. I'd rather say so here than have you find it in the logs.

## The CLI

`videocall-cli` talks to the box by its bare origin:

```
videocall-cli auth login --api-url https://meet.example.com
```

The module routes the CLI's paths (`/api/v1/…`, `/cli/…`) straight to meeting-api, next to the UI's `/api` prefix, so both work on one name. With `apiDomain` set, point the CLI at that name instead: `--api-url https://api.meet.example.com`.

## One box, one tenant

NATS runs without authentication on 127.0.0.1. Anything that runs on the box can publish into it. That's fine for a machine that only runs videocall. Don't put untrusted local users on it.

## Upgrades

Change the pinned commit, rebuild, switch. The `videocall-migrate` unit applies new database migrations before meeting-api restarts, and meeting-api won't start if they fail. Migrations only go forward, so back up PostgreSQL before a big jump:

```
sudo -u postgres pg_dump videocall > videocall.sql
```

Read the commit log for new options; the module asserts on anything it can't run without.

## Where things live

- Module source: [nix/module.nix](https://github.com/security-union/videocall-rs/blob/main/nix/module.nix)
- VM test that boots it: [nix/tests/single-box.nix](https://github.com/security-union/videocall-rs/blob/main/nix/tests/single-box.nix)
- Generated secrets: `/var/lib/videocall/secrets.env`
- Logs: `journalctl -u videocall-meeting-api -u videocall-websocket -u videocall-webtransport -u caddy`
