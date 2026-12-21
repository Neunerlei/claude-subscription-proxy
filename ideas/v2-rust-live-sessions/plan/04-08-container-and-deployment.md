# 4.8. Container and deployment

## Contract

v2 is its own package. The code repository `Neunerlei/claude-subscription-proxy`
holds the crate, `probes/`, `ideas/`, the Dockerfile and the
pipeline. The `ops` repository keeps only the compose file with `_dokploy.env`,
in `piglet/ai/claude-subscription-proxy/` (D35).

- The container keeps the compose service name and the state volume. The
  gateway reaches the service on port 80 now: its two claude deployments use
  `api_base: http://claude-subscription-proxy:80` (D35). The proxy itself
  listens on `127.0.0.1:3456` inside its container, behind nginx.
- The image runs nginx of `neunerlei/nginx:1.31` in proxy mode: nginx serves
  port 80, and Supervisor runs the proxy binary in the same container.
- Dokploy deploys the service directory of `ops` on each push to `main` that
  touches it. A push to the code repository deploys nothing by itself: the
  pipeline makes a release after a merged pull request and builds the image
  (D36). Nothing calls Dokploy from the code repository.
- The rollout is two pushes: the code repository first, then `ops`. The image
  must exist before the compose file that pulls it is deployed. Nothing is
  committed during the build. The author commits and pushes.
- The rollback pins the previous image tag, or redeploys the Python proxy
  from `history/` in the directory of the code repository (ignored by Git: it stays on the machine of the author and is not published).

Source: Part 8 of `IDEA.md`, Decisions questions 3a, 10 and 12, D35,
`REPO-STRUCTURE.md` and `ENV-SECRETS.md` of `ops`.

## The image

### Stages

| Stage | Base image | Content |
|---|---|---|
| Builder | `rust:1.97-slim-trixie` | `cargo build --release --locked` |
| Runtime | `neunerlei/nginx:1.31` | The CLI, the proxy binary, the nginx snippet of the service |

### Rules for the Dockerfile

1. Copy `Cargo.toml` and `Cargo.lock` first. Create an empty `src/lib.rs` and
   a `src/main.rs` with `fn main() {}`. Run `cargo build --release --locked`.
   Remove `src`. Then copy `src` and build again. Reason: Docker keeps the
   dependency layer. A change of the source then compiles the crate only.
   Copy only these three into the builder: `Cargo.toml`, `Cargo.lock` and
   `src`.
2. Do not copy `rust-toolchain.toml` into the image (D25). Reason: in the
   image, rustup reads the file and looks for a toolchain with the name
   `1.97`. The image has `1.97.1`, and rustup then downloads a second
   toolchain.
3. The builder must have the Debian version of the runtime base image. Both
   bases are Debian 13 (trixie): `rust:1.97-slim-trixie` and
   `neunerlei/nginx:1.31`. Reason: the binary links against the C library of
   the builder. A binary for a newer library does not start in the runtime
   image.
4. Install the CLI from the signed apt repository of Anthropic, stable
   channel. Check the fingerprint of the signing key:
   `31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE`.
5. Pin the version of the CLI: `ARG CLAUDE_CODE_VERSION=<version>` and
   `apt-get install claude-code=${CLAUDE_CODE_VERSION}`. The build stops when
   the repository does not hold the version.
6. Keep `curl` in the image. The healthcheck uses it.
7. Copy the binary to `/usr/local/bin/claude-subscription-proxy`.
8. Copy the nginx snippet of the service from `container/custom/nginx/proxy/`
   into the image at the same path below `/container/custom/nginx/proxy/`.
   The snippet makes nginx forward port 80 to `127.0.0.1:3456`.
9. Set the defaults of the image: `PROXY_APP_COMMAND=/usr/local/bin/claude-subscription-proxy`,
   `PROXY_HOST=127.0.0.1`, `CLAUDE_CONFIG_DIR=/claude-config`,
   `PROXY_STATE_DIR=/claude-config/proxy-state`, `MAX_UPLOAD_SIZE=32M`,
   `NGINX_PROXY_READ_TIMEOUT=1900s` and `NGINX_PROXY_SEND_TIMEOUT=1900s`.
10. Set `USER_OWNED_DIRECTORIES=/claude-config`. The entrypoint of the base
    image then creates the directory of the state volume and gives it to the
    runtime user. The entrypoint hook `10-prepare-claude-config.sh` of the
    first draft is gone.
11. Run two smoke tests at build time. First `gosu www-data
    claude-subscription-proxy relay` without a socket path: the command must
    exit with code 2 and must print the line
    `usage: claude-subscription-proxy relay <socket-path>` on stderr. Check
    both. Reason: the exit code alone also passes for a broken dispatch of the
    arguments. This shows that the binary starts in the runtime image. Then
    `gosu www-data claude --version`: the output must start with the three
    number groups of the pinned version. The apt version can have a suffix.
