FROM rust:1.100.0-alpine AS build
RUN apk add --no-cache musl-dev ca-certificates
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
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

# General tools every agent reached for, in system paths so the /work and runner-home volumes
# cannot hide them (nothing is installed under a home directory):
# - a headless Chromium (Playwright's chromium-headless-shell, with its system libraries) in
#   /opt/pw, found through PLAYWRIGHT_BROWSERS_PATH; Playwright for Node (NODE_PATH, CommonJS
#   `require`; `playwright-node` is its CLI, while `playwright` on PATH is the Python one (mise shim); ES modules import it from /opt/playwright/lib/node_modules) and for Python (the
#   default python's site-packages), at the versions that want the same browser build (1255): the
#   Node 1.65.1 and the Python 1.65.2 releases; check it when moving either;
# - /usr/bin/python3, the default python, for scripts and shebangs that name it;
# - a neutral git identity in /etc/gitconfig, which a Floor overrides with git config, GIT_AUTHOR_*
#   and GIT_COMMITTER_*, or a repository's own settings.
ARG PLAYWRIGHT_NODE_VERSION=1.65.1
ARG PLAYWRIGHT_PY_VERSION=1.65.2
ENV PLAYWRIGHT_BROWSERS_PATH=/opt/pw \
    NODE_PATH=/opt/playwright/lib/node_modules
RUN export MISE_CACHE_DIR=/tmp/mise \
 && npm install -g --omit=dev --cache /tmp/npm --prefix /opt/playwright playwright@$PLAYWRIGHT_NODE_VERSION \
 && ln -s /opt/playwright/bin/playwright /usr/local/bin/playwright-node \
 && playwright-node install --with-deps --only-shell chromium \
 && uv pip install --system --break-system-packages --no-cache playwright==$PLAYWRIGHT_PY_VERSION \
 && ln -s "$(mise which python)" /usr/bin/python3 \
 && chmod -R a+rX /opt/pw /opt/playwright \
 && rm -rf /var/lib/apt/lists/* /tmp/mise /tmp/npm /root/.cache \
 && git config --system user.name "Matara Agent" \
 && git config --system user.email "agent@matara.invalid" \
 && git config --system safe.directory '*'

ENV MATARUNNER_WORKDIR=/work
WORKDIR /work

# Both ACP adapters, each installed apart from the tools above and run on the default Node by its
# full path, so a project's Node version never decides what runs an adapter. The harness is not a
# property of the image: the runner starts the one the Work Item's profile names, from PATH.
# matarunner is copied in last, so a change to it leaves the adapters' layer as it is.
FROM harness AS image
RUN export MISE_CACHE_DIR=/tmp/mise && node=$(mise which node) \
 && npm install -g --omit=dev --cache /tmp/npm --prefix /opt/harness \
      @agentclientprotocol/claude-agent-acp@0.109.1 @agentclientprotocol/codex-acp@2.9.0 \
 && rm -rf /tmp/mise /tmp/npm \
 && for bin in claude-agent-acp codex-acp; do \
      printf '#!/bin/sh\nexec %s %s "$@"\n' "$node" "$(readlink -f /opt/harness/bin/$bin)" > /usr/local/bin/$bin \
      && chmod 755 /usr/local/bin/$bin; \
    done
COPY --from=build /matarunner /usr/local/bin/matarunner
USER 1000:1000
ENTRYPOINT ["/usr/local/bin/matarunner"]
