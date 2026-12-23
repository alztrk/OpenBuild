//! Registry resolution with the PubGrub algorithm.
//!
//! The resolver works purely against a [`PackageIndex`], so it runs without
//! touching the network when a fixture or in-memory index is supplied. It is
//! MSRV aware: when [`RegistryOptions::rust_version`] is set, versions whose
//! declared `rust-version` is newer are only chosen as a last resort.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::rc::Rc;

use openbuild_manifest::DependencyKind;
use openbuild_pkg::{IndexVersion, PackageIndex};
use pubgrub::{
    DefaultStringReporter, Dependencies, DependencyProvider, Map, PackageResolutionStatistics,
    PubGrubError, Ranges, Reporter,
};
use semver::{Comparator, Op, Version, VersionReq};

use crate::error::ResolveError;
use crate::platform::Platform;

/// Name of the synthetic package that aggregates the workspace requirements.
/// Crate names cannot contain `$`, so it never collides with a real package.
const ROOT: &str = "$root";

/// A direct registry requirement of the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryRequirement {
    /// Crate name.
    pub name: String,
    /// Accepted versions.
    pub req: VersionReq,
}

impl RegistryRequirement {
    /// Creates a requirement.
    #[must_use]
    pub fn new(name: impl Into<String>, req: VersionReq) -> Self {
        Self {
            name: name.into(),
            req,
        }
    }
}

/// Options controlling registry resolution.
#[derive(Debug, Clone)]
pub struct RegistryOptions {
    /// Target platform used to filter target-specific dependencies.
    pub platform: Platform,
    /// MSRV of the workspace, if declared. Versions needing a newer compiler
    /// are only selected when nothing else satisfies the requirements.
    pub rust_version: Option<Version>,
}

impl RegistryOptions {
    /// Creates options for `platform`.
    #[must_use]
    pub fn new(platform: Platform) -> Self {
        Self {
            platform,
            rust_version: None,
        }
    }

    /// Sets the workspace's MSRV.
    #[must_use]
    pub fn with_rust_version(mut self, rust_version: Version) -> Self {
        self.rust_version = Some(rust_version);
        self
    }
}

/// A package selected by registry resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryPackage {
    /// Crate name.
    pub name: String,
    /// Selected version.
    pub version: Version,
    /// SHA-256 of the `.crate` archive, from the index.
    pub checksum: Option<String>,
    /// Lockfile-style dependency entries (`name version`).
    pub dependencies: Vec<String>,
}

/// Outcome of registry resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegistryResolution {
    /// Selected packages, sorted by name.
    pub packages: Vec<RegistryPackage>,
}

impl RegistryResolution {
    /// Looks up the selected version of a crate.
    #[must_use]
    pub fn version(&self, name: &str) -> Option<&Version> {
        self.packages
            .iter()
            .find(|package| package.name == name)
            .map(|package| &package.version)
    }
}

/// Resolves `requirements` against `index`.
///
/// # Errors
///
/// Returns [`ResolveError::Unsatisfiable`] with a PubGrub explanation when no
/// set of versions satisfies the requirements, and [`ResolveError::Package`]
/// when the index cannot be queried.
pub fn resolve_registry(
    index: &dyn PackageIndex,
    requirements: &[RegistryRequirement],
    options: &RegistryOptions,
) -> Result<RegistryResolution, ResolveError> {
    let provider = IndexProvider::new(index, requirements, options);

    let selected =
        pubgrub::resolve(&provider, ROOT.to_owned(), Version::new(0, 0, 0)).map_err(|error| {
            match error {
                PubGrubError::NoSolution(tree) => ResolveError::Unsatisfiable {
                    report: DefaultStringReporter::report(&tree),
                },
                PubGrubError::ErrorRetrievingDependencies { source, .. }
                | PubGrubError::ErrorChoosingVersion { source, .. }
                | PubGrubError::ErrorInShouldCancel(source) => source,
            }
        })?;

    let edges = provider.edges.take();

    let mut packages: Vec<RegistryPackage> = selected
        .iter()
        .filter(|(name, _)| name.as_str() != ROOT)
        .map(|(name, version)| {
            let checksum = provider.versions(name).ok().and_then(|versions| {
                versions.as_ref().as_ref().and_then(|versions| {
                    versions
                        .iter()
                        .find(|entry| &entry.version == version)
                        .and_then(|entry| {
                            (!entry.checksum.is_empty()).then(|| entry.checksum.clone())
                        })
                })
            });

            let mut dependencies: Vec<String> = edges
                .get(&(name.clone(), version.clone()))
                .map(|names| {
                    names
                        .iter()
                        .filter_map(|dependency| {
                            selected
                                .get(dependency)
                                .map(|version| format!("{dependency} {version}"))
                        })
                        .collect()
                })
                .unwrap_or_default();
            dependencies.sort();

            RegistryPackage {
                name: name.clone(),
                version: version.clone(),
                checksum,
                dependencies,
            }
        })
        .collect();

    packages.sort_by(|left, right| (&left.name, &left.version).cmp(&(&right.name, &right.version)));

    Ok(RegistryResolution { packages })
}

