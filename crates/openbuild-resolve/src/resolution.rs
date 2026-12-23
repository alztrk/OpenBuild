//! Workspace resolution: local packages, feature unification and the
//! lockfile-backed dependency graph.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use openbuild_manifest::{DependencyKind, DependencySource, LockedPackage, Package, Workspace};
use semver::Version;

use crate::error::ResolveError;
use crate::features::{NodeKey, NodeState, resolve_features};
use crate::graph::LockGraph;
use crate::platform::Platform;

/// Identity of a package in a resolution.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageKey {
    /// Package name.
    pub name: String,
    /// Package version; `None` when the package could not be resolved yet.
    pub version: Option<Version>,
    /// Source URL when the package comes from a registry or Git.
    pub source: Option<String>,
}

impl PackageKey {
    /// Identity of a local package.
    pub(crate) fn local(package: &Package) -> Self {
        Self {
            name: package.name.clone(),
            version: Some(package.version.clone()),
            source: None,
        }
    }

    /// Identity of a package locked in the lockfile.
    pub(crate) fn from_locked(package: &LockedPackage) -> Self {
        Self {
            name: package.name.clone(),
            version: Some(package.version.clone()),
            source: package.source.clone(),
        }
    }
}

impl fmt::Display for PackageKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.version {
            Some(version) => write!(formatter, "{} v{version}", self.name),
            None => write!(formatter, "{} (unresolved)", self.name),
        }
    }
}

/// A resolved package node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedPackage {
    /// Enabled features.
    pub features: BTreeSet<String>,
    /// Resolved dependencies.
    pub dependencies: BTreeSet<PackageKey>,
}

/// A fully resolved dependency graph.
#[derive(Debug, Clone, Default)]
pub struct Resolution {
    /// Resolved packages.
    pub packages: BTreeMap<PackageKey, ResolvedPackage>,
    /// Root packages (the workspace members).
    pub roots: Vec<PackageKey>,
}

impl Resolution {
    /// Returns packages that appear with more than one version, keyed by name.
    #[must_use]
    pub fn duplicates(&self) -> BTreeMap<String, Vec<Version>> {
        let mut versions: BTreeMap<String, BTreeSet<Version>> = BTreeMap::new();

        for key in self.packages.keys() {
            if let Some(version) = &key.version {
                versions
                    .entry(key.name.clone())
                    .or_default()
                    .insert(version.clone());
            }
        }

        versions
            .into_iter()
            .filter(|(_, versions)| versions.len() > 1)
            .map(|(name, versions)| (name, versions.into_iter().collect()))
            .collect()
    }

    /// Maps each package to the packages that depend on it.
    #[must_use]
    pub fn reverse_dependencies(&self) -> BTreeMap<PackageKey, BTreeSet<PackageKey>> {
        let mut reverse: BTreeMap<PackageKey, BTreeSet<PackageKey>> = BTreeMap::new();

        for (key, package) in &self.packages {
            reverse.entry(key.clone()).or_default();

            for dependency in &package.dependencies {
                reverse
                    .entry(dependency.clone())
                    .or_default()
                    .insert(key.clone());
            }
        }

        reverse
    }
}

/// Resolves a workspace into a package graph.
///
/// Local packages (workspace members and their path dependencies) are feature
/// unified; registry and Git packages are taken from the lockfile when one is
/// present.
pub fn resolve(workspace: &Workspace, platform: &Platform) -> Result<Resolution, ResolveError> {
    let local = LocalPackages::collect(workspace)?;

    detect_cycles(&local, platform)?;

    let locked = match workspace.load_lockfile()? {
        Some(lockfile) => LockGraph::from_lockfile(&lockfile)?,
        None => LockGraph::default(),
    };

    let roots: Vec<PackageKey> = workspace.packages.iter().map(PackageKey::local).collect();

    let states = resolve_features(
        &local.packages,
        &local.by_root,
        &locked,
        &roots,
        platform,
        workspace.resolver,
    )?;

    Ok(assemble(roots, states, &locked))
}

/// All local packages reachable from the workspace members.
#[derive(Debug, Default)]
pub(crate) struct LocalPackages {
    /// Packages keyed by identity.
    pub(crate) packages: BTreeMap<PackageKey, Package>,
    /// Normalized package roots mapped to their identity.
    pub(crate) by_root: BTreeMap<PathBuf, PackageKey>,
}

