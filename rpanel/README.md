# rpanel

A small Rust reverse proxy with a server-rendered status panel.

- Configure endpoint groups in YAML.
- Proxy each group to an HTTP or HTTPS upstream.
- Serve a clean panel at `/` with links and optional system status.
- No JavaScript required: the panel is plain HTML/CSS and refreshes with a
  `<meta http-equiv="refresh">` tag.

## Build and run

Requires Rust 1.95 or newer.

```sh
cargo build --release --locked
./target/release/rpanel --config ~/.config/rpanel.yaml
```

The default config file is `rpanel.yaml` in the platform config directory
(`$XDG_CONFIG_HOME`, falling back to `~/.config` on Linux). Check the YAML and
configuration values without opening listeners, resolving hosts, or reading
TLS files:

```sh
rpanel --check --config ./rpanel.example.yaml
```

On Linux with systemd, prepare your config and run the install script. It
installs to `~/.cargo/bin`, grants the `cap_net_bind_service` file capability
so the user service can bind a privileged port, and enables and restarts the
user unit. If the user manager uses a custom `XDG_CONFIG_HOME`, run the
installer with that same setting and put `rpanel.yaml` there first:

```sh
./install.sh
```

`cargo install` on its own replaces the binary and drops the capability, so a
unit that binds port 443 will then fail with "Permission denied".

## Configuration

See [`rpanel.example.yaml`](rpanel.example.yaml) for a complete example.

### `server`

| Key | Default | Description |
| --- | --- | --- |
| `log` | stdout | File to append logs to. |
| `host` | `127.0.0.1` | Listen hostname or IP address, without a port. Write IPv6 without brackets (e.g. `::1`). |
| `port` | `80` | Listen port. |
| `allow_insecure` | `false` | Serve plain HTTP instead of HTTPS. |
| `allow_insecure_upstream` | `false` | Accept invalid upstream TLS certificates (self-signed, wrong hostname). |
| `cert` | — | PEM certificate chain, required unless `allow_insecure`. |
| `key` | — | PEM private key, required unless `allow_insecure`. |

### `panel`

| Key | Default | Description |
| --- | --- | --- |
| `enable` | `true` | Serve the panel at `/`. |
| `refresh_seconds` | `10` | Auto-refresh interval when a status section is visible. `0` disables it. |
| `status.storage` | `true` | Mounted drive usage. |
| `status.ram` | `true` | RAM and swap usage. |
| `status.uptime` | `true` | System uptime. |
| `status.network` | `true` | Current speed and throughput windows. |
| `status.status` | `[]` | systemd units to report. |
| `network_state` | state dir | File that keeps the network history across restarts. Only used when the panel and `status.network` are enabled. |
| `links` | `{}` | Display name -> URL, rendered in order. |

`status.status` entries are either a unit name (`tary`) or a mapping for a user
unit:

```yaml
status:
  - tary
  - name: my-user-service
    user: true
```

Network counters are sampled every 10 seconds while the panel is enabled and
`status.network` is on. The panel shows the current upload/download speed for
"Now", and the total bytes transferred for the last 5 minutes, hour, day,
30 days, and all time. Loopback interfaces are excluded. Newly detected
interfaces start at their current counters rather than counting older traffic.

The history is written to `panel.network_state` (by default
`~/.local/state/rpanel/network.yaml`, or the platform state directory) every
minute and on shutdown, so the windows and the all-time total survive restarts
and reboots. Older samples are grouped into wider time buckets, so long
windows are approximate. Older state files are migrated when loaded; keep a
backup of the old file if you may roll back to an earlier binary. Set
`network_state` to override the location. When the panel or `status.network`
is disabled, network history is neither sampled nor written.

### `groups`

Each group has an upstream `host`, optional flags, and a map of incoming path
patterns to upstream path patterns.

| Key | Default | Description |
| --- | --- | --- |
| `host` | required | Upstream hostname or IP address, with an optional port. Use brackets for IPv6 (e.g. `[::1]:8080`). |
| `https` | `false` | Connect to the upstream over TLS. |
| `paths` | required | Incoming path pattern -> upstream path pattern; at least one entry. |
| `forwarded_prefix` | `false` | Send `X-Forwarded-Prefix` with the matched incoming path prefix (no trailing slash). |
| `rewrite` | `false` | Rewrite root-absolute URLs in HTML/XHTML and CSS responses to the group's path prefix. |
| `preserve_origin` | `false` | Keep the public origin in `Origin`/`Referer` instead of substituting the upstream origin (default ports are still removed). |
| `cookie_namespace` | `false` | Keep the group's cookies under `rp_<prefix>_<name>` to avoid session-cookie name conflicts between apps on the same origin. |