12. `.dockerignore` holds `target`, `.git`, `ideas` and `probes`.

The load-bearing lines:

```dockerfile
FROM rust:1.97-slim-trixie AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
    && cargo build --release --locked && rm -rf src
COPY src ./src
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

FROM neunerlei/nginx:1.31
ARG CLAUDE_CODE_VERSION=<version>
# ... the apt repository with the fingerprint check, as today ...
RUN apt-get install -y --no-install-recommends claude-code=${CLAUDE_CODE_VERSION}
COPY --from=builder /build/target/release/claude-subscription-proxy \
    /usr/local/bin/claude-subscription-proxy
COPY container/custom/nginx/proxy/ /container/custom/nginx/proxy/
ENV PROXY_APP_COMMAND=/usr/local/bin/claude-subscription-proxy \
    PROXY_HOST=127.0.0.1 \
    CLAUDE_CONFIG_DIR=/claude-config \
    PROXY_STATE_DIR=/claude-config/proxy-state \
    USER_OWNED_DIRECTORIES=/claude-config \
    MAX_UPLOAD_SIZE=32M \
    NGINX_PROXY_READ_TIMEOUT=1900s \
    NGINX_PROXY_SEND_TIMEOUT=1900s
```

### The pinned version of the CLI

| Rule | Detail |
|---|---|
| Value | The newest version of the stable channel at the day of the build. Read it with `apt-cache policy claude-code` in the runtime base image, after the repository is in place. Read on 2026-12-17: `2.1.345-1` (the apt name; `claude --version` gives `2.1.345 (Claude Code)`). |
| Record | The Dockerfile of the code repository names the version in `ARG CLAUDE_CODE_VERSION`. |
| New version | Change the value and run the checks after the deploy again. Reason: a new version can change the events, the permission gate or the timers of the CLI. |
| Known version | The production container runs 2.1.326 or later. The dev machine runs 2.1.278. |

### Why this base image

The image family of the author runs nginx in front of the application. In
proxy mode, the entrypoint starts nginx on port 80, and Supervisor starts the
command of `PROXY_APP_COMMAND` in the same container. The keyword works for
Rust and for other binaries. The image reconfigures through variables: the
timeouts, the upload limit and the owned directory are variables, not files.
The change of 2026-12-18 follows the decision of the author: "it is now much
more than 3 python files". A Python base image does not fit a Rust service.

## The compose file

The file is `piglet/ai/claude-subscription-proxy/docker-compose.yml` in `ops`.
It pulls the image from the registry. It has no `build` key and no bind
mount.

| Key | Value | Why |
|---|---|---|
| `image` | `ghcr.io/neunerlei/claude-subscription-proxy:latest` | The pipeline pushes the image to the public registry (D35). |
| `pull_policy` | `always` | Each deploy pulls `latest` again. |
| `restart` | `unless-stopped` | As today. |
| `environment.PROXY_LOG_LEVEL` | `${PROXY_LOG_LEVEL:-INFO}` | The one entry of the Environment tab contract. |
| `environment.PROXY_APP_STOP_WAIT_SECS` | `"75"` | Supervisor waits up to 75 seconds for the proxy. |
| `environment.CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` | `"1"` | No telemetry and no auto-update of the CLI. |
| `volumes` | `claude_proxy_config:/claude-config` | The state volume. |
| `mem_limit` | `4g` | The memory limit of the container. See [04-05-capacity.md](04-05-capacity.md). |
| `stop_grace_period` | `90s` | Above the wait of Supervisor. |
| `healthcheck` | `curl -fsS http://localhost/health`; interval 30 s, timeout 10 s, retries 3, start period 20 s | Port 80, through nginx. The container has no host port. |
| `networks` | `ai-net`, `default` | As today. `ai-net` is external. |
| `volumes.claude_proxy_config.name` | `litellm_claude_proxy_config` | As today. |

- The image sets `PROXY_HOST`, `PROXY_APP_COMMAND`, `CLAUDE_CONFIG_DIR`,
  `PROXY_STATE_DIR` and `USER_OWNED_DIRECTORIES` itself. The compose file
  sets no one of them.
- `_dokploy.env` holds one entry: `PROXY_LOG_LEVEL=`. The Environment tab of
  Dokploy copies this contract. The value is empty, or `debug` for the checks
  (D21).
- The rules of `ENV-SECRETS.md` apply: no generated `.env` in `env_file:`, no
  secret value in a file that Git tracks.
- Validate the compose file from the service directory with the command of
  `ENV-SECRETS.md`:

```bash
sed 's/\${{vault\.[^}]*}}//g' _dokploy.env | docker compose --env-file /dev/stdin config
```

  `mem_limit` must be in the output.
