//! Test discovery and execution for OpenBuild.
//!
//! A parallel, process-isolated test runner in the `cargo-nextest` model:
//! every test harness binary runs in its own process, bounded by a worker
//! pool, and results are parsed from the libtest harness output.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Outcome of running one test harness binary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Outcome {
    /// Name of the test binary (its file stem).
    pub name: String,
    /// Whether the harness exited successfully.
    pub success: bool,
    /// Whether this outcome was replayed from the result cache instead
    /// of executing the binary.
    #[serde(default)]
    pub cached: bool,
    /// Number of passing tests.
    pub passed: u32,
    /// Number of failing tests.
    pub failed: u32,
    /// Number of ignored tests.
    pub ignored: u32,
    /// Captured standard output of the harness.
    pub stdout: String,
    /// Captured standard error of the harness.
    pub stderr: String,
}

/// Aggregated result of a test run.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TestSummary {
    /// Number of passing tests.
    pub passed: u32,
    /// Number of failing tests.
    pub failed: u32,
    /// Number of ignored tests.
    pub ignored: u32,
    /// Number of test binaries that were run.
    pub binaries: usize,
    /// Number of test binaries that exited successfully.
    pub succeeded: usize,
}

impl TestSummary {
    /// Whether every test binary exited successfully with no failing tests.
    #[must_use]
    pub fn success(&self) -> bool {
        self.failed == 0 && self.succeeded == self.binaries
    }
}

/// Runs every test harness binary in parallel, at most `jobs` at a time.
///
/// Each binary is invoked as `<binary> [FILTER] [ARGS...]`, matching Cargo's
/// convention: the optional filter is a libtest name-substring filter and the
/// remaining arguments are forwarded to the harness.
#[must_use]
pub fn run(
    binaries: &[PathBuf],
    jobs: usize,
    filter: Option<&str>,
    args: &[String],
) -> Vec<Outcome> {
    if binaries.is_empty() {
        return Vec::new();
    }

    let jobs = jobs.clamp(1, binaries.len());
    let next = Arc::new(AtomicUsize::new(0));
    let slots: Arc<Mutex<Vec<Option<Outcome>>>> = Arc::new(Mutex::new(vec![None; binaries.len()]));

    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(binary) = binaries.get(index) else {
                        break;
                    };
                    let outcome = run_binary(binary, filter, args);
                    if let Ok(mut guard) = slots.lock() {
                        guard[index] = Some(outcome);
                    }
                }
            });
        }
    });

    slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .zip(binaries)
        .map(|(slot, binary)| {
            slot.clone().unwrap_or_else(|| Outcome {
                name: binary_name(binary),
                success: false,
                cached: false,
                passed: 0,
                failed: 0,
                ignored: 0,
                stdout: String::new(),
                stderr: "worker panicked before recording an outcome".to_owned(),
            })
        })
        .collect()
}

/// Disk-backed cache of successful test-binary outcomes, keyed by the
/// caller-supplied content key (binary digest + filter + forwarded args).
/// Only successes are stored: failures always re-run so a flaky failure
/// surfaces immediately instead of replaying.
#[derive(Debug, Default)]
pub struct ResultCache {
    path: Option<PathBuf>,
    entries: std::collections::BTreeMap<String, Outcome>,
    dirty: bool,
}

impl ResultCache {
    /// Loads the cache stored at `path` (empty when missing or corrupt).
    #[must_use]
    pub fn load(path: &Path) -> Self {
        let entries = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path: Some(path.to_path_buf()),
            entries,
            dirty: false,
        }
    }

    /// An inert cache that never reads or writes and hits nothing.
    #[must_use]
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Returns the cached outcome for `key`, flagged as replayed.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<Outcome> {
        self.entries.get(key).map(|outcome| {
            let mut outcome = outcome.clone();
            outcome.cached = true;
            outcome
        })
    }

    /// Records `outcome` under `key` when it succeeded.
    pub fn put(&mut self, key: &str, outcome: &Outcome) {
        if outcome.success {
            self.entries.insert(key.to_owned(), outcome.clone());
            self.dirty = true;
        }
    }

    /// Writes the cache back when it changed (atomic via a temp sibling).
    pub fn save(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let Some(path) = &self.path else {
            return;
        };
        let Ok(encoded) = serde_json::to_vec(&self.entries) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let temp = path.with_extension(format!("json.tmp{}", std::process::id()));
        if std::fs::write(&temp, encoded).is_ok() {
            let _ = std::fs::rename(&temp, path);
        }
    }
}

/// Aggregates outcomes into a single summary.
#[must_use]
pub fn summarize(outcomes: &[Outcome]) -> TestSummary {
    let mut summary = TestSummary {
        binaries: outcomes.len(),
        ..TestSummary::default()
    };
    for outcome in outcomes {
        summary.passed += outcome.passed;
        summary.failed += outcome.failed;
        summary.ignored += outcome.ignored;
        summary.succeeded += usize::from(outcome.success);
    }
    summary
}

