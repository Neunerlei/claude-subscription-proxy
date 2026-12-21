//! Credentials: the registry, the quota record and the state directories.
//!
//! Every distinct credential gets an isolated subtree below
//! `<STATE_DIR>/creds/<key>/`, where `<key>` is the first 16 hex characters
//! of the SHA-256 of the token — the token itself never becomes a file name
//! and is never stored. The subtree holds the CLI's private `home/` (its
//! `CLAUDE_CONFIG_DIR` and `HOME`), the `run/` directory of the live session
//! sockets, and the `quota.json` record of the subscription window. A
//! registry in memory shares one entry per credential key between
//! concurrent requests, so their quota writes do not interleave.
//!
//! Rust concept: ownership of a value that holds a directory. The registry
//! owns one `Arc<Credential>` per key: cloning the `Arc` shares the same
//! value (the same directories and the same quota record) between the
//! concurrent requests, and the registry keeps every entry for the life of
//! the process — it never drops an entry. The quota record keeps its state
//! in a `Mutex` and writes it through `quota.json.tmp` plus a rename, so a
//! reader never sees a half-written file.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::Config;

/// The length of the credential key, in hex characters.
const CRED_KEY_LEN: usize = 16;
/// The CLI home of one credential, below its directory.
const HOME_DIRNAME: &str = "home";
/// The socket directory of the live sessions of one credential.
const RUN_DIRNAME: &str = "run";
/// The quota record of one credential.
const QUOTA_FILENAME: &str = "quota.json";

/// The window of the quota record: 5 hours, in seconds.
pub const QUOTA_SESSION_WINDOW_SECS: u64 = 5 * 3600;

/// The first 16 hex characters of the SHA-256 of the token.
///
/// * `token` - the subscription token of the request.
pub fn credential_key(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    hex::encode(digest)[..CRED_KEY_LEN].to_string()
}

/// The paths of one credential below the state directory.
#[derive(Debug, Clone)]
pub struct CredentialPaths {
    /// The directory of the credential: `<STATE_DIR>/creds/<key>`.
    pub dir: PathBuf,
    /// `CLAUDE_CONFIG_DIR` and `HOME` of the CLI of this credential.
    pub home: PathBuf,
    /// The socket directory of the live sessions of this credential.
    pub run: PathBuf,
    /// The quota record of this credential.
    pub quota_file: PathBuf,
}

impl CredentialPaths {
    /// Build the paths of one credential from its key.
    ///
    /// * `config` - the service configuration, for the state directory.
    /// * `key` - the credential key (`credential_key`).
    pub fn from_config(config: &Config, key: &str) -> CredentialPaths {
        let dir = config.credential_dir(key);
        CredentialPaths {
            home: dir.join(HOME_DIRNAME),
            run: dir.join(RUN_DIRNAME),
            quota_file: dir.join(QUOTA_FILENAME),
            dir,
        }
    }

    /// Create `home/` and `run/` on first use. The proxy calls this once per
    /// credential, before the first CLI run. Existing directories stay.
    pub fn ensure_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(&self.home)?;
        fs::create_dir_all(&self.run)?;
        Ok(())
    }
}

/// The fields of the quota record, as `quota.json` stores them. The field
/// names are the ones of today, so a rollback to the Python proxy keeps
/// reading the file. The record is only written from here — the reader is
/// `Quota::open`, which reads the file field by field.
#[derive(Debug, Clone, Serialize)]
pub struct QuotaState {
    /// From `rate_limit_info.status`: `allowed`, `throttled`, `denied`, ...
    #[serde(default = "default_status")]
    pub status: String,
    /// From `rate_limit_info.resetsAt`, as epoch seconds. `0` when unknown.
    #[serde(default)]
    pub resets_at: f64,
    #[serde(default)]
    pub rate_limit_type: Option<String>,
    #[serde(default)]
    pub overage_status: Option<String>,
    #[serde(default)]
    pub is_using_overage: bool,
    /// The sum of the costs of the CLI turns, four decimals.
    #[serde(default)]
    pub session_cost_usd: f64,
    /// Plus one for each request that a CLI run serves.
    #[serde(default)]
    pub session_turns: u64,
    /// The start of the window. Reset when the window is over.
    #[serde(default)]
    pub session_started_at: f64,
    /// The time of the last `rate_limit_event`.
    #[serde(default)]
    pub last_event_at: f64,
}

