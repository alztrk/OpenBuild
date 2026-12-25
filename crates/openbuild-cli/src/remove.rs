//! The `remove` subcommand: removes dependencies from a package manifest.

use std::path::PathBuf;

use openbuild_manifest::{Package, Workspace, load_package};
use openbuild_pkg::PkgConfig;
use toml_edit::{DocumentMut, Item, Table};

use crate::lockops::{platform_from_args, resolve_and_write_lockfile};

/// Usage text of the `remove` subcommand.
pub const USAGE: &str = "\
Usage: openbuild remove [NAME]... [OPTIONS]

Options:
  --manifest-path <PATH>  Package directory to modify (default: .)
  --dev                   Only look in [dev-dependencies]
  --build                 Only look in [build-dependencies]
  --offline               Refresh the lockfile from the cached index only
  -h, --help              Print this help";

/// Options accepted by `openbuild remove`.
#[derive(Debug, Clone)]
pub struct RemoveOptions {
    /// Package directory whose manifest is edited.
    manifest_path: PathBuf,
    /// Dependency names to remove.
    names: Vec<String>,
    /// Restrict removal to `[dev-dependencies]`.
    dev: bool,
    /// Restrict removal to `[build-dependencies]`.
    build: bool,
    /// Refresh the lockfile from the cached index only.
    offline: bool,
}

/// Runs the `remove` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    if options.names.is_empty() {
        return Err("nothing to remove: pass at least one dependency name".to_owned());
    }

    // Locate the package manifest that will be edited.
    let package = load_package(&options.manifest_path).map_err(|error| error.to_string())?;

    let removed = remove_from_manifest(&package, &options)?;

    if removed.is_empty() {
        return Err(format!(
            "none of {:?} were found in `{}`",
            options.names,
            package.manifest_path.display()
        ));
    }

    for (name, printed) in &removed {
        println!("remove: {name} from {printed}");
    }

    // Refresh the lockfile so removals take effect immediately. The
    // workspace is reloaded: the manifest above was just modified.
    let workspace = Workspace::load(&options.manifest_path).map_err(|error| error.to_string())?;
    let platform = platform_from_args(None)?;
    let config = PkgConfig::from_env();
    resolve_and_write_lockfile(&workspace, &platform, &config, options.offline)?;

    Ok(())
}

/// Removes the requested names from the manifest. Returns the removed
/// `(name, printed section)` pairs.
fn remove_from_manifest(
    package: &Package,
    options: &RemoveOptions,
) -> Result<Vec<(String, String)>, String> {
    let manifest_path = package.manifest_path.clone();
    let content = std::fs::read_to_string(&manifest_path)
        .map_err(|error| format!("failed to read `{}`: {error}", manifest_path.display()))?;

    let mut doc = content
        .parse::<DocumentMut>()
        .map_err(|error| format!("failed to parse `{}`: {error}", manifest_path.display()))?;

    let root = doc.as_table_mut();
    let mut removed = Vec::new();

    // `flagged` selects the section when --dev / --build narrow the search.
    let flagged = (options.dev, options.build);
    let pending = section_names(flagged);

    for (name, printed) in &pending {
        let Some(table) = root.get_mut(name).and_then(Item::as_table_mut) else {
            continue;
        };

        for dep in options.names.clone() {
            if table.remove(&dep).is_some() {
                removed.push((dep, format!("[{printed}]")));
            }
        }
    }

    remove_target_specific(root, options, &mut removed);

    if removed.is_empty() {
        return Ok(removed);
    }

    std::fs::write(&manifest_path, doc.to_string())
        .map_err(|error| format!("failed to write `{}`: {error}", manifest_path.display()))?;

    Ok(removed)
}

/// Removes entries inside `[target.<spec>.<section>]` tables.
fn remove_target_specific(
    root: &mut Table,
    options: &RemoveOptions,
    removed: &mut Vec<(String, String)>,
) {
    let Some(target) = root.get_mut("target").and_then(Item::as_table_mut) else {
        return;
    };

    let flagged = (options.dev, options.build);

    // Collect target specs first so removal cannot reorder while iterating.
    let specs: Vec<String> = target
        .iter()
        .filter(|(_, value)| !value.is_none())
        .map(|(key, _)| key.to_string())
        .collect();

    for spec in &specs {
        let Some(spec_table) = target.get_mut(spec).and_then(Item::as_table_mut) else {
            continue;
        };

        for (name, printed) in section_names(flagged) {
            let Some(table) = spec_table.get_mut(name).and_then(Item::as_table_mut) else {
                continue;
            };

            for dep in options.names.clone() {
                if table.remove(&dep).is_some() {
                    removed.push((dep, format!("[target.{spec}.{printed}]")));
                }
            }
        }

        if spec_table.is_empty() {
            target.remove(spec);
        }
    }

    if target.is_empty() {
        root.remove("target");
    }
}

/// Section names to scan for a `(dev, build)` filter.
fn section_names(flagged: (bool, bool)) -> Vec<(&'static str, &'static str)> {
    match flagged {
        (true, false) => vec![("dev-dependencies", "dev-dependencies")],
        (false, true) => vec![("build-dependencies", "build-dependencies")],
        _ => vec![
            ("dependencies", "dependencies"),
            ("dev-dependencies", "dev-dependencies"),
            ("build-dependencies", "build-dependencies"),
        ],
    }
}

fn parse_args(args: &[String]) -> Result<RemoveOptions, String> {
    let mut options = RemoveOptions {
        manifest_path: PathBuf::from("."),
        names: Vec::new(),
        dev: false,
        build: false,
        offline: false,
    };
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => options.manifest_path = PathBuf::from(next_value(&mut iter, arg)?),
            "--dev" => options.dev = true,
            "--build" => options.build = true,
            "--offline" => options.offline = true,
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(format!("unrecognized argument `{other}`"));
            }
            _ => options.names.push(arg.clone()),
        }
    }

    if options.dev && options.build {
        return Err("--dev and --build are mutually exclusive".to_owned());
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
