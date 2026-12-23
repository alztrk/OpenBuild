//! Dependency graph reconstructed from a lockfile.

use std::collections::BTreeMap;

use openbuild_manifest::{LockedPackage, Lockfile};
use semver::Version;

use crate::error::ResolveError;
use crate::resolution::PackageKey;

/// A node of the lockfile graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockNode {
    /// Package identity.
    pub key: PackageKey,
    /// Resolved dependencies.
    pub dependencies: Vec<PackageKey>,
}

/// Dependency graph reconstructed from a lockfile.
#[derive(Debug, Clone, Default)]
pub struct LockGraph {
    nodes: BTreeMap<PackageKey, LockNode>,
}

impl LockGraph {
    /// Builds the graph from a parsed lockfile.
    pub fn from_lockfile(lockfile: &Lockfile) -> Result<Self, ResolveError> {
        let mut nodes: BTreeMap<PackageKey, LockNode> = lockfile
            .packages
            .iter()
            .map(|package| {
                let key = PackageKey::from_locked(package);

                (
                    key.clone(),
                    LockNode {
                        key,
                        dependencies: Vec::new(),
                    },
                )
            })
            .collect();

        for package in &lockfile.packages {
            let key = PackageKey::from_locked(package);
            let mut dependencies = Vec::new();

            for entry in &package.dependencies {
                dependencies.push(resolve_entry(entry, &lockfile.packages)?);
            }

            if let Some(node) = nodes.get_mut(&key) {
                node.dependencies = dependencies;
            }
        }

        Ok(Self { nodes })
    }

    /// Looks up a node by identity.
    #[must_use]
    pub fn get(&self, key: &PackageKey) -> Option<&LockNode> {
        self.nodes.get(key)
    }

    /// Iterates over all nodes.
    pub fn nodes(&self) -> impl Iterator<Item = &LockNode> {
        self.nodes.values()
    }
}

/// Parses a lockfile dependency entry: `name`, `name version` or
/// `name version (source)`.
fn parse_entry(entry: &str) -> (&str, Option<Version>, Option<String>) {
    let mut parts = entry.split_whitespace();
    let name = parts.next().unwrap_or(entry);
    let rest: Vec<&str> = parts.collect();

    let mut version = None;
    let mut source = None;

    if let Some(first) = rest.first() {
        if first.starts_with('(') {
            source = Some(rest.join(" ").trim_matches(['(', ')']).to_owned());
        } else {
            version = Version::parse(first).ok();

            if rest.len() > 1 {
                source = Some(rest[1..].join(" ").trim_matches(['(', ')']).to_owned());
            }
        }
    }

    (name, version, source)
}

fn resolve_entry(entry: &str, packages: &[LockedPackage]) -> Result<PackageKey, ResolveError> {
    let (name, version, source) = parse_entry(entry);

    let matches: Vec<&LockedPackage> = packages
        .iter()
        .filter(|package| package.name == name)
        .filter(|package| {
            version
                .as_ref()
                .is_none_or(|version| &package.version == version)
        })
        .filter(|package| {
            source
                .as_ref()
                .is_none_or(|source| package.source.as_ref() == Some(source))
        })
        .collect();

    match matches.as_slice() {
        [package] => Ok(PackageKey::from_locked(package)),
        [] => Err(ResolveError::LockEntry {
            entry: entry.to_owned(),
            message: "no matching package".to_owned(),
        }),
        _ => Err(ResolveError::LockEntry {
            entry: entry.to_owned(),
            message: format!("ambiguous, {} packages match", matches.len()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use openbuild_manifest::Lockfile;

    use super::LockGraph;

    const LOCK: &str = r#"
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "core",
 "serde 1.0.228 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "core"
version = "0.1.0"

[[package]]
name = "serde"
version = "1.0.228"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "9a8e94ea7f378bd32cbbd37198a4a91436180c5aa4e50438af58e748f643b5d10"
"#;

    #[test]
    fn resolves_dependency_entries() {
        let lockfile = Lockfile::parse(LOCK, Path::new("Cargo.lock")).expect("valid lockfile");
        let graph = LockGraph::from_lockfile(&lockfile).expect("graph builds");

        let app = graph
            .nodes()
            .find(|node| node.key.name == "app")
            .expect("app node");

        assert_eq!(app.dependencies.len(), 2);
        assert!(app.dependencies.iter().any(|key| key.name == "core"));
        assert!(app.dependencies.iter().any(|key| key.name == "serde"));
    }

    #[test]
    fn rejects_unknown_entries() {
        let lockfile = Lockfile::parse(
            "version = 3\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"missing\"]\n",
            Path::new("Cargo.lock"),
        )
        .expect("valid lockfile");

        assert!(LockGraph::from_lockfile(&lockfile).is_err());
    }
}
