//! The `doc` subcommand: builds HTML documentation for workspace members
//! with `rustdoc`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use openbuild_manifest::{TargetKind, Workspace};
use openbuild_toolchain::Toolchain;

use crate::build::{BuildOptions, prepare, target_dir};

/// Usage text of the `doc` subcommand.
pub const USAGE: &str = "\
Usage: openbuild doc [OPTIONS]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --no-deps               Do not compile dependencies first (rustdoc
                          links against whatever is already in deps/)
  --open                  Open the root package docs in a browser
  --target-dir <PATH>     Override the target directory
  -h, --help              Print this help

Dependencies are compiled with the dev profile first; documentation is
written to `<target-dir>/doc`.";

/// Runs the `doc` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let mut manifest_path = PathBuf::from(".");
    let mut open = false;
    let mut no_deps = false;
    let mut target_dir_override: Option<PathBuf> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                manifest_path = PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "missing value for `--manifest-path`".to_owned())?,
                );
            }
            "--open" => open = true,
            "--no-deps" => no_deps = true,
            "--target-dir" => {
                target_dir_override =
                    Some(PathBuf::from(iter.next().ok_or_else(|| {
                        "missing value for `--target-dir`".to_owned()
                    })?));
            }
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    let workspace = Workspace::load(&manifest_path).map_err(|error| error.to_string())?;
    let toolchain = Toolchain::discover().map_err(|error| error.to_string())?;
    let rustdoc = toolchain.rustdoc();

    // Dependencies must exist before rustdoc can link against them,
    // unless --no-deps asks to document against an existing build.
    if !no_deps {
        let options = BuildOptions {
            manifest_path: manifest_path.clone(),
            target: None,
            release: false,
            jobs: None,
            target_dir: target_dir_override.clone(),
            message_format: None,
            ..BuildOptions::default()
        };
        let (plan, build_toolchain) = prepare(&options)?;
        plan.build(&build_toolchain)
            .map_err(|error| error.to_string())?;
    }

    let base_dir = target_dir(&workspace, target_dir_override.as_deref());
    let deps_dir = base_dir.join("debug").join("deps");
    let doc_dir = base_dir.join("doc");

    let externs = collect_externs(&deps_dir);

    let mut documented = 0usize;
    let mut failed = false;
    for package in &workspace.packages {
        let Some(lib) = package
            .targets
            .iter()
            .find(|target| target.kind == TargetKind::Lib)
        else {
            continue;
        };
        let crate_name = package.name.replace('-', "_");
        let mut command = Command::new(&rustdoc);
        command.current_dir(&package.root);
        command.arg("--crate-name").arg(&crate_name);
        command.arg("--edition").arg(package.edition.as_str());
        command.arg("-o").arg(&doc_dir);
        command
            .arg("-L")
            .arg(format!("dependency={}", deps_dir.display()));
        for (name, path) in &externs {
            command
                .arg("--extern")
                .arg(format!("{name}={}", path.display()));
        }
        command.arg(package.root.join(&lib.src_path));
        let status = command
            .status()
            .map_err(|error| format!("failed to run `{}`: {error}", rustdoc.display()))?;
        if status.success() {
            documented += 1;
        } else {
            failed = true;
        }
    }

    if failed {
        return Err("documentation build failed".to_owned());
    }

    println!(
        "doc: {documented} packages documented in {}",
        doc_dir.display()
    );

    if open {
        let first = workspace
            .packages
            .first()
            .map(|package| package.name.replace('-', "_"))
            .ok_or_else(|| "the workspace has no members".to_owned())?;
        open_in_browser(&doc_dir.join(first).join("index.html"))?;
    }

    Ok(())
}

/// Collects `--extern` candidates from the deps directory: the newest
/// `lib<crate>-<hash>` artifact per crate name (rlib or proc-macro dylib).
fn collect_externs(deps_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut newest: BTreeMap<String, (std::time::SystemTime, PathBuf)> = BTreeMap::new();
    let Ok(entries) = fs::read_dir(deps_dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(rest) = stem.strip_prefix("lib") else {
            continue;
        };
        let Some((name, _hash)) = rest.rsplit_once('-') else {
            continue;
        };
        let is_artifact = matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("rlib" | "so" | "dylib" | "dll")
        );
        if !is_artifact {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let replace = newest.get(name).is_none_or(|(seen, _)| modified > *seen);
        if replace {
            newest.insert(name.to_owned(), (modified, path));
        }
    }
    newest
        .into_iter()
        .map(|(name, (_, path))| (name, path))
        .collect()
}

/// Opens `path` with the platform default handler.
fn open_in_browser(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let result = Command::new("cmd")
        .args(["/C", "start", ""])
        .arg(path)
        .spawn();
    #[cfg(target_os = "macos")]
    let result = Command::new("open").arg(path).spawn();
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let result = Command::new("xdg-open").arg(path).spawn();
    result
        .map(|_| ())
        .map_err(|error| format!("failed to open browser: {error}"))
}
