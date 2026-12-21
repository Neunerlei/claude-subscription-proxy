//! Live sessions: the `Session` type and its states, the registry, and the
//! session loop — the actor task that owns one CLI process per conversation.
//!
//! The loop keeps stdin open across requests, so the prompt cache of the
//! API covers the conversation. The rules it applies are the ones of
//! 04-03-live-sessions.md (the end of a model response, the relay channel,
//! the `system/init` check, compaction, the empty reply) and
//! 04-04-session-lifecycle.md (the continuations, the limits, the repeated
//! request, the caller that went away, the death of the process, the turn
//! limit). The relay channel is wired in here: at the start, the loop
//! spawns the socket task of `relay::serve_session_socket`; every
//! `tools/call` of the CLI rides through it into the loop, the loop answers
//! out of the `RelayExchange` of the current response, and the tool results
//! of the caller are stored and reach the held calls as answers. The loop
//! also applies the limits of the plan in its one-second tick: the held
//! time, the idle time and the maximum age. The caps and the admission run
//! of the memory line live in `start`: before anything of a new session
//! exists, `start` sweeps the dead entries, applies the caps, and reads
//! the memory counters of the container's cgroup — evicting `Idle`
//! sessions at a line and refusing the new session (the request of the
//! route then runs flat) when a line stays (04-05-capacity.md).
//!
//! Rust concepts of this module, for the reader who is new to Rust:
//!
//! * An **actor task**: one spawned task owns the CLI process and the turn
//!   context. No other task touches the process; handlers talk to the loop
//!   through commands and wait for outcomes. The registry and the handlers
//!   see only the fields behind locks.
//! * `tokio::select!` waits on several sources at once — here the stdout of
//!   the CLI, the relay calls of the socket task and of the handle, the
//!   commands of the handlers, the changes of the attached requests, three
//!   timers and a one-second tick. `biased;` makes the poll order fixed,
//!   and the stdout arm comes first, so a readable line always wins
//!   against the timers (D32).
//! * The channel types: `mpsc` carries many values — the commands of the
//!   handlers ride on an **unbounded** pair (a close must never be lost to
//!   a full channel: an evict removes the registry entry at once, and a
//!   lost close would leave the session alive outside it), and the **two
//!   directions between the loop and the socket task** are bounded pairs:
//!   the calls of the shim ride on one pair into the loop, the answers
//!   ride on a second pair back out. `oneshot` carries one answer
//!   (the outcome of a turn to exactly the request that waits for it), and
//!   `watch` carries one current value that others read (the session
//!   state, the number of attached requests).
//! * A **`JoinHandle` that is aborted at the end**: the socket task owns
//!   the listener of the session; the loop keeps its `JoinHandle` and
//!   aborts the task when the session ends, so the listener closes with
//!   the session. A `Drop` guard does the same when the loop task panics
//!   and the runtime unwinds it — a detached task would hold the bound
//!   socket for the life of the process.
//! * A **closure that produces the readings** (`FnMut`): the admission run
//!   of `start` takes its memory readings through a closure instead of
//!   reading the files itself. Production passes a closure over
//!   `memory::read_memory`; a unit test passes a closure that hands out
//!   scripted readings, so the run is tested without a cgroup. `FnMut`
//!   because the run calls the closure more than once.
//! * The **root behind the registry**: the registry carries the cgroup
//!   root its readings come from. `new` uses `/sys/fs/cgroup`; the
//!   integration tests build the registry with a temporary directory
//!   (`with_cgroup_root`) and write the same three files there. There is
//!   no environment variable for the root: the plan's table of variables
//!   stays as it is.
//! * The **drop of a guard as a signal**: a request handler holds an
//!   `AttachedGuard`; when the caller closes the connection, the runtime
//!   drops the handler future, the guard drops with it, the count falls,
//!   and the loop reads the change through its `watch` receiver. No line
//!   of cleanup code exists on the handler side.
//! * `Arc` and a `RwLock` for the fields that handlers read (`hint`,
//!   `transcript`, `expected`, `last_used`, the two times of the limits):
//!   the loop writes them at well known points, the handlers read them at
//!   any time, and no lock is held across an `await`.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

use crate::anthropic::{self, Message};
use crate::cli::{self, CliProcess, CliSpawnConfig, ResponseTracker};
use crate::config::Config;
use crate::credentials::Credential;
use crate::error::ApiError;
use crate::matching::{self, MessageHash, MessageParts, Pins, SessionSummary};
use crate::memory::{self, Admission, MemoryStats};
use crate::relay::{self, RelayTools};
use crate::shim;

/// The corrective turn of the empty reply in live mode (2.4.6): one user
/// line that asks the model to answer again. The text is fixed by the plan.
const CORRECTIVE_LINE: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"Your last reply was empty. Answer again."}]},"parent_tool_use_id":null}"#;

/// The bound of the wait for the exit of the CLI after the end of its
/// output (the probe `wedge`): a CLI that closed its stdout and stays
/// alive would hold the session — and a slot of the caps — forever. At the
/// bound the loop kills the process group (SIGKILL) and classifies the
/// turn with what arrived.
const EXIT_WAIT_SECS: u64 = 5;

/// Why a request did not continue the session that it related to, or why a
/// session ended before its next request. `match` must cover each variant:
/// a new variant is a compile error until it has a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackReason {
    /// The tail has the right kind for a wrong state, or the pins differ.
    Mismatch,
    /// The CLI died during the turn, without a 429.
    Dead,
    /// The turn was longer than `PROXY_SUBPROCESS_TIMEOUT`.
    Timeout,
    /// No free slot for a new session.
    Cap,
    /// The anonymous memory is above a memory line.
    Memory,
    /// The tail has another form.
    Shape,
    /// A tool result is above the size limit.
    Oversize,
    /// The CLI compacted its history.
    Compacted,
    /// The grace time ended without an attached request.
    Aborted,
    /// No continuation arrived in the held time.
    HeldTtl,
    /// The CLI produced a result for a relay call, or a call came late.
    Unrelayed,
}

impl FallbackReason {
    /// The text of the `reason=` field of the log lines.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mismatch => "mismatch",
            Self::Dead => "dead",
            Self::Timeout => "timeout",
            Self::Cap => "cap",
            Self::Memory => "memory",
            Self::Shape => "shape",
            Self::Oversize => "oversize",
            Self::Compacted => "compacted",
            Self::Aborted => "aborted",
            Self::HeldTtl => "held_ttl",
            Self::Unrelayed => "unrelayed",
        }
    }
}

/// The state of a session. One variant is active at a time; the transitions
/// of the contract are `Starting` → `Turning` → (`AwaitingResults` | `Idle`)
/// → `Closing`, and every state can go to `Closing`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    /// The CLI starts. `system/init` did not arrive.
    Starting,
    /// The CLI works on a model response. No relay call waits.
    Turning,
    /// The CLI waits at its relay calls. Each expected call gets one result.
    AwaitingResults,
    /// The CLI turn ended with a `result` event. The process reads stdin.
    Idle,
    /// The proxy stops the CLI. The session leaves the registry.
    Closing,
}

/// One relay call of the last response: the block the caller must answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedCall {
    /// The `id` of the `tool_use` block. The result buffer uses this id as
    /// key (the buffer is a later batch).
    pub tool_use_id: String,
    /// The tool name without the `mcp__relay__` prefix.
    pub sanitized_name: String,
    /// The `input` of the block as canonical JSON
    /// (`matching::canonical_json`).
    pub canonical_input: String,
}

/// The end of a turn, sent to the request handler that waits for it.
#[derive(Debug, Clone)]
pub enum TurnOutcome {
    /// The response is complete. The handler sends it to the caller.
    Response(Value),
    /// The session did not continue and CLOSES: the handler makes a fresh
    /// start or runs the request flat (the rows of the fallback table
    /// where the stale session closes: `mismatch`, `shape`, `dead`,
    /// `timeout`, `oversize`).
    FallBack(FallbackReason),
    /// The request is not a continuation of the session, but the session
    /// STAYS: a different tail while a turn runs, a replay of an older
    /// continuation, a repeat a newer continuation superseded (the second
    /// stale row of the continuation table, the replay row of "Repeated
    /// request"). The handler runs the request in flat mode with the
    /// empty-reply retry; no fresh start opens a second session for one
    /// conversation. The reason rides for the `session fall back` line.
    StaysBehind(FallbackReason),
    /// The request must run once in flat mode, without a session line: the
    /// second empty reply of a live turn (D29).
    RunFlat,
    /// The turn failed. The handler sends the HTTP error to the caller.
    Failed(ApiError),
}

/// Why a session ends. `Evicted` carries the limit that fired (`ttl`,
/// `max_age`, `cap`, `memory`), `Unrelayed` the detail (`denied`,
/// `late_call`); `Exit` and `Signal` carry the numbers the process died
/// with. The texts ride into the `session evict` and `session lost` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    /// The housekeeping closed the session for a limit.
    Evicted(&'static str),
    /// The CLI compacted its history; the response went out first.
    Compacted,
    /// The grace time ended without an attached request.
    Aborted,
    /// No continuation arrived in the held time.
    HeldTtl,
    /// The CLI produced a result for a relay call, or a call came late.
    Unrelayed(&'static str),
    /// The session is stale: a continuation it cannot take arrived while no
    /// turn was in flight. The carried text is the fallback reason
    /// (`mismatch`, `shape` or `oversize`); the route writes the
    /// `session fall back sess=<id8> reason=<reason>` line, so the loop
    /// writes no `session lost` line for this end.
    Stale(&'static str),
    /// The process exited with the code.
    Exit(i32),
    /// The process died from the signal.
    Signal(i32),
    /// The turn was longer than the limit.
    TimedOut,
    /// The corrective turn answered empty too; the request runs flat.
    EmptyTwice,
    /// The proxy shuts down.
    Shutdown,
}

impl CloseReason {
    /// The text of the `reason=` field of the `session evict` and
    /// `session lost` lines. The details of `Unrelayed` are logged by the
    /// end paths themselves (`detail=denied`, `detail=late_call`).
    pub fn reason_text(&self) -> String {
        match self {
            Self::Exit(code) => format!("exit {code}"),
            Self::Evicted(text) | Self::Stale(text) => (*text).to_string(),
            Self::Compacted => "compacted".to_string(),
            Self::Aborted => "aborted".to_string(),
            Self::HeldTtl => "held_ttl".to_string(),
            Self::Unrelayed(_) => "unrelayed".to_string(),
            Self::Signal(_) => "signal".to_string(),
            Self::TimedOut => "timeout".to_string(),
            Self::EmptyTwice => "empty_twice".to_string(),
            Self::Shutdown => "shutdown".to_string(),
        }
    }
}

/// A command of a request handler to the session loop.
pub enum SessionCommand {
    /// Continue the session with the messages in `tail`. The loop is the
    /// only place that decides the kind (D19): it classifies the tail
    /// against its current state when it handles the command, and answers
    /// on `reply` exactly once.
    Continue {
        /// The messages of the request after the transcript of the session.
        tail: Vec<Message>,
        /// The session header value of the request, when it sent one. The
        /// loop stores it on the handle when it ACCEPTS the continuation —
        /// a refused request must not overwrite the hint of a session
        /// that stays. The value never reaches a log line.
        hint: Option<String>,
        /// The one-shot the outcome of the turn rides on.
        reply: oneshot::Sender<TurnOutcome>,
    },
    /// End the session. `reason` goes to the `session evict` or
    /// `session lost` line.
    Close {
        /// Why the session ends.
        reason: CloseReason,
    },
    /// A repeated request (D33): the caller sent the same request again.
    /// The loop answers once on `reply` — the request joins the turn that
    /// runs, or receives the stored response, or is a replay of an older
    /// request (`StaysBehind(shape)`: flat, the session stays). A repeat
    /// starts no turn.
    Repeat {
        /// The hashes of the whole request, in conversation order.
        request: Vec<MessageHash>,
        /// The session header value of the request, when it sent one.
        hint: Option<String>,
        /// The one-shot the outcome rides on.
        reply: oneshot::Sender<TurnOutcome>,
    },
}

/// The requests that wait for the turn of one session.
///
/// Rust concept: the count lives in an `Arc<AtomicUsize>` so every clone
/// sees the same number, and the `watch` channel carries the number to the
/// session loop, which wakes on every change.
#[derive(Clone)]
pub struct AttachedRequests {
    count: Arc<AtomicUsize>,
    /// Holds the number of attached requests. The session loop reads it.
    changes: watch::Sender<usize>,
}

impl Default for AttachedRequests {
    fn default() -> Self {
        Self::new()
    }
}

impl AttachedRequests {
    /// No request attached yet.
    pub fn new() -> Self {
        let (changes, _) = watch::channel(0);
        Self {
            count: Arc::new(AtomicUsize::new(0)),
            changes,
        }
    }

    /// A receiver for the session loop. It reads the number of attached
    /// requests and wakes on every change.
    pub fn subscribe(&self) -> watch::Receiver<usize> {
        self.changes.subscribe()
    }

    /// Register one request. The count decreases when the guard drops.
    pub fn attach(&self) -> AttachedGuard {
        let now = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        self.changes.send_replace(now);
        AttachedGuard(self.clone())
    }
}

/// One attached request. A dropped handler future drops the guard: this is
/// how the loop learns that the caller went away (2.4.4).
pub struct AttachedGuard(AttachedRequests);

impl Drop for AttachedGuard {
    fn drop(&mut self) {
        let now = self.0.count.fetch_sub(1, Ordering::SeqCst) - 1;
        self.0.changes.send_replace(now);
    }
}

/// Why a new live session could not start — or the one case that is not a
/// failure: an identical first request raced into the start of another
/// session, and the route attaches to that session instead. The route maps
/// a refusal to the flat fallback of the request, and an `Api` error to
/// the HTTP error of the contract.
pub enum StartError {
    /// A cap is reached and no idle session can be evicted: the request
    /// runs in flat mode.
    Cap,
    /// The anonymous memory is above a memory line (the admission batch
    /// returns this).
    Memory,
    /// Any other failure (the socket, the spawn).
    Api(ApiError),
    /// Not an error: two identical first requests arrived at the same
    /// instant, and the other one started the session first (the check
    /// sits inside the start lock, so exactly one of the two starts sees
    /// it). The carried handle is the session of the twin request — it
    /// pins the same pins and runs (or stores) the same first request —
    /// and the route attaches to it with `repeat_with` instead of opening
    /// a second session for one conversation.
    Repeat(Arc<SessionHandle>),
}

impl std::fmt::Debug for StartError {
    /// The debug form names the variant and, for `Repeat`, the session id
    /// — a `SessionHandle` has no `Debug` of its own, and the handle is
    /// not a diagnostic but the thing itself.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cap => write!(formatter, "StartError::Cap"),
            Self::Memory => write!(formatter, "StartError::Memory"),
            Self::Api(error) => formatter
                .debug_tuple("StartError::Api")
                .field(error)
                .finish(),
            Self::Repeat(handle) => formatter
                .debug_tuple("StartError::Repeat")
                .field(&handle.id)
                .finish(),
        }
    }
}

/// The report of the last delivered turn of a session: the numbers the
/// route needs for the `turn ok` line of the log. The loop fills the
/// report when a turn ends with a response — before the waiters wake, so
/// a handler that reads the state sees the report that belongs to it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TurnReport {
    /// The token totals of the response, summed over the distinct
    /// `message.id` values since the continuation (all events of one model
    /// response hold the same usage, so a sum over the events would count a
    /// response with three blocks three times).
    pub usage: cli::UsageTotals,
    /// The time from the accepted continuation (or the start of the
    /// session) to the outcome, in seconds.
    pub duration_secs: f64,
    /// The signal that ended the model response, when one was seen.
    pub end_signal: Option<cli::EndSignal>,
    /// The number of relay calls of the response.
    pub relay_calls: usize,
}

/// What a handler sees of one live session. The loop task owns the CLI
/// process and the turn context; the handlers share this handle, whose
/// mutable fields sit behind locks (no lock is held across an `await`).
pub struct SessionHandle {
    /// The session id: 32 hex characters. The log shows the first 8.
    pub id: String,
    /// The credential key. The token is not stored.
    pub key: String,
    /// The value of the session header of the latest accepted request,
    /// when that request had one. The loop stores it at the acceptance of
    /// a continuation (the value rides on the `Continue` command); a
    /// refused request leaves the stored value. The log never holds the
    /// value.
    pub hint: RwLock<Option<String>>,
    /// The model, the system prompt and the tools the session fixed at
    /// start.
    pub pins: Pins,
    /// The current state, readable by every handler (`/health` counts the
    /// `AwaitingResults` sessions from it).
    pub state: watch::Sender<SessionState>,
    /// One hash per message the session relayed, in conversation order.
    pub transcript: RwLock<Vec<MessageHash>>,
    /// The parts of the same messages, in the same order: the role hash and
    /// the id-blind content hash of each, for the `match fail` diagnostic
    /// of the route. Extended at the same places as the transcript.
    pub parts: RwLock<Vec<MessageParts>>,
    /// The relay calls of the last response, with their `tool_use` ids.
    pub expected: RwLock<Vec<ExpectedCall>>,
    /// The command channel to the session loop. The channel is UNBOUNDED:
    /// a close (`try_send`) must never be lost to a full channel — an
    /// `evict` already removed the entry from the registry, and a lost
    /// close would leave the session alive outside it. Unbounded, the
    /// send fails only when the loop is gone, which is the one case where
    /// losing it is correct.
    pub commands: mpsc::UnboundedSender<SessionCommand>,
    /// The channel the relay socket task sends the `tools/call`s of the CLI
    /// on (the accept task rides with a later batch; the tests of this
    /// batch send through it directly).
    pub relay_calls: mpsc::Sender<shim::RelayCall>,
    /// The requests that wait for the turn. A dropped guard is a caller
    /// that went away.
    pub attached: AttachedRequests,
    /// The start time of the session.
    pub born: Instant,
    /// The time of the last accepted continuation.
    pub last_used: RwLock<Instant>,
    /// The moment the state became `AwaitingResults`. The held time
    /// (`PROXY_SESSION_HELD_TTL`) counts from it; the loop reads it in its
    /// tick and clears it when the state leaves `AwaitingResults`.
    pub awaiting_since: RwLock<Option<Instant>>,
    /// The end of the last CLI turn (the `result` event). The idle time
    /// (`PROXY_SESSION_IDLE_TTL`) counts from it while the session is
    /// `Idle`.
    pub last_turn_ended: RwLock<Option<Instant>>,
    /// The number of requests the session served.
    pub turns: AtomicU32,
    /// The report of the last delivered turn, published when the response
    /// goes out — before the waiters wake, so a handler that reads the
    /// state sees the report that belongs to it.
    pub last_report: RwLock<Option<TurnReport>>,
    /// The hashes of the whole request of the turn that runs, when one
    /// does (D33). Set when a turn starts, cleared when the turn ends. A
    /// repeated request with these hashes joins the turn.
    pub running_request: RwLock<Option<Vec<MessageHash>>>,
    /// The hashes of the whole request whose response the session stores,
    /// when one does (D33). Set when a response is published; it stays
    /// until the next response replaces it. A repeated request with these
    /// hashes receives the stored response.
    pub stored_request: RwLock<Option<Vec<MessageHash>>>,
    /// The abort handle of the accept task of the relay socket, shared
    /// with the loop. Only the tests end the task by hand (the loop
    /// aborts it at every end of the session); the tests use it to drive
    /// the end of the socket task while the session lives.
    #[cfg(test)]
    pub(crate) socket_task: SocketTask,
    /// The receiver of the first turn's outcome, taken by `first_outcome`.
    first_reply: Mutex<Option<oneshot::Receiver<TurnOutcome>>>,
}

impl SessionHandle {
    /// The summary the candidate selection reads: id, hint, pins,
    /// transcript, the parts, the two request hashes of D33, and
    /// `last_used`.
    pub fn summary(&self) -> SessionSummary {
        SessionSummary {
            id: self.id.clone(),
            hint: self
                .hint
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
            pins: self.pins.clone(),
            transcript: self
                .transcript
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
            parts: self
                .parts
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
            running_request: self
                .running_request
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
            stored_request: self
                .stored_request
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
            last_used: *self
                .last_used
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        }
    }

    /// Continue the session with the messages in `tail`.
    ///
    /// * `tail` - the messages of the request after the transcript of the
    ///   session. The loop classifies the tail against its state and
    ///   decides the kind (D19).
    /// * `hint` - the session header value of the request, when it sent
    ///   one. The loop stores it on the handle when it accepts the
    ///   continuation; a refused request leaves the stored value.
    ///
    /// Returns the outcome of the turn, or `FallBack(dead)` when the
    /// session ended before an answer.
    pub async fn continue_with(&self, tail: Vec<Message>, hint: Option<String>) -> TurnOutcome {
        let (reply, answer) = oneshot::channel();
        // The send is sync (the command channel is unbounded); only a loop
        // that is already gone loses it.
        if self
            .commands
            .send(SessionCommand::Continue { tail, hint, reply })
            .is_err()
        {
            return TurnOutcome::FallBack(FallbackReason::Dead);
        }
        match answer.await {
            Ok(outcome) => outcome,
            // The session ended before the answer: the request makes a
            // fresh start.
            Err(_) => TurnOutcome::FallBack(FallbackReason::Dead),
        }
    }

    /// Send a repeated request (D33) to the loop: the hashes of the whole
    /// request, as the route computed them for the candidate selection.
    ///
    /// * `request` - the hashes of the messages of the whole request, in
    ///   conversation order.
    /// * `hint` - the session header value of the request, when it sent
    ///   one. The loop stores it on the handle when the repeat is
    ///   accepted; a refused repeat leaves the stored value.
    ///
    /// Returns the outcome of the turn the repeat joined, or the stored
    /// response, or `StaysBehind(shape)` for a replay of an older request,
    /// or `FallBack(dead)` when the session ended before an answer.
    pub async fn repeat_with(
        &self,
        request: Vec<MessageHash>,
        hint: Option<String>,
    ) -> TurnOutcome {
        let (reply, answer) = oneshot::channel();
        // The send is sync (the command channel is unbounded); only a loop
        // that is already gone loses it.
        if self
            .commands
            .send(SessionCommand::Repeat {
                request,
                hint,
                reply,
            })
            .is_err()
        {
            return TurnOutcome::FallBack(FallbackReason::Dead);
        }
        match answer.await {
            Ok(outcome) => outcome,
            // The session ended before the answer: the request makes a
            // fresh start.
            Err(_) => TurnOutcome::FallBack(FallbackReason::Dead),
        }
    }

    /// Wait for the outcome of the first turn. The first caller takes the
    /// receiver; a second call, and a session that ended before the answer,
    /// return `FallBack(dead)`.
    pub async fn first_outcome(&self) -> TurnOutcome {
        let receiver = self
            .first_reply
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        match receiver {
            Some(receiver) => receiver
                .await
                .unwrap_or_else(|_| TurnOutcome::FallBack(FallbackReason::Dead)),
            None => TurnOutcome::FallBack(FallbackReason::Dead),
        }
    }

    /// The report of the turn that ended last, after `first_outcome` or
    /// `continue_with` returned `TurnOutcome::Response`; `None` before the
    /// first turn ended. The loop publishes the report together with the
    /// response, before the waiters wake.
    pub fn last_turn(&self) -> Option<TurnReport> {
        *self
            .last_report
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// End the session. Best effort: a loop that already ended answers
    /// nothing. The command channel is unbounded, so the send cannot fail
    /// for a full channel — a close is lost only when the loop is gone,
    /// where the session has ended anyway.
    ///
    /// * `reason` - why the session ends; it goes to the log line.
    ///
    /// Returns `false` when the command could not be sent (the loop is
    /// gone); `true` when the loop will see the close.
    pub fn close(&self, reason: CloseReason) -> bool {
        self.commands.send(SessionCommand::Close { reason }).is_ok()
    }

    /// True while the loop task lives and has not started closing.
    pub fn is_alive(&self) -> bool {
        !self.commands.is_closed() && *self.state.borrow() != SessionState::Closing
    }
}

/// The live sessions in the memory of the proxy. One `std::sync::Mutex`
/// around the map, held for short synchronous sections only; the start
/// lock is an async one.
///
/// The registry also carries the cgroup root the memory readings of
/// `start` come from: production uses the container's root
/// (`/sys/fs/cgroup`), the integration tests use a temporary directory
/// with the same three files. There is no variable for the root: the
/// plan's table of variables stays as it is.
pub struct SessionRegistry {
    sessions: Mutex<HashMap<String, Arc<SessionHandle>>>,
    /// The start lock: the sweep, the cap checks, the admission run and
    /// the insert of `start` are one critical section. It is `tokio`'s
    /// async mutex, because the admission run awaits — the waits of the
    /// eviction poll with `tokio::time::sleep`, and the runtime serves
    /// other tasks while a start holds the lock. Two starts still cannot
    /// pass the checks together (the guard is held across the awaits);
    /// starts are rare next to requests, so the serialization costs
    /// nothing.
    start_lock: tokio::sync::Mutex<()>,
    /// The directory the three memory files live in (`memory.stat`,
    /// `memory.current`, `memory.max`). `start` reads the counters of this
    /// root before it starts a new session.
    cgroup_root: PathBuf,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        // The container's own cgroup: the proxy reads the counters of the
        // cgroup it runs in (04-05-capacity.md).
        SessionRegistry::with_cgroup_root("/sys/fs/cgroup")
    }
}

impl SessionRegistry {
    /// An empty registry that reads the memory counters of the container's
    /// cgroup.
    pub fn new() -> SessionRegistry {
        SessionRegistry::default()
    }

    /// Build a registry whose memory readings come from another cgroup
    /// root. Production builds the registry with `new`; the integration
    /// tests build it with a temporary directory and write the same three
    /// files there (`memory.stat` with an `anon` line, `memory.current`,
    /// `memory.max`).
    ///
    /// * `root` - the directory the three memory files live in.
    pub fn with_cgroup_root(root: impl Into<PathBuf>) -> SessionRegistry {
        SessionRegistry {
            sessions: Mutex::new(HashMap::new()),
            start_lock: tokio::sync::Mutex::new(()),
            cgroup_root: root.into(),
        }
    }

    /// The cgroup root the memory readings of `start` come from. The boot
    /// check of the server reads the counters of the same root once.
    pub fn cgroup_root(&self) -> &Path {
        &self.cgroup_root
    }

    /// The lock of the map. A panic of another request leaves the data
    /// intact, so a poisoned lock is recovered instead of spreading the
    /// panic to this request.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<SessionHandle>>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Remove the entries of sessions that are not alive any more. A loop
    /// task that ended in a panic leaves its entry behind — nothing
    /// removes it — and today the readers only skip it. The housekeeping
    /// runs without a task of its own: `start` sweeps first, inside the
    /// start lock, and `summaries` sweeps before it builds its list, so
    /// the cap counts, the memory run and the candidate selection never
    /// see a dead entry and the map itself stays clean.
    fn sweep(&self) {
        self.lock().retain(|_id, handle| handle.is_alive());
    }

    /// Put a started session into the registry. `start` calls this.
    ///
    /// * `handle` - the handle of the session.
    pub fn insert(&self, handle: Arc<SessionHandle>) {
        self.lock().insert(handle.id.clone(), handle);
    }

    /// Take a session out of the registry. The session loop calls this when
    /// the session ends.
    ///
    /// * `id` - the session id.
    pub fn remove(&self, id: &str) -> Option<Arc<SessionHandle>> {
        self.lock().remove(id)
    }

    /// The session with the id, when it is still live.
    ///
    /// * `id` - the session id.
    pub fn get(&self, id: &str) -> Option<Arc<SessionHandle>> {
        self.lock().get(id).cloned()
    }

    /// The live sessions of one credential key. Handles whose loop is gone
    /// are skipped: after a panic of the loop task the registry entry
    /// stays until `start` or `summaries` sweeps it, and a dead session
    /// must not reach the candidate selection.
    ///
    /// * `key` - the credential key.
    pub fn by_key(&self, key: &str) -> Vec<Arc<SessionHandle>> {
        self.lock()
            .values()
            .filter(|handle| handle.key == key && handle.is_alive())
            .cloned()
            .collect()
    }

    /// The number of LIVE sessions: handles whose loop is gone are
    /// skipped, as in `by_key` — after a panic of a loop task its registry
    /// entry stays until `start` or `summaries` sweeps it, and `/health`
    /// (`live_sessions`) and the drain of the shutdown must not count it.
    pub fn len(&self) -> usize {
        self.lock()
            .values()
            .filter(|handle| handle.is_alive())
            .count()
    }

    /// True when no live session exists.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The number of live sessions of one credential key.
    ///
    /// * `key` - the credential key.
    pub fn count_for_key(&self, key: &str) -> usize {
        self.by_key(key).len()
    }

    /// The summaries of the live sessions of one credential key, for the
    /// candidate selection. The sweep runs first: an entry whose loop died
    /// (a panic of the loop task) leaves the map here and must not reach
    /// the selection.
    ///
    /// * `key` - the credential key.
    pub fn summaries(&self, key: &str) -> Vec<SessionSummary> {
        self.sweep();
        self.by_key(key)
            .iter()
            .map(|handle| handle.summary())
            .collect()
    }

    /// The live handles of every credential, in no order. The memory run of
    /// `start` evicts over all of them: the memory of the container is one
    /// budget for all credentials.
    fn live_sessions(&self) -> Vec<Arc<SessionHandle>> {
        self.lock()
            .values()
            .filter(|handle| handle.is_alive())
            .cloned()
            .collect()
    }

    /// The handle to evict for a cap: among `candidates`, the `Idle`
    /// session with the oldest `last_used`. Sessions that expect results
    /// and turning sessions are never evicted for a cap (04-04-session-
    /// lifecycle.md, "Eviction order") — the state of the handle is the
    /// state of the rules, read through the `watch` sender.
    ///
    /// * `candidates` - the live handles of one scope (a key, or all).
    fn eviction_candidate(candidates: &[Arc<SessionHandle>]) -> Option<Arc<SessionHandle>> {
        Self::eviction_candidate_in_state(candidates, SessionState::Idle)
    }

    /// The handle to evict among `candidates` that sits in `state`, the
    /// oldest `last_used` first. The memory run of `start` uses it for the
    /// `Idle` sessions at both lines and for the `AwaitingResults`
    /// sessions at the hard line; a `Turning` session is never returned
    /// (04-04-session-lifecycle.md, "Eviction order").
    ///
    /// * `candidates` - the live handles of one scope (a key, or all).
    /// * `state` - the state the victim must sit in.
    fn eviction_candidate_in_state(
        candidates: &[Arc<SessionHandle>],
        state: SessionState,
    ) -> Option<Arc<SessionHandle>> {
        candidates
            .iter()
            .filter(|handle| *handle.state.borrow() == state)
            .min_by_key(|handle| {
                *handle
                    .last_used
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            })
            .cloned()
    }

    /// Close one victim and take it out of the registry AT ONCE: the count
    /// of the next start must see the eviction, also before the victim's
    /// loop has processed the close (its own remove later is a no-op). The
    /// loop of the victim writes the `session evict sess=<id8>
    /// reason=<reason>` line when it processes the close; an eviction that
    /// raced into a turn is deferred there until the turn ends.
    ///
    /// * `victim` - the session to evict.
    /// * `reason` - the text of the `reason=` field (`cap`, `memory`).
    fn evict(&self, victim: &Arc<SessionHandle>, reason: &'static str) {
        victim.close(CloseReason::Evicted(reason));
        self.lock().remove(&victim.id);
    }

