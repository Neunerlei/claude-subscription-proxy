# claude-subscription-proxy v2: a Rust server that speaks the Anthropic
# Messages API and answers through the official `claude` CLI baked into this
# image from Anthropic's signed apt repository (stable channel, version-
# pinned below). One binary: server mode runs the HTTP proxy, and the
# `relay` subcommand is the MCP shim the CLI starts as its only MCP server.
#
# Two stages:
#   builder  rust:1.97-slim-trixie  - cargo build --release --locked
#   runtime  neunerlei/nginx:1.31   - nginx stays in front, and the proxy
#              binary runs INSIDE the same container under supervisor. The
#              base image runs in its proxy mode: PROXY_APP_COMMAND below
#              makes supervisor start the binary as the program `proxy-app`
#              (as www-data), and nginx proxies every request to it on
#              127.0.0.1:3456. nginx is the front door: it carries the body
#              limit and the long proxy timeouts, and the snippet in
#              container/custom/nginx/proxy/ keeps it from buffering the
#              proxy's SSE responses.
#
# The builder must be Debian 13 (trixie) because the runtime base image is
# (Debian 13, glibc 2.41, read from neunerlei/nginx:1.31 on 2026-12-18).
# The binary links against the C library of the builder; a binary built
# against a newer glibc would not start in the runtime image.
#
# rust-toolchain.toml stays OUT of the builder on purpose: in the image,
# rustup reads the file and looks for a toolchain named exactly "1.97",
# while the builder image ships 1.97.1 - rustup would then download a
# second toolchain. The image's own default toolchain (1.97.x) already
# matches the channel pin of the file.
FROM rust:1.97-slim-trixie AS builder
WORKDIR /build

# Dependency layer first: only the manifests, with a stub src. A later
# change of the sources then recompiles the crate alone, not every
# dependency.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
    && cargo build --release --locked && rm -rf src
# The real sources. Touch the two entry files so cargo reuses the cached
# dependency artifacts of the layer above.
COPY src ./src
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

FROM neunerlei/nginx:1.31

# Claude Code CLI from Anthropic's signed apt repository (stable channel).
# This is the CLI, not the desktop app from
# https://code.claude.com/docs/en/desktop-linux.md: a container has no
# display/GNOME keyring, and what this proxy needs is exactly the `claude`
# binary it spawns. The version is pinned: the build stops when the
# repository does not hold it. Key fingerprint check per
# https://code.claude.com/docs/en/setup.md (Install with Linux package
# managers). A new CLI version needs a new run of the checks against the
# upstream, because it can change the events, the permission gate or the
# timers of the CLI.
ARG CLAUDE_CODE_VERSION=2.1.345-1

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl gnupg \
    && install -d -m 0755 /etc/apt/keyrings \
    && curl -fsSL https://downloads.claude.ai/keys/claude-code.asc \
        -o /etc/apt/keyrings/claude-code.asc \
    && gpg --show-keys /etc/apt/keyrings/claude-code.asc | tr -d ' ' \
        | grep -q "31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE" \
    && echo "deb [signed-by=/etc/apt/keyrings/claude-code.asc] https://downloads.claude.ai/claude-code/apt/stable stable main" \
        > /etc/apt/sources.list.d/claude-code.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends claude-code=${CLAUDE_CODE_VERSION} \
    && rm -rf /var/lib/apt/lists/*

# The proxy binary from the builder stage.
COPY --from=builder --chmod=0755 /build/target/release/claude-subscription-proxy \
     /usr/local/bin/claude-subscription-proxy

# The image's own custom directory. One file rides along today: the nginx
# snippet container/custom/nginx/proxy/app.streaming.conf (streaming for
# the `app` backend, see the file for why). It is copied with www-data
# ownership and read-only bits because the entrypoint only ever reads the
# custom dir - nothing in it is written at run time.
COPY --chown=www-data:www-data --chmod=u=rwX,go=rX container/custom /container/custom

# In-container defaults, so that `docker run <image>` works alone.
#
# The proxy listens on the loopback only: nginx reaches it there, and no
# other container can talk to the proxy directly, bypassing nginx (the
# container's port 80 is its only entrance).
ENV PROXY_HOST=127.0.0.1
# All state of the proxy lives under /claude-config (the state volume in
# compose). USER_OWNED_DIRECTORIES makes the entrypoint create the volume
# mount point and hand it to www-data (uid 33) at every boot - the job the
# old entrypoint hook did, now a base-image feature.
ENV CLAUDE_CONFIG_DIR=/claude-config \
    PROXY_STATE_DIR=/claude-config/proxy-state \
    USER_OWNED_DIRECTORIES=/claude-config
# Proxy mode of the base image: supervisor runs this command inside the
# container as the program `proxy-app` (as www-data), and nginx proxies to
# it at 127.0.0.1:3456.
ENV PROXY_APP_COMMAND=/usr/local/bin/claude-subscription-proxy \
    PROXY_APP_PORT=3456
# nginx limits matched to the proxy: the proxy's own body limit is 32 MiB
# (PROXY_MAX_REQUEST_BODY), so nginx rejects bigger bodies before the proxy
# ever sees them. A model turn can run up to PROXY_SUBPROCESS_TIMEOUT
# (1800 s by default); both proxy timeouts sit above it, so nginx never
# cuts a turn that the proxy itself would still allow.
ENV MAX_UPLOAD_SIZE=32M \
    NGINX_PROXY_READ_TIMEOUT=1900s \
    NGINX_PROXY_SEND_TIMEOUT=1900s

EXPOSE 80

# Smoke tests at build time.
# 1. The binary starts in the runtime image: `relay` without a socket path
#    is a usage error. Both halves are checked: the exit code 2, and the
#    usage line on stderr ALONE - captured into a file, because a merged
#    `2>&1` could not tell the usage error from anything else the binary
#    might print on stdout.
RUN gosu www-data claude-subscription-proxy relay 2>/tmp/relay-usage.txt; \
    code=$?; \
    test "$code" -eq 2 \
    && grep -qF "usage: claude-subscription-proxy relay <socket-path>" /tmp/relay-usage.txt
# 2. The CLI runs as the runtime user, and its version matches the pin.
#    The apt version carries a Debian revision suffix (-1), so compare the
#    three number groups of the version.
RUN set -eu; \
    v_out="$(CLAUDE_CONFIG_DIR=/tmp/claude-smoke HOME=/tmp/claude-smoke \
        gosu www-data claude --version | head -n 1)"; \
    echo "$v_out"; \
    v_pkg="$(printf '%s\n' "$CLAUDE_CODE_VERSION" | grep -oE '^[0-9]+\.[0-9]+\.[0-9]+')"; \
    v_cli="$(printf '%s\n' "$v_out" | grep -oE '^[0-9]+\.[0-9]+\.[0-9]+')"; \
    test -n "$v_cli" && test "$v_cli" = "$v_pkg"
