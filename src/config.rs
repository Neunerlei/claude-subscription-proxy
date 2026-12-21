//! Configuration: every `PROXY_*` variable of the contract in one struct.
//!
//! `Config::from_env` reads the process environment once at start and
//! validates every value. An invalid value is an error that stops the start:
//! the proxy does not guess a value. The state paths of the contract live on
//! the struct as functions, so no other module builds a path by hand.
//!
//! Rust concept: a struct, `Result` and the `?` operator. Each parse step
//! returns a `Result`; `?` hands an error to the caller immediately, so the
//! first invalid variable stops the build of the `Config`.

use std::collections::HashMap;
use std::path::PathBuf;

/// The names of every variable that `Config` reads. `from_env` walks this
/// list once; a variable that is absent keeps its contract default.
const VARIABLE_NAMES: [&str; 17] = [
    "PROXY_PORT",
    "PROXY_HOST",
    "PROXY_DEFAULT_MODEL",
    "PROXY_SUBPROCESS_TIMEOUT",
    "PROXY_MAX_REQUEST_BODY",
    "PROXY_LOG_LEVEL",
    "PROXY_STATE_DIR",
    "CLAUDE_BIN",
    "PROXY_SESSION_MODE",
    "PROXY_SESSION_IDLE_TTL",
    "PROXY_SESSION_HELD_TTL",
    "PROXY_SESSION_MAX_AGE",
    "PROXY_SESSION_MAX_GLOBAL",
    "PROXY_SESSION_MAX_PER_CREDENTIAL",
    "PROXY_SESSION_MEMORY_RESERVE_MIB",
    "PROXY_SESSION_ABORT_GRACE",
    "PROXY_RELAY_BIN",
];

/// The filter of the logger. The names are the level names of
/// `PROXY_LOG_LEVEL`; `parse` matches them without case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    /// Parse a level name without case. `WARNING` is an alias of `WARN`,
    /// and `CRITICAL` and `FATAL` are aliases of `ERROR`: the Python proxy
    /// accepted those names through Python's logging module, and
    /// `PROXY_LOG_LEVEL` is a kept variable, so old deployments and habits
    /// keep working.
    ///
    /// * `value` - the raw value of `PROXY_LOG_LEVEL`.
    ///
    /// The error carries the variable name and the value as given, so the
    /// error line at start names the problem.
    pub fn parse(value: &str) -> Result<LogLevel, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "error" | "critical" | "fatal" => Ok(LogLevel::Error),
            "warn" | "warning" => Ok(LogLevel::Warn),
            "info" => Ok(LogLevel::Info),
            "debug" => Ok(LogLevel::Debug),
            "trace" => Ok(LogLevel::Trace),
            _ => Err(format!("PROXY_LOG_LEVEL: unknown level: \"{value}\"")),
        }
    }

    /// The level name as the logger and the start line print it.
    pub fn as_str(&self) -> &'static str {
        match self {
            LogLevel::Error => "ERROR",
            LogLevel::Warn => "WARN",
            LogLevel::Info => "INFO",
            LogLevel::Debug => "DEBUG",
            LogLevel::Trace => "TRACE",
        }
    }
}

/// `live` or `flat`. Live mode keeps one CLI process per conversation; flat
/// mode starts one CLI process per request.
///
/// D34: the production build serves live mode only. Flat mode itself stays
/// load-bearing — it is the path of one request without tools, of a request
/// that cannot start or continue a session, and of the run after a second
/// empty reply — but the switch to it is gone from production: the variable
/// `PROXY_SESSION_MODE` exists only in builds with the feature
/// `test-stubs` (`MODE_SWITCH_EXISTS`), because the integration tests need
/// to force flat mode. The way back to an all-flat proxy is a revert commit
/// and a redeploy, not a variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMode {
    Live,
    Flat,
}

impl SessionMode {
    /// Parse a mode name. Only `live` and `flat` exist.
    ///
    /// * `value` - the raw value of `PROXY_SESSION_MODE`.
    pub fn parse(value: &str) -> Result<SessionMode, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "live" => Ok(SessionMode::Live),
            "flat" => Ok(SessionMode::Flat),
            _ => Err(format!(
                "PROXY_SESSION_MODE: unknown mode: \"{value}\" (expected live or flat)"
            )),
        }
    }

    /// The mode name as the start line and `/health` print it.
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionMode::Live => "live",
            SessionMode::Flat => "flat",
        }
    }
}