/// Runs one test harness binary and parses its libtest result line.
fn run_binary(binary: &Path, filter: Option<&str>, args: &[String]) -> Outcome {
    let name = binary_name(binary);
    let mut command = Command::new(binary);
    if let Some(filter) = filter {
        command.arg(filter);
    }
    command.args(args);

    match command.output() {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let (passed, failed, ignored) = parse_result(&stdout);
            Outcome {
                name,
                success: output.status.success(),
                cached: false,
                passed,
                failed,
                ignored,
                stdout,
                stderr,
            }
        }
        Err(error) => Outcome {
            name,
            success: false,
            cached: false,
            passed: 0,
            failed: 0,
            ignored: 0,
            stdout: String::new(),
            stderr: format!("failed to run `{}`: {error}", binary.display()),
        },
    }
}

/// File stem of a test binary, used as its display name.
fn binary_name(binary: &Path) -> String {
    binary.file_stem().map_or_else(
        || binary.display().to_string(),
        |stem| stem.to_string_lossy().into_owned(),
    )
}

/// Parses the last `test result: ...` line of harness output.
///
/// The line looks like `test result: ok. 42 passed; 0 failed; 3 ignored; ...`.
/// When the harness never printed one (crash before the harness started),
/// every count is zero.
fn parse_result(stdout: &str) -> (u32, u32, u32) {
    for line in stdout.lines().rev() {
        let Some(rest) = line.strip_prefix("test result:") else {
            continue;
        };
        // Skip the status token (`ok.` or `FAILED.`) before the counts.
        let rest = rest.split_once('.').map_or(rest, |(_, after)| after);
        let mut passed = 0;
        let mut failed = 0;
        let mut ignored = 0;
        for part in rest.split(';') {
            let part = part.trim();
            if let Some((count, label)) = split_count(part) {
                match label {
                    "passed" => passed = count,
                    "failed" => failed = count,
                    "ignored" => ignored = count,
                    _ => {}
                }
            }
        }
        return (passed, failed, ignored);
    }
    (0, 0, 0)
}

/// Splits `"<count> <label>"` into its parts.
fn split_count(part: &str) -> Option<(u32, &str)> {
    let (count, label) = part.split_once(' ')?;
    let count = count.trim().parse().ok()?;
    Some((count, label.trim()))
}

#[cfg(test)]
mod tests {
    use super::{Outcome, TestSummary, parse_result, split_count, summarize};

    #[test]
    fn starts_empty() {
        let summary = TestSummary::default();

        assert_eq!(summary.passed, 0);
        assert_eq!(summary.failed, 0);
    }

    #[test]
    fn parses_libtest_result_lines() {
        let stdout = "\
running 3 tests
test alpha ... ok
test beta ... FAILED
test gamma ... ignored

test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
        assert_eq!(parse_result(stdout), (1, 1, 1));
    }

    #[test]
    fn parses_result_without_trailing_counts() {
        let stdout = "test result: ok. 5 passed; 0 failed;\n";
        assert_eq!(parse_result(stdout), (5, 0, 0));
    }

    #[test]
    fn missing_result_line_yields_zeroes() {
        assert_eq!(parse_result("running 1 test\n"), (0, 0, 0));
    }

    #[test]
    fn splits_counts_and_labels() {
        assert_eq!(split_count("42 passed"), Some((42, "passed")));
        assert_eq!(split_count("passed"), None);
        assert_eq!(split_count("x passed"), None);
    }

    #[test]
    fn summarizes_outcomes() {
        let outcomes = vec![
            Outcome {
                name: "a".to_owned(),
                success: true,
                cached: false,
                passed: 2,
                failed: 0,
                ignored: 1,
                stdout: String::new(),
                stderr: String::new(),
            },
            Outcome {
                name: "b".to_owned(),
                success: false,
                cached: false,
                passed: 0,
                failed: 3,
                ignored: 0,
                stdout: String::new(),
                stderr: String::new(),
            },
        ];
        let summary = summarize(&outcomes);

        assert_eq!(summary.passed, 2);
        assert_eq!(summary.failed, 3);
        assert_eq!(summary.ignored, 1);
        assert_eq!(summary.binaries, 2);
        assert_eq!(summary.succeeded, 1);
        assert!(!summary.success());
    }

    #[test]
    fn success_requires_every_binary_to_pass() {
        let outcomes = vec![Outcome {
            name: "crash".to_owned(),
            success: false,
            cached: false,
            passed: 0,
            failed: 0,
            ignored: 0,
            stdout: String::new(),
            stderr: "segfault".to_owned(),
        }];
        let summary = summarize(&outcomes);

        assert_eq!(summary.failed, 0);
        assert!(!summary.success(), "a crashed binary is not a pass");
    }

    #[test]
    fn result_cache_roundtrips_only_successes() {
        use super::ResultCache;

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("test-results.json");
        let passing = Outcome {
            name: "a".to_owned(),
            success: true,
            cached: false,
            passed: 2,
            failed: 0,
            ignored: 0,
            stdout: "ok".to_owned(),
            stderr: String::new(),
        };
        let failing = Outcome {
            success: false,
            ..passing.clone()
        };

        let mut cache = ResultCache::load(&path);
        cache.put("k-pass", &passing);
        cache.put("k-fail", &failing);
        cache.save();

        let reloaded = ResultCache::load(&path);
        let hit = reloaded.get("k-pass").expect("cached success");
        assert!(hit.cached);
        assert_eq!(hit.passed, 2);
        assert!(reloaded.get("k-fail").is_none(), "failures never replay");
    }
}
