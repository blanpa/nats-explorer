# Mirrors the GitHub "ubuntu-latest" runner closely enough to build and test the
# Linux desktop app and the Windows installer without installing anything on
# the host. Usage: see scripts/build-desktop.sh --docker
FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl git build-essential pkg-config \
      libgtk-3-dev libwebkit2gtk-4.1-dev \
      nsis xvfb xdotool imagemagick x11-apps dpkg-dev file zip \
    && rm -rf /var/lib/apt/lists/*
ARG GO_VERSION=1.26.0
RUN curl -fsSL https://go.dev/dl/go${GO_VERSION}.linux-amd64.tar.gz | tar -C /usr/local -xz
ENV PATH=/usr/local/go/bin:/root/go/bin:$PATH
RUN go install github.com/wailsapp/wails/v2/cmd/wails@v2.13.0
# For the app in Rust (scripts/build-desktop-rust.sh).
ARG RUST_VERSION=1.98.0
ENV RUSTUP_HOME=/usr/local/rustup PATH=/usr/local/cargo/bin:$PATH
RUN curl -fsSL https://sh.rustup.rs | CARGO_HOME=/usr/local/cargo sh -s -- -y --no-modify-path --profile minimal --component clippy --default-toolchain ${RUST_VERSION}
# appimagetool as a plain binary (no FUSE needed with --appimage-extract-and-run),
# with the AppImage runtime next to it, both pinned and checked.
COPY fetch-appimagetool.sh /tmp/fetch-appimagetool.sh
RUN /tmp/fetch-appimagetool.sh /usr/local/bin && rm /tmp/fetch-appimagetool.sh
WORKDIR /src
