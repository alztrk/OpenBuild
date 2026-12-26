//! The `vendor` subcommand: copies every registry dependency source into
//! `<workspace>/vendor` so builds never need the network or the shared
//! source pool.

use std::fs;
use std::path::{Path, PathBuf};

use openbuild_manifest::{Lockfile, Workspace};
use openbuild_pkg::{CrateDownload, PkgConfig, SourcePool, UreqTransport, ensure_crates};

/// Usage text of the `vendor` subcommand.
pub const USAGE: &str = "\
Usage: openbuild vendor [OPTIONS]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --offline               Do not access the network
  -h, --help              Print this help

Every registry dependency is materialized under `vendor/<name>-<version>`.
The build engine prefers vendored sources whenever they exist.";

/// Runs the `vendor` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let mut manifest_path = PathBuf::from(".");
    let mut offline = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                manifest_path = PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "missing value for `--manifest-path`".to_owned())?,
                );
            }
            "--offline" => offline = true,
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    let workspace = Workspace::load(&manifest_path).map_err(|error| error.to_string())?;
    let config = PkgConfig::from_env();

    let lockfile = workspace
        .load_lockfile()
        .map_err(|error| error.to_string())?;
    let Some(lockfile) = lockfile else {
        return Err(format!(
            "no lockfile found under `{}`; run `openbuild fetch` first",
            workspace.root.display()
        ));
    };
    let crates = locked_crates(&lockfile)?;

    let pool = SourcePool::new(config.source_pool()).map_err(|error| error.to_string())?;
    let jobs = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    ensure_crates(
        &crates,
        &pool,
        &UreqTransport::new(),
        &config.download_url,
        offline,
        jobs,
    )
    .map_err(|error| error.to_string())?;

    let vendor = workspace.root.join("vendor");
    fs::create_dir_all(&vendor).map_err(|error| format!("{}: {error}", vendor.display()))?;

    let mut vendored = 0usize;
    let mut reused = 0usize;
    for krate in &crates {
        let destination = vendor_dir(&vendor, krate);
        if destination.is_dir() {
            reused += 1;
            continue;
        }
        let Some(source) = pool.lookup(&krate.checksum) else {
            return Err(format!(
                "`{} {}` is not in the source pool; run `openbuild fetch`",
                krate.name, krate.version
            ));
        };
        copy_tree(&source, &destination)
            .map_err(|error| format!("{}: {error}", destination.display()))?;
        vendored += 1;
    }

    println!(
        "vendor: {} written, {} already present in {}",
        vendored,
        reused,
        vendor.display()
    );

    Ok(())
}

/// Destination of a vendored crate: `vendor/<name>-<version>`.
fn vendor_dir(vendor: &Path, krate: &CrateDownload) -> PathBuf {
    vendor.join(format!("{}-{}", krate.name, krate.version))
}

/// Registry crates recorded in a lockfile, in lockfile order.
fn locked_crates(lockfile: &Lockfile) -> Result<Vec<CrateDownload>, String> {
    let mut crates = Vec::new();
    for package in &lockfile.packages {
        let Some(source) = &package.source else {
            continue;
        };
        if !source.starts_with("registry+") {
            continue;
        }
        let checksum = package.checksum.clone().ok_or_else(|| {
            format!(
                "`{} {}` has no checksum in the lockfile",
                package.name, package.version
            )
        })?;
        crates.push(CrateDownload {
            name: package.name.clone(),
            version: package.version.clone(),
            checksum,
        });
    }
    Ok(crates)
}

/// Recursively copies `source` to `destination`, creating parent directories.
fn copy_tree(source: &Path, destination: &Path) -> Result<(), String> {
    fs::create_dir_all(destination).map_err(|error| error.to_string())?;
    for entry in fs::read_dir(source).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        let target = destination.join(entry.file_name());
        if path.is_dir() {
            copy_tree(&path, &target)?;
        } else {
            fs::copy(&path, &target).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}
