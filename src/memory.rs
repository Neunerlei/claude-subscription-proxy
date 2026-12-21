//! The reader of the cgroup memory files and the admission rule of a new
//! live session (04-05-capacity.md).
//!
//! The container holds a memory limit. At the limit the kernel stops the
//! largest process, and that can be the proxy itself, so the proxy reads
//! the memory counters of its own cgroup before each new live session and
//! declines a session before the limit. The two lines are the soft line
//! (75% of the limit) and the hard line (85%): below the soft line a new
//! session fits; between the lines idle sessions are evicted first; above
//! the hard line the request runs in flat mode in any case.
//!
//! The reader takes the cgroup root as a parameter: production passes
//! `/sys/fs/cgroup`, the tests pass a temporary directory with the same
//! three files. The admission rule is a pure function of one reading, so
//! the eviction run of `SessionRegistry::start` (a later batch) and the
//! tests feed the same numbers through the same decision.
//!
//! Rust concept: a function with a path parameter (for the tests). The
//! three numbers of one reading live in a struct; "no limit" is an
//! `Option<u64>` (`memory.max` holds the text `max` then); the decision is
//! an enum, so a caller cannot invent a fourth verdict.

use std::io;
use std::path::Path;

/// The soft line of the anonymous memory: 75% of the container limit. From
/// this line on, admission evicts `Idle` sessions before it starts a new
/// one.
pub const SOFT_LINE: f64 = 0.75;

/// The hard line of the anonymous memory: 85% of the container limit. From
/// this line on, the proxy is the process that must survive: admission
/// evicts `Idle` sessions and then sessions that expect results, and the
/// request runs in flat mode in any case.
pub const HARD_LINE: f64 = 0.85;

/// The three numbers of one reading of the cgroup memory files.
///
/// Rust concept: a struct. One reading of one cgroup is one value; the
/// admission rule and the log line read it, nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryStats {
    /// The `anon` line of `memory.stat`: the memory of the processes of the
    /// container, in bytes. This is the number the lines compare against —
    /// `memory.current` includes the page cache, and file reads push that
    /// value up, so a line on it would fire early.
    pub anon_bytes: u64,
    /// The value of `memory.current`, in bytes. The log line carries it;
    /// no rule reads it.
    pub current_bytes: u64,
    /// The value of `memory.max`, in bytes. `None` when the file holds the
    /// text `max`: the container has no limit, and the lines are off.
    pub max_bytes: Option<u64>,
}

/// Read the memory counters of one cgroup: `memory.stat` (the value of the
/// line `anon`), `memory.current`, and `memory.max` (a number, or the text
/// `max` for "no limit").
///
/// * `root` - the cgroup root. Production passes `/sys/fs/cgroup`; the
///   tests pass a temporary directory that holds the three files.
///
/// Returns the three numbers. A file that does not exist is an error of the
/// kind `NotFound` — the caller decides what a missing cgroup means (the
/// boot check turns it into the reason of the warning line).
pub fn read_memory(root: &Path) -> io::Result<MemoryStats> {
    let anon_bytes = anon_of(&root.join("memory.stat"))?;
    let current_bytes = read_number_file(&root.join("memory.current"))?;
    // `max` is not a number: it is the spelling of "no limit" in cgroup v2.
    let max_bytes = match std::fs::read_to_string(root.join("memory.max")) {
        Ok(text) if text.trim() == "max" => None,
        Ok(text) => Some(parse_bytes(&text, "memory.max")?),
        Err(error) => return Err(error),
    };
    Ok(MemoryStats {
        anon_bytes,
        current_bytes,
        max_bytes,
    })
}

/// The value of the `anon` line of one `memory.stat` file. The file holds
/// one counter per line, `name value`; other lines before and after `anon`
/// are the normal shape of the file and are skipped.
///
/// * `path` - the path of the `memory.stat` file.
///
/// A missing `anon` line is an error of the kind `InvalidData`: the file
/// exists but does not say what the container's processes hold, and
/// guessing zero would hide a real problem.
fn anon_of(path: &Path) -> io::Result<u64> {
    let text = std::fs::read_to_string(path)?;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("anon") {
            let value = parts.next().unwrap_or_default();
            return value
                .parse::<u64>()
                .map_err(|_| invalid(path, &format!("the anon value is not a number: {value}")));
        }
    }
    Err(invalid(path, "the file holds no anon line"))
}

