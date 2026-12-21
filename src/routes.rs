//! The HTTP handlers and the flow of a request: the five endpoints of the
//! contract, the order of the checks (authentication, body limit, JSON
//! body, `messages`), and the three response paths (passthrough, collected
//! JSON, collected synthetic SSE) with the empty-reply retry.
//!
//! The flow of `/v1/messages` is split in two halves. `prepare_request`
//! runs the checks and builds everything a CLI run needs — everything that
//! does not start a process. `serve_flat` runs the flat request of a
//! prepared request: the socket, the argv, the environment, the run, the
//! empty-reply retry, the response. The live path of 2.4.1 (`serve_live`)
//! selects a candidate session, continues it or starts a fresh one, and
//! falls back to `serve_flat` for every outcome that is not a response —
//! so the flat behavior exists exactly once.
//!
//! The token of the request never becomes a file, a log line, or a stored
//! field: `prepare_request` validates it and hands it to `serve_flat` or
//! the session start inside the prepared value, where the CLI environment
//! is the only reader.
//!
//! Rust concept: async handlers and extractors. A handler is an `async fn`;
//! instead of reading the raw request, it names the pieces it needs as
//! parameters, and axum fills them in: `State<Arc<AppState>>` pulls the
//! shared state out of the router (the one `Config`, the credential
//! registry and the session registry, built once at start and shared by
//! every concurrent request), `HeaderMap` carries the request headers, and
//! the last parameter of the signature is the request body itself, which
//! the handler reads with an explicit byte limit. Every failure on the way
//! is an `ApiError`, whose `IntoResponse` turns it into the error body of
//! the contract.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{
    Json,
    body::{Body, to_bytes},
};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::anthropic::{self, Message, MessagesRequest, ToolDefinition};
use crate::auth;
use crate::cli::{self, CliSpawnConfig};
use crate::config::{Config, SessionMode};
use crate::credentials::{Credential, CredentialRegistry, Quota};
use crate::error::ApiError;
use crate::matching;
use crate::relay::{self, RelayTools};
use crate::session::{
    self, FallbackReason, SessionHandle, SessionRegistry, StartError, TurnOutcome,
};
use crate::transcript;

/// The state shared by all handlers of one server: the configuration built
/// once at start, the credential registry, which shares one entry (one
/// quota record, one state subtree) between the concurrent requests of one
/// credential, and the live-session registry, which holds one CLI process
/// per conversation behind an `Arc`, so a request can hold a session open
/// while the response travels.
pub struct AppState {
    /// The service configuration (`Config::from_env`).
    pub config: Config,
    /// The per-token credential registry.
    pub credentials: CredentialRegistry,
    /// The live sessions (2.1.1). The shutdown closes every session in it
    /// (`close_all`); `/health` reads its counts.
    pub sessions: Arc<SessionRegistry>,
}

/// The router of the contract: the five endpoints and the shared state.
/// The boot task of 2.1.1 runs here, once per server start: a previous run
/// that ended through the watchdog can have left `*.sock` files behind,
/// and a stale file would keep a fresh bind from the same path.
///
/// * `state` - the state every handler reads.
pub fn router(state: Arc<AppState>) -> Router {
    match session::cleanup_stale_sockets(&state.config) {
        Ok(count) => tracing::debug!("removed {count} stale socket files at boot"),
        Err(error) => tracing::warn!("the stale sockets could not be removed: {error}"),
    }
    Router::new()
        .route("/v1/messages", post(handle_messages))
        .route("/v1/models", get(handle_models))
        .route("/v1/models/{model_id}", get(handle_model_one))
        .route("/health", get(handle_health))
        .route("/quota", get(handle_quota))
        .with_state(state)
}