struct IndexProvider<'a> {
    index: &'a dyn PackageIndex,
    requirements: &'a [RegistryRequirement],
    rust_version: Option<Version>,
    platform: Platform,
    host: Platform,
    cache: RefCell<BTreeMap<String, Rc<Option<Vec<IndexVersion>>>>>,
    edges: RefCell<BTreeMap<(String, Version), std::collections::BTreeSet<String>>>,
}

impl<'a> IndexProvider<'a> {
    fn new(
        index: &'a dyn PackageIndex,
        requirements: &'a [RegistryRequirement],
        options: &RegistryOptions,
    ) -> Self {
        Self {
            index,
            requirements,
            rust_version: options.rust_version.clone(),
            platform: options.platform.clone(),
            host: Platform::host(),
            cache: RefCell::new(BTreeMap::new()),
            edges: RefCell::new(BTreeMap::new()),
        }
    }

    fn versions(&self, name: &str) -> Result<Rc<Option<Vec<IndexVersion>>>, ResolveError> {
        if let Some(entry) = self.cache.borrow().get(name) {
            return Ok(Rc::clone(entry));
        }

        let entry = Rc::new(self.index.versions(name)?);
        self.cache
            .borrow_mut()
            .insert(name.to_owned(), Rc::clone(&entry));

        Ok(entry)
    }

    fn msrv_ok(&self, version: &IndexVersion) -> bool {
        match (&self.rust_version, &version.rust_version) {
            (Some(msrv), Some(required)) => required <= msrv,
            _ => true,
        }
    }
}

impl DependencyProvider for IndexProvider<'_> {
    type P = String;
    type V = Version;
    type VS = Ranges<Version>;
    type Priority = Reverse<usize>;
    type M = String;
    type Err = ResolveError;

    fn prioritize(
        &self,
        package: &Self::P,
        range: &Self::VS,
        _package_conflicts_counts: &PackageResolutionStatistics,
    ) -> Self::Priority {
        let count = self
            .versions(package)
            .ok()
            .and_then(|versions| {
                versions.as_ref().as_ref().map(|versions| {
                    versions
                        .iter()
                        .filter(|entry| range.contains(&entry.version))
                        .count()
                })
            })
            .unwrap_or(0);

        // Fewer candidates first: they constrain the solution the most.
        Reverse(count)
    }

    fn choose_version(
        &self,
        package: &Self::P,
        range: &Self::VS,
    ) -> Result<Option<Self::V>, Self::Err> {
        if package == ROOT {
            return Ok(Some(Version::new(0, 0, 0)));
        }

        let versions = self.versions(package)?;
        let Some(versions) = versions.as_ref() else {
            return Ok(None);
        };

        let mut matching: Vec<&IndexVersion> = versions
            .iter()
            .filter(|entry| !entry.yanked && range.contains(&entry.version))
            .collect();
        matching.sort_by(|left, right| right.version.cmp(&left.version));

        let chosen = matching
            .iter()
            .find(|entry| self.msrv_ok(entry))
            .or_else(|| matching.first());

        Ok(chosen.map(|entry| entry.version.clone()))
    }

    fn get_dependencies(
        &self,
        package: &Self::P,
        version: &Self::V,
    ) -> Result<Dependencies<Self::P, Self::VS, Self::M>, Self::Err> {
        if package == ROOT {
            let mut constraints: Map<String, Ranges<Version>> = Map::default();

            for requirement in self.requirements {
                let ranges = ranges_from_req(&requirement.req);
                let merged = constraints
                    .get(&requirement.name)
                    .map_or_else(|| ranges.clone(), |existing| existing.intersection(&ranges));
                constraints.insert(requirement.name.clone(), merged);
            }

            return Ok(Dependencies::Available(constraints));
        }

        let versions = self.versions(package)?;
        let Some(entry) = versions
            .as_ref()
            .as_ref()
            .and_then(|versions| versions.iter().find(|entry| &entry.version == version))
        else {
            return Ok(Dependencies::Unavailable(format!(
                "no index entry for {package} v{version}"
            )));
        };

        let enabled = activated_optional_dependencies(entry);
        let mut constraints: Map<String, Ranges<Version>> = Map::default();
        let mut edges = std::collections::BTreeSet::new();

        for dependency in &entry.dependencies {
            if dependency.kind == DependencyKind::Dev {
                continue;
            }

            if dependency.optional && !enabled.contains(&dependency.name) {
                continue;
            }

            if let Some(target) = &dependency.target {
                let platform = if dependency.kind == DependencyKind::Build {
                    &self.host
                } else {
                    &self.platform
                };

                if !platform.applies(target)? {
                    continue;
                }
            }

            let name = dependency.package_name().to_owned();
            let ranges = ranges_from_req(&dependency.req);
            let merged = constraints
                .get(&name)
                .map_or_else(|| ranges.clone(), |existing| existing.intersection(&ranges));
            constraints.insert(name.clone(), merged);
            edges.insert(name);
        }

        self.edges
            .borrow_mut()
            .insert((package.clone(), version.clone()), edges);

        Ok(Dependencies::Available(constraints))
    }
}

