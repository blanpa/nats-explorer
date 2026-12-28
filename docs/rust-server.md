---
layout: default
title: Rust server
nav_order: 7
---

# The server in Rust

The explorer's server exists twice: in Go (`go-server/`), which the releases,
the container image and the desktop app are built from, and in Rust
(`rust-server/`) on [async-nats](https://github.com/nats-io/nats.rs), the
official Rust client. Both serve the same UI over the same API.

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
| Desktop app and its updates | yes | no |
| Release binaries, container image, Helm chart | yes | build it yourself |
| Go profiler (`PPROF`) | yes | no |

Take the Go server unless you have a reason not to: it is what is released.
The Rust server is for those who would rather build, read or extend a server
in Rust.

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

In a load test with 300 000 messages over 2 000 subjects in about two seconds
neither server lost any and both needed about the same memory; the Rust server
used more CPU time (1.6 to 1.9 s against 0.7 to 1.2 s).

[`PORTING.md`](https://github.com/blanpa/nats-explorer/blob/main/rust-server/PORTING.md)
has the complete list, a map from each Go package to its Rust module, and what
was tested how.

---

## Working on both

The UI and the types in `shared/` belong to both servers, so a change to the API
has to be made in both. CI runs the Playwright suite against each of them. The
[development guide]({{ site.baseurl }}{% link development.md %}#adding-a-feature) has the steps.