/// The initial `status` of a fresh record.
fn default_status() -> String {
    "allowed".to_string()
}

impl Default for QuotaState {
    fn default() -> Self {
        QuotaState {
            status: default_status(),
            resets_at: 0.0,
            rate_limit_type: None,
            overage_status: None,
            is_using_overage: false,
            session_cost_usd: 0.0,
            session_turns: 0,
            session_started_at: now_secs(),
            last_event_at: 0.0,
        }
    }
}

/// The snapshot of one quota record, as `/quota` serves it: the record
/// fields at the top level and the window length in `config`.
///
/// Rust concept: `#[serde(flatten)]` merges the fields of `state` into the
/// top level of the serialized snapshot instead of nesting them under a
/// `state` key — the shape `/quota` served today.
#[derive(Debug, Clone, Serialize)]
pub struct QuotaSnapshot {
    #[serde(flatten)]
    pub state: QuotaState,
    pub config: Value,
}

/// The quota record of one credential: the subscription window state that
/// powers the `retry-after` header of the 429 and the `/quota` snapshot.
/// Mutations write the file at once, through `quota.json.tmp` and a rename.
pub struct Quota {
    /// The path of `quota.json`.
    path: PathBuf,
    /// The record in memory. The lock serializes the mutations of the
    /// concurrent requests that share one credential.
    state: Mutex<QuotaState>,
}