/// Whether the mode switch exists in this build. D34: the switch is the
/// variable `PROXY_SESSION_MODE`, and it is a tool of the tests — the
/// integration tests force flat mode with it. Only builds with the feature
/// `test-stubs` have it; the production image builds without the feature,
/// so this constant is `false` there and the proxy serves live mode only.
/// `cfg!` folds to a plain `true`/`false` at compile time, so reading it
/// costs nothing at run time.
pub const MODE_SWITCH_EXISTS: bool = cfg!(feature = "test-stubs");

/// The exact text of the one warning line at start, for the case the plan
/// row of 04-09-observability.md names: `PROXY_SESSION_MODE` is set in a
/// build without the switch. `main` logs it once the logger is installed;
/// `Config::from_map` cannot, because it runs before the logger exists.
pub const MODE_SWITCH_IGNORED: &str =
    "PROXY_SESSION_MODE is ignored: this version serves live mode only - the way back is a revert";

/// Decide the session mode from the raw value of `PROXY_SESSION_MODE`
/// (D34). The pure heart of the rule, so a test can call it with both
/// values of the switch; `Config::from_map` calls it with the real map.
///
/// * `raw` - the value of `PROXY_SESSION_MODE`, `None` when absent.
/// * `switch_exists` - `MODE_SWITCH_EXISTS` in production; the tests pass
///   both values to cover both builds.
///
/// Returns the mode and whether a set variable was ignored. With the
/// switch, the value decides as it always did: absent is live, `live` and
/// `flat` parse, an unknown value is the error that stops the start.
/// Without the switch the mode is always live: an absent variable is not
/// news, and a set variable is ignored — reported through the flag, never
/// an error, because the variable does not exist for this build.
fn decide_session_mode(
    raw: Option<&str>,
    switch_exists: bool,
) -> Result<(SessionMode, bool), String> {
    if !switch_exists {
        return Ok(match raw {
            None => (SessionMode::Live, false),
            // Any value, valid or not, is ignored: the flag asks for the
            // one warning line at start, not for an error.
            Some(_) => (SessionMode::Live, true),
        });
    }
    match raw {
        None => Ok((SessionMode::Live, false)),
        Some(value) => SessionMode::parse(value).map(|mode| (mode, false)),
    }
}

/// Every variable of the contract, validated. Built once at start; the rest
/// of the service reads it.
#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    pub host: String,
    pub default_model: String,
    /// Limit of one CLI run (flat) and of one turn (live), in seconds.
    pub subprocess_timeout_secs: u64,
    /// Body limit of `/v1/messages`, in bytes.
    pub max_request_body: usize,
    pub log_level: LogLevel,
    /// The state directory. The credentials root and every credential
    /// directory live below it; see `creds_root` and `credential_dir`.
    pub state_dir: PathBuf,
    pub claude_bin: String,
    /// The mode the proxy serves. D34: live in every production build; the
    /// variable `PROXY_SESSION_MODE` decides only in builds with the
    /// feature `test-stubs` (`decide_session_mode` holds the rule).
    pub session_mode: SessionMode,
    pub session_idle_ttl_secs: u64,
    pub session_held_ttl_secs: u64,
    pub session_max_age_secs: u64,
    pub session_max_global: usize,
    pub session_max_per_credential: usize,
    /// Memory that a new live session needs free, in MiB.
    pub session_memory_reserve_mib: u64,
    /// Grace time of "Caller gone", in seconds.
    pub session_abort_grace_secs: u64,
    /// The path of the shim. The default is the running executable, because
    /// the shim is a subcommand of the proxy binary.
    pub relay_bin: String,
}

impl Config {
    /// Read every variable from the process environment.
    ///
    /// The read values land in a plain map first: the map is the one input
    /// of `from_map`, which keeps the parsing free of process state and easy
    /// to test.
    pub fn from_env() -> Result<Config, String> {
        let mut values = HashMap::new();
        for name in VARIABLE_NAMES {
            if let Ok(value) = std::env::var(name) {
                values.insert(name.to_string(), value);
            }
        }
        Config::from_map(&values)
    }

