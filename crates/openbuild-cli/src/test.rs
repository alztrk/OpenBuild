//! The `test` subcommand.

use std::path::PathBuf;
use std::time::Instant;

use openbuild_test::{ResultCache, run as run_tests, summarize};

use crate::build::{self, BuildOptions};

/// Usage text of the `test` subcommand.
pub const USAGE: &str = "\
Usage: openbuild test [OPTIONS] [FILTER] [-- ARGS...]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple or custom *.json spec path (host only)
  --release               Test with the release profile
  --target-dir <PATH>     Artifact directory (default: $OPENBUILD_TARGET_DIR or <workspace>/target)
  -j, --jobs <N>          Number of test binaries run in parallel (default: available CPUs)
  --single-core           Single-core preset (-j 1, one codegen unit, no LTO)
  --codegen-backend <B>   Codegen backend: llvm (default) or cranelift
  --no-run                Compile the tests without running them
  --no-cache              Always execute test binaries (skip the result cache)
  --doc                   Run documentation tests with `rustdoc --test`
  -h, --help              Print this help

FILTER is forwarded to every test harness as its name filter.
Everything after `--` is forwarded to every test harness.";

/// Options accepted by `openbuild test`.
#[derive(Debug, Clone, Default)]
pub struct TestOptions {
    /// Build options shared with `openbuild build`.
    pub build: BuildOptions,
    /// Compile the test harnesses without running them.
    pub no_run: bool,
    /// Skip the successful-result cache and always execute.
    pub no_cache: bool,
    /// Run documentation tests (`rustdoc --test`) instead of unit tests.
    pub doc: bool,
    /// Name filter forwarded to every harness.
    pub filter: Option<String>,
    /// Arguments forwarded to every harness.
    pub test_args: Vec<String>,
}

/// Runs the `test` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    if options.doc {
        return run_doc_tests(&options);
    }
    let (plan, toolchain) = build::prepare_tests(&options.build)?;
    let started = Instant::now();
    let report = plan
        .build_with_jobs(&toolchain, build::jobs_for(&options.build))
        .map_err(|error| error.to_string())?;

    println!(
        "test: {} units ({} compiled, {} cached) in {:.2?}",
        report.total(),
        report.compiled,
        report.cached,
        started.elapsed()
    );

    if options.no_run {
        return Ok(());
    }

    let binaries = plan.test_executables();

    if binaries.is_empty() {
        println!("test: no test targets");
        return Ok(());
    }

    let jobs = build::jobs_for(&options.build);
    let outcomes = run_with_cache(&options, &binaries, jobs);
    let summary = summarize(&outcomes);

    for outcome in &outcomes {
        let status = if outcome.success { "ok" } else { "FAILED" };
        let cached = if outcome.cached { " [cached]" } else { "" };
        println!(
            "test {}: {status} ({} passed; {} failed; {} ignored){cached}",
            outcome.name, outcome.passed, outcome.failed, outcome.ignored
        );
        if !outcome.success {
            if !outcome.stdout.is_empty() {
                print!("{}", outcome.stdout);
            }
            if !outcome.stderr.is_empty() {
                eprint!("{}", outcome.stderr);
            }
        }
    }

    println!(
        "test result: {}. {} passed; {} failed; {} ignored; {} binaries in {:.2?}",
        if summary.success() { "ok" } else { "FAILED" },
        summary.passed,
        summary.failed,
        summary.ignored,
        summary.binaries,
        started.elapsed()
    );

    if summary.success() {
        Ok(())
    } else {
        Err("some tests failed".to_owned())
    }
}

/// Runs the binaries, replaying cached successes whose content key
/// (binary BLAKE3 + filter + forwarded args) matches unchanged inputs.
/// The cache lives beside the fingerprints of the profile that produced
/// the binaries (`<target>/<profile>/.fingerprint/test-results.json`).
fn run_with_cache(
    options: &TestOptions,
    binaries: &[PathBuf],
    jobs: usize,
) -> Vec<openbuild_test::Outcome> {
    let mut cache = if options.no_cache {
        ResultCache::disabled()
    } else if let Some(first) = binaries.first()
        && let Some(profile_dir) = first.parent().and_then(|deps| deps.parent())
    {
        ResultCache::load(&profile_dir.join(".fingerprint").join("test-results.json"))
    } else {
        ResultCache::disabled()
    };

    let keys: Vec<Option<String>> = binaries
        .iter()
        .map(|binary| result_key(binary, options))
        .collect();
    let mut slots: Vec<Option<openbuild_test::Outcome>> = vec![None; binaries.len()];
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut missing_idx: Vec<usize> = Vec::new();
    for (index, (binary, key)) in binaries.iter().zip(&keys).enumerate() {
        if let Some(outcome) = key.as_ref().and_then(|key| cache.get(key)) {
            slots[index] = Some(outcome);
        } else {
            missing.push(binary.clone());
            missing_idx.push(index);
        }
    }

    let fresh = run_tests(
        &missing,
        jobs,
        options.filter.as_deref(),
        &options.test_args,
    );
    for (index, outcome) in missing_idx.iter().zip(&fresh) {
        if let Some(key) = &keys[*index] {
            cache.put(key, outcome);
        }
        slots[*index] = Some(outcome.clone());
    }
    cache.save();

    slots.into_iter().flatten().collect()
}

