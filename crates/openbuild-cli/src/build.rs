//! The `build` subcommand.

use std::path::PathBuf;
use std::time::Instant;

use openbuild_engine::{BuildPlan, Profile};
use openbuild_manifest::Workspace;
use openbuild_resolve::{Platform, resolve};
use openbuild_toolchain::Toolchain;

/// Usage text of the `build` subcommand.
pub const USAGE: &str = "\
Usage: openbuild build [OPTIONS]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple (only the host is supported so far)
  --release               Build with optimizations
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
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            manifest_path: PathBuf::from("."),
            release: false,
            target: None,
        }
    }
}

/// Usage text of the `check` subcommand.
pub const CHECK_USAGE: &str = "\
Usage: openbuild check [OPTIONS]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple (only the host is supported so far)
  --release               Check with the release profile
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
    let report = plan.check(&toolchain).map_err(|error| error.to_string())?;

    println!(
        "check: {} units in {:.2?}",
        report.compiled,
        started.elapsed()
    );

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
    let report = plan.build(&toolchain).map_err(|error| error.to_string())?;

    println!(
        "build: {} units in {:.2?}",
        report.compiled,
        started.elapsed()
    );

    Ok(())
}

/// Loads the workspace, resolves it and plans the build.
pub fn prepare(options: &BuildOptions) -> Result<(BuildPlan, Toolchain), String> {
    let workspace = Workspace::load(&options.manifest_path).map_err(|error| error.to_string())?;
    let platform = match options.target.as_deref() {
        Some(triple) => Platform::from_triple(triple),
        None => Ok(Platform::host()),
    }
    .map_err(|error| error.to_string())?;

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
    let plan = BuildPlan::new(
        &workspace,
        &resolution,
        profile,
        workspace.root.join("target"),
        &platform,
    )
    .map_err(|error| error.to_string())?;

    Ok((plan, toolchain))
}

fn parse_args(args: &[String]) -> Result<BuildOptions, String> {
    let mut options = BuildOptions::default();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                options.manifest_path = PathBuf::from(next_value(&mut iter, arg)?);
            }
            "--target" => options.target = Some(next_value(&mut iter, arg)?.to_owned()),
            "--release" => options.release = true,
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
    }
}