    /// Build the `Config` from a map of variable names to values.
    ///
    /// * `values` - the raw values as the environment holds them. Absent
    ///   names keep the defaults of the contract; a present value that does
    ///   not parse is an error with the variable name and the value. The
    ///   exception is `PROXY_SESSION_MODE` in a build without the feature
    ///   `test-stubs`: the variable does not exist there (D34), any value
    ///   is ignored, and the mode is live.
    pub fn from_map(values: &HashMap<String, String>) -> Result<Config, String> {
        // D34: the mode decision lives in `decide_session_mode`. The
        // "ignored" flag is dropped here on purpose — the configuration is
        // built before the logger exists, so `main` reads the environment
        // once more for the one warning line.
        let (session_mode, _mode_switch_ignored) = decide_session_mode(
            values.get("PROXY_SESSION_MODE").map(String::as_str),
            MODE_SWITCH_EXISTS,
        )?;
        Ok(Config {
            port: number(values, "PROXY_PORT", 3456)?,
            host: text(values, "PROXY_HOST", "127.0.0.1"),
            default_model: text(values, "PROXY_DEFAULT_MODEL", "sonnet"),
            subprocess_timeout_secs: number(values, "PROXY_SUBPROCESS_TIMEOUT", 1800)?,
            max_request_body: number(values, "PROXY_MAX_REQUEST_BODY", 32 * 1024 * 1024)?,
            log_level: match values.get("PROXY_LOG_LEVEL") {
                None => LogLevel::Info,
                Some(raw) => LogLevel::parse(raw)?,
            },
            state_dir: expand_home(&text(
                values,
                "PROXY_STATE_DIR",
                "~/.claude-subscription-proxy",
            )),
            claude_bin: text(values, "CLAUDE_BIN", "claude"),
            session_mode,
            session_idle_ttl_secs: number(values, "PROXY_SESSION_IDLE_TTL", 600)?,
            session_held_ttl_secs: number(values, "PROXY_SESSION_HELD_TTL", 1800)?,
            session_max_age_secs: number(values, "PROXY_SESSION_MAX_AGE", 21600)?,
            session_max_global: number(values, "PROXY_SESSION_MAX_GLOBAL", 8)?,
            session_max_per_credential: number(values, "PROXY_SESSION_MAX_PER_CREDENTIAL", 4)?,
            session_memory_reserve_mib: number(values, "PROXY_SESSION_MEMORY_RESERVE_MIB", 512)?,
            session_abort_grace_secs: number(values, "PROXY_SESSION_ABORT_GRACE", 30)?,
            relay_bin: match values.get("PROXY_RELAY_BIN") {
                Some(raw) => raw.clone(),
                // The shim is a subcommand of this binary, so the default is
                // the path of the running executable. A fixed name is the
                // fallback for a failed `current_exe` call.
                None => default_relay_bin(),
            },
        })
    }

    /// The root of the per-credential state: `<STATE_DIR>/creds`.
    pub fn creds_root(&self) -> PathBuf {
        self.state_dir.join("creds")
    }

    /// The directory of one credential below the credentials root.
    ///
    /// * `key` - the credential key: the first 16 hex characters of the
    ///   SHA-256 of the token (`credentials::credential_key`).
    pub fn credential_dir(&self, key: &str) -> PathBuf {
        self.creds_root().join(key)
    }
}

/// Read a number variable, or `default` when the variable is absent.
///
/// * `values` - the raw variable map.
/// * `name` - the variable name, for the error message.
/// * `default` - the value of the contract.
fn number<T: std::str::FromStr>(
    values: &HashMap<String, String>,
    name: &str,
    default: T,
) -> Result<T, String> {
    match values.get(name) {
        // Python's `int()` tolerates surrounding spaces; `trim` keeps that
        // behavior. Every other value is an error that names the variable
        // and the value, so the operator sees the typo at start.
        None => Ok(default),
        Some(raw) => raw
            .trim()
            .parse::<T>()
            .map_err(|_| format!("{name}: invalid value: \"{raw}\" (expected a number)")),
    }
}

