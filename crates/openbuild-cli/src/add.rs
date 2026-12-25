//! The `add` subcommand: adds registry dependencies to a package manifest and
//! refreshes `openbuild.lock`.

use std::path::PathBuf;

use openbuild_manifest::{Package, Workspace, load_package};
use openbuild_pkg::{PkgConfig, SparseIndex, UreqTransport, parse_partial_version};
use semver::{Version, VersionReq};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value};

use crate::lockops::{pick_latest, platform_from_args, resolve_and_write_lockfile};

/// Usage text of the `add` subcommand.
pub const USAGE: &str = "\
Usage: openbuild add [CRATE[@REQ]]... [OPTIONS]

Options:
  --manifest-path <PATH>  Package directory to modify (default: .)
  --dev                   Add to [dev-dependencies]
  --build                 Add to [build-dependencies]
  --target <TARGET>       Add to [target.<TARGET>.<section>] instead
  --features <LIST>       Comma-separated features to enable
  --optional              Mark the dependency as optional
  --no-default-features   Disable the dependency's default features
  --offline               Resolve versions from the cached index only
  -h, --help              Print this help";

/// Options accepted by `openbuild add`.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // one field per CLI flag, by design
pub struct AddOptions {
    /// Package directory whose manifest is edited.
    manifest_path: PathBuf,
    /// Crate specifications, `name` or `name@req`.
    crates: Vec<String>,
    /// Add to `[dev-dependencies]`.
    dev: bool,
    /// Add to `[build-dependencies]`.
    build: bool,
    /// Target table for target-specific dependencies.
    target: Option<String>,
    /// Features to request.
    features: Vec<String>,
    /// Mark the dependency optional.
    optional: bool,
    /// Disable default features.
    no_default_features: bool,
    /// Resolve from the cached index only.
    offline: bool,
}

/// Runs the `add` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    if options.crates.is_empty() {
        return Err("nothing to add: pass a crate name like `serde` or `serde@1.0`".to_owned());
    }

    // Locate the package manifest that will be edited.
    let package = load_package(&options.manifest_path).map_err(|error| error.to_string())?;

    // Requirements that were not spelled out pick the latest published
    // version, like `cargo add` does.
    let specs = options
        .crates
        .iter()
        .map(|spec| parse_spec(spec))
        .collect::<Result<Vec<(String, Option<String>)>, String>>()?;
    let needs_index = specs.iter().any(|(_, req)| req.is_none());

    // for the latest-version picks; resolved against the manifest as it is.
    let config = PkgConfig::from_env();
    let index = if needs_index {
        Some(
            SparseIndex::new(&config, Box::new(UreqTransport::new()), options.offline)
                .map_err(|error| error.to_string())?,
        )
    } else {
        None
    };

    let msrv = msrv_of(
        &Workspace::load(&options.manifest_path).map_err(|error| error.to_string())?,
        &package,
    );
    let mut entries = Vec::new();
    for (name, req) in specs {
        let req = if let Some(req) = req {
            req
        } else {
            let index = index
                .as_ref()
                .ok_or_else(|| "registry index unavailable".to_owned())?;
            pick_latest(index, &name, &VersionReq::STAR, msrv.as_ref())?
                .version
                .to_string()
        };
        entries.push((name, req));
    }

    add_to_manifest(&package, &entries, &options)?;

    for (name, req) in &entries {
        println!(
            "add: {} = {req} -> {}",
            name,
            package.manifest_path.display()
        );
    }

    // Refresh the lockfile so the new dependencies are immediately usable.
    // The workspace is reloaded: the manifest above was just modified.
    let workspace = Workspace::load(&options.manifest_path).map_err(|error| error.to_string())?;
    let platform = platform_from_args(options.target.as_deref())?;
    let resolved = resolve_and_write_lockfile(&workspace, &platform, &config, options.offline)?;
    for (name, _) in &entries {
        if let Some(locked) = resolved.iter().find(|locked| &locked.name == name) {
            println!("  locked {} = {}", locked.name, locked.version);
        }
    }

    Ok(())
}

/// Effective MSRV: the package's own, else the workspace's.
fn msrv_of(workspace: &Workspace, package: &Package) -> Option<Version> {
    package
        .rust_version
        .as_deref()
        .or(workspace.package.rust_version.as_deref())
        .and_then(parse_partial_version)
}

/// Inserts one dependency entry per spec into the requested manifest section.
///
/// Existing entries are overwritten; surrounding formatting is preserved.
fn add_to_manifest(
    package: &Package,
    entries: &[(String, String)],
    options: &AddOptions,
) -> Result<(), String> {
    let manifest_path = package.manifest_path.clone();
    let content = std::fs::read_to_string(&manifest_path)
        .map_err(|error| format!("failed to read `{}`: {error}", manifest_path.display()))?;

    let mut doc = content
        .parse::<DocumentMut>()
        .map_err(|error| format!("failed to parse `{}`: {error}", manifest_path.display()))?;

    let table = section_table(&mut doc, options)?;

    for (name, req) in entries {
        table.insert(name, value_for(options, req));
    }

    std::fs::write(&manifest_path, doc.to_string())
        .map_err(|error| format!("failed to write `{}`: {error}", manifest_path.display()))?;

    Ok(())
}