- Verify the limit on the deployed container:
  `docker inspect --format '{{.HostConfig.Memory}}'` gives `4294967296`.

### Shutdown

On SIGTERM the proxy stops the listener, closes every live session, and waits
up to 60 seconds for the flat requests in progress. Then the proxy exits.
Supervisor sends SIGKILL after the wait of 75 seconds.

| Request in progress at SIGTERM | Outcome |
|---|---|
| Flat request | The proxy lets the request finish, up to 60 seconds. |
| Live request | The proxy closes the session. The request receives 503 `api_error` with `retry-after: 5`. The gateway sends the request again to the new container. |

## The gateway configuration

Two changes in `piglet/ai/litellm/config.yaml` in `ops`: the key
`model_group_settings` with the two claude model groups, and the two
`api_base` lines of the two claude deployments. The lines become
`http://claude-subscription-proxy:80` (D35). See
[04-06-conversation-id.md](04-06-conversation-id.md). The gateway reads the
file at start. The push of `ops` deploys the gateway again.

## Dokploy

Dokploy deploys the service directory of `ops`. The registration follows
`REPO-STRUCTURE.md` of `ops`:

| Fact | Detail |
|---|---|
| Source | Repository `Neunerlei/ops`, branch `main`. |
| Compose path | `./piglet/ai/claude-subscription-proxy/docker-compose.yml`. |
| Watch Paths | `piglet/ai/claude-subscription-proxy/**`. A push that touches the path redeploys the service. |
| Command override | None. The compose file bind-mounts nothing. |
| What a deploy does | A fresh clone of `HEAD` of `main`. Then `docker compose -p <app> --env-file <service>/.env -f <path> up -d --remove-orphans`. `pull_policy: always` pulls the image again. The container is replaced when the image changed. |
| Environment tab | Dokploy writes a `.env` next to the compose file from the Environment tab. The contract is `_dokploy.env`: one entry, `PROXY_LOG_LEVEL=`. |

- The pipeline of the code repository calls no webhook (D36). A new image in
  the registry does not redeploy the service.
- Three ways to deploy a new image: a redeploy in the Dokploy UI; the
  deployment webhook, called by hand; or a push to `ops` that touches the
  service directory, for example with a pinned `v<version>` in the compose
  file.
- Check the Watch Paths pattern in the UI before the push. Not verified: how
  the pattern matches a sibling directory with a longer name.

## The pipeline

The file is `.github/workflows/release.yml` (D36). The shape follows the
`release.yml` of `keycloak-infrastructure/themes`, with
`TriPSs/conventional-changelog-action`.

| Fact | Detail |
|---|---|
| Trigger | Pull requests to `main`, and nothing else: not a push, not a tag, not a run by hand. |
| `test` | The five gates. An open pull request: on its merge ref. A merged one: on `main`. |
| `release` | After a merge only. The action (preset `conventionalcommits`) bumps `version` in `Cargo.toml`. The hook `.github/scripts/sync-cargo-lock.js` copies the version into `Cargo.lock`. The job builds and pushes the image, then pushes the release commit and its tag to `main`, then opens the GitHub release with the changelog. |
| `remove-old-images` | Keeps the five newest images in the registry. |
| Version rule | `feat` is a minor version. `fix` and `perf` are a patch. `!` or a `BREAKING CHANGE:` footer is a major version. A merge without such a commit makes no release. |
| Release commit | `chore(release): v<version> [skip ci]`, on `main`, with the annotated tag `v<version>`. |
| Image tags | `v<version>`, `latest`, `sha-<short sha>` of the release commit. |
| Secrets | None. The `GITHUB_TOKEN` of the run does each write. |
| Deployment | None. Dokploy deploys the compose file of `ops`. |
| Order | The image is pushed before the release commit. A failed image build leaves nothing on `main`, and "Re-run failed jobs" starts from a clean state. |

## Work location: the move

The build had two moves. Nothing was committed during the build.

The first move (2026-12-16, in `ops`): the Python proxy went to
`claude-subscription-proxy-python/`, and the build happened in a new
directory `piglet/ai/claude-subscription-proxy/`.

| Step | Action |
|---|---|
| 1 | Record `git status --short`. The Python proxy is in git at commit `0588904`. `ideas/` and the PoC directory are not in git. |
| 2 | Make a copy of `ideas/` below `/tmp/opencode/`. The directory is not in git. |
| 3 | Rename: `mv piglet/ai/claude-subscription-proxy piglet/ai/claude-subscription-proxy-python`. |
| 4 | Create: `mkdir piglet/ai/claude-subscription-proxy`. |
| 5 | Move the idea into the new directory: `mv piglet/ai/claude-subscription-proxy-python/ideas piglet/ai/claude-subscription-proxy/ideas`. |
| 6 | Verify that `piglet/ai/claude-subscription-proxy/ideas/v2-rust-live-sessions/plan/README.md` exists. |
| 7 | Build v2 in the new directory. |
| 8 | Superseded (D35): the old directories went to `history/` in the directory of the code repository (ignored by Git: it stays on the machine of the author and is not published), not to deletion. |