/// The value of one header, as a string, when it is present and UTF-8.
///
/// * `headers` - the request headers.
/// * `name` - the header name (the lookup ignores case).
fn header_value<'a>(headers: &'a HeaderMap, name: &'a str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// True when the error of a body read is the length limit of the read cap
/// — the body is above the limit. The limit error's type lives in a crate
/// the manifest does not depend on, so the chain is walked by its
/// message: `length limit exceeded` is the documented message of that
/// error, and `Cargo.lock` pins the version that writes it.
///
/// * `error` - the error of a body read.
fn is_body_over_limit(error: &axum::Error) -> bool {
    let mut current: &(dyn std::error::Error + 'static) = error;
    loop {
        if current.to_string() == "length limit exceeded" {
            return true;
        }
        match current.source() {
            Some(source) => current = source,
            None => return false,
        }
    }
}

/// `POST /v1/messages`: the one request of the Anthropic Messages API.
/// The checks of the contract run in `prepare_request`. A request that
/// cannot go live (`PROXY_SESSION_MODE=flat`, or no `tools`) runs flat;
/// the others take the live flow of 2.4.1 in `serve_live`.
async fn handle_messages(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let (credential, prepared) = prepare_request(&state, &headers, body).await?;
    // The path table of 04-03-live-sessions.md: a title or summary request
    // of a client carries no tools and is one-shot, so it holds no session
    // open for the idle time.
    let live = state.config.session_mode == SessionMode::Live && prepared.has_tools();
    if !live {
        return serve_flat(&state, credential, prepared, true).await;
    }
    // The session header of the request, when it carries an accepted one.
    // The value only narrows the candidate set and never reaches a log
    // line.
    let hint = matching::session_hint(&headers);
    serve_live(&state, credential, prepared, hint).await
}

/// A prepared request: everything the checks decided, ready for a CLI run.
/// Nothing here starts a process — the flat run happens in `serve_flat`,
/// and the live session of 2.4.1 consumes the same value.
struct PreparedRequest {
    /// The model of the request, or the default model.
    model: String,
    /// The normalized system prompt, before the tool instruction block:
    /// the flat path composes the FLAT block, the live path the LIVE one
    /// (decision D8), from this one text.
    system: String,
    /// The first user turn as one JSON line (`transcript::first_user_line`).
    stdin_line: String,
    /// Whether the caller asked for an SSE response.
    stream: bool,
    /// The tool definitions of the request, in request order.
    tools: Vec<ToolDefinition>,
    /// The messages of the request: the hashes feed the candidate
    /// selection, the tail after a candidate's transcript is the
    /// continuation.
    messages: Vec<Message>,
    /// The validated subscription token of the request. The CLI
    /// environment is its only reader; it never reaches a log line, a
    /// file, or a stored field.
    token: String,
}

impl PreparedRequest {
    /// Whether the request carries tools.
    fn has_tools(&self) -> bool {
        !self.tools.is_empty()
    }
}

/// The checks of `/v1/messages`, in the order of the contract:
/// authentication, then the credential (its directories are created here,
/// before the body checks — the order of today, kept per
/// 04-02-behavior-parity.md), then the body limit, then the JSON body,
/// then `messages`. Ends with the composed system prompt and the stdin
/// line, and with the request line of the log.
///
/// * `state` - the shared state.
/// * `headers` - the request headers, for the credential.
/// * `body` - the request body, read with the limit of the configuration.
async fn prepare_request(
    state: &AppState,
    headers: &HeaderMap,
    body: Body,
) -> Result<(Arc<Credential>, PreparedRequest), ApiError> {
    // 1. Authentication. The token rides in the Bearer header or, without
    // one, in x-api-key; a failure answers the 401 of the contract.
    let token = auth::authenticate(
        header_value(headers, header::AUTHORIZATION.as_str()),
        header_value(headers, "x-api-key"),
    )?;

    // The credential of the request: created after the authentication,
    // before the body checks, as the contract keeps today's order. Its
    // state subtree (home/, run/, quota.json) exists from here on.
    let credential = state
        .credentials
        .get_or_create(&state.config, token)
        .map_err(|error| ApiError::Upstream(format!("credential state: {error}")))?;

    // 2. The body limit. The read is capped one byte above the limit: a
    // body that fills that cap, or trips the length limit of the read, is
    // above the limit and answers the 413 of the contract. Every other
    // read error (the caller went away mid-body, a broken connection) is
    // not a size problem and answers the 400 of the contract.
    let bytes = match to_bytes(body, state.config.max_request_body.saturating_add(1)).await {
        Ok(bytes) if bytes.len() > state.config.max_request_body => {
            return Err(ApiError::RequestTooLarge(state.config.max_request_body));
        }
        Ok(bytes) => bytes,
        Err(error) => {
            if is_body_over_limit(&error) {
                return Err(ApiError::RequestTooLarge(state.config.max_request_body));
            }
            return Err(ApiError::InvalidJson);
        }
    };

    // 3. The JSON body.
    let request: MessagesRequest =
        serde_json::from_slice(&bytes).map_err(|_| ApiError::InvalidJson)?;

    // 4. `messages` is not empty.
    if request.messages.is_empty() {
        return Err(ApiError::MessagesRequired);
    }

    // The model of the request, or the default. The request line below is
    // the one fact line the acceptance report reads; `sys` is the byte
    // length of the composed system prompt, so the composition runs first.
    // The composition for the line uses the block of the path the request
    // will take: the LIVE block of a live request, the FLAT block
    // otherwise (D8). The prepared value carries the plain text; the
    // handler composes with its own block.
    let model = request.model_or(&state.config.default_model).to_string();
    let has_tools = !request.tools.is_empty();
    let system = anthropic::normalize_system(request.system.as_ref());
    let system_for_line = if has_tools {
        let block = match state.config.session_mode {
            SessionMode::Live => anthropic::LIVE_TOOL_INSTRUCTIONS,
            SessionMode::Flat => anthropic::FLAT_TOOL_INSTRUCTIONS,
        };
        anthropic::compose_system(&system, block)
    } else {
        system.clone()
    };
    let stdin_line = transcript::first_user_line(&request.messages, has_tools)
        // `first_user_line` returns the line with its newline; both
        // writers of the CLI stdin — the flat runner and the write task
        // of the session loop — append one themselves (`write_line`). The
        // trailing newline of the rendering would make the CLI read an
        // empty second line on every request, so it ends here.
        .trim_end_matches('\n')
        .to_string();
    tracing::info!(
        "-> {} cred={} stream={} msgs={} sys={} tools={} relay={}",
        model,
        credential.key,
        request.stream,
        request.messages.len(),
        system_for_line.len(),
        request.tools.len(),
        has_tools
    );

    Ok((
        credential,
        PreparedRequest {
            model,
            system,
            stdin_line,
            stream: request.stream,
            tools: request.tools,
            messages: request.messages,
            token: token.to_string(),
        },
    ))
}

/// The flat run of a prepared request: the socket of the run, the argv,
/// the environment, the run (with the empty-reply retry for the collected
/// paths), and the response. The fallback of the live mode calls this
/// function, so the flat behavior exists exactly once.
///
/// * `state` - the shared state.
/// * `credential` - the credential of the request.
/// * `prepared` - the prepared request (`prepare_request`).
/// * `retry` - whether an empty reply runs the CLI once more. The flat run
///   after a second empty reply in live mode has no retry of its own
///   (D29); the request answers what the one run gives.
async fn serve_flat(
    state: &Arc<AppState>,
    credential: Arc<Credential>,
    prepared: PreparedRequest,
    retry: bool,
) -> Result<Response, ApiError> {
    // The timer of the turn lines: `dur=` covers the whole request, every
    // CLI run of it — the empty-reply retry runs the CLI twice, and the
    // acceptance report reads this field. The passthrough outcome carries
    // its own duration, because its body ends after this handler has
    // returned.
    let started = Instant::now();
    let has_tools = prepared.has_tools();
    // The system prompt of a flat run carries the FLAT tool instruction
    // block (D8); a request without tools gets no trailer.
    let system = if has_tools {
        anthropic::compose_system(&prepared.system, anthropic::FLAT_TOOL_INSTRUCTIONS)
    } else {
        prepared.system.clone()
    };

    let system_arg = cli::system_prompt_arg(&system)
        .map_err(|error| ApiError::Upstream(format!("the system prompt file failed: {error}")))?;
    let env = cli::build_env(
        std::env::vars_os(),
        &credential.paths.home.display().to_string(),
        &prepared.token,
    );

    // The relay view of the tools, once per request.
    let relay_tools = has_tools.then(|| Arc::new(RelayTools::new(&prepared.tools)));

    // With tools: the socket of the run, and the `--mcp-config` that
    // starts the shim against that socket. Without tools: an empty MCP
    // config, the CLI runs without any MCP server.
    let mut relay_guard = match &relay_tools {
        Some(_) => {
            // A fresh id per request; the guard of the socket removes the
            // file when the request ends — also when it is cancelled.
            let run_id = Uuid::new_v4().simple().to_string();
            let socket_directory = relay::socket_dir(&state.config.state_dir, &credential.key)
                // The refusal of the short directory is a 502 with the
                // error line of the contract.
                .map_err(ApiError::Upstream)?;
            let socket_path = socket_directory.join(format!("{run_id}.sock"));
            let bind = relay::SocketGuard::bind(socket_path);
            let guard = match bind {
                Ok(guard) => guard,
                Err(error) => {
                    // The plan row "The short directory": a failed bind
                    // answers 502 and writes one ERROR line.
                    tracing::error!("the relay socket could not bind: {error}");
                    return Err(ApiError::Upstream(format!(
                        "the relay socket could not bind: {error}"
                    )));
                }
            };
            Some(guard)
        }
        None => None,
    };
    let mcp_config = match &relay_guard {
        Some(guard) => {
            relay::mcp_config_json(&state.config.relay_bin, &guard.path().display().to_string())
        }
        None => r#"{"mcpServers":{}}"#.to_string(),
    };
    let argv = cli::build_argv(
        &state.config.claude_bin,
        &prepared.model,
        &system_arg,
        &mcp_config,
    );
    let spawn = CliSpawnConfig {
        argv,
        env,
        oom_score_adj: cli::CLI_OOM_SCORE_ADJ,
        timeout_secs: state.config.subprocess_timeout_secs,
    };

    if prepared.stream && !has_tools {
        // The passthrough path: the CLI events stream as they arrive, and
        // bytes may already be on the way when this handler returns.
        let result =
            cli::start_passthrough(&spawn, &prepared.stdin_line, Arc::clone(&credential)).await;
        match result {
            Ok(passthrough) => {
                let mut response = Response::new(passthrough.body);
                sse_headers(&mut response);
                // The turn line and the count of the served request ride
                // on the outcome: the handler returns while the body
                // still writes, so a detached task logs when the body is
                // done. A stream that fails after the first byte does
                // not count.
                spawn_outcome_logger(passthrough.outcome, Arc::clone(&credential));
                Ok(response)
            }
            Err(error) => {
                // Nothing is on the way yet: the failure is a real HTTP
                // status, and its turn line is written here.
                log_turn_fail(
                    "flat",
                    "-",
                    1,
                    error.status().as_u16(),
                    started.elapsed().as_secs_f64(),
                    &error.message(),
                );
                Err(error)
            }
        }
    } else {
        // The collected paths: the complete response, then JSON or the
        // synthetic SSE of it.
        let run_result = collect_response(
            &spawn,
            &prepared.stdin_line,
            has_tools,
            &credential,
            &mut relay_guard,
            relay_tools.as_ref(),
            retry,
        )
        .await;
        let mut run = match run_result {
            Ok(run) => run,
            Err(error) => {
                // The turn line of a failed run: 429 warns, 502 and 503
                // are errors (04-09-observability.md). The socket goes
                // with this return: the guard drops. The duration covers
                // the whole request — a retry belongs to it.
                log_turn_fail(
                    "flat",
                    "-",
                    1,
                    error.status().as_u16(),
                    started.elapsed().as_secs_f64(),
                    &error.message(),
                );
                return Err(error);
            }
        };
        // The run is over; the guard drops here and takes the accept task
        // and the socket file with it.
        drop(relay_guard);

        // The names of the relay calls map back to the original names of
        // the request; a request without tools needs no translation.
        if let Some(tools) = &relay_tools {
            relay::translate_relay_message(&mut run.message, tools.name_map());
        }
        tracing::debug!("response end sess=- signal={}", run.end_signal.as_str());
        let names = tool_names(&run.message);
        if !names.is_empty() {
            tracing::info!(
                "relay sess=- calls={} names={}",
                names.len(),
                names.join(",")
            );
        }
        count_served_request(&credential);
        // The duration covers the whole request, every CLI run of it: an
        // empty-reply retry runs the CLI twice, and the acceptance report
        // reads this field as the time the caller paid.
        let duration_secs = started.elapsed().as_secs_f64();
        log_turn_ok("flat", "-", 1, run.usage, duration_secs, has_tools);

        if prepared.stream {
            // `stream: true` with tools: the complete message as the
            // synthetic SSE of the contract. The id and the other fields
            // of the message stay as the engine built them.
            let events = anthropic::synthetic_sse(&run.message);
            let mut response = Response::new(Body::from(events.concat()));
            sse_headers(&mut response);
            Ok(response)
        } else {
            Ok(Json(run.message).into_response())
        }
    }
}

/// The live request of 2.4.1: select a candidate session, continue it with
/// the tail of the request, or start a fresh session; then map the outcome
/// of the turn to the response, the fallback, or the error. The request
/// carries tools and `PROXY_SESSION_MODE` is `live` — the caller checked.
///
/// * `state` - the shared state; the session registry comes out of it.
/// * `credential` - the credential of the request.
/// * `prepared` - the prepared request (`prepare_request`).
/// * `hint` - the session header value of the request, when it carried an
///   accepted one. The value never reaches a log line.
async fn serve_live(
    state: &Arc<AppState>,
    credential: Arc<Credential>,
    prepared: PreparedRequest,
    hint: Option<String>,
) -> Result<Response, ApiError> {
    let started = Instant::now();
    // The system prompt of a live session carries the LIVE tool
    // instruction block (D8): a result arrives directly, not as a
    // transcript entry. The pins hash exactly the text the CLI sees.
    let system = anthropic::compose_system(&prepared.system, anthropic::LIVE_TOOL_INSTRUCTIONS);
    let pins = matching::pins(&prepared.model, &system, &prepared.tools);
    let hashes = matching::message_hashes(&prepared.messages);

    // The candidate: among the live sessions of the credential, the one
    // whose transcript is a prefix of the request and whose pins are
    // equal; the header narrowed the set before this (04-04-session-
    // lifecycle.md). The selection works on summaries, so the loop state
    // stays inside the session.
    let summaries = state.sessions.summaries(&credential.key);
    // The diagnostic of the checks P2 and O6: why a session of this
    // credential did not continue the request. One debug line per session
    // with equal pins whose transcript is not a prefix of the request: the
    // first message whose hash differs, and what differs there. The lines
    // come before the selection decides anything — a request that then
    // fresh-starts and one that finds another candidate both write them.
    // A session with other pins is `mismatch` by pins, not a match fail,
    // and a transcript that is a prefix (or an older request of the
    // session) is no fail either. The stored hint takes no part: a session
    // with equal pins reports its mismatch whatever its stored hint — the
    // content match decides, the header never widens the check.
    let request_parts: Vec<matching::MessageParts> = prepared
        .messages
        .iter()
        .map(matching::message_parts)
        .collect();
    for summary in &summaries {
        if summary.pins != pins {
            continue;
        }
        if !matching::is_prefix(&summary.transcript, &hashes)
            && let Some((index, why)) =
                matching::match_fail(&summary.transcript, &summary.parts, &hashes, &request_parts)
        {
            tracing::debug!("match fail sess={} at={index} why={why}", &summary.id[..8]);
        }
    }
    // D33: a repeated request — the gateway's retry of the same request —
    // is recognized by the hashes of its whole message list, before the
    // transcript rule: after an acceptance the transcript holds the
    // continuation, and after the turn it holds the response, so the
    // transcript is no longer a prefix of a repeated request. The repeat
    // joins the turn that runs, or receives the stored response.
    let repeated = match matching::select_repeat(&hashes, &pins, hint.as_deref(), &summaries) {
        Some(summary) => state.sessions.get(&summary.id),
        None if hint.is_some() => {
            // The security rule of 04-06 ("When the named session is not a
            // candidate, the proxy ignores the header and uses the content
            // match"): the header only makes the candidate set SMALLER, so
            // a selection that found nothing under the header runs again
            // without it. The transcript check and the pins stay in the way
            // in every case — that is the security property.
            matching::select_repeat(&hashes, &pins, None, &summaries)
                .and_then(|summary| state.sessions.get(&summary.id))
        }
        None => None,
    };
    if let Some(handle) = repeated {
        let guard = handle.attached.attach();
        let outcome = bounded_outcome(state, handle.repeat_with(hashes, hint.clone())).await;
        drop(guard);
        return match live_decision(
            &handle,
            outcome,
            prepared.stream,
            &credential,
            started,
            true,
        ) {
            LiveDecision::Respond(response) => Ok(response),
            LiveDecision::Fail(error) => Err(error),
            LiveDecision::Flat(retry) => serve_flat(state, credential, prepared, retry).await,
            // A fallback of the repeat is a fresh start, once (D1).
            LiveDecision::FreshStart => {
                fresh_start(state, credential, prepared, hint, started).await
            }
        };
    }
    let selected = match matching::select_candidate(&hashes, &pins, hint.as_deref(), &summaries) {
        Some(summary) => Some(summary),
        None if hint.is_some() => {
            // The same security rule as for the repeat: when the named
            // session is not a candidate, the proxy ignores the header and
            // uses the content match over every session of the credential.
            matching::select_candidate(&hashes, &pins, None, &summaries)
        }
        None => None,
    };
    let (candidate, transcript_len) = match selected {
        Some(summary) => match state.sessions.get(&summary.id) {
            Some(handle) => (Some(handle), summary.transcript.len()),
            None => (None, 0),
        },
        None => (None, 0),
    };

    let Some(candidate) = candidate else {
        // No candidate: a fresh start (the first request of a
        // conversation, a stale candidate, a container restart).
        return fresh_start(state, credential, prepared, hint, started).await;
    };

    // The guard lives until the response is ready: a handler future that
    // is dropped (the caller went away) drops it, and the session loop
    // learns that no one waits for the turn (2.4.4).
    let guard = candidate.attached.attach();
    // The tail is the part of the request the session has not relayed
    // yet. The loop classifies it against its current state (D19) — a
    // tail the session cannot take comes back as a fallback. The hint
    // rides on the command: the loop stores it on the handle when it
    // ACCEPTS the continuation, so a refused request leaves the hint of
    // the last accepted request; the value itself never reaches a log
    // line.
    let tail = clone_messages(&prepared.messages[transcript_len.min(prepared.messages.len())..]);
    let outcome = bounded_outcome(state, candidate.continue_with(tail, hint.clone())).await;
    // The outcome is in hand: this request no longer waits for the turn.
    drop(guard);
    match live_decision(
        &candidate,
        outcome,
        prepared.stream,
        &credential,
        started,
        true,
    ) {
        LiveDecision::Respond(response) => Ok(response),
        LiveDecision::Fail(error) => Err(error),
        LiveDecision::Flat(retry) => serve_flat(state, credential, prepared, retry).await,
        // A fallback of the candidate's turn is a fresh start, once (D1).
        LiveDecision::FreshStart => fresh_start(state, credential, prepared, hint, started).await,
    }
}

/// The first request of a new session (2.4.1, "fresh start"): the
/// admission of the registry decides between the new session and the flat
/// run. `start` records the messages of the first request on the
/// transcript itself.
///
/// * `state` - the shared state.
/// * `credential` - the credential of the request.
/// * `prepared` - the prepared request.
/// * `hint` - the session header value of the request, when it carried an
///   accepted one.
/// * `started` - the timer of the request, for the turn line of a failure.
async fn fresh_start(
    state: &Arc<AppState>,
    credential: Arc<Credential>,
    prepared: PreparedRequest,
    hint: Option<String>,
    started: Instant,
) -> Result<Response, ApiError> {
    // The stdin line of the fresh session is the first user message,
    // rendered as in flat mode (`prepare_request` built it).
    let system = anthropic::compose_system(&prepared.system, anthropic::LIVE_TOOL_INSTRUCTIONS);
    let pins = matching::pins(&prepared.model, &system, &prepared.tools);
    let relay_tools = Arc::new(RelayTools::new(&prepared.tools));
    let handle = match Arc::clone(&state.sessions)
        .start(
            &state.config,
            Arc::clone(&credential),
            &prepared.token,
            pins,
            &system,
            relay_tools,
            hint.clone(),
            &prepared.stdin_line,
            &prepared.messages,
        )
        .await
    {
        Ok(handle) => handle,
        // An identical first request started a session first (the two
        // requests raced into the start; the check sits inside the start
        // lock, so exactly one of them sees the twin): attach to that
        // session as a repeat. `can_restart = false`: a fallback of the
        // repeat runs flat — the request is already on its one restart.
        Err(StartError::Repeat(handle)) => {
            let guard = handle.attached.attach();
            let request = matching::message_hashes(&prepared.messages);
            let outcome = bounded_outcome(state, handle.repeat_with(request, hint.clone())).await;
            drop(guard);
            return match live_decision(
                &handle,
                outcome,
                prepared.stream,
                &credential,
                started,
                false,
            ) {
                LiveDecision::Respond(response) => Ok(response),
                LiveDecision::Fail(error) => Err(error),
                LiveDecision::Flat(retry) => serve_flat(state, credential, prepared, retry).await,
                LiveDecision::FreshStart => serve_flat(state, credential, prepared, true).await,
            };
        }
        // The admission refused (D1): the request runs flat, and the
        // `session fall back` line carries `sess=-` — no session exists.
        Err(StartError::Cap) => {
            tracing::info!("session fall back sess=- reason=cap");
            return serve_flat(state, credential, prepared, true).await;
        }
        Err(StartError::Memory) => {
            tracing::info!("session fall back sess=- reason=memory");
            return serve_flat(state, credential, prepared, true).await;
        }
        // The CLI could not start: the flat run answers the 503 of the
        // contract and writes its own lines.
        Err(StartError::Api(_)) => {
            return serve_flat(state, credential, prepared, true).await;
        }
    };
    let guard = handle.attached.attach();
    let outcome = bounded_outcome(state, handle.first_outcome()).await;
    drop(guard);
    // A fresh start runs once: a fallback of its own turn sends the
    // request flat instead of a second start (D1). The mapping is sync,
    // so the flow has no async recursion.
    match live_decision(
        &handle,
        outcome,
        prepared.stream,
        &credential,
        started,
        false,
    ) {
        LiveDecision::Respond(response) => Ok(response),
        LiveDecision::Fail(error) => Err(error),
        LiveDecision::Flat(retry) => serve_flat(state, credential, prepared, retry).await,
        // Unreachable with `can_restart = false`; the flat run is the
        // safe answer all the same.
        LiveDecision::FreshStart => serve_flat(state, credential, prepared, true).await,
    }
}

/// Wait for the outcome of a turn, bounded by `PROXY_SUBPROCESS_TIMEOUT`
/// plus ten seconds. The loop holds the turn limit itself; the bound is
/// the safety net of the handler, so a wedged turn cannot hold a request
/// past the loop's own deadline.
///
/// * `state` - the shared state, for the timeout configuration.
/// * `wait` - the future of the outcome.
async fn bounded_outcome(
    state: &AppState,
    wait: impl std::future::Future<Output = TurnOutcome>,
) -> TurnOutcome {
    let bound = Duration::from_secs(state.config.subprocess_timeout_secs.saturating_add(10));
    match tokio::time::timeout(bound, wait).await {
        Ok(outcome) => outcome,
        Err(_) => TurnOutcome::Failed(ApiError::Upstream(
            "the session did not answer in time".to_string(),
        )),
    }
}

/// What a live outcome asks the request to do next (04-03-live-sessions.md,
/// "Response per request"; 04-04-session-lifecycle.md, "Fallback reasons").
enum LiveDecision {
    /// The response goes to the caller.
    Respond(Response),
    /// The turn failed; the HTTP error of the contract goes to the caller.
    Fail(ApiError),
    /// The request runs flat, with or without the empty-reply retry (D29).
    Flat(bool),
    /// The request is a fresh start — once: a fresh start maps its own
    /// fallbacks to the flat run.
    FreshStart,
}

/// Map the outcome of a live turn to the next step of the request. A
/// plain function on purpose: the async steps (the flat run, the fresh
/// start) are taken by the caller, so the flow has no async recursion —
/// an `async fn` that calls itself needs boxing, and the step enum keeps
/// the rules and the awaits apart.
///
/// * `handle` - the session that served the turn; its id rides into the
///   log lines, its counters into the turn line.
/// * `outcome` - the outcome of the turn.
/// * `stream` - whether the caller asked for an SSE response.
/// * `credential` - the credential of the request; the served request is
///   counted here.
/// * `started` - the timer of the request, for the turn line of a failure.
/// * `can_restart` - whether a fallback may try one fresh start (`true`
///   for a candidate, `false` for a fresh start — a fresh start that
///   falls back runs flat).
fn live_decision(
    handle: &SessionHandle,
    outcome: TurnOutcome,
    stream: bool,
    credential: &Credential,
    started: Instant,
    can_restart: bool,
) -> LiveDecision {
    // The first 8 characters of the session id, as every session log line
    // shows it.
    let sess = &handle.id[..8];
    match outcome {
        TurnOutcome::Response(message) => {
            // The relay line names the calls as the caller receives them:
            // the loop already mapped the names back.
            let names = tool_names(&message);
            if !names.is_empty() {
                tracing::info!(
                    "relay sess={sess} calls={} names={}",
                    names.len(),
                    names.join(",")
                );
            }
            // The quota record counts every served request, live ones
            // too. A write error is logged and does not fail the request.
            count_served_request(credential);
            // The turn number loads after the outcome: the loop counted
            // the request when it accepted the continuation.
            let turn = u64::from(handle.turns.load(Ordering::Relaxed));
            let report = handle.last_turn().unwrap_or_default();
            log_turn_ok("live", sess, turn, report.usage, report.duration_secs, true);
            if stream {
                // `stream: true` with tools: the complete message as the
                // synthetic SSE of the contract.
                let events = anthropic::synthetic_sse(&message);
                let mut response = Response::new(Body::from(events.concat()));
                sse_headers(&mut response);
                LiveDecision::Respond(response)
            } else {
                LiveDecision::Respond(Json(message).into_response())
            }
        }
        TurnOutcome::Failed(error) => {
            let turn = u64::from(handle.turns.load(Ordering::Relaxed));
            log_turn_fail(
                "live",
                sess,
                turn,
                error.status().as_u16(),
                started.elapsed().as_secs_f64(),
                &error.message(),
            );
            LiveDecision::Fail(error)
        }
        TurnOutcome::RunFlat => {
            // The second empty reply of a live turn (D29): the request
            // runs once in flat mode, without an empty-reply retry of its
            // own. The loop wrote the `reply still empty - flat retry`
            // line; the session is gone.
            LiveDecision::Flat(false)
        }
        TurnOutcome::StaysBehind(reason) => {
            // The request is not a continuation of the session, but the
            // session STAYS (a different tail while a turn runs, a replay
            // of an older continuation, a superseded repeat): the request
            // runs in flat mode with the empty-reply retry, and no fresh
            // start opens a second session for one conversation. The
            // `session fall back` line belongs to the request; the flat
            // turn line shows what served it.
            tracing::info!("session fall back sess={sess} reason={}", reason.as_str());
            LiveDecision::Flat(true)
        }
        TurnOutcome::FallBack(reason) => {
            // The request did not continue the session it related to. The
            // `session fall back` line belongs to the request; the turn
            // line of the flat run or of the fresh session shows what
            // served it.
            tracing::info!("session fall back sess={sess} reason={}", reason.as_str());
            match reason {
                // No slot or no memory for a session anywhere: flat.
                FallbackReason::Cap | FallbackReason::Memory => LiveDecision::Flat(true),
                // The other reasons (mismatch, shape, dead, timeout,
                // oversize) close the session, so the request is a fresh
                // start, once (D1).
                _ if can_restart => LiveDecision::FreshStart,
                _ => LiveDecision::Flat(true),
            }
        }
    }
}

/// The owned copy of a message slice. The request types stay plain serde
/// structs without `Clone`, so the two fields of a message are copied
/// explicitly — the tail is small (the new messages of one request), and
/// the history itself is never copied.
///
/// * `messages` - the messages to copy.
fn clone_messages(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .map(|message| Message {
            role: message.role.clone(),
            content: message.content.clone(),
        })
        .collect()
}

/// One collected CLI run, served on the socket of the request when it has
/// tools. The channel and the accept task belong to one run: the runner
/// reads the `tools/call` signals of exactly this CLI process.
///
/// * `spawn` - the spawn inputs of the CLI process.
/// * `stdin_line` - the first user turn as one JSON line.
/// * `has_relay_tools` - whether the request carries relay tools.
/// * `credential` - the credential of the request.
/// * `relay` - the socket guard of the request, when it has tools.
/// * `relay_tools` - the relay view of the request's tools.
async fn collected_run(
    spawn: &CliSpawnConfig,
    stdin_line: &str,
    has_relay_tools: bool,
    credential: &Credential,
    relay: Option<&mut relay::SocketGuard>,
    relay_tools: Option<&Arc<RelayTools>>,
) -> Result<cli::FlatRun, ApiError> {
    // The channel of the run: the accept task sends one message per
    // `tools/call`, the runner feeds each one into its tracker (the
    // fallback end signal of a window without `stream_event`s).
    let (calls_tx, calls_rx) = mpsc::channel(64);
    if let (Some(guard), Some(tools)) = (relay, relay_tools) {
        guard.serve(Arc::clone(tools), calls_tx.clone());
    }
    let result =
        cli::run_flat_collect(spawn, stdin_line, has_relay_tools, credential, calls_rx).await;
    // The run is over: the sender goes first, so the accept task sees the
    // end of the run; the task itself ends with the next `serve` call or
    // with the drop of the guard. A connection task outlives the run only
    // until its shim hangs up (the CLI died, so the pipe is gone).
    drop(calls_tx);
    result
}

/// The collected response of one request: the first CLI run, and the
/// empty-reply retry of the contract when the reply has neither text nor a
/// tool call. Returns the final run; the caller translates, logs and
/// answers.
///
/// * `spawn` - the spawn inputs of the CLI process.
/// * `stdin_line` - the first user turn as one JSON line.
/// * `has_tools` - whether the request carries tools.
/// * `credential` - the credential of the request.
/// * `relay` - the socket guard of the request, when it has tools.
/// * `relay_tools` - the relay view of the request's tools.
/// * `retry` - whether an empty reply runs the CLI once more (D29 turns
///   the retry off for the flat run after a second empty reply in live
///   mode).
async fn collect_response(
    spawn: &CliSpawnConfig,
    stdin_line: &str,
    has_tools: bool,
    credential: &Credential,
    relay: &mut Option<relay::SocketGuard>,
    relay_tools: Option<&Arc<RelayTools>>,
    retry: bool,
) -> Result<cli::FlatRun, ApiError> {
    let mut run = collected_run(
        spawn,
        stdin_line,
        has_tools,
        credential,
        relay.as_mut(),
        relay_tools,
    )
    .await?;
    if retry && anthropic::is_empty_reply(content_of(&run.message)) {
        // A legitimate reply always has text or a tool call; an empty one
        // is the shape of a generation that died mid-flight, so the same
        // input runs once more.
        tracing::warn!("empty reply - retrying once");
        run = collected_run(
            spawn,
            stdin_line,
            has_tools,
            credential,
            relay.as_mut(),
            relay_tools,
        )
        .await?;
        if anthropic::is_empty_reply(content_of(&run.message)) {
            // The caller receives the second empty reply as it is.
            tracing::warn!("reply still empty after one retry");
        }
    }
    Ok(run)
}

/// The content blocks of a message; a null or absent content is an empty
/// slice, as the empty-reply check reads it.
///
/// * `message` - the assistant message of a run.
fn content_of(message: &Value) -> &[Value] {
    message
        .get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// The names of the `tool_use` blocks of a message, in block order, after
/// the translation back to the caller's names.
///
/// * `message` - the assistant message of a run.
fn tool_names(message: &Value) -> Vec<String> {
    content_of(message)
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter_map(|block| {
            block
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

/// Count one served request in the quota record. A record that cannot be
/// written must never fail a request the CLI already served.
///
/// * `credential` - the credential of the request.
fn count_served_request(credential: &Credential) {
    if let Err(error) = credential.quota.count_request() {
        tracing::warn!("the quota record did not count the request: {error}");
    }
}

/// The three headers of an SSE response, as the contract fixes them.
///
/// * `response` - the response to mark as an event stream.
fn sse_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
}

/// The turn line of a passthrough request. The handler has returned when
/// the body ends, so a small detached task waits for the outcome and
/// writes the line when the body is done. When the body was dropped
/// before the stream was complete (the caller went away, or a broken pipe
/// ended the stream), the sender of the outcome is dropped with the
/// generator: the receiver errors, and the warning below is logged — no
/// status is invented for a body that never completed.
///
/// * `outcome` - the receiver of the outcome of the passthrough body.
/// * `credential` - the credential of the request; the served request is
///   counted here, when the body ended successfully.
fn spawn_outcome_logger(
    outcome: oneshot::Receiver<cli::PassthroughOutcome>,
    credential: Arc<Credential>,
) {
    tokio::spawn(async move {
        match outcome.await {
            Ok(outcome) => match outcome.end {
                cli::PassthroughEnd::Ok => {
                    // The count rides with the success: a stream that
                    // fails after the first byte does not count.
                    count_served_request(&credential);
                    log_turn_ok("flat", "-", 1, outcome.usage, outcome.duration_secs, false);
                }
                cli::PassthroughEnd::Failed { status, detail } => {
                    log_turn_fail("flat", "-", 1, status, outcome.duration_secs, &detail);
                }
            },
            Err(_) => {
                tracing::warn!("passthrough body ended before the stream was complete");
            }
        }
    });
}

/// The turn success line of the log (04-09-observability.md). One place
/// for the format: every path feeds its own numbers in.
///
/// * `mode` - `flat` or `live`.
/// * `sess` - the first 8 characters of the session id, or `-` for a flat
///   run.
/// * `turn` - the number of the request in its session; a flat run has 1.
/// * `usage` - the token counters of the runner's result.
/// * `duration_secs` - the time of the whole request, every CLI run of it
///   (a retry belongs to it). The passthrough path passes the duration of
///   its outcome, because its body ends after the handler returned.
/// * `relay` - whether the request carried tools.
fn log_turn_ok(
    mode: &str,
    sess: &str,
    turn: u64,
    usage: cli::UsageTotals,
    duration_secs: f64,
    relay: bool,
) {
    tracing::info!(
        "turn ok mode={mode} sess={sess} turn={turn} in={} out={} cache_r={} cache_w={} dur={duration_secs:.2} relay={relay}",
        usage.input,
        usage.output,
        usage.cache_read,
        usage.cache_write
    );
}

/// The turn failure line of the log, with the level of the contract: 429
/// warns, 502 and 503 are errors. One place for the format.
///
/// * `mode` - `flat` or `live`.
/// * `sess` - the first 8 characters of the session id, or `-` for a flat
///   run.
/// * `turn` - the number of the request in its session; a flat run has 1.
/// * `status` - the HTTP status of the failure (429, 502 or 503).
/// * `duration_secs` - the time of the run.
/// * `detail` - the detail text of the error.
fn log_turn_fail(mode: &str, sess: &str, turn: u64, status: u16, duration_secs: f64, detail: &str) {
    let line = format!(
        "turn fail mode={mode} sess={sess} turn={turn} status={status} dur={duration_secs:.2} detail={detail}"
    );
    if status == 429 {
        tracing::warn!("{line}");
    } else {
        tracing::error!("{line}");
    }
}

/// `GET /v1/models`: the static list of the model aliases. The credential
/// is checked like the real API checks it — its shape only, no state is
/// created and the token is not used.
async fn handle_models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let _ = state;
    auth::authenticate(
        header_value(&headers, header::AUTHORIZATION.as_str()),
        header_value(&headers, "x-api-key"),
    )?;
    Ok(Json(anthropic::models_list()))
}

/// `GET /v1/models/{model_id}`: one model of the list, the path parameter
/// echoed as the id and the display name. The credential check is the
/// shape-only check of `/v1/models`.
async fn handle_model_one(
    State(state): State<Arc<AppState>>,
    Path(model_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let _ = state;
    auth::authenticate(
        header_value(&headers, header::AUTHORIZATION.as_str()),
        header_value(&headers, "x-api-key"),
    )?;
    Ok(Json(anthropic::model_one(&model_id)))
}

/// `GET /health`: the status of the proxy. Open, no credential. The two
/// session numbers come from the registry: the live sessions it holds and
/// the ones that wait for tool results; the mode is the effective mode of
/// the configuration.
async fn handle_health(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "claude_bin": state.config.claude_bin,
        "default_model": state.config.default_model,
        "mode": state.config.session_mode.as_str(),
        "live_sessions": state.sessions.len(),
        "awaiting_results": state.sessions.count_awaiting_results(),
    }))
}

/// `GET /quota`: the usage snapshot of each credential, by key. Open, no
/// credential. One directory below the credentials root counts when it
/// holds a `quota.json`; a record that cannot be read is left out with one
/// warning — the quota of one credential must not break the endpoint for
/// the others.
async fn handle_quota(State(state): State<Arc<AppState>>) -> Json<Value> {
    let mut credentials = Map::new();
    let mut keys: Vec<String> = match std::fs::read_dir(state.config.creds_root()) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().is_dir())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect(),
        // No credentials root yet: no request has served a credential.
        Err(_) => Vec::new(),
    };
    // Sorted, like today: the snapshot is stable for scripts that diff it.
    keys.sort();
    for key in keys {
        let quota_file = state.config.credential_dir(&key).join("quota.json");
        if !quota_file.is_file() {
            continue;
        }
        match Quota::open(quota_file) {
            Ok(quota) => match serde_json::to_value(quota.snapshot()) {
                Ok(snapshot) => {
                    credentials.insert(key.clone(), snapshot);
                }
                Err(error) => {
                    tracing::warn!("the quota record of {key} did not serialize: {error}");
                }
            },
            Err(error) => {
                tracing::warn!("the quota record of {key} could not be read: {error}");
            }
        }
    }
    Json(json!({ "credentials": credentials }))
}