```yaml
groups:
  "Name":
    host: "127.0.0.1:8080"
    https: false
    paths:
      "/name/*": "/*"
  "Tary":
    host: "cow.local:3001"
    https: false
    forwarded_prefix: true
    paths:
      "/tary/*": "/*"
  "API":
    host: "127.0.0.1:8081"
    https: false
    paths:
      "/api/*": "/v1/*"
```

Path matching:

- Exact patterns (`/`, `/health`) match only that path.
- A trailing `/*` matches that prefix and captures the remainder.
  `/api/*` matches `/api/request` with capture `request`.
- The wildcard is substituted into the upstream pattern:
  `/api/request` -> `/v1/request`, and `/name/request` -> `/request`.
- Exact routes win over wildcards, and longer wildcard prefixes win over
  shorter ones.
- If `/x/*` is configured without an exact `/x` route, a request for `/x`
  redirects (308) to `/x/` so relative URLs resolve under that prefix. If an
  existing config used to rely on this redirect despite having an exact `/x`
  mapping, remove the exact mapping to keep redirecting.
- Query strings are preserved.
- Unmatched paths return `404`.

The proxy forwards the method, body, and end-to-end headers, drops hop-by-hop
headers, rewrites `Host`, and adds `X-Forwarded-For` (appended to any
client-supplied value), `X-Forwarded-Host`, `X-Forwarded-Proto`, and
`X-Real-IP`. Groups with `forwarded_prefix` also get `X-Forwarded-Prefix`.
HTTP/1.1 protocol upgrades, including WebSockets, are tunneled.

## Notes

- HTTPS upstreams use the platform's native root certificates. Enable
  `allow_insecure_upstream` only for trusted networks: it disables upstream
  certificate authentication across all groups.
- For same-origin requests, `Origin` and `Referer` are rewritten to the
  upstream origin for apps that validate them against `Host`. Cross-origin
  values are not substituted; the upstream still decides whether to accept
  the request. Same-origin checks ignore default ports (`:443` or `:80`)
  but require the same scheme.
- `X-Forwarded-For` appends the client address to any value the client sent. If
  rpanel is directly exposed to untrusted clients and an upstream trusts that
  header for authorization, strip or ignore it upstream.
- The public scheme used for `X-Forwarded-Proto` and same-origin checks
  comes from `server.allow_insecure`; rpanel overwrites any client-supplied
  `X-Forwarded-Proto` and does not trust one from an upstream proxy. Run
  rpanel as the TLS terminator if you need HTTPS.
- The panel has no authentication. `server.host` defaults to `127.0.0.1`;
  if you expose rpanel, anyone who can reach it can see the panel and its
  links.
- The panel is served with `Content-Security-Policy`, `X-Content-Type-Options`,
  and `Referrer-Policy` headers and is never cached.
- Storage reporting omits virtual filesystems such as `proc`, `sysfs`, and
  `tmpfs`.
- The panel is only registered when `panel.enable` is true. If it is disabled,
  a group with a `/*` or `/` route can serve the root path.
- `systemctl` is invoked with a 2 second timeout per unit. If it is unavailable,
  the panel shows an error for that unit instead of failing the page.
- Logging defaults to `info`. Set `RUST_LOG` (for example `RUST_LOG=debug`) to
  change the filter.
- Use `preserve_origin: true` for reverse-proxy-aware apps that compare
  `Origin` or `Referer` against `X-Forwarded-Host` (e.g. qBittorrent). Default
  ports are removed from these headers so they compare consistently.
- `cookie_namespace: true` renames the group's cookies to
  `rp_<prefix>_<name>` for the browser and restores them for the upstream.
  Every app served under one origin shares the browser's cookie jar, so two
  apps using `SID` (or a stale cookie left over from an earlier setup) shadow
  each other and can cause endless login redirects. Stale un-namespaced
  cookies of the same name are dropped on the way upstream. This avoids
  naming conflicts; it is not a security boundary between apps.
- Use `rewrite: true` for upstreams without a base-path setting. It rewrites
  root-relative `Location` redirects and absolute redirects to the same
  upstream. In uncompressed UTF-8 `200 OK` HTML, XHTML, and CSS responses, it
  prefixes root-absolute URLs in quoted `href`, `src`, `action`, and `poster`
  attributes, and in CSS `url()` values in stylesheets, `<style>` elements,
  and inline styles. Protocol-relative URLs (`//cdn.example/x`), JavaScript,
  and JSON are left alone. To make uncompressed responses more likely, the
  proxy removes the request's `Accept-Encoding` header. Bodies larger than
  4 MiB or that take longer than 2 seconds to buffer are streamed unmodified.
- The server shuts down gracefully on Ctrl-C or SIGTERM.

## Tests

```sh
cargo test --all-targets --locked
```

The test suite covers config parsing and validation, path matching and
rewriting, network calculations and state migration, panel rendering, and
end-to-end proxy behavior against local upstreams.
