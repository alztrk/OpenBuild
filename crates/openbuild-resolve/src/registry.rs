//! Registry resolution with the PubGrub algorithm.
//!
//! The resolver works purely against a [`PackageIndex`], so it runs without
//! touching the network when a fixture or in-memory index is supplied. It is
//! MSRV aware: when [`RegistryOptions::rust_version`] is set, versions whose
//! declared `rust-version` is newer are only chosen as a last resort.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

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

/// Builds the solver's package identity for one requirement edge.
///
/// Cargo unifies versions that belong to the same semver compatibility class
/// (`^1.2` and `^1.5` pick a single `1.x`), but allows distinct `0.x` classes
/// to coexist as duplicates (`windows-sys` `^0.61` and `^0.101` side by
/// side). Encoding that class in the package id (`serde@1`,
/// `windows-sys@0.61`) keeps compatible requirements unified while letting
/// the solver choose more than one version of a crate when needed.
///
/// Versions of the same class always share exactly one id, because the class
/// is a pure function of the requirement's leading comparator.
fn package_id(name: &str, req: &VersionReq) -> String {
    let Some(comparator) = req.comparators.first() else {
        // `*` accepts everything; a single wildcard class per crate.
        return name.to_owned();
    };

    let minor = comparator.minor.unwrap_or(0);
    let patch = comparator.patch.unwrap_or(0);

    if comparator.major > 0 {
        format!("{name}@{major}", major = comparator.major)
    } else if minor > 0 {
        format!("{name}@0.{minor}")
    } else if patch > 0 {
        format!("{name}@0.0.{patch}")
    } else {
        name.to_owned()
    }
}

/// Base crate name of a solver package id.
fn package_base(id: &str) -> &str {
    id.split_once('@').map_or(id, |(base, _)| base)
}

/// A direct registry requirement of the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryRequirement {
    /// Crate name.
    pub name: String,
    /// Accepted versions.
    pub req: VersionReq,
    /// Features requested on the crate.
    pub features: Vec<String>,
    /// Whether the crate's default features are enabled.
    pub default_features: bool,
}

impl RegistryRequirement {
    /// Creates a requirement with default features enabled and none extra.
    #[must_use]
    pub fn new(name: impl Into<String>, req: VersionReq) -> Self {
        Self {
            name: name.into(),
            req,
            features: Vec::new(),
            default_features: true,
        }
    }

    /// Sets the requested features and default-feature flag.
    #[must_use]
    pub fn with_features(mut self, features: Vec<String>, default_features: bool) -> Self {
        self.features = features;
        self.default_features = default_features;
        self
    }
}

/// A requested dependency edge, as declared by one crate version.
#[derive(Debug, Clone, Default)]
struct EdgeRequest {
    /// Requirements declared for the dependency (intersected by PubGrub).
    reqs: Vec<VersionReq>,
    /// Features requested on the dependency.
    features: BTreeSet<String>,
    /// Whether the dependency's default features are enabled.
    default_features: bool,
}

impl EdgeRequest {
    fn merge(&mut self, dependency: &openbuild_pkg::IndexDependency) {
        self.reqs.push(dependency.req.clone());
        self.features.extend(dependency.features.iter().cloned());
        self.default_features |= dependency.default_features;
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

/// Maximum number of solve/propagate rounds before giving up.
const MAX_ROUNDS: usize = 128;

/// Activated dependency edges recorded by the provider.
type Edges = BTreeMap<(String, Version), BTreeMap<String, EdgeRequest>>;

/// Resolves `requirements` against `index`.
///
/// Optional dependencies activated by features are only known after a first
/// solve, so solving repeats until the requirement set stops growing. This
/// gives sound feature-aware version selection without complicating the
/// PubGrub package model.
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
    let mut requirements = requirements.to_vec();
    let cache: RefCell<BTreeMap<String, Option<Arc<[IndexVersion]>>>> =
        RefCell::new(BTreeMap::new());
    let prefetched: RefCell<BTreeSet<String>> = RefCell::new(BTreeSet::new());
    let prefetch_jobs = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);

