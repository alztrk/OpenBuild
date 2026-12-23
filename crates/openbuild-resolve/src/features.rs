//! Feature resolution and unification for local packages.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

use openbuild_manifest::{Dependency, DependencyKind, DependencySource, Package, Resolver};
use semver::VersionReq;

use crate::error::ResolveError;
use crate::graph::LockGraph;
use crate::platform::Platform;
use crate::resolution::{PackageKey, normalize_path};

/// Build context of a package instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum BuildContext {
    /// Built for the target platform.
    Target,
    /// Built for the host (build scripts and their dependencies).
    Host,
}

/// Identity of a package instance during feature resolution.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct NodeKey {
    /// Package identity.
    pub(crate) package: PackageKey,
    /// Build context.
    pub(crate) context: BuildContext,
}

/// An activated dependency edge, with the kind of the declaration that
/// activated it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Edge {
    /// Package instance that was activated.
    pub(crate) node: NodeKey,
    /// Kind of the dependency declaration.
    pub(crate) kind: DependencyKind,
}

/// Mutable feature state of one package instance.
#[derive(Debug, Default, Clone)]
pub(crate) struct NodeState {
    /// Defined features that are enabled.
    pub(crate) features: BTreeSet<String>,
    /// Features whose definitions have been expanded.
    expanded: BTreeSet<String>,
    /// Dependencies that are activated, by declared name.
    pub(crate) activated: BTreeSet<String>,
    /// Package instance each activated dependency resolved to.
    pub(crate) dependency_nodes: BTreeMap<String, NodeKey>,
    /// All activated dependency instances (an edge per declaration).
    pub(crate) edges: BTreeSet<Edge>,
    /// Whether the mandatory dependencies of the package were activated.
    always_expanded: bool,
}

enum Request {
    Activate {
        node: NodeKey,
        features: Vec<String>,
        default: bool,
    },
    Dependency {
        node: NodeKey,
        dependency: String,
    },
}

/// Resolves and unifies features starting from the workspace roots.
///
/// Development dependencies are only resolved for the roots themselves.
pub(crate) fn resolve_features(
    packages: &BTreeMap<PackageKey, Package>,
    by_root: &BTreeMap<PathBuf, PackageKey>,
    locked: &LockGraph,
    roots: &[PackageKey],
    platform: &Platform,
    resolver: Resolver,
) -> Result<BTreeMap<NodeKey, NodeState>, ResolveError> {
    let mut feature_resolver = FeatureResolver {
        packages,
        by_root,
        locked,
        platform: platform.clone(),
        host: Platform::host(),
        resolver,
        states: BTreeMap::new(),
        queue: VecDeque::new(),
    };

    for root in roots {
        let root_node = NodeKey {
            package: root.clone(),
            context: BuildContext::Target,
        };

        feature_resolver.queue.push_back(Request::Activate {
            node: root_node.clone(),
            features: Vec::new(),
            default: true,
        });

        let dev_dependencies: Vec<String> = packages
            .get(root)
            .map(|package| {
                package
                    .dependencies_of_kind(DependencyKind::Dev)
                    .map(|dependency| dependency.name.clone())
                    .collect()
            })
            .unwrap_or_default();

        for dependency in dev_dependencies {
            feature_resolver.queue.push_back(Request::Dependency {
                node: root_node.clone(),
                dependency,
            });
        }
    }

    feature_resolver.run()?;

    Ok(feature_resolver.states)
}

struct FeatureResolver<'a> {
    packages: &'a BTreeMap<PackageKey, Package>,
    by_root: &'a BTreeMap<PathBuf, PackageKey>,
    locked: &'a LockGraph,
    platform: Platform,
    host: Platform,
    resolver: Resolver,
    states: BTreeMap<NodeKey, NodeState>,
    queue: VecDeque<Request>,
}

