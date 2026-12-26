//! The `build` subcommand.

use std::path::{Path, PathBuf};
use std::time::Instant;

use openbuild_engine::{BuildPlan, MessageFormat, Profile};
use openbuild_manifest::Workspace;
use openbuild_resolve::{Platform, Resolution, resolve};
use openbuild_toolchain::Toolchain;

/// Usage text of the `build` subcommand.
pub const USAGE: &str = "\
Usage: openbuild build [OPTIONS]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple or custom *.json spec path (host only)
  --release               Build with optimizations
  --target-dir <PATH>     Artifact directory (default: $OPENBUILD_TARGET_DIR or <workspace>/target)
  -j, --jobs <N>          Number of parallel jobs (default: available CPUs)
  --single-core           Single-core preset: -j 1, one codegen unit, no LTO,
                          no incremental compilation
  --codegen-backend <B>   Codegen backend: llvm (default) or cranelift
                          (nightly toolchain with the Cranelift component)
  -h, --help              Print this help";

/// Options accepted by `openbuild build`.
#[derive(Debug, Clone)]
pub struct BuildOptions {
    /// Manifest or directory to load.
    pub manifest_path: PathBuf,
    /// Build the release profile.
    pub release: bool,
    /// Target triple.
    pub target: Option<String>,
    /// Maximum number of parallel jobs.
    pub jobs: Option<usize>,
    /// Artifact directory override.
    pub target_dir: Option<PathBuf>,
    /// Diagnostic output format (`human` or `json`).
    pub message_format: Option<String>,
    /// Single-core preset: one job, one codegen unit, no LTO, no incremental.
    pub single_core: bool,
    /// Codegen backend override (`llvm` or `cranelift`).
    pub codegen_backend: Option<String>,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            manifest_path: PathBuf::from("."),
            release: false,
            target: None,
            jobs: None,
            target_dir: None,
            message_format: None,
            single_core: false,
            codegen_backend: None,
        }
    }
}

/// Usage text of the `check` subcommand.
pub const CHECK_USAGE: &str = "\
Usage: openbuild check [OPTIONS]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple or custom *.json spec path (host only)
  --release               Check with the release profile
  --target-dir <PATH>     Artifact directory (default: $OPENBUILD_TARGET_DIR or <workspace>/target)
  -j, --jobs <N>          Number of parallel jobs (default: available CPUs)
  --single-core           Single-core preset: -j 1, one codegen unit, no LTO,
                          no incremental compilation
  --codegen-backend <B>   Codegen backend: llvm (default) or cranelift
  -h, --help              Print this help";

/// Runs the `check` subcommand.
pub fn run_check(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{CHECK_USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    let (plan, toolchain) = prepare(&options)?;
    let started = Instant::now();
    let format = parse_message_format(options.message_format.as_deref())?;
    let report = plan
        .check_with_format(&toolchain, jobs_for(&options), format)
        .map_err(|error| error.to_string())?;

    let summary = format!(
        "check: {} units ({} compiled, {} cached) in {:.2?}",
        report.total(),
        report.compiled,
        report.cached,
        started.elapsed()
    );
    if format == MessageFormat::Json {
        eprintln!("{summary}");
    } else {
        println!("{summary}");
    }

    Ok(())
}

/// Runs the `build` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    let (plan, toolchain) = prepare(&options)?;
    let started = Instant::now();
    let format = parse_message_format(options.message_format.as_deref())?;
    let report = plan
        .build_with_format(&toolchain, jobs_for(&options), format)
        .map_err(|error| error.to_string())?;

    let summary = format!(
        "build: {} units ({} compiled, {} cached) in {:.2?}",
        report.total(),
        report.compiled,
        report.cached,
        started.elapsed()
    );
    if format == MessageFormat::Json {
        eprintln!("{summary}");
    } else {
        println!("{summary}");
    }

    Ok(())
}

/// Target directory for a workspace, matching Cargo's precedence:
/// the explicit override, then `OPENBUILD_TARGET_DIR`, then
/// `<workspace>/target`.
#[must_use]
pub fn target_dir(workspace: &Workspace, override_dir: Option<&Path>) -> PathBuf {
    override_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("OPENBUILD_TARGET_DIR").map(PathBuf::from))
        .unwrap_or_else(|| workspace.root.join("target"))
}

/// Loads the workspace and resolves it without planning a build.
pub fn load_session(
    manifest_path: &Path,
    target: Option<&str>,
) -> Result<(Workspace, Resolution, Toolchain, Platform), String> {
    let workspace = Workspace::load(manifest_path).map_err(|error| error.to_string())?;
    let platform = crate::lockops::platform_from_args(target)?;
    let toolchain = Toolchain::discover().map_err(|error| error.to_string())?;
    let resolution = resolve(&workspace, &platform).map_err(|error| error.to_string())?;

    Ok((workspace, resolution, toolchain, platform))
}

/// Loads the workspace, resolves it and plans the build.
pub fn prepare(options: &BuildOptions) -> Result<(BuildPlan, Toolchain), String> {
    prepare_with_tests(options, false)
}

/// Loads the workspace, resolves it and plans the build including test
/// harness units for every workspace root (used by `openbuild test`).
pub fn prepare_tests(options: &BuildOptions) -> Result<(BuildPlan, Toolchain), String> {
    prepare_with_tests(options, true)
}