impl Quota {
    /// Load the record of one credential. The production file was written
    /// by the Python proxy, which copies each field of an event verbatim —
    /// so the file is read field by field, and a field of another form
    /// falls back to its default with one warning that names the field,
    /// instead of erasing the whole record. A fresh record replaces the
    /// file when it is missing or is not JSON at all, as the Python proxy
    /// rewrites a file it cannot read; a read error of another kind is an
    /// error, not a fresh record. A window that is over resets at load, as
    /// the contract prescribes.
    ///
    /// * `path` - the path of `quota.json`.
    pub fn open(path: PathBuf) -> io::Result<Quota> {
        let (mut state, fresh) = match fs::read_to_string(&path) {
            // A read error of another kind is real: report it, do not
            // silently throw the record away.
            Err(error) if error.kind() == io::ErrorKind::NotFound => (QuotaState::default(), true),
            Err(error) => return Err(error),
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                // Not JSON at all: a fresh record, as with a missing file.
                Err(_) => (QuotaState::default(), true),
                Ok(body) => {
                    let mut state = QuotaState::default();
                    read_state_fields(&body, &mut state);
                    (state, false)
                }
            },
        };
        maybe_reset_window(&mut state, now_secs());
        let quota = Quota {
            path,
            state: Mutex::new(state),
        };
        // A fresh record is written at once — when the file was missing and
        // when it was not JSON, like the Python proxy. A readable file is
        // written by the next mutation, like today.
        if fresh {
            quota.save()?;
        }
        Ok(quota)
    }

    /// The lock of the record. A panic of another request leaves the data
    /// intact, so a poisoned lock is recovered instead of spreading the
    /// panic to this request.
    fn lock_state(&self) -> MutexGuard<'_, QuotaState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whole seconds from now to `resets_at`, from the last
    /// `rate_limit_event`. `None` when the record does not know a reset
    /// time or when it is already over.
    pub fn retry_after_secs(&self) -> Option<u64> {
        let state = self.lock_state();
        retry_after_secs_of(&state)
    }

    /// Update the five rate-limit fields and `last_event_at` from the
    /// `rate_limit_info` object of a `rate_limit_event`, and persist the
    /// write. The Python proxy overwrites a field whenever the event
    /// carries the key, also with a null: a present key with a usable
    /// value updates the field, and a present key with a value of another
    /// form clears it (the nullable fields become `None`, `resets_at`
    /// becomes `0.0`, `is_using_overage` becomes `false`, and `status`
    /// stays `allowed`). A key the event does not carry leaves the field
    /// alone.
    ///
    /// * `info` - the `rate_limit_info` object of the event.
    pub fn update_rate_limit(&self, info: &Value) -> io::Result<()> {
        if !info.is_object() {
            return Ok(());
        }
        let mut state = self.lock_state();
        match info.get("status") {
            Some(Value::String(status)) => state.status = status.clone(),
            // A present status of another form cannot name a state; the
            // default of a fresh record is `allowed`.
            Some(_) => state.status = "allowed".to_string(),
            None => {}
        }
        match info.get("resetsAt") {
            Some(Value::Number(resets_at)) => state.resets_at = resets_at.as_f64().unwrap_or(0.0),
            Some(_) => state.resets_at = 0.0,
            None => {}
        }
        match info.get("rateLimitType") {
            Some(Value::String(kind)) => state.rate_limit_type = Some(kind.clone()),
            Some(_) => state.rate_limit_type = None,
            None => {}
        }
        match info.get("overageStatus") {
            Some(Value::String(overage)) => state.overage_status = Some(overage.clone()),
            Some(_) => state.overage_status = None,
            None => {}
        }
        match info.get("isUsingOverage") {
            Some(Value::Bool(using)) => state.is_using_overage = *using,
            Some(_) => state.is_using_overage = false,
            None => {}
        }
        state.last_event_at = now_secs();
        self.save_locked(&state)
    }

    /// Count one served request: the window resets first when it is over
    /// (the contract checks the window at load and before each turn count),
    /// then `session_turns` grows by one and the write is persisted.
    pub fn count_request(&self) -> io::Result<()> {
        let mut state = self.lock_state();
        maybe_reset_window(&mut state, now_secs());
        state.session_turns += 1;
        self.save_locked(&state)
    }

    /// Add the cost of one CLI turn to the record, rounded to four
    /// decimals. A delta of zero or below changes nothing, as today: the
    /// cost is the difference of a running total, and only a real increase
    /// counts.
    ///
    /// * `delta` - the cost difference of the turn, in dollars.
    pub fn add_cost(&self, delta: f64) -> io::Result<()> {
        if delta <= 0.0 {
            return Ok(());
        }
        let mut state = self.lock_state();
        state.session_cost_usd = round_four(state.session_cost_usd + delta);
        self.save_locked(&state)
    }

    /// The snapshot of the record, as `/quota` serves it.
    pub fn snapshot(&self) -> QuotaSnapshot {
        let state = self.lock_state();
        QuotaSnapshot {
            config: json!({ "session_window_s": QUOTA_SESSION_WINDOW_SECS }),
            state: state.clone(),
        }
    }

    /// Write the record through `quota.json.tmp` and a rename, so the file
    /// on the volume is never half-written.
    fn save_locked(&self, state: &QuotaState) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = PathBuf::from(format!("{}.tmp", self.path.display()));
        let text = serde_json::to_string_pretty(state).unwrap_or_else(|_| "{}".to_string());
        fs::write(&tmp, text)?;
        // The rename replaces the target in one step on the same filesystem.
        fs::rename(&tmp, &self.path)
    }

    /// Write the record; used by `open` with the lock already released.
    fn save(&self) -> io::Result<()> {
        let state = self.lock_state();
        self.save_locked(&state)
    }
}

/// The reset time of a record as whole seconds from now, or `None`.
fn retry_after_secs_of(state: &QuotaState) -> Option<u64> {
    if state.resets_at <= 0.0 {
        return None;
    }
    let secs = state.resets_at - now_secs();
    let secs = secs.floor();
    if secs > 0.0 { Some(secs as u64) } else { None }
}

/// Reset the window of a record when it is over: the cost and the turn
/// count go to zero and the window starts again at `now`.
fn maybe_reset_window(state: &mut QuotaState, now: f64) {
    if now - state.session_started_at > QUOTA_SESSION_WINDOW_SECS as f64 {
        state.session_cost_usd = 0.0;
        state.session_turns = 0;
        state.session_started_at = now;
    }
}