/// Read a text variable, or `default` when the variable is absent. A text
/// variable has no wrong value, so no validation happens here.
fn text(values: &HashMap<String, String>, name: &str, default: &str) -> String {
    values
        .get(name)
        .map(|raw| raw.trim().to_string())
        .unwrap_or_else(|| default.to_string())
}

/// Expand a leading `~` to the home directory, like Python's
/// `os.path.expanduser` for the default `PROXY_STATE_DIR`.
///
/// * `path` - the raw value. `~` alone and `~/...` expand; a `~name` form
///   stays literal (the container has no other users).
fn expand_home(path: &str) -> PathBuf {
    let home = std::env::var("HOME").ok();
    // A let-chain (`if let ... && let ...`) combines the checks without
    // nesting: the second `let` only runs when the first condition held,
    // and its binding (`home`, the `&str` inside the `Option`) is visible
    // in the branch below it.
    if path == "~"
        && let Some(home) = home.as_deref()
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = home.as_deref()
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

/// The default of `PROXY_RELAY_BIN`: the path of the running executable,
/// or the plain binary name when `current_exe` fails.
fn default_relay_bin() -> String {
    std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "claude-subscription-proxy".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a variable map from name/value pairs, in test code.
    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn defaults_match_the_contract() {
        let config = Config::from_map(&map(&[])).expect("defaults must parse");
        assert_eq!(config.port, 3456);
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.default_model, "sonnet");
        assert_eq!(config.subprocess_timeout_secs, 1800);
        assert_eq!(config.max_request_body, 33554432);
        assert_eq!(config.log_level, LogLevel::Info);
        assert!(
            config
                .state_dir
                .to_string_lossy()
                .ends_with(".claude-subscription-proxy")
        );
        assert_eq!(config.claude_bin, "claude");
        assert_eq!(config.session_mode, SessionMode::Live);
        assert_eq!(config.session_idle_ttl_secs, 600);
        assert_eq!(config.session_held_ttl_secs, 1800);
        assert_eq!(config.session_max_age_secs, 21600);
        assert_eq!(config.session_max_global, 8);
        assert_eq!(config.session_max_per_credential, 4);
        assert_eq!(config.session_memory_reserve_mib, 512);
        assert_eq!(config.session_abort_grace_secs, 30);
    }

    #[test]
    fn invalid_port_is_an_error() {
        let error = Config::from_map(&map(&[("PROXY_PORT", "not-a-number")]))
            .expect_err("a number that is not a number must stop the start");
        assert!(
            error.contains("PROXY_PORT"),
            "error names the variable: {error}"
        );
        assert!(
            error.contains("not-a-number"),
            "error names the value: {error}"
        );
    }

    #[test]
    fn unknown_session_mode_is_an_error() {
        // The rule of the switch, per build. `MODE_SWITCH_EXISTS` carries
        // the build, so this test says the truth of both: with the
        // feature, the variable exists and an unknown value is the error
        // that stops the start — through the pure function and through
        // `from_map`. Without the feature, the variable does not exist
        // (D34): any value is ignored, the mode is live, and the warning
        // flag is set — no error anywhere.
        let decided = decide_session_mode(Some("sticky"), MODE_SWITCH_EXISTS);
        if MODE_SWITCH_EXISTS {
            let error = decided.expect_err("an unknown mode must stop the start");
            assert!(error.contains("PROXY_SESSION_MODE"), "error: {error}");
            assert!(error.contains("sticky"), "error: {error}");
            let error = Config::from_map(&map(&[("PROXY_SESSION_MODE", "sticky")]))
                .expect_err("an unknown mode must stop the start");
            assert!(error.contains("PROXY_SESSION_MODE"), "error: {error}");
            assert!(error.contains("sticky"), "error: {error}");
        } else {
            let (mode, ignored) =
                decided.expect("a build without the switch takes no error for the variable");
            assert_eq!(mode, SessionMode::Live);
            assert!(ignored, "a set variable is ignored and reported");
            let config = Config::from_map(&map(&[("PROXY_SESSION_MODE", "sticky")]))
                .expect("the variable is ignored in a build without the switch");
            assert_eq!(config.session_mode, SessionMode::Live);
        }
    }

    // ---- D34: the mode switch is a tool of the tests ----
    // The pure function is called with both values of the switch, so the
    // pair of tests covers both builds no matter which one runs them.

    #[test]
    fn with_the_switch_the_variable_decides_the_mode() {
        // Absent: the contract default, and nothing to report.
        let (mode, ignored) =
            decide_session_mode(None, true).expect("an absent variable is no error");
        assert_eq!(mode, SessionMode::Live);
        assert!(!ignored, "an absent variable is not ignored");

        // A known value parses as today, and nothing to report.
        let (mode, ignored) = decide_session_mode(Some("flat"), true).expect("flat must parse");
        assert_eq!(mode, SessionMode::Flat);
        assert!(!ignored, "a parsed value is not ignored");

        // An unknown value stays the error of today.
        let error = decide_session_mode(Some("sticky"), true)
            .expect_err("an unknown mode must stop the start");
        assert!(error.contains("PROXY_SESSION_MODE"), "error: {error}");
        assert!(error.contains("sticky"), "error: {error}");
    }

    #[test]
    fn without_the_switch_the_mode_is_always_live() {
        let (mode, ignored) =
            decide_session_mode(None, false).expect("an absent variable is no error");
        assert_eq!(mode, SessionMode::Live);
        assert!(!ignored, "an absent variable is not ignored");

        // Any set value — a valid one and an unknown one — is ignored,
        // never an error: the variable does not exist for a build without
        // the switch. The flag asks for the one warning line at start.
        for raw in ["flat", "sticky"] {
            let (mode, ignored) = decide_session_mode(Some(raw), false)
                .expect("a set variable cannot stop a build without the switch");
            assert_eq!(mode, SessionMode::Live, "raw={raw}");
            assert!(ignored, "raw={raw} must be reported as ignored");
        }
    }

    #[test]
    fn unknown_log_level_is_an_error() {
        let error = Config::from_map(&map(&[("PROXY_LOG_LEVEL", "loud")]))
            .expect_err("an unknown level must stop the start");
        assert!(error.contains("PROXY_LOG_LEVEL"), "error: {error}");
        assert!(error.contains("loud"), "error: {error}");
    }

    #[test]
    fn log_level_is_case_insensitive() {
        let config = Config::from_map(&map(&[("PROXY_LOG_LEVEL", "DeBuG")]))
            .expect("level names match without case");
        assert_eq!(config.log_level, LogLevel::Debug);
    }

    #[test]
    fn warning_is_an_alias_of_warn() {
        // The Python proxy accepted the level names of Python's logging
        // module; the kept variable keeps accepting them.
        let config =
            Config::from_map(&map(&[("PROXY_LOG_LEVEL", "WARNING")])).expect("WARNING must parse");
        assert_eq!(config.log_level, LogLevel::Warn);
    }

    #[test]
    fn critical_is_an_alias_of_error() {
        let config = Config::from_map(&map(&[("PROXY_LOG_LEVEL", "critical")]))
            .expect("CRITICAL must parse");
        assert_eq!(config.log_level, LogLevel::Error);
    }

    #[test]
    fn fatal_is_an_alias_of_error() {
        let config =
            Config::from_map(&map(&[("PROXY_LOG_LEVEL", "Fatal")])).expect("FATAL must parse");
        assert_eq!(config.log_level, LogLevel::Error);
    }

    #[test]
    fn relay_bin_comes_from_the_variable_when_set() {
        let config = Config::from_map(&map(&[(
            "PROXY_RELAY_BIN",
            "/usr/local/bin/claude-subscription-proxy",
        )]))
        .expect("the variable must parse");
        assert_eq!(config.relay_bin, "/usr/local/bin/claude-subscription-proxy");
    }

    #[test]
    fn state_paths_derive_from_the_state_dir() {
        let config = Config::from_map(&map(&[("PROXY_STATE_DIR", "/tmp/state")]))
            .expect("the state dir must parse");
        assert_eq!(config.creds_root(), PathBuf::from("/tmp/state/creds"));
        assert_eq!(
            config.credential_dir("0123456789abcdef"),
            PathBuf::from("/tmp/state/creds/0123456789abcdef")
        );
    }
}
