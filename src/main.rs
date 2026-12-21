//! The entry point of the `claude-subscription-proxy` binary.
//!
//! One binary, two modes. `relay <socket-path>` runs the shim: a
//! synchronous pipe between the stdio of the CLI and the socket of a run,
//! without a tokio runtime (the shim does no other work while it waits for
//! a line). Anything else starts the server: the configuration is built
//! from the environment (an invalid value stops the start with one error
//! line and exit code 1, because the proxy never guesses a value), the
//! logger is installed, the start line is written, and `axum::serve` runs
//! with a graceful shutdown on SIGTERM and SIGINT.
//!
//! The shutdown of the container (04-08-container-and-deployment.md): on
//! the signal the proxy stops the listener, closes every live session
//! (D18 — a live request in progress receives 503 `api_error` with
//! `retry-after: 5`), and waits up to 60 seconds for the flat requests in
//! progress, then exits with code 0. When the wait is over, a watchdog
//! ends every registered CLI process group (`end_all_cli_processes`) and
//! exits the process — `std::process::exit` drops no values, so
//! `kill_on_drop` would not run, and a CLI that runs longer than the
//! budget would survive the proxy on the host.
//!
//! Rust concept: `Option` over the command-line arguments. `env::args`
//! gives the arguments as strings; `get(1)` and `get(2)` are `Option`s,
//! and the `match` on the first one decides the mode — the missing socket
//! path is the usage error with exit code 2 that the smoke test of the
//! Dockerfile checks.

use std::sync::Arc;
use std::time::Duration;

use claude_subscription_proxy::cli;
use claude_subscription_proxy::config::{
    Config, LogLevel, MODE_SWITCH_EXISTS, MODE_SWITCH_IGNORED,
};
use claude_subscription_proxy::credentials::CredentialRegistry;
use claude_subscription_proxy::memory;
use claude_subscription_proxy::routes::{self, AppState};
use claude_subscription_proxy::session::{CloseReason, SessionRegistry};
use claude_subscription_proxy::shim;

fn main() {
    // The arguments after the program name. `relay` is the only
    // subcommand; every other invocation (or none) starts the server.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("relay") {
        // `args[1]` is the socket path behind the subcommand.
        run_relay(args.get(1).map(String::as_str));
        return;
    }
    // `run` holds everything that can fail; `main` turns the error into
    // the error line of the contract and a non-zero exit code.
    if let Err(error) = serve() {
        eprintln!("claude-subscription-proxy: {error}");
        std::process::exit(1);
    }
}

/// Run the shim against the socket of a run. Exit code 0 when stdin ends
/// or the socket closes; on a connect failure one line on stderr and exit
/// code 1; without a socket path one usage line on stderr and exit code 2
/// (the smoke test of the Dockerfile depends on the code 2). A `poll`
/// failure answers with its own line — a connect failure and a `poll`
/// failure are different faults, and the operator reads which one
/// happened.
///
/// * `socket_path` - the path of the socket to connect to, from the
///   command line.
fn run_relay(socket_path: Option<&str>) {
    let Some(path) = socket_path else {
        eprintln!("usage: claude-subscription-proxy relay <socket-path>");
        std::process::exit(2);
    };
    // The shim is one `poll` loop over the two descriptors (synchronous);
    // no tokio runtime is built for it.
    if let Err(error) = shim::run_shim(path) {
        eprintln!("{}", shim_error_line(path, &error));
        std::process::exit(1);
    }
}

/// The line on stderr for one shim failure, per the plan row "Shim exit
/// code" (04-03-live-sessions.md): `relay: cannot connect <path>: <error>`
/// when the socket cannot be connected, `relay: poll failed: <error>` when
/// `poll` fails with an error other than `EINTR`. Both leave with exit
/// code 1.
///
/// * `path` - the socket path, as the command line carried it.
/// * `error` - the failure of the shim run.
fn shim_error_line(path: &str, error: &shim::ShimError) -> String {
    match error {
        shim::ShimError::Connect(error) => format!("relay: cannot connect {path}: {error}"),
        shim::ShimError::Poll(error) => format!("relay: poll failed: {error}"),
    }
}

/// Build the configuration, install the logger and serve until the
/// shutdown signal. The runtime is built here, outside the `relay` branch,
/// so the shim runs without one.
fn serve() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run_server())
}

