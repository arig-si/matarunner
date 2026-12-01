FROM rust:1.100.0-alpine AS build
RUN apk add --no-cache musl-dev ca-certificates
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    cargo build --locked --release -p matarunner --bin matarunner \
 && cp target/release/matarunner /matarunner \
 && mkdir -p /work

# The matarunner image: a Debian userland with the tools agents reach for. mise installs the
# languages, with defaults in /etc/mise/config.toml; a project's own mise.toml or .tool-versions
# under /work picks other versions, which mise installs on first use.
FROM debian:trixie-20261104-slim AS harness
ARG TARGETARCH
ARG MISE_VERSION=2026.11.5
ARG MISE_SHA256_arm64=3cb907fc1d3f033afab40b4a8efca4fd71440bf91b63bfca3beb3302b0f3a6d5
ARG MISE_SHA256_amd64=7a5b051d6f17d335c502f8047a5175cf3103f347d91942771c60da4e302ebcb0
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates curl wget gnupg openssh-client git git-lfs \
      build-essential pkg-config libssl-dev \
      jq ripgrep fd-find tree file less procps psmisc lsof \
      unzip zip xz-utils bzip2 zstd patch rsync sqlite3 ffmpeg \
 && rm -rf /var/lib/apt/lists/* \
 && ln -s /usr/bin/fdfind /usr/local/bin/fd \
 && case "$TARGETARCH" in \
      arm64) arch=arm64 sha=$MISE_SHA256_arm64 ;; \
      amd64) arch=x64 sha=$MISE_SHA256_amd64 ;; \
      *) echo "no mise build for $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && curl -fsSLo /usr/local/bin/mise "https://github.com/jdx/mise/releases/download/v$MISE_VERSION/mise-v$MISE_VERSION-linux-$arch" \
 && echo "$sha  /usr/local/bin/mise" | sha256sum -c - \
 && chmod 755 /usr/local/bin/mise \
 && useradd --uid 1000 --user-group --create-home --home-dir /home/matarunner --shell /bin/bash matarunner \
 && mkdir -p /work && chown matarunner:matarunner /work \
 && printf '%s\n' '# Debian'"'"'s /etc/profile resets PATH; keep mise'"'"'s tools first in login shells too.' \
      'case ":$PATH:" in *:/opt/mise/shims:*) ;; *) PATH="/opt/mise/shims:/opt/rust/cargo/bin:$PATH" ;; esac' \
      > /etc/profile.d/mise.sh
# The Runner's own user owns the tool installs, so an agent can install the versions a project needs.
ENV HOME=/home/matarunner SHELL=/bin/bash \
    MISE_DATA_DIR=/opt/mise MISE_CACHE_DIR=/opt/mise/cache MISE_YES=1 MISE_TRUSTED_CONFIG_PATHS=/work:/tmp:/home/matarunner \
    RUSTUP_HOME=/opt/rust/rustup CARGO_HOME=/opt/rust/cargo \
    PATH=/opt/mise/shims:/opt/rust/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
COPY <<'TOML' /etc/mise/config.toml
[tools]
node = ["26.13.1", "24.22.3"]
python = "3.15.2"
rust = { version = "1.100.0", profile = "minimal", components = "clippy,rustfmt" }
uv = "0.13.9"
TOML
RUN mkdir -p /opt/mise /opt/rust && chown matarunner:matarunner /opt/mise /opt/rust
USER matarunner
RUN mise install && mise reshim \
 && node --version && python --version && cargo --version && uv --version \
 && rm -rf /opt/mise/cache/* /opt/rust/rustup/downloads/* /opt/rust/rustup/tmp/*
USER root

# Install Playwright and its browser outside the mounted work and home directories.
# The pinned Node and Python packages use the same Chromium build.
# The Node CLI is playwright-node and the Python CLI is playwright.
# System Git defaults can be overridden by repository config or Git identity variables.
ARG PLAYWRIGHT_NODE_VERSION=1.65.1
ARG PLAYWRIGHT_PY_VERSION=1.65.2
ENV PLAYWRIGHT_BROWSERS_PATH=/opt/pw \
    NODE_PATH=/opt/playwright/lib/node_modules
RUN export MISE_CACHE_DIR=/tmp/mise \
 && export PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 \
 && npm install -g --omit=dev --cache /tmp/npm --prefix /opt/playwright playwright@$PLAYWRIGHT_NODE_VERSION \
 && ln -s /opt/playwright/bin/playwright /usr/local/bin/playwright-node \
 && playwright-node install-deps chromium \
 && uv pip install --system --break-system-packages --no-cache playwright==$PLAYWRIGHT_PY_VERSION \
 && ln -s "$(mise which python)" /usr/bin/python3 \
 && chmod -R a+rX /opt/playwright \
 && rm -rf /var/lib/apt/lists/* /tmp/mise /tmp/npm /root/.cache \
 && git config --system user.name "Matara Agent" \
 && git config --system user.email "agent@matara.invalid" \
 && git config --system safe.directory '*'

# Archive names, builds and cache directories come from Playwright 1.65.1.
# Update the archive pins when changing the Playwright browser builds.
RUN case "$TARGETARCH" in \
      amd64) chrome_platform=linux64 ffmpeg_archive=ffmpeg-linux.zip \
        chrome_sha=77a6442fd3c8acd3bef9e1067fc26f5ef464277d22f0e8cb58dc3e4077a3e458 \
        ffmpeg_sha=ee986434d158f74fb5d9c5ff1092026ceedb63f324fe90b5be89460926b7b679 ;; \
      arm64) chrome_platform=linux-arm64 ffmpeg_archive=ffmpeg-linux-arm64.zip \
        chrome_sha=e1262e9f4f244c441dcb54aa0e9abe4cf7b266ab02dc666fd975bd55aba9b3dc \
        ffmpeg_sha=457360e803a7d8d5f8f7f5ecf562b2d338f6b4f7f86339d0c31938a451e8878b ;; \
      *) echo "no Playwright build for $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && download_dir=$(mktemp -d) \
 && cd "$download_dir" \
 && curl -fsSLo chromium.zip "https://cdn.playwright.dev/builds/cft/159.0.8154.6/$chrome_platform/chrome-headless-shell-$chrome_platform.zip" \
 && curl -fsSLo ffmpeg.zip "https://cdn.playwright.dev/dbazure/download/playwright/builds/ffmpeg/1013/$ffmpeg_archive" \
 && printf '%s  %s\n' "$chrome_sha" chromium.zip "$ffmpeg_sha" ffmpeg.zip | sha256sum -c - \
 && mkdir -p "$PLAYWRIGHT_BROWSERS_PATH" \
 && unzip -q chromium.zip -d "$PLAYWRIGHT_BROWSERS_PATH/chromium_headless_shell-1255" \
 && unzip -q ffmpeg.zip -d "$PLAYWRIGHT_BROWSERS_PATH/ffmpeg-1013" \
 && touch "$PLAYWRIGHT_BROWSERS_PATH/chromium_headless_shell-1255/INSTALLATION_COMPLETE" \
          "$PLAYWRIGHT_BROWSERS_PATH/ffmpeg-1013/INSTALLATION_COMPLETE" \
 && chmod -R a+rX "$PLAYWRIGHT_BROWSERS_PATH" \
 && rm -rf "$download_dir"

# Register the verified cache with Playwright and prevent a download on a cache miss.
RUN --network=none MISE_CACHE_DIR=/tmp/mise playwright-node install --only-shell chromium \
 && rm -rf /tmp/mise

ENV MATARUNNER_WORKDIR=/work
WORKDIR /work

# Build a relocatable payload separately from the Station tools.
FROM harness AS payload
RUN apt-get update && apt-get install -y --no-install-recommends patchelf libatomic1
COPY <<'JSON' /opt/matara/v1/harness/lib/package.json
{
  "private": true,
  "dependencies": {
    "@agentclientprotocol/claude-agent-acp": "0.109.1",
    "@agentclientprotocol/codex-acp": "2.9.0"
  },
  "overrides": { "@openai/codex": "0.171.0" }
}
JSON
# Codex re-prepends the upstream codex-path directory inside exec_command. Keep its
# contents for the native process without letting that directory shadow Station tools.
RUN export MISE_CACHE_DIR=/tmp/mise \
 && payload=/opt/matara/v1 \
 && install -D -m 755 "$(mise which node)" "$payload/runtime/node" \
 && install -D -m 644 "$(gcc -print-file-name=libatomic.so.1)" "$payload/runtime/lib/libatomic.so.1" \
 && patchelf --set-rpath '$ORIGIN/lib' "$payload/runtime/node" \
 && npm install --omit=dev --include=optional --cache /tmp/npm --prefix "$payload/harness/lib" \
 && set -- "$payload"/harness/lib/node_modules/@openai/codex-linux-*/vendor/*/codex-path \
 && test "$#" -eq 1 \
 && codex_vendor=${1%/codex-path} \
 && mv "$1" "$codex_vendor/codex-resources/" \
 && ln -sr "$codex_vendor/codex-resources/codex-path" "$payload/harness/codex-path" \
 && manifest="$codex_vendor/codex-package.json" \
 && jq '.pathDir = "codex-resources/codex-path"' "$manifest" > "$manifest.tmp" \
 && mv "$manifest.tmp" "$manifest" \
 && mkdir -p "$payload/harness/bin" \
 && for bin in claude-agent-acp codex-acp; do \
      ln -s "../lib/node_modules/.bin/$bin" "$payload/harness/bin/$bin" || exit; \
    done

FROM harness AS image
COPY --from=payload /opt/matara/v1 /opt/matara/v1
COPY --chmod=755 docker/adapter /opt/matara/v1/bin/claude-agent-acp
COPY --chmod=755 docker/adapter /opt/matara/v1/bin/codex-acp
COPY --from=build /matarunner /opt/matara/v1/bin/matarunner
ENV MATARUNNER_CLAUDE_CODE_COMMAND=/opt/matara/v1/bin/claude-agent-acp \
    MATARUNNER_CODEX_COMMAND=/opt/matara/v1/bin/codex-acp
USER 1000:1000
ENTRYPOINT ["/opt/matara/v1/bin/matarunner"]