impl LocalPackages {
    /// Collects workspace members and every path dependency they reach.
    pub(crate) fn collect(workspace: &Workspace) -> Result<Self, ResolveError> {
        let mut local = Self::default();

        // Register every member root first so path dependencies between
        // members never hit the filesystem.
        for package in &workspace.packages {
            local
                .by_root
                .insert(normalize_path(&package.root), PackageKey::local(package));
        }

        let mut pending: Vec<Package> = workspace.packages.clone();

        while let Some(package) = pending.pop() {
            let key = PackageKey::local(&package);

            if let Some(existing) = local.packages.get(&key) {
                if normalize_path(&existing.root) != normalize_path(&package.root) {
                    return Err(ResolveError::DuplicatePackage {
                        package: key.name.clone(),
                        version: key
                            .version
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_default(),
                        first: existing.root.clone(),
                        second: package.root.clone(),
                    });
                }

                continue;
            }

            for dependency in &package.dependencies {
                if let DependencySource::Path { path } = &dependency.source {
                    let dir = normalize_path(&package.root.join(path));

                    if !local.by_root.contains_key(&dir) {
                        let loaded = openbuild_manifest::load_package(&dir)?;
                        local
                            .by_root
                            .insert(normalize_path(&loaded.root), PackageKey::local(&loaded));
                        pending.push(loaded);
                    }
                }
            }

            local.packages.insert(key, package);
        }

        Ok(local)
    }
}

/// Lexically normalizes a path (resolving `.` and `..` without touching the
/// filesystem). Leading `..` components of relative paths are preserved.
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                _ if normalized.has_root() => {}
                _ => normalized.push(".."),
            },
            other => normalized.push(other),
        }
    }

    normalized
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Visiting,
    Done,
}

fn detect_cycles(local: &LocalPackages, platform: &Platform) -> Result<(), ResolveError> {
    let host = Platform::host();
    let mut marks: BTreeMap<PackageKey, Mark> = BTreeMap::new();
    let mut stack: Vec<PackageKey> = Vec::new();

    for key in local.packages.keys() {
        visit(key, local, &mut marks, &mut stack, platform, &host)?;
    }

    Ok(())
}

fn visit(
    key: &PackageKey,
    local: &LocalPackages,
    marks: &mut BTreeMap<PackageKey, Mark>,
    stack: &mut Vec<PackageKey>,
    target: &Platform,
    host: &Platform,
) -> Result<(), ResolveError> {
    match marks.get(key) {
        Some(Mark::Done) => return Ok(()),
        Some(Mark::Visiting) => {
            let start = stack.iter().position(|entry| entry == key).unwrap_or(0);
            let mut chain: Vec<String> = stack[start..].iter().map(ToString::to_string).collect();
            chain.push(key.to_string());

            return Err(ResolveError::Cycle {
                chain: chain.join(" -> "),
            });
        }
        None => {}
    }

    marks.insert(key.clone(), Mark::Visiting);
    stack.push(key.clone());

    let Some(package) = local.packages.get(key) else {
        stack.pop();
        return Ok(());
    };

    let dependencies = package.dependencies.clone();
    let package_root = package.root.clone();

    for dependency in &dependencies {
        // Cycles through dev-dependencies are legal.
        if dependency.kind == DependencyKind::Dev {
            continue;
        }

        let platform = if dependency.kind == DependencyKind::Build {
            host
        } else {
            target
        };

        if let Some(target_key) = dependency.target.as_deref() {
            if !platform.applies(target_key)? {
                continue;
            }
        }

        if let DependencySource::Path { path } = &dependency.source {
            let dir = normalize_path(&package_root.join(path));

            if let Some(dependency_key) = local.by_root.get(&dir) {
                visit(dependency_key, local, marks, stack, target, host)?;
            }
        }
    }

    stack.pop();
    marks.insert(key.clone(), Mark::Done);

    Ok(())
}

