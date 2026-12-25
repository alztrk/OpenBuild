//! The `test` subcommand.

use std::path::PathBuf;
use std::time::Instant;

use openbuild_test::{run as run_tests, summarize};

use crate::build::{self, BuildOptions};

/// Usage text of the `test` subcommand.
pub const USAGE: &str = "\
Usage: openbuild test [OPTIONS] [FILTER] [-- ARGS...]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple (only the host is supported so far)
  --release               Test with the release profile
  --target-dir <PATH>     Artifact directory (default: $OPENBUILD_TARGET_DIR or <workspace>/target)
  -j, --jobs <N>          Number of test binaries run in parallel (default: available CPUs)
  --no-run                Compile the tests without running them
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
    let report = match options.build.jobs {
        Some(jobs) => plan.build_with_jobs(&toolchain, jobs),
        None => plan.build(&toolchain),
    }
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

    let jobs = options.build.jobs.unwrap_or_else(default_jobs);
    let outcomes = run_tests(
        &binaries,
        jobs,
        options.filter.as_deref(),
        &options.test_args,
    );
    let summary = summarize(&outcomes);

    for outcome in &outcomes {
        let status = if outcome.success { "ok" } else { "FAILED" };
        println!(
            "test {}: {status} ({} passed; {} failed; {} ignored)",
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

/// Runs documentation tests for every workspace member library target.
fn run_doc_tests(options: &TestOptions) -> Result<(), String> {
    let (plan, toolchain) = build::prepare(&options.build)?;
    let started = Instant::now();
    let report = match options.build.jobs {
        Some(jobs) => plan.build_with_jobs(&toolchain, jobs),
        None => plan.build(&toolchain),
    }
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

fn default_jobs() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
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
            "--no-run" => options.no_run = true,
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
