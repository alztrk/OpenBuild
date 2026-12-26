//! Shared registry resolution and lockfile writing for `fetch`, `add` and
//! `remove`.

use openbuild_manifest::Workspace;
use openbuild_pkg::{
    CrateDownload, IndexVersion, PackageIndex, PkgConfig, SparseIndex, UreqTransport,
    parse_partial_version,
};
use openbuild_resolve::{
    Platform, RegistryOptions, compose_lockfile, registry_requirements, resolve, resolve_registry,
};
use semver::{Version, VersionReq};

/// Resolves the workspace's registry dependencies against the sparse index and
/// (re)writes `openbuild.lock` next to the workspace manifest.
///
/// Returns every resolved registry package, including its checksum.
pub(crate) fn resolve_and_write_lockfile(
    workspace: &Workspace,
    platform: &Platform,
    config: &PkgConfig,
    offline: bool,
) -> Result<Vec<CrateDownload>, String> {
    let requirements =
        registry_requirements(workspace, platform).map_err(|error| error.to_string())?;

    let index = SparseIndex::new(config, Box::new(UreqTransport::new()), offline)
        .map_err(|error| error.to_string())?;

    let mut options = RegistryOptions::new(platform.clone());
    if workspace.resolver.msrv_aware()
        && let Some(msrv) = workspace
            .package
            .rust_version
            .as_deref()
            .and_then(parse_partial_version)
    {
        options = options.with_rust_version(msrv);
    }

    let resolution =
        resolve_registry(&index, &requirements, &options).map_err(|error| error.to_string())?;

    if !resolution.packages.is_empty() {
        let local = resolve(workspace, platform).map_err(|error| error.to_string())?;
        let lockfile = compose_lockfile(&local, &resolution, &config.registry_source());
        let path = workspace.root.join("openbuild.lock");
        lockfile.write(&path).map_err(|error| error.to_string())?;
        println!("wrote {}", path.display());
    }

    resolution
        .packages
        .iter()
        .map(|package| {
            let checksum = package.checksum.clone().ok_or_else(|| {
                format!(
                    "`{} {}` has no checksum in the index",
                    package.name, package.version
                )
            })?;

            Ok(CrateDownload {
                name: package.name.clone(),
                version: package.version.clone(),
                checksum,
            })
        })
        .collect()
}

/// Builds the target platform from an optional `--target` triple.
/// Resolves a `--target` argument: a builtin triple, or a path to a
/// custom target-spec JSON file (`.json` suffix or existing file).
pub(crate) fn platform_from_args(target: Option<&str>) -> Result<Platform, String> {
    match target {
        Some(value) if is_spec_path(value) => {
            let path = std::path::Path::new(value);
            let contents = std::fs::read_to_string(path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            Platform::from_spec_json(&contents)
        }
        Some(triple) => Platform::from_triple(triple),
        None => Ok(Platform::host()),
    }
    .map_err(|error| error.to_string())
}

/// Whether a `--target` value names a target-spec JSON file.
#[allow(clippy::case_sensitive_file_extension_comparisons)] // spec paths are conventionally lowercase `.json`
fn is_spec_path(value: &str) -> bool {
    value.ends_with(".json") || std::path::Path::new(value).is_file()
}

/// Chooses the newest non-yanked index version of a crate that satisfies
/// `req` and the workspace MSRV.
pub(crate) fn pick_latest(
    index: &dyn PackageIndex,
    name: &str,
    req: &VersionReq,
    msrv: Option<&Version>,
) -> Result<IndexVersion, String> {
    let versions = index
        .versions(name)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("crate `{name}` was not found in the registry index"))?;

    versions
        .iter()
        .filter(|version| !version.yanked)
        .filter(|version| match (msrv, &version.rust_version) {
            (Some(msrv), Some(required)) => required <= msrv,
            _ => true,
        })
        .filter(|version| req.matches(&version.version))
        .max_by(|left, right| left.version.cmp(&right.version))
        .cloned()
        .ok_or_else(|| format!("crate `{name}` has no version compatible with `{req}`"))
}