/// The bytes of one number file (`memory.current`, or a numeric
/// `memory.max`).
///
/// * `path` - the file to read.
fn read_number_file(path: &Path) -> io::Result<u64> {
    let text = std::fs::read_to_string(path)?;
    parse_bytes(&text, &path.display().to_string())
}

/// Parse a byte count as the cgroup files write it: one number, with
/// optional surrounding whitespace.
///
/// * `text` - the file content.
/// * `name` - the name of the file, for the error.
fn parse_bytes(text: &str, name: &str) -> io::Result<u64> {
    text.trim()
        .parse::<u64>()
        .map_err(|_| invalid(Path::new(name), &format!("not a number: {text:?}")))
}

/// One error of the kind `InvalidData` that names the file and the problem.
///
/// * `path` - the file the problem sits in.
/// * `problem` - what is wrong with it.
fn invalid(path: &Path, problem: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {problem}", path.display()),
    )
}

/// The decision for one reading of the memory counters
/// (04-05-capacity.md, "Admission rule for a new live session").
///
/// Rust concept: an enum. The three verdicts are the whole decision; the
/// caller (the admission run of a later batch) maps each one to its action
/// without a fourth case hiding in a number.
#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    /// Below the soft line, or no limit: a new live session fits.
    Admit,
    /// `anon + reserve` is above the soft line: evict `Idle` sessions, least
    /// recently used first, then read again.
    SoftLine,
    /// `anon` is above the hard line: evict `Idle` sessions, then sessions
    /// that expect results; the request runs in flat mode in any case.
    HardLine,
}

/// The admission decision for one reading. The comparisons are strict:
/// exactly at a line is below it.
///
/// * `stats` - one reading of the cgroup counters (`read_memory`).
/// * `reserve_bytes` - `PROXY_SESSION_MEMORY_RESERVE_MIB` in bytes: the
///   memory one new live session needs free.
///
/// Returns the verdict for the reading. Without a limit the verdict is
/// always `Admit` — the caps alone limit the sessions then.
pub fn admit(stats: &MemoryStats, reserve_bytes: u64) -> Admission {
    // `None` is "no limit": the memory line is off, the caps decide.
    let Some(max) = stats.max_bytes else {
        return Admission::Admit;
    };
    let max = max as f64;
    // The hard line first: above it, the eviction order changes and the
    // request runs flat in any case — the soft-line verdict would say
    // less than the reading says.
    if stats.anon_bytes as f64 > HARD_LINE * max {
        return Admission::HardLine;
    }
    if (stats.anon_bytes + reserve_bytes) as f64 > SOFT_LINE * max {
        return Admission::SoftLine;
    }
    Admission::Admit
}

/// The boot check of 04-09: one read; an error is the reason of the warning
/// line `memory line off: <reason>`. The proxy calls this once at start; a
/// cgroup without the files (a container without a limit, a host without
/// cgroup v2) turns the memory line off for the whole run.
///
/// * `root` - the cgroup root (`/sys/fs/cgroup` in the container).
///
/// Returns `Ok(())` when the counters are readable, and the reason text
/// otherwise. The text names the path, so the warning line says which
/// cgroup was missing.
pub fn boot_check(root: &Path) -> Result<(), String> {
    match read_memory(root) {
        Ok(_) => Ok(()),
        Err(error) => Err(format!("{}: {error}", root.join("memory.max").display())),
    }
}