/// Shared implementation of [`prepare`] and [`prepare_tests`].
fn prepare_with_tests(
    options: &BuildOptions,
    tests: bool,
) -> Result<(BuildPlan, Toolchain), String> {
    let workspace = Workspace::load(&options.manifest_path).map_err(|error| error.to_string())?;
    let platform = crate::lockops::platform_from_args(options.target.as_deref())?;

    let toolchain = Toolchain::discover().map_err(|error| error.to_string())?;

    if platform.triple() != toolchain.host() {
        return Err(format!(
            "cross-compilation to `{}` is not supported yet (host is `{}`)",
            platform.triple(),
            toolchain.host()
        ));
    }

    let resolution = resolve(&workspace, &platform).map_err(|error| error.to_string())?;
    let profile = if options.release {
        Profile::Release
    } else {
        Profile::Debug
    };
    let mut plan = BuildPlan::new(
        &workspace,
        &resolution,
        profile,
        target_dir(&workspace, options.target_dir.as_deref()),
        &platform,
    )
    .map_err(|error| error.to_string())?;

    if options.single_core {
        plan = plan.with_single_core(true);
    }
    if let Some(backend) = options.codegen_backend.as_deref() {
        plan = plan
            .with_codegen_backend(&toolchain, backend)
            .map_err(|error| error.to_string())?;
    }

    if tests {
        plan.with_test_units(&workspace, &resolution, &platform)
            .map_err(|error| error.to_string())?;
    }

    Ok((plan, toolchain))
}

/// Resolves `--message-format` to an engine [`MessageFormat`].
fn parse_message_format(value: Option<&str>) -> Result<MessageFormat, String> {
    match value {
        None | Some("human") => Ok(MessageFormat::Human),
        Some(
            "json"
            | "json-render-diagnostics"
            | "json-diagnostic-short"
            | "json-diagnostic-rendered-ansi",
        ) => Ok(MessageFormat::Json),
        Some(other) => Err(format!("invalid value `{other}` for `--message-format`")),
    }
}

/// Effective parallelism for a build: an explicit `-j`, otherwise one job
/// under `--single-core`, otherwise every available CPU.
pub(crate) fn jobs_for(options: &BuildOptions) -> usize {
    options.jobs.unwrap_or_else(|| {
        if options.single_core {
            1
        } else {
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
        }
    })
}

pub(crate) fn parse_args(args: &[String]) -> Result<BuildOptions, String> {
    let mut options = BuildOptions::default();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                options.manifest_path = PathBuf::from(next_value(&mut iter, arg)?);
            }
            "--target" => options.target = Some(next_value(&mut iter, arg)?.to_owned()),
            "--release" => options.release = true,
            "--target-dir" => {
                options.target_dir = Some(PathBuf::from(next_value(&mut iter, arg)?));
            }
            "-j" | "--jobs" => {
                let raw = next_value(&mut iter, arg)?;
                let parsed: usize = raw
                    .parse()
                    .map_err(|_| format!("invalid value `{raw}` for `{arg}`"))?;
                if parsed == 0 {
                    return Err(format!("`{arg}` must be at least 1"));
                }
                options.jobs = Some(parsed);
            }
            "--message-format" => {
                options.message_format = Some(next_value(&mut iter, arg)?.to_owned());
            }
            other if other.starts_with("--message-format=") => {
                options.message_format = Some(other["--message-format=".len()..].to_owned());
            }
            "--single-core" => options.single_core = true,
            "--codegen-backend" => {
                options.codegen_backend = Some(next_value(&mut iter, arg)?.to_owned());
            }
            other if other.starts_with("--codegen-backend=") => {
                options.codegen_backend = Some(other["--codegen-backend=".len()..].to_owned());
            }
            other => return Err(format!("unrecognized argument `{other}`")),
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
    use super::{BuildOptions, parse_args};

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_flags() {
        let options = parse_args(&args(&[
            "--manifest-path",
            "demo",
            "--release",
            "--target",
            "x86_64-unknown-linux-gnu",
        ]))
        .expect("valid args");

        assert_eq!(options.manifest_path, std::path::Path::new("demo"));
        assert!(options.release);
        assert_eq!(options.target.as_deref(), Some("x86_64-unknown-linux-gnu"));
    }

    #[test]
    fn rejects_unknown_arguments() {
        assert!(parse_args(&args(&["--nope"])).is_err());
        assert!(parse_args(&args(&["--manifest-path"])).is_err());
    }

    #[test]
    fn defaults_to_debug_in_the_current_directory() {
        let options = BuildOptions::default();

        assert_eq!(options.manifest_path, std::path::Path::new("."));
        assert!(!options.release);
        assert_eq!(options.jobs, None);
    }

    #[test]
    fn parses_single_core_and_codegen_backend() {
        let options =
            parse_args(&args(&["--single-core", "--codegen-backend", "cranelift"])).expect("valid");
        assert!(options.single_core);
        assert_eq!(options.codegen_backend.as_deref(), Some("cranelift"));
        assert_eq!(crate::build::jobs_for(&options), 1);

        let options = parse_args(&args(&["--codegen-backend=llvm", "-j", "3"])).expect("valid");
        assert!(!options.single_core);
        assert_eq!(options.codegen_backend.as_deref(), Some("llvm"));
        assert_eq!(crate::build::jobs_for(&options), 3);

        assert!(parse_args(&args(&["--codegen-backend"])).is_err());
    }

    #[test]
    fn parses_jobs_flag() {
        let options = parse_args(&args(&["-j", "4"])).expect("valid -j");
        assert_eq!(options.jobs, Some(4));

        let options = parse_args(&args(&["--jobs", "2"])).expect("valid --jobs");
        assert_eq!(options.jobs, Some(2));

        assert!(parse_args(&args(&["-j", "0"])).is_err());
        assert!(parse_args(&args(&["-j", "abc"])).is_err());
    }
}
