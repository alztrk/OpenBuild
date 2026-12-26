//! The `timings` subcommand.

use std::time::Instant;

use openbuild_engine::{BuildPlan, Profile};
use openbuild_manifest::Workspace;
use openbuild_resolve::{Platform, resolve};
use openbuild_toolchain::Toolchain;

/// Usage text of the `timings` subcommand.
pub const USAGE: &str = "\
Usage: openbuild timings [OPTIONS] [--manifest-path <PATH>]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple or custom *.json spec path (host only)
  --release               Build with optimizations
  -h, --help              Print this help";

/// Runs the `timings` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let mut manifest_path: Option<String> = None;
    let mut release = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                manifest_path = Some(
                    iter.next()
                        .ok_or_else(|| "missing value for `--manifest-path`".to_owned())?
                        .clone(),
                );
            }
            "--target" => {
                iter.next()
                    .ok_or_else(|| "missing value for `--target`".to_owned())?;
            }
            "--release" => release = true,
            other => {
                return Err(format!("unrecognized argument `{other}`"));
            }
        }
    }

    let manifest_path = std::path::Path::new(manifest_path.as_deref().unwrap_or("."));

    // Measure prepare time (workspace loading + resolution)
    let start = Instant::now();

    let workspace = Workspace::load(manifest_path).map_err(|error| error.to_string())?;
    let toolchain = Toolchain::discover().map_err(|error| error.to_string())?;
    let platform = Platform::from_triple(toolchain.host()).map_err(|error| error.to_string())?;
    let resolution = resolve(&workspace, &platform).map_err(|error| error.to_string())?;
    let prepare_time = start.elapsed();

    // Measure plan creation time
    let plan_start = Instant::now();
    let profile = if release {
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
    let plan_time = plan_start.elapsed();

    // Measure build time
    let build_start = Instant::now();
    let _report = plan.build(&toolchain).map_err(|error| error.to_string())?;
    let build_time = build_start.elapsed();

    println!("openbuild timings for {:}", manifest_path.display());
    println!("==================================");
    println!("Profile: {profile:?}");
    println!("Prepare (workspace + resolution): {prepare_time:?}");
    println!("Plan creation: {plan_time:?}");
    println!("Build (compile + cache): {build_time:?}");
    println!("----------------------------------");
    println!("Total: {:?}", start.elapsed());

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::run;

    #[test]
    fn test_timings_help() {
        let result = run(&["--help".to_owned()]);
        assert!(result.is_ok());
    }
}
