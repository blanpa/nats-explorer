---
layout: default
title: Deployment
nav_order: 4
---

# Deployment

The desktop app needs no deployment: install it, add connections, done. This page covers running the web UI for a team.

---

## Docker

### Docker Compose (with NATS)

```yaml
# docker-compose.yml
services:
  nats:
    image: nats:latest
    ports:
      - "4222:4222"
      - "8222:8222"
    command: ["--jetstream", "--http_port", "8222", "--store_dir", "/data"]
    volumes:
      - nats-data:/data

  nats-explorer:
    image: ghcr.io/blanpa/nats-explorer:latest
    ports:
      - "3002:3002"
    environment:
      - PORT=3002
      # - AUTH_TOKEN=change-me
    depends_on:
      - nats

volumes:
  nats-data:
```

```bash
docker compose up -d
```

### Standalone container

```bash
docker run -d -p 3002:3002 -e AUTH_TOKEN=change-me ghcr.io/blanpa/nats-explorer:latest
```

---

## Server binary

Download `nats-explorer-server-<version>-<os>-<arch>` from [Releases](https://github.com/blanpa/nats-explorer/releases); the UI is built into the binary, which needs no other file.

### systemd

```ini
# /etc/systemd/system/nats-explorer.service
[Unit]
Description=NATS Explorer
After=network.target

[Service]
Type=simple
User=nats-explorer
WorkingDirectory=/opt/nats-explorer
Environment=PORT=3002
Environment=AUTH_TOKEN=change-me
# optional: keep connections and templates on the server (single-user)
# Environment=STORAGE_DIR=/var/lib/nats-explorer
# Environment=NO_KEYRING=1
ExecStart=/opt/nats-explorer/nats-explorer
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
```

```bash
sudo cp -r nats-explorer-server-0.3.0-linux-x64 /opt/nats-explorer
sudo systemctl enable --now nats-explorer
```

On Windows, run `nats-explorer.exe` from the extracted folder or wrap it with [NSSM](https://nssm.cc/).

---

## Security

- The backend talks to NATS with the credentials the UI sends; the web UI stores them in the browser's local storage without encryption. Put the UI behind `AUTH_TOKEN` and TLS (reverse proxy) when it is reachable by others.
- With `STORAGE_DIR`, credentials go to the keyring or a `secrets.json` readable only by the service user.
- With `STORAGE_DIR`, the credentials of the saved connections are readable by every admin account that may use the connection, because its browser connects with them; viewers do not get them.
- Prefer the login fields of the connection dialog to a login in the server URL (`nats://user:pass@host`). The server shows such a URL with `xxxxx` in place of the secret, but versions up to 0.7.1 did not: support bundles they exported may contain it.
- Websocket upgrades are accepted from the same host and loopback origins only.

---

## Reverse proxy

### Nginx

```nginx
server {
    listen 443 ssl;
    server_name nats-explorer.example.com;

    location / {
        proxy_pass http://127.0.0.1:3002;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
    }
}
```

The `Upgrade` and `Connection` headers are required for the websocket. The audit log writes the address in `X-Real-IP`, or else the last one in `X-Forwarded-For`, together with the proxy's own. Let the proxy set `X-Real-IP` as above: one it passes on unchanged is whatever the client wrote.

### Caddy

```
nats-explorer.example.com {
    reverse_proxy localhost:3002 {
        header_up X-Real-IP {remote_host}
    }
}
```

### Under a subpath

To serve it at `https://tools.example.com/nats/` instead of its own host, start
the server with `BASE_PATH=/nats` and forward the prefix as it is. No rewrite
rule: the server answers on the prefix and writes it into the page, so the UI
builds every URL -- API, websocket, assets -- with it.

```nginx
location /nats/ {
    proxy_pass http://127.0.0.1:3002;   # note: no trailing path, the prefix stays
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
}
```

A proxy that strips the prefix instead (`proxy_pass http://127.0.0.1:3002/`)
needs no `BASE_PATH`, but then the browser's asset URLs no longer match; keep
the prefix.

---

## Kubernetes (Helm)

The chart in `deploy/helm/nats-explorer` installs the server next to a NATS
cluster deployed with the [official NATS chart](https://github.com/nats-io/k8s)
and lists that cluster as a ready-made connection: servers, monitoring
endpoint and, if given, the system account for the cluster view. The example
values in `examples/nats-cluster/` fit together: a three-node JetStream
cluster with an application account and the system account.

```bash
helm repo add nats https://nats-io.github.io/k8s/helm/charts/
helm install nats nats/nats -n messaging --create-namespace \
  -f deploy/helm/nats-explorer/examples/nats-cluster/nats.values.yaml
helm install explorer ./deploy/helm/nats-explorer -n messaging \
  -f deploy/helm/nats-explorer/examples/nats-cluster/explorer.values.yaml
kubectl -n messaging port-forward svc/explorer-nats-explorer 3002:3002
```

Change the example passwords first. The command that `helm install` prints
reads the UI token, which is generated when `auth.token` is empty. Without a
NATS cluster beside it, `--set nats.enabled=false` installs the explorer on
its own.

The ingress path becomes `BASE_PATH`, so `--set ingress.path=/nats` serves it
under a subpath of an existing host without a rewrite annotation. Connections
added in the UI and the recorded history need `persistence.enabled`; without
it both are gone on restart, and the seeded connections are written anew.

**One replica.** Each pod subscribes to NATS itself and records what it sees,
so two pods would answer browsers with different halves of the history. The
chart always runs one.

**Shared settings.** With a seeded connection the server keeps the settings
in `STORAGE_DIR`, not in each browser: everyone using the installation sees
the same connections and can use their credentials.

| Value | Default | What it does |
|:-- |:-- |:-- |
| `nats.enabled` | `true` | Seed the connection to the NATS chart's service `nats.serviceName` |
| `nats.auth.*`, `nats.systemAccount.*` | `none` | Credentials of the application and the system account |
| `extraConnections`, `seed.extraSettings` | empty | More connections and `ne.*` settings to seed |
| `seed.overwrite` | `false` | With persistence, replace the stored settings on every start |
| `persistence.enabled` | `false` | A volume for `STORAGE_DIR`: connections, templates, preferences |
| `config.persistHistory` | `false` | The SQLite copy of the history on that volume |
| `config.historyMb` | `256` | Memory budget for the recorded history |
| `ingress.path` | `/` | Anything else is passed as `BASE_PATH` |
| `auth.mode` | `token` | `token` (`auth.token`, `auth.secretName` or generated), `users` (`auth.usersSecretName`) or `none` |
| `env` | `[]` | More variables, e.g. the `OIDC_*` ones from a secret |

The [chart README](https://github.com/blanpa/nats-explorer/tree/main/deploy/helm/nats-explorer)
lists every value.

---

## If you changed the code

The UI carries a "source" link -- in the status bar, and in the login dialog
before anyone signs in. Unset it leads to this project at the commit the binary
was built from. If you deploy a version you have changed, point it at your own
source:

```bash
SOURCE_URL=https://git.example.org/ops/nats-explorer
```

That is what the AGPL asks of a deployment people reach over a network: its users
have to be able to get the source of the version that is serving them. An
unmodified deployment needs nothing -- the link already points at the source it
was built from. See [License]({{ site.baseurl }}{% link license.md %}).

---

## Release pipeline

Pushing a `v*` tag runs `.github/workflows/release.yml`:

1. **frontend** -- builds and tests the UI once
2. **desktop-linux / desktop-windows / desktop-macos**, and **desktop-rust** for the app in Rust on the same three systems -- build the installers on their native runners and smoke-test them (Linux and macOS: launch under a display and check API, UI and websocket; Windows: silent install, launch, check, uninstall). The Windows job also packs the Microsoft Store package (MSIX), installs it with a throwaway signature, starts it and removes it again
3. **flatpak** -- the Flatpak the way Flathub builds it, from source and offline, then the same smoke test inside the sandbox
4. **server** -- headless binaries for five OS/arch pairs
5. **docker** -- image on GHCR tagged with the version
6. **release** -- GitHub release with every file and `SHA256SUMS.txt`
7. **winget / flathub** -- pull requests to `microsoft/winget-pkgs` and to the app's Flathub repository, once those channels are set up (repository variables `WINGET_ENABLED` and `FLATHUB_ENABLED`); `packaging/README.md` has the steps

A manual `workflow_dispatch` run produces the artifacts without publishing. The MSIX is an artifact of the run, not a release file: the Microsoft Store signs it, and it is uploaded in Partner Center.

| File | Platform |
|:-- |:-- |
| `nats-explorer-desktop-<v>-windows-x64-setup.exe`, `.zip` | Windows desktop |
| `nats-explorer-desktop-<v>-macos-universal.dmg`, `.zip` | macOS desktop |
| `nats-explorer-desktop-<v>-linux-x64.AppImage`, `.deb`, `.tar.gz` | Linux desktop |
| `nats-explorer-rust-desktop-<v>-…` | the desktop app [in Rust]({{ site.baseurl }}{% link rust-server.md %}), the same formats |
| `nats-explorer-server-<v>-{linux-x64,linux-arm64,windows-x64,macos-x64,macos-arm64}` | Server |
| `ghcr.io/blanpa/nats-explorer:<v>` | Docker |

Installers are not code-signed; see the notes on the [Installation]({{ site.baseurl }}{% link installation.md %}) page.