    /// Evict one victim for the memory line and wait for the end of its
    /// loop: the kernel updates `anon` a little after the exit, so the run
    /// waits before it reads again. The wait polls `is_alive` every 20 ms
    /// and ends at two seconds at the latest — an eviction that raced into
    /// a turn is deferred by the loop until the turn ends, and the run
    /// goes on at the bound. The waits are `tokio::time::sleep` awaits:
    /// the loop of the victim is polled while the run waits, so a healthy
    /// victim reaches `Closing` within the first polls, and the runtime
    /// serves its other tasks the whole time.
    ///
    /// * `victim` - the session to evict.
    async fn evict_for_memory(&self, victim: &Arc<SessionHandle>) {
        self.evict(victim, "memory");
        let deadline = Instant::now() + Duration::from_secs(2);
        while victim.is_alive() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The admission run of the memory line (2.5.2): read the counters,
    /// evict `Idle` sessions — over all live sessions of all credentials,
    /// the oldest `last_used` first — while a line holds, and refuse the
    /// new session when a line stays. The readings ride through `read`:
    /// production passes a closure over `memory::read_memory`, a unit test
    /// passes one that scripts the readings. The rules are the ones of
    /// 04-05-capacity.md, "Admission rule for a new live session":
    ///
    /// * `Admit` at the first reading: no line, the session starts.
    /// * `SoftLine` or `HardLine`: evict one `Idle` session, read again
    ///   100 ms after its end (the kernel updates `anon` a little after
    ///   the exit), and stop at `Admit` or when no `Idle` session is left.
    /// * `Admit` after at least one eviction: the `memory ... action=evict`
    ///   line, and the session starts.
    /// * `SoftLine` with no `Idle` session left: the `action=flat` line,
    ///   and `Err(StartError::Memory)` — the request of the route runs in
    ///   flat mode.
    /// * `HardLine` with no `Idle` session left: evict every
    ///   `AwaitingResults` session (the oldest `last_used` first), the
    ///   `action=reject` line, and `Err(StartError::Memory)`. A `Turning`
    ///   session is never evicted (04-04, "Eviction order").
    /// * A read error at any point: no line, no refusal — the memory line
    ///   is off (04-05, "A file is not readable: same"), the caps alone
    ///   limit the sessions, and the session starts.
    ///
    /// * `read` - the closure that produces one reading per call.
    /// * `reserve_bytes` - `PROXY_SESSION_MEMORY_RESERVE_MIB` in bytes.
    ///
    /// Returns `Err(StartError::Memory)` when the last reading sat at a
    /// line with no evictable session left; `Ok(())` when the session
    /// starts. The run awaits its waits: the eviction poll and the settle
    /// are `tokio::time::sleep` awaits, so the runtime serves its other
    /// tasks while a start runs its admission.
    async fn admission_run(
        &self,
        mut read: impl FnMut() -> io::Result<MemoryStats>,
        reserve_bytes: u64,
    ) -> Result<(), StartError> {
        let mut stats = match read() {
            Ok(stats) => stats,
            // The line is off: no warning here — the boot check wrote the
            // one warning of the start (04-09).
            Err(_) => return Ok(()),
        };
        let mut evicted = false;
        loop {
            match memory::admit(&stats, reserve_bytes) {
                Admission::Admit => {
                    if evicted {
                        memory::log_memory_line(&stats, self.len(), "evict");
                    }
                    return Ok(());
                }
                Admission::SoftLine | Admission::HardLine => {
                    // The oldest `Idle` session of any credential is the
                    // next victim; without one, the last reading decides.
                    let Some(victim) = Self::eviction_candidate_in_state(
                        &self.live_sessions(),
                        SessionState::Idle,
                    ) else {
                        return Err(self.refuse_at_line(&stats, reserve_bytes).await);
                    };
                    self.evict_for_memory(&victim).await;
                    evicted = true;
                    // The kernel updates `anon` a little after the exit of
                    // the process: the wait gives it the moment.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    stats = match read() {
                        Ok(next) => next,
                        // A read error after evictions: no line, no
                        // refusal — the session starts (04-05).
                        Err(_) => return Ok(()),
                    };
                }
            }
        }
    }

    /// The refusal at a line, when no `Idle` session is left: the last
    /// reading decides (04-05, "Admission rule"). At the hard line the
    /// proxy is the process that must survive, so the sessions that expect
    /// results are evicted too — the oldest `last_used` first — and the
    /// line logs `reject`; at the soft line it logs `flat`. The action is
    /// `reject` also when the run evicted sessions.
    ///
    /// * `stats` - the last reading of the run.
    /// * `reserve_bytes` - the reserve, for the verdict of the reading.
    ///
    /// Returns `StartError::Memory`; the route maps it to the flat
    /// fallback of the request.
    async fn refuse_at_line(&self, stats: &MemoryStats, reserve_bytes: u64) -> StartError {
        if memory::admit(stats, reserve_bytes) == Admission::HardLine {
            while let Some(victim) = Self::eviction_candidate_in_state(
                &self.live_sessions(),
                SessionState::AwaitingResults,
            ) {
                self.evict_for_memory(&victim).await;
            }
            memory::log_memory_line(stats, self.len(), "reject");
        } else {
            memory::log_memory_line(stats, self.len(), "flat");
        }
        StartError::Memory
    }

    /// Start one live session: sweep the dead entries, apply the caps
    /// (evicting one idle session when a cap is reached), run the
    /// admission rule of the memory line against the counters of the
    /// cgroup root (evicting idle sessions at a line, refusing the new
    /// session when a line stays), bind the socket of the session, start
    /// the socket task of the relay channel, start the CLI with the relay
    /// server in `--mcp-config`, build the handle, and spawn the loop task
    /// that writes the first user line. The token rides into the CLI
    /// environment once; the session keeps no copy. The start awaits the
    /// admission run — its eviction waits are `tokio::time::sleep`
    /// awaits, and the whole start is serialized by the async start lock,
    /// so the runtime serves its other tasks while a start runs.
    ///
    /// * `config` - the service configuration, for the state directory, the
    ///   CLI binary, the shim path, the turn limit and the session limits.
    /// * `credential` - the credential of the request: its home directory
    ///   becomes the CLI's, its quota record gets the events.
    /// * `token` - the subscription token of the request.
    /// * `pins` - the model, the system prompt and the tools the session
    ///   fixes at start.
    /// * `system` - the system prompt composed with the LIVE tool
    ///   instruction block; the caller composes it.
    /// * `tools` - the relay view of the request's tools.
    /// * `hint` - the session header value of the request, when it sent
    ///   one. The log never holds the value.
    /// * `first_user_line` - the first user turn as one JSON line.
    /// * `first_messages` - the messages of the first request; their
    ///   hashes are recorded in the transcript before the handle enters
    ///   the registry, so a concurrent request never sees a candidate
    ///   whose transcript is missing its own prefix.
    ///
    /// Returns the handle of the session. `Err(StartError::Cap)` means a
    /// cap was reached and no idle session could be evicted;
    /// `Err(StartError::Memory)` means the memory line refused the new
    /// session (the route runs the request flat then); `Err(StartError::
    /// Repeat(handle))` is not a failure — an identical first request
    /// started a session first, and `handle` is that session, which the
    /// route attaches to as a repeat; the other errors ride in
    /// `StartError::Api` (the 502 of the socket, the 503 of a CLI that
    /// could not start).
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        self: Arc<Self>,
        config: &Config,
        credential: Arc<Credential>,
        token: &str,
        pins: Pins,
        system: &str,
        tools: Arc<RelayTools>,
        hint: Option<String>,
        first_user_line: &str,
        first_messages: &[Message],
    ) -> Result<Arc<SessionHandle>, StartError> {
        // The caps come first (2.4.2), before anything of the session
        // exists: an eviction or a refusal must not leave a socket file
        // behind. The cap per credential is checked before the global cap.
        // The start lock makes the sweep, the cap checks, the admission
        // run and the insert one critical section; it is the async mutex,
        // because the admission run awaits below.
        let start_lock = self.start_lock.lock().await;
        // The housekeeping of the dead entries (2.1.1): a loop that ended
        // in a panic leaves its registry entry, and the counts below must
        // not see it. The sweep runs inside the start lock.
        self.sweep();
        // The race of two identical first requests (the probe race0): the
        // candidate selection of the route runs outside the start lock, so
        // two copies of one first request can each find no candidate and
        // both reach `start`. Inside the lock, a live session of the
        // credential that pins the same pins and runs (or stores) the
        // hashes of this first request IS the session of the twin request:
        // this start returns its handle (`StartError::Repeat` — not a
        // failure), and the route attaches to it as a repeat. The check
        // sits before the caps: a repeat opens no session, so it must not
        // evict one for the slot it does not take.
        let first_request = matching::message_hashes(first_messages);
        for handle in self.by_key(&credential.key) {
            if handle.pins != pins {
                continue;
            }
            let running = handle
                .running_request
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let stored = handle
                .stored_request
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let repeats = running.as_deref() == Some(first_request.as_slice())
                || stored.as_deref() == Some(first_request.as_slice());
            drop(running);
            drop(stored);
            if repeats {
                return Err(StartError::Repeat(handle));
            }
        }
        let sessions_of_key = self.by_key(&credential.key);
        if sessions_of_key.len() >= config.session_max_per_credential {
            let Some(victim) = Self::eviction_candidate(&sessions_of_key) else {
                return Err(StartError::Cap);
            };
            self.evict(&victim, "cap");
        }
        let all_sessions = self.live_sessions();
        if all_sessions.len() >= config.session_max_global {
            let Some(victim) = Self::eviction_candidate(&all_sessions) else {
                return Err(StartError::Cap);
            };
            self.evict(&victim, "cap");
        }
        // The admission run of the memory line (2.5.2): it sits after the
        // caps, inside the start lock, and before anything of the session
        // is built — a refusal must leave nothing behind. The readings
        // come from the cgroup root of the registry through the closure;
        // the run awaits its waits, and the map lock is never held across
        // them (every section that holds it is a short synchronous one).
        let root = self.cgroup_root.clone();
        let reserve_bytes = config
            .session_memory_reserve_mib
            .saturating_mul(1024 * 1024);
        self.admission_run(|| memory::read_memory(&root), reserve_bytes)
            .await?;
        // The id: a UUID v4 as 32 hex characters. The socket of the session
        // carries the id as its file name.
        let id = Uuid::new_v4().simple().to_string();
        // The system prompt argument is built before the socket is bound: a
        // failed temporary file must not leave a socket file behind.
        let system_arg = cli::system_prompt_arg(system).map_err(|error| {
            StartError::Api(ApiError::Upstream(format!(
                "the system prompt file failed: {error}"
            )))
        })?;
        let directory = relay::socket_dir(&config.state_dir, &credential.key)
            .map_err(|error| StartError::Api(ApiError::Upstream(error)))?;
        let socket_path = directory.join(format!("{id}.sock"));
        // The path may use at most 107 bytes (the kernel buffer holds 108
        // including the final NUL). `socket_dir` already picked a directory
        // whose longest path fits; the check makes the invariant local.
        if socket_path.as_os_str().len() > 107 {
            return Err(StartError::Api(ApiError::Upstream(format!(
                "the socket path is too long for a Unix socket: {}",
                socket_path.display()
            ))));
        }
        // The proxy binds the socket before it starts the CLI, so the shim
        // of the CLI finds it. A failed bind is the 502 of the contract.
        let listener = match shim::bind_socket(&socket_path) {
            Ok(listener) => listener,
            Err(error) => {
                tracing::error!("the relay socket could not bind: {error}");
                return Err(StartError::Api(ApiError::Upstream(format!(
                    "the relay socket could not bind: {error}"
                ))));
            }
        };
        // The relay channel: two channel pairs carry the two directions
        // between the loop and the socket task. The calls of the shim ride
        // on `sock_calls_tx` into the loop (`sock_calls_rx`); the answers
        // of the loop ride on `answers_tx` back to the socket task, which
        // writes them to the shim. The task starts before the CLI: the
        // shim of the CLI connects at the start of the CLI, and a connect
        // to a bound socket succeeds even before the first accept.
        let (sock_calls_tx, sock_calls_rx) = mpsc::channel(64);
        let (answers_tx, answers_rx) = mpsc::channel(64);
        let socket_task = SocketTask(Arc::new(Mutex::new(Some(relay::serve_session_socket(
            listener,
            Arc::clone(&tools),
            sock_calls_tx,
            answers_rx,
        )))));
        let mcp_config =
            relay::mcp_config_json(&config.relay_bin, &socket_path.display().to_string());
        let argv = cli::build_argv(&config.claude_bin, &pins.model, &system_arg, &mcp_config);
        let env = cli::build_env(
            std::env::vars_os(),
            &credential.paths.home.display().to_string(),
            token,
        );
        let spawn = CliSpawnConfig {
            argv,
            env,
            oom_score_adj: cli::CLI_OOM_SCORE_ADJ,
            timeout_secs: config.subprocess_timeout_secs,
        };
        let process = match cli::CliProcess::start(&spawn) {
            Ok(process) => process,
            Err(error) => {
                // The socket task holds the listener: it ends here, before
                // the socket file is removed, so a later session of the
                // same credential can bind the path again.
                socket_task.abort();
                // The socket file would leak: the loop task does not exist
                // to remove it, so it goes here.
                let _ = std::fs::remove_file(&socket_path);
                return Err(StartError::Api(ApiError::CliUnavailable(error.to_string())));
            }
        };
        let had_hint = hint.is_some();
        let (state_tx, _) = watch::channel(SessionState::Starting);
        // The command channel is unbounded: `close` is a `send` on it, so
        // a close can never be lost to a full channel — `evict` removes the
        // registry entry at once, and a lost close would leave the session
        // alive outside the registry. The commands are one per request,
        // so an unbounded queue costs nothing.
        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        let (calls_tx, calls_rx) = mpsc::channel(64);
        let attached = AttachedRequests::new();
        let (first_tx, first_rx) = oneshot::channel();
        // `first_request` was computed above the caps for the repeat race
        // check; the hashes ride into the handle's transcript and into the
        // turn context of the first turn (D33).
        let handle = Arc::new(SessionHandle {
            id: id.clone(),
            key: credential.key.clone(),
            hint: RwLock::new(hint),
            pins,
            state: state_tx,
            // The transcript starts with the first request: the hashes go
            // in before the handle enters the registry, so the candidate
            // selection never sees the session without its own prefix.
            transcript: RwLock::new(first_request.clone()),
            parts: RwLock::new(first_messages.iter().map(matching::message_parts).collect()),
            expected: RwLock::new(Vec::new()),
            commands: commands_tx,
            relay_calls: calls_tx,
            attached,
            born: Instant::now(),
            last_used: RwLock::new(Instant::now()),
            awaiting_since: RwLock::new(None),
            last_turn_ended: RwLock::new(None),
            turns: AtomicU32::new(0),
            last_report: RwLock::new(None),
            // The running request of the first turn (D33) is already the
            // first request: the loop's `begin_first_turn` sets it again,
            // but the twin check of `start` runs between the insert and
            // the first poll of the loop, and a twin request must find it
            // from the moment the handle is in the registry.
            running_request: RwLock::new(Some(first_request.clone())),
            stored_request: RwLock::new(None),
            #[cfg(test)]
            socket_task: socket_task.clone(),
            first_reply: Mutex::new(Some(first_rx)),
        });
        self.lock().insert(id.clone(), Arc::clone(&handle));
        // The critical section of the cap check and the insert ends here.
        drop(start_lock);
        tracing::info!(
            "session open sess={} cred={} hint={}",
            &id[..8],
            credential.key,
            if had_hint { "yes" } else { "no" }
        );
        // The loop task owns the process, the socket task and the system
        // prompt argument (the temporary file of a long prompt must exist
        // for the whole life of the CLI). The listener lives inside the
        // socket task; the loop aborts the task at every end of the
        // session, which closes the listener with it.
        let registry = Arc::clone(&self);
        let attached_rx = handle.attached.subscribe();
        let loop_handle = Arc::clone(&handle);
        let first_line = first_user_line.to_string();
        // The limits are copied out before the spawn: the closure must not
        // capture the `&Config` of the method body.
        let turn_timeout_secs = config.subprocess_timeout_secs;
        let abort_grace_secs = config.session_abort_grace_secs;
        let idle_ttl_secs = config.session_idle_ttl_secs;
        let held_ttl_secs = config.session_held_ttl_secs;
        let max_age_secs = config.session_max_age_secs;
        tokio::spawn(async move {
            let session = SessionLoop {
                handle: loop_handle,
                registry,
                credential,
                tools,
                process: Some(process),
                tracker: ResponseTracker::new(),
                commands_rx,
                calls_rx: Some(calls_rx),
                attached_rx,
                sock_calls_rx: Some(sock_calls_rx),
                answers_tx,
                socket_task,
                socket_file: SocketFile(socket_path),
                system_arg,
                turn_timeout_secs,
                abort_grace_secs,
                idle_ttl_secs,
                held_ttl_secs,
                max_age_secs,
                state: SessionState::Starting,
                init_seen: false,
                in_flight: None,
                pending_response: None,
                pending_end_signal: None,
                last_continuation: None,
                continuations: HashSet::new(),
                compact_pending: false,
                denied_pending: false,
                turn_response_delivered: false,
                exchange: None,
                stored_result_ids: HashSet::new(),
                pending_calls: Vec::new(),
                held_calls: Vec::new(),
                exchange_answered: false,
                pending_close: None,
                run_rate_limit: None,
                limit_rejected: false,
                limit_turn_failed: false,
                last_assistant_was_notice: false,
                last_total: 0.0,
                turn_timer: None,
                grace_deadline: None,
                pending_write_line: None,
                write_done: None,
                write_stop: None,
            };
            session.run(&first_line, first_tx, first_request).await;
        });
        Ok(handle)
    }

    /// Send `Close` to every live session (the shutdown of the proxy).
    /// A loop that already ended cannot receive the close; the send to it
    /// fails and is ignored.
    ///
    /// * `reason` - why the sessions end; it goes to each session's log
    ///   line.
    pub fn close_all(&self, reason: CloseReason) {
        for handle in self.lock().values() {
            handle.close(reason.clone());
        }
    }

    /// The number of live sessions in the state `AwaitingResults`, for the
    /// `awaiting_results` field of `/health`.
    pub fn count_awaiting_results(&self) -> usize {
        self.lock()
            .values()
            .filter(|handle| {
                handle.is_alive() && *handle.state.borrow() == SessionState::AwaitingResults
            })
            .count()
    }
}

