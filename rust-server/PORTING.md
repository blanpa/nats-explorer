# The version in Rust

A port of `go-server/` onto [async-nats](https://github.com/nats-io/nats.rs), the official Rust client. It serves the same React UI (`client/dist`, unchanged) over the same REST and WebSocket API, reads the same environment variables, and uses the same `settings.json`, `secrets.json` and SQLite history: a data directory can move between the two servers in either direction.

```bash
bun run --filter shared build && bun run --filter client build   # the UI
cd rust-server
cargo run --release                          # http://localhost:3002, UI from ../client/dist
cargo build --release --features embed-ui    # one binary with the UI inside
docker build -f rust-server/Dockerfile .     # from the repository root
```

The desktop app is the same server behind the feature `desktop`, in a Tauri window: `scripts/build-desktop-rust.sh`.

**Not ported:** the store packages (Flatpak, MSIX, winget) with the `distribution` field that names them, and the `PPROF` listener. Server binaries and the container image of a release are built from `go-server/`.

## Where things are

| Go | Rust |
|:-- |:-- |
| `main.go`, environment | `main.rs`, `config.rs` |
| `server.go`, `features.go`, `restrict.go` | `server.rs`, `http.rs`, `auth/mod.rs` |
| `run_cli.go`, `hash-password` | `cli.rs` |
| `autoconnect.go`, `reopen.go` | `autoconnect.rs`, `reopen.rs` |
| `desktop.go` (Wails) | `desktop.rs` (Tauri), `tauri.conf.json` |
| `feature_update.go`, `internal/update` | `update/` |
| `ui_embed.go`, `ui_noembed.go`, `version.go`, `metrics.go` | `ui.rs`, `version.rs`, `metrics.rs` |
| `feature_alerts.go`, `internal/alerts` | `alerts/` |
| `feature_audit.go` / `feature_contexts.go` / `feature_bundle.go` | `audit.rs` / `contexts.rs` / `handlers/bundle.rs` |
| `feature_schema.go`, `feature_schemas.go`, `internal/schema` | `schema/` |
| `internal/auth` | `auth/` |
| `internal/connection` | `connection/` |
| `internal/filter` (cel-go) | `filter.rs` (cel) |
| `internal/handler` | `handlers/`, one file per feature |
| `internal/history` | `history/` |
| `internal/settings` | `settings.rs`, `handlers/settings.rs` |
| `internal/subscription` | `subscription/`, `subject.rs`, `message.rs` |
| `internal/ws` | `ws.rs` |

JetStream configurations are read and written as raw JSON through the API (`handlers/jetstream.rs`), so a field the client library does not know yet survives an update.

## Deliberate differences

- **Connections through SSH** use a listener on the loopback interface per server, because async-nats has no hook for the dialer.
- **Closing a connection while it reconnects** parks its task: async-nats cannot be told to stop then. No client comes back.
- **The websocket is not compressed** (no permessage-deflate). MessagePack frames work as before.
- **JSON bodies** are limited to 100 MiB; Go had no limit. Bundles have limits on what they unpack to.
- **An empty `AUTH_USERS` file** stops the start instead of leaving the server open.
- **A login in the server URL** (`nats://user:pass@host`, `nats://token@host`) is taken from the first URL that has one, for all servers of the connection; the Go client keeps one per server.
- **The SMTP password** is only sent over TLS or to localhost.
- **The desktop app** has names of its own (`nats-explorer-rust`, "NATS Explorer Rust"), so it can be installed next to the one in Go and is only updated with its own packages. The data directory is the same. Links open in the system browser through the window itself, not through `window.runtime` of Wails.
- **Header names and values** are checked before publishing.
- **A KV key with a slash** can be opened; the Go router hands it on still escaped and answers "invalid key".
- **A push consumer** can be read by name, and a page past the end of a stream is empty instead of an error 500.
- **`run -json`** leaves `result` out for a template that could not be sent.
- **Error texts** that come from the client library or the JSON parser read differently. The status codes are the same but for the cases above and an invalid bucket name (400, was 502).
- **The file name of a bundle** carries the time in UTC.

## Quirks kept

- `ackPolicy` is answered as `AckExplicit`, `AckNone`, `AckAll`, and updating a consumer compares against that name.
- Updating a KV bucket without `ttl` sets it to 0, without `description` clears it.
- Only `application/json` answers are compressed, not the assets.

## Tests

Unit tests sit next to the code and cover the pure parts of each Go package: rules and windows, auth and OIDC, filters, history and its database, schemas, series, templates, topology, tree and budgets, settings. Several Go tests are often one Rust test here.

What the Go suite checks over HTTP (`go-server/server_*_test.go`) was not translated but run against this binary: in a scratch copy of `go-server`, `createServer` started the Rust server with the environment that the test's configuration stands for, and proxied to it. That harness is not part of the repository.

Behavior of the Go connection, writer-queue and hub tests that reach into Go internals has no one-to-one counterpart. Outage and reconnect, auto-connect to a server that comes later, a server that allows one connection, TLS, mTLS, handshake first, NKey, token, password and the SSH bastion were checked end to end with the same harness.

## Verification

Run on 2026-12-28 and 29, Linux, Rust 1.98, nats-server 2.14 (embedded) and 2.15 (Docker):

- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`: clean. `cargo test`: 126 passed.
- The Go HTTP suite against this binary: 60 of 63 pass. The other three start the desktop app's mode, which the harness cannot; unit tests cover the same. For the harness, three URLs with a raw `>` were escaped (the Rust HTTP parser refuses it, browsers escape it), one test expects `mode` "server", and the settings are read back from the file.
- 8 further end-to-end tests for the connections listed above, `run` and accounts narrowed to some connections: pass.
- 228 requests sent to both servers and compared: what differs is listed above, besides times and counters.
- Playwright against the Docker image: 14 passed, 1 skipped, 1 failed. "dragging across a chart" fails the same way against the Go server on that machine.
- A history database written by one server gives the same answers in the other.
- The updater's Go tests were translated (`update/tests.rs`). `scripts/test-update.sh rust` updates real Linux packages end to end: 41 checks pass, as they do for the app in Go.
- The desktop app was operated in a virtual display on Linux: live data, links into the system browser, downloads, the file dialog.
- Benchmark against the Go server: [docs/rust-server.md](../docs/rust-server.md#benchmark).