impl FeatureResolver<'_> {
    fn run(&mut self) -> Result<(), ResolveError> {
        while let Some(request) = self.queue.pop_front() {
            match request {
                Request::Activate {
                    node,
                    features,
                    default,
                } => self.activate(&node, &features, default)?,
                Request::Dependency { node, dependency } => {
                    self.activate_dependency(&node, &dependency)?;
                }
            }
        }

        Ok(())
    }

    fn activate(
        &mut self,
        node: &NodeKey,
        features: &[String],
        default: bool,
    ) -> Result<(), ResolveError> {
        let first_activation = {
            let state = self.states.entry(node.clone()).or_default();
            let first = !state.always_expanded;
            state.always_expanded = true;
            first
        };

        if first_activation {
            // Non-optional, non-dev dependencies are always active.
            let mandatory: Vec<Dependency> = self
                .packages
                .get(&node.package)
                .map(|package| {
                    package
                        .dependencies
                        .iter()
                        .filter(|dependency| {
                            !dependency.optional && dependency.kind != DependencyKind::Dev
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();

            for dependency in mandatory {
                if self.dependency_applies(&dependency)? {
                    self.activate_selected(node, &dependency)?;
                }
            }
        }

        if default {
            self.enable_feature(node, "default")?;
        }

        for feature in features {
            self.enable_feature(node, feature)?;
        }

        Ok(())
    }

    fn enable_feature(&mut self, node: &NodeKey, feature: &str) -> Result<(), ResolveError> {
        let newly_expanded = self
            .states
            .entry(node.clone())
            .or_default()
            .expanded
            .insert(feature.to_owned());

        if !newly_expanded {
            return Ok(());
        }

        let Some(package) = self.packages.get(&node.package) else {
            // External packages have no feature definitions available.
            return Ok(());
        };

        let package_name = package.name.clone();
        let entries = package.features.get(feature).cloned();
        let is_implicit = entries.is_none() && implicit_feature(package, feature);

        match entries {
            Some(entries) => {
                self.mark_feature_enabled(node, feature);

                for entry in entries {
                    self.apply_feature_entry(node, &entry)?;
                }

                Ok(())
            }
            None if feature == "default" => Ok(()),
            None if is_implicit => {
                self.mark_feature_enabled(node, feature);
                self.activate_dependency(node, feature)
            }
            None => Err(ResolveError::UnknownFeature {
                package: package_name,
                feature: feature.to_owned(),
            }),
        }
    }

    fn mark_feature_enabled(&mut self, node: &NodeKey, feature: &str) {
        if let Some(state) = self.states.get_mut(node) {
            state.features.insert(feature.to_owned());
        }
    }

    fn apply_feature_entry(&mut self, node: &NodeKey, entry: &str) -> Result<(), ResolveError> {
        if let Some(dependency) = entry.strip_prefix("dep:") {
            return self.activate_dependency(node, dependency);
        }

        if let Some((dependency, feature)) = entry.split_once('/') {
            let weak = dependency.ends_with('?');
            let dependency = dependency.trim_end_matches('?');

            if weak {
                let activated = self
                    .states
                    .get(node)
                    .is_some_and(|state| state.activated.contains(dependency));

                if !activated {
                    return Ok(());
                }
            } else {
                self.activate_dependency(node, dependency)?;
            }

            let dependency_node = self
                .states
                .get(node)
                .and_then(|state| state.dependency_nodes.get(dependency))
                .cloned();

            if let Some(dependency_node) = dependency_node {
                self.enable_feature(&dependency_node, feature)?;
            }

            return Ok(());
        }

        let is_feature = self
            .packages
            .get(&node.package)
            .is_some_and(|package| package.features.contains_key(entry));

        if is_feature {
            return self.enable_feature(node, entry);
        }

        let is_implicit = self
            .packages
            .get(&node.package)
            .is_some_and(|package| implicit_feature(package, entry));

        if is_implicit {
            return self.activate_dependency(node, entry);
        }

        Err(ResolveError::UnknownFeature {
            package: node.package.name.clone(),
            feature: entry.to_owned(),
        })
    }

    fn activate_dependency(
        &mut self,
        node: &NodeKey,
        dependency_name: &str,
    ) -> Result<(), ResolveError> {
        let dependencies = match self.packages.get(&node.package) {
            Some(package) => package.dependencies.clone(),
            None => return Ok(()),
        };

        if !dependencies
            .iter()
            .any(|dependency| dependency.name == dependency_name)
        {
            return Err(ResolveError::UnknownDependency {
                package: node.package.name.clone(),
                dependency: dependency_name.to_owned(),
            });
        }

        for dependency in &dependencies {
            if dependency.name == dependency_name && self.dependency_applies(dependency)? {
                self.activate_selected(node, dependency)?;
                break;
            }
        }

        Ok(())
    }

    fn activate_selected(
        &mut self,
        node: &NodeKey,
        dependency: &Dependency,
    ) -> Result<(), ResolveError> {
        let Some(package) = self.packages.get(&node.package) else {
            return Ok(());
        };
        let package_root = package.root.clone();

        let context = self.context_for(node.context, dependency.kind);
        let package_key = self.dependency_package(&package_root, dependency)?;
        let dependency_node = NodeKey {
            package: package_key,
            context,
        };

        if let Some(state) = self.states.get_mut(node) {
            state.activated.insert(dependency.name.clone());
            state
                .dependency_nodes
                .insert(dependency.name.clone(), dependency_node.clone());
            state.edges.insert(Edge {
                node: dependency_node.clone(),
                kind: dependency.kind,
            });
        }

        self.queue.push_back(Request::Activate {
            node: dependency_node,
            features: dependency.features.clone(),
            default: dependency.default_features,
        });

        Ok(())
    }

    /// Whether a dependency declaration applies to the relevant platform.
    fn dependency_applies(&self, dependency: &Dependency) -> Result<bool, ResolveError> {
        let platform = if dependency.kind == DependencyKind::Build {
            &self.host
        } else {
            &self.platform
        };

        match dependency.target.as_deref() {
            Some(target) => platform.applies(target),
            None => Ok(true),
        }
    }

    fn context_for(&self, parent: BuildContext, kind: DependencyKind) -> BuildContext {
        if !self.resolver.separates_host_and_target() {
            return BuildContext::Target;
        }

        match kind {
            DependencyKind::Build => BuildContext::Host,
            DependencyKind::Normal | DependencyKind::Dev => parent,
        }
    }

    fn dependency_package(
        &self,
        package_root: &std::path::Path,
        dependency: &Dependency,
    ) -> Result<PackageKey, ResolveError> {
        match &dependency.source {
            DependencySource::Path { path } => {
                let dir = normalize_path(&package_root.join(path));

                self.by_root
                    .get(&dir)
                    .cloned()
                    .ok_or(ResolveError::PathNotFound { path: dir })
            }
            DependencySource::Registry { req, .. } => {
                Ok(self.best_locked(dependency.package_name(), Some(req)))
            }
            DependencySource::Git { .. } => Ok(self.best_locked(dependency.package_name(), None)),
        }
    }

    fn best_locked(&self, name: &str, req: Option<&VersionReq>) -> PackageKey {
        let best = self
            .locked
            .nodes()
            .filter(|node| node.key.name == name)
            .filter(|node| match req {
                Some(req) => node
                    .key
                    .version
                    .as_ref()
                    .is_some_and(|version| req.matches(version)),
                None => true,
            })
            .max_by(|left, right| left.key.version.cmp(&right.key.version));

        best.map_or_else(
            || PackageKey {
                name: name.to_owned(),
                version: None,
                source: None,
            },
            |node| node.key.clone(),
        )
    }
}

/// Whether an optional dependency still has its implicit feature.
fn implicit_feature(package: &Package, name: &str) -> bool {
    let is_optional = package
        .dependencies
        .iter()
        .any(|dependency| dependency.name == name && dependency.optional);

    let suppressed = package.features.values().flatten().any(|entry| {
        entry
            .strip_prefix("dep:")
            .is_some_and(|dependency| dependency == name)
    });

    is_optional && !suppressed
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use openbuild_manifest::{
        Dependency, DependencyKind, DependencySource, Edition, Package, Resolver,
    };
    use semver::Version;

    use crate::graph::LockGraph;
    use crate::platform::Platform;
    use crate::resolution::{PackageKey, normalize_path};

    use super::{BuildContext, NodeKey, NodeState, resolve_features};

    fn package(name: &str, features: &[(&str, &[&str])]) -> Package {
        let mut package = Package::new(name, Version::new(0, 1, 0));
        package.root = PathBuf::from(name);
        package.manifest_path = PathBuf::from(name).join("Cargo.toml");
        package.edition = Edition::E2024;
        package.features = features
            .iter()
            .map(|(name, entries)| {
                (
                    (*name).to_owned(),
                    entries.iter().map(|entry| (*entry).to_owned()).collect(),
                )
            })
            .collect();

        package
    }

    fn path_dependency(
        name: &str,
        path: &str,
        features: &[&str],
        optional: bool,
        kind: DependencyKind,
    ) -> Dependency {
        Dependency {
            name: name.to_owned(),
            package: None,
            source: DependencySource::Path {
                path: PathBuf::from(path),
            },
            kind,
            target: None,
            features: features
                .iter()
                .map(|feature| (*feature).to_owned())
                .collect(),
            default_features: true,
            optional,
        }
    }

    fn resolve(
        packages: Vec<Package>,
        roots: &[&str],
        resolver: Resolver,
    ) -> BTreeMap<NodeKey, NodeState> {
        let mut package_map = BTreeMap::new();
        let mut by_root = BTreeMap::new();

        for package in packages {
            let key = PackageKey::local(&package);
            by_root.insert(normalize_path(&package.root), key.clone());
            package_map.insert(key, package);
        }

        let roots: Vec<PackageKey> = roots
            .iter()
            .map(|name| {
                package_map
                    .keys()
                    .find(|key| key.name == *name)
                    .cloned()
                    .expect("root exists")
            })
            .collect();

        let platform = Platform::from_triple("x86_64-unknown-linux-gnu").expect("known triple");

        resolve_features(
            &package_map,
            &by_root,
            &LockGraph::default(),
            &roots,
            &platform,
            resolver,
        )
        .expect("resolves")
    }

    fn features_of(states: &BTreeMap<NodeKey, NodeState>, name: &str) -> Vec<String> {
        states
            .iter()
            .filter(|(node, _)| node.package.name == name)
            .flat_map(|(_, state)| state.features.iter().cloned())
            .collect()
    }

    #[test]
    fn unifies_default_features() {
        let mut app = package("app", &[]);
        app.dependencies.push(path_dependency(
            "core",
            "../core",
            &[],
            false,
            DependencyKind::Normal,
        ));
        let core = package("core", &[("default", &["std"]), ("std", &[])]);

        let states = resolve(vec![app, core], &["app"], Resolver::V3);

        assert_eq!(features_of(&states, "core"), vec!["default", "std"]);
    }

    #[test]
    fn weak_features_do_not_activate_optional_dependencies() {
        let mut app = package("app", &[("default", &["core?/extra"])]);
        app.dependencies.push(path_dependency(
            "core",
            "../core",
            &[],
            true,
            DependencyKind::Normal,
        ));
        let core = package("core", &[("extra", &[])]);

        let states = resolve(vec![app, core], &["app"], Resolver::V3);

        assert!(
            states.keys().all(|node| node.package.name != "core"),
            "weak dependency must stay inactive"
        );
    }

    #[test]
    fn strong_features_activate_optional_dependencies() {
        let mut app = package("app", &[("default", &["core/extra"])]);
        app.dependencies.push(path_dependency(
            "core",
            "../core",
            &[],
            true,
            DependencyKind::Normal,
        ));
        let core = package("core", &[("extra", &[])]);

        let states = resolve(vec![app, core], &["app"], Resolver::V3);

        assert_eq!(features_of(&states, "core"), vec!["extra"]);
    }

    #[test]
    fn dep_syntax_activates_dependencies() {
        let mut app = package("app", &[("default", &["dep:core"])]);
        app.dependencies.push(path_dependency(
            "core",
            "../core",
            &[],
            true,
            DependencyKind::Normal,
        ));
        let core = package("core", &[]);

        let states = resolve(vec![app, core], &["app"], Resolver::V3);

        assert!(states.keys().any(|node| node.package.name == "core"));
    }

    #[test]
    fn dep_syntax_suppresses_implicit_features() {
        let mut app = package(
            "app",
            &[
                ("default", &["extra"]),
                ("extra", &["core"]),
                ("activate", &["dep:core"]),
            ],
        );
        app.dependencies.push(path_dependency(
            "core",
            "../core",
            &[],
            true,
            DependencyKind::Normal,
        ));
        let core = package("core", &[]);

        let mut package_map = BTreeMap::new();
        let mut by_root = BTreeMap::new();
        for package in [app, core] {
            let key = PackageKey::local(&package);
            by_root.insert(normalize_path(&package.root), key.clone());
            package_map.insert(key, package);
        }
        let root = package_map
            .keys()
            .find(|key| key.name == "app")
            .cloned()
            .expect("app exists");
        let platform = Platform::from_triple("x86_64-unknown-linux-gnu").expect("known triple");

        let result = resolve_features(
            &package_map,
            &by_root,
            &LockGraph::default(),
            &[root],
            &platform,
            Resolver::V3,
        );

        assert!(matches!(
            result,
            Err(crate::error::ResolveError::UnknownFeature { .. })
        ));
    }

    #[test]
    fn separates_host_and_target_features_for_resolver_v3() {
        let mut app = package("app", &[]);
        app.dependencies.push(path_dependency(
            "core",
            "../core",
            &["normal"],
            false,
            DependencyKind::Normal,
        ));
        app.dependencies.push(path_dependency(
            "core",
            "../core",
            &["build"],
            false,
            DependencyKind::Build,
        ));
        let core = package("core", &[("normal", &[]), ("build", &[])]);

        let states = resolve(vec![app, core], &["app"], Resolver::V3);

        let contexts: Vec<(BuildContext, Vec<String>)> = states
            .iter()
            .filter(|(node, _)| node.package.name == "core")
            .map(|(node, state)| (node.context, state.features.iter().cloned().collect()))
            .collect();

        assert_eq!(contexts.len(), 2, "host and target are separate nodes");
        assert!(contexts.contains(&(BuildContext::Target, vec!["normal".to_owned()])));
        assert!(contexts.contains(&(BuildContext::Host, vec!["build".to_owned()])));
    }

    #[test]
    fn unifies_host_and_target_features_for_resolver_v1() {
        let mut app = package("app", &[]);
        app.dependencies.push(path_dependency(
            "core",
            "../core",
            &["normal"],
            false,
            DependencyKind::Normal,
        ));
        app.dependencies.push(path_dependency(
            "core",
            "../core",
            &["build"],
            false,
            DependencyKind::Build,
        ));
        let core = package("core", &[("normal", &[]), ("build", &[])]);

        let states = resolve(vec![app, core], &["app"], Resolver::V1);

        assert_eq!(states.len(), 2, "one node per package");
        assert_eq!(
            features_of(&states, "core"),
            vec!["build".to_owned(), "normal".to_owned()]
        );
    }

    #[test]
    fn resolves_dev_dependencies_only_for_roots() {
        let mut app = package("app", &[]);
        app.dependencies.push(path_dependency(
            "core",
            "../core",
            &[],
            false,
            DependencyKind::Normal,
        ));
        app.dependencies.push(path_dependency(
            "tool",
            "../tool",
            &[],
            false,
            DependencyKind::Dev,
        ));
        let mut core = package("core", &[]);
        core.dependencies.push(path_dependency(
            "hidden",
            "../hidden",
            &[],
            false,
            DependencyKind::Dev,
        ));
        let tool = package("tool", &[]);
        let hidden = package("hidden", &[]);

        let states = resolve(vec![app, core, tool, hidden], &["app"], Resolver::V3);
        let names: Vec<&str> = states
            .keys()
            .map(|node| node.package.name.as_str())
            .collect();

        assert!(names.contains(&"tool"), "root dev dependency is resolved");
        assert!(!names.contains(&"hidden"), "dependency dev deps are not");
    }
}