/// Optional dependencies activated by the crate's default feature set.
///
/// This handles the `dep:name`, `name/feature`, `name?/feature` and implicit
/// feature forms. Features requested on dependencies are not propagated by the
/// Phase 1B resolver; only default features participate.
fn activated_optional_dependencies(entry: &IndexVersion) -> std::collections::BTreeSet<String> {
    let mut enabled = std::collections::BTreeSet::new();
    let mut expanded = std::collections::BTreeSet::new();
    let mut queue: Vec<String> = vec!["default".to_owned()];

    while let Some(item) = queue.pop() {
        if let Some(dependency) = item.strip_prefix("dep:") {
            enabled.insert(dependency.to_owned());
            continue;
        }

        if let Some((dependency, _feature)) = item.split_once('/') {
            let (dependency, weak) = dependency
                .strip_suffix('?')
                .map_or((dependency, false), |name| (name, true));

            if !weak || enabled.contains(dependency) {
                enabled.insert(dependency.to_owned());
            }

            continue;
        }

        if !expanded.insert(item.clone()) {
            continue;
        }

        if let Some(entries) = entry.features.get(&item) {
            queue.extend(entries.iter().cloned());
        } else {
            // Implicit feature: an optional dependency with this name.
            enabled.insert(item);
        }
    }

    enabled
}

/// Converts a Cargo version requirement into a set of versions.
#[must_use]
pub fn ranges_from_req(req: &VersionReq) -> Ranges<Version> {
    let mut ranges = Ranges::full();

    for comparator in &req.comparators {
        ranges = ranges.intersection(&ranges_from_comparator(comparator));
    }

    ranges
}