/// Remove every stale `*.sock` file below `<STATE_DIR>/creds/*/run/` and
/// below the short directory of `relay::socket_dir` (D26) when that
/// directory is in use. The route calls this once at boot, not per request:
/// the watchdog exit of the proxy can leave the socket file of a request
/// that was in flight, and a stale file would keep a fresh bind from the
/// same path.
///
/// * `config` - the service configuration, for the state directory.
///
/// Returns the number of files removed. A missing credentials root is no
/// error: nothing was ever written there.
pub fn cleanup_stale_sockets(config: &Config) -> io::Result<usize> {
    let mut removed = 0usize;
    let entries = match std::fs::read_dir(config.creds_root()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    for entry in entries.filter_map(|entry| entry.ok()) {
        if !entry.path().is_dir() {
            continue;
        }
        let key = entry.file_name().to_string_lossy().into_owned();
        removed += remove_sock_files(&config.credential_dir(&key).join("run"))?;
        // D26: when the sockets of this credential live in the short
        // directory below the temp directory, its stale sockets go too.
        let directory = relay::socket_dir(&config.state_dir, &key).map_err(io::Error::other)?;
        let below_state = config.credential_dir(&key).join("run");
        if directory != below_state {
            removed += remove_sock_files(&directory)?;
        }
    }
    Ok(removed)
}

/// Remove the `*.sock` files of one directory, counted. A missing directory
/// holds nothing.
///
/// * `directory` - the directory to clean.
fn remove_sock_files(directory: &std::path::Path) -> io::Result<usize> {
    let mut removed = 0usize;
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    for entry in entries.filter_map(|entry| entry.ok()) {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "sock")
        {
            std::fs::remove_file(&path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// The relay calls of a response: the `tool_use` blocks whose name carries
/// the relay prefix, in block order. Computed from the blocks before the
/// translation, because the translation rewrites the names to the caller's.
///
/// * `blocks` - the content blocks of a completed model response.
fn expected_calls(blocks: &[Value]) -> Vec<ExpectedCall> {
    blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter(|block| {
            block
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.starts_with(relay::RELAY_PREFIX))
        })
        .map(|block| ExpectedCall {
            tool_use_id: block
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            sanitized_name: block
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .strip_prefix(relay::RELAY_PREFIX)
                .unwrap_or_default()
                .to_string(),
            canonical_input: matching::canonical_json(block.get("input").unwrap_or(&json!({}))),
        })
        .collect()
}

/// The stdin line of a new user continuation: the content blocks of the
/// request's new user messages join into ONE user turn (D6), with
/// `parent_tool_use_id` null, as the CLI protocol fixes.
///
/// * `blocks` - the content blocks of the tail (`TailShape::NewUser`).
fn new_user_line(blocks: &[Value]) -> String {
    json!({
        "type": "user",
        "message": { "role": "user", "content": blocks },
        "parent_tool_use_id": Value::Null,
    })
    .to_string()
}

/// The socket file of a session. Its `Drop` removes the file — also when
/// the loop task panics and the runtime unwinds the loop: without the
/// guard, a stale `*.sock` file would keep the next session of the same
/// credential from binding its socket.
///
/// Rust concept: `Drop` again — the cleanup hangs on the end of the value,
/// not on a line of code the happy path must reach.
struct SocketFile(PathBuf);

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The accept task of the session socket. The task owns the listener of
/// the session; its `Drop` aborts the task, so the listener closes with
/// the session — also when the loop panics and the runtime unwinds it,
/// where an explicit abort never runs and a detached task would hold the
/// bound socket for the life of the process. Aborting a task that already
/// finished does nothing, so the explicit abort in `shutdown`, this guard
/// and a test-side abort do not get into each other's way.
///
/// The raw `JoinHandle` sits in an `Arc` behind a mutex: a `JoinHandle`
/// cannot be cloned, and the handle of the session needs one in the tests
/// to end the task by hand.
#[derive(Clone)]
pub(crate) struct SocketTask(Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>);

impl SocketTask {
    /// Abort the accept task. The take makes a second abort a no-op.
    fn abort(&self) {
        if let Some(task) = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

impl Drop for SocketTask {
    fn drop(&mut self) {
        self.abort();
    }
}

/// What the write task does with the process when the session ends while a
/// stdin write waits. The turn end interrupts (SIGINT, then SIGKILL after
/// the grace); every other end stops the group at once.
#[derive(Debug, Clone, Copy)]
enum StopKind {
    Interrupt,
    Kill,
}

/// Write one stdin line without holding the loop hostage: the process goes
/// to a short task that writes the line (however long the CLI takes to
/// read it) and hands the process back. The loop keeps `done` and learns
/// of the end; while the write waits, the loop runs without the process —
/// no stdout arm, but every timer, command and relay call. The session
/// ends the wait through `stop`, and the write task ends the process with
/// the asked kind.
///
/// * `process` - the CLI process, taken out of the loop.
/// * `line` - the stdin line to write.
/// * `stop` - the receiver of the end kind, when the session ends first.
///
/// Returns the receiver of `(process, write result)`; an error means the
/// task was stopped (the session is ending anyway) or died.
fn spawn_write(
    process: CliProcess,
    line: String,
    stop: oneshot::Receiver<StopKind>,
) -> oneshot::Receiver<(CliProcess, io::Result<()>)> {
    let (done_tx, done_rx) = oneshot::channel();
    tokio::spawn(async move {
        let mut process = process;
        tokio::select! {
            result = process.write_line(&line) => {
                // The write landed (or the pipe broke): the loop gets the
                // process back and reads the exit when the pipe broke.
                let _ = done_tx.send((process, result));
            }
            kind = stop => {
                match kind {
                    // The turn limit or the grace time ended: SIGINT first.
                    Ok(StopKind::Interrupt) => {
                        process.interrupt_and_stop(cli::TURN_INTERRUPT_GRACE_SECS).await;
                    }
                    // Every other end of the session: SIGKILL to the group.
                    _ => process.stop().await,
                }
                // The loop is shutting down; the process is not handed back.
            }
        }
    });
    done_rx
}

/// The turn context of the session loop: the continuation the turn answers,
/// the hashes of the whole request of the turn (D33), the requests that
/// wait for its outcome, and whether the response already went out.
struct TurnContext {
    /// The hash of the accepted continuation (`matching::tail_hash`). The
    /// first turn's continuation is the empty tail: the loop never sees the
    /// first request's messages (the caller records them), and a repeated
    /// first request leaves an empty tail.
    hash: MessageHash,
    /// The hashes of the whole request of the turn (D33): the transcript as
    /// it was at the acceptance, followed by the tail's hashes — exactly
    /// what the route saw when it selected this session. A repeated request
    /// with these hashes joins the turn.
    request: Vec<MessageHash>,
    /// The one-shot senders of the requests that wait for the outcome. The
    /// repeated request joins them instead of starting a second CLI turn.
    waiters: Vec<oneshot::Sender<TurnOutcome>>,
    /// True once the response went to the waiters. A delivered turn does
    /// not start the grace timer when its last request goes away.
    delivered: bool,
    /// True while the turn is the corrective turn of an empty reply. Its
    /// exchange stays out of the transcript, and a second empty answer
    /// sends `RunFlat` (D29).
    corrective: bool,
}

/// The timer of one request turn: the turn limit of the contract runs from
/// the continuation to the response.
#[derive(Clone, Copy)]
struct TurnTimer {
    /// The moment the turn started, for the duration of a failure detail.
    started: Instant,
    /// The deadline (`PROXY_SUBPROCESS_TIMEOUT` from the start).
    deadline: tokio::time::Instant,
}

/// The state of the session loop: the actor that owns the CLI process, the
/// response tracker and the turn context. Everything else sees the session
/// only through the `SessionHandle`.
struct SessionLoop {
    handle: Arc<SessionHandle>,
    registry: Arc<SessionRegistry>,
    credential: Arc<Credential>,
    tools: Arc<RelayTools>,
    /// The CLI process. `None` while a stdin write waits in the write task
    /// (`write_done` is `Some` then): the invariant is that the process is
    /// owned exactly when no write is in flight.
    process: Option<CliProcess>,
    tracker: ResponseTracker,
    /// The command channel of the handlers (unbounded: a close must never
    /// be lost to a full channel — see `SessionHandle::commands`).
    commands_rx: mpsc::UnboundedReceiver<SessionCommand>,
    calls_rx: Option<mpsc::Receiver<shim::RelayCall>>,
    attached_rx: watch::Receiver<usize>,
    /// The calls of the shim: the socket task forwards every `tools/call`
    /// of the CLI here. The loop reads it as a source next to `calls_rx`
    /// (the handle's channel, which the tests use).
    sock_calls_rx: Option<mpsc::Receiver<shim::RelayCall>>,
    /// The answers of the loop, back to the socket task: one pair of the
    /// call's JSON-RPC id and the complete answer line. This is the second
    /// direction of the relay channel between the loop and the task.
    answers_tx: mpsc::Sender<(Value, String)>,
    /// The accept task of the session socket; it holds the listener, and
    /// the loop aborts it at every end of the session (the guard also
    /// aborts on a panic of the loop).
    socket_task: SocketTask,
    /// The socket file; its `Drop` removes it, also on a panic.
    socket_file: SocketFile,
    /// The system prompt argument. A long prompt rides in a temporary file
    /// that must exist while the CLI runs, so the loop holds it.
    system_arg: cli::SystemPromptArg,
    turn_timeout_secs: u64,
    abort_grace_secs: u64,
    /// The idle time of a session (`PROXY_SESSION_IDLE_TTL`), copied out
    /// of the configuration.
    idle_ttl_secs: u64,
    /// The held time of a session (`PROXY_SESSION_HELD_TTL`), copied out
    /// of the configuration.
    held_ttl_secs: u64,
    /// The maximum age of a session (`PROXY_SESSION_MAX_AGE`), copied out
    /// of the configuration.
    max_age_secs: u64,
    /// The state, mirrored from the handle's watch channel on every change.
    state: SessionState,
    /// Whether the CLI wrote its `system/init` event. The check of the
    /// event itself (D3) sees only the event that arrives; a CLI that
    /// writes no init at all would pass it silently, so the first
    /// completion of a model response and the `result` event check this
    /// flag too (04-03, "The `system/init` check"; 04-04, "Death of the
    /// process", row 3). A live session always has tools, so the check
    /// runs for every session of this loop.
    init_seen: bool,
    /// The turn that runs, when one does.
    in_flight: Option<TurnContext>,
    /// A complete response without relay calls, waiting for the `result`
    /// event that ends the CLI turn.
    pending_response: Option<Value>,
    /// The end signal that completed the response in `pending_response`;
    /// the report of the turn carries it.
    pending_end_signal: Option<cli::EndSignal>,
    /// The hash of the last accepted continuation and its response: the
    /// repeated request gets the stored response instead of a second turn.
    last_continuation: Option<(MessageHash, Value)>,
    /// The hashes of all accepted continuations, oldest first. A tail that
    /// matches an older one is a replay: it runs flat and leaves the
    /// session alone.
    continuations: HashSet<MessageHash>,
    /// A `compact_boundary` was seen: the session ends after the response
    /// of the turn went out.
    compact_pending: bool,
    /// A denial was seen while the response was not yet out: the session
    /// ends when the response of the same event goes out.
    denied_pending: bool,
    /// True once the response of the current turn went to the waiters.
    turn_response_delivered: bool,
    /// The exchange of the last response with relay calls: the expected
    /// calls, the result buffer and the match state. `None` while no
    /// response with relay calls is open — a `tools/call` then waits in
    /// `pending_calls` for the response to complete.
    exchange: Option<relay::RelayExchange>,
    /// The `tool_use` ids the exchange holds results for. `RelayExchange`
    /// has no query for one id, so the loop keeps the set next to it: a
    /// `DeniedCall` whose every id is in the set is the echo of a
    /// delivery, not a denial.
    stored_result_ids: HashSet<String>,
    /// The `tools/call`s that arrived before the response completed. The
    /// exchange of that response re-feeds them when it is built.
    pending_calls: Vec<shim::RelayCall>,
    /// The `tools/call`s that hold a claimed expected call but wait for
    /// its result. The stored results re-feed them.
    held_calls: Vec<shim::RelayCall>,
    /// Whether the tool results of the open exchange's response were
    /// accepted (rule 7 of the result buffer). A `tools/call` that
    /// matches NO block of the answered exchange belongs to the NEXT
    /// model response the CLI produces in its continuing turn — judging
    /// it `Late` is how a chained tool task lost its session at every
    /// step. With the flag set, `answer_call` parks such a call in
    /// `pending_calls` until the next exchange is built, which re-feeds
    /// it against its own response. A call that still matches an
    /// unmatched block of the answered exchange is served by it (the
    /// matching rule works for dispatch one call at a time). Cleared when
    /// the next exchange is created.
    exchange_answered: bool,
    /// A close that arrived while a turn was in flight (the eviction of a
    /// session that raced into a turn, the maximum age of a turning
    /// session): it fires when the turn ends, so the waiter gets its
    /// response.
    pending_close: Option<CloseReason>,
    /// The `rate_limit_info` of the last `rate_limit_event` of the turn,
    /// for the failure classification.
    run_rate_limit: Option<Value>,
    /// A rejected limit signal was seen in this turn: the
    /// `rate_limit_info` was rejected (`rate_limit_rejected`, the rule of
    /// the flat classifier), or an `assistant` event carried
    /// `is_api_error_message` — the synthetic notice of an exhausted
    /// subscription, never a model answer. The response of such a turn is
    /// held back and the turn is classified at the exit of the CLI, as the
    /// flat runner classifies a run (04-04, "Fallback reasons"; the local
    /// check of 2026-12-17). Cleared at every accepted turn.
    limit_rejected: bool,
    /// The CLI process of the session was ended by the proxy for a
    /// flagged turn whose `result` event said the turn failed (`is_error`,
    /// or `terminal_reason` `api_error`): in live mode no exit would ever
    /// come on its own (the CLI stays alive with stdin open), so the exit
    /// that classifies the turn is the one the proxy made. The
    /// classification goes to the waiters as the failure of the turn —
    /// the 429 of a limit, the 502 `upstream_error` of another API error —
    /// and never as a fallback. Cleared at every accepted turn.
    limit_turn_failed: bool,
    /// Whether the last `assistant` event of the turn carried
    /// `is_api_error_message` — the synthetic notice of an exhausted
    /// subscription or an API error, never a model answer. The `result`
    /// event of the turn does not always name the failure (a CLI that
    /// leaves `is_error` out), so the notice itself must hold the
    /// classification: with this flag the result event of a flagged turn
    /// ends the process even when the result says nothing, and the notice
    /// is classified instead of delivered. Set where the events are fed;
    /// cleared at every accepted turn.
    last_assistant_was_notice: bool,
    /// The running cost total of the process, for `ingest_event`.
    last_total: f64,
    /// The timer of the turn in flight, when one is in flight.
    turn_timer: Option<TurnTimer>,
    /// The deadline of the grace timer of "Caller gone", when it runs.
    grace_deadline: Option<tokio::time::Instant>,
    /// The stdin line that waits to be written (a first turn, a
    /// continuation, or the corrective turn): the loop starts it as a
    /// write task at the top of the next iteration, so a CLI that does not
    /// read stdin cannot wedge the actor.
    pending_write_line: Option<String>,
    /// The receiver of the write task, when one runs. `Some` exactly when
    /// the process is out.
    write_done: Option<oneshot::Receiver<(CliProcess, io::Result<()>)>>,
    /// The stop sender of the write task, consumed by an end of the
    /// session that fires while the write waits.
    write_stop: Option<oneshot::Sender<StopKind>>,
}

impl SessionLoop {
    /// The first 8 characters of the session id, as the log lines show it.
    fn id8(&self) -> &str {
        &self.handle.id[..8]
    }

    /// Mirror the state into the loop and into the handle's watch channel.
    /// The moment the state enters `AwaitingResults` is the start of the
    /// held time; it is cleared when the state leaves it again.
    ///
    /// * `state` - the state the session entered.
    fn set_state(&mut self, state: SessionState) {
        if state == SessionState::AwaitingResults && self.state != SessionState::AwaitingResults {
            *self
                .handle
                .awaiting_since
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
        } else if state != SessionState::AwaitingResults
            && self.state == SessionState::AwaitingResults
        {
            *self
                .handle
                .awaiting_since
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
        self.state = state.clone();
        self.handle.state.send_replace(state);
    }

    /// Whether the handle carries a session header value (`hint=<yes|no>`).
    /// The value itself never reaches a log line.
    fn hint_flag(&self) -> &'static str {
        if self
            .handle
            .hint
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
        {
            "yes"
        } else {
            "no"
        }
    }

    /// Store the session header value of an accepted request on the
    /// handle: the plan defines the hint as the value of the header of the
    /// latest ACCEPTED request, so a refused request must not overwrite
    /// it, and an accepted request without a header clears it. The
    /// `hint=<yes|no>` of the log lines reads this value; the value itself
    /// never reaches a line.
    ///
    /// * `hint` - the header value of the accepted request, or `None`.
    fn store_hint(&self, hint: Option<String>) {
        *self
            .handle
            .hint
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hint;
    }

    /// Publish the response of the turn and wake the waiters last. The
    /// expected calls, the transcript, the stored continuation and its
    /// request (D33), the report and the state go out first: a handler
    /// that wakes on its one-shot reads a published state, also on the
    /// multi-thread runtime.
    ///
    /// * `message` - the response as the caller receives it.
    /// * `expected` - the relay calls the session waits for; `None` leaves
    ///   the list as it is.
    /// * `turn` - the turn context, taken out of the loop before this
    ///   call: its hash is the stored continuation, its request the stored
    ///   request of D33.
    /// * `state` - the state the session enters with the response.
    /// * `waiters` - the one-shot senders of the turn, taken out of the
    ///   turn context before this call.
    /// * `end_signal` - the signal that ended the model response, for the
    ///   report.
    fn publish_response(
        &mut self,
        message: &Value,
        expected: Option<Vec<ExpectedCall>>,
        turn: TurnContext,
        state: SessionState,
        waiters: Vec<oneshot::Sender<TurnOutcome>>,
        end_signal: Option<cli::EndSignal>,
    ) {
        // The duration of the turn runs from the accepted continuation (or
        // the start of the session, for the first turn) to the outcome.
        // The timer is read before it is cleared below.
        let duration_secs = self.turn_timer.as_ref().map_or_else(
            || self.handle.born.elapsed().as_secs_f64(),
            |timer| timer.started.elapsed().as_secs_f64(),
        );
        let relay_calls = expected.as_ref().map_or(0, |calls| calls.len());
        if let Some(expected) = expected {
            *self
                .handle
                .expected
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = expected;
        }
        self.record_assistant(message);
        self.last_continuation = Some((turn.hash, message.clone()));
        *self
            .handle
            .stored_request
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(turn.request);
        // The turn ends with the response: the running request is gone;
        // the repeat of this request now finds the stored request.
        *self
            .handle
            .running_request
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.turn_response_delivered = true;
        self.turn_timer = None;
        *self
            .handle
            .last_report
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(TurnReport {
            usage: self.tracker.usage_totals(),
            duration_secs,
            end_signal,
            relay_calls,
        });
        self.set_state(state);
        // The wake comes last: everything above is published when the first
        // waiter runs.
        for waiter in waiters {
            let _ = waiter.send(TurnOutcome::Response(message.clone()));
        }
    }

    /// Send one failure to every waiter of the turn in flight. A turn
    /// without waiters (a death while the session idles) drops the outcome.
    ///
    /// The session is `Closing` and out of the registry BEFORE the first
    /// waiter runs: every caller of this function ends the loop right
    /// after, and a waiter that the route wakes for a `dead` fallback runs
    /// its one fresh start while this loop is still draining its events —
    /// the cap check of `start` counts the dying session's slot unless it
    /// was released here first. At a cap per credential of 1, 15 of 120
    /// fresh starts under load found the dying session still counted and
    /// ran flat (`session fall back sess=- reason=cap`); with the release
    /// first, the fresh start opens its session. The operations are the
    /// first two of `shutdown`, pulled ahead of the wake; `shutdown` runs
    /// them again harmlessly.
    ///
    /// * `outcome` - the outcome the waiters receive.
    ///
    /// Returns the number of outcomes that were delivered: `dead`,
    /// `timeout` and `oversize` write `session lost` only when no request
    /// waits for the turn (the route writes `session fall back` when one
    /// does).
    fn fail_waiters(&mut self, outcome: TurnOutcome) -> usize {
        self.set_state(SessionState::Closing);
        self.registry.remove(&self.handle.id);
        let mut served = 0;
        if let Some(turn) = self.in_flight.as_mut() {
            for waiter in turn.waiters.drain(..) {
                if waiter.send(outcome.clone()).is_ok() {
                    served += 1;
                }
            }
        }
        served
    }

    /// Add the hash of a response to the transcript, as the caller receives
    /// it: an assistant message with the content of the response. The parts
    /// of the message ride next to the hash.
    ///
    /// * `message` - the response as the caller receives it.
    fn record_assistant(&self, message: &Value) {
        let recorded = Message {
            role: "assistant".to_string(),
            content: message.get("content").cloned().unwrap_or(Value::Null),
        };
        let hash = matching::message_hash(&recorded);
        self.handle
            .transcript
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(hash);
        self.handle
            .parts
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(matching::message_parts(&recorded));
    }

    /// The `session evict` and `session lost` lines of a `Close` command.
    ///
    /// * `reason` - why the session ends.
    fn log_close(&self, reason: &CloseReason) {
        match reason {
            CloseReason::Evicted(_) => {
                tracing::info!(
                    "session evict sess={} reason={}",
                    self.id8(),
                    reason.reason_text()
                );
            }
            _ => {
                tracing::info!(
                    "session lost sess={} reason={}",
                    self.id8(),
                    reason.reason_text()
                );
            }
        }
    }

    /// The end of the session: the state goes to `Closing`, the handle
    /// leaves the registry, the process group is stopped, and the socket
    /// file goes with the `Drop` of its guard (also when the loop panics).
    /// The accept task of the socket ends first — it holds the listener,
    /// and no shim can connect to a session that is closing. The system
    /// prompt argument lives exactly as long as the session and ends here.
    async fn shutdown(mut self) {
        self.socket_task.abort();
        self.set_state(SessionState::Closing);
        self.registry.remove(&self.handle.id);
        self.stop_process().await;
        // Held for the life of the session; they end with it — the socket
        // file through the `Drop` of its guard, the accept task through its
        // own.
        drop(self.system_arg);
        drop(self.socket_file);
    }

    /// End the turn of a live session: SIGINT first, then SIGKILL after
    /// the grace. The process is owned by the loop — or, while a stdin
    /// write waits, by the write task, which receives the interrupt.
    async fn end_turn_process(&mut self) {
        if let Some(process) = self.process.as_mut() {
            process
                .interrupt_and_stop(cli::TURN_INTERRUPT_GRACE_SECS)
                .await;
        } else if let Some(stop) = self.write_stop.take() {
            let _ = stop.send(StopKind::Interrupt);
        }
    }

    /// Stop the process group: SIGKILL, then wait — via the write task
    /// when the process is out (the loop is ending anyway, so the task
    /// does not hand the process back).
    async fn stop_process(&mut self) {
        if let Some(mut process) = self.process.take() {
            process.stop().await;
        } else if let Some(stop) = self.write_stop.take() {
            let _ = stop.send(StopKind::Kill);
        }
    }

    /// Start the stdin line that waits (`pending_write_line`): the process
    /// goes to a write task and comes back through `write_done`. While the
    /// write waits, the loop runs without the process — no stdout arm, but
    /// every timer, command and relay call, so a CLI that does not read
    /// stdin cannot wedge the actor.
    fn start_pending_write(&mut self) {
        let Some(line) = self.pending_write_line.take() else {
            return;
        };
        let Some(process) = self.process.take() else {
            // Unreachable while the invariant holds: a write in flight
            // keeps a turn in flight, so no second line can become pending.
            tracing::warn!("no process for the stdin write");
            return;
        };
        let (stop_tx, stop_rx) = oneshot::channel();
        self.write_stop = Some(stop_tx);
        self.write_done = Some(spawn_write(process, line, stop_rx));
    }

    /// The first turn: stdin stays open, and the turn context starts with
    /// the empty-tail hash and the hashes of the whole first request (D33).
    /// The first line rides through the write task like every stdin line,
    /// bounded by the turn deadline that is armed here. The caller records
    /// the request messages on the handle.
    ///
    /// * `first_user_line` - the first user turn as one JSON line.
    /// * `first_tx` - the one-shot the first outcome rides on.
    /// * `first_request` - the hashes of the whole first request.
    fn begin_first_turn(
        &mut self,
        first_user_line: &str,
        first_tx: oneshot::Sender<TurnOutcome>,
        first_request: Vec<MessageHash>,
    ) {
        let hash = matching::tail_hash(&[]);
        *self
            .handle
            .running_request
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(first_request.clone());
        self.in_flight = Some(TurnContext {
            hash,
            request: first_request,
            waiters: vec![first_tx],
            delivered: false,
            corrective: false,
        });
        self.continuations.insert(hash);
        self.turn_timer = Some(TurnTimer {
            started: Instant::now(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(self.turn_timeout_secs),
        });
        self.handle.turns.fetch_add(1, Ordering::Relaxed);
        // The turn starts here: the state is `Turning` from now on, also
        // while the first line still waits in the write task.
        self.set_state(SessionState::Turning);
        self.pending_write_line = Some(first_user_line.to_string());
    }

    /// The mechanics of an accepted continuation: the continuation messages
    /// ride into the transcript, the expected calls are cleared, the time
    /// and the turn count are recorded, the buffers and the tracker are cut
    /// to the new turn, and the deadline starts.
    ///
    /// * `tail` - the accepted continuation messages.
    /// * `reply` - the one-shot of the request that started the turn.
    /// * `hash` - the hash of the continuation.
    /// * `kind` - `tool_results` or `user`, for the `session continue` line.
    fn accept(
        &mut self,
        tail: &[Message],
        reply: oneshot::Sender<TurnOutcome>,
        hash: MessageHash,
        kind: &str,
    ) {
        let hashes = matching::message_hashes(tail);
        let tail_parts = tail.iter().map(matching::message_parts).collect::<Vec<_>>();
        // The request of the turn (D33): the transcript as it is at the
        // acceptance — the prefix the route selected the session on —
        // followed by the tail's hashes. That is exactly the request the
        // route saw.
        let mut request = self
            .handle
            .transcript
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        request.extend(hashes.iter().cloned());
        self.handle
            .transcript
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend(hashes);
        self.handle
            .parts
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend(tail_parts);
        self.handle
            .expected
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        *self
            .handle
            .last_used
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
        self.handle.turns.fetch_add(1, Ordering::Relaxed);
        // The classifier of a failed turn reads the buffers of the current
        // request only (04-03-live-sessions.md). The invariant of the loop
        // puts the process here: a continuation is accepted only when no
        // turn is in flight, and a write in flight keeps a turn in flight.
        if let Some(process) = self.process.as_mut() {
            process.begin_turn();
        }
        self.tracker.begin_turn();
        self.turn_timer = Some(TurnTimer {
            started: Instant::now(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(self.turn_timeout_secs),
        });
        tracing::info!(
            "session continue sess={} kind={} hint={}",
            self.id8(),
            kind,
            self.hint_flag()
        );
        // The turn starts here: the running request of D33 is published
        // before the waiters can observe the state.
        *self
            .handle
            .running_request
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(request.clone());
        self.in_flight = Some(TurnContext {
            hash,
            request,
            waiters: vec![reply],
            delivered: false,
            corrective: false,
        });
        self.continuations.insert(hash);
        self.pending_response = None;
        self.pending_end_signal = None;
        self.denied_pending = false;
        self.turn_response_delivered = false;
        self.run_rate_limit = None;
        self.limit_rejected = false;
        self.limit_turn_failed = false;
        self.last_assistant_was_notice = false;
        self.set_state(SessionState::Turning);
    }

    /// Handle a `Continue` command. The rules of 2.4.3 and of the plan's
    /// continuation table, in order: join a running turn, serve the stored
    /// response, refuse a different tail during a turn, refuse a replay of
    /// an older continuation, then classify the tail against the state. A
    /// refusal lands on a stale session when no turn is in flight — the
    /// reply goes out first, then the session closes (the route writes the
    /// `session fall back` line).
    ///
    /// * `tail` - the messages of the request after the transcript.
    /// * `hint` - the session header value of the request, when it sent
    ///   one. It is stored on the handle at the accepting points only.
    /// * `reply` - the one-shot the outcome rides on.
    ///
    /// Returns true when the session must end.
    async fn handle_continue(
        &mut self,
        tail: Vec<Message>,
        hint: Option<String>,
        reply: oneshot::Sender<TurnOutcome>,
    ) -> bool {
        let hash = matching::tail_hash(&tail);
        // 1. A turn runs for that continuation: the request attaches to it.
        //    The joined request is accepted, so its hint rides onto the
        //    handle.
        if self
            .in_flight
            .as_ref()
            .is_some_and(|turn| turn.hash == hash)
        {
            self.store_hint(hint);
            if let Some(turn) = self.in_flight.as_mut() {
                turn.waiters.push(reply);
            }
            return false;
        }
        // 2. No turn in flight, the tail is EMPTY, and a stored response
        //    exists: the request is the conversation up to the stored
        //    response, with nothing new — the route reaches this rule only
        //    through a candidate whose transcript is a prefix of the
        //    request, so an empty tail means exactly that. The stored
        //    response goes out again without a second CLI turn. A
        //    non-empty tail that equals an older accepted continuation is
        //    a replay: rule 3b below.
        if self.in_flight.is_none()
            && tail.is_empty()
            && let Some((_, stored)) = &self.last_continuation
        {
            let _ = reply.send(TurnOutcome::Response(stored.clone()));
            return false;
        }
        // 3. A different continuation during a running turn: the other
        //    request continues its turn; this one runs in flat mode, and
        //    the session stays — the second stale row of the continuation
        //    table (a request attached to the stale session is a
        //    concurrent request of one conversation, and the proxy does
        //    not stop that turn). The reason follows the tail: another
        //    form is `shape`, the right kind for a wrong state is
        //    `mismatch`.
        if self.in_flight.is_some() {
            let reason = match matching::classify_tail(&tail) {
                matching::TailShape::Other => FallbackReason::Shape,
                matching::TailShape::ToolResults(_) | matching::TailShape::NewUser(_) => {
                    FallbackReason::Mismatch
                }
            };
            let _ = reply.send(TurnOutcome::StaysBehind(reason));
            return false;
        }
        // 3b. A replay of an older accepted continuation: a late copy of
        //     an old request runs flat and the session STAYS — a late
        //     copy of an old request must not close a healthy session,
        //     and the cache rebuild would be the only effect of a close
        //     (04-04-session-lifecycle.md, "Repeated request"). The route
        //     writes the `session fall back` line and runs the request
        //     flat; no fresh start.
        if self.continuations.contains(&hash) {
            let _ = reply.send(TurnOutcome::StaysBehind(FallbackReason::Shape));
            return false;
        }
        // 4. The loop classifies the tail against its current state (D19).
        //    No turn is in flight here (rule 3 handled that case), so every
        //    refusal closes the stale session after the reply.
        match matching::classify_tail(&tail) {
            matching::TailShape::ToolResults(blocks) => {
                let expected_ids = self
                    .handle
                    .expected
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .iter()
                    .map(|call| call.tool_use_id.clone())
                    .collect::<Vec<_>>();
                let matches = self.state == SessionState::AwaitingResults
                    && matching::tool_results_match(&blocks, &expected_ids);
                if !matches {
                    let _ = reply.send(TurnOutcome::FallBack(FallbackReason::Mismatch));
                    return true;
                }
                // The results travel as MCP results, not over stdin. They
                // are stored in the exchange of the response, checked and
                // converted all together: an oversize result delivers
                // nothing (2.4.5).
                if let Some(exchange) = self.exchange.as_mut() {
                    if let Err(reason) = exchange.store_results(&blocks) {
                        // Nothing is delivered. The turn of the reply ends
                        // with the fallback reason and the session ends
                        // (`Stale`): the route writes the
                        // `session fall back sess=<id8> reason=<reason>`
                        // line, so no `session lost` line rides here.
                        let _ = reply.send(TurnOutcome::FallBack(reason));
                        return true;
                    }
                    // The stored ids, next to the exchange: a `DeniedCall`
                    // whose every id is stored is the echo of a delivery.
                    self.stored_result_ids = blocks
                        .iter()
                        .map(|block| block.tool_use_id.clone())
                        .collect();
                    // The held calls get their results now; a call that
                    // still waits stays in `held_calls` (`answer_call`
                    // parks it there again).
                    for call in std::mem::take(&mut self.held_calls) {
                        if self.answer_call(call).await {
                            return true;
                        }
                    }
                    // Rule 7: the results of this response are in. A
                    // `tools/call` from now on belongs to the next model
                    // response of the continuing turn — the exchange of
                    // the answered response stays open only to serve its
                    // own calls (the re-feed above) and must not judge
                    // new ones. The flag makes `handle_relay_call` park
                    // them; the next exchange clears it and re-feeds.
                    self.exchange_answered = true;
                }
                // The continuation is accepted: the hint of this request
                // rides onto the handle.
                self.store_hint(hint);
                self.accept(&tail, reply, hash, "tool_results");
                false
            }
            matching::TailShape::NewUser(blocks) => {
                if self.state != SessionState::Idle {
                    let _ = reply.send(TurnOutcome::FallBack(FallbackReason::Mismatch));
                    return true;
                }
                // The content blocks join into ONE user turn (D6): the API
                // combines consecutive user turns, and a separate CLI turn
                // per message would produce a response the caller never
                // sees. The line rides through the write task, bounded by
                // the deadline that `accept` arms.
                self.pending_write_line = Some(new_user_line(&blocks));
                // The continuation is accepted: the hint of this request
                // rides onto the handle.
                self.store_hint(hint);
                self.accept(&tail, reply, hash, "user");
                false
            }
            matching::TailShape::Other => {
                let _ = reply.send(TurnOutcome::FallBack(FallbackReason::Shape));
                true
            }
        }
    }

    /// Handle a `Repeat` command (D33): a repeated request, recognized by
    /// the hashes of its whole message list. The three cases of the plan:
    /// the reply joins the turn that runs, or receives the stored response,
    /// or — when a newer continuation was accepted between the summary and
    /// the command — is a replay of an old request (`StaysBehind(shape)`:
    /// flat, the session stays). An accepted repeat stores the hint and
    /// refreshes `last_used`; it starts no turn: the turn count, the
    /// transcript and the tracker do not change, and no `session continue`
    /// line is written.
    ///
    /// * `request` - the hashes of the whole request, in conversation order.
    /// * `hint` - the session header value of the request, when it sent one.
    /// * `reply` - the one-shot the outcome rides on.
    ///
    /// Returns true when the session must end (never for a repeat).
    fn handle_repeat(
        &mut self,
        request: Vec<MessageHash>,
        hint: Option<String>,
        reply: oneshot::Sender<TurnOutcome>,
    ) -> bool {
        // 1. A turn runs and the request is its request: the reply joins
        //    the waiters of that turn.
        if self
            .in_flight
            .as_ref()
            .is_some_and(|turn| turn.request == request)
        {
            tracing::debug!("session repeat sess={} running=true", self.id8());
            self.store_hint(hint);
            self.touch_last_used();
            if let Some(turn) = self.in_flight.as_mut() {
                turn.waiters.push(reply);
            }
            return false;
        }
        // 2. No turn in flight and the request is the stored request: the
        //    stored response goes out again. `stored_request` and
        //    `last_continuation` are set together at the publish, so they
        //    agree.
        let stored_matches = self
            .handle
            .stored_request
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_deref()
            == Some(request.as_slice());
        if self.in_flight.is_none()
            && stored_matches
            && let Some((_, stored)) = &self.last_continuation
        {
            tracing::debug!("session repeat sess={} running=false", self.id8());
            self.store_hint(hint);
            self.touch_last_used();
            let _ = reply.send(TurnOutcome::Response(stored.clone()));
            return false;
        }
        // 3. A newer continuation was accepted between the summary and the
        //    command: a replay of an old request — the request runs in
        //    flat mode, and the session stays (`StaysBehind`). No accepted
        //    repeat happened, so the stored hint stays; the route writes
        //    the `session fall back` line for the request.
        let _ = reply.send(TurnOutcome::StaysBehind(FallbackReason::Shape));
        false
    }

    /// Refresh `last_used` to now. The repeat path uses it: an accepted
    /// repeat is an accepted request, so the session is the least recently
    /// used one no longer.
    fn touch_last_used(&self) {
        *self
            .handle
            .last_used
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
    }

    /// Handle the signals of the response tracker. Returns true when the
    /// session must end. The awaits are the answer sends of the relay
    /// channel: the exchange is built at a completion with relay calls, and
    /// the calls that arrived before the completion are answered there.
    ///
    /// * `signals` - the signals of one event, in order.
    async fn handle_signals(&mut self, signals: Vec<cli::TrackerSignal>) -> bool {
        for signal in signals {
            match signal {
                cli::TrackerSignal::RateLimitInfo(info) => {
                    // The record is updated by `ingest_event`; the turn
                    // keeps the info for the failure classification. A
                    // rejected status also holds the response of the turn
                    // back: the exit of the CLI classifies the turn with
                    // the same rule the flat classifier applies —
                    // `rate_limit_rejected` IS that rule, so the loop
                    // never keeps its own list of the statuses (04-04,
                    // "Fallback reasons").
                    let rejected = cli::rate_limit_rejected(&info);
                    self.run_rate_limit = Some(info);
                    if rejected {
                        self.limit_rejected = true;
                    }
                }
                cli::TrackerSignal::ApiErrorMessage => {
                    // The synthetic notice of an exhausted subscription
                    // rides as an `assistant` event (04-04, "Fallback
                    // reasons"): the event is never a model answer, so the
                    // turn is classified at the exit like a flat run,
                    // whatever the exit code turns out to be.
                    self.limit_rejected = true;
                }
                cli::TrackerSignal::ResponseComplete {
                    signal: end,
                    blocks,
                    usage,
                } => {
                    tracing::debug!("response end sess={} signal={}", self.id8(), end.as_str());
                    // A completion without a seen `system/init`: the CLI
                    // skipped the init event, so the check at the event
                    // never ran — and with tools there is no relay server,
                    // the model would answer without the calls of the
                    // caller (04-03, "The `system/init` check"). The first
                    // completion is the latest moment the proxy can learn
                    // of it. A flagged turn skips the check: the
                    // classification of the exit comes first, as the
                    // passthrough runner classifies a run before its init
                    // rule (04-04, "Fallback reasons") — a 429 must reach
                    // the caller even when the CLI never wrote the init.
                    if !self.init_seen && !self.limit_rejected {
                        return self.fail_without_init();
                    }
                    // A completion with no turn in flight, outside the
                    // start of the session, is a late block of a response
                    // the caller already has: the session ends with the
                    // reason `unrelayed`, and the expected calls, the
                    // transcript and the state stay as they are.
                    if self.in_flight.is_none() && self.state != SessionState::Starting {
                        tracing::info!(
                            "session lost sess={} reason=unrelayed detail=late_call",
                            self.id8()
                        );
                        return true;
                    }
                    // The expected calls read the prefixed names: they are
                    // computed before the translation rewrites them.
                    let expected = expected_calls(&blocks);
                    let mut message = cli::build_collected_message(&self.tracker, blocks, usage);
                    relay::translate_relay_message(&mut message, self.tools.name_map());
                    anthropic::fill_stop_reason(&mut message);
                    // A turn that saw a rejected limit signal holds the
                    // response that can BE the notice: a completion
                    // without relay calls (the notice rides as an
                    // `assistant` event, and the response that carries it
                    // has no relay call). The held response waits, the
                    // waiters stay, and the `result` event of the turn
                    // decides — an error turn ends the process and the
                    // exit classifies, a clean exit without a limit
                    // classification delivers the held response at the
                    // exit. A completion WITH relay calls is a recovered
                    // turn: the model answered and waits at its call, no
                    // `result` event comes while it waits — the response
                    // goes out at once and the session awaits the results
                    // as usual.
                    if self.limit_rejected && expected.is_empty() {
                        self.pending_response = Some(message);
                        self.pending_end_signal = Some(end);
                        self.close_exchange();
                        continue;
                    }
                    if expected.is_empty() {
                        // No relay call: the response waits for the `result`
                        // event that ends the CLI turn. The exchange of the
                        // previous response is done — its calls are
                        // answered or the session ended — so a `tools/call`
                        // from now on is a denial, not an echo.
                        self.pending_response = Some(message);
                        self.pending_end_signal = Some(end);
                        self.close_exchange();
                    } else {
                        // The caller acts on the calls: the response goes
                        // out at once, and the turn is over. The turn
                        // context leaves the loop first; the publish comes
                        // before the wake.
                        let (turn, waiters) = match self.in_flight.take() {
                            Some(mut turn) => {
                                let waiters = std::mem::take(&mut turn.waiters);
                                (turn, waiters)
                            }
                            None => (
                                TurnContext {
                                    hash: matching::tail_hash(&[]),
                                    request: Vec::new(),
                                    waiters: Vec::new(),
                                    delivered: false,
                                    corrective: false,
                                },
                                Vec::new(),
                            ),
                        };
                        self.publish_response(
                            &message,
                            Some(expected.clone()),
                            turn,
                            SessionState::AwaitingResults,
                            waiters,
                            Some(end),
                        );
                        // The exchange of this response (2.4.5): the
                        // response IS complete at this signal, so a call
                        // that matches no block from now on is late. The
                        // exchange is fresh — the stored ids of the last
                        // response are gone with it.
                        self.open_exchange(expected);
                        // The calls that arrived before the completion go
                        // through the matching rule now; the list is empty
                        // afterwards.
                        for call in std::mem::take(&mut self.pending_calls) {
                            if self.answer_call(call).await {
                                return true;
                            }
                        }
                    }
                }
                cli::TrackerSignal::CliTurnEnded { result } => {
                    // The debug line of the `result` event
                    // (04-09-observability.md): the numbers of the event
                    // itself — the running cost total and the usage of
                    // the whole CLI turn, which covers every model
                    // response of the turn. The tracker's turn totals
                    // would repeat the `turn ok` line: they are scoped to
                    // the request turns of one accepted continuation. The
                    // observation O7 compares these lines with the `turn
                    // ok` lines of the session.
                    let [input, output, cache_read, cache_write] = cli::result_event_usage(&result);
                    tracing::debug!(
                        "result event sess={} cost_usd={} in={} out={} cache_r={} cache_w={}",
                        self.id8(),
                        cli::number_or_dash(result.get("total_cost_usd")),
                        input,
                        output,
                        cache_read,
                        cache_write
                    );
                    let held_is_notice = self.last_assistant_was_notice;
                    if self.limit_rejected
                        && (cli::result_is_error_turn(&result)
                            || self.pending_response.is_none()
                            || held_is_notice)
                    {
                        // The failed turn of a flagged turn (04-04,
                        // "Fallback reasons"): with stdin open the CLI
                        // stays alive and no exit would ever come on its
                        // own — the proxy ends the CLI process of the
                        // session at once. The exit then classifies the
                        // turn with the buffers, as the flat runner does:
                        // a limit gives the 429, another API error the 502
                        // `upstream_error` with the notice as the message.
                        // The `limit_turn_failed` flag makes the exit hand
                        // the classification to the waiters — a failed
                        // turn is no fallback — and the session closes
                        // (`session lost ... reason=signal`).
                        //
                        // Three shapes end here, and only these: the
                        // result names the failure (`is_error` or
                        // `terminal_reason`); the turn holds NO answer, so
                        // there is nothing to recover and the exit decides
                        // (a rejected event with a non-error result would
                        // otherwise wait for the turn limit); or the last
                        // `assistant` event of the turn was the notice —
                        // a result that says nothing must not turn the
                        // notice into the answer. A flagged turn with a
                        // held answer that is no notice and a result that
                        // names no failure recovered inside the turn: the
                        // answer goes out below, as a normal turn.
                        self.end_turn_process().await;
                        self.limit_turn_failed = true;
                    } else {
                        // The result is NOT an error although a rejected
                        // event came earlier: the CLI recovered inside the
                        // turn, and the held answer goes out as a normal
                        // turn. Without a held answer the flag stays: the
                        // turn produced nothing, and the exit classifies it
                        // with the buffers as the flat runner does.
                        if self.limit_rejected && self.pending_response.is_some() {
                            self.limit_rejected = false;
                        }
                        if self.on_turn_ended() {
                            return true;
                        }
                    }
                }
                cli::TrackerSignal::DeniedCall { tool_use_ids } => {
                    // The CLI writes a `user` event for every result the
                    // proxy delivered as an MCP answer: the echo of the
                    // delivery. The loop tells it from a denial against
                    // the stored ids of the exchange: when the exchange
                    // holds a stored result for every id of the event, the
                    // session continues; otherwise — and when no exchange
                    // exists — the event is a denial.
                    let is_echo = self.exchange.is_some()
                        && tool_use_ids
                            .iter()
                            .all(|id| self.stored_result_ids.contains(id));
                    if is_echo {
                        continue;
                    }
                    if self.turn_response_delivered {
                        tracing::info!(
                            "session lost sess={} reason=unrelayed detail=denied",
                            self.id8()
                        );
                        return true;
                    }
                    // The completion of the same event follows; the response
                    // goes out there, and the session ends after it.
                    self.denied_pending = true;
                }
                cli::TrackerSignal::LateRelayBlock { .. } => {
                    tracing::info!(
                        "session lost sess={} reason=unrelayed detail=late_call",
                        self.id8()
                    );
                    return true;
                }
                cli::TrackerSignal::SystemInit(value) => {
                    tracing::debug!(
                        "system init mcp_servers={}",
                        value
                            .get("mcp_servers")
                            .map_or_else(|| "null".to_string(), |servers| servers.to_string())
                    );
                    // The init event arrived: the "no init at all" path of
                    // the completions below is off from here.
                    self.init_seen = true;
                    if let Some(message) = cli::relay_init_problem(&value) {
                        self.fail_waiters(TurnOutcome::Failed(ApiError::Upstream(message)));
                        // The 502 to the caller is the record of this end;
                        // the plan writes no `session lost` line for it.
                        return true;
                    }
                }
                cli::TrackerSignal::Compacted => {
                    // The session ends after the response of the turn went
                    // out; the check sits at the end of the CLI turn.
                    self.compact_pending = true;
                }
            }
        }
        // A denial that rode with the completion of the same event: the
        // response is out now, and the session ends with it.
        if self.denied_pending && self.turn_response_delivered {
            tracing::info!(
                "session lost sess={} reason=unrelayed detail=denied",
                self.id8()
            );
            return true;
        }
        // A close that was deferred over a turn in flight fires when the
        // turn ends: for a relay response that is here (the turn ended at
        // the publish above), for a plain response at the `result` event
        // (`on_turn_ended`).
        if self.in_flight.is_none()
            && let Some(reason) = self.pending_close.take()
        {
            self.log_close(&reason);
            return true;
        }
        false
    }

    /// Build the exchange of the current response and reset the stored ids
    /// with it: a new response means a new buffer, and a `DeniedCall` from
    /// now on compares against its results only.
    ///
    /// * `expected` - the relay calls of the response, in block order.
    fn open_exchange(&mut self, expected: Vec<ExpectedCall>) {
        // Rule 7: a new response, a new judge. The calls that parked after
        // the results of the previous response were accepted belong to
        // THIS response; the re-feed of `pending_calls` below judges them
        // against it.
        self.exchange_answered = false;
        let mut exchange = relay::RelayExchange::new(expected, Arc::clone(&self.tools));
        // The response IS complete at this signal: a call that matches no
        // block from now on is late (the session ends `unrelayed`).
        exchange.response_complete();
        self.stored_result_ids.clear();
        self.exchange = Some(exchange);
    }

    /// The exchange of the last response is done: drop it with its stored
    /// ids. A `DeniedCall` from now on is a denial — no exchange holds
    /// results for the echo check.
    fn close_exchange(&mut self) {
        self.exchange = None;
        self.stored_result_ids.clear();
    }

    /// One `tools/call` of the CLI, from either call channel: the tracker
    /// hears the call first — unless the answered exchange recognizes it
    /// as the delivery of its own response (rule 9), in which case only
    /// the exchange answers it — then the call goes to the exchange, or
    /// into `pending_calls` while the response with the relay calls has
    /// not completed yet. Returns true when the session must end.
    ///
    /// Rule 7 of the result buffer: after the proxy accepted the tool
    /// results of a response, a call that matches NO block of the
    /// answered exchange belongs to the NEXT model response of the
    /// session — the CLI continues its turn with that response. Judging
    /// such a call `Late` is how a chained tool task lost its session at
    /// every step (the local check of 2026-12-17). `answer_call` parks it
    /// in `pending_calls` instead when `exchange_answered` is set; the
    /// exchange of the next response re-feeds it when it is built. A call
    /// that still matches an unmatched block of the answered exchange is
    /// served by it — the matching rule works for dispatch one call at a
    /// time, and that dispatch sends the next call only after the answer
    /// of the previous one, which rides with the acceptance of the
    /// results.
    ///
    /// * `call` - the parsed `tools/call` of the shim.
    async fn handle_relay_call(&mut self, call: shim::RelayCall) -> bool {
        // Rule 9 of the result buffer: the tracker hears a `tools/call`
        // only when no exchange recognizes the call. When the results of
        // this response were accepted (`exchange_answered`) and the call
        // matches an UNMATCHED expected call of the answered exchange, the
        // call is the DELIVERY of that exchange — the second call of a
        // response dispatched one call at a time goes out only after the
        // answer of the one before, which rides with the acceptance — and
        // it is served below without a tracker feed: the tracker hears a
        // `tools/call` only when no exchange recognizes it (rule 9). A fed
        // delivery call would be remembered (D30) on the fresh window of
        // the next response; in the order of the real CLI each echo comes
        // before the stop of its block, so that remembered call armed the
        // window's end rules and a follow-up with two blocks came back
        // with one. The tracker now also discards a remembered call when
        // stream lines arrive — rule 9 keeps it out of the tracker
        // entirely. A call the exchange parks (rule 7) or judges late is
        // fed as today: it belongs to the window in flight or ends the
        // session.
        let delivery = self.exchange_answered
            && self
                .exchange
                .as_ref()
                .is_some_and(|exchange| exchange.matches_unmatched(&call));
        let signals = if delivery {
            Vec::new()
        } else {
            self.tracker.feed_tools_call()
        };
        if self.handle_signals(signals).await {
            return true;
        }
        if self.exchange.is_none() {
            // The response with the relay calls did not complete yet: the
            // block event of the call can still arrive. The exchange of
            // that response re-feeds the call when it is built.
            self.pending_calls.push(call);
            return false;
        }
        self.answer_call(call).await
    }

    /// The matching rule for one call against the exchange (the step 3 of
    /// 2.4.5): the answer rides to the socket task, a `Wait` parks the
    /// call in `held_calls`, a late call ends the session — or parks the
    /// call for the next response, when the results of this response were
    /// accepted (rule 7). Returns true when the session must end.
    ///
    /// * `call` - the parsed `tools/call` of the shim.
    async fn answer_call(&mut self, call: shim::RelayCall) -> bool {
        let Some(exchange) = self.exchange.as_mut() else {
            // Without an exchange the call waits for the response to
            // complete; only the `handle_relay_call` path reaches this.
            self.pending_calls.push(call);
            return false;
        };
        match exchange.on_tools_call(&call) {
            relay::CallOutcome::Answer(line) => {
                self.deliver_answer(call.json_rpc_id, line).await;
                false
            }
            relay::CallOutcome::Wait => {
                // The result was not stored yet: the call keeps its claim
                // and is re-fed when the results are stored.
                self.held_calls.push(call);
                false
            }
            relay::CallOutcome::UnknownTool(line) => {
                self.deliver_answer(call.json_rpc_id, line).await;
                false
            }
            relay::CallOutcome::Late => {
                // The call matches no block of the exchange. Two cases:
                // rule 7 — the results of this response were accepted,
                // and the call belongs to the NEXT model response the CLI
                // produces in its continuing turn: park it for the
                // exchange that response will build. Without the
                // acceptance the call matches nothing it could ever
                // belong to: the session ends with the reason
                // `unrelayed`.
                if self.exchange_answered {
                    self.pending_calls.push(call);
                    return false;
                }
                tracing::info!(
                    "session lost sess={} reason=unrelayed detail=late_call",
                    self.id8()
                );
                true
            }
        }
    }

    /// Write one answer to the socket task, which writes it to the shim:
    /// the pair of the call's JSON-RPC id and the complete answer line. A
    /// send error is ignored — the shim may be gone.
    ///
    /// * `id` - the JSON-RPC id of the `tools/call`.
    /// * `line` - the complete answer line, without the trailing newline.
    async fn deliver_answer(&self, id: Value, line: String) {
        let _ = self.answers_tx.send((id, line)).await;
    }

    /// The turn ended without a response (the request ran flat after the
    /// second empty reply, the deadline ended it, the process died): the
    /// running request of D33 is gone with the turn.
    fn clear_running_request(&self) {
        *self
            .handle
            .running_request
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// The end of a session whose CLI never wrote `system/init` (04-03,
    /// "The `system/init` check"; 04-04, "Death of the process", row 3):
    /// the waiters get the 502 of the failed check, with the detail that
    /// names what is missing. The session ends; the 502 to the caller is
    /// the record of this end — the failed check at the init event writes
    /// no `session lost` line, and neither does this path.
    ///
    /// Returns true: the session must end.
    fn fail_without_init(&mut self) -> bool {
        self.fail_waiters(TurnOutcome::Failed(ApiError::Upstream(
            "relay MCP server not connected: missing".to_string(),
        )));
        true
    }

    /// The end of the CLI turn (`result` event): the response of the turn
    /// goes out, or the empty-reply rules run (2.4.6), and then the
    /// compaction rule. The idle time counts from here.
    ///
    /// Returns true when the session must end.
    fn on_turn_ended(&mut self) -> bool {
        // A `result` without a seen `system/init`: the same 502 as the
        // check at the init event — the CLI wrote neither the init event
        // nor a completion the first check could ride on. A flagged turn
        // skips the check: the classification of the exit comes first,
        // as the passthrough runner classifies a run before its init
        // rule (04-04, "Fallback reasons").
        if !self.init_seen && !self.limit_rejected {
            return self.fail_without_init();
        }
        // The turn saw a rejected limit signal (04-04, "Fallback
        // reasons"): nothing is published here, whatever the `result`
        // event said — its `subtype` is `success` even on the failed turn.
        // The held response stays held, the waiters stay, and the loop
        // waits for the exit of the CLI, which classifies the turn as the
        // flat runner classifies a run. The idle time and the deferred
        // closes play no role: the exit ends the session either way.
        if self.limit_rejected {
            return false;
        }
        // The CLI turn ended: the idle time of the session counts from
        // this moment, whatever the state does next.
        *self
            .handle
            .last_turn_ended
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
        let undelivered = self.in_flight.as_ref().is_some_and(|turn| !turn.delivered);
        if undelivered {
            let message = self.pending_response.take();
            let empty: Vec<Value> = Vec::new();
            let content = message
                .as_ref()
                .and_then(|response| response.get("content"))
                .and_then(Value::as_array)
                .unwrap_or(&empty);
            if anthropic::is_empty_reply(content) {
                let corrective = self.in_flight.as_ref().is_some_and(|turn| turn.corrective);
                if corrective {
                    // The second empty reply: the request runs once in flat
                    // mode, without an empty-reply retry of its own (D29).
                    tracing::warn!("reply still empty - flat retry");
                    if let Some(turn) = self.in_flight.as_mut() {
                        for waiter in turn.waiters.drain(..) {
                            let _ = waiter.send(TurnOutcome::RunFlat);
                        }
                    }
                    self.in_flight = None;
                    self.turn_timer = None;
                    self.clear_running_request();
                    tracing::info!("session lost sess={} reason=empty_twice", self.id8());
                    return true;
                }
                // One corrective turn costs less than one cache write. The
                // waiters stay; the corrective reply becomes the response of
                // the request, and its exchange stays out of the transcript.
                // The line rides through the write task, bounded by the
                // deadline of the turn.
                tracing::warn!("empty reply - corrective turn");
                self.pending_write_line = Some(CORRECTIVE_LINE.to_string());
                if let Some(turn) = self.in_flight.as_mut() {
                    turn.corrective = true;
                }
                // The turn continues; the per-turn deadline stays the one of
                // the original turn.
                return false;
            }
            // The response of the turn goes to the waiters, the session is
            // idle, and the continuation's stored response is this one. The
            // publish comes before the wake.
            if let Some(message) = &message {
                let end = self.pending_end_signal.take();
                let (turn, waiters) = match self.in_flight.take() {
                    Some(mut turn) => {
                        let waiters = std::mem::take(&mut turn.waiters);
                        (turn, waiters)
                    }
                    None => (
                        TurnContext {
                            hash: matching::tail_hash(&[]),
                            request: Vec::new(),
                            waiters: Vec::new(),
                            delivered: false,
                            corrective: false,
                        },
                        Vec::new(),
                    ),
                };
                self.publish_response(message, None, turn, SessionState::Idle, waiters, end);
            }
        } else {
            // The response went out earlier (a relay response): the CLI turn
            // ended after it. The turn is over; the session waits for the
            // results it expects.
            self.in_flight = None;
            self.turn_timer = None;
        }
        if self.compact_pending {
            tracing::info!("session lost sess={} reason=compacted", self.id8());
            return true;
        }
        // The edge of rule 7 (the local check of 2026-12-17): calls
        // parked for a response that completed WITHOUT relay calls match
        // nothing — the CLI waits at the shim for their answers until the
        // turn limit. The parked call is late: the session ends after the
        // response of the turn went out, with the line of the contract.
        if !self.pending_calls.is_empty() {
            self.pending_calls.clear();
            tracing::info!(
                "session lost sess={} reason=unrelayed detail=late_call",
                self.id8()
            );
            return true;
        }
        // A close that was deferred over this turn (the eviction of a
        // session that raced into it, the maximum age) fires now: the
        // waiter got the response above.
        if let Some(reason) = self.pending_close.take() {
            self.log_close(&reason);
            return true;
        }
        false
    }

    /// The housekeeping tick of the session loop (2.4.2): the limits of
    /// 04-04-session-lifecycle.md, in the order they can fire. The held
    /// time counts from the moment the state became `AwaitingResults`, the
    /// idle time from the end of the last CLI turn, the maximum age from
    /// the start of the session. A turning session at its maximum age is
    /// never cut mid-turn: its close is deferred until the turn ends, and
    /// the waiter gets its response.
    ///
    /// Returns true when the session must end.
    fn check_limits(&mut self) -> bool {
        let now = Instant::now();
        // The held time: the session waits for the results of a response.
        // The waiters are gone (the response went out), so the session
        // just ends.
        if self.state == SessionState::AwaitingResults {
            let since = *self
                .handle
                .awaiting_since
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(since) = since
                && now.duration_since(since) >= Duration::from_secs(self.held_ttl_secs)
            {
                self.log_close(&CloseReason::HeldTtl);
                return true;
            }
        }
        // The idle time: the last CLI turn ended and no request arrived
        // since.
        if self.state == SessionState::Idle {
            let ended = *self
                .handle
                .last_turn_ended
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(ended) = ended
                && now.duration_since(ended) >= Duration::from_secs(self.idle_ttl_secs)
            {
                self.log_close(&CloseReason::Evicted("ttl"));
                return true;
            }
        }
        // The maximum age: a turning session closes when its turn ends
        // (the close is deferred, once), every other state closes at once.
        if now.duration_since(self.handle.born) >= Duration::from_secs(self.max_age_secs) {
            if self.state == SessionState::Turning {
                if self.pending_close.is_none() {
                    self.pending_close = Some(CloseReason::Evicted("max_age"));
                }
            } else {
                self.log_close(&CloseReason::Evicted("max_age"));
                return true;
            }
        }
        false
    }

    /// The session loop reads the sources and the timers, and handles one
    /// event at a time. The arm for a line of stdout comes first
    /// (`biased;`), so a readable line always wins against the timers.
    /// While a stdin write waits in the write task, the loop runs a second
    /// select without the stdout arm — the process is out — but with the
    /// deadline, the commands and the timers: a CLI that does not read
    /// stdin cannot wedge the actor, and a `Close` is processed while the
    /// write waits.
    ///
    /// * `first_user_line` - the first user turn as one JSON line.
    /// * `first_tx` - the one-shot the first outcome rides on.
    /// * `first_request` - the hashes of the whole first request (D33).
    async fn run(
        mut self,
        first_user_line: &str,
        first_tx: oneshot::Sender<TurnOutcome>,
        first_request: Vec<MessageHash>,
    ) {
        self.begin_first_turn(first_user_line, first_tx, first_request);
        // The quiet period of D32: armed while a relay call was seen and the
        // window holds at least one block whose count is not met; every new
        // line re-arms it. A pending stop alone never arms it. The tracker
        // itself stays without timers.
        let quiet = tokio::time::sleep(Duration::from_millis(cli::QUIET_PERIOD_MS));
        tokio::pin!(quiet);
        let mut quiet_armed = false;
        // The housekeeping tick of one second: the session loop applies the
        // limits here (the held time, the idle time, the maximum age); the
        // caps are applied in `start`.
        let mut housekeeping = tokio::time::interval(Duration::from_secs(1));
        'events: loop {
            // A stdin line that waits (the first turn, a continuation, the
            // corrective turn) starts as a write task here: the loop runs
            // without the process until the write lands or the turn deadline
            // ends it.
            self.start_pending_write();
            enum Step {
                /// One parsed event of the CLI.
                Event(cli::CliEventKind, Value),
                /// The CLI ended its output, or its stdout broke.
                Ended,
                /// One `tools/call` of the CLI arrived — over the socket
                /// task or over the handle's relay-calls channel.
                RelayCall(shim::RelayCall),
                /// One relay-call channel closed (no sender is left).
                RelayCallGone,
                /// The socket task's call channel closed.
                SockCallGone,
                /// One command of a request handler.
                Command(SessionCommand),
                /// Every sender of the command channel is gone.
                CommandsGone,
                /// The number of attached requests changed.
                AttachedChanged,
                /// Every sender of the attached watch is gone.
                AttachedGone,
                /// The write task handed the process back (or died). The
                /// payload is boxed: the process is a large value, and the
                /// other variants are tiny.
                WriteDone(
                    Box<
                        Result<
                            (CliProcess, io::Result<()>),
                            tokio::sync::oneshot::error::RecvError,
                        >,
                    >,
                ),
                /// The quiet period ended without a new line (D32).
                Quiet,
                /// The turn deadline passed.
                DeadlinePassed,
                /// The grace time of "Caller gone" passed.
                GracePassed,
                /// The housekeeping tick.
                Tick,
            }
            let step = if self.write_done.is_some() {
                // A stdin write waits: the process is in the write task, so
                // the stdout arm is not polled. The turn deadline still
                // covers the write, and the commands keep running.
                tokio::select! {
                    biased;
                    done = async {
                        match self.write_done.as_mut() {
                            Some(receiver) => receiver.await,
                            None => std::future::pending().await,
                        }
                    } => Step::WriteDone(Box::new(done)),
                    call = async {
                        match self.calls_rx.as_mut() {
                            Some(calls) => calls.recv().await,
                            None => std::future::pending().await,
                        }
                    } => match call {
                        Some(call) => Step::RelayCall(call),
                        None => Step::RelayCallGone,
                    },
                    call = async {
                        match self.sock_calls_rx.as_mut() {
                            Some(calls) => calls.recv().await,
                            None => std::future::pending().await,
                        }
                    } => match call {
                        Some(call) => Step::RelayCall(call),
                        None => Step::SockCallGone,
                    },
                    command = self.commands_rx.recv() => match command {
                        Some(command) => Step::Command(command),
                        None => Step::CommandsGone,
                    },
                    changed = self.attached_rx.changed() => match changed {
                        Ok(()) => Step::AttachedChanged,
                        Err(_) => Step::AttachedGone,
                    },
                    _ = async {
                        match self.turn_timer {
                            Some(timer) => tokio::time::sleep_until(timer.deadline).await,
                            None => std::future::pending().await,
                        }
                    } => Step::DeadlinePassed,
                    _ = async {
                        match self.grace_deadline {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    } => Step::GracePassed,
                    _ = housekeeping.tick() => Step::Tick,
                }
            } else {
                tokio::select! {
                    biased;
                    // The stdout of the CLI first: a readable line always
                    // wins against the timers (D32).
                    event = async {
                        match self.process.as_mut() {
                            Some(process) => process.next_event().await,
                            // Unreachable (the process is out exactly while
                            // the write select runs); the arm idles.
                            None => std::future::pending().await,
                        }
                    } => match event {
                        Some(Ok((kind, value))) => Step::Event(kind, value),
                        // End of the output or a broken pipe: the exit below
                        // classifies the turn with what arrived.
                        _ => Step::Ended,
                    },
                    call = async {
                        match self.calls_rx.as_mut() {
                            Some(calls) => calls.recv().await,
                            // The channel is closed: no more calls arrive, and
                            // the arm idles until the loop ends.
                            None => std::future::pending().await,
                        }
                    } => match call {
                        Some(call) => Step::RelayCall(call),
                        None => Step::RelayCallGone,
                    },
                    call = async {
                        match self.sock_calls_rx.as_mut() {
                            Some(calls) => calls.recv().await,
                            None => std::future::pending().await,
                        }
                    } => match call {
                        Some(call) => Step::RelayCall(call),
                        None => Step::SockCallGone,
                    },
                    command = self.commands_rx.recv() => match command {
                        Some(command) => Step::Command(command),
                        None => Step::CommandsGone,
                    },
                    changed = self.attached_rx.changed() => match changed {
                        Ok(()) => Step::AttachedChanged,
                        Err(_) => Step::AttachedGone,
                    },
                    _ = &mut quiet, if quiet_armed => Step::Quiet,
                    _ = async {
                        match self.turn_timer {
                            Some(timer) => tokio::time::sleep_until(timer.deadline).await,
                            None => std::future::pending().await,
                        }
                    } => Step::DeadlinePassed,
                    _ = async {
                        match self.grace_deadline {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    } => Step::GracePassed,
                    _ = housekeeping.tick() => Step::Tick,
                }
            };
            let tracker_touched = match step {
                Step::Event(kind, value) => {
                    // The quota side effects of the event live in one
                    // function, as in the flat runners.
                    cli::ingest_event(&self.credential.quota, kind, &value, &mut self.last_total);
                    // The synthetic notice rides as an `assistant` event;
                    // whether the LAST assistant event of the turn was one
                    // decides the `result` event of a flagged turn (the
                    // result does not always name the failure).
                    if kind == cli::CliEventKind::Assistant {
                        self.last_assistant_was_notice =
                            value.get("is_api_error_message").and_then(Value::as_bool)
                                == Some(true);
                    }
                    let signals = self.tracker.feed(kind, &value);
                    if self.handle_signals(signals).await {
                        break 'events;
                    }
                    true
                }
                Step::Ended => {
                    // The CLI ended its output: the exit decides, with the
                    // buffers of the current turn as the evidence. The
                    // buffers are read while the process borrow is live;
                    // after the wait they hold every byte the CLI wrote.
                    // The turn ends with the process: the running request
                    // of D33 is gone with it.
                    self.clear_running_request();
                    let (status, stderr, stdout_tail) = match self.process.as_mut() {
                        Some(process) => {
                            // The wait is bounded (`EXIT_WAIT_SECS`): a CLI
                            // that closed its stdout and stays alive would
                            // hold the session and its slot forever. At the
                            // bound the process group is killed (SIGKILL),
                            // the process is reaped, and `None` answers —
                            // the classification works with what arrived.
                            let status = match tokio::time::timeout(
                                Duration::from_secs(EXIT_WAIT_SECS),
                                process.wait(),
                            )
                            .await
                            {
                                Ok(result) => Some(result),
                                Err(_elapsed) => {
                                    process.stop().await;
                                    None
                                }
                            };
                            (status, process.stderr_text(), process.stdout_tail_text())
                        }
                        // Unreachable: the stdout arm runs only when the
                        // process is owned. Without a process the session
                        // ends.
                        None => break 'events,
                    };
                    match status {
                        Some(Ok(status)) => {
                            let code = cli::exit_code(&status);
                            let duration = self.turn_timer.as_ref().map_or_else(
                                || self.handle.born.elapsed(),
                                |timer| timer.started.elapsed(),
                            );
                            let error = cli::classify_failure(
                                None,
                                code,
                                duration.as_secs_f64(),
                                &stderr,
                                &stdout_tail,
                                self.run_rate_limit.as_ref(),
                                self.credential.quota.retry_after_secs(),
                            );
                            let reason = if code >= 0 {
                                format!("exit {code}")
                            } else {
                                "signal".to_string()
                            };
                            if matches!(error, ApiError::RateLimited { .. }) {
                                // The caller gets the 429 (the session
                                // closes; this is not a fallback), so the
                                // `session lost` line is kept.
                                self.fail_waiters(TurnOutcome::Failed(error));
                                tracing::info!(
                                    "session lost sess={} reason={}",
                                    self.id8(),
                                    reason
                                );
                            } else if self.limit_turn_failed {
                                // The proxy itself ended the process of a
                                // flagged turn whose `result` event said
                                // the turn failed (04-04, "Fallback
                                // reasons"): the classification of the
                                // buffers — here the 502 `upstream_error`
                                // with the notice as the message — goes to
                                // the waiters as the failure of the turn,
                                // never as a fallback, and the session
                                // closes. The death is the proxy's own
                                // (SIGINT), so the reason of the line is
                                // `signal`.
                                self.fail_waiters(TurnOutcome::Failed(error));
                                tracing::info!("session lost sess={} reason=signal", self.id8());
                            } else if code == 0
                                && self.limit_rejected
                                && self.pending_response.is_some()
                            {
                                // The flag was a false alarm: the CLI
                                // exited 0 and the buffers carry no limit
                                // classification. The held response goes
                                // out as the answer of the turn, exactly
                                // as it would have without the flag — the
                                // conservative end of a rejected signal
                                // (04-04, "Fallback reasons"). The session
                                // ends with the process; the exit decided
                                // against the flag, so no `session lost`
                                // line rides ahead of the response.
                                self.limit_rejected = false;
                                let _ = self.on_turn_ended();
                            } else {
                                // `dead` writes `session lost` only when no
                                // request waits for the turn; the route
                                // writes `session fall back` when one does.
                                let served =
                                    self.fail_waiters(TurnOutcome::FallBack(FallbackReason::Dead));
                                if served == 0 {
                                    tracing::info!(
                                        "session lost sess={} reason={}",
                                        self.id8(),
                                        reason
                                    );
                                }
                            }
                        }
                        None => {
                            // The bound of the wait passed: the process
                            // group is killed and reaped, and no exit
                            // status exists to read. The classification
                            // works with what arrived — a 429 in the
                            // buffers still goes to the caller — and the
                            // reason of the `session lost` line is
                            // `signal`: the proxy itself ended the
                            // process.
                            let duration = self.turn_timer.as_ref().map_or_else(
                                || self.handle.born.elapsed(),
                                |timer| timer.started.elapsed(),
                            );
                            let error = cli::classify_failure(
                                Some("claude kept its process after the end of its output"),
                                0,
                                duration.as_secs_f64(),
                                &stderr,
                                &stdout_tail,
                                self.run_rate_limit.as_ref(),
                                self.credential.quota.retry_after_secs(),
                            );
                            if matches!(error, ApiError::RateLimited { .. }) {
                                // The caller gets the 429 (the session
                                // closes; this is not a fallback).
                                self.fail_waiters(TurnOutcome::Failed(error));
                                tracing::info!("session lost sess={} reason=signal", self.id8());
                            } else {
                                // `dead` writes `session lost` only when no
                                // request waits for the turn; the route
                                // writes `session fall back` when one does.
                                let served =
                                    self.fail_waiters(TurnOutcome::FallBack(FallbackReason::Dead));
                                if served == 0 {
                                    tracing::info!(
                                        "session lost sess={} reason=signal",
                                        self.id8()
                                    );
                                }
                            }
                        }
                        Some(Err(error)) => {
                            tracing::warn!("the exit of the CLI was not readable: {error}");
                            self.fail_waiters(TurnOutcome::Failed(ApiError::Upstream(format!(
                                "the exit of the CLI was not readable: {error}"
                            ))));
                            tracing::info!("session lost sess={} reason=signal", self.id8());
                        }
                    }
                    break 'events;
                }
                Step::RelayCall(call) => {
                    // The call is also an end-of-response signal for the
                    // tracker; then the matching rule of the exchange
                    // answers it, holds it, or ends the session (2.4.5).
                    if self.handle_relay_call(call).await {
                        break 'events;
                    }
                    true
                }
                Step::RelayCallGone => {
                    // The sender lives in the handle, so this cannot fire
                    // while the loop lives; the arm only stays correct.
                    self.calls_rx = None;
                    false
                }
                Step::SockCallGone => {
                    // The accept task ends on ANY accept error, also while
                    // the session lives. Afterwards no `tools/call`
                    // reaches the loop: the next continuation would be
                    // accepted, and the CLI would wait at its relay calls
                    // for an answer that never comes, until the turn
                    // limit ends it. Outside the normal end of the session
                    // this ends it like the death of the process during a
                    // turn (the row `dead` of the plan): the waiters get
                    // the fallback, the CLI is stopped with the session,
                    // and the `session lost` line rides only when no
                    // request waits.
                    tracing::error!("the relay socket of the session stopped: the session ends");
                    self.sock_calls_rx = None;
                    let served = self.fail_waiters(TurnOutcome::FallBack(FallbackReason::Dead));
                    if served == 0 {
                        tracing::info!("session lost sess={} reason=signal", self.id8());
                    }
                    break 'events;
                }
                Step::Command(command) => match command {
                    SessionCommand::Continue { tail, hint, reply } => {
                        if self.handle_continue(tail, hint, reply).await {
                            break 'events;
                        }
                        false
                    }
                    SessionCommand::Repeat {
                        request,
                        hint,
                        reply,
                    } => {
                        // A repeat never ends the session (D33): the three
                        // answers are join, stored response, or replay.
                        self.handle_repeat(request, hint, reply);
                        false
                    }
                    SessionCommand::Close { reason } => {
                        // The eviction of a session that raced into a turn
                        // is deferred: the waiter gets its response, and
                        // the close fires when the turn ends.
                        if matches!(reason, CloseReason::Evicted(_)) && self.in_flight.is_some() {
                            if self.pending_close.is_none() {
                                self.pending_close = Some(reason);
                            }
                            false
                        } else {
                            // A shutdown during a turn fails its waiters
                            // with the 503 of D18; the gateway repeats the
                            // request. The continuations queued behind the
                            // close get it too: the loop is ending, and a
                            // dropped reply would send the route into a
                            // fresh start during the shutdown, where the
                            // plan wants the 503 for a live request in
                            // progress.
                            if reason == CloseReason::Shutdown {
                                self.fail_waiters(TurnOutcome::Failed(ApiError::ShuttingDown));
                                while let Ok(command) = self.commands_rx.try_recv() {
                                    // Both reply-carrying commands get the
                                    // 503: a dropped `Repeat` reply would
                                    // read as the death of the loop
                                    // (`FallBack(dead)`) and send the route
                                    // into a fresh start during the
                                    // shutdown. A queued `Close` carries no
                                    // reply and is dropped — the session is
                                    // closing anyway.
                                    match command {
                                        SessionCommand::Continue { reply, .. }
                                        | SessionCommand::Repeat { reply, .. } => {
                                            let _ = reply
                                                .send(TurnOutcome::Failed(ApiError::ShuttingDown));
                                        }
                                        SessionCommand::Close { .. } => {}
                                    }
                                }
                            }
                            self.log_close(&reason);
                            break 'events;
                        }
                    }
                },
                Step::CommandsGone => {
                    // Unreachable in practice: the loop itself holds the
                    // `Arc<SessionHandle>` whose `commands` sender feeds
                    // this receiver, so the channel cannot close while the
                    // loop runs. The arm stays as the safe end of the
                    // loop: should a sender ever go away, the waiters of
                    // the turn in flight get the 503 of D18 instead of a
                    // dropped reply, and the session ends with its line.
                    tracing::info!("session lost sess={} reason=shutdown", self.id8());
                    self.fail_waiters(TurnOutcome::Failed(ApiError::ShuttingDown));
                    break 'events;
                }
                Step::AttachedChanged => {
                    let count = *self.attached_rx.borrow_and_update();
                    if count == 0 {
                        // The caller went away: the grace timer starts while
                        // a turn is in flight and is not delivered. A
                        // session without a turn in flight does not start
                        // the timer (the idle time comes with the limits).
                        let undelivered =
                            self.in_flight.as_ref().is_some_and(|turn| !turn.delivered);
                        if undelivered {
                            self.grace_deadline = Some(
                                tokio::time::Instant::now()
                                    + Duration::from_secs(self.abort_grace_secs),
                            );
                        }
                    } else {
                        // A new attach stops the timer.
                        self.grace_deadline = None;
                    }
                    false
                }
                Step::AttachedGone => {
                    tracing::info!("session lost sess={} reason=shutdown", self.id8());
                    break 'events;
                }
                Step::WriteDone(done) => {
                    // The write task has exited either way: the stop sender
                    // goes first, then the process comes back to the loop.
                    let done = *done;
                    self.write_stop = None;
                    self.write_done = None;
                    match done {
                        Ok((process, result)) => {
                            self.process = Some(process);
                            if let Err(error) = result {
                                // The pipe broke: the death path below
                                // reads the exit and classifies the turn.
                                tracing::warn!("the stdin line did not reach the CLI: {error}");
                            }
                        }
                        Err(_) => {
                            // The write task died without handing the
                            // process back (a stop by an end path has
                            // already broken the loop): the session ends,
                            // and the waiters learn of the death.
                            let served =
                                self.fail_waiters(TurnOutcome::FallBack(FallbackReason::Dead));
                            if served == 0 {
                                tracing::info!("session lost sess={} reason=signal", self.id8());
                            }
                            break 'events;
                        }
                    }
                    false
                }
                Step::Quiet => {
                    // D32: the quiet period ended without a new line. The
                    // window completes with the blocks that it holds, and
                    // the signals are handled like any other completion.
                    let signals = self.tracker.finish_window();
                    if self.handle_signals(signals).await {
                        break 'events;
                    }
                    true
                }
                Step::DeadlinePassed => {
                    if self.turn_timer.take().is_some() {
                        // End a turn: SIGINT first, then SIGKILL after the
                        // grace — via the write task when a stdin write
                        // holds the process.
                        self.end_turn_process().await;
                        // `timeout` writes `session lost` only when no
                        // request waits for the turn; the route writes
                        // `session fall back` when one does.
                        let served =
                            self.fail_waiters(TurnOutcome::FallBack(FallbackReason::Timeout));
                        if served == 0 {
                            tracing::info!("session lost sess={} reason=timeout", self.id8());
                        }
                        self.in_flight = None;
                        self.clear_running_request();
                        break 'events;
                    }
                    false
                }
                Step::GracePassed => {
                    if self.grace_deadline.take().is_some() {
                        // The grace time ended without an attached request:
                        // the turn has output the caller never received, so
                        // the session closes with `aborted`.
                        self.end_turn_process().await;
                        tracing::info!("session lost sess={} reason=aborted", self.id8());
                        break 'events;
                    }
                    false
                }
                Step::Tick => {
                    // The housekeeping of the plan (2.4.2): the held time,
                    // the idle time and the maximum age, one tick per
                    // second per session.
                    if self.check_limits() {
                        break 'events;
                    }
                    false
                }
            };
            // Arm or disarm the quiet period for the state the step left the
            // window in. Every new line (and every call) re-arms it; a
            // window with nothing to finish disarms it.
            if tracker_touched {
                if self.tracker.needs_quiet_period() {
                    quiet.as_mut().set(tokio::time::sleep(Duration::from_millis(
                        cli::QUIET_PERIOD_MS,
                    )));
                    quiet_armed = true;
                } else {
                    quiet_armed = false;
                }
            }
        }
        self.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::anthropic::ToolDefinition;
    use crate::credentials::{CredentialPaths, Quota};
    use std::cell::RefCell;
    use std::sync::Weak;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    // The lock for the process-holding tests is the shared one of
    // `cli.rs` (`cli::test_support::lock_cli_processes`): the watchdog test
    // ends EVERY registered CLI group, so a test that holds a CLI process
    // must not run next to it, whatever module it lives in. The guard of
    // this module holds THAT lock and adds the cleanup on the drop.
    use crate::cli::test_support::lock_cli_processes;

    /// The guard of the process-holding tests of this module: the shared
    /// process lock of `cli.rs`, plus the removal of the fallback socket
    /// directory of the fixed test credential on the drop. With a long
    /// `TMPDIR` the socket rule (D26) moves the sockets of the credential
    /// below the first temp candidate that fits — `/tmp` — and a leftover
    /// directory would keep the next run from a clean start (review
    /// 2026-12-17).
    struct ProcessGuard {
        _lock: tokio::sync::MutexGuard<'static, ()>,
    }

    impl Drop for ProcessGuard {
        fn drop(&mut self) {
            for candidate in [std::env::temp_dir(), std::path::PathBuf::from("/tmp")] {
                let _ = std::fs::remove_dir_all(
                    candidate.join("claude-subscription-proxy-0123456789abcdef"),
                );
            }
        }
    }

    /// Hold the guard of the process-holding tests: the shared lock, plus
    /// the cleanup of the fallback socket directory on the drop.
    async fn lock_processes() -> ProcessGuard {
        ProcessGuard {
            _lock: lock_cli_processes().await,
        }
    }

    /// The token of the test requests; the CLI environment is its only
    /// reader.
    const TEST_TOKEN: &str = "sk-ant-oat-test-token";

    /// The first user line of every test session.
    const FIRST_USER_LINE: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hello"}]},"parent_tool_use_id":null}"#;

    /// The root of the scratch files of these tests (a signal file, the
    /// log of the stdin lines of a stub): below the temp directory of the
    /// environment, not a hard-coded path.
    fn scratch_root() -> PathBuf {
        std::env::temp_dir().join("session-tests")
    }

    // ---- test helpers ----

    /// One scratch file of a test, with its cleanup: the `Drop` removes
    /// the file, and the scratch root itself when the last file of the run
    /// goes — `remove_dir` fails while another test still holds files in
    /// it, so the root vanishes exactly at the last drop instead of
    /// staying behind empty after the run.
    struct ScratchSignal(PathBuf);

    impl std::ops::Deref for ScratchSignal {
        type Target = PathBuf;

        fn deref(&self) -> &PathBuf {
            &self.0
        }
    }

    impl AsRef<std::path::Path> for ScratchSignal {
        fn as_ref(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for ScratchSignal {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            if let Some(root) = self.0.parent() {
                let _ = std::fs::remove_dir(root);
            }
        }
    }

    /// A file whose existence the stub script waits for: the test decides
    /// when the stub answers, so the order of the events is deterministic
    /// instead of a sleep against a sleep. The file removes itself (and
    /// the scratch root, when it is the last one) on its drop.
    fn signal_file(tag: &str) -> ScratchSignal {
        let directory = scratch_root();
        std::fs::create_dir_all(&directory).expect("the scratch directory");
        ScratchSignal(directory.join(format!(
            "{tag}-{}-{}.flag",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        )))
    }

    /// A case arm that waits for `signal`, then answers with the events.
    /// The wait polls the file with `sleep`: `/bin/sh` is dash in the
    /// production image, and its `read` has no `-t` option, so the earlier
    /// bounded probe was not portable — and its poll could consume the
    /// next stdin line and end the script early. A test that fails before
    /// it writes the signal file leaves no orphaned stand-in behind: the
    /// dropped test runtime ends the CLI through `kill_on_drop`, and the
    /// `Drop` of the signal removes the file.
    fn wait_and_answer(signal: &std::path::Path, events: &str) -> String {
        format!(
            "while [ ! -f {} ]; do sleep 0.05; done; {}",
            sh_quote(&signal.display().to_string()),
            print_events(events)
        )
    }

    /// One stdin user line whose text block holds `chars` characters: big
    /// enough to fill the pipe of the stdin and block a write.
    fn big_user_line(chars: usize) -> String {
        json!({
            "type": "user",
            "message": { "role": "user",
                "content": [ { "type": "text", "text": "x".repeat(chars) } ] },
            "parent_tool_use_id": Value::Null,
        })
        .to_string()
    }

    /// The first user line whose text block carries `text`. The tests that
    /// start more than one session of one credential tell the sessions
    /// apart by the text: a second start with the hashes of the first
    /// session's request is a twin (`StartError::Repeat`) — the race check
    /// of the probe `race0` — so its request must differ.
    fn first_line_for(text: &str) -> String {
        json!({
            "type": "user",
            "message": { "role": "user", "content": [ { "type": "text", "text": text } ] },
            "parent_tool_use_id": Value::Null,
        })
        .to_string()
    }

    /// A writer that collects the formatted lines of a subscriber into a
    /// shared buffer, for the log assertions of the tests.
    #[derive(Clone)]
    struct CapturedLog(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = CapturedLog;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Capture the log lines of the test's thread (the `#[tokio::test]`
    /// futures are single-threaded, so the loop task logs through the same
    /// thread-local subscriber). The subscriber shows the DEBUG lines too:
    /// the debug lines of the contract (`session repeat`, `response end`)
    /// are part of the assertions. The guard resets the subscriber on drop.
    fn capture_logs() -> (tracing::subscriber::DefaultGuard, Arc<Mutex<Vec<u8>>>) {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CapturedLog(Arc::clone(&buffer)))
            .with_ansi(false)
            .with_target(false)
            .with_max_level(tracing::Level::DEBUG)
            .finish();
        (tracing::subscriber::set_default(subscriber), buffer)
    }

    /// The log text of the buffer.
    fn captured_text(buffer: &Mutex<Vec<u8>>) -> String {
        String::from_utf8_lossy(
            &buffer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
        .into_owned()
    }

    /// Quote a string for the single quotes of the shell.
    fn sh_quote(text: &str) -> String {
        format!("'{}'", text.replace('\'', r"'\''"))
    }

    /// One printf expression that prints the given lines (a multi-line
    /// string prints as several lines).
    fn print_events(lines: &str) -> String {
        format!("printf '%s\\n' {}", sh_quote(lines))
    }

    /// The stub CLI: a `/bin/sh` script that prints the init line first
    /// and answers every stdin line with the shell code of one arm. The
    /// arms are numbered by the order of the stdin lines. The shell is
    /// `/bin/sh` — dash in the production image — and every construct of
    /// the script is POSIX: the wait arms poll their signal file with
    /// `sleep`, so the script needs no `read -t`, which dash has no form
    /// of.
    fn stub_script(
        init: Option<&str>,
        arms: &[String],
        stdin_log: Option<&std::path::Path>,
    ) -> String {
        let mut script = String::from("#!/bin/sh\n");
        if let Some(init) = init {
            script.push_str(&format!("printf '%s\\n' {}\n", sh_quote(init)));
        }
        script.push_str("n=0\nwhile IFS= read -r line; do\n  n=$((n+1))\n");
        if let Some(log) = stdin_log {
            script.push_str(&format!(
                "  printf '%s\\n' \"$line\" >> {}\n",
                sh_quote(&log.display().to_string())
            ));
        }
        script.push_str("  case \"$n\" in\n");
        for (index, arm) in arms.iter().enumerate() {
            script.push_str(&format!("    {}) {} ;;\n", index + 1, arm));
        }
        script.push_str("  esac\ndone\n");
        script
    }

    /// A case arm that answers with the given events.
    fn answer(events: &str) -> String {
        print_events(events)
    }

    /// Write the stub script as an executable file. The flags of the argv
    /// builder are ignored: the kernel runs the shebang script.
    fn write_stub(directory: &std::path::Path, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = directory.join("fake-claude.sh");
        std::fs::write(&path, script).expect("the stub script must write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("the stub must be executable");
        path
    }

    /// A `Config` in a temporary state directory, with the stub as the CLI
    /// and the given extra variables.
    fn test_config(
        tmp: &std::path::Path,
        claude_bin: &std::path::Path,
        extra: &[(&str, &str)],
    ) -> Config {
        let mut values = HashMap::new();
        values.insert("PROXY_STATE_DIR".to_string(), tmp.display().to_string());
        values.insert("CLAUDE_BIN".to_string(), claude_bin.display().to_string());
        for (name, value) in extra {
            values.insert((*name).to_string(), (*value).to_string());
        }
        Config::from_map(&values).expect("the test configuration must parse")
    }

    /// The credential of one test, in a temporary state directory.
    fn test_credential(dir: &std::path::Path) -> Arc<Credential> {
        std::fs::create_dir_all(dir.join("home")).expect("the home directory");
        std::fs::create_dir_all(dir.join("run")).expect("the run directory");
        Arc::new(Credential {
            key: "0123456789abcdef".to_string(),
            paths: CredentialPaths {
                dir: dir.to_path_buf(),
                home: dir.join("home"),
                run: dir.join("run"),
                quota_file: dir.join("quota.json"),
            },
            quota: Quota::open(dir.join("quota.json")).expect("the quota record must open"),
        })
    }

    /// Start a session with the given tool definitions. The messages of
    /// the first request ride into `start`, which records them in the
    /// transcript before the handle enters the registry. The handle is
    /// registered with the janitor of the test.
    async fn start_test_session(
        registry: &Arc<SessionRegistry>,
        config: &Config,
        credential: &Arc<Credential>,
        tools: &[ToolDefinition],
        first_line: &str,
        first_messages: &[Message],
    ) -> Arc<SessionHandle> {
        let system = anthropic::compose_system("You are terse.", anthropic::LIVE_TOOL_INSTRUCTIONS);
        let pins = matching::pins("sonnet", &system, tools);
        let relay_tools = Arc::new(RelayTools::new(tools));
        let handle = Arc::clone(registry)
            .start(
                config,
                Arc::clone(credential),
                TEST_TOKEN,
                pins,
                &system,
                relay_tools,
                None,
                first_line,
                first_messages,
            )
            .await
            .expect("the session must start");
        TRACKED_SESSIONS.with(|slot| slot.borrow_mut().push(Arc::downgrade(&handle)));
        handle
    }

    /// Start a session with the default first line of the tests.
    async fn start_default_session(
        registry: &Arc<SessionRegistry>,
        config: &Config,
        credential: &Arc<Credential>,
        tools: &[ToolDefinition],
    ) -> Arc<SessionHandle> {
        start_test_session(
            registry,
            config,
            credential,
            tools,
            FIRST_USER_LINE,
            &[user_message("hello")],
        )
        .await
    }

    /// True when the session reached `Closing` within `secs` seconds.
    async fn wait_closed(handle: &SessionHandle, secs: u64) -> bool {
        let mut receiver = handle.state.subscribe();
        let wait = async {
            loop {
                if *receiver.borrow_and_update() == SessionState::Closing {
                    return true;
                }
                if receiver.changed().await.is_err() {
                    return false;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(secs), wait)
            .await
            .is_ok()
    }

    /// End a session at the end of a test, so no process stays alive.
    async fn close_and_wait(handle: &Arc<SessionHandle>) {
        handle.close(CloseReason::Shutdown);
        assert!(wait_closed(handle, 5).await, "the session must close");
    }

    // The sessions the tests of this module started, as `Weak` handles:
    // the start helpers register every handle here, and the
    // `SessionJanitor` of the test closes them all on its drop.
    thread_local! {
        static TRACKED_SESSIONS: RefCell<Vec<Weak<SessionHandle>>> =
            const { RefCell::new(Vec::new()) };
    }

    /// The guard of the process-holding tests: declared first in the test,
    /// it drops last. On the drop — also when an assert failed before the
    /// explicit close ran — it closes every session the test started and
    /// waits briefly for their end, so no stand-in process outlives its
    /// test. A session the test already closed is skipped; a session that
    /// is still alive gets the close, and the wait gives the loop the
    /// moment to stop its process group.
    ///
    /// Rust concept: a `Drop` guard again, and a thread-local: each test
    /// runs on its own thread, the loop tasks of its sessions poll on the
    /// same thread, and the registration of a start lands on the list of
    /// that thread — no lock is needed.
    struct SessionJanitor;

    impl SessionJanitor {
        /// Claim the janitor for one test.
        fn claim() -> SessionJanitor {
            SessionJanitor
        }
    }

    impl Drop for SessionJanitor {
        fn drop(&mut self) {
            let handles: Vec<Arc<SessionHandle>> = TRACKED_SESSIONS.with(|slot| {
                slot.borrow_mut()
                    .drain(..)
                    .filter_map(|weak| weak.upgrade())
                    .collect()
            });
            if handles.is_empty() {
                return;
            }
            // The close is best effort: a loop that already ended answers
            // nothing. The wait is bounded — `Closing` arrives when the
            // loop processed the close and stopped its process group.
            for handle in &handles {
                handle.close(CloseReason::Shutdown);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while handles.iter().any(|handle| handle.is_alive()) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            // One beat after `Closing`: the loop stops the process group
            // right after the state changed, and the kill lands within it.
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    // ---- fixtures ----

    fn text_block(text: &str) -> Value {
        json!({ "type": "text", "text": text })
    }

    fn relay_tool_block(id: &str, name: &str) -> Value {
        json!({
            "type": "tool_use",
            "id": id,
            "name": format!("mcp__relay__{name}"),
            "input": {},
        })
    }

    fn user_message(text: &str) -> Message {
        Message {
            role: "user".to_string(),
            content: json!([text_block(text)]),
        }
    }

    fn tool_result_message(tool_use_id: &str, content: &str) -> Message {
        Message {
            role: "user".to_string(),
            content: json!([
                { "type": "tool_result", "tool_use_id": tool_use_id, "content": content }
            ]),
        }
    }

    fn tool_definition(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.to_string(),
            description: None,
            input_schema: json!({ "type": "object" }),
        }
    }

    /// The init line: with the relay server, or with another server when
    /// the check must fail.
    fn init_line(with_relay: bool) -> String {
        let server = if with_relay {
            json!({ "name": "relay", "status": "connected" })
        } else {
            json!({ "name": "other", "status": "connected" })
        };
        json!({ "type": "system", "subtype": "init", "mcp_servers": [server] }).to_string()
    }

    /// The init line of the `mcp_server_errors` branch of the check: the
    /// relay server is connected, but the CLI blamed it by name.
    fn init_line_with_relay_errors() -> String {
        json!({
            "type": "system",
            "subtype": "init",
            "mcp_servers": [{ "name": "relay", "status": "connected" }],
            "mcp_server_errors": ["relay"],
        })
        .to_string()
    }

    /// One `assistant` event line: one id, the content blocks, and the
    /// usage that every event of the model response holds.
    fn assistant_event(id: &str, blocks: &[Value]) -> String {
        json!({
            "type": "assistant",
            "message": {
                "id": id,
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-5-5",
                "content": blocks,
                "stop_reason": Value::Null,
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 5,
                    "cache_read_input_tokens": 100,
                    "cache_creation_input_tokens": 200,
                },
            }
        })
        .to_string()
    }

    fn message_start_line(id: &str) -> String {
        json!({
            "type": "stream_event",
            "event": { "type": "message_start", "message": { "id": id, "usage": {} } }
        })
        .to_string()
    }

    fn content_block_start_line() -> String {
        json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "text", "text": "" }
            }
        })
        .to_string()
    }

    fn content_block_stop_line() -> String {
        json!({
            "type": "stream_event",
            "event": { "type": "content_block_stop", "index": 0 }
        })
        .to_string()
    }

    fn message_stop_line() -> String {
        json!({ "type": "stream_event", "event": { "type": "message_stop" } }).to_string()
    }

    fn result_line() -> String {
        json!({ "type": "result", "subtype": "success", "total_cost_usd": 0.0 }).to_string()
    }

    fn compact_line() -> String {
        json!({ "type": "system", "subtype": "compact_boundary" }).to_string()
    }

    /// The three stdout lines of an exhausted subscription, in the order
    /// of the capture of 2026-12-17 (CLI 2.1.345): the `rate_limit_event`
    /// with the rejected status and a future reset, the synthetic notice
    /// as an `assistant` event that is no model answer
    /// (`is_api_error_message`), and the `result` event of the failed
    /// turn — `is_error` with `terminal_reason` `api_error`, but the
    /// `subtype` stays `success`.
    fn limit_notice_events(text: &str) -> String {
        let resets_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_secs() + 1800)
            .unwrap_or(0);
        let usage = json!({
            "input_tokens": 0,
            "output_tokens": 0,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
        });
        [
            json!({
                "type": "rate_limit_event",
                "rate_limit_info": {
                    "status": "rejected",
                    "resetsAt": resets_at,
                    "rateLimitType": "five_hour",
                    "overageStatus": "rejected",
                    "overageDisabledReason": "org_level_disabled_until",
                    "isUsingOverage": false,
                },
                "session_id": "test",
            }),
            json!({
                "type": "assistant",
                "message": {
                    "id": "msg_notice",
                    "model": "<synthetic>",
                    "role": "assistant",
                    "stop_reason": "stop_sequence",
                    "type": "message",
                    "usage": usage,
                    "content": [{ "type": "text", "text": text }],
                },
                "error": "rate_limit",
                "is_api_error_message": true,
                "api_error_status": 429,
                "api_error": "usage_limit_reached",
                "api_error_type": "rate_limit_error",
                "api_error_origin": "first_party",
            }),
            json!({
                "type": "result",
                "subtype": "success",
                "is_error": true,
                "terminal_reason": "api_error",
                "api_error_status": 429,
                "api_error_type": "rate_limit_error",
                "api_error": "usage_limit_reached",
                "total_cost_usd": 0,
                "usage": usage,
                "result": text,
            }),
        ]
        .map(|event| event.to_string())
        .join("\n")
    }

    /// The lines of a relay response: `message_start`, the
    /// `content_block_start` of the call, the `assistant` event with the
    /// call, `content_block_stop`, `message_stop`.
    fn relay_response_events(id: &str, tool_id: &str) -> String {
        [
            message_start_line(id),
            json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": relay_tool_block(tool_id, "read")
                }
            })
            .to_string(),
            assistant_event(id, &[relay_tool_block(tool_id, "read")]),
            json!({
                "type": "stream_event",
                "event": { "type": "content_block_stop", "index": 1 }
            })
            .to_string(),
            message_stop_line(),
        ]
        .join("\n")
    }

    /// One relay `tool_use` content block with the arguments of the call:
    /// the chained scenario matches the caller's `tools/call` against the
    /// canonical input of the block, so the steps of the chain carry
    /// different inputs.
    fn relay_tool_block_with_input(id: &str, name: &str, input: &Value) -> Value {
        json!({
            "type": "tool_use",
            "id": id,
            "name": format!("mcp__relay__{name}"),
            "input": input,
        })
    }

    /// The lines of a relay response whose block carries the arguments of
    /// the call: the sequence of `relay_response_events` with an input.
    fn relay_response_events_with_input(id: &str, tool_id: &str, input: &Value) -> String {
        let block = relay_tool_block_with_input(tool_id, "read", input);
        [
            message_start_line(id),
            json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": block
                }
            })
            .to_string(),
            assistant_event(id, &[block]),
            json!({
                "type": "stream_event",
                "event": { "type": "content_block_stop", "index": 1 }
            })
            .to_string(),
            message_stop_line(),
        ]
        .join("\n")
    }

    /// The lines of a final answer: one `assistant` event with text, then
    /// `result`.
    fn final_answer_events(id: &str, text: &str) -> String {
        [assistant_event(id, &[text_block(text)]), result_line()].join("\n")
    }

    /// The lines of an empty reply: an `assistant` event without blocks,
    /// then `result`.
    fn empty_reply_events(id: &str) -> String {
        [assistant_event(id, &[]), result_line()].join("\n")
    }

    // ---- 2.1.1: the registry ----

    /// A handle without a loop task, for the registry tests. The command
    /// receiver stays with the caller: a handle whose loop is gone (or
    /// never existed) is not alive, and the registry would skip it.
    fn bare_handle(
        id: &str,
        key: &str,
        hint: Option<&str>,
    ) -> (Arc<SessionHandle>, mpsc::UnboundedReceiver<SessionCommand>) {
        let (state_tx, _) = watch::channel(SessionState::Starting);
        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        let (calls_tx, _) = mpsc::channel(4);
        (
            Arc::new(SessionHandle {
                id: id.to_string(),
                key: key.to_string(),
                hint: RwLock::new(hint.map(str::to_string)),
                pins: matching::pins("sonnet", "system", &[]),
                state: state_tx,
                transcript: RwLock::new(Vec::new()),
                parts: RwLock::new(Vec::new()),
                expected: RwLock::new(Vec::new()),
                commands: commands_tx,
                relay_calls: calls_tx,
                attached: AttachedRequests::new(),
                born: Instant::now(),
                last_used: RwLock::new(Instant::now()),
                awaiting_since: RwLock::new(None),
                last_turn_ended: RwLock::new(None),
                turns: AtomicU32::new(0),
                last_report: RwLock::new(None),
                running_request: RwLock::new(None),
                stored_request: RwLock::new(None),
                socket_task: SocketTask(Arc::new(Mutex::new(None))),
                first_reply: Mutex::new(None),
            }),
            commands_rx,
        )
    }

    #[tokio::test]
    async fn the_registry_serves_summaries_and_counts() {
        let registry = Arc::new(SessionRegistry::new());
        assert!(registry.is_empty());
        let (a, keep_a) = bare_handle(&"a".repeat(32), "key-a", Some("conv-a"));
        let (b, keep_b) = bare_handle(&"b".repeat(32), "key-a", None);
        let (c, keep_c) = bare_handle(&"c".repeat(32), "key-b", None);
        registry.insert(Arc::clone(&a));
        registry.insert(Arc::clone(&b));
        registry.insert(Arc::clone(&c));
        // The receivers of the bare handles keep them alive for the test.
        let _ = (&keep_a, &keep_b, &keep_c);
        assert_eq!(registry.len(), 3);
        assert_eq!(registry.count_for_key("key-a"), 2);
        assert_eq!(registry.count_for_key("key-b"), 1);
        // The lookup answers the same shared handle.
        let found = registry.get(&a.id).expect("the session is in the registry");
        assert!(Arc::ptr_eq(&found, &a));
        assert!(registry.get(&"z".repeat(32)).is_none());
        // The summaries carry id, hint, pins and the (empty) transcript.
        let summaries = registry.summaries("key-a");
        assert_eq!(summaries.len(), 2);
        let summary_of_a = summaries
            .iter()
            .find(|summary| summary.id == a.id)
            .expect("the summary of a");
        assert_eq!(summary_of_a.hint.as_deref(), Some("conv-a"));
        assert!(summary_of_a.transcript.is_empty());
        // A handle whose loop is gone is skipped: after a panic of the loop
        // task the registry entry stays until a housekeeping batch cleans
        // it, and a dead session must not reach the candidate selection.
        // The live handle of the same key stays.
        drop(keep_b);
        let remaining = registry.by_key("key-a");
        assert_eq!(remaining.len(), 1, "only the live handle stays");
        assert_eq!(remaining[0].id, a.id);
        assert_eq!(registry.summaries("key-a").len(), 1);
        // The remove takes the session out. `len` counts the LIVE handles
        // only: `b`'s loop is gone (its receiver was dropped above), and a
        // dead handle must not reach `/health` or the drain of the
        // shutdown.
        let removed = registry.remove(&a.id).expect("the session is removed");
        assert!(Arc::ptr_eq(&removed, &a));
        assert_eq!(registry.len(), 1, "only the live handle counts");
        assert!(!registry.is_empty());
        registry.remove(&c.id).expect("the session is removed");
        assert!(registry.is_empty());
        assert_eq!(registry.count_for_key("key-a"), 0);
        assert_eq!(registry.count_for_key("key-b"), 0);
    }

    /// The sweep of the housekeeping (2.1.1): a handle whose loop is gone
    /// stays in the registry map until a reader sweeps — `len` and
    /// `by_key` only skip it — and the next `summaries` removes the
    /// entry, so the map itself stays clean and no reader can resurrect
    /// the dead session.
    #[tokio::test]
    async fn the_registry_forgets_a_session_whose_loop_died() {
        let registry = Arc::new(SessionRegistry::new());
        let (dead, keep) = bare_handle(&"d".repeat(32), "key-d", None);
        registry.insert(Arc::clone(&dead));
        // The loop is gone: the command receiver is dropped, the handle
        // is not alive, and the readers skip it — but the entry is still
        // in the map.
        drop(keep);
        assert_eq!(registry.len(), 0, "the dead handle is not live");
        assert!(
            registry.get(&dead.id).is_some(),
            "the entry stayed in the map so far"
        );
        // The next summaries sweeps first: the entry leaves the map.
        let _ = registry.summaries("key-d");
        assert!(
            registry.get(&dead.id).is_none(),
            "the sweep removed the dead entry"
        );
    }

    /// The stale socket files of the boot (2.1.1): the `*.sock` files below
    /// `creds/*/run/` and below the short directory of D26 go; other files
    /// stay.
    #[test]
    fn cleanup_stale_sockets_removes_old_socket_files() {
        // A state directory whose path is too long for a socket, so the
        // short directory of D26 is in use for every credential.
        let tmp = tempfile::Builder::new()
            .prefix(&format!("csp-session-cleanup-{}", "x".repeat(60)))
            .tempdir()
            .expect("the long temporary directory");
        let key = "9ee0c1e4a2b3d4f0";
        let run = tmp.path().join("creds").join(key).join("run");
        std::fs::create_dir_all(&run).expect("the run directory");
        std::fs::write(run.join("a.sock"), "").expect("the first socket file");
        std::fs::write(run.join("b.sock"), "").expect("the second socket file");
        std::fs::write(run.join("keep.txt"), "").expect("a file that is no socket");
        // The short directory the rule uses: below the first temp candidate
        // whose longest socket path fits — the temp directory of the
        // environment first, then /tmp (the tests must not depend on the
        // length of `TMPDIR`, as the tests of `relay.rs` put it).
        let candidates = [std::env::temp_dir(), std::path::PathBuf::from("/tmp")];
        let short_parent = candidates
            .iter()
            .map(|candidate| candidate.join(format!("claude-subscription-proxy-{key}")))
            .find(|parent| {
                parent
                    .join("run")
                    .join(format!("{}{}", "0".repeat(32), ".sock"))
                    .as_os_str()
                    .len()
                    < 107
            })
            .expect("/tmp always carries a fitting path in the tests");
        let short = short_parent.join("run");
        let _ = std::fs::remove_dir_all(&short_parent);
        std::fs::create_dir_all(&short).expect("the short directory");
        std::fs::write(short.join("c.sock"), "").expect("the third socket file");

        let config = test_config(tmp.path(), std::path::Path::new("/bin/true"), &[]);
        let removed = cleanup_stale_sockets(&config).expect("the cleanup must work");
        assert_eq!(removed, 3, "every socket file goes: {removed}");
        assert!(!run.join("a.sock").exists());
        assert!(!run.join("b.sock").exists());
        assert!(!short.join("c.sock").exists());
        assert!(
            run.join("keep.txt").exists(),
            "a file that is no socket stays"
        );

        // The test cleans up after itself.
        let _ = std::fs::remove_dir_all(&short_parent);
    }

    // ---- 2.1.3 to 2.1.6: the first turn ----

    #[tokio::test]
    async fn first_turn_with_a_relay_call_awaits_results() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&relay_response_events("msg_1", "toolu_1"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the first turn must answer with a response");
        };
        // The call is translated back to the caller's name, and the stop
        // reason follows the tool_use block.
        assert_eq!(message["content"][0]["name"], "read");
        assert_eq!(message["stop_reason"], "tool_use");
        // The session waits for the results.
        assert_eq!(*handle.state.borrow(), SessionState::AwaitingResults);
        {
            let expected = handle
                .expected
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(expected.len(), 1);
            assert_eq!(expected[0].tool_use_id, "toolu_1");
            assert_eq!(expected[0].sanitized_name, "read");
            assert_eq!(expected[0].canonical_input, "{}");
        }
        close_and_wait(&handle).await;
    }

    #[tokio::test]
    async fn system_init_without_the_relay_server_gives_502() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(false)),
            &[answer(&final_answer_events("msg_1", "should not arrive"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the check must fail the turn");
        let TurnOutcome::Failed(error) = outcome else {
            panic!("the missing relay server must fail the turn");
        };
        assert_eq!(error.status().as_u16(), 502);
        assert_eq!(error.error_type(), "upstream_error");
        assert!(
            error
                .message()
                .starts_with("relay MCP server not connected:"),
            "message: {}",
            error.message()
        );
        // The session ended with the check.
        assert!(wait_closed(&handle, 2).await, "the session must close");
    }

    /// A CLI that writes NO `system/init` at all (the probe `noinit`): the
    /// check at the init event never runs, so the first completion of the
    /// model response catches it — the waiters get the 502 of the failed
    /// check with the detail that names what is missing, and the session
    /// ends (04-03, "The `system/init` check"; 04-04, "Death of the
    /// process", row 3). No report is published, so no `turn ok` line can
    /// ride on the turn.
    #[tokio::test]
    async fn a_missing_system_init_is_caught_at_the_first_completion() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // `stub_script` with no init prints nothing before the loop: the
        // stand-in answers the first stdin line with the final answer, so
        // the completion arrives without a seen `system/init`.
        let script = stub_script(
            None,
            &[answer(&final_answer_events("msg_1", "answer without init"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the missing init must end the turn");
        let TurnOutcome::Failed(error) = outcome else {
            panic!("the missing init must fail the turn: {outcome:?}");
        };
        assert_eq!(error.status().as_u16(), 502);
        assert_eq!(error.error_type(), "upstream_error");
        assert_eq!(
            error.message(),
            "relay MCP server not connected: missing",
            "message: {}",
            error.message()
        );
        // The session ended, and the registry is clean.
        assert!(wait_closed(&handle, 2).await, "the session must close");
        assert!(
            registry.get(&handle.id).is_none(),
            "the session left the registry"
        );
        // The turn failed before a response was published: no report, so
        // the route cannot write a `turn ok` line for it.
        assert!(handle.last_turn().is_none());
        let text = captured_text(&buffer);
        assert!(
            !text.contains("turn ok"),
            "the failed turn writes no `turn ok` line: {text}"
        );
    }

    #[tokio::test]
    async fn system_init_with_the_relay_server_passes() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "the answer"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the connected relay server must pass the check");
        };
        assert_eq!(message["content"][0]["text"], "the answer");
        assert_eq!(*handle.state.borrow(), SessionState::Idle);
        close_and_wait(&handle).await;
    }

    // ---- 2.1.3: the continuations ----

    #[tokio::test]
    async fn new_user_message_continuation_writes_one_line() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let stdin_log = tmp.path().join("stdin.log");
        // The second answer waits for the signal of the test, so the
        // accepted continuation is observable without a sleep against a
        // sleep.
        let signal = signal_file("new-user-continuation");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "first answer")),
                wait_and_answer(&signal, &final_answer_events("msg_2", "second answer")),
            ],
            Some(&stdin_log),
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        let TurnOutcome::Response(first) = outcome else {
            panic!("the first turn must answer with a response");
        };
        assert_eq!(first["content"][0]["text"], "first answer");
        // Two new user messages ride as ONE user turn.
        let tail = vec![user_message("first new"), user_message("second new")];
        let continuing = handle.clone();
        let wait = tokio::spawn(async move { continuing.continue_with(tail, None).await });
        // The transcript holds the four hashes of the accepted continuation:
        // the first request, the response of turn 1, and the two user
        // messages. The answer cannot have arrived — the stub waits for the
        // signal of the test.
        let assistant_one = Message {
            role: "assistant".to_string(),
            content: json!([{ "type": "text", "text": "first answer" }]),
        };
        let accepted: Vec<MessageHash> = [
            matching::message_hash(&user_message("hello")),
            matching::message_hash(&assistant_one),
            matching::message_hash(&user_message("first new")),
            matching::message_hash(&user_message("second new")),
        ]
        .to_vec();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let ready = {
                    let transcript = handle
                        .transcript
                        .read()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *transcript == accepted
                };
                if ready {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the accepted continuation must appear in the transcript");
        assert_eq!(*handle.state.borrow(), SessionState::Turning);
        std::fs::write(&signal, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("in time")
            .expect("joined");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the continuation must answer with a response");
        };
        assert_eq!(message["content"][0]["text"], "second answer");
        assert_eq!(*handle.state.borrow(), SessionState::Idle);
        // One line on stdin for the two messages: the first line and the
        // continuation line.
        let log = std::fs::read_to_string(&stdin_log).expect("the log must read");
        assert_eq!(log.lines().count(), 2, "one continuation line: {log}");
        // The response the proxy returned is the fifth entry of the
        // transcript: it must be, or the next request would never match a
        // prefix again.
        let assistant_two = Message {
            role: "assistant".to_string(),
            content: json!([{ "type": "text", "text": "second answer" }]),
        };
        {
            let transcript = handle
                .transcript
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(transcript.len(), 5);
            assert_eq!(transcript[4], matching::message_hash(&assistant_two));
        }
        let _ = std::fs::remove_file(&signal);
        close_and_wait(&handle).await;
    }

    #[tokio::test]
    async fn tool_results_with_the_expected_ids_are_accepted() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&relay_response_events("msg_1", "toolu_1"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // The results answer exactly the expected call.
        let tail = vec![tool_result_message("toolu_1", "42")];
        let continuing = handle.clone();
        let wait = tokio::spawn(async move { continuing.continue_with(tail, None).await });
        // The state becomes Turning while the turn runs.
        let mut receiver = handle.state.subscribe();
        let saw_turning = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if *receiver.borrow_and_update() == SessionState::Turning {
                    return true;
                }
                if receiver.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await
        .expect("the state must reach Turning");
        assert!(saw_turning);
        // The close ends the turn and the session.
        close_and_wait(&handle).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), wait).await;
    }

    #[tokio::test]
    async fn tool_results_with_other_ids_are_a_mismatch() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&relay_response_events("msg_1", "toolu_1"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // Another id than the expected one: a mismatch. No turn is in
        // flight (the response of the first turn went out), so the stale
        // session closes after the reply.
        let tail = vec![tool_result_message("toolu_other", "42")];
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.continue_with(tail, None))
                .await
                .expect("the mismatch must answer at once");
        assert!(matches!(
            outcome,
            TurnOutcome::FallBack(FallbackReason::Mismatch)
        ));
        assert!(!handle.is_alive(), "the stale session closes");
        assert!(wait_closed(&handle, 2).await, "the session must close");
    }

    #[tokio::test]
    async fn a_new_user_message_while_results_are_expected_is_a_mismatch() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&relay_response_events("msg_1", "toolu_1"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // A new user message in AwaitingResults: the wrong kind for the
        // state. No turn is in flight, so the stale session closes after
        // the reply.
        let tail = vec![user_message("hello again")];
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.continue_with(tail, None))
                .await
                .expect("the mismatch must answer at once");
        assert!(matches!(
            outcome,
            TurnOutcome::FallBack(FallbackReason::Mismatch)
        ));
        assert!(!handle.is_alive(), "the stale session closes");
        assert!(wait_closed(&handle, 2).await, "the session must close");
    }

    // ---- 2.4.3: the repeated request ----

    #[tokio::test]
    async fn repeated_continuation_joins_the_running_turn() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The second answer waits for the signal of the test: the turn is
        // still in flight when the repeated request arrives, whatever the
        // scheduler does.
        let signal = signal_file("repeated-joins");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "one")),
                wait_and_answer(&signal, &final_answer_events("msg_2", "two")),
            ],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // Two requests with the same tail while the turn runs: both attach
        // to the turn and receive the same response.
        let first = handle.clone();
        let one = tokio::spawn(async move {
            first
                .continue_with(vec![user_message("new question")], None)
                .await
        });
        // The turn started: the stub waits for the signal, so no answer can
        // have arrived when the repeated request is sent.
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the continuation must start the turn");
        let second = handle.clone();
        let two = tokio::spawn(async move {
            second
                .continue_with(vec![user_message("new question")], None)
                .await
        });
        // The turn is still in flight at the join: if the answer had
        // arrived, the repeated request would have taken the stored
        // response instead of joining, and this test would silently test
        // the wrong rule.
        assert_eq!(
            *handle.state.borrow(),
            SessionState::Turning,
            "the turn is still in flight at the join"
        );
        std::fs::write(&signal, "").expect("the signal must write");
        let outcome_one = tokio::time::timeout(Duration::from_secs(6), one)
            .await
            .expect("in time")
            .expect("joined");
        let outcome_two = tokio::time::timeout(Duration::from_secs(6), two)
            .await
            .expect("in time")
            .expect("joined");
        let TurnOutcome::Response(message_one) = outcome_one else {
            panic!("the first request must receive the response");
        };
        let TurnOutcome::Response(message_two) = outcome_two else {
            panic!("the repeated request must attach to the turn");
        };
        assert_eq!(message_one, message_two, "both receive the same response");
        let _ = std::fs::remove_file(&signal);
        close_and_wait(&handle).await;
    }

    #[tokio::test]
    async fn repeated_continuation_after_the_turn_gets_the_stored_response() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let stdin_log = tmp.path().join("stdin.log");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "one")),
                answer(&final_answer_events("msg_2", "two")),
            ],
            Some(&stdin_log),
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            handle.continue_with(vec![user_message("new question")], None),
        )
        .await
        .expect("the continuation must answer");
        let TurnOutcome::Response(stored) = outcome else {
            panic!("the continuation must answer with a response");
        };
        // The route reaches rule 2 with an EMPTY tail: the request is the
        // conversation up to the stored response, with nothing new. The
        // stored response goes out again without a second CLI turn.
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            handle.continue_with(Vec::new(), None),
        )
        .await
        .expect("the empty tail must answer at once");
        let TurnOutcome::Response(repeated) = outcome else {
            panic!("the empty tail must receive the stored response");
        };
        assert_eq!(repeated, stored, "byte-equal to the stored response");
        // A non-empty tail that equals the last accepted continuation is a
        // replay: flat, and the session stays.
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            handle.continue_with(vec![user_message("new question")], None),
        )
        .await
        .expect("the replay must answer at once");
        assert!(
            matches!(outcome, TurnOutcome::StaysBehind(FallbackReason::Shape)),
            "the replay runs flat while the session stays: {outcome:?}"
        );
        assert!(handle.is_alive(), "the replay leaves the session alive");
        // Only two lines were written on stdin: the first line and the one
        // continuation.
        let log = std::fs::read_to_string(&stdin_log).expect("the log must read");
        assert_eq!(log.lines().count(), 2, "no second turn: {log}");
        close_and_wait(&handle).await;
    }

    /// A new user message while a turn runs: the right kind (the plan's
    /// continuation table) for the wrong state — the reason is
    /// `mismatch`, the request runs flat, and the session stays.
    #[tokio::test]
    async fn a_new_user_message_during_a_running_turn_is_mismatch_and_the_session_stays() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The second answer waits for the signal of the test: the turn is
        // still in flight when the different tail arrives.
        let signal = signal_file("new-user-in-turn");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "one")),
                wait_and_answer(&signal, &final_answer_events("msg_2", "two")),
            ],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // The first request starts the turn; a new user message while it
        // runs makes a fresh start and leaves the session alone.
        let tail_a = vec![user_message("first continuation")];
        let continuing = handle.clone();
        let one = tokio::spawn(async move { continuing.continue_with(tail_a, None).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the continuation must start the turn");
        let tail_b = vec![user_message("another question")];
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.continue_with(tail_b, None))
                .await
                .expect("the refusal must answer at once");
        assert!(
            matches!(outcome, TurnOutcome::StaysBehind(FallbackReason::Mismatch)),
            "the request runs flat while the session stays: {outcome:?}"
        );
        // The session stays, and the running turn finishes.
        assert!(handle.is_alive());
        assert_eq!(*handle.state.borrow(), SessionState::Turning);
        std::fs::write(&signal, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(6), one)
            .await
            .expect("in time")
            .expect("joined");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let _ = std::fs::remove_file(&signal);
        close_and_wait(&handle).await;
    }

    /// A text block next to the tool results while a turn runs: another
    /// form of tail — the reason is `shape`, the request runs flat, and
    /// the session stays.
    #[tokio::test]
    async fn a_mixed_tail_during_a_running_turn_is_shape_and_the_session_stays() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let signal = signal_file("mixed-tail");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "one")),
                wait_and_answer(&signal, &final_answer_events("msg_2", "two")),
            ],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let tail_a = vec![user_message("first continuation")];
        let continuing = handle.clone();
        let one = tokio::spawn(async move { continuing.continue_with(tail_a, None).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the continuation must start the turn");
        // Text next to a tool result is neither a tool-results tail nor a
        // new-user tail: another form.
        let tail_b = vec![Message {
            role: "user".to_string(),
            content: json!([
                { "type": "text", "text": "and also" },
                { "type": "tool_result", "tool_use_id": "toolu_x", "content": "42" }
            ]),
        }];
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.continue_with(tail_b, None))
                .await
                .expect("the refusal must answer at once");
        assert!(
            matches!(outcome, TurnOutcome::StaysBehind(FallbackReason::Shape)),
            "the request runs flat while the session stays: {outcome:?}"
        );
        // The session stays, and the running turn finishes.
        assert!(handle.is_alive());
        assert_eq!(*handle.state.borrow(), SessionState::Turning);
        std::fs::write(&signal, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(6), one)
            .await
            .expect("in time")
            .expect("joined");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let _ = std::fs::remove_file(&signal);
        close_and_wait(&handle).await;
    }

    // ---- 2.4.5: death, the turn limit ----

    #[tokio::test]
    async fn process_death_during_a_turn_is_dead() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The script exits 1 with no output after the first line.
        let script = "#!/bin/sh\nwhile IFS= read -r line; do\n  exit 1\ndone\n";
        let bin = write_stub(tmp.path(), script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(10), handle.first_outcome())
            .await
            .expect("the death must end the turn");
        assert!(matches!(
            outcome,
            TurnOutcome::FallBack(FallbackReason::Dead)
        ));
        // The session ended with the process.
        assert!(wait_closed(&handle, 2).await, "the session must close");
    }

    #[tokio::test]
    async fn the_turn_limit_is_timeout() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // A script that sleeps, and a turn limit of one second.
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nexec sleep 30\n",
            sh_quote(&init_line(true))
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[("PROXY_SUBPROCESS_TIMEOUT", "1")]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(10), handle.first_outcome())
            .await
            .expect("the deadline must end the turn");
        assert!(matches!(
            outcome,
            TurnOutcome::FallBack(FallbackReason::Timeout)
        ));
        assert!(wait_closed(&handle, 2).await, "the session must close");
    }

    /// A stand-in that closes its stdout and stays alive (the probe
    /// `wedge`): the wait for the exit is bounded (`EXIT_WAIT_SECS`), the
    /// loop kills the process group at the bound, and the session ends
    /// with what arrived — the caller was served, the registry is clean,
    /// and no process of the group survives.
    #[tokio::test]
    async fn a_cli_that_stays_alive_after_its_output_ends_does_not_wedge_the_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nwhile IFS= read -r line; do\n  printf '%s\\n' {}\n  exec 1>&-\n  sleep 120\n  exit 9\ndone\n",
            sh_quote(&init_line(true)),
            sh_quote(&final_answer_events("msg_1", "the answer")),
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let started = Instant::now();
        let outcome = tokio::time::timeout(Duration::from_secs(8), handle.first_outcome())
            .await
            .expect("the bound of the wait must end the turn");
        // The answer was complete before the stdout ended: the caller is
        // served. The wedge is what happens AFTERWARDS — without the
        // bound, the wait for the exit would hold the session (and its
        // slot) forever.
        assert!(
            matches!(outcome, TurnOutcome::Response(_)),
            "the outcome: {outcome:?}"
        );
        // The session ends at the bound of the wait: the loop kills the
        // process group, and the reason is `signal` — the proxy itself
        // ended the process, so no exit status exists.
        assert!(
            wait_closed(&handle, 8).await,
            "the session must close at the bound of the wait: {elapsed:?}",
            elapsed = started.elapsed()
        );
        assert!(
            started.elapsed() < Duration::from_secs(9),
            "the close must arrive within about 6 s of the answer"
        );
        assert!(registry.get(&handle.id).is_none());
        let text = captured_text(&buffer);
        assert!(
            text.contains("session lost sess=") && text.contains("reason=signal"),
            "the killed group logs `reason=signal`: {text}"
        );
        // No process of the group survives: the stand-in and its `sleep`
        // were SIGKILLed with the group.
        let marker = bin.display().to_string();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !proc_cmdlines()
                .iter()
                .any(|command| command.contains(&marker))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            !proc_cmdlines()
                .iter()
                .any(|command| command.contains(&marker)),
            "no process of the wedged group stays alive"
        );
    }

    /// The command lines of the running processes, from `/proc`: the test
    /// scans them the way the review probes do, to prove that a killed
    /// group left nothing behind.
    fn proc_cmdlines() -> Vec<String> {
        let mut found = Vec::new();
        let entries = match std::fs::read_dir("/proc") {
            Ok(entries) => entries,
            Err(_) => return found,
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.chars().all(|character| character.is_ascii_digit()) {
                continue;
            }
            if let Ok(command) = std::fs::read_to_string(entry.path().join("cmdline")) {
                found.push(command.replace('\0', " "));
            }
        }
        found
    }

    /// The process dies while the session waits for the results of a
    /// relay response: the response went out, no request waits for a
    /// turn, and the death writes the `session lost` line with the exit
    /// code. The next request is a fresh start.
    #[tokio::test]
    async fn a_death_while_awaiting_results_logs_session_lost() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The stand-in answers the first stdin line with a relay response
        // and then exits 7: the session publishes the response (the
        // caller gets it) and sits in `AwaitingResults` when the process
        // dies. The exit waits for the signal file of the test, so the
        // state below is observed before the loop can process the death
        // — the order is deterministic instead of a sleep against a
        // sleep.
        let signal = signal_file("death-while-awaiting");
        // The wait polls the signal file with `sleep`, the same portable
        // form the wait arms of `wait_and_answer` use (`/bin/sh` is dash
        // in the production image, and its `read` has no `-t` option). A
        // test that fails before it writes the signal leaves no orphan
        // behind anyway: the dropped runtime ends the CLI through
        // `kill_on_drop`, and the `Drop` of the signal removes the file.
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nwhile IFS= read -r line; do\n  printf '%s\\n' {}\n  while [ ! -f {} ]; do sleep 0.05; done\n  exit 7\ndone\n",
            sh_quote(&init_line(true)),
            sh_quote(&relay_response_events("msg_1", "toolu_1")),
            sh_quote(&signal.display().to_string()),
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the relay response must arrive");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        assert_eq!(*handle.state.borrow(), SessionState::AwaitingResults);
        // The state is observed: the stand-in may exit now. The death:
        // the `session lost` line names the exit code, and the session
        // leaves the registry.
        std::fs::write(&signal, b"").expect("write the signal");
        assert!(
            wait_closed(&handle, 3).await,
            "the death must end the session: {}",
            captured_text(&buffer)
        );
        assert!(registry.get(&handle.id).is_none());
        let text = captured_text(&buffer);
        assert!(
            text.contains("session lost sess=") && text.contains("reason=exit 7"),
            "the death while waiting logs the exit code: {text}"
        );
    }

    /// The process dies while the session is idle: the same `session lost`
    /// line with the exit code, and the registry is clean.
    #[tokio::test]
    async fn a_death_while_idle_logs_session_lost() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The stand-in answers the first stdin line with a final answer
        // (the session goes idle) and then exits 7. The exit waits for
        // the signal file of the test, so the idle state below is
        // observed before the loop can process the death — the order is
        // deterministic instead of a sleep against a sleep.
        let signal = signal_file("death-while-idle");
        // The wait polls the signal file with `sleep`, the same portable
        // form the wait arms of `wait_and_answer` use (`/bin/sh` is dash
        // in the production image, and its `read` has no `-t` option). A
        // test that fails before it writes the signal leaves no orphan
        // behind anyway: the dropped runtime ends the CLI through
        // `kill_on_drop`, and the `Drop` of the signal removes the file.
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nwhile IFS= read -r line; do\n  printf '%s\\n' {}\n  while [ ! -f {} ]; do sleep 0.05; done\n  exit 7\ndone\n",
            sh_quote(&init_line(true)),
            sh_quote(&final_answer_events("msg_1", "the answer")),
            sh_quote(&signal.display().to_string()),
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        assert_eq!(*handle.state.borrow(), SessionState::Idle);
        // The state is observed: the stand-in may exit now.
        std::fs::write(&signal, b"").expect("write the signal");
        // The death while idle.
        assert!(
            wait_closed(&handle, 3).await,
            "the death must end the session: {}",
            captured_text(&buffer)
        );
        assert!(registry.get(&handle.id).is_none());
        let text = captured_text(&buffer);
        assert!(
            text.contains("session lost sess=") && text.contains("reason=exit 7"),
            "the death while idle logs the exit code: {text}"
        );
    }

    #[tokio::test]
    async fn the_result_event_line_carries_the_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The stand-in answers the first line and stays alive; the test
        // closes the session at the end. The `result` event carries its
        // OWN usage — the numbers the `result event` line prints
        // (04-09-observability.md).
        let result_with_usage = json!({
            "type": "result", "subtype": "success", "total_cost_usd": 0.0,
            "usage": { "input_tokens": 21, "output_tokens": 6,
                       "cache_read_input_tokens": 210,
                       "cache_creation_input_tokens": 220 },
        })
        .to_string();
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nwhile IFS= read -r line; do\n  printf '%s\\n' {}\n  sleep 30\ndone\n",
            sh_quote(&init_line(true)),
            sh_quote(&format!(
                "{}\n{}",
                assistant_event("msg_1", &[text_block("the answer")]),
                result_with_usage
            )),
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // The debug line of the `result` event (04-09): the id8 of the
        // session, and the numbers of the event itself — the running
        // cost total (the stand-in writes 0.0) and the usage the event
        // carries. The observation O7 compares these lines with the
        // `turn ok` lines.
        let id8 = handle.id[..8].to_string();
        let text = captured_text(&buffer);
        assert!(
            text.contains(&format!(
                "result event sess={id8} cost_usd=0 in=21 out=6 cache_r=210 cache_w=220"
            )),
            "the live turn logs the result event line: {text}"
        );
        // The session ends; the stand-in comes with it.
        handle.close(CloseReason::Shutdown);
        assert!(wait_closed(&handle, 2).await, "the session must close");
    }

    // ---- 2.4.4: the caller that went away ----

    #[tokio::test]
    async fn caller_gone_closes_the_session_after_the_grace() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nwhile IFS= read -r line; do\n  sleep 30\ndone\n",
            sh_quote(&init_line(true))
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[("PROXY_SESSION_ABORT_GRACE", "1")]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        // The caller attaches, then goes away while the turn runs.
        let guard = handle.attached.attach();
        drop(guard);
        // The grace time of one second ends the session within three.
        assert!(
            wait_closed(&handle, 3).await,
            "the session must close after the grace time"
        );
    }

    #[tokio::test]
    async fn a_new_attach_stops_the_grace() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nwhile IFS= read -r line; do\n  sleep 30\ndone\n",
            sh_quote(&init_line(true))
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[("PROXY_SESSION_ABORT_GRACE", "1")]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        // The caller goes away, and a new request attaches in the grace
        // time: the timer stops, and the session outlives the grace time.
        let guard = handle.attached.attach();
        drop(guard);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let guard = handle.attached.attach();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(handle.is_alive(), "the new attach stopped the grace timer");
        drop(guard);
        assert!(
            wait_closed(&handle, 3).await,
            "the session closes when the caller is gone for good"
        );
    }

    // ---- 2.4.6: the empty reply ----

    #[tokio::test]
    async fn empty_reply_gets_a_corrective_turn() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let stdin_log = tmp.path().join("stdin.log");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&empty_reply_events("msg_1")),
                answer(&final_answer_events("msg_2", "real answer")),
            ],
            Some(&stdin_log),
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the corrective turn must answer");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the corrective reply is the response of the request");
        };
        assert_eq!(message["content"][0]["text"], "real answer");
        assert_eq!(*handle.state.borrow(), SessionState::Idle);
        // The corrective line was written as the second stdin line.
        let log = std::fs::read_to_string(&stdin_log).expect("the log must read");
        assert_eq!(log.lines().count(), 2, "the corrective line: {log}");
        // The corrective exchange is not in the transcript: the first
        // request and the reply of the caller.
        {
            let transcript = handle
                .transcript
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(transcript.len(), 2);
        }
        close_and_wait(&handle).await;
    }

    #[tokio::test]
    async fn a_second_empty_reply_gives_run_flat() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&empty_reply_events("msg_1")),
                answer(&empty_reply_events("msg_2")),
            ],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the second empty reply must end the turn");
        assert!(matches!(outcome, TurnOutcome::RunFlat));
        // The session ends; the request runs flat (D29).
        assert!(wait_closed(&handle, 3).await, "the session must close");
        assert!(!handle.is_alive());
    }

    // ---- 2.4.5: compaction, and the late relay block ----

    #[tokio::test]
    async fn compact_boundary_ends_the_session_after_the_response() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The CLI compacts, then answers the turn.
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&format!(
                "{}\n{}",
                compact_line(),
                final_answer_events("msg_1", "after compaction")
            ))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the response must go out first");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the response goes out before the session closes");
        };
        assert_eq!(message["content"][0]["text"], "after compaction");
        // Then the session closes with `compacted`.
        assert!(
            wait_closed(&handle, 3).await,
            "the session closes after the response"
        );
    }

    #[tokio::test]
    async fn a_late_relay_block_ends_the_session_as_unrelayed() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The response completes with one relay call; a second relay block
        // of the same model response arrives afterwards.
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; {}; sleep 0.2; {}; sleep 30",
                print_events(&assistant_event(
                    "msg_1",
                    &[relay_tool_block("toolu_1", "read")]
                )),
                print_events(&message_stop_line()),
                print_events(&assistant_event(
                    "msg_1",
                    &[relay_tool_block("toolu_2", "search")]
                ))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the response with the call must go out");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the response with the relay call goes to the caller");
        };
        assert_eq!(message["content"][0]["name"], "read");
        // The late block ends the session.
        assert!(
            wait_closed(&handle, 3).await,
            "the late block ends the session"
        );
    }

    // ---- 2.1.5: the buffers, and the usage ----

    #[tokio::test]
    async fn buffers_are_cut_per_turn() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // Turn one prints noise on stdout and stderr; turn two prints the
        // limit wording on stdout and exits 1. The classification of turn
        // two must read only what turn two printed.
        let script = stub_script(
            Some(&init_line(true)),
            &[
                format!(
                    "echo NOISE-ONE-STDOUT; echo NOISE-ONE-STDERR >&2; {}",
                    print_events(&final_answer_events("msg_1", "first answer"))
                ),
                format!("{}; exit 1", print_events("you hit your usage limit")),
            ],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let tail = vec![user_message("second turn")];
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.continue_with(tail, None))
                .await
                .expect("the death must end the turn");
        let TurnOutcome::Failed(error) = outcome else {
            panic!("the exhausted subscription is a 429");
        };
        assert_eq!(error.status().as_u16(), 429);
        assert!(
            error.message().contains("usage limit"),
            "the evidence of this turn rides: {}",
            error.message()
        );
        assert!(
            !error.message().contains("NOISE-ONE"),
            "the buffers of the earlier turn are gone: {}",
            error.message()
        );
        close_and_wait(&handle).await;
    }

    #[tokio::test]
    async fn usage_counts_once_per_message_id() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // Three blocks of one model response: the CLI writes one `assistant`
        // event per block, all with the same message id.
        let response = [
            assistant_event("msg_u", &[text_block("a")]),
            assistant_event("msg_u", &[text_block("b")]),
            assistant_event("msg_u", &[text_block("c")]),
            message_stop_line(),
            result_line(),
        ]
        .join("\n");
        let script = stub_script(Some(&init_line(true)), &[answer(&response)], None);
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the response must arrive");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the response must arrive");
        };
        // Every block rides, and the stop reason follows the text.
        assert_eq!(
            message["content"].as_array().map(Vec::len),
            Some(3),
            "every block rides: {message}"
        );
        assert_eq!(message["stop_reason"], "end_turn");
        // The summed totals count the usage once per message id: three
        // events share one id, so a sum over the events would report 30.
        let report = handle.last_turn().expect("the response published a report");
        assert_eq!(
            report.usage.input, 10,
            "one response, not three: {report:?}"
        );
        assert_eq!(report.usage.output, 5);
        assert_eq!(report.usage.cache_read, 100);
        assert_eq!(report.usage.cache_write, 200);
        close_and_wait(&handle).await;
    }

    /// The first turn of a session whose CLI writes the three lines of an
    /// exhausted subscription — the `rate_limit_event` with the rejected
    /// status, the synthetic notice as an `assistant` event, the `result`
    /// event — and stays alive on its open stdin, as the real CLI of a
    /// live session does after a failed turn (the capture of 2026-12-17,
    /// CLI 2.1.345). The waiter gets the 429 of the contract, never a
    /// response: the type is `rate_limit_error`, the `retry-after` rides
    /// from the reset of the event, the session is gone — and the
    /// failure's exit is the proxy's own SIGINT, because no exit would
    /// come on its own (04-04, "Fallback reasons").
    #[tokio::test]
    async fn an_exhausted_subscription_turn_gives_429_and_never_a_response() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // One arm: the three lines of the capture, then the wait on stdin
        // — a CLI that stays alive, until the proxy ends its process.
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; while IFS= read -r x; do :; done",
                print_events(&limit_notice_events(
                    "You've hit your org's monthly spend limit"
                ))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(10), handle.first_outcome())
            .await
            .expect("the exit must end the turn");
        let TurnOutcome::Failed(error) = outcome else {
            panic!("the notice never rides to the caller as the answer");
        };
        assert_eq!(error.status().as_u16(), 429);
        assert!(
            matches!(error, ApiError::RateLimited { .. }),
            "the exhausted subscription is the 429 of the contract: {error:?}"
        );
        assert_eq!(error.error_type(), "rate_limit_error");
        assert!(
            error
                .headers()
                .iter()
                .any(|(name, _)| *name == "retry-after"),
            "the reset of the event is in the future: {:?}",
            error.headers()
        );
        assert!(
            error.message().contains("claude exit -2"),
            "the proxy ended the process of the failed turn, and the exit \
             names the signal: {}",
            error.message()
        );
        // The session is gone with the 429 (not a fallback).
        assert!(
            wait_closed(&handle, 3).await,
            "the session closes with the 429"
        );
    }

    // ---- 2.1.4: the end-of-response signals ----

    #[tokio::test]
    async fn a_final_answer_that_pauses_after_message_stop_is_not_cut() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The script pauses 300 ms between the `message_stop` line and the
        // `assistant` event. No call was seen, so the quiet period is not
        // armed: the answer comes back whole.
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; {}; {}; sleep 0.3; {}; {}",
                print_events(&message_start_line("msg_p")),
                print_events(&content_block_start_line()),
                print_events(&message_stop_line()),
                print_events(&assistant_event("msg_p", &[text_block("the whole answer")])),
                print_events(&result_line())
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let started = Instant::now();
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the pause must not cut the answer");
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "the loop waits out the pause: {:?}",
            started.elapsed()
        );
        let TurnOutcome::Response(message) = outcome else {
            panic!("the answer must arrive");
        };
        assert_eq!(message["content"][0]["text"], "the whole answer");
        assert_eq!(message["stop_reason"], "end_turn");
        close_and_wait(&handle).await;
    }

    #[tokio::test]
    async fn the_quiet_period_completes_a_window_after_a_call() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The stream announces two blocks and closes both, no
        // `message_stop` arrives — the CLI froze before the end of its
        // stream, the domain the amendment of 2026-12-17 leaves D32 (after
        // a seen `message_stop` a pause is a slow writer, not a CLI frozen
        // at its call). The test sends the `tools/call` through the
        // relay-calls channel, and the script has answered with ONE
        // `assistant` event (one relay block): the quiet period ends the
        // window with the block that it holds.
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; {}; {}; {}; {}; {}; sleep 30",
                print_events(&message_start_line("msg_q")),
                print_events(&content_block_start_line()),
                print_events(&content_block_stop_line()),
                print_events(&content_block_start_line()),
                print_events(&content_block_stop_line()),
                print_events(&assistant_event(
                    "msg_q",
                    &[relay_tool_block("toolu_q", "read")]
                ))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        // The stream lines were read by now; the call marks the stream over.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let started = Instant::now();
        handle
            .relay_calls
            .send(shim::RelayCall {
                json_rpc_id: json!(1),
                name: "read".to_string(),
                arguments: json!({}),
            })
            .await
            .expect("the loop reads the relay calls");
        let outcome = tokio::time::timeout(Duration::from_secs(3), handle.first_outcome())
            .await
            .expect("the quiet period must complete the window");
        // The outcome arrives after the quiet period of about 100 ms, long
        // before the script's silence ends.
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(cli::QUIET_PERIOD_MS),
            "the quiet period holds its deadline: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "the quiet period ends the window early: {elapsed:?}"
        );
        let TurnOutcome::Response(message) = outcome else {
            panic!("the window completes with the block that it holds");
        };
        assert_eq!(
            message["content"].as_array().map(Vec::len),
            Some(1),
            "one block: {message}"
        );
        assert_eq!(message["content"][0]["name"], "read");
        assert_eq!(message["stop_reason"], "tool_use");
        close_and_wait(&handle).await;
    }

    // ---- review: the stdin writes must not wedge the actor ----

    /// A stub that prints the init line and then sleeps without reading
    /// stdin again: a write of 1 MB blocks in the pipe, and the turn limit
    /// of one second must end the turn with `timeout`, not wedge the loop.
    #[tokio::test]
    async fn a_first_line_that_the_cli_does_not_read_times_out() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nsleep 30\n",
            sh_quote(&init_line(true))
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[("PROXY_SUBPROCESS_TIMEOUT", "1")]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        // The 1 MB first line: the pipe takes a pipe buffer, and the write
        // waits for the CLI to read — which it never does.
        let first_line = big_user_line(1024 * 1024);
        let handle = start_test_session(
            &registry,
            &config,
            &credential,
            &tools,
            &first_line,
            &[user_message("hello")],
        )
        .await;
        let started = Instant::now();
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the deadline must end the turn");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(900) && elapsed < Duration::from_secs(4),
            "the timeout fires at the limit, not later: {elapsed:?}"
        );
        assert!(matches!(
            outcome,
            TurnOutcome::FallBack(FallbackReason::Timeout)
        ));
        assert!(wait_closed(&handle, 2).await, "the session must close");
    }

    /// A continuation of 200 KB to a CLI that has stopped reading stdin
    /// (it exec'd into a sleep after its first answer): the write waits in
    /// the pipe, and the turn deadline ends the turn with `timeout`.
    #[tokio::test]
    async fn a_continuation_that_the_cli_does_not_read_times_out() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // After the first answer the stub replaces itself with a sleep: it
        // never reads the second line.
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; exec sleep 30",
                print_events(&final_answer_events("msg_1", "one"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[("PROXY_SUBPROCESS_TIMEOUT", "1")]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let started = Instant::now();
        let tail = vec![user_message(&"y".repeat(200 * 1024))];
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.continue_with(tail, None))
                .await
                .expect("the deadline must end the turn");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(900) && elapsed < Duration::from_secs(4),
            "the timeout fires at the limit, not later: {elapsed:?}"
        );
        assert!(matches!(
            outcome,
            TurnOutcome::FallBack(FallbackReason::Timeout)
        ));
        assert!(wait_closed(&handle, 2).await, "the session must close");
    }

    /// While a continuation write waits on a CLI that does not read stdin,
    /// a `Close` command is processed: the session closes at once, long
    /// before the turn limit or the sleeping CLI ends.
    #[tokio::test]
    async fn a_close_is_processed_while_a_write_waits() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; exec sleep 30",
                print_events(&final_answer_events("msg_1", "one"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        // The turn limit is high on purpose: the close must end the
        // session, not the deadline.
        let config = test_config(tmp.path(), &bin, &[("PROXY_SUBPROCESS_TIMEOUT", "30")]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let started = Instant::now();
        let tail = vec![user_message(&"y".repeat(200 * 1024))];
        let continuing = handle.clone();
        let wait = tokio::spawn(async move { continuing.continue_with(tail, None).await });
        // The write is waiting (the turn started, the CLI is asleep).
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the continuation must start the turn");
        handle.close(CloseReason::Shutdown);
        assert!(
            wait_closed(&handle, 2).await,
            "the close is processed while the write waits"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the close ended the session long before the turn limit: {:?}",
            started.elapsed()
        );
        // The waiting request learns of the shutdown with the 503 of D18.
        let outcome = tokio::time::timeout(Duration::from_secs(2), wait)
            .await
            .expect("in time")
            .expect("joined");
        let TurnOutcome::Failed(error) = outcome else {
            panic!("the shutdown answers the waiter: {outcome:?}");
        };
        assert_eq!(error.status().as_u16(), 503);
        assert_eq!(error.error_type(), "api_error");
        assert_eq!(error.message(), "the proxy shuts down");
    }

    // ---- review: `session lost` only when no waiter was served ----

    /// `dead` and `timeout` write `session fall back` (the route's line)
    /// when a request waits for the turn, so the loop writes no
    /// `session lost` line then. With an attached request, neither the
    /// death nor the timeout logs one.
    #[tokio::test]
    async fn a_fallback_with_a_waiting_request_logs_no_session_lost() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        // (a) The death: the stub exits 1 after the first line, an attach
        //     waits for the outcome.
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = "#!/bin/sh\nwhile IFS= read -r line; do\n  exit 1\ndone\n";
        let bin = write_stub(tmp.path(), script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let waiting = handle.attached.attach();
        let outcome = tokio::time::timeout(Duration::from_secs(10), handle.first_outcome())
            .await
            .expect("the death must end the turn");
        assert!(matches!(
            outcome,
            TurnOutcome::FallBack(FallbackReason::Dead)
        ));
        drop(waiting);
        // (b) The timeout, with a waiting request too.
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nexec sleep 30\n",
            sh_quote(&init_line(true))
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[("PROXY_SUBPROCESS_TIMEOUT", "1")]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let waiting = handle.attached.attach();
        let outcome = tokio::time::timeout(Duration::from_secs(10), handle.first_outcome())
            .await
            .expect("the deadline must end the turn");
        assert!(matches!(
            outcome,
            TurnOutcome::FallBack(FallbackReason::Timeout)
        ));
        drop(waiting);
        let text = captured_text(&buffer);
        assert!(
            !text.contains("session lost"),
            "no session lost line when a request waits: {text}"
        );
    }

    /// Without a waiting request, `dead` and `timeout` write the
    /// `session lost` line. The first turn's `first_outcome` receiver is
    /// itself a waiting request, so the lost line needs a death while the
    /// session is idle, and a timeout whose only waiter went away.
    #[tokio::test]
    async fn a_fallback_without_a_request_logs_session_lost() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        // (a) The death while the session is idle: the stub answers the
        //     first turn and exits.
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; sleep 0.2; exit 1",
                print_events(&final_answer_events("msg_1", "one"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(10), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        assert!(wait_closed(&handle, 3).await, "the death ends the session");
        // (b) The timeout with no waiter: the continuation's request goes
        //     away after the turn started (its future is dropped), the stub
        //     never answers the second line, and the deadline ends the
        //     turn. The grace time is high on purpose, so the deadline
        //     fires first.
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "one")),
                "sleep 30".to_string(),
            ],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(
            tmp.path(),
            &bin,
            &[
                ("PROXY_SUBPROCESS_TIMEOUT", "1"),
                ("PROXY_SESSION_ABORT_GRACE", "30"),
            ],
        );
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(10), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let continuing = handle.clone();
        let wait = tokio::spawn(async move {
            continuing
                .continue_with(vec![user_message("new question")], None)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the continuation must start the turn");
        // The request goes away without a result: the waiter is gone.
        wait.abort();
        assert!(wait_closed(&handle, 3).await, "the deadline ends the turn");
        let text = captured_text(&buffer);
        assert!(
            text.contains("session lost sess=") && text.contains("reason=exit 1"),
            "the death logs session lost: {text}"
        );
        assert!(
            text.contains("reason=timeout"),
            "the timeout logs session lost: {text}"
        );
    }

    // ---- review: the hint of the continued request ----

    /// The hint is "the value of the session header of the latest accepted
    /// request" (04-04, "Data of a session"): it rides on the `Continue`
    /// command, the loop stores it at the acceptance — a refused request
    /// leaves the stored value, an accepted one without a header clears
    /// it — and the value itself is in no line.
    #[tokio::test]
    async fn the_hint_of_a_continuation_rides_into_the_log() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let signal = signal_file("hint");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                wait_and_answer(&signal, &final_answer_events("msg_1", "one")),
                answer(&final_answer_events("msg_2", "two")),
                answer(&final_answer_events("msg_3", "three")),
            ],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        // (a) The start had no header: the open line says hint=no. The
        //     first turn runs while the refusal of (b) arrives.
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the first turn must start");
        // (b) A refused continuation that carries a hint (tool results
        //     while a turn runs): the refusal stores nothing, and the
        //     session stays.
        let refused = tokio::time::timeout(
            Duration::from_secs(5),
            handle.continue_with(
                vec![tool_result_message("toolu_other", "42")],
                Some("refused-hint".to_string()),
            ),
        )
        .await
        .expect("the refusal must answer at once");
        assert!(
            matches!(refused, TurnOutcome::StaysBehind(FallbackReason::Mismatch)),
            "a refusal during a turn leaves the session up: {refused:?}"
        );
        assert!(handle.is_alive(), "the refusal leaves the session alive");
        // The first turn completes.
        std::fs::write(&signal, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // (c) An accepted continuation without a header: hint=no — the
        //     refused request's hint did not leak onto the handle.
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            handle.continue_with(vec![user_message("second question")], None),
        )
        .await
        .expect("the continuation must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // (d) An accepted continuation with a header: hint=yes.
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            handle.continue_with(
                vec![user_message("third question")],
                Some("conv-hint-42".to_string()),
            ),
        )
        .await
        .expect("the continuation must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let text = captured_text(&buffer);
        assert!(text.contains("session open sess="), "open line: {text}");
        let open_line = text
            .lines()
            .find(|line| line.contains("session open sess="))
            .expect("the open line");
        assert!(
            open_line.contains("hint=no"),
            "no header at open: {open_line}"
        );
        let continue_lines: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("session continue sess="))
            .collect();
        assert_eq!(
            continue_lines.len(),
            2,
            "the refused request logs no continue line: {continue_lines:?}"
        );
        assert!(
            continue_lines[0].contains("hint=no"),
            "the refused hint did not leak: {:?}",
            continue_lines[0]
        );
        assert!(
            continue_lines[1].contains("hint=yes"),
            "the accepted header shows: {:?}",
            continue_lines[1]
        );
        // No hint value ever reaches a line.
        assert!(!text.contains("conv-hint-42"), "no hint value: {text}");
        assert!(!text.contains("refused-hint"), "no hint value: {text}");
        let _ = std::fs::remove_file(&signal);
        close_and_wait(&handle).await;
    }

    // ---- review: a completion outside a turn is a late block ----

    /// The probe of the review: after the response with the relay call went
    /// out, a relay call is remembered and a late relay block completes a
    /// window that belongs to no turn. The loop must end the session with
    /// `unrelayed`, and the expected calls, the transcript and the state
    /// must stay as they are.
    #[tokio::test]
    async fn a_late_completion_without_a_turn_ends_the_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The response completes with one relay call; later, a relay call
        // and a further relay block of the same model response arrive.
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; sleep 0.2; {}; sleep 30",
                print_events(&relay_response_events("msg_1", "toolu_1")),
                print_events(&assistant_event(
                    "msg_1",
                    &[relay_tool_block("toolu_late", "search")]
                ))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the response with the call must go out");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the response with the relay call goes to the caller");
        };
        assert_eq!(message["content"][0]["name"], "read");
        // A relay call with no window of its own is remembered (D30).
        handle
            .relay_calls
            .send(shim::RelayCall {
                json_rpc_id: json!(1),
                name: "read".to_string(),
                arguments: json!({}),
            })
            .await
            .expect("the loop reads the relay calls");
        // The late block completes a window that belongs to no turn.
        assert!(
            wait_closed(&handle, 3).await,
            "the late completion ends the session"
        );
        // The real call was not lost, and the transcript holds only what
        // the caller received.
        {
            let expected = handle
                .expected
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(expected.len(), 1, "the real call stays expected");
            assert_eq!(expected[0].tool_use_id, "toolu_1");
        }
        let transcript = handle
            .transcript
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(transcript.len(), 2, "no response the caller never saw");
    }

    /// Tool results while the session is idle: the right kind for the
    /// wrong state is `mismatch` (not `shape`), and no turn is in flight,
    /// so the stale session closes after the reply.
    #[tokio::test]
    async fn tool_results_while_idle_are_a_mismatch_and_close_the_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        assert_eq!(*handle.state.borrow(), SessionState::Idle);
        let tail = vec![tool_result_message("toolu_1", "42")];
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.continue_with(tail, None))
                .await
                .expect("the mismatch must answer at once");
        assert!(matches!(
            outcome,
            TurnOutcome::FallBack(FallbackReason::Mismatch)
        ));
        assert!(!handle.is_alive(), "the stale session closes");
        assert!(wait_closed(&handle, 2).await, "the session must close");
    }

    /// The `mcp_server_errors` branch of the init check: the relay server
    /// is connected, but the CLI blamed it by name — the turn fails with
    /// the 502 of the contract.
    #[tokio::test]
    async fn the_init_check_fails_when_the_relay_server_is_in_the_errors() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line_with_relay_errors()),
            &[answer(&final_answer_events("msg_1", "should not arrive"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the check must fail the turn");
        let TurnOutcome::Failed(error) = outcome else {
            panic!("a blamed relay server must fail the turn");
        };
        assert_eq!(error.status().as_u16(), 502);
        assert!(
            error
                .message()
                .starts_with("relay MCP server not connected:"),
            "message: {}",
            error.message()
        );
        assert!(wait_closed(&handle, 2).await, "the session must close");
    }

    // ---- 2.4.5: the relay channel in the loop ----

    /// The path of the socket of a session, as a test-side shim computes
    /// it: the directory of the credential plus the id of the session.
    fn socket_path_of(config: &Config, key: &str, id: &str) -> PathBuf {
        relay::socket_dir(&config.state_dir, key)
            .expect("the socket directory")
            .join(format!("{id}.sock"))
    }

    /// The `user` event the CLI writes for a relay result: the echo of a
    /// delivery when the proxy sent the result, a denial when the CLI
    /// produced it itself.
    fn user_tool_result_event(tool_use_id: &str, content: &str) -> String {
        json!({
            "type": "user",
            "message": { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": tool_use_id, "content": content }
            ]},
        })
        .to_string()
    }

    /// Connect a test-side shim to the socket of the session: the split
    /// halves of the connection, the write half and a line reader.
    async fn connect_shim(
        config: &Config,
        key: &str,
        id: &str,
    ) -> (
        tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::net::UnixStream>>>,
        tokio::io::WriteHalf<tokio::net::UnixStream>,
    ) {
        let stream = tokio::net::UnixStream::connect(socket_path_of(config, key, id))
            .await
            .expect("the shim connects to the socket of the session");
        let (reader, writer) = tokio::io::split(stream);
        (tokio::io::BufReader::new(reader).lines(), writer)
    }

    /// Write one JSON-RPC line to the shim side of the connection.
    async fn shim_send(writer: &mut tokio::io::WriteHalf<tokio::net::UnixStream>, line: &str) {
        writer
            .write_all(line.as_bytes())
            .await
            .expect("the shim writes");
        writer.write_all(b"\n").await.expect("the shim writes");
        writer.flush().await.expect("the shim flushes");
    }

    /// Read one line from the shim side of the connection: the answer of
    /// the exchange or of the handshake.
    async fn shim_receive(
        reader: &mut tokio::io::Lines<
            tokio::io::BufReader<tokio::io::ReadHalf<tokio::net::UnixStream>>,
        >,
        secs: u64,
    ) -> String {
        tokio::time::timeout(Duration::from_secs(secs), reader.next_line())
            .await
            .expect("the line arrives in time")
            .expect("the connection is readable")
            .expect("a line arrives")
    }

    #[tokio::test]
    async fn the_socket_task_answers_the_handshake_of_a_shim() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // The test acts as the shim: it connects to the socket of the
        // session and speaks the handshake.
        let (mut reader, mut writer) = connect_shim(&config, &credential.key, &handle.id).await;
        shim_send(
            &mut writer,
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        )
        .await;
        let reply = shim_receive(&mut reader, 2).await;
        assert!(
            reply.contains("\"serverInfo\":{\"name\":\"relay\""),
            "the initialize answer: {reply}"
        );
        assert!(
            reply.contains("\"protocolVersion\":\"2025-06-18\""),
            "the requested version is echoed: {reply}"
        );
        close_and_wait(&handle).await;
    }

    /// A held call gets its result on the socket: the first response has a
    /// relay call, the test speaks the `tools/call` of the CLI, the
    /// continuation stores the result, and the answer rides back over the
    /// socket — never over stdin.
    #[tokio::test]
    async fn a_held_call_gets_its_result_on_the_socket() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let stdin_log = tmp.path().join("stdin.log");
        let signal = signal_file("held-call");
        // The relay response goes out at once; the second response waits
        // for the signal of the test, because the tool results travel as
        // MCP results and wake no stdin read.
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; {}",
                print_events(&relay_response_events("msg_1", "toolu_1")),
                wait_and_answer(&signal, &final_answer_events("msg_2", "after result"))
            )],
            Some(&stdin_log),
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the relay response goes out");
        };
        assert_eq!(message["content"][0]["name"], "read");
        assert_eq!(*handle.state.borrow(), SessionState::AwaitingResults);
        // The shim connects and speaks the handshake, then the call.
        let (mut reader, mut writer) = connect_shim(&config, &credential.key, &handle.id).await;
        shim_send(
            &mut writer,
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}"#,
        )
        .await;
        let reply = shim_receive(&mut reader, 2).await;
        assert!(reply.contains("serverInfo"), "the handshake: {reply}");
        shim_send(
            &mut writer,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"read","arguments":{}}}"#,
        )
        .await;
        // The ping proves the connection task already read and forwarded
        // the call: its answer comes after the call was handed to the
        // loop's channel.
        shim_send(&mut writer, r#"{"jsonrpc":"2.0","id":8,"method":"ping"}"#).await;
        let reply = shim_receive(&mut reader, 2).await;
        assert!(reply.contains("\"id\":8"), "the ping answer: {reply}");
        // The continuation stores the result; the held call is answered on
        // the socket.
        let continuing = handle.clone();
        let wait = tokio::spawn(async move {
            continuing
                .continue_with(vec![tool_result_message("toolu_1", "42")], None)
                .await
        });
        let answer = shim_receive(&mut reader, 3).await;
        assert!(answer.contains("\"id\":7"), "the answer: {answer}");
        assert!(
            answer.contains("\"text\":\"42\""),
            "the result of the call: {answer}"
        );
        // The stub answers the second response only when the signal says
        // so; the result never rode over stdin.
        std::fs::write(&signal, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("in time")
            .expect("joined");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the continued turn must answer with a response");
        };
        assert_eq!(message["content"][0]["text"], "after result");
        assert_eq!(*handle.state.borrow(), SessionState::Idle);
        let log = std::fs::read_to_string(&stdin_log).expect("the log must read");
        assert_eq!(log.lines().count(), 1, "no line for the results: {log}");
        let _ = std::fs::remove_file(&signal);
        close_and_wait(&handle).await;
    }

    /// A call that arrives before its block event: the loop parks it, the
    /// completion builds the exchange, and the stored result answers the
    /// call on the socket of the session.
    #[tokio::test]
    async fn a_call_before_the_blocks_is_answered_after_the_results() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let before = signal_file("call-before-blocks-a");
        let after = signal_file("call-before-blocks-b");
        // The stub waits for the first signal before it writes the relay
        // block: the test sends the call while the window is still empty.
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; {}",
                wait_and_answer(
                    &before,
                    &assistant_event("msg_1", &[relay_tool_block("toolu_1", "read")])
                ),
                wait_and_answer(&after, &final_answer_events("msg_2", "done"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        // The shim connects before anything happens, so the answer has a
        // reader when it goes out.
        let (mut reader, _writer) = connect_shim(&config, &credential.key, &handle.id).await;
        // The call rides through the handle's channel while the response
        // has not completed: the loop parks it until the exchange exists.
        handle
            .relay_calls
            .send(shim::RelayCall {
                json_rpc_id: json!(3),
                name: "read".to_string(),
                arguments: json!({}),
            })
            .await
            .expect("the loop reads the relay calls");
        std::fs::write(&before, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the response must arrive");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the response with the call goes out");
        };
        assert_eq!(message["content"][0]["name"], "read");
        assert_eq!(*handle.state.borrow(), SessionState::AwaitingResults);
        // The results store; the parked call is answered on the socket.
        let continuing = handle.clone();
        let wait = tokio::spawn(async move {
            continuing
                .continue_with(vec![tool_result_message("toolu_1", "42")], None)
                .await
        });
        let answer = shim_receive(&mut reader, 3).await;
        assert!(answer.contains("\"id\":3"), "the answer: {answer}");
        assert!(answer.contains("\"text\":\"42\""), "the answer: {answer}");
        std::fs::write(&after, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("in time")
            .expect("joined");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let _ = std::fs::remove_file(&before);
        let _ = std::fs::remove_file(&after);
        close_and_wait(&handle).await;
    }

    /// The chained pattern of the real CLI (rule 7 of the result buffer):
    /// after the results of response 1 are accepted, the CLI continues
    /// its turn and sends the call of response 2. The exchange of
    /// response 1 — complete, its results stored — must not judge that
    /// call: it parks in `pending_calls`, response 2 completes with its
    /// own relay block, and the results of step 2 answer the parked call
    /// on the socket. The session stays one session; before rule 7 the
    /// call was judged `Late` by the answered exchange and the session
    /// ended `unrelayed`.
    #[tokio::test]
    async fn a_call_of_the_next_response_after_the_results_is_parked() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let response_one = signal_file("chained-response-one");
        let step_two = signal_file("chained-step-two");
        let final_answer = signal_file("chained-final");
        // One CLI turn carries the whole chain, as the real CLI continues
        // it: response 1 with the call of step 1; the results ride the
        // socket, so the turn goes on with response 2 and the call of
        // step 2 (OTHER arguments than step 1); then the final answer.
        // Every gate opens when the test has acted.
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; {}; {}; sleep 30",
                wait_and_answer(
                    &response_one,
                    &relay_response_events_with_input(
                        "msg_1",
                        "toolu_1",
                        &json!({ "path": "step-1.txt" })
                    )
                ),
                wait_and_answer(
                    &step_two,
                    &relay_response_events_with_input(
                        "msg_2",
                        "toolu_2",
                        &json!({ "path": "step-2.txt" })
                    )
                ),
                wait_and_answer(&final_answer, &final_answer_events("msg_3", "chained done"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        // The shim connects before anything happens, so both answers have
        // a reader when they go out.
        let (mut reader, _writer) = connect_shim(&config, &credential.key, &handle.id).await;
        // The call of step 1 rides through the handle's channel while the
        // response has not completed: the loop parks it until the
        // exchange exists.
        handle
            .relay_calls
            .send(shim::RelayCall {
                json_rpc_id: json!(3),
                name: "read".to_string(),
                arguments: json!({ "path": "step-1.txt" }),
            })
            .await
            .expect("the loop reads the relay calls");
        std::fs::write(&response_one, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the response of step 1 must arrive");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the response with the call goes out");
        };
        assert_eq!(message["content"][0]["name"], "read");
        assert_eq!(message["content"][0]["input"]["path"], "step-1.txt");
        assert_eq!(*handle.state.borrow(), SessionState::AwaitingResults);
        // The results of step 1 store; the parked call of step 1 is
        // answered on the socket.
        let continuing = handle.clone();
        let turn_two = tokio::spawn(async move {
            continuing
                .continue_with(
                    vec![tool_result_message("toolu_1", "the content of step 1")],
                    None,
                )
                .await
        });
        let answer = shim_receive(&mut reader, 5).await;
        assert!(answer.contains("\"id\":3"), "the answer: {answer}");
        assert!(
            answer.contains("the content of step 1"),
            "the answer of step 1: {answer}"
        );
        // The call of step 2 arrives while the exchange of response 1 is
        // answered and in place: rule 7 parks it — the answered exchange
        // must not judge it.
        handle
            .relay_calls
            .send(shim::RelayCall {
                json_rpc_id: json!(4),
                name: "read".to_string(),
                arguments: json!({ "path": "step-2.txt" }),
            })
            .await
            .expect("the loop reads the relay calls");
        // Response 2 completes with the relay call of step 2: the new
        // exchange re-feeds the parked call, which waits for its result.
        std::fs::write(&step_two, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), turn_two)
            .await
            .expect("in time")
            .expect("joined");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the response of step 2 goes out: the session stayed");
        };
        assert_eq!(message["content"][0]["name"], "read");
        assert_eq!(message["content"][0]["input"]["path"], "step-2.txt");
        // The results of step 2 arrive: the parked call of step 2 gets
        // its answer on the socket.
        let continuing = handle.clone();
        let turn_three = tokio::spawn(async move {
            continuing
                .continue_with(
                    vec![tool_result_message("toolu_2", "the content of step 2")],
                    None,
                )
                .await
        });
        let answer = shim_receive(&mut reader, 5).await;
        assert!(answer.contains("\"id\":4"), "the answer: {answer}");
        assert!(
            answer.contains("the content of step 2"),
            "the answer of step 2: {answer}"
        );
        // The final answer ends the third turn of the one session.
        std::fs::write(&final_answer, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), turn_three)
            .await
            .expect("in time")
            .expect("joined");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the final answer goes out");
        };
        assert_eq!(message["content"][0]["text"], "chained done");
        // The session stayed one session: its own log lines hold no loss,
        // and both continuations were accepted.
        let id8 = format!("sess={}", &handle.id[..8]);
        let captured = captured_text(&buffer);
        let own: Vec<&str> = captured
            .lines()
            .filter(|line| line.contains(&id8))
            .map(|line| line.trim())
            .collect();
        assert!(
            own.iter()
                .all(|line| !line.contains("session lost") && !line.contains("unrelayed")),
            "no loss in the session's own lines: {own:?}"
        );
        assert_eq!(
            own.iter()
                .filter(
                    |line| line.contains("session continue") && line.contains("kind=tool_results")
                )
                .count(),
            2,
            "both continuations accepted: {own:?}"
        );
        let _ = std::fs::remove_file(&response_one);
        let _ = std::fs::remove_file(&step_two);
        let _ = std::fs::remove_file(&final_answer);
        close_and_wait(&handle).await;
    }

    /// The edge of rule 7: a call parked after the accept, and the next
    /// response of the CLI is a final answer WITHOUT relay calls. The
    /// parked call matches nothing — the CLI would wait at the shim for
    /// its answer until the turn limit. The session ends at the end of
    /// the turn with `unrelayed` `late_call`, after the answer of the
    /// turn went out; the registry is clean and no process stays behind.
    #[tokio::test]
    async fn a_parked_call_and_a_final_answer_end_the_session_as_late() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let final_answer = signal_file("parked-final");
        // Response 1 with the relay call of the caller; then the final
        // answer without relay calls, behind the gate of the test.
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; {}; sleep 30",
                print_events(&relay_response_events("msg_1", "toolu_1")),
                wait_and_answer(&final_answer, &final_answer_events("msg_2", "the answer"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the response with the call must go out");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the response with the relay call goes to the caller");
        };
        assert_eq!(message["content"][0]["name"], "read");
        // The results are accepted; the turn of the continuation runs.
        let continuing = handle.clone();
        let turn_two = tokio::spawn(async move {
            continuing
                .continue_with(vec![tool_result_message("toolu_1", "42")], None)
                .await
        });
        // The accept must have happened before the call arrives: then the
        // call matches nothing of the answered exchange and rule 7 parks
        // it. The poll reads the state the accept set.
        let deadline = Instant::now() + Duration::from_secs(2);
        while *handle.state.borrow() != SessionState::Turning {
            assert!(
                Instant::now() < deadline,
                "the continuation must be accepted: {}",
                captured_text(&buffer)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        handle
            .relay_calls
            .send(shim::RelayCall {
                json_rpc_id: json!(3),
                name: "read".to_string(),
                arguments: json!({ "path": "orphan.txt" }),
            })
            .await
            .expect("the loop reads the relay calls");
        // The next response of the CLI is a final answer without relay
        // calls: the parked call matches nothing of it.
        std::fs::write(&final_answer, b"").expect("write the signal");
        let outcome = tokio::time::timeout(Duration::from_secs(5), turn_two)
            .await
            .expect("in time")
            .expect("joined");
        // The answer of the turn went out before the session ended.
        let TurnOutcome::Response(message) = outcome else {
            panic!("the final answer goes to the caller first: {outcome:?}");
        };
        assert_eq!(message["content"][0]["text"], "the answer");
        // The session ends with the line of the contract.
        assert!(
            wait_closed(&handle, 3).await,
            "the parked call ends the session: {}",
            captured_text(&buffer)
        );
        assert!(registry.get(&handle.id).is_none());
        let id8 = format!("sess={}", &handle.id[..8]);
        let text = captured_text(&buffer);
        assert!(
            text.contains(&format!("{id8} reason=unrelayed detail=late_call")),
            "the parked call is logged late: {text}"
        );
        // No process of the session stays behind.
        let marker = bin.display().to_string();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !proc_cmdlines()
                .iter()
                .any(|command| command.contains(&marker))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            !proc_cmdlines()
                .iter()
                .any(|command| command.contains(&marker)),
            "no process of the session stays alive"
        );
    }

    /// A result above the size limit delivers nothing: the turn of the
    /// reply ends with `oversize` and the session ends, without a
    /// `session lost` line (the route writes `session fall back`).
    #[tokio::test]
    async fn an_oversize_result_ends_the_turn_with_oversize_and_the_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; sleep 30",
                print_events(&relay_response_events("msg_1", "toolu_1"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // One text block above 500,000 characters.
        let tail = vec![tool_result_message("toolu_1", &"x".repeat(600_000))];
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.continue_with(tail, None))
                .await
                .expect("the oversize result must end the turn");
        assert!(matches!(
            outcome,
            TurnOutcome::FallBack(FallbackReason::Oversize)
        ));
        assert!(wait_closed(&handle, 2).await, "the session must close");
        let text = captured_text(&buffer);
        assert!(
            !text.contains("session lost"),
            "the route writes the fallback line, not the loop: {text}"
        );
    }

    /// A call that matches no block after the end of the model response is
    /// late: the session ends with the reason `unrelayed`.
    #[tokio::test]
    async fn a_late_call_ends_the_session_as_unrelayed() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; sleep 30",
                print_events(&relay_response_events("msg_1", "toolu_1"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        // `search` is a tool of the session, but the response has no call
        // for it: the call can never match.
        let tools = vec![tool_definition("read"), tool_definition("search")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        handle
            .relay_calls
            .send(shim::RelayCall {
                json_rpc_id: json!(9),
                name: "search".to_string(),
                arguments: json!({ "q": "x" }),
            })
            .await
            .expect("the loop reads the relay calls");
        assert!(
            wait_closed(&handle, 3).await,
            "the late call ends the session"
        );
        let text = captured_text(&buffer);
        assert!(
            text.contains("reason=unrelayed detail=late_call"),
            "the late call is logged: {text}"
        );
    }

    /// The echo of a delivered result does not end the session: after the
    /// results are stored and delivered, the CLI writes its own `user`
    /// event for the result, and the conversation continues.
    #[tokio::test]
    async fn the_echo_of_a_delivered_result_does_not_end_the_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let signal = signal_file("echo");
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; {}",
                print_events(&relay_response_events("msg_1", "toolu_1")),
                wait_and_answer(
                    &signal,
                    &format!(
                        "{}\n{}",
                        user_tool_result_event("toolu_1", "42"),
                        final_answer_events("msg_2", "continued")
                    )
                )
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // The results are stored; the CLI then writes the echo event. The
        // signal goes out only after the continuation was accepted (the
        // state is `Turning`), so the echo is processed with the stored
        // ids of the delivery, never before them.
        let continuing = handle.clone();
        let wait = tokio::spawn(async move {
            continuing
                .continue_with(vec![tool_result_message("toolu_1", "42")], None)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the continuation must be accepted");
        std::fs::write(&signal, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("in time")
            .expect("joined");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the echo must not end the session: {outcome:?}");
        };
        assert_eq!(message["content"][0]["text"], "continued");
        assert_eq!(*handle.state.borrow(), SessionState::Idle);
        assert!(handle.is_alive(), "the session continues after the echo");
        let _ = std::fs::remove_file(&signal);
        close_and_wait(&handle).await;
    }

    /// A `user` event with a tool result for a relay call whose result is
    /// not stored is a denial: the CLI produced the result itself, and the
    /// session ends with the reason `unrelayed`.
    #[tokio::test]
    async fn a_denied_call_without_a_stored_result_ends_the_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let signal = signal_file("denied");
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; {}; sleep 30",
                print_events(&relay_response_events("msg_1", "toolu_1")),
                wait_and_answer(&signal, &user_tool_result_event("toolu_1", "made up"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // The CLI writes its own result while nothing is stored.
        std::fs::write(&signal, "").expect("the signal must write");
        assert!(wait_closed(&handle, 3).await, "the denial ends the session");
        let text = captured_text(&buffer);
        assert!(
            text.contains("reason=unrelayed detail=denied"),
            "the denial is logged: {text}"
        );
        let _ = std::fs::remove_file(&signal);
    }

    // ---- 2.4.2: the limits ----

    /// The held time: a session in `AwaitingResults` closes when no
    /// continuation arrived in `PROXY_SESSION_HELD_TTL`.
    #[tokio::test]
    async fn the_held_time_closes_the_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; sleep 30",
                print_events(&relay_response_events("msg_1", "toolu_1"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[("PROXY_SESSION_HELD_TTL", "1")]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        assert_eq!(*handle.state.borrow(), SessionState::AwaitingResults);
        // The held time counts from the moment the state became
        // `AwaitingResults`.
        assert!(
            handle
                .awaiting_since
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_some(),
            "the held time runs"
        );
        assert!(
            wait_closed(&handle, 3).await,
            "the held time closes the session"
        );
        let text = captured_text(&buffer);
        assert!(
            text.contains("session lost") && text.contains("reason=held_ttl"),
            "the held time is logged: {text}"
        );
    }

    /// The idle time: a session whose last CLI turn ended closes when no
    /// request arrived in `PROXY_SESSION_IDLE_TTL`.
    #[tokio::test]
    async fn an_idle_session_closes_after_the_idle_time() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[("PROXY_SESSION_IDLE_TTL", "1")]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        assert_eq!(*handle.state.borrow(), SessionState::Idle);
        // The idle time counts from the end of the last CLI turn.
        assert!(
            handle
                .last_turn_ended
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_some(),
            "the idle time runs"
        );
        assert!(
            wait_closed(&handle, 3).await,
            "the idle time closes the session"
        );
        let text = captured_text(&buffer);
        assert!(
            text.contains("session evict") && text.contains("reason=ttl"),
            "the idle eviction is logged: {text}"
        );
    }

    /// The maximum age: a session closes at `PROXY_SESSION_MAX_AGE` — an
    /// idle one at once, a turning one when its turn ends.
    #[tokio::test]
    async fn a_session_closes_at_its_maximum_age() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        // (a) The idle session: the close fires at once.
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[("PROXY_SESSION_MAX_AGE", "1")]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        assert!(
            wait_closed(&handle, 3).await,
            "the maximum age closes the idle session"
        );
        // (b) The turning session: the close waits for the turn.
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let signal = signal_file("max-age-turn");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "one")),
                wait_and_answer(&signal, &final_answer_events("msg_2", "two")),
            ],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[("PROXY_SESSION_MAX_AGE", "1")]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let continuing = handle.clone();
        let wait = tokio::spawn(async move {
            continuing
                .continue_with(vec![user_message("new question")], None)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the continuation must start the turn");
        // The age passes while the turn runs: the session must not close
        // under it.
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(handle.is_alive(), "the turning session survives its age");
        // The turn ends; the waiter gets the response, then the close.
        std::fs::write(&signal, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("in time")
            .expect("joined");
        assert!(
            matches!(outcome, TurnOutcome::Response(_)),
            "the waiter gets its response before the close"
        );
        assert!(
            wait_closed(&handle, 3).await,
            "the session closes when its turn ended"
        );
        let text = captured_text(&buffer);
        assert!(
            text.contains("session evict") && text.contains("reason=max_age"),
            "the maximum age is logged: {text}"
        );
        let _ = std::fs::remove_file(&signal);
    }

    /// The eviction of a session that raced into a turn waits for the
    /// turn: the waiter gets its response, then the session closes.
    #[tokio::test]
    async fn an_eviction_during_a_turn_waits_for_the_turn() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let signal = signal_file("eviction-turn");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "one")),
                wait_and_answer(&signal, &final_answer_events("msg_2", "two")),
            ],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let continuing = handle.clone();
        let wait = tokio::spawn(async move {
            continuing
                .continue_with(vec![user_message("new question")], None)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the continuation must start the turn");
        // The eviction arrives while the turn runs: it is deferred.
        assert!(
            handle.close(CloseReason::Evicted("cap")),
            "the close is sent"
        );
        assert!(handle.is_alive(), "the eviction waits for the turn");
        std::fs::write(&signal, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("in time")
            .expect("joined");
        assert!(
            matches!(outcome, TurnOutcome::Response(_)),
            "the waiter gets its response"
        );
        assert!(
            wait_closed(&handle, 3).await,
            "the deferred close ends the session"
        );
        let text = captured_text(&buffer);
        assert!(
            text.contains("session evict") && text.contains("reason=cap"),
            "the eviction is logged: {text}"
        );
        let _ = std::fs::remove_file(&signal);
    }

    /// The cap per credential: at the cap, one `Idle` session of the key
    /// makes room for the new one.
    #[tokio::test]
    async fn the_cap_per_credential_evicts_the_idle_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(
            tmp.path(),
            &bin,
            &[("PROXY_SESSION_MAX_PER_CREDENTIAL", "1")],
        );
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let first = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), first.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        assert_eq!(*first.state.borrow(), SessionState::Idle);
        // The second session of the key evicts the idle first one. Its
        // first request differs: the hashes of the first session's request
        // would return the twin (`StartError::Repeat`).
        let second = start_test_session(
            &registry,
            &config,
            &credential,
            &tools,
            &first_line_for("cap-second"),
            &[user_message("cap-second")],
        )
        .await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), second.first_outcome())
            .await
            .expect("the second turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        assert!(second.is_alive(), "the new session lives");
        assert!(wait_closed(&first, 3).await, "the idle session was evicted");
        let text = captured_text(&buffer);
        assert!(
            text.contains("session evict") && text.contains("reason=cap"),
            "the eviction for the cap is logged: {text}"
        );
        close_and_wait(&second).await;
    }

    /// The cap per credential without an idle session: the start refuses,
    /// and the request of the route runs flat.
    #[tokio::test]
    async fn the_cap_per_credential_refuses_without_an_idle_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; sleep 30",
                print_events(&relay_response_events("msg_1", "toolu_1"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(
            tmp.path(),
            &bin,
            &[("PROXY_SESSION_MAX_PER_CREDENTIAL", "1")],
        );
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let first = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), first.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // The first session expects results: it is never evicted for a cap.
        assert_eq!(*first.state.borrow(), SessionState::AwaitingResults);
        // The refusing start carries another first request: the hashes of
        // the first session's request would return the twin.
        let result =
            start_default_session_result(&registry, &config, &credential, &tools, "cap-refused")
                .await;
        assert!(
            matches!(result, Err(StartError::Cap)),
            "the cap refuses without an idle session"
        );
        assert!(first.is_alive(), "the refusing start keeps the session");
        close_and_wait(&first).await;
    }

    /// The global cap without an idle session in any scope: the start
    /// refuses.
    #[tokio::test]
    async fn the_global_cap_refuses() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; sleep 30",
                print_events(&relay_response_events("msg_1", "toolu_1"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[("PROXY_SESSION_MAX_GLOBAL", "1")]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let first = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), first.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let result =
            start_default_session_result(&registry, &config, &credential, &tools, "global-refused")
                .await;
        assert!(
            matches!(result, Err(StartError::Cap)),
            "the global cap refuses without an idle session"
        );
        close_and_wait(&first).await;
    }

    /// The start that may refuse: the raw result of `start`, for the cap
    /// tests. A started session is registered with the janitor of the
    /// test. The first request carries `text`, so a test with two starts
    /// of one credential does not hit the twin check (`StartError::
    /// Repeat`).
    ///
    /// * `text` - the text of the first user message.
    async fn start_default_session_result(
        registry: &Arc<SessionRegistry>,
        config: &Config,
        credential: &Arc<Credential>,
        tools: &[ToolDefinition],
        text: &str,
    ) -> Result<Arc<SessionHandle>, StartError> {
        let system = anthropic::compose_system("You are terse.", anthropic::LIVE_TOOL_INSTRUCTIONS);
        let pins = matching::pins("sonnet", &system, tools);
        let relay_tools = Arc::new(RelayTools::new(tools));
        let result = Arc::clone(registry)
            .start(
                config,
                Arc::clone(credential),
                TEST_TOKEN,
                pins,
                &system,
                relay_tools,
                None,
                &first_line_for(text),
                &[user_message(text)],
            )
            .await;
        if let Ok(handle) = &result {
            TRACKED_SESSIONS.with(|slot| slot.borrow_mut().push(Arc::downgrade(handle)));
        }
        result
    }

    // ---- 2.5.2: the admission run of the memory line ----

    /// One reading in MiB, for the scripted runs of the admission tests.
    ///
    /// * `max_mib` - the value of `memory.max`; `None` is the text `max`
    ///   ("no limit").
    /// * `anon_mib` - the value of the `anon` line; `memory.current`
    ///   carries the same value (the log line is the only reader).
    fn mem_stats(max_mib: Option<u64>, anon_mib: u64) -> MemoryStats {
        let mib = 1024 * 1024;
        MemoryStats {
            anon_bytes: anon_mib * mib,
            current_bytes: anon_mib * mib,
            max_bytes: max_mib.map(|limit| limit * mib),
        }
    }

    /// A reader that hands out the scripted readings in order. A run that
    /// asks for more readings than the test scripted is a test bug and
    /// panics.
    ///
    /// * `readings` - the readings, in the order the run asks for them.
    fn scripted_readings(
        readings: Vec<io::Result<MemoryStats>>,
    ) -> impl FnMut() -> io::Result<MemoryStats> {
        let mut next = readings.into_iter();
        move || next.next().expect("more readings than scripted")
    }

    /// The soft line evicts the `Idle` session, the reading after the
    /// eviction admits, and the run logs the `memory ... action=evict`
    /// line — the path "evict, then admit" of the plan.
    #[tokio::test]
    async fn the_admission_run_evicts_the_idle_session_and_then_admits() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let idle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), idle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        assert_eq!(*idle.state.borrow(), SessionState::Idle);
        // The readings: the soft line first (800 + the 512 MiB reserve is
        // above 750), then, after the eviction, below the lines.
        let mib = 1024 * 1024;
        let read = scripted_readings(vec![
            Ok(mem_stats(Some(1000), 800)),
            Ok(mem_stats(Some(1000), 100)),
        ]);
        let started = Instant::now();
        let result = registry.admission_run(read, 512 * mib).await;
        let elapsed = started.elapsed();
        assert!(result.is_ok(), "the session starts after the eviction");
        // The waits of the run are awaits: the loop of the victim is
        // polled while the run waits, so the victim ends within the first
        // 20 ms polls and the whole run — the eviction poll plus the
        // 100 ms settle — stays far below the 2 s bound of the eviction.
        assert!(
            elapsed < Duration::from_millis(1000),
            "the run must not wait out the 2 s bound of the eviction: {elapsed:?}"
        );
        // The eviction happened, then the reading: the evict line of the
        // victim is written while the run waits, before its memory line.
        let text = captured_text(&buffer);
        let evict_position = text
            .find("session evict sess=")
            .expect("the evict line of the victim");
        let memory_position = text.find("memory anon=").expect("the memory line");
        assert!(
            evict_position < memory_position,
            "the eviction came before the reading: {text}"
        );
        assert!(
            text.contains("memory anon=100 current=100 max=1000 sessions=0 action=evict"),
            "the evict line carries the second reading and no session: {text}"
        );
        assert!(wait_closed(&idle, 3).await, "the idle session was evicted");
        let text = captured_text(&buffer);
        assert!(
            text.contains("session evict sess=") && text.contains("reason=memory"),
            "the loop of the victim logged the eviction: {text}"
        );
    }

    /// The soft line evicts the `Idle` session, but the reading stays
    /// above the line (the second scripted reading is soft again): the run
    /// refuses, logs `action=flat`, and the request of the route runs in
    /// flat mode.
    #[tokio::test]
    async fn the_soft_line_refuses_when_the_reading_stays() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let idle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), idle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let mib = 1024 * 1024;
        let read = scripted_readings(vec![
            Ok(mem_stats(Some(1000), 800)),
            Ok(mem_stats(Some(1000), 800)),
        ]);
        let result = registry.admission_run(read, 512 * mib).await;
        assert!(
            matches!(result, Err(StartError::Memory)),
            "the soft line with no Idle session left refuses"
        );
        // The eviction happened, then the reading: the evict line of the
        // victim is written while the run awaits its waits, before its
        // flat line.
        let text = captured_text(&buffer);
        let evict_position = text
            .find("session evict sess=")
            .expect("the evict line of the victim");
        let memory_position = text.find("memory anon=").expect("the memory line");
        assert!(
            evict_position < memory_position,
            "the eviction came before the reading: {text}"
        );
        assert!(
            text.contains("memory anon=800 current=800 max=1000 sessions=0 action=flat"),
            "the flat line: {text}"
        );
        assert!(wait_closed(&idle, 3).await, "the idle session was evicted");
        let text = captured_text(&buffer);
        assert!(
            text.contains("session evict sess=") && text.contains("reason=memory"),
            "the idle session was evicted first: {text}"
        );
    }

    /// The hard line with no `Idle` session: the session that expects
    /// results is evicted too, a turning session is never evicted, and the
    /// run logs `action=reject` — the action is `reject` also when the run
    /// evicted sessions.
    #[tokio::test]
    async fn the_hard_line_rejects_and_spares_the_turning_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The session that expects results: the stub answers the first
        // turn with a relay call.
        let relay_script = stub_script(
            Some(&init_line(true)),
            &[answer(&relay_response_events("msg_1", "toolu_1"))],
            None,
        );
        let relay_bin = write_stub_named(tmp.path(), "relay-stub.sh", &relay_script);
        let config = test_config(tmp.path(), &relay_bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let awaiting = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), awaiting.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        assert_eq!(*awaiting.state.borrow(), SessionState::AwaitingResults);
        // The turning session: the stub never answers the first turn.
        let waiting_script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nsleep 30",
            sh_quote(&init_line(true))
        );
        let waiting_bin = write_stub_named(tmp.path(), "waiting-stub.sh", &waiting_script);
        let config = test_config(tmp.path(), &waiting_bin, &[]);
        // The turning session carries another first request: the hashes of
        // the first session's request would return the twin.
        let turning = start_test_session(
            &registry,
            &config,
            &credential,
            &tools,
            &first_line_for("hard-line-turning"),
            &[user_message("hard-line-turning")],
        )
        .await;
        let turning_for_wait = Arc::clone(&turning);
        tokio::time::timeout(Duration::from_secs(2), async move {
            while *turning_for_wait.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the first turn must start");
        // The reading: above the hard line (900 is above 850). No `Idle`
        // session exists, so the run evicts the session that expects
        // results and refuses; the turning session stays.
        let mib = 1024 * 1024;
        let read = scripted_readings(vec![Ok(mem_stats(Some(1000), 900))]);
        let result = registry.admission_run(read, 512 * mib).await;
        assert!(
            matches!(result, Err(StartError::Memory)),
            "the hard line refuses"
        );
        let text = captured_text(&buffer);
        assert!(
            text.contains("memory anon=900 current=900 max=1000 sessions=1 action=reject"),
            "the reject line counts the surviving turning session: {text}"
        );
        // The eviction happened, then the reading: the evict line of the
        // victim is written while the run awaits its waits, before its
        // reject line.
        let evict_position = text
            .find("session evict sess=")
            .expect("the evict line of the victim");
        let memory_position = text.find("memory anon=").expect("the memory line");
        assert!(
            evict_position < memory_position,
            "the eviction came before the reading: {text}"
        );
        assert!(
            wait_closed(&awaiting, 3).await,
            "the session that expects results was evicted"
        );
        let text = captured_text(&buffer);
        assert!(
            text.contains("session evict sess=") && text.contains("reason=memory"),
            "the session that expects results was evicted: {text}"
        );
        assert!(
            turning.is_alive(),
            "a turning session is never evicted for the memory line"
        );
        close_and_wait(&turning).await;
    }

    /// A read error at any point turns the line off (04-05): the run
    /// admits, writes no line, and evicts nothing.
    #[tokio::test]
    async fn a_read_error_admits_without_a_line() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let idle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), idle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let mib = 1024 * 1024;
        let read = scripted_readings(vec![Err(io::Error::other("the file is not readable"))]);
        let result = registry.admission_run(read, 512 * mib).await;
        assert!(result.is_ok(), "the session starts when the line is off");
        let text = captured_text(&buffer);
        assert!(!text.contains("memory anon="), "no line: {text}");
        assert!(idle.is_alive(), "no eviction happened");
        close_and_wait(&idle).await;
    }

    /// A reading below both lines admits at the first read: no line, no
    /// eviction.
    #[tokio::test]
    async fn the_admit_reading_starts_without_a_line() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let idle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), idle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let mib = 1024 * 1024;
        let read = scripted_readings(vec![Ok(mem_stats(Some(1000), 100))]);
        let result = registry.admission_run(read, 512 * mib).await;
        assert!(result.is_ok());
        let text = captured_text(&buffer);
        assert!(
            !text.contains("memory anon="),
            "no line below the soft line: {text}"
        );
        assert!(idle.is_alive(), "no eviction happened");
        close_and_wait(&idle).await;
    }

    /// `max` in `memory.max` (no limit): the run admits at the first read,
    /// through `admit` — the caps alone limit the sessions. The unit tests
    /// of the rule itself live in `memory.rs`.
    #[tokio::test]
    async fn without_a_limit_the_run_admits() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let idle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), idle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let mib = 1024 * 1024;
        let read = scripted_readings(vec![Ok(mem_stats(None, 100_000))]);
        let result = registry.admission_run(read, 512 * mib).await;
        assert!(result.is_ok(), "no limit: the caps alone decide");
        let text = captured_text(&buffer);
        assert!(!text.contains("memory anon="), "no line: {text}");
        assert!(idle.is_alive(), "no eviction happened");
        close_and_wait(&idle).await;
    }

    /// The shutdown: the waiters of a turn in flight receive the 503 of
    /// D18, and the session ends.
    #[tokio::test]
    async fn shutdown_answers_the_waiters_with_503() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let signal = signal_file("shutdown-waiter");
        let script = stub_script(
            Some(&init_line(true)),
            &[wait_and_answer(
                &signal,
                &final_answer_events("msg_1", "late"),
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        // The first turn runs; its caller waits for the outcome. The task
        // takes the receiver when the runtime polls it.
        let waiting = tokio::spawn({
            let handle = Arc::clone(&handle);
            async move { handle.first_outcome().await }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the first turn must start");
        // The proxy shuts down: the waiter gets the 503.
        assert!(handle.close(CloseReason::Shutdown), "the close is sent");
        let outcome = tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .expect("the shutdown answers the waiter")
            .expect("the waiter task joins");
        let TurnOutcome::Failed(error) = outcome else {
            panic!("the shutdown fails the turn: {outcome:?}");
        };
        assert_eq!(error.status().as_u16(), 503);
        assert_eq!(error.error_type(), "api_error");
        assert_eq!(error.message(), "the proxy shuts down");
        assert_eq!(
            error.headers(),
            vec![("retry-after", "5".to_string())],
            "the contract fixes the header"
        );
        assert!(wait_closed(&handle, 2).await, "the session must close");
        let _ = std::fs::remove_file(&signal);
    }

    /// The report of the last turn: the usage counts once per message id,
    /// the duration runs, and the relay response names its call count and
    /// its end signal.
    #[tokio::test]
    async fn last_turn_reports_usage_and_duration() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        // (a) A final answer of three blocks in one message id: the stream
        // wrote no `stream_event` line, so the `result` event ends the
        // response.
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let response = [
            assistant_event("msg_u", &[text_block("a")]),
            assistant_event("msg_u", &[text_block("b")]),
            assistant_event("msg_u", &[text_block("c")]),
            result_line(),
        ]
        .join("\n");
        let script = stub_script(Some(&init_line(true)), &[answer(&response)], None);
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the response must arrive");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let report = handle.last_turn().expect("the turn published a report");
        assert_eq!(report.usage.input, 10, "one response, not three events");
        assert_eq!(report.usage.output, 5);
        assert_eq!(report.usage.cache_read, 100);
        assert_eq!(report.usage.cache_write, 200);
        assert_eq!(report.relay_calls, 0, "no relay call in a final answer");
        assert_eq!(report.end_signal, Some(cli::EndSignal::Result));
        assert!(
            report.duration_secs.is_finite() && report.duration_secs >= 0.0,
            "the duration runs: {}",
            report.duration_secs
        );
        close_and_wait(&handle).await;
        // (b) A relay response: one call, and the completion signal of the
        // stream.
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[format!(
                "{}; sleep 30",
                print_events(&relay_response_events("msg_1", "toolu_1"))
            )],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the response must arrive");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let report = handle.last_turn().expect("the turn published a report");
        assert_eq!(report.relay_calls, 1, "one relay call");
        assert_eq!(report.end_signal, Some(cli::EndSignal::MessageStop));
        assert_eq!(report.usage.input, 10);
        close_and_wait(&handle).await;
    }

    /// The first messages are recorded in the transcript before the handle
    /// enters the registry: the candidate selection never sees the session
    /// without the prefix of its own request.
    #[tokio::test]
    async fn start_records_the_first_messages_before_the_registry_sees_the_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let first_messages = vec![user_message("first"), user_message("second")];
        let handle = start_test_session(
            &registry,
            &config,
            &credential,
            &tools,
            FIRST_USER_LINE,
            &first_messages,
        )
        .await;
        // The start returned: the registry sees the session WITH its
        // transcript already complete.
        let expected: Vec<MessageHash> =
            first_messages.iter().map(matching::message_hash).collect();
        let summaries = registry.summaries(&credential.key);
        assert_eq!(summaries.len(), 1);
        assert_eq!(
            summaries[0].transcript, expected,
            "the transcript is complete in the registry"
        );
        {
            let transcript = handle
                .transcript
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(*transcript, expected);
        }
        close_and_wait(&handle).await;
    }

    // ---- review round 2 ----

    /// A late copy of an older accepted continuation is a replay: the
    /// request runs flat and the session STAYS — a later continuation
    /// still works (a repeat of the last one gives the stored response, a
    /// new one runs a turn).
    #[tokio::test]
    async fn a_replay_of_an_older_continuation_keeps_the_session() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let stdin_log = tmp.path().join("stdin.log");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "one")),
                answer(&final_answer_events("msg_2", "two")),
                answer(&final_answer_events("msg_3", "three")),
                answer(&final_answer_events("msg_4", "after replay")),
            ],
            Some(&stdin_log),
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // Two accepted continuations: C1, then C2.
        for (text, answer) in [("one", "two"), ("two", "three")] {
            let outcome = tokio::time::timeout(
                Duration::from_secs(5),
                handle.continue_with(vec![user_message(text)], None),
            )
            .await
            .expect("the continuation must answer");
            let TurnOutcome::Response(message) = outcome else {
                panic!("the continuation must answer with a response");
            };
            assert_eq!(message["content"][0]["text"], answer);
        }
        // The late copy of C1: a replay — it runs flat, and the session
        // stays.
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            handle.continue_with(vec![user_message("one")], None),
        )
        .await
        .expect("the replay must answer at once");
        assert!(
            matches!(outcome, TurnOutcome::StaysBehind(FallbackReason::Shape)),
            "the replay runs flat while the session stays: {outcome:?}"
        );
        assert!(handle.is_alive(), "the replay leaves the session alive");
        // A later continuation still works: the D33 repeat of the stored
        // request (turn 3's whole request, whose response is stored) gives
        // the stored response, without a second CLI turn. The conversation
        // interleaves: user hello, assistant one, user one, assistant two,
        // user two.
        let request = vec![
            matching::message_hash(&user_message("hello")),
            matching::message_hash(&Message {
                role: "assistant".to_string(),
                content: json!([{ "type": "text", "text": "one" }]),
            }),
            matching::message_hash(&user_message("one")),
            matching::message_hash(&Message {
                role: "assistant".to_string(),
                content: json!([{ "type": "text", "text": "two" }]),
            }),
            matching::message_hash(&user_message("two")),
        ];
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.repeat_with(request, None))
                .await
                .expect("the repeat must answer at once");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the repeat must give the stored response");
        };
        assert_eq!(message["content"][0]["text"], "three");
        // And a new one runs a turn.
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            handle.continue_with(vec![user_message("after the replay")], None),
        )
        .await
        .expect("the new continuation must answer");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the new continuation must run a turn");
        };
        assert_eq!(message["content"][0]["text"], "after replay");
        let log = std::fs::read_to_string(&stdin_log).expect("the log must read");
        assert_eq!(log.lines().count(), 4, "the replay ran no turn: {log}");
        close_and_wait(&handle).await;
    }

    /// The accept task of the relay socket ends while the session lives
    /// (any accept error does it): the session ends like the death of the
    /// process during the turn — the waiter gets `FallBack(dead)`, within
    /// two seconds.
    #[tokio::test]
    async fn the_socket_task_ending_ends_the_session_as_dead() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The stub never answers the first turn: it stays in flight.
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nsleep 30\n",
            sh_quote(&init_line(true))
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        // The first turn runs; its caller waits for the outcome.
        let waiting = tokio::spawn({
            let handle = Arc::clone(&handle);
            async move { handle.first_outcome().await }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the first turn must start");
        // The socket task ends (the test ends it by hand).
        handle.socket_task.abort();
        let outcome = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("the session must end within two seconds")
            .expect("the waiter task joins");
        assert!(
            matches!(outcome, TurnOutcome::FallBack(FallbackReason::Dead)),
            "the waiter gets the fallback of dead: {outcome:?}"
        );
        assert!(
            wait_closed(&handle, 2).await,
            "the session must close: {}",
            captured_text(&buffer)
        );
        let text = captured_text(&buffer);
        assert!(
            text.contains("the relay socket of the session stopped"),
            "the ERROR line names the cause: {text}"
        );
        // The waiter was served: no `session lost` line rides.
        assert!(
            !text.contains("session lost"),
            "the dead row logs nothing when a request waits: {text}"
        );
    }

    /// The cap check and the insert are one critical section: two starts
    /// at a cap of one give one `Ok` and one `Err(StartError::Cap)`, and
    /// the count never exceeds the cap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_cap_check_and_the_insert_are_atomic() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The session that makes room: its stub answers at once, so the
        // session is Idle when the two starts race.
        let idle_script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            None,
        );
        let idle_bin = write_stub_named(tmp.path(), "idle-stub.sh", &idle_script);
        let config = test_config(
            tmp.path(),
            &idle_bin,
            &[("PROXY_SESSION_MAX_PER_CREDENTIAL", "1")],
        );
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let first = start_test_session(
            &registry,
            &config,
            &credential,
            &tools,
            FIRST_USER_LINE,
            &[user_message("hello")],
        )
        .await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), first.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        assert_eq!(*first.state.borrow(), SessionState::Idle);
        // The stub of the two racers never answers: their session stays
        // Turning, so the loser can never find an Idle victim.
        let waiting_script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nsleep 30\n",
            sh_quote(&init_line(true))
        );
        let waiting_bin = write_stub_named(tmp.path(), "waiting-stub.sh", &waiting_script);
        let mut racers = Vec::new();
        for index in 0..2 {
            let registry = Arc::clone(&registry);
            let credential = Arc::clone(&credential);
            let config = test_config(
                tmp.path(),
                &waiting_bin,
                &[("PROXY_SESSION_MAX_PER_CREDENTIAL", "1")],
            );
            let tools = vec![tool_definition("read")];
            // The two racers carry DIFFERENT first requests: the same
            // hashes would make the loser a repeat of the winner's session
            // (`StartError::Repeat`), not a refusal at the cap.
            let text = format!("racer-{index}");
            racers.push(tokio::spawn(async move {
                let system =
                    anthropic::compose_system("You are terse.", anthropic::LIVE_TOOL_INSTRUCTIONS);
                let pins = matching::pins("sonnet", &system, &tools);
                let relay_tools = Arc::new(RelayTools::new(&tools));
                Arc::clone(&registry)
                    .start(
                        &config,
                        credential,
                        TEST_TOKEN,
                        pins,
                        &system,
                        relay_tools,
                        None,
                        &first_line_for(&text),
                        &[user_message(&text)],
                    )
                    .await
            }));
        }
        let mut started = 0;
        let mut refused = 0;
        for racer in racers {
            let result = tokio::time::timeout(Duration::from_secs(5), racer)
                .await
                .expect("in time")
                .expect("joined");
            match result {
                Ok(_) => started += 1,
                Err(StartError::Cap) => refused += 1,
                Err(other) => panic!("unexpected start error: {other:?}"),
            }
        }
        assert_eq!(started, 1, "one start makes room");
        assert_eq!(refused, 1, "the other is refused");
        assert_eq!(
            registry.count_for_key(&credential.key),
            1,
            "the count never exceeds the cap"
        );
        // The loser of the race was the idle session: it closes on its
        // own. The winner's session closes at the end of the test.
        assert!(wait_closed(&first, 3).await, "the idle session was evicted");
        let survivor = registry
            .by_key(&credential.key)
            .pop()
            .expect("the winner of the race");
        close_and_wait(&survivor).await;
    }

    /// Continuations queued behind `Close(Shutdown)` get the 503 of D18 —
    /// not a dropped reply, which would send the route into a fresh start
    /// during the shutdown.
    #[tokio::test]
    async fn queued_continuations_get_the_shutdown_503() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        // The stub never answers: the first turn stays in flight.
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' {}\nsleep 30\n",
            sh_quote(&init_line(true))
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        // Four commands queued with sync sends, in the order the route
        // and the shutdown would race into: [Close, C1, C2, R1]. The loop
        // task has not polled yet (the runtime is single-threaded and no
        // await happened), so the queue is exactly this.
        let (reply_one, answer_one) = oneshot::channel();
        let (reply_two, answer_two) = oneshot::channel();
        let (reply_three, answer_three) = oneshot::channel();
        assert!(handle.close(CloseReason::Shutdown), "the close is queued");
        handle
            .commands
            .send(SessionCommand::Continue {
                tail: vec![user_message("one")],
                hint: None,
                reply: reply_one,
            })
            .expect("the first continuation is queued");
        handle
            .commands
            .send(SessionCommand::Continue {
                tail: vec![user_message("two")],
                hint: None,
                reply: reply_two,
            })
            .expect("the second continuation is queued");
        // A repeated request behind the close: a dropped reply would read
        // as the death of the loop and send the route into a fresh start
        // during the shutdown, so it gets the 503 too.
        handle
            .commands
            .send(SessionCommand::Repeat {
                request: Vec::new(),
                hint: None,
                reply: reply_three,
            })
            .expect("the repeat is queued");
        // The loop starts, processes the close, and drains: both
        // continuations and the repeat get the 503.
        for (name, answer) in [
            ("one", answer_one),
            ("two", answer_two),
            ("repeat", answer_three),
        ] {
            let outcome = tokio::time::timeout(Duration::from_secs(2), answer)
                .await
                .expect("the shutdown answers the queued command")
                .expect("the one-shot arrives");
            let TurnOutcome::Failed(error) = outcome else {
                panic!("the queued command {name} gets the 503: {outcome:?}");
            };
            assert_eq!(error.status().as_u16(), 503);
            assert_eq!(error.message(), "the proxy shuts down");
        }
        assert!(wait_closed(&handle, 2).await, "the session must close");
    }

    /// A stub script written under its own name: the tests that need two
    /// different stubs in one state directory use it.
    fn write_stub_named(directory: &std::path::Path, name: &str, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = directory.join(name);
        std::fs::write(&path, script).expect("the stub script must write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("the stub must be executable");
        path
    }

    /// The hashes of the whole request of a turn (D33), as the route
    /// computes them for the selection: the request messages that came
    /// before, the assistant responses the caller received, and the tail.
    /// `turns` lists the texts of the assistant messages in order; `tail`
    /// is the last user message of the request.
    fn whole_request(
        first_texts: &[&str],
        assistant_texts: &[&str],
        tail_text: &str,
    ) -> Vec<MessageHash> {
        let mut request: Vec<MessageHash> = Vec::new();
        for text in first_texts {
            request.push(matching::message_hash(&user_message(text)));
        }
        for text in assistant_texts {
            request.push(matching::message_hash(&Message {
                role: "assistant".to_string(),
                content: json!([{ "type": "text", "text": text }]),
            }));
        }
        request.push(matching::message_hash(&user_message(tail_text)));
        request
    }

    /// The parts ride next to the transcript: the same length after the
    /// first turn, after a continuation, and after a repeat — a repeat
    /// grows neither.
    #[tokio::test]
    async fn the_parts_ride_next_to_the_transcript() {
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let stdin_log = tmp.path().join("stdin.log");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "one")),
                answer(&final_answer_events("msg_2", "two")),
            ],
            Some(&stdin_log),
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // After the first turn: the first request and the response.
        {
            let transcript = handle
                .transcript
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let parts = handle
                .parts
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(transcript.len(), parts.len(), "after the first turn");
            assert_eq!(transcript.len(), 2);
            // The role parts say user, assistant, in order.
            let user_role = matching::content_hash(&json!("user"));
            let assistant_role = matching::content_hash(&json!("assistant"));
            assert_eq!(parts[0].role, user_role);
            assert_eq!(parts[1].role, assistant_role);
        }
        // After a continuation: the tail rides in too.
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            handle.continue_with(vec![user_message("second")], None),
        )
        .await
        .expect("the continuation must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        {
            let transcript = handle
                .transcript
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let parts = handle
                .parts
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(transcript.len(), parts.len(), "after the continuation");
            assert_eq!(transcript.len(), 4);
            assert_eq!(parts[2].role, user_role_from());
            assert_eq!(parts[3].role, assistant_role_from());
        }
        // After a repeat: neither the transcript nor the parts grow.
        let request = whole_request(&["hello"], &["one"], "second");
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.repeat_with(request, None))
                .await
                .expect("the repeat must answer at once");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // The locks are dropped before the close below (the guard must not
        // ride across an await).
        let (transcript_len, parts_len, stdin_lines) = {
            let transcript = handle
                .transcript
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let parts = handle
                .parts
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let lines = std::fs::read_to_string(&stdin_log)
                .expect("the log must read")
                .lines()
                .count();
            (transcript.len(), parts.len(), lines)
        };
        assert_eq!(transcript_len, parts_len, "after the repeat");
        assert_eq!(transcript_len, 4);
        assert_eq!(stdin_lines, 2, "no second turn after the repeat");
        close_and_wait(&handle).await;
    }

    /// The role hash of `user`, for the parts assertions.
    fn user_role_from() -> MessageHash {
        matching::content_hash(&json!("user"))
    }

    /// The role hash of `assistant`, for the parts assertions.
    fn assistant_role_from() -> MessageHash {
        matching::content_hash(&json!("assistant"))
    }

    /// A repeated request during turn 2 joins the turn: both requests
    /// receive the same response, the debug line says `running=true`, and
    /// the turn count does not grow.
    #[tokio::test]
    async fn a_repeated_request_during_turn_two_joins_the_turn() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let signal = signal_file("repeat-during-turn");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "one")),
                wait_and_answer(&signal, &final_answer_events("msg_2", "two")),
            ],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // The continuation starts turn 2; the stub answers only when the
        // signal says so.
        let continuing = handle.clone();
        let wait = tokio::spawn(async move {
            continuing
                .continue_with(vec![user_message("second")], None)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the continuation must start the turn");
        // The same whole-request hashes again: the repeat joins the turn.
        let request = whole_request(&["hello"], &["one"], "second");
        let repeating = handle.clone();
        let repeat = tokio::spawn(async move { repeating.repeat_with(request, None).await });
        std::fs::write(&signal, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("in time")
            .expect("joined");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the continuation must answer with a response");
        };
        let outcome = tokio::time::timeout(Duration::from_secs(5), repeat)
            .await
            .expect("in time")
            .expect("joined");
        let TurnOutcome::Response(repeated) = outcome else {
            panic!("the repeat must join the turn: {outcome:?}");
        };
        assert_eq!(repeated, message, "both receive the same response");
        // The debug line of D33: the repeat joined the running turn.
        let text = captured_text(&buffer);
        assert!(
            text.contains("session repeat sess=") && text.contains("running=true"),
            "the repeat line: {text}"
        );
        // A repeat starts no turn: the turn count is 2.
        assert_eq!(handle.turns.load(Ordering::Relaxed), 2);
        let _ = std::fs::remove_file(&signal);
        close_and_wait(&handle).await;
    }

    /// A repeated request after the turn receives the stored response:
    /// byte-equal to the response of the turn, with `running=false`, and
    /// without a new turn.
    #[tokio::test]
    async fn a_repeated_request_after_the_turn_gets_the_stored_response() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let stdin_log = tmp.path().join("stdin.log");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "one")),
                answer(&final_answer_events("msg_2", "two")),
            ],
            Some(&stdin_log),
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            handle.continue_with(vec![user_message("second")], None),
        )
        .await
        .expect("the continuation must answer");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the continuation must answer with a response");
        };
        // The same whole-request hashes again: the stored response.
        let request = whole_request(&["hello"], &["one"], "second");
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.repeat_with(request, None))
                .await
                .expect("the repeat must answer at once");
        let TurnOutcome::Response(repeated) = outcome else {
            panic!("the repeat must receive the stored response: {outcome:?}");
        };
        assert_eq!(repeated, message, "byte-equal to the stored response");
        // The debug line of D33: the repeat received the stored response.
        let text = captured_text(&buffer);
        assert!(
            text.contains("session repeat sess=") && text.contains("running=false"),
            "the repeat line: {text}"
        );
        // No new turn: the stdin log still holds two lines.
        let log = std::fs::read_to_string(&stdin_log).expect("the log must read");
        assert_eq!(log.lines().count(), 2, "no second turn: {log}");
        close_and_wait(&handle).await;
    }

    /// A repeated FIRST request after the first turn receives the stored
    /// response: the whole request of turn 1 is the first request itself.
    #[tokio::test]
    async fn a_repeated_first_request_after_the_first_turn_gets_the_stored_response() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let stdin_log = tmp.path().join("stdin.log");
        let script = stub_script(
            Some(&init_line(true)),
            &[answer(&final_answer_events("msg_1", "one"))],
            Some(&stdin_log),
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        let TurnOutcome::Response(message) = outcome else {
            panic!("the first turn must answer with a response");
        };
        // The hashes of the whole first request: the first request IS the
        // transcript of turn 1 — one user message.
        let request = vec![matching::message_hash(&user_message("hello"))];
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.repeat_with(request, None))
                .await
                .expect("the repeat must answer at once");
        let TurnOutcome::Response(repeated) = outcome else {
            panic!("the repeat must receive the stored response: {outcome:?}");
        };
        assert_eq!(repeated, message);
        let text = captured_text(&buffer);
        assert!(
            text.contains("session repeat sess=") && text.contains("running=false"),
            "the repeat line: {text}"
        );
        let log = std::fs::read_to_string(&stdin_log).expect("the log must read");
        assert_eq!(log.lines().count(), 1, "no second turn: {log}");
        close_and_wait(&handle).await;
    }

    /// A repeat whose hashes belong to an older turn (a newer continuation
    /// was accepted in between) is a replay: `StaysBehind(shape)` — the
    /// request runs flat, and the session stays.
    #[tokio::test]
    async fn a_repeat_after_a_newer_continuation_is_a_replay() {
        let _janitor = SessionJanitor::claim();
        let _process = lock_processes().await;
        let tmp = tempfile::tempdir().expect("the temporary directory");
        let signal = signal_file("repeat-replay");
        let script = stub_script(
            Some(&init_line(true)),
            &[
                answer(&final_answer_events("msg_1", "one")),
                answer(&final_answer_events("msg_2", "two")),
                wait_and_answer(&signal, &final_answer_events("msg_3", "three")),
            ],
            None,
        );
        let bin = write_stub(tmp.path(), &script);
        let config = test_config(tmp.path(), &bin, &[]);
        let credential = test_credential(tmp.path());
        let registry = Arc::new(SessionRegistry::new());
        let tools = vec![tool_definition("read")];
        let handle = start_default_session(&registry, &config, &credential, &tools).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.first_outcome())
            .await
            .expect("the first turn must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            handle.continue_with(vec![user_message("second")], None),
        )
        .await
        .expect("the continuation must answer");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        // Turn 3 runs; the repeat of turn 2's request arrives.
        let continuing = handle.clone();
        let wait = tokio::spawn(async move {
            continuing
                .continue_with(vec![user_message("third")], None)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while *handle.state.borrow() != SessionState::Turning {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the continuation must start the turn");
        let request = whole_request(&["hello"], &["one"], "second");
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), handle.repeat_with(request, None))
                .await
                .expect("the repeat must answer at once");
        assert!(
            matches!(outcome, TurnOutcome::StaysBehind(FallbackReason::Shape)),
            "the replay runs flat while the session stays: {outcome:?}"
        );
        assert!(handle.is_alive(), "the replay leaves the session alive");
        std::fs::write(&signal, "").expect("the signal must write");
        let outcome = tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("in time")
            .expect("joined");
        assert!(matches!(outcome, TurnOutcome::Response(_)));
        let _ = std::fs::remove_file(&signal);
        close_and_wait(&handle).await;
    }
}