    let root_names: Vec<&str> = requirements.iter().map(|req| req.name.as_str()).collect();
    prefetch_missing(index, &cache, &prefetched, &root_names, prefetch_jobs);

    for _ in 0..MAX_ROUNDS {
        let provider = IndexProvider::new(
            index,
            &requirements,
            options,
            &cache,
            &prefetched,
            prefetch_jobs,
        );
        let selected = solve(&provider)?;
        let edges = provider.edges.take();
        let outcome = propagate_features(&provider, &selected, &edges, &requirements)?;

        let added: Vec<RegistryRequirement> = outcome
            .extra_requirements
            .into_iter()
            .filter(|requirement| {
                !requirements.iter().any(|existing| {
                    existing.name == requirement.name && existing.req == requirement.req
                })
            })
            .collect();

        if added.is_empty() {
            return Ok(assemble(&provider, &selected, &edges, &outcome.activated));
        }

        requirements.extend(added);
    }

    Err(ResolveError::Unsatisfiable {
        report: "feature activation did not converge after several rounds".to_owned(),
    })
}

fn solve(provider: &IndexProvider<'_>) -> Result<Map<String, Version>, ResolveError> {
    pubgrub::resolve(provider, ROOT.to_owned(), Version::new(0, 0, 0)).map_err(
        |error| match error {
            PubGrubError::NoSolution(tree) => ResolveError::Unsatisfiable {
                report: DefaultStringReporter::report(&tree),
            },
            PubGrubError::ErrorRetrievingDependencies { source, .. }
            | PubGrubError::ErrorChoosingVersion { source, .. }
            | PubGrubError::ErrorInShouldCancel(source) => source,
        },
    )
}

fn assemble(
    provider: &IndexProvider<'_>,
    selected: &Map<String, Version>,
    edges: &Edges,
    activated: &BTreeMap<String, BTreeSet<String>>,
) -> RegistryResolution {
    let mut deduped = BTreeSet::new();
    let mut packages: Vec<RegistryPackage> = selected
        .iter()
        .filter(|(id, _)| id.as_str() != ROOT)
        .filter_map(|(id, version)| {
            // Different compatibility classes of one crate may pick the same
            // version; the resolution keeps one package per identity.
            let name = package_base(id).to_owned();
            if !deduped.insert((name.clone(), version.clone())) {
                return None;
            }

            let checksum = provider.versions(&name).ok().and_then(|versions| {
                versions.as_ref().and_then(|versions| {
                    versions
                        .iter()
                        .find(|entry| &entry.version == version)
                        .and_then(|entry| {
                            (!entry.checksum.is_empty()).then(|| entry.checksum.clone())
                        })
                })
            });

            let mut dependencies: BTreeSet<String> = BTreeSet::new();

            let edge_ids = edges
                .get(&(id.clone(), version.clone()))
                .into_iter()
                .flat_map(|children| children.keys());
            let activated_ids = activated.get(package_base(id)).into_iter().flatten();

            for child in edge_ids.chain(activated_ids) {
                if let Some(dependency_version) = selected.get(child.as_str()) {
                    dependencies.insert(format!("{} {dependency_version}", package_base(child)));
                }
            }

            Some(RegistryPackage {
                name,
                version: version.clone(),
                checksum,
                dependencies: dependencies.into_iter().collect(),
            })
        })
        .collect();

    packages.sort_by(|left, right| (&left.name, &left.version).cmp(&(&right.name, &right.version)));

    RegistryResolution { packages }
}

/// Version of `base` name among the solved ids (any compatibility class).
fn selected_for<'map>(selected: &'map Map<String, Version>, base: &str) -> Option<&'map Version> {
    selected
        .iter()
        .find(|(id, _)| id.as_str() == base || package_base(id) == base)
        .map(|(_, version)| version)
}
fn prefetch_missing(
    index: &dyn PackageIndex,
    cache: &RefCell<BTreeMap<String, Option<Arc<[IndexVersion]>>>>,
    prefetched: &RefCell<BTreeSet<String>>,
    names: &[&str],
    jobs: usize,
) {
    let to_fetch: Vec<&str> = {
        let cache = cache.borrow();
        let mut seen = prefetched.borrow_mut();
        names
            .iter()
            .copied()
            .filter(|&name| !cache.contains_key(name) && seen.insert(name.to_owned()))
            .collect()
    };

    if to_fetch.len() > 1 {
        index.prefetch(&to_fetch, jobs);
    }
}