/// Read the fields of a stored record one by one. The Python proxy copied
/// each field of an event verbatim into the file, so a stored value can be
/// a float where a count is expected, or null where a bool is expected:
/// every field falls back to its default instead of failing the record,
/// and a fallback logs one warning that names the field. A JSON null is
/// the stored form of "no value" and takes the default without a warning,
/// because the defaults below are exactly what the Python proxy stores
/// for "no value".
fn read_state_fields(body: &Value, state: &mut QuotaState) {
    match body.get("status") {
        None | Some(Value::Null) => {}
        Some(Value::String(status)) => state.status = status.clone(),
        Some(_) => fallback_field("status"),
    }
    match body.get("resets_at") {
        None | Some(Value::Null) => {}
        Some(Value::Number(resets_at)) => state.resets_at = resets_at.as_f64().unwrap_or(0.0),
        Some(_) => fallback_field("resets_at"),
    }
    match body.get("rate_limit_type") {
        None | Some(Value::Null) => {}
        Some(Value::String(kind)) => state.rate_limit_type = Some(kind.clone()),
        Some(_) => fallback_field("rate_limit_type"),
    }
    match body.get("overage_status") {
        None | Some(Value::Null) => {}
        Some(Value::String(overage)) => state.overage_status = Some(overage.clone()),
        Some(_) => fallback_field("overage_status"),
    }
    match body.get("is_using_overage") {
        None | Some(Value::Null) => {}
        Some(Value::Bool(using)) => state.is_using_overage = *using,
        Some(_) => fallback_field("is_using_overage"),
    }
    match body.get("session_cost_usd") {
        None | Some(Value::Null) => {}
        Some(Value::Number(cost)) => state.session_cost_usd = cost.as_f64().unwrap_or(0.0),
        Some(_) => fallback_field("session_cost_usd"),
    }
    match body.get("session_turns") {
        None | Some(Value::Null) => {}
        // `session_turns` is never copied from an event; a file of another
        // writer can still hold a float here. A count in [0, 2^53)
        // converts — the range where every value is exact and no `u64`
        // saturation can happen — and everything else takes the default
        // with a warning.
        Some(stored) => match count_of(Some(stored)) {
            Some(turns) => state.session_turns = turns,
            None => fallback_field("session_turns"),
        },
    }
    match body.get("session_started_at") {
        None | Some(Value::Null) => {}
        Some(Value::Number(started)) => {
            state.session_started_at = started.as_f64().unwrap_or(0.0);
        }
        Some(_) => fallback_field("session_started_at"),
    }
    match body.get("last_event_at") {
        None | Some(Value::Null) => {}
        Some(Value::Number(last)) => state.last_event_at = last.as_f64().unwrap_or(0.0),
        Some(_) => fallback_field("last_event_at"),
    }
}

/// One warning per fallback field, so the operator sees which stored value
/// the proxy could not convert.
fn fallback_field(name: &str) {
    tracing::warn!("quota.json: field {name} has another type - using the default");
}

