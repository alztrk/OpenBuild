//! The `doctor` subcommand.

use openbuild_engine::TARGET_LOCK_FILE;
use openbuild_manifest::Workspace;
use openbuild_resolve::{Platform, resolve};
use openbuild_toolchain::Toolchain;

/// Usage text of the `doctor` subcommand.
pub const USAGE: &str = "\
Usage: openbuild doctor [OPTIONS] [--manifest-path <PATH>]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  -h, --help              Print this help";

/// Runs the `doctor` subcommand.
// The signature matches the other subcommands for uniform dispatch, even
// though diagnostics never fail.
#[allow(clippy::unnecessary_wraps)]
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let manifest_path = args
        .iter()
        .position(|arg| arg == "--manifest-path")
        .and_then(|index| args.get(index + 1))
        .map_or_else(
            || {
                args.iter()
                    .find(|arg| !arg.starts_with('-'))
                    .cloned()
                    .unwrap_or_else(|| ".".to_owned())
            },
            Clone::clone,
        );

    let manifest_path = std::path::Path::new(&manifest_path);

    println!("openbuild doctor report for {:}", manifest_path.display());
    println!("==========================================");

    // Load workspace
    let workspace = match Workspace::load(manifest_path) {
        Ok(w) => w,
        Err(error) => {
            println!("\nError loading workspace: {error}");
            return Ok(());
        }
    };

    println!("\nWorkspace:");
    println!("  root: {}", workspace.root.display());
    println!("  packages: {}", workspace.packages.len());
    for pkg in &workspace.packages {
        println!("    - {} (v{})", pkg.name, pkg.version);
    }
    println!("  exclude: {:?}", workspace.exclude);

    // Toolchain info
    let toolchain = Toolchain::discover().ok();
    println!("\nToolchain:");
    match &toolchain {
        Some(tc) => {
            println!("  host: {}", tc.host());
            println!("  version: {}", tc.version());
            println!("  rustc: {}", tc.host());
        }
        None => println!("  error: could not discover a toolchain"),
    }

    // Resolution info
    let platform = Platform::host();
    match resolve(&workspace, &platform) {
        Ok(resolution) => {
            println!("\nResolution:");
            println!("  packages: {}", resolution.packages.len());
            for key in resolution.packages.keys() {
                println!("    - {key:?}");
            }
        }
        Err(error) => {
            println!("\nResolution: error resolving - {error}");
        }
    }

    // Profile info
    println!("\nProfile: Debug (default)");

    // CAS info
    println!("\nCAS (Content-Addressed Storage):");
    println!("  lock file: {TARGET_LOCK_FILE}");
    let lock_path = workspace.root.join(".openbuild-lock");
    if lock_path.exists() {
        println!("  lock file exists: yes");
    } else {
        println!("  lock file exists: no");
    }

    // Target dir
    let target_dir = workspace.root.join("target");
    println!("\nTarget directory: {}", target_dir.display());
    if target_dir.exists() {
        println!("  exists: yes");
        let file_count = std::fs::read_dir(&target_dir)
            .map_or(0, |entries| entries.filter_map(Result::ok).count());
        println!("  entries: {file_count}");
    } else {
        println!("  exists: no");
    }

    println!("\n==========================================");
    println!("Diagnostics complete.");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::run;

    #[test]
    fn test_doctor_help() {
        let result = run(&["--help".to_string()]);
        assert!(result.is_ok());
    }
}