fn ranges_from_comparator(comparator: &Comparator) -> Ranges<Version> {
    let lower = Version::new(
        comparator.major,
        comparator.minor.unwrap_or(0),
        comparator.patch.unwrap_or(0),
    );

    match comparator.op {
        Op::Exact | Op::Wildcard => {
            if comparator.minor.is_none() {
                Ranges::between(
                    lower,
                    Version::new(comparator.major.saturating_add(1), 0, 0),
                )
            } else if comparator.patch.is_none() {
                Ranges::between(
                    lower,
                    Version::new(
                        comparator.major,
                        comparator.minor.unwrap_or(0).saturating_add(1),
                        0,
                    ),
                )
            } else {
                Ranges::singleton(lower)
            }
        }
        Op::Caret => {
            let upper = if comparator.major > 0 {
                Version::new(comparator.major.saturating_add(1), 0, 0)
            } else if comparator.minor.unwrap_or(0) > 0 {
                Version::new(0, comparator.minor.unwrap_or(0).saturating_add(1), 0)
            } else if comparator.patch.unwrap_or(0) > 0 {
                Version::new(0, 0, comparator.patch.unwrap_or(0).saturating_add(1))
            } else if comparator.minor.is_none() {
                Version::new(1, 0, 0)
            } else if comparator.patch.is_none() {
                Version::new(0, 1, 0)
            } else {
                Version::new(0, 0, 1)
            };

            Ranges::between(lower, upper)
        }
        Op::Tilde => {
            let upper = if comparator.minor.is_none() {
                Version::new(comparator.major.saturating_add(1), 0, 0)
            } else {
                Version::new(
                    comparator.major,
                    comparator.minor.unwrap_or(0).saturating_add(1),
                    0,
                )
            };

            Ranges::between(lower, upper)
        }
        Op::Greater => {
            if comparator.patch.is_some() {
                Ranges::strictly_higher_than(lower)
            } else if comparator.minor.is_some() {
                Ranges::higher_than(Version::new(
                    comparator.major,
                    comparator.minor.unwrap_or(0).saturating_add(1),
                    0,
                ))
            } else {
                Ranges::higher_than(Version::new(comparator.major.saturating_add(1), 0, 0))
            }
        }
        Op::GreaterEq => Ranges::higher_than(lower),
        Op::Less => Ranges::strictly_lower_than(lower),
        Op::LessEq => {
            if comparator.patch.is_some() {
                Ranges::lower_than(lower)
            } else if comparator.minor.is_some() {
                Ranges::strictly_lower_than(Version::new(
                    comparator.major,
                    comparator.minor.unwrap_or(0).saturating_add(1),
                    0,
                ))
            } else {
                Ranges::strictly_lower_than(Version::new(comparator.major.saturating_add(1), 0, 0))
            }
        }
        // `Op` is non-exhaustive; unknown operators accept everything rather
        // than silently dropping a requirement.
        _ => Ranges::full(),
    }
}

#[cfg(test)]
mod tests {
    use openbuild_pkg::{IndexDependency, IndexVersion, MemoryIndex};
    use semver::{Version, VersionReq};

    use super::{
        RegistryOptions, RegistryRequirement, activated_optional_dependencies, ranges_from_req,
        resolve_registry,
    };
    use crate::platform::Platform;

    fn entry(name: &str, version: &str, dependencies: Vec<IndexDependency>) -> IndexVersion {
        IndexVersion {
            name: name.to_owned(),
            version: Version::parse(version).expect("valid version"),
            checksum: format!("{version:0>64}").replace('.', "0"),
            yanked: false,
            rust_version: None,
            dependencies,
            features: std::collections::BTreeMap::new(),
        }
    }

    fn dependency(name: &str, req: &str) -> IndexDependency {
        IndexDependency {
            name: name.to_owned(),
            package: None,
            req: VersionReq::parse(req).expect("valid req"),
            kind: openbuild_manifest::DependencyKind::Normal,
            optional: false,
            default_features: true,
            features: Vec::new(),
            target: None,
        }
    }

    fn options() -> RegistryOptions {
        RegistryOptions::new(Platform::from_triple("x86_64-unknown-linux-gnu").expect("triple"))
    }

    fn requirement(name: &str, req: &str) -> RegistryRequirement {
        RegistryRequirement::new(name, VersionReq::parse(req).expect("valid req"))
    }

    #[test]
    fn selects_the_highest_compatible_version() {
        let mut index = MemoryIndex::new();
        index.insert(entry("app", "0.1.0", Vec::new()));
        index.insert(entry("serde", "1.0.0", Vec::new()));
        index.insert(entry("serde", "1.0.5", Vec::new()));
        index.insert(entry("serde", "2.0.0", Vec::new()));

        let resolution = resolve_registry(
            &index,
            &[requirement("app", "=0.1.0"), requirement("serde", "^1")],
            &options(),
        )
        .expect("resolves");

        assert_eq!(
            resolution.version("serde"),
            Some(&Version::new(1, 0, 5)),
            "2.0.0 is outside ^1"
        );
    }