/// Locates the dependency section table, creating missing tables on the way.
fn section_table<'doc>(
    doc: &'doc mut DocumentMut,
    options: &AddOptions,
) -> Result<&'doc mut Table, String> {
    let root = doc.as_table_mut();
    let section = section_name(options);

    match &options.target {
        Some(target) => {
            let target_table = root
                .entry("target")
                .or_insert(Item::Table(Table::new()))
                .as_table_mut()
                .ok_or("the [target] table is not a real table")?;
            let spec_table = target_table
                .entry(target)
                .or_insert(Item::Table(Table::new()))
                .as_table_mut()
                .ok_or_else(|| format!("the [target.{target}] table is not a real table"))?;
            spec_table
                .entry(section)
                .or_insert(Item::Table(Table::new()))
                .as_table_mut()
                .ok_or_else(|| format!("the [{section}] table of [target.{target}] is invalid"))
        }
        None => root
            .entry(section)
            .or_insert(Item::Table(Table::new()))
            .as_table_mut()
            .ok_or_else(|| format!("the [{section}] table is not a real table")),
    }
}

/// `dev-dependencies`, `build-dependencies` or `dependencies`.
fn section_name(options: &AddOptions) -> &'static str {
    if options.dev {
        "dev-dependencies"
    } else if options.build {
        "build-dependencies"
    } else {
        "dependencies"
    }
}

/// Builds the manifest value for one entry: a plain requirement string, or an
/// inline table when features or flags are set.
fn value_for(options: &AddOptions, req: &str) -> Item {
    if options.features.is_empty() && !options.optional && !options.no_default_features {
        return Value::from(req).into();
    }

    let mut inline = InlineTable::new();
    inline.insert("version", Value::from(req));
    if options.no_default_features {
        inline.insert("default-features", Value::from(false));
    }
    if options.optional {
        inline.insert("optional", Value::from(true));
    }
    if !options.features.is_empty() {
        let mut features = Array::new();
        for feature in &options.features {
            features.push(feature.clone());
        }
        inline.insert("features", Value::from(features));
    }

    Value::InlineTable(inline).into()
}

/// Splits `serde@1.0` into `("serde", Some("1.0"))` and validates the
/// requirement.
pub fn parse_spec(spec: &str) -> Result<(String, Option<String>), String> {
    match spec.split_once('@') {
        Some((name, req)) => {
            if name.is_empty() || req.is_empty() {
                return Err(format!("invalid crate specification `{spec}`"));
            }
            VersionReq::parse(req)
                .map_err(|error| format!("invalid version requirement `{req}`: {error}"))?;
            Ok((name.to_owned(), Some(req.to_owned())))
        }
        None => Ok((spec.to_owned(), None)),
    }
}

fn parse_args(args: &[String]) -> Result<AddOptions, String> {
    let mut options = AddOptions {
        manifest_path: PathBuf::from("."),
        crates: Vec::new(),
        dev: false,
        build: false,
        target: None,
        features: Vec::new(),
        optional: false,
        no_default_features: false,
        offline: false,
    };
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => options.manifest_path = PathBuf::from(next_value(&mut iter, arg)?),
            "--dev" => options.dev = true,
            "--build" => options.build = true,
            "--target" => options.target = Some(next_value(&mut iter, arg)?.to_owned()),
            "--features" => {
                let list = next_value(&mut iter, arg)?;
                for feature in list.split(',') {
                    if !feature.trim().is_empty() {
                        options.features.push(feature.trim().to_owned());
                    }
                }
            }
            "--optional" => options.optional = true,
            "--no-default-features" => options.no_default_features = true,
            "--offline" => options.offline = true,
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(format!("unrecognized argument `{other}`"));
            }
            _ => options.crates.push(arg.clone()),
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{parse_args, parse_spec};

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_simple_specs() {
        assert_eq!(parse_spec("serde").unwrap(), ("serde".to_owned(), None));
        assert_eq!(
            parse_spec("serde@1.0").unwrap(),
            ("serde".to_owned(), Some("1.0".to_owned()))
        );
        assert!(parse_spec("serde@").is_err());
        assert!(parse_spec("@1.0").is_err());
        assert!(parse_spec("serde@bad").is_err());
    }

    #[test]
    fn parses_flags() {
        let options = parse_args(&args(&[
            "serde",
            "--dev",
            "--features",
            "derive,serde_json",
            "--manifest-path",
            "demo",
            "--offline",
        ]))
        .expect("valid args");

        assert_eq!(options.crates, vec!["serde".to_owned()]);
        assert!(options.dev);
        assert!(!options.build);
        assert_eq!(
            options.features,
            vec!["derive".to_owned(), "serde_json".to_owned()]
        );
        assert_eq!(options.manifest_path, Path::new("demo"));
        assert!(options.offline);
    }

    #[test]
    fn collects_positional_crates() {
        let options = parse_args(&args(&["serde", "anyhow"])).expect("valid args");
        assert_eq!(options.crates.len(), 2);
    }
}
