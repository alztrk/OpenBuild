//! The `clippy` subcommand: lints the workspace through `clippy-driver`.

use std::time::Instant;

use crate::build;

/// Usage text of the `clippy` subcommand.
pub const USAGE: &str = "\
Usage: openbuild clippy [OPTIONS]

Options:
 --manifest-path <PATH> Path to a manifest or a directory (default: .)
 --target <TRIPLE> Target triple or custom *.json spec path (host only)
 --release Lint with the release profile
 --target-dir <PATH> Artifact directory (default: $OPENBUILD_TARGET_DIR or <workspace>/target)
 -j, --jobs <N> Number of parallel jobs (default: available CPUs)
 --single-core Single-core preset (-j 1, one codegen unit, no LTO)
 --codegen-backend <B> Codegen backend: llvm (default) or cranelift
 -h, --help Print this help";

/// Runs the `clippy` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = build::parse_args(args)?;
    let (plan, toolchain) = build::prepare(&options)?;

    let driver = toolchain.clippy_driver();
    if !driver.is_file() {
        return Err(format!(
            "clippy-driver was not found next to rustc ({})",
            driver.display()
        ));
    }
    // Workspace members lint through the driver; dependencies compile with
    // plain rustc, matching Cargo clippy.
    let toolchain = toolchain.with_workspace_wrapper(&driver);

    let started = Instant::now();
    let report = plan
        .check_with_jobs(&toolchain, build::jobs_for(&options))
        .map_err(|error| error.to_string())?;

    println!(
        "clippy: {} units ({} compiled, {} cached) in {:.2?}",
        report.total(),
        report.compiled,
        report.cached,
        started.elapsed()
    );

    Ok(())
}
