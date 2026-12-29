---
layout: default
title: Rust version
nav_order: 7
---

# The version in Rust

The explorer exists twice: in Go (`go-server/`) and in Rust (`rust-server/`) on
[async-nats](https://github.com/nats-io/nats.rs), the official Rust client. Each
is complete, as a server for the browser and as a desktop app. They share the
UI, which is written in TypeScript, and the API it talks to.

<details open markdown="block">
  <summary class="text-delta">Contents</summary>
1. TOC
{:toc}
</details>

---

## Which one to use

| | Go | Rust |
|:-- |:-- |:-- |
| Web UI, REST and WebSocket API | yes | the same |
| Accounts, single sign-on, history, alerts, bundles, `run` | yes | yes |
| Desktop app for Windows, macOS and Linux, with updates | yes, with Wails | yes, with Tauri |
| Microsoft Store, winget and Flathub packages | yes | no |
| Server binaries, container image, Helm chart | in every release | build it yourself |
| Go profiler (`PPROF`) | yes | no |

Both do the same. [The benchmark](#benchmark) says which one does it with less:
Go when many messages stream by, Rust when they are recorded to disk or searched.
As a server, Go is the one that comes ready-made.

---

## Desktop app

| | Download |
|:-- |:-- |
| Windows 10/11 | `nats-explorer-rust-desktop-<version>-windows-x64-setup.exe`, or the `.zip` to run without installing |
| macOS 11+ | `nats-explorer-rust-desktop-<version>-macos-universal.dmg` |
| Linux x64 | `nats-explorer-rust-desktop-<version>-linux-x64.AppImage`, `.deb` or `.tar.gz` |

They are on the [Releases page](https://github.com/blanpa/nats-explorer/releases)
from the first release after 0.7.1. What the [installation guide]({{ site.baseurl }}{% link installation.md %}#desktop-app)
says about unsigned installers, the data directory and updates holds here too.

The app is called *NATS Explorer Rust* and can be installed next to the one in
Go. Both keep their data in the same place, so each opens the connections and the
history of the other. **Do not run both at the same time**: the one that saves
last overwrites the settings of the other. Files you download from the app go to your download folder. An update stays with its version: the
app in Rust only installs packages of the app in Rust.

---

## Build and run

Needs Rust 1.91 or newer, a C compiler (for the bundled SQLite) and Bun for the
UI. From the root of a checkout:

```bash
bun install
bun run --filter shared build && bun run --filter client build
cd rust-server
cargo run --release          # http://localhost:3002, the UI from ../client/dist
```

One binary with the UI inside, to copy to another machine:

```bash
cargo build --release --features embed-ui   # target/release/nats-explorer
```

Or as a container, built from the root of the checkout:

```bash
docker build -f rust-server/Dockerfile -t nats-explorer-rust .
docker run -d -p 3002:3002 nats-explorer-rust
```

The desktop app, into `dist/desktop/`:

```bash
scripts/build-desktop-rust.sh linux            # needs libgtk-3-dev and libwebkit2gtk-4.1-dev
scripts/build-desktop-rust.sh --docker linux   # or in the builder image, with nothing installed
scripts/build-desktop-rust.sh windows          # on Windows; "macos" on macOS
```

Like the Go server it listens on every interface and asks for no login until
`AUTH_TOKEN`, `AUTH_USERS` or `OIDC_ISSUER` is set.

---

## Configuration

The [environment variables]({{ site.baseurl }}{% link installation.md %}#configuration)
are those of the Go server, except `PPROF`. So are the commands
`nats-explorer run` and `nats-explorer hash-password`.

`settings.json`, `secrets.json` and the history database have the same format.
To change from one server to the other, stop the first and start the second with
the same `STORAGE_DIR` and `HISTORY_DB`. Never run both on the same files at the
same time.

---

## Differences

What a user or an operator may notice:

- A login in the server URL (`nats://user:pass@host`) counts for every server of the connection; with several URLs the first one that has a login wins. The Go server keeps one per URL.
- The websocket is not compressed.
- JSON request bodies are limited to 100 MiB.
- An empty `AUTH_USERS` file stops the start.
- Messages that come from the NATS client library are worded differently.

[`PORTING.md`](https://github.com/blanpa/nats-explorer/blob/main/rust-server/PORTING.md)
has the complete list, a map from each Go package to its Rust module, and what
was tested how.

---

## Benchmark

Both servers did the same work against the same NATS server on one laptop (Intel
i7-1165G7, Linux), pinned to half of its cores while the load came from the other
half. The numbers are the median of five runs each; bold is the better one where
the gap is clear.

| | Go | Rust |
|:-- |--:|--:|
| **Watching live**: 50 000 messages/s for 8 s, a browser tab open | | |
| CPU time | **1.2 s** | 2.9 s |
| Memory | 224 MB | 196 MB |
| **Burst**: as fast as the sender can, around 730 000 messages/s | | |
| CPU time | **8.5 s** | 14.2 s |
| Peak memory | 481 MB | **281 MB** |
| **Recording to disk**: 20 000 messages/s for 8 s, with the word index | | |
| Until everything is written | 16.3 s | **8.8 s** |
| CPU time | 15.9 s | **6.7 s** |
| Memory | 168 MB | **98 MB** |
| **Answers per second** to eight clients at once | | |
| Messages of a subject | 3 541 | 3 049 |
| Search in memory | 589 | **779** |
| Search in the database | 43 | **59** |
| Data of a chart | 1 233 | **3 578** |
| Messages of a stream | 1 358 | **1 655** |
| **At rest** | | |
| Start until it answers | 7 ms | 5 ms |
| Memory without a connection | 21 MB | **15 MB** |

- **Go** takes less than half the CPU for messages that only stream by: its NATS client and its websocket need less work per message.
- **Rust** keeps up with 20 000 messages per second on disk; Go needs as long again to catch up, with more than twice the CPU. Rust also answers most queries faster. SQLite is C there and a translation to Go here.
- Neither lost a message, with one exception: in one of the five bursts the Rust server dropped 86 703 of 4 million messages. The laptop was probably busy with something else: the Go run after it also managed only two thirds of the usual rate, but lost nothing.

For the explorer the disk matters most, because the desktop app records by
default: there Rust is ahead. On a server that shows a busy system without
`HISTORY_DB`, Go is. At a few thousand messages per second nobody will notice a
difference.

---

## Working on both

The UI and the types in `shared/` belong to both servers, so a change to the API
has to be made in both. CI runs the Playwright suite against each of them. The
[development guide]({{ site.baseurl }}{% link development.md %}#adding-a-feature) has the steps.
