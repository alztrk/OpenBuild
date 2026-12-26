//! The `bench` subcommand: measures OpenBuild itself on this workspace —
//! one cold build into a throwaway target directory, then repeated warm
//! (fully cached) prepare+build cycles in the real target directory.

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use openbuild_engine::BuildPlan;
use openbuild_toolchain::Toolchain;

use crate::build::{BuildOptions, prepare};

/// Usage text of the `bench` subcommand.
pub const USAGE: &str = "\
Usage: openbuild bench [OPTIONS]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --release               Benchmark the release profile
  --cycles <N>            Warm repetitions to measure (default: 3)
  --no-cold               Skip the cold (throwaway target dir) build
  -h, --help              Print this help

For a Cargo comparison, use scripts/bench.py (cold / warm-noop /
warm-touch / second-worktree scenarios).";

/// Runs the `bench` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let mut manifest_path = PathBuf::from(".");
    let mut release = false;
    let mut cycles: usize = 3;
    let mut cold = true;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                manifest_path = PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "missing value for `--manifest-path`".to_owned())?,
                );
            }
            "--release" => release = true,
            "--no-cold" => cold = false,
            "--cycles" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for `--cycles`".to_owned())?;
                cycles = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid `--cycles` value `{value}`"))?;
                if cycles == 0 {
                    return Err("`--cycles` must be at least 1".to_owned());
                }
            }
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    let profile = if release { "release" } else { "dev" };
    println!(
        "bench: {profile} profile, manifest {}",
        manifest_path.display()
    );

    let mut options = BuildOptions {
        manifest_path: manifest_path.clone(),
        release,
        target: None,
        jobs: None,
        target_dir: None,
        message_format: None,
        ..BuildOptions::default()
    };

    if cold {
        let scratch = std::env::temp_dir().join(format!(
            "openbuild-bench-cold-{}-{profile}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&scratch);
        options.target_dir = Some(scratch.clone());
        let elapsed = prepare_and_build(&options)?;
        let _ = fs::remove_dir_all(&scratch);
        println!("cold        {elapsed:>8.2?}  (throwaway target dir, removed)");
        options.target_dir = None;
    }

    // Warm cycles reuse the real target directory; the first one also
    // populates it when --no-cold skipped the cold run.
    let mut warm = Vec::with_capacity(cycles);
    for _ in 0..cycles {
        warm.push(prepare_and_build(&options)?);
    }
    warm.sort();
    let median = warm[warm.len() / 2];
    let fastest = warm.first().copied().unwrap_or_default();
    println!(
        "warm-noop   median {:>8.2?}  best {:>8.2?}  ({} cycles, fully cached)",
        median,
        fastest,
        warm.len()
    );

    Ok(())
}

/// Prepares a plan and builds it, returning the wall time of both phases.
fn prepare_and_build(options: &BuildOptions) -> Result<std::time::Duration, String> {
    let started = Instant::now();
    let (plan, toolchain) = prepare(options)?;
    build_plan(&plan, &toolchain)?;
    Ok(started.elapsed())
}

/// Builds `plan` with `toolchain`.
fn build_plan(plan: &BuildPlan, toolchain: &Toolchain) -> Result<(), String> {
    plan.build(toolchain).map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::USAGE;

    #[test]
    fn usage_lists_options() {
        assert!(USAGE.contains("--cycles"));
        assert!(USAGE.contains("--no-cold"));
        assert!(USAGE.contains("--release"));
    }
}
