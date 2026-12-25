//! The `update` subcommand: re-resolves `openbuild.lock`.

use std::path::PathBuf;

use openbuild_manifest::{DependencySource, LockedPackage, Lockfile, Workspace};
use openbuild_pkg::{PkgConfig, SparseIndex, UreqTransport, parse_partial_version};
use openbuild_resolve::Platform;
use semver::{Version, VersionReq};

use crate::lockops::{pick_latest, platform_from_args};

/// Usage text of the `update` subcommand.
pub const USAGE: &str = "\
Usage: openbuild update [SPEC]... [OPTIONS]

Updates openbuild.lock. Without specs, everything is re-resolved from the
latest index state; with specs, only the named registry packages are bumped.

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple used for cfg() evaluation
  --offline               Consult the cached index only
  -h, --help              Print this help";

/// Options accepted by `openbuild update`.
#[derive(Debug, Clone)]
pub struct UpdateOptions {
    /// Workspace to update.
    manifest_path: PathBuf,
    /// Packages to bump, or `Vec::new()` for everything.
    specs: Vec<String>,
    /// Target triple for `cfg()` evaluation.
    target: Option<String>,
    /// Consult the cached index only.
    offline: bool,
}

/// Runs the `update` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    let workspace = Workspace::load(&options.manifest_path).map_err(|error| error.to_string())?;
    let platform = platform_from_args(options.target.as_deref())?;
    let config = PkgConfig::from_env();

    if options.specs.is_empty() {
        update_everything(&workspace, &platform, &config, options.offline)
    } else {
        update_specs(&workspace, &config, options.offline, &options.specs)
    }
}

/// Re-resolves every registry dependency, then reports the diff against the
/// previous lockfile.
fn update_everything(
    workspace: &Workspace,
    platform: &Platform,
    config: &PkgConfig,
    offline: bool,
) -> Result<(), String> {
    let before = registry_versions(workspace.lockfile_path().as_deref());

    let resolved =
        crate::lockops::resolve_and_write_lockfile(workspace, platform, config, offline)?;

    let mut changes = 0;
    for package in &resolved {
        match before.iter().find(|(name, _)| *name == package.name) {
            None => {
                println!("added {} = {}", package.name, package.version);
                changes += 1;
            }
            Some((name, old)) if old != &package.version => {
                println!("updated {name} {} -> {}", old, package.version);
                changes += 1;
            }
            Some((name, old)) => println!("unchanged {name} = {old}"),
        }
    }

    for (name, version) in &before {
        if !resolved.iter().any(|package| &package.name == name) {
            println!("removed {name} = {version}");
            changes += 1;
        }
    }

    if changes == 0 {
        println!("update: nothing to update");
    }

    Ok(())
}

/// Registry package versions recorded in a lockfile, keyed by name.
fn registry_versions(path: Option<&std::path::Path>) -> Vec<(String, Version)> {
    let Some(path) = path else {
        return Vec::new();
    };

    let Ok(lockfile) = Lockfile::read(path) else {
        return Vec::new();
    };

    let mut versions = lockfile
        .packages
        .iter()
        .filter(|package| {
            package
                .source
                .as_deref()
                .is_some_and(|source| source.starts_with("registry+"))
        })
        .map(|package| (package.name.clone(), package.version.clone()))
        .collect::<Vec<_>>();

    versions.sort();
    versions.dedup();
    versions
}