/// The server: the listener, the start line, and the graceful shutdown.
async fn run_server() -> anyhow::Result<()> {
    // The logger needs the level from the configuration, so the
    // configuration is built first. An invalid variable value returns the
    // error of `Config::from_env` and stops the start.
    let config = Config::from_env().map_err(anyhow::Error::msg)?;

    init_logging(config.log_level);

    // D34: in a build without the feature `test-stubs` the mode switch
    // does not exist, and `from_map` has already ignored the variable —
    // always live. The warning cannot come out of `from_map`: the logger
    // is only installed now, after the configuration is read. So the
    // environment is read once more here, for the presence of the variable
    // alone. `var_os` and not `var`: any value counts as set, even one
    // that is not valid Unicode, because the decision was made before the
    // value was ever looked at.
    if !MODE_SWITCH_EXISTS && std::env::var_os("PROXY_SESSION_MODE").is_some() {
        tracing::warn!("{MODE_SWITCH_IGNORED}");
    }

    let state = Arc::new(AppState {
        config: config.clone(),
        credentials: CredentialRegistry::new(),
        sessions: Arc::new(SessionRegistry::new()),
    });
    // The boot check of the memory line (04-09): one reading of the
    // cgroup counters, before the listener starts. An error turns the
    // memory line off for the whole run — the caps alone limit the
    // sessions then — and this one warning line is its record.
    if let Err(reason) = memory::boot_check(state.sessions.cgroup_root()) {
        tracing::warn!("memory line off: {reason}");
    }
    let app = routes::router(state.clone());
    let listener = tokio::net::TcpListener::bind((config.host.as_str(), config.port)).await?;

    // The start line of 04-09-observability.md. The acceptance tooling and
    // the operation of the container read this line.
    tracing::info!(
        "claude-subscription-proxy listening on http://{}:{} (model={}, claude={}, mode={})",
        config.host,
        config.port,
        config.default_model,
        config.claude_bin,
        config.session_mode.as_str()
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(Arc::clone(&state.sessions)))
        .await?;
    // D18: the close commands are in the channels of the session loops.
    // Each loop writes its `session lost` line, leaves the registry and
    // stops its CLI — the wait below gives them that moment before the
    // process exits. It stays inside the 60-second budget of the
    // shutdown: a loop that cannot end in time is ended with the process
    // by the watchdog (the `kill_on_drop` of a dropped CLI handle is the
    // backstop).
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !state.sessions.is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

/// The future that `with_graceful_shutdown` waits on: it resolves on
/// SIGTERM or on SIGINT (the Ctrl+C of a local run). On the signal the
/// proxy stops accepting, closes every live session (D18: a request that
/// waits for its turn receives 503 `api_error` with `retry-after: 5`, and
/// the gateway sends it again to the new container), and caps the wait for
/// the requests in progress at 60 seconds — a flat request finishes inside
/// that budget; a request that cannot finish is ended with the process.
/// The exit drops no values, so the watchdog ends every registered CLI
/// process group first (`cli::end_all_cli_processes`); `kill_on_drop`
/// alone would not run and a CLI would survive the proxy on the host.
///
/// * `sessions` - the live-session registry of the server, for
///   `close_all(CloseReason::Shutdown)`.
async fn shutdown_signal(sessions: Arc<SessionRegistry>) {
    // SIGTERM is the signal of the container; the handler is installed
    // when this future is first polled, at the start of `serve`.
    let sigterm = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                // Without the handler the default action would end the
                // process at once; the error is logged and the server
                // keeps running on SIGINT alone.
                tracing::warn!("the SIGTERM handler could not be installed: {error}");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        _ = sigterm => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    tracing::info!("shutdown: the listener stops, the requests in progress have 60 seconds");
    // D18: every live session closes now, before the wait for the flat
    // requests. Each session loop writes its `session lost ... reason=
    // shutdown` line and stops its CLI process group.
    sessions.close_all(CloseReason::Shutdown);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        tracing::warn!("the shutdown budget of 60 seconds is over: ending the CLIs, exiting");
        // The CLIs first: after `std::process::exit` no `Drop` runs, so
        // `kill_on_drop` would not fire and a running CLI would survive
        // the proxy on the host.
        cli::end_all_cli_processes();
        std::process::exit(0);
    });
}

/// Install the global logger with `level` as the only filter.
///
/// * `level` - the validated level of `Config`. The case-insensitive parsing
///   (with the aliases of the Python proxy) happened there, so no other
///   value can arrive.
fn init_logging(level: LogLevel) {
    use tracing_subscriber::filter::LevelFilter;

    // A `LevelFilter` is the filter itself, not a name to parse again: the
    // mapping is total, so this step has no failure case and no fallback.
    let filter = LevelFilter::from(match level {
        LogLevel::Error => tracing::Level::ERROR,
        LogLevel::Warn => tracing::Level::WARN,
        LogLevel::Info => tracing::Level::INFO,
        LogLevel::Debug => tracing::Level::DEBUG,
        LogLevel::Trace => tracing::Level::TRACE,
    });

    // `fmt` adds the time and the level before the message, as the log
    // format of 04-09-observability.md describes. No ANSI colors and no
    // target: the line is a time, a level and the message, which is what
    // the acceptance report and `journalctl` read.
    tracing_subscriber::fmt()
        .with_max_level(filter)
        .with_ansi(false)
        .with_target(false)
        .init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shim_failure_lines_name_the_fault() {
        // The plan row "Shim exit code": both failures leave with exit 1,
        // and each line says which fault happened — a connect failure is
        // not a `poll` failure.
        let connect = shim::ShimError::Connect(std::io::Error::other("No such file or directory"));
        assert_eq!(
            shim_error_line("/run/missing.sock", &connect),
            "relay: cannot connect /run/missing.sock: No such file or directory"
        );
        let poll = shim::ShimError::Poll(std::io::Error::from_raw_os_error(libc::EINVAL));
        assert_eq!(
            shim_error_line("/run/session.sock", &poll),
            format!(
                "relay: poll failed: {}",
                std::io::Error::from_raw_os_error(libc::EINVAL)
            )
        );
        // The two lines differ in more than the errno: the fault name is
        // part of the contract.
        assert_ne!(
            shim_error_line("/run/session.sock", &connect)
                .split_once(':')
                .map(|(_, rest)| rest),
            shim_error_line("/run/session.sock", &poll)
                .split_once(':')
                .map(|(_, rest)| rest)
        );
    }
}