fn assemble(
    roots: Vec<PackageKey>,
    states: BTreeMap<NodeKey, NodeState>,
    locked: &LockGraph,
) -> Resolution {
    let mut packages: BTreeMap<PackageKey, ResolvedPackage> = BTreeMap::new();

    for (node, state) in states {
        let entry = packages.entry(node.package).or_default();
        entry.features.extend(state.features);
        entry
            .dependencies
            .extend(state.edges.into_iter().map(|dependency| dependency.package));
    }

    let mut queue: VecDeque<PackageKey> = packages.keys().cloned().collect();

    while let Some(key) = queue.pop_front() {
        let Some(lock_node) = locked.get(&key) else {
            continue;
        };

        for dependency in &lock_node.dependencies {
            let is_new = !packages.contains_key(dependency);
            packages
                .entry(key.clone())
                .or_default()
                .dependencies
                .insert(dependency.clone());

            if is_new {
                packages.entry(dependency.clone()).or_default();
                queue.push_back(dependency.clone());
            }
        }
    }

    Resolution { packages, roots }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use openbuild_manifest::{
        Dependency, DependencySource, Package, PackageMetadata, Resolver, Workspace,
    };
    use semver::Version;

    use crate::error::ResolveError;
    use crate::platform::Platform;

    use super::{PackageKey, Resolution, ResolvedPackage, resolve};

    fn package(name: &str) -> Package {
        let mut package = Package::new(name, Version::new(0, 1, 0));
        package.root = PathBuf::from(name);
        package.manifest_path = PathBuf::from(name).join("Cargo.toml");

        package
    }

    fn path_dependency(name: &str, path: &str) -> Dependency {
        Dependency {
            name: name.to_owned(),
            package: None,
            source: DependencySource::Path {
                path: PathBuf::from(path),
            },
            kind: openbuild_manifest::DependencyKind::Normal,
            target: None,
            features: Vec::new(),
            default_features: true,
            optional: false,
        }
    }

    fn workspace(packages: Vec<Package>, resolver: Resolver) -> Workspace {
        Workspace {
            root: PathBuf::from("."),
            manifest_path: PathBuf::from("Cargo.toml"),
            resolver,
            packages,
            default_members: Vec::new(),
            exclude: Vec::new(),
            dependencies: BTreeMap::new(),
            package: PackageMetadata::default(),
            profiles: BTreeMap::new(),
        }
    }

    fn linux() -> Platform {
        Platform::from_triple("x86_64-unknown-linux-gnu").expect("known triple")
    }

    #[test]
    fn detects_path_dependency_cycles() {
        let mut first = package("first");
        first
            .dependencies
            .push(path_dependency("second", "../second"));
        let mut second = package("second");
        second
            .dependencies
            .push(path_dependency("first", "../first"));

        let error = resolve(&workspace(vec![first, second], Resolver::V3), &linux())
            .expect_err("cycle is rejected");

        match error {
            ResolveError::Cycle { chain } => {
                assert!(chain.contains("first"), "chain: {chain}");
                assert!(chain.contains("second"), "chain: {chain}");
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn reports_duplicate_versions() {
        let low = PackageKey {
            name: "serde".to_owned(),
            version: Some(Version::new(1, 0, 1)),
            source: None,
        };
        let high = PackageKey {
            name: "serde".to_owned(),
            version: Some(Version::new(2, 0, 0)),
            source: None,
        };
        let single = PackageKey {
            name: "once".to_owned(),
            version: Some(Version::new(1, 0, 0)),
            source: None,
        };

        let mut packages = BTreeMap::new();
        for key in [low, high, single] {
            packages.insert(key, ResolvedPackage::default());
        }

        let resolution = Resolution {
            packages,
            roots: Vec::new(),
        };
        let duplicates = resolution.duplicates();

        assert_eq!(duplicates.len(), 1);
        assert_eq!(
            duplicates.get("serde").expect("serde is duplicated"),
            &vec![Version::new(1, 0, 1), Version::new(2, 0, 0)]
        );
    }

    #[test]
    fn selects_the_declared_path_dependency() {
        let mut app = package("app");
        app.dependencies.push(path_dependency("core", "../core"));
        let core = package("core");

        let resolution =
            resolve(&workspace(vec![app, core], Resolver::V3), &linux()).expect("resolves");

        assert_eq!(resolution.roots.len(), 2);
        let app_key = resolution
            .roots
            .iter()
            .find(|key| key.name == "app")
            .expect("app root");
        let core_key = resolution
            .roots
            .iter()
            .find(|key| key.name == "core")
            .expect("core root");

        let app_node = &resolution.packages[app_key];
        assert!(app_node.dependencies.contains(core_key));
    }
}