/// Content key of a test run: binary digest plus the exact invocation.
fn result_key(binary: &std::path::Path, options: &TestOptions) -> Option<String> {
    let digest = openbuild_cas::hash_file(binary).ok()?;
    Some(format!(
        "{digest}|filter={}|args={:?}",
        options.filter.as_deref().unwrap_or(""),
        options.test_args
    ))
}

/// Runs documentation tests for every workspace member library target.
fn run_doc_tests(options: &TestOptions) -> Result<(), String> {
    let (plan, toolchain) = build::prepare(&options.build)?;
    let started = Instant::now();
    let report = plan
        .build_with_jobs(&toolchain, build::jobs_for(&options.build))
        .map_err(|error| error.to_string())?;
    println!(
        "test: {} units ({} compiled, {} cached) in {:.2?}",
        report.total(),
        report.compiled,
        report.cached,
        started.elapsed()
    );

    let outcomes = plan
        .run_doctests(&toolchain, options.filter.as_deref(), &options.test_args)
        .map_err(|error| error.to_string())?;

    if outcomes.is_empty() {
        println!("test: no documentation tests");
        return Ok(());
    }

    let mut failed = 0usize;
    for outcome in &outcomes {
        print!("{}", outcome.stdout);
        eprint!("{}", outcome.stderr);
        if !outcome.success {
            failed += 1;
        }
    }

    if failed == 0 {
        Ok(())
    } else {
        Err(format!("{failed} doctest target(s) failed"))
    }
}

fn parse_args(args: &[String]) -> Result<TestOptions, String> {
    let mut options = TestOptions::default();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--" => {
                options.test_args.extend(iter.cloned());
                break;
            }
            "--manifest-path" => {
                options.build.manifest_path = PathBuf::from(next_value(&mut iter, arg)?);
            }
            "--target" => options.build.target = Some(next_value(&mut iter, arg)?.to_owned()),
            "--release" => options.build.release = true,
            "--target-dir" => {
                options.build.target_dir = Some(PathBuf::from(next_value(&mut iter, arg)?));
            }
            "--single-core" => options.build.single_core = true,
            "--codegen-backend" => {
                options.build.codegen_backend = Some(next_value(&mut iter, arg)?.to_owned());
            }
            other if other.starts_with("--codegen-backend=") => {
                options.build.codegen_backend =
                    Some(other["--codegen-backend=".len()..].to_owned());
            }
            "--no-run" => options.no_run = true,
            "--no-cache" => options.no_cache = true,
            "--doc" => options.doc = true,
            "-j" | "--jobs" => {
                let raw = next_value(&mut iter, arg)?;
                let parsed: usize = raw
                    .parse()
                    .map_err(|_| format!("invalid value `{raw}` for `{arg}`"))?;
                if parsed == 0 {
                    return Err(format!("`{arg}` must be at least 1"));
                }
                options.build.jobs = Some(parsed);
            }
            other if other.starts_with('-') => {
                return Err(format!("unrecognized argument `{other}`"));
            }
            filter => {
                if options.filter.is_some() {
                    return Err("only one test filter is supported".to_owned());
                }
                options.filter = Some(filter.to_owned());
            }
        }
    }

    Ok(options)
}

fn next_value<'a>(
    iter: &mut impl Iterator<Item = &'a String>,
    flag: &str,
) -> Result<&'a str, String> {
    iter.next()
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

#[cfg(test)]
mod tests {
    use super::parse_args;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_filter_and_forwarded_arguments() {
        let options =
            parse_args(&args(&["--no-run", "my_test", "--", "--nocapture"])).expect("valid args");

        assert!(options.no_run);
        assert_eq!(options.filter.as_deref(), Some("my_test"));
        assert_eq!(options.test_args, ["--nocapture"]);
    }

    #[test]
    fn rejects_unknown_flags_and_extra_filters() {
        assert!(parse_args(&args(&["--nope"])).is_err());
        assert!(parse_args(&args(&["one", "two"])).is_err());
    }
}
