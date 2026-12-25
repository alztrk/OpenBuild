//! The `fmt` subcommand: formats workspace member sources with `rustfmt`.

use std::path::{Path, PathBuf};
use std::process::Command;

use openbuild_manifest::Workspace;
use openbuild_toolchain::Toolchain;

/// Usage text of the `fmt` subcommand.
pub const USAGE: &str = "\
Usage: openbuild fmt [OPTIONS] [-- RUSTFMT_ARGS...]

Options:
 --manifest-path <PATH> Path to a manifest or a directory (default: .)
 --check Check formatting without rewriting files
 -h, --help Print this help

Everything after `--` is forwarded to rustfmt.";

/// Runs the `fmt` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let mut manifest_path = PathBuf::from(".");
    let mut check = false;
    let mut extra: Vec<String> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--" => {
                extra.extend(iter.cloned());
                break;
            }
            "--manifest-path" => {
                manifest_path = PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "missing value for `--manifest-path`".to_owned())?,
                );
            }
            "--check" => check = true,
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    let workspace = Workspace::load(&manifest_path).map_err(|error| error.to_string())?;
    let toolchain = Toolchain::discover().map_err(|error| error.to_string())?;
    let discovered = toolchain.rustfmt();
    let rustfmt = if discovered.is_file() {
        discovered
    } else {
        PathBuf::from("rustfmt")
    };

    let mut files_checked = 0usize;
    let mut failed = false;
    for package in &workspace.packages {
        let mut files = Vec::new();
        collect_rust_files(&package.root, &mut files)
            .map_err(|error| format!("{}: {error}", package.root.display()))?;
        files_checked += files.len();
        for chunk in files.chunks(64) {
            let mut command = Command::new(&rustfmt);
            command.current_dir(&package.root);
            command.arg("--edition").arg(package.edition.as_str());
            if check {
                command.arg("--check");
            }
            command.args(&extra);
            command.args(chunk);
            let status = command
                .status()
                .map_err(|error| format!("failed to run `{}`: {error}", rustfmt.display()))?;
            if !status.success() {
                failed = true;
            }
        }
    }

    if failed {
        return Err("some files are not formatted".to_owned());
    }
    println!("fmt: {files_checked} files are formatted");
    Ok(())
}

/// Collects every `.rs` file under `directory`, skipping build output and
/// repository metadata.
fn collect_rust_files(directory: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(directory)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();

    for path in entries {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if path.is_dir() {
            if matches!(name, "target" | ".git" | ".openbuild") {
                continue;
            }
            collect_rust_files(&path, files)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }

    Ok(())
}