    #[test]
    fn resolves_transitive_dependencies() {
        let mut index = MemoryIndex::new();
        index.insert(entry("app", "0.1.0", vec![dependency("middle", "^1")]));
        index.insert(entry("middle", "1.2.0", vec![dependency("leaf", "~2.1")]));
        index.insert(entry("leaf", "2.1.0", Vec::new()));
        index.insert(entry("leaf", "2.1.4", Vec::new()));
        index.insert(entry("leaf", "2.2.0", Vec::new()));

        let resolution =
            resolve_registry(&index, &[requirement("app", "^0.1")], &options()).expect("resolves");

        let names: Vec<&str> = resolution
            .packages
            .iter()
            .map(|package| package.name.as_str())
            .collect();
        assert_eq!(names, ["app", "leaf", "middle"]);
        assert_eq!(resolution.version("leaf"), Some(&Version::new(2, 1, 4)));

        let middle = resolution
            .packages
            .iter()
            .find(|package| package.name == "middle")
            .expect("middle resolved");
        assert_eq!(middle.dependencies, ["leaf 2.1.4"]);
    }

    #[test]
    fn reports_pubgrub_conflicts() {
        let mut index = MemoryIndex::new();
        index.insert(entry("app", "1.0.0", vec![dependency("core", "^1")]));
        index.insert(entry("core", "1.0.0", Vec::new()));
        index.insert(entry("tool", "1.0.0", vec![dependency("core", "^2")]));
        index.insert(entry("core", "2.0.0", Vec::new()));

        let error = resolve_registry(
            &index,
            &[requirement("app", "^1"), requirement("tool", "^1")],
            &options(),
        )
        .expect_err("conflict");

        let message = error.to_string();
        assert!(
            message.contains("core"),
            "report names the conflict: {message}"
        );
        assert!(
            message.contains("1.0.0") && message.contains("2.0.0"),
            "report shows both ranges: {message}"
        );
    }

    #[test]
    fn prefers_versions_compatible_with_the_msrv() {
        let mut index = MemoryIndex::new();
        index.insert(entry("app", "0.1.0", vec![dependency("new", "^1")]));
        let mut modern = entry("new", "1.1.0", Vec::new());
        modern.rust_version = Some(Version::new(1, 90, 0));
        index.insert(modern);
        index.insert(entry("new", "1.0.0", Vec::new()));

        let resolution =
            resolve_registry(&index, &[requirement("app", "^0.1")], &options()).expect("resolves");
        assert_eq!(
            resolution.version("new"),
            Some(&Version::new(1, 1, 0)),
            "without an MSRV the newest version wins"
        );

        let msrv = options().with_rust_version(Version::new(1, 85, 0));
        let resolution =
            resolve_registry(&index, &[requirement("app", "^0.1")], &msrv).expect("resolves");
        assert_eq!(resolution.version("new"), Some(&Version::new(1, 0, 0)));
    }

    #[test]
    fn converts_semver_requirements_to_ranges() {
        let cases = [
            ("^1.2.3", "1.2.3", "2.0.0", false),
            ("^0.2.3", "0.2.3", "0.3.0", false),
            ("^0.0.3", "0.0.3", "0.0.4", false),
            ("~1.2.3", "1.2.3", "1.3.0", false),
            (">=1.2, <1.5", "1.2.0", "1.5.0", false),
            ("=1.2.3", "1.2.3", "1.2.4", false),
            ("1.*", "1.0.0", "2.0.0", false),
            (">1.2", "1.3.0", "1.2.9", false),
            ("<=1.2", "0.0.0", "1.3.0", false),
        ];

        for (req, inside, outside, _) in cases {
            let ranges = ranges_from_req(&VersionReq::parse(req).expect("valid req"));

            assert!(
                ranges.contains(&Version::parse(inside).expect("version")),
                "{inside} should satisfy {req}"
            );
            assert!(
                !ranges.contains(&Version::parse(outside).expect("version")),
                "{outside} should not satisfy {req}"
            );
        }
    }

    #[test]
    fn activates_optional_dependencies_through_features() {
        let mut entry = entry("app", "0.1.0", Vec::new());
        entry.features.insert(
            "default".to_owned(),
            vec!["dep:json".to_owned(), "extra".to_owned()],
        );
        entry
            .features
            .insert("extra".to_owned(), vec!["toml/parse".to_owned()]);

        let enabled = activated_optional_dependencies(&entry);

        assert!(enabled.contains("json"));
        assert!(enabled.contains("toml"));
        assert!(!enabled.contains("unused"));
    }
}