struct IndexProvider<'a> {
    index: &'a dyn PackageIndex,
    requirements: &'a [RegistryRequirement],
    rust_version: Option<Version>,
    cache: &'a RefCell<BTreeMap<String, Option<Arc<[IndexVersion]>>>>,
    prefetched: &'a RefCell<BTreeSet<String>>,
    prefetch_jobs: usize,
    edges: RefCell<Edges>,
}

impl<'a> IndexProvider<'a> {
    fn new(
        index: &'a dyn PackageIndex,
        requirements: &'a [RegistryRequirement],
        options: &RegistryOptions,
        cache: &'a RefCell<BTreeMap<String, Option<Arc<[IndexVersion]>>>>,
        prefetched: &'a RefCell<BTreeSet<String>>,
        prefetch_jobs: usize,
    ) -> Self {
        Self {
            index,
            requirements,
            rust_version: options.rust_version.clone(),
            cache,
            prefetched,
            prefetch_jobs,
            edges: RefCell::new(BTreeMap::new()),
        }
    }

    fn versions(&self, name: &str) -> Result<Option<Arc<[IndexVersion]>>, ResolveError> {
        if let Some(entry) = self.cache.borrow().get(name) {
            return Ok(entry.clone());
        }

        let entry = self.index.versions(name)?;
        self.cache
            .borrow_mut()
            .insert(name.to_owned(), entry.clone());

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
            .versions(package_base(package))
            .ok()
            .and_then(|versions| {
                versions.as_ref().map(|versions| {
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

        let versions = self.versions(package_base(package))?;
        let Some(versions) = versions.as_deref() else {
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
                let id = package_id(&requirement.name, &requirement.req);
                let ranges = ranges_from_req(&requirement.req);
                let merged = constraints
                    .get(&id)
                    .map_or_else(|| ranges.clone(), |existing| existing.intersection(&ranges));
                constraints.insert(id, merged);
            }

            return Ok(Dependencies::Available(constraints));
        }

        let versions = self.versions(package_base(package))?;
        let Some(entry) = versions
            .as_deref()
            .and_then(|versions| versions.iter().find(|entry| &entry.version == version))
        else {
            return Ok(Dependencies::Unavailable(format!(
                "no index entry for {package} v{version}"
            )));
        };

        let enabled = activated_optional_dependencies(entry);
        let mut constraints: Map<String, Ranges<Version>> = Map::default();
        let mut edges: BTreeMap<String, EdgeRequest> = BTreeMap::new();

        // Include target-specific dependencies regardless of host platform so
        // the resulting lockfile stays portable across operating systems, like
        // Cargo.lock. Filtering happens later when planning a build.
        for dependency in &entry.dependencies {
            if dependency.kind == DependencyKind::Dev {
                continue;
            }

            if dependency.optional && !enabled.contains(&dependency.name) {
                continue;
            }

            let name = dependency.package_name().to_owned();
            let id = package_id(&name, &dependency.req);
            let ranges = ranges_from_req(&dependency.req);
            let merged = constraints
                .get(&id)
                .map_or_else(|| ranges.clone(), |existing| existing.intersection(&ranges));
            constraints.insert(id.clone(), merged);
            edges.entry(id).or_default().merge(dependency);
        }

        let dep_names: Vec<&str> = constraints.keys().map(String::as_str).collect();
        prefetch_missing(
            self.index,
            self.cache,
            self.prefetched,
            &dep_names,
            self.prefetch_jobs,
        );

        self.edges
            .borrow_mut()
            .insert((package.clone(), version.clone()), edges);

        Ok(Dependencies::Available(constraints))
    }
}

/// Result of one feature-propagation pass.
struct FeatureOutcome {
    /// Requirements for optional dependencies that features activated.
    extra_requirements: Vec<RegistryRequirement>,
    /// Activated optional dependency edges per package.
    activated: BTreeMap<String, BTreeSet<String>>,
}

/// Propagates features over a solved graph and reports newly required
/// optional dependencies.
fn propagate_features(
    provider: &IndexProvider<'_>,
    selected: &Map<String, Version>,
    edges: &Edges,
    roots: &[RegistryRequirement],
) -> Result<FeatureOutcome, ResolveError> {
    let mut propagation = Propagation {
        provider,
        selected,
        enabled: BTreeMap::new(),
        activated: BTreeMap::new(),
        extra: BTreeMap::new(),
        queue: VecDeque::new(),
    };

    for root in roots {
        if root.default_features {
            propagation
                .queue
                .push_back((root.name.clone(), "default".to_owned()));
        }
        for feature in &root.features {
            propagation
                .queue
                .push_back((root.name.clone(), feature.clone()));
        }
    }

    for children in edges.values() {
        for (child, request) in children {
            if !selected.contains_key(child) {
                continue;
            }

            if request.default_features {
                propagation
                    .queue
                    .push_back((package_base(child).to_owned(), "default".to_owned()));
            }
            for feature in &request.features {
                propagation
                    .queue
                    .push_back((package_base(child).to_owned(), feature.clone()));
            }
        }
    }

    while let Some((package, feature)) = propagation.queue.pop_front() {
        propagation.expand(&package, &feature)?;
    }

    Ok(FeatureOutcome {
        extra_requirements: propagation.extra.into_values().collect(),
        activated: propagation.activated,
    })
}

struct Propagation<'a, 'i> {
    provider: &'a IndexProvider<'i>,
    selected: &'a Map<String, Version>,
    enabled: BTreeMap<String, BTreeSet<String>>,
    activated: BTreeMap<String, BTreeSet<String>>,
    extra: BTreeMap<(String, String), RegistryRequirement>,
    queue: VecDeque<(String, String)>,
}

impl Propagation<'_, '_> {
    fn expand(&mut self, package: &str, feature: &str) -> Result<(), ResolveError> {
        if !self
            .enabled
            .entry(package.to_owned())
            .or_default()
            .insert(feature.to_owned())
        {
            return Ok(());
        }

        let provider = self.provider;
        let Some(version) = selected_for(self.selected, package).cloned() else {
            return Ok(());
        };
        let versions = provider.versions(package_base(package))?;
        let Some(entry) = versions
            .as_deref()
            .and_then(|versions| versions.iter().find(|entry| entry.version == version))
        else {
            return Ok(());
        };

        let Some(items) = entry.features.get(feature).cloned() else {
            // Implicit feature: an optional dependency with this name.
            self.activate(package, entry, feature);
            return Ok(());
        };

        for item in items {
            if let Some(dependency) = item.strip_prefix("dep:") {
                self.activate(package, entry, dependency);
            } else if let Some((dependency, requested)) = item.split_once('/') {
                let (dependency, weak) = dependency
                    .strip_suffix('?')
                    .map_or((dependency, false), |name| (name, true));
                let active = self.activated.get(package).is_some_and(|activated| {
                    activated.iter().any(|id| package_base(id) == dependency)
                });

                if !weak || active {
                    if !active {
                        self.activate(package, entry, dependency);
                    }
                    self.queue
                        .push_back((dependency.to_owned(), requested.to_owned()));
                }
            } else {
                self.queue.push_back((package.to_owned(), item));
            }
        }

        Ok(())
    }

    /// Activates the optional dependency `name` of `parent`, queues its
    /// features and records a requirement if the solved version does not
    /// already satisfy the declaration.
    fn activate(&mut self, parent: &str, entry: &IndexVersion, name: &str) {
        let declarations: Vec<openbuild_pkg::IndexDependency> = entry
            .dependencies
            .iter()
            .filter(|dependency| {
                dependency.name == name
                    && dependency.optional
                    && dependency.kind != DependencyKind::Dev
            })
            .cloned()
            .collect();

        for dependency in declarations {
            // Keep target-specific optional dependencies in the lockfile so
            // resolution stays platform-independent. Ids are recorded so the
            // assembled lockfile pins the right compatibility class.
            let child = dependency.package_name().to_owned();
            let child_id = package_id(&child, &dependency.req);

            self.activated
                .entry(parent.to_owned())
                .or_default()
                .insert(child_id.clone());

            if dependency.default_features {
                self.queue.push_back((child.clone(), "default".to_owned()));
            }
            for feature in &dependency.features {
                self.queue.push_back((child.clone(), feature.clone()));
            }

            // Class ids decide which solved version to consult: the
            // requirement's own compatibility class, or any id when the req
            // is a wildcard.
            let satisfied = self
                .selected
                .get(&child_id)
                .is_some_and(|version| dependency.req.matches(version));

            if !satisfied {
                self.extra
                    .entry((child.clone(), dependency.req.to_string()))
                    .or_insert_with(|| {
                        RegistryRequirement::new(child.clone(), dependency.req.clone())
                            .with_features(dependency.features.clone(), dependency.default_features)
                    });
            }
        }
    }
}

/// Optional dependencies activated by the crate's default feature set.
///
/// Used during version solving; features beyond the defaults are handled by
/// [`propagate_features`] in a second pass.
fn activated_optional_dependencies(entry: &IndexVersion) -> BTreeSet<String> {
    let mut enabled = BTreeSet::new();
    let mut expanded = BTreeSet::new();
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
    fn selects_incompatible_minor_classes_as_duplicates() {
        // Mirrors the real-world tokio tree: tokio 1.x now depends on
        // `windows-sys ^0.101` while its transitive `mio` still pins
        // `windows-sys ^0.61`. Cargo resolves both classes side by side.
        let mut index = MemoryIndex::new();
        index.insert(entry(
            "tokio",
            "1.55.0",
            vec![
                dependency("mio", "^1.2.5"),
                dependency("windows-sys", "^0.101"),
            ],
        ));
        index.insert(entry(
            "mio",
            "1.2.6",
            vec![dependency("windows-sys", "^0.61")],
        ));
        index.insert(entry(
            "windows-sys",
            "0.101.0",
            vec![dependency("windows-link", "^0.101")],
        ));
        index.insert(entry(
            "windows-sys",
            "0.61.2",
            vec![dependency("windows-link", "^0.2.1")],
        ));
        index.insert(entry("windows-link", "0.101.0", Vec::new()));
        index.insert(entry("windows-link", "0.2.1", Vec::new()));

        let resolution =
            resolve_registry(&index, &[requirement("tokio", "^1")], &options()).expect("resolves");

        assert_eq!(resolution.version("tokio"), Some(&Version::new(1, 55, 0)));
        let versions: Vec<Version> = resolution
            .packages
            .iter()
            .filter(|package| package.name == "windows-sys")
            .map(|package| package.version.clone())
            .collect();
        assert_eq!(
            versions,
            [Version::new(0, 61, 2), Version::new(0, 101, 0)],
            "both incompatible windows-sys classes resolve side by side"
        );

        let windows_link: Vec<Version> = resolution
            .packages
            .iter()
            .filter(|package| package.name == "windows-link")
            .map(|package| package.version.clone())
            .collect();
        assert_eq!(
            windows_link,
            [Version::new(0, 2, 1), Version::new(0, 101, 0)],
            "both windows-link classes resolve side by side"
        );

        // The lockfile entries pin the right class per dependent.
        let tokio = resolution
            .packages
            .iter()
            .find(|package| package.name == "tokio")
            .expect("tokio resolved");
        assert_eq!(tokio.dependencies, ["mio 1.2.6", "windows-sys 0.101.0"]);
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
    fn resolves_incompatible_major_classes_as_duplicates() {
        // Mirrors Cargo: `app` needs `core ^1` while `tool` needs `core ^2`;
        // both versions are kept in the lockfile.
        let mut index = MemoryIndex::new();
        index.insert(entry("app", "1.0.0", vec![dependency("core", "^1")]));
        index.insert(entry("core", "1.0.0", Vec::new()));
        index.insert(entry("tool", "1.0.0", vec![dependency("core", "^2")]));
        index.insert(entry("core", "2.0.0", Vec::new()));

        let resolution = resolve_registry(
            &index,
            &[requirement("app", "^1"), requirement("tool", "^1")],
            &options(),
        )
        .expect("resolves");

        let core_versions: Vec<Version> = resolution
            .packages
            .iter()
            .filter(|package| package.name == "core")
            .map(|package| package.version.clone())
            .collect();

        assert_eq!(
            core_versions,
            [Version::new(1, 0, 0), Version::new(2, 0, 0)],
            "both core versions coexist"
        );
        assert_eq!(resolution.version("app"), Some(&Version::new(1, 0, 0)));
        let app = resolution
            .packages
            .iter()
            .find(|package| package.name == "app")
            .expect("app resolved");
        assert_eq!(app.dependencies, ["core 1.0.0"], "they pin their own class");
    }

    #[test]
    fn reports_pubgrub_conflicts() {
        // `app` accepts `core ^1`, `tool` pins `core = 1.5.0` (same
        // compatibility class), and only `core 1.0.0` exists: the ranges
        // intersect to an empty candidate set.
        let mut index = MemoryIndex::new();
        index.insert(entry("app", "1.0.0", vec![dependency("core", "^1")]));
        index.insert(entry("core", "1.0.0", Vec::new()));
        index.insert(entry("tool", "1.0.0", vec![dependency("core", "=1.5.0")]));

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
        assert!(message.contains("1.5.0"), "report shows the pin: {message}");
    }

    #[test]
    fn activates_optional_dependencies_from_requested_features() {
        let mut index = MemoryIndex::new();
        let mut app = entry("app", "0.1.0", Vec::new());
        app.features
            .insert("json".to_owned(), vec!["dep:json".to_owned()]);
        let mut optional = dependency("json", "^1");
        optional.optional = true;
        app.dependencies.push(optional);
        index.insert(app);
        index.insert(entry("json", "1.0.0", Vec::new()));

        let requirement = requirement("app", "^0.1").with_features(vec!["json".to_owned()], true);
        let resolution = resolve_registry(&index, &[requirement], &options()).expect("resolves");

        assert_eq!(resolution.version("json"), Some(&Version::new(1, 0, 0)));
        let app = resolution
            .packages
            .iter()
            .find(|package| package.name == "app")
            .expect("app resolved");
        assert_eq!(app.dependencies, ["json 1.0.0"]);
    }

    #[test]
    fn propagates_features_of_dependencies() {
        let mut index = MemoryIndex::new();
        let mut middle = entry("middle", "1.0.0", Vec::new());
        middle
            .features
            .insert("json".to_owned(), vec!["dep:json".to_owned()]);
        let mut optional = dependency("json", "^1");
        optional.optional = true;
        middle.dependencies.push(optional);
        index.insert(middle);
        index.insert(entry("json", "1.0.0", Vec::new()));

        let mut request = dependency("middle", "^1");
        request.features = vec!["json".to_owned()];
        index.insert(entry("app", "0.1.0", vec![request]));

        let resolution =
            resolve_registry(&index, &[requirement("app", "^0.1")], &options()).expect("resolves");

        assert_eq!(resolution.version("json"), Some(&Version::new(1, 0, 0)));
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

    #[test]
    fn includes_target_specific_dependencies_for_portable_lockfiles() {
        let mut index = MemoryIndex::new();
        let mut win_only = dependency("winapi", "^0.3");
        win_only.target = Some("cfg(windows)".to_owned());
        index.insert(entry("app", "0.1.0", vec![win_only]));
        index.insert(entry("winapi", "0.3.9", Vec::new()));

        let linux = RegistryOptions::new(
            Platform::from_triple("x86_64-unknown-linux-gnu").expect("triple"),
        );
        let resolution =
            resolve_registry(&index, &[requirement("app", "^0.1")], &linux).expect("resolves");

        assert_eq!(
            resolution.version("winapi"),
            Some(&Version::new(0, 3, 9)),
            "target-specific deps stay in the lockfile on every host"
        );
    }
}