/// Bumps only the named packages inside the existing lockfile.
///
/// Manifest requirements decide compatibility; all other entries keep their
/// versions, so this stays cheap and does not re-resolve unrelated packages.
fn update_specs(
    workspace: &Workspace,
    config: &PkgConfig,
    offline: bool,
    specs: &[String],
) -> Result<(), String> {
    let Some(lockfile_path) = workspace.lockfile_path() else {
        return Err(format!(
            "no lockfile found in `{}`; run `openbuild fetch` first",
            workspace.root.display()
        ));
    };

    let mut lockfile = Lockfile::read(&lockfile_path).map_err(|error| error.to_string())?;

    let index = SparseIndex::new(config, Box::new(UreqTransport::new()), offline)
        .map_err(|error| error.to_string())?;

    let msrv = workspace
        .package
        .rust_version
        .as_deref()
        .and_then(parse_partial_version);

    let mut updated = 0;
    for spec in specs {
        let requirement = manifest_requirement(workspace, spec).ok_or_else(|| {
            format!(
                "`{spec}` is not declared as a registry dependency of any workspace member; \
                 add it with `openbuild add {spec}` first"
            )
        })?;

        let Some((position, entry)) = lockfile_entry(&lockfile, spec) else {
            return Err(format!("`{spec}` is not recorded in the lockfile"));
        };

        let target = pick_latest(&index, spec, &requirement, msrv.as_ref())?;

        if entry.version == target.version {
            println!("unchanged {spec} = {}", entry.version);
            continue;
        }

        let old = entry.version.clone();

        // Replace in place and rewrite the version pins of dependents.
        for package in &mut lockfile.packages {
            for dependency in &mut package.dependencies {
                *dependency = rewrite_version(dependency, spec, &target.version);
            }
        }

        lockfile.packages[position] = LockedPackage {
            checksum: Some(target.checksum.clone()),
            version: target.version.clone(),
            ..entry
        };

        println!("updated {spec} {old} -> {}", target.version);
        updated += 1;
    }

    if updated == 0 {
        println!("update: nothing to update");
        return Ok(());
    }

    lockfile
        .write(&lockfile_path)
        .map_err(|error| error.to_string())?;
    println!("wrote {}", lockfile_path.display());

    Ok(())
}

/// Finds the lockfile entry of a registry package.
fn lockfile_entry(lockfile: &Lockfile, name: &str) -> Option<(usize, LockedPackage)> {
    let position = lockfile
        .packages
        .iter()
        .position(|package| package.name == name && package.source.is_some())?;

    Some((position, lockfile.packages[position].clone()))
}

/// Version requirement a manifest declares for `name`, searching members and
/// `workspace.dependencies`. Version-less declarations count as `*`.
fn manifest_requirement(workspace: &Workspace, name: &str) -> Option<VersionReq> {
    for package in &workspace.packages {
        for dependency in &package.dependencies {
            if dependency.package_name() == name {
                return registry_requirement(&dependency.source);
            }
        }
    }

    let dependency = workspace.dependencies.get(name)?;
    registry_requirement(&dependency.source)
}

/// The requirement of a registry source, if the source is registry-based.
fn registry_requirement(source: &DependencySource) -> Option<VersionReq> {
    match source {
        DependencySource::Registry { req, .. } => Some(req.clone()),
        _ => None,
    }
}

/// Rewrites `name <old-version>` (and its optional `(source)` suffix) inside a
/// lockfile dependency string.
fn rewrite_version(dependency: &str, name: &str, version: &Version) -> String {
    let rest = match dependency.split_once(' ') {
        Some((candidate, rest)) if candidate == name => rest,
        _ => return dependency.to_owned(),
    };

    match rest.split_once(' ') {
        Some((_, source)) => format!("{name} {version} {source}"),
        None => format!("{name} {version}"),
    }
}

fn parse_args(args: &[String]) -> Result<UpdateOptions, String> {
    let mut options = UpdateOptions {
        manifest_path: PathBuf::from("."),
        specs: Vec::new(),
        target: None,
        offline: false,
    };
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => options.manifest_path = PathBuf::from(next_value(&mut iter, arg)?),
            "--target" => options.target = Some(next_value(&mut iter, arg)?.to_owned()),
            "--offline" => options.offline = true,
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(format!("unrecognized argument `{other}`"));
            }
            _ => options.specs.push(arg.clone()),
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
    use semver::Version;

    use super::rewrite_version;

    #[test]
    fn rewrites_dependency_strings() {
        let version = Version::new(2, 0, 0);

        assert_eq!(
            rewrite_version("serde 1.0.200", "serde", &version.clone()),
            "serde 2.0.0"
        );
        assert_eq!(
            rewrite_version(
                "serde 1.0.200 (registry+https://github.com/rust-lang/crates.io-index)",
                "serde",
                &version.clone()
            ),
            "serde 2.0.0 (registry+https://github.com/rust-lang/crates.io-index)"
        );
        assert_eq!(
            rewrite_version("anyhow 1.0.0", "serde", &version),
            "anyhow 1.0.0"
        );
    }
}