/// A stored count as `u64`: only a number in `[0, 2^53)` converts — the
/// range where every value is exact and the `as u64` cast cannot saturate.
/// A whole number converts exactly through `as_u64`; a float form goes
/// through `as_f64`. Any other shape or value gives `None`, and the caller
/// falls back to the field default.
fn count_of(value: Option<&Value>) -> Option<u64> {
    let top = 9_007_199_254_740_992.0; // 2^53
    match value {
        Some(Value::Number(count)) => {
            if let Some(count) = count.as_u64() {
                if (count as f64) < top {
                    return Some(count);
                }
                return None;
            }
            match count.as_f64() {
                Some(count) if count >= 0.0 && count < top => Some(count as u64),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Round to four decimals, as the contract stores the cost.
fn round_four(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

/// The current time as epoch seconds with fractions.
fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// One credential of the registry: the state paths and the quota record.
/// No token is stored — the key is the identity of the credential.
pub struct Credential {
    /// The credential key: the SHA-256 prefix of the token.
    pub key: String,
    /// The directories of the credential on the state volume.
    pub paths: CredentialPaths,
    /// The quota record of the credential, shared by its requests.
    pub quota: Quota,
}

/// The registry in memory: one entry per credential key, shared by the
/// concurrent requests of that credential. Keyed by the hash, never by the
/// token; the set is bounded by the credentials the gateway sends.
#[derive(Default)]
pub struct CredentialRegistry {
    entries: Mutex<HashMap<String, Arc<Credential>>>,
}

impl CredentialRegistry {
    /// An empty registry.
    pub fn new() -> CredentialRegistry {
        CredentialRegistry::default()
    }

    /// The entry of a token, created on first use: the directories are
    /// created and the quota record is loaded. A second call for the same
    /// token returns the same shared entry without touching the disk.
    ///
    /// * `config` - the service configuration, for the state directory.
    /// * `token` - the subscription token of the request.
    pub fn get_or_create(&self, config: &Config, token: &str) -> io::Result<Arc<Credential>> {
        let key = credential_key(token);
        // The lock is held across the directory creation: a credential is
        // created once, and two concurrent first requests then share one
        // entry instead of racing on the disk.
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = entries.get(&key) {
            return Ok(existing.clone());
        }
        let paths = CredentialPaths::from_config(config, &key);
        paths.ensure_dirs()?;
        let quota = Quota::open(paths.quota_file.clone())?;
        let credential = Arc::new(Credential {
            key: key.clone(),
            paths,
            quota,
        });
        entries.insert(key, credential.clone());
        Ok(credential)
    }

    /// The number of entries, for the tests and for a later health check.
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// True when no credential has been used yet.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap as Map;

    /// A `Config` whose state directory is a fresh temporary directory.
    fn config_in(tmp: &std::path::Path) -> Config {
        let values: Map<String, String> =
            [("PROXY_STATE_DIR".to_string(), tmp.display().to_string())]
                .into_iter()
                .collect();
        Config::from_map(&values).expect("the test configuration must parse")
    }

    #[test]
    fn key_of_a_known_token() {
        // Computed with: printf '%s' '<token>' | sha256sum | cut -c1-16
        assert_eq!(
            credential_key("sk-ant-oat-stub-token-for-tests"),
            "2874768d05647ea0"
        );
        // Sixteen characters: the key never holds the whole digest.
        assert_eq!(credential_key("anything").len(), CRED_KEY_LEN);
    }

    #[test]
    fn directories_are_created_on_first_use() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let config = config_in(tmp.path());
        let registry = CredentialRegistry::new();
        let credential = registry
            .get_or_create(&config, "sk-ant-oat-stub-token-for-tests")
            .expect("creation must succeed");
        assert!(credential.paths.home.is_dir(), "home/ exists");
        assert!(credential.paths.run.is_dir(), "run/ exists");
        assert!(credential.paths.quota_file.is_file(), "quota.json exists");
    }

    #[test]
    fn two_tokens_give_two_directories() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let config = config_in(tmp.path());
        let registry = CredentialRegistry::new();
        let first = registry
            .get_or_create(&config, "sk-ant-oat-stub-token-for-tests")
            .expect("creation must succeed");
        let second = registry
            .get_or_create(&config, "sk-ant-oat-other-token-for-tests")
            .expect("creation must succeed");
        assert_ne!(first.key, second.key);
        assert_ne!(first.paths.dir, second.paths.dir);
        assert!(first.paths.home.is_dir());
        assert!(second.paths.home.is_dir());
        // Both directories live below the credentials root of the contract.
        assert_eq!(
            first.paths.dir.parent(),
            Some(config.creds_root().as_path())
        );
    }

    #[test]
    fn one_token_gives_one_entry_in_the_registry() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let config = config_in(tmp.path());
        let registry = CredentialRegistry::new();
        let first = registry
            .get_or_create(&config, "sk-ant-oat-stub-token-for-tests")
            .expect("creation must succeed");
        let second = registry
            .get_or_create(&config, "sk-ant-oat-stub-token-for-tests")
            .expect("the second lookup must succeed");
        // The same shared entry: the two requests mutate one quota record.
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(registry.len(), 1);
    }

    // ---- Quota record ----

    /// The path of a quota file in a fresh temporary directory.
    fn quota_path(tmp: &tempfile::TempDir) -> PathBuf {
        tmp.path()
            .join("creds")
            .join("0123456789abcdef")
            .join("quota.json")
    }

    /// Write a quota file with the given values, for the load tests.
    fn write_quota_file(path: &std::path::Path, state: &QuotaState) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        let text = serde_json::to_string(state).expect("serialize");
        std::fs::write(path, text).expect("write");
    }

    #[test]
    fn load_missing_file_creates_defaults() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = quota_path(&tmp);
        let quota = Quota::open(path.clone()).expect("open must succeed");
        // The record is created on disk with the initial values.
        assert!(path.is_file());
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.status, "allowed");
        assert_eq!(snapshot.state.resets_at, 0.0);
        assert_eq!(snapshot.state.rate_limit_type, None);
        assert_eq!(snapshot.state.overage_status, None);
        assert!(!snapshot.state.is_using_overage);
        assert_eq!(snapshot.state.session_cost_usd, 0.0);
        assert_eq!(snapshot.state.session_turns, 0);
        assert_eq!(snapshot.state.last_event_at, 0.0);
        assert!(snapshot.state.session_started_at > 0.0);
        // The snapshot carries the window of the contract.
        assert_eq!(
            snapshot.config["session_window_s"],
            json!(QUOTA_SESSION_WINDOW_SECS)
        );
    }

    #[test]
    fn window_reset_after_five_hours() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = quota_path(&tmp);
        let now = now_secs();
        // A record from 20,000 seconds ago: over the 18,000-second window.
        write_quota_file(
            &path,
            &QuotaState {
                session_started_at: now - 20_000.0,
                session_cost_usd: 5.0,
                session_turns: 10,
                ..QuotaState::default()
            },
        );
        let quota = Quota::open(path).expect("open must succeed");
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.session_cost_usd, 0.0);
        assert_eq!(snapshot.state.session_turns, 0);
        assert!(snapshot.state.session_started_at >= now);
    }

    #[test]
    fn window_stays_inside_five_hours() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = quota_path(&tmp);
        let now = now_secs();
        // A record from an hour ago stays as it is.
        write_quota_file(
            &path,
            &QuotaState {
                session_started_at: now - 3600.0,
                session_cost_usd: 1.25,
                session_turns: 42,
                ..QuotaState::default()
            },
        );
        let quota = Quota::open(path).expect("open must succeed");
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.session_turns, 42);
        assert_eq!(snapshot.state.session_cost_usd, 1.25);
    }

    #[test]
    fn python_style_record_loads_field_by_field() {
        // A file as the Python proxy writes it: indented, with `null` where
        // the proxy expects a bool (it copied an event field verbatim).
        // Every good field keeps its value.
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = quota_path(&tmp);
        let text = r#"{
  "status": "allowed",
  "resets_at": 1797000000,
  "rate_limit_type": "five_hour",
  "overage_status": null,
  "is_using_overage": null,
  "session_cost_usd": 3.5,
  "session_turns": 12,
  "session_started_at": RECENT,
  "last_event_at": 1797000123
}"#
        .replace("RECENT", &format!("{}", now_secs() - 3600.0));
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(&path, text).expect("write");
        let quota = Quota::open(path).expect("open must succeed");
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.status, "allowed");
        assert_eq!(snapshot.state.resets_at, 1797000000.0);
        assert_eq!(snapshot.state.rate_limit_type.as_deref(), Some("five_hour"));
        assert_eq!(snapshot.state.overage_status, None);
        assert!(!snapshot.state.is_using_overage);
        assert_eq!(snapshot.state.session_cost_usd, 3.5);
        assert_eq!(snapshot.state.session_turns, 12);
        assert_eq!(snapshot.state.last_event_at, 1797000123.0);
    }

    #[test]
    fn float_turn_count_converts() {
        // The second case: Python copies a count verbatim as a float; the
        // field converts instead of erasing the record.
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = quota_path(&tmp);
        let text = r#"{
  "status": "throttled",
  "resets_at": 1797000000.5,
  "rate_limit_type": null,
  "overage_status": null,
  "is_using_overage": false,
  "session_cost_usd": 7.25,
  "session_turns": 12.0,
  "session_started_at": RECENT,
  "last_event_at": 1797000123.0
}"#
        .replace("RECENT", &format!("{}", now_secs() - 3600.0));
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(&path, text).expect("write");
        let quota = Quota::open(path).expect("open must succeed");
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.status, "throttled");
        assert_eq!(snapshot.state.resets_at, 1797000000.5);
        assert_eq!(snapshot.state.session_cost_usd, 7.25);
        assert_eq!(snapshot.state.session_turns, 12);
    }

    #[test]
    fn broken_field_falls_back_to_its_default() {
        // A field of another form falls back to its default; the other
        // fields of the record survive.
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = quota_path(&tmp);
        let text = r#"{
  "status": "throttled",
  "resets_at": "soon",
  "is_using_overage": "no",
  "session_cost_usd": 3.5,
  "session_turns": 12,
  "session_started_at": RECENT
}"#
        .replace("RECENT", &format!("{}", now_secs() - 3600.0));
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(&path, text).expect("write");
        let quota = Quota::open(path).expect("open must succeed");
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.status, "throttled");
        assert_eq!(snapshot.state.resets_at, 0.0);
        assert!(!snapshot.state.is_using_overage);
        assert_eq!(snapshot.state.session_cost_usd, 3.5);
        assert_eq!(snapshot.state.session_turns, 12);
    }

    #[test]
    fn not_json_starts_a_fresh_record() {
        // A file that is not JSON at all behaves like a missing file, and
        // the fresh record replaces it at once.
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = quota_path(&tmp);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(&path, "not json").expect("write");
        let quota = Quota::open(path.clone()).expect("open must succeed");
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.session_turns, 0);
        assert_eq!(snapshot.state.session_cost_usd, 0.0);
        assert_eq!(snapshot.state.status, "allowed");
        // The file is rewritten with the fresh record, like the Python
        // proxy rewrites a file it cannot read.
        let rewritten = std::fs::read_to_string(&path).expect("read");
        assert!(rewritten.contains("\"status\""), "rewritten: {rewritten}");
    }

    #[test]
    fn unreadable_path_is_an_error() {
        // A directory at the place of the file is a read error of another
        // kind: the proxy reports it instead of silently starting a fresh
        // record, and the directory stays untouched.
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = quota_path(&tmp);
        std::fs::create_dir_all(&path).expect("dirs");
        let error = match Quota::open(path.clone()) {
            Err(error) => error,
            Ok(_) => panic!("a directory is an error, not a fresh record"),
        };
        assert_ne!(error.kind(), io::ErrorKind::NotFound);
        assert!(path.is_dir(), "no record was written over the directory");
    }

    #[test]
    fn turn_count_out_of_range_takes_the_default() {
        // A stored `1e30` would saturate to u64::MAX and the next count
        // request would overflow: a count outside [0, 2^53) takes the
        // default, and the neighboring fields survive. The top of the
        // range converts.
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = quota_path(&tmp);
        let text = r#"{
  "status": "allowed",
  "session_cost_usd": 3.5,
  "session_turns": 1e30,
  "session_started_at": RECENT
}"#
        .replace("RECENT", &format!("{}", now_secs() - 3600.0));
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(&path, text).expect("write");
        let quota = Quota::open(path).expect("open must succeed");
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.session_turns, 0);
        assert_eq!(snapshot.state.session_cost_usd, 3.5);

        // A count below 2^53 converts; 2^53 itself is outside the range.
        let top = quota_path(&tmp).with_extension("top.json");
        let text = r#"{
  "status": "allowed",
  "session_turns": 9007199254740990,
  "session_started_at": RECENT
}"#
        .replace("RECENT", &format!("{}", now_secs() - 3600.0));
        std::fs::write(&top, text).expect("write");
        let quota = Quota::open(top).expect("open must succeed");
        assert_eq!(quota.snapshot().state.session_turns, 9_007_199_254_740_990);

        let over = quota_path(&tmp).with_extension("over.json");
        let text = r#"{
  "status": "allowed",
  "session_turns": 9007199254740992,
  "session_started_at": RECENT
}"#
        .replace("RECENT", &format!("{}", now_secs() - 3600.0));
        std::fs::write(&over, text).expect("write");
        let quota = Quota::open(over).expect("open must succeed");
        assert_eq!(quota.snapshot().state.session_turns, 0);
    }

    #[test]
    fn null_fields_clear_the_record_fields() {
        // The Python proxy overwrites a field whenever the event carries
        // the key, also with null: `{"resetsAt": null}` clears the reset
        // time, so no retry-after can be computed afterwards.
        let tmp = tempfile::tempdir().expect("temp dir");
        let quota = Quota::open(quota_path(&tmp)).expect("open must succeed");
        quota
            .update_rate_limit(&json!({
                "resetsAt": now_secs() + 3600.0,
                "status": "throttled"
            }))
            .expect("the update must persist");
        assert!(quota.retry_after_secs().is_some());

        quota
            .update_rate_limit(&json!({ "resetsAt": null, "rateLimitType": null }))
            .expect("the update must persist");
        assert_eq!(quota.retry_after_secs(), None);
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.resets_at, 0.0);
        assert_eq!(snapshot.state.rate_limit_type, None);
        // A key the event does not carry leaves the field alone.
        assert_eq!(snapshot.state.status, "throttled");
    }

    #[test]
    fn update_rate_limit_fields() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let quota = Quota::open(quota_path(&tmp)).expect("open must succeed");
        let resets_at = now_secs() + 3600.0;
        quota
            .update_rate_limit(&json!({
                "status": "rejected",
                "resetsAt": resets_at,
                "rateLimitType": "five_hour",
                "overageStatus": "disabled",
                "isUsingOverage": false
            }))
            .expect("the update must persist");
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.status, "rejected");
        assert_eq!(snapshot.state.resets_at, resets_at);
        assert_eq!(snapshot.state.rate_limit_type.as_deref(), Some("five_hour"));
        assert_eq!(snapshot.state.overage_status.as_deref(), Some("disabled"));
        assert!(!snapshot.state.is_using_overage);
        assert!(snapshot.state.last_event_at > 0.0);
        // A second event without a field leaves that field alone.
        quota
            .update_rate_limit(&json!({ "status": "allowed" }))
            .expect("the update must persist");
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.status, "allowed");
        assert_eq!(snapshot.state.resets_at, resets_at);
    }

    #[test]
    fn retry_after_secs_in_the_future_and_the_past() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let quota = Quota::open(quota_path(&tmp)).expect("open must succeed");
        // No reset time known: no header.
        assert_eq!(quota.retry_after_secs(), None);
        // A reset time one hour ahead: the header counts down.
        quota
            .update_rate_limit(&json!({ "resetsAt": now_secs() + 3600.0 }))
            .expect("the update must persist");
        let secs = quota.retry_after_secs().expect("reset in the future");
        assert!(secs > 3500, "secs: {secs}");
        assert!(secs <= 3600, "secs: {secs}");
        // A reset time in the past: no header.
        quota
            .update_rate_limit(&json!({ "resetsAt": now_secs() - 100.0 }))
            .expect("the update must persist");
        assert_eq!(quota.retry_after_secs(), None);
    }

    #[test]
    fn count_request_and_cost() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = quota_path(&tmp);
        let quota = Quota::open(path.clone()).expect("open must succeed");
        quota.count_request().expect("the count must persist");
        quota.count_request().expect("the count must persist");
        quota.add_cost(0.5).expect("the cost must persist");
        quota.add_cost(0.25).expect("the cost must persist");
        // A negative delta is ignored, as today.
        quota.add_cost(-1.0).expect("the call must succeed");
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.session_turns, 2);
        assert_eq!(snapshot.state.session_cost_usd, 0.75);
        // The values survive a reload from the file.
        let reloaded = Quota::open(path).expect("open must succeed");
        let snapshot = reloaded.snapshot();
        assert_eq!(snapshot.state.session_turns, 2);
        assert_eq!(snapshot.state.session_cost_usd, 0.75);
    }

    #[test]
    fn count_request_resets_the_window_first() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = quota_path(&tmp);
        let now = now_secs();
        // The record is over the window: the count starts a fresh window.
        write_quota_file(
            &path,
            &QuotaState {
                session_started_at: now - 20_000.0,
                session_cost_usd: 9.0,
                session_turns: 10,
                ..QuotaState::default()
            },
        );
        let quota = Quota::open(path).expect("open must succeed");
        quota.count_request().expect("the count must persist");
        let snapshot = quota.snapshot();
        assert_eq!(snapshot.state.session_turns, 1);
        assert_eq!(snapshot.state.session_cost_usd, 0.0);
    }
}