/// The log line `memory anon=<MiB> current=<MiB> max=<MiB> sessions=<n> action=<evict|flat|reject>`
/// at the level of its action (04-09, "Levels": `evict` is INFO, `flat` and
/// `reject` are WARN). The proxy writes the line when a request reaches a
/// line; below the soft line it writes none.
///
/// * `stats` - the last reading of the request.
/// * `sessions` - the number of live sessions.
/// * `action` - `evict`, `flat` or `reject`; every other text warns, like
///   the two actions that mean "the request did not get a session".
pub fn log_memory_line(stats: &MemoryStats, sessions: usize, action: &str) {
    // The line writes whole MiB: the counters are pages, and the fraction
    // of one MiB says nothing an operator acts on.
    let mib = |bytes: u64| bytes / (1024 * 1024);
    let max = match stats.max_bytes {
        Some(max) => mib(max).to_string(),
        None => "max".to_string(),
    };
    let line = format!(
        "memory anon={} current={} max={max} sessions={sessions} action={action}",
        mib(stats.anon_bytes),
        mib(stats.current_bytes),
    );
    if action == "evict" {
        tracing::info!("{line}");
    } else {
        tracing::warn!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Write the three cgroup files into one directory.
    ///
    /// * `dir` - the directory that stands for the cgroup root.
    /// * `stat` - the content of `memory.stat`.
    /// * `current` - the content of `memory.current`.
    /// * `max` - the content of `memory.max`.
    fn write_cgroup(dir: &Path, stat: &str, current: &str, max: &str) {
        std::fs::write(dir.join("memory.stat"), stat).expect("memory.stat must write");
        std::fs::write(dir.join("memory.current"), current).expect("memory.current must write");
        std::fs::write(dir.join("memory.max"), max).expect("memory.max must write");
    }

    /// A reading of 1000 MiB limit, `anon` and `current` in MiB, for the
    /// rule tests.
    fn stats(max_mib: Option<u64>, anon_mib: u64) -> MemoryStats {
        let mib = 1024 * 1024;
        MemoryStats {
            anon_bytes: anon_mib * mib,
            current_bytes: anon_mib * mib,
            max_bytes: max_mib.map(|mib_value| mib_value * mib),
        }
    }

    // ---- 2.5.1: the reader ----

    #[test]
    fn read_memory_takes_anon_from_the_stat_lines() {
        let dir = tempfile::tempdir().expect("the temporary directory");
        // Other lines before and after `anon`: the normal shape of the file.
        write_cgroup(
            dir.path(),
            "anon 123456789\ncache 2222\nsock 333\nfile 4444\n",
            "987654321\n",
            "1073741824\n",
        );
        let stats = read_memory(dir.path()).expect("the reading must work");
        assert_eq!(stats.anon_bytes, 123456789);
        assert_eq!(stats.current_bytes, 987654321);
        assert_eq!(stats.max_bytes, Some(1073741824));
    }

    #[test]
    fn read_memory_without_a_limit_gives_none() {
        let dir = tempfile::tempdir().expect("the temporary directory");
        // `max` is the spelling of "no limit" in cgroup v2.
        write_cgroup(dir.path(), "anon 500\n", "600\n", "max\n");
        let stats = read_memory(dir.path()).expect("the reading must work");
        assert_eq!(stats.max_bytes, None, "the text max means: no limit");
        assert_eq!(stats.anon_bytes, 500);
    }

    #[test]
    fn read_memory_reports_missing_files_as_not_found() {
        let dir = tempfile::tempdir().expect("the temporary directory");
        write_cgroup(dir.path(), "anon 500\n", "600\n", "1000\n");
        std::fs::remove_file(dir.path().join("memory.current")).expect("the file is removed");
        let error = read_memory(dir.path()).expect_err("the missing file must be an error");
        assert_eq!(
            error.kind(),
            io::ErrorKind::NotFound,
            "a missing file is NotFound: {error}"
        );
    }

    #[test]
    fn read_memory_rejects_a_stat_without_an_anon_line() {
        let dir = tempfile::tempdir().expect("the temporary directory");
        write_cgroup(dir.path(), "cache 100\n", "600\n", "1000\n");
        let error = read_memory(dir.path()).expect_err("the missing anon line must be an error");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "error: {error}");
        assert!(
            error.to_string().contains("anon"),
            "the error names the problem: {error}"
        );
    }

    // ---- 2.5.2: the admission rule ----

    #[test]
    fn admit_below_both_lines() {
        // 400 MiB anon and a 512 MiB reserve against 1000 MiB: 912 is below
        // the soft line of 750? No — 912 is above. The reading below keeps
        // the sum below: 200 + 512 = 712 < 750.
        let stats = stats(Some(1000), 200);
        assert_eq!(admit(&stats, 512 * 1024 * 1024), Admission::Admit);
    }

    #[test]
    fn admit_exactly_at_the_soft_line() {
        // anon + reserve == 0.75 x max exactly: strictly greater is the
        // rule, so the session fits.
        let mib = 1024 * 1024;
        let stats = MemoryStats {
            anon_bytes: 500 * mib,
            current_bytes: 500 * mib,
            max_bytes: Some(1000 * mib),
        };
        // 500 + 250 = 750 == the soft line.
        assert_eq!(admit(&stats, 250 * mib), Admission::Admit);
    }

    #[test]
    fn admit_above_the_soft_line_is_soft_line() {
        // 400 + 512 = 912 > 750: evict the idle sessions, read again.
        let stats = stats(Some(1000), 400);
        assert_eq!(admit(&stats, 512 * 1024 * 1024), Admission::SoftLine);
    }

    #[test]
    fn admit_above_the_hard_line_is_hard_line() {
        // 900 > 850: the proxy must survive; the request runs flat.
        let stats = stats(Some(1000), 900);
        assert_eq!(admit(&stats, 0), Admission::HardLine);
    }

    #[test]
    fn admit_without_a_limit_is_always_admit() {
        // `max` in memory.max: the caps alone limit the sessions.
        let stats = stats(None, 100_000);
        assert_eq!(admit(&stats, 512 * 1024 * 1024), Admission::Admit);
    }

    // ---- 2.5.2: the boot check ----

    #[test]
    fn boot_check_names_the_path_of_a_missing_root() {
        let dir = tempfile::tempdir().expect("the temporary directory");
        let missing = dir.path().join("no-such-cgroup");
        let reason = boot_check(&missing).expect_err("the missing root must be a reason");
        assert!(
            reason.contains("no-such-cgroup"),
            "the reason names the path: {reason}"
        );
    }

    #[test]
    fn boot_check_passes_with_a_complete_root() {
        let dir = tempfile::tempdir().expect("the temporary directory");
        write_cgroup(dir.path(), "anon 500\n", "600\n", "max\n");
        assert_eq!(boot_check(dir.path()), Ok(()));
    }

    // ---- 2.5.2: the log line ----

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

    /// Capture the log lines of the test's thread. The guard resets the
    /// subscriber on drop.
    fn capture_logs() -> (tracing::subscriber::DefaultGuard, Arc<Mutex<Vec<u8>>>) {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CapturedLog(Arc::clone(&buffer)))
            .with_ansi(false)
            .with_target(false)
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

    #[test]
    fn the_memory_line_carries_the_values_and_the_action_level() {
        let (_guard, buffer) = capture_logs();
        let stats = stats(Some(1000), 100);
        log_memory_line(&stats, 6, "evict");
        let text = captured_text(&buffer);
        assert!(
            text.contains("memory anon=100 current=100 max=1000 sessions=6 action=evict"),
            "the evict line: {text}"
        );
        assert!(
            text.contains("INFO memory"),
            "the action evict logs at INFO: {text}"
        );
    }

    #[test]
    fn the_memory_line_warns_for_flat_and_reject() {
        let (_guard, buffer) = capture_logs();
        let stats = stats(Some(1000), 800);
        log_memory_line(&stats, 2, "flat");
        log_memory_line(&stats, 2, "reject");
        let text = captured_text(&buffer);
        assert!(
            text.contains("memory anon=800 current=800 max=1000 sessions=2 action=flat"),
            "the flat line: {text}"
        );
        assert!(
            text.contains("memory anon=800 current=800 max=1000 sessions=2 action=reject"),
            "the reject line: {text}"
        );
        assert_eq!(
            text.matches("WARN memory").count(),
            2,
            "flat and reject log at WARN: {text}"
        );
    }

    #[test]
    fn the_memory_line_prints_max_without_a_limit() {
        let (_guard, buffer) = capture_logs();
        let stats = stats(None, 700);
        log_memory_line(&stats, 0, "reject");
        let text = captured_text(&buffer);
        assert!(
            text.contains("max=max sessions=0 action=reject"),
            "no limit prints the word max: {text}"
        );
    }
}