Rules from step 3 to the push:

- Do not commit.
- Add files by path for a commit of other work. Never use `git add -A`.
  Reason: `git add -A` would put a half-built v2 on `main`.

The second move happened on 2026-12-18 (D35). Everything left `ops`: the
crate, the Dockerfile, `probes/`, `ideas/`, and the old directories went into
the repository `Neunerlei/claude-subscription-proxy`. The old directories
`claude-subscription-proxy-python/` and `claude-subscription-proxy-rust/`
are in `history/` there. The author ignores `history/` in Git (`history/.gitignore` holds `*`): the old code stays on the machine of the author, and the public repository does not publish it. `ops` kept only the compose file with `_dokploy.env`
in `piglet/ai/claude-subscription-proxy/`.

## Rollout: two pushes

The author does these steps. The agent prepares the state and the checklist.
The first push is the code repository, the second push is `ops`. The image
must exist before the compose file that pulls it is deployed.

| # | Check |
|---|---|
| 1 | The five gates pass, locally and in the pipeline job `test`: `cargo fmt --check`, `cargo clippy --locked --all-targets --features test-stubs -- -D warnings`, `cargo test --locked --features test-stubs`, `cargo test --locked --lib` (the build without the feature, the configuration of the image), `cargo build --release --locked`. |
| 2 | The image builds in the pipeline job `release` and is in the registry. A local container answers `/health` on port 80. No credential is necessary for this. |
| 3 | The compose file of `ops` validates with the command of `ENV-SECRETS.md` and shows `mem_limit`. |
| 4 | The gateway configuration is valid YAML. |
| 5 | The README of the code repository is complete. |
| 6 | `git status --short` is clean of other work, in each repository. |
| 7 | The Dokploy Watch Paths pattern is checked. |
| 7a | The Environment tab of Dokploy holds `PROXY_LOG_LEVEL` empty, or `debug` for the checks, and no `PROXY_SESSION_MODE` (D34: ignored, with one warning line per start). No other `PROXY_*` value that v2 rejects. |
| 7b | The control run of the acceptance test ran against the Python proxy in production, the same day as the live run (the task 4.0.1). Its log is exported. |
| 7c | For the checks after the deploy: `PROXY_LOG_LEVEL=debug` in the Environment tab. Five observations read debug lines (`system init`, `response end`, `match fail`, `session repeat`, `result event`). The default level hides them. Back to the default after the checks. |
| 7d | Q12: one look at a production `quota.json` confirms the field types. |
| 8 | The code repository has no secret (D36). The deployment of the new image is a step of its own after the release: a redeploy in the Dokploy UI, or the push of `ops`. |
| 9 | Commit each repository by path. Conventional commit messages, without markers of a model. The code repository first, then `ops`. |
| 10 | Push. The code repository first: the push creates `main`. The pipeline runs on pull requests only, so the first image comes from the first merged pull request after it (D36). Then `ops`: the push deploys the proxy and the gateway. |

After the pushes:

1. The pipeline of the first merged pull request ran the gates, made the
   first release and pushed the image to the registry (D36).
2. The push of `ops` deployed the proxy and the gateway.
3. `GET /health` of the proxy through port 80 shows `"mode":"live"`.
4. The checks after the deploy start. See [04-11-probes.md](04-11-probes.md).

The working tree of `ops` holds one old item: `AD piglet/ai/ai/_tmp/.gitignore`.
The author resolves it before the commit, or leaves it out.

## Rollback

| Kind | Steps |
|---|---|
| Back to the previous image of v2 | Pin the tag in the compose file of `ops`: `sha-<short sha>` or `v<version>` instead of `latest`. Commit by path. Push. Dokploy deploys the pinned image. |
| Back to the Python proxy | The Python proxy is in `history/` in the directory of the code repository (ignored by Git: it stays on the machine of the author and is not published). Build an image from there, push it, and pin its tag in the compose file of `ops`. |

- v2 has no mode switch (D34): "live mode off" is a pinned image or the
  Python proxy.
- The volume stays. The `quota.json` files are compatible. The Python proxy
  ignores the `run/` directory.
- A rollback of the gateway removes the key `model_group_settings` and
  restores the old `api_base` lines.

## Secrets

The code repository holds no secret (D36). The `GITHUB_TOKEN` of the run
pushes the release commit, the tag, the image and the GitHub release. The
secret `DOKPLOY_DEPLOYMENT_WEBHOOK` of the pipeline of D35 is not read anymore.

The subscription token is in no file of either repository. It lives in the
environment of the gateway and arrives with each request.
