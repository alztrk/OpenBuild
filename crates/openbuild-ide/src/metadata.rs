//! Cargo-compatible machine-readable metadata (`cargo metadata`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use openbuild_engine::{BuildError, Session};
use openbuild_manifest::{
    Dependency, DependencyKind, DependencySource, Package, Target, TargetKind,
};
use openbuild_resolve::PackageKey;
use serde_json::{Value, json};

/// Cargo metadata format version emitted by [`render`].
pub const FORMAT_VERSION: u64 = 1;

/// Renders Cargo-compatible metadata for a session.
///
/// `include_deps` selects between the full graph and the workspace-only view
/// (`--no-deps`), which also omits the `resolve` section.
///
/// # Errors
///
/// Returns an error when a package source cannot be loaded.
pub fn render(session: &Session<'_>, include_deps: bool) -> Result<Value, BuildError> {
    let packages = session.packages()?;
    let members: BTreeSet<PackageKey> = session
        .workspace
        .packages
        .iter()
        .map(PackageKey::local)
        .collect();

    let mut selected: Vec<(&PackageKey, &Package)> = packages
        .iter()
        .filter(|(key, _)| include_deps || members.contains(*key))
        .collect();
    selected.sort_by_key(|(key, _)| key.to_string());

    let package_values: Vec<Value> = selected
        .iter()
        .map(|(key, package)| package_json(key, package))
        .collect();

    let mut member_ids: Vec<String> = session
        .workspace
        .packages
        .iter()
        .map(|package| package_id(&PackageKey::local(package), package))
        .collect();
    member_ids.sort();
    member_ids.dedup();

    let default_members = default_member_ids(session, &member_ids);
    let resolve = if include_deps {
        json!({
            "nodes": nodes(session, &packages),
            "root": if member_ids.len() == 1 {
                Value::String(member_ids[0].clone())
            } else {
                Value::Null
            },
        })
    } else {
        Value::Null
    };

    let target_directory = absolute(&session.workspace.root.join("target"))
        .to_string_lossy()
        .into_owned();

    Ok(json!({
        "packages": package_values,
        "workspace_members": member_ids,
        "workspace_default_members": default_members,
        "resolve": resolve,
        "target_directory": target_directory,
        "build_directory": target_directory,
        "version": FORMAT_VERSION,
        "workspace_root": absolute(&session.workspace.root).to_string_lossy(),
        "metadata": Value::Null,
    }))
}

/// Cargo-style package id: `path+file:///...#version`,
/// `git+url#version` or `registry+url#name@version`.
fn package_id(key: &PackageKey, package: &Package) -> String {
    let version = package.version.to_string();

    match &key.source {
        Some(source) if source.starts_with("registry+") => {
            format!("{source}#{}@{version}", package.name)
        }
        Some(source) => {
            let base = source.split('#').next().unwrap_or(source);
            format!("{base}#{}", spec_fragment(&package.name, &version, base))
        }
        None => {
            let url = format!(
                "path+file:///{}",
                absolute(&package.root).to_string_lossy().replace('\\', "/")
            );
            format!("{url}#{}", spec_fragment(&package.name, &version, &url))
        }
    }
}

/// Cargo omits the package name from an id when the URL already ends with it.
fn spec_fragment(name: &str, version: &str, url: &str) -> String {
    let last = url.rsplit('/').next().unwrap_or(url);
    let last = last.strip_suffix(".git").unwrap_or(last);

    if last == name {
        version.to_owned()
    } else {
        format!("{name}@{version}")
    }
}

fn default_member_ids(session: &Session<'_>, member_ids: &[String]) -> Vec<String> {
    if session.workspace.default_members.is_empty() {
        return member_ids.to_vec();
    }

    let mut ids = Vec::new();
    for entry in &session.workspace.default_members {
        for package in &session.workspace.packages {
            let relative = package
                .root
                .strip_prefix(&session.workspace.root)
                .unwrap_or(&package.root);
            if package.name == *entry || relative.to_string_lossy().replace('\\', "/") == *entry {
                ids.push(package_id(&PackageKey::local(package), package));
            }
        }
    }
    ids.sort();
    ids.dedup();

    if ids.is_empty() {
        member_ids.to_vec()
    } else {
        ids
    }
}

fn package_json(key: &PackageKey, package: &Package) -> Value {
    json!({
        "name": package.name,
        "version": package.version.to_string(),
        "id": package_id(key, package),
        "license": package.license,
        "license_file": Value::Null,
        "description": Value::Null,
        "source": key.source,
        "dependencies": package
            .dependencies
            .iter()
            .map(dependency_json)
            .collect::<Vec<_>>(),
        "targets": package
            .targets
            .iter()
            .map(|target| target_json(package, target))
            .collect::<Vec<_>>(),
        "features": package.features,
        "manifest_path": absolute(&package.manifest_path).to_string_lossy(),
        "metadata": Value::Null,
        "publish": Value::Null,
        "authors": [],
        "categories": [],
        "keywords": [],
        "readme": Value::Null,
        "repository": Value::Null,
        "homepage": Value::Null,
        "documentation": Value::Null,
        "edition": package.edition.as_str(),
        "links": package.links,
        "default_run": Value::Null,
        "rust_version": package.rust_version,
    })
}

fn dependency_json(dependency: &Dependency) -> Value {
    let (source, requirement) = match &dependency.source {
        DependencySource::Registry { req, .. } => (
            Some("registry+https://github.com/rust-lang/crates.io-index".to_owned()),
            req.to_string(),
        ),
        DependencySource::Git { url, .. } => (Some(format!("git+{url}")), "*".to_owned()),
        DependencySource::Path { .. } => (None, "*".to_owned()),
    };

    json!({
        "name": dependency.package_name(),
        "source": source,
        "req": requirement,
        "kind": kind_json(dependency.kind),
        "rename": dependency.package.as_ref().map(|_| dependency.name.clone()),
        "optional": dependency.optional,
        "uses_default_features": dependency.default_features,
        "features": dependency.features,
        "target": dependency.target,
        "registry": Value::Null,
    })
}

fn target_json(package: &Package, target: &Target) -> Value {
    let (kind, crate_type) = match target.kind {
        TargetKind::Lib => ("lib", "lib"),
        TargetKind::ProcMacro => ("proc-macro", "proc-macro"),
        TargetKind::Bin => ("bin", "bin"),
        TargetKind::BuildScript => ("custom-build", "bin"),
        TargetKind::Test => ("test", "bin"),
        TargetKind::Example => ("example", "bin"),
        TargetKind::Bench => ("bench", "bin"),
    };
    let is_library = matches!(target.kind, TargetKind::Lib | TargetKind::ProcMacro);
    let is_script = target.kind == TargetKind::BuildScript;

    json!({
        "kind": [kind],
        "crate_types": [crate_type],
        "name": target.name,
        "src_path": absolute(&package.root.join(&target.src_path)).to_string_lossy(),
        "edition": package.edition.as_str(),
        "doc": !is_script,
        "doctest": is_library,
        "test": !is_script,
    })
}

fn nodes(session: &Session<'_>, packages: &BTreeMap<PackageKey, Package>) -> Vec<Value> {
    let mut nodes: Vec<(String, Value)> = Vec::new();

    for (key, resolved) in &session.resolution.packages {
        let Some(package) = packages.get(key) else {
            continue;
        };
        let id = package_id(key, package);
        let mut dependency_ids: BTreeSet<String> = BTreeSet::new();
        let mut deps: BTreeMap<(String, String), Vec<Value>> = BTreeMap::new();

        for dependency_key in &resolved.dependencies {
            let Some(dependency_package) = packages.get(dependency_key) else {
                continue;
            };
            let dependency_id = package_id(dependency_key, dependency_package);
            dependency_ids.insert(dependency_id.clone());

            let declarations: Vec<&Dependency> = package
                .dependencies
                .iter()
                .filter(|declaration| declaration.package_name() == dependency_key.name)
                .collect();

            if declarations.is_empty() {
                deps.entry((dependency_key.name.replace('-', "_"), dependency_id.clone()))
                    .or_default();
            } else {
                for declaration in declarations {
                    deps.entry((declaration.name.clone(), dependency_id.clone()))
                        .or_default()
                        .push(json!({
                            "kind": kind_json(declaration.kind),
                            "target": declaration.target,
                        }));
                }
            }
        }

        let deps: Vec<Value> = deps
            .into_iter()
            .map(|((name, package), kinds)| {
                json!({"name": name, "pkg": package, "dep_kinds": kinds})
            })
            .collect();

        nodes.push((
            id.clone(),
            json!({
                "id": id,
                "dependencies": dependency_ids,
                "deps": deps,
                "features": resolved.features,
            }),
        ));
    }

    nodes.sort_by(|(left, _), (right, _)| left.cmp(right));

    nodes.into_iter().map(|(_, node)| node).collect()
}

fn kind_json(kind: DependencyKind) -> Value {
    match kind {
        DependencyKind::Normal => Value::Null,
        DependencyKind::Dev => Value::String("dev".to_owned()),
        DependencyKind::Build => Value::String("build".to_owned()),
    }
}

/// Makes `path` absolute and drops `.` components without touching the filesystem.
fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use openbuild_engine::Session;
    use openbuild_manifest::Workspace;
    use openbuild_resolve::{Platform, resolve};
    use openbuild_toolchain::Toolchain;
    use serde_json::Value;

    use super::render;

    fn workspace() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("ws");
        std::fs::create_dir_all(root.join("app/src")).expect("app dir");
        std::fs::create_dir_all(root.join("util/src")).expect("util dir");
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\", \"util\"]\nresolver = \"2\"\n",
        )
        .expect("workspace manifest");
        std::fs::write(
            root.join("app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nutil = { path = \"../util\" }\n",
        )
        .expect("app manifest");
        std::fs::write(root.join("app/src/main.rs"), "fn main() {}\n").expect("app source");
        std::fs::write(
            root.join("util/Cargo.toml"),
            "[package]\nname = \"util\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\ndefault = [\"extra\"]\nextra = []\n",
        )
        .expect("util manifest");
        std::fs::write(root.join("util/src/lib.rs"), "pub fn u() {}\n").expect("util source");

        let workspace = Workspace::load(&root).expect("workspace loads");
        (dir, workspace)
    }

    #[test]
    fn renders_cargo_shaped_metadata() {
        let (_dir, workspace) = workspace();
        let platform = Platform::host();
        let resolution = resolve(&workspace, &platform).expect("resolves");
        let toolchain = Toolchain::discover().expect("rustc is installed");
        let session = Session::new(&workspace, &resolution, &toolchain, &platform);

        let metadata = render(&session, true).expect("renders");
        let packages = metadata["packages"].as_array().expect("packages");
        assert_eq!(packages.len(), 2);
        assert_eq!(metadata["version"], 1);
        assert_eq!(
            metadata["workspace_members"]
                .as_array()
                .expect("members")
                .len(),
            2
        );

        let app = packages
            .iter()
            .find(|package| package["name"] == "app")
            .expect("app package");
        assert!(app["id"].as_str().expect("id").starts_with("path+file:///"));
        assert!(app["source"].is_null());
        assert!(
            app["targets"]
                .as_array()
                .expect("targets")
                .iter()
                .any(|target| target["kind"][0] == "bin")
        );

        let nodes = metadata["resolve"]["nodes"].as_array().expect("nodes");
        let app_node = nodes
            .iter()
            .find(|node| node["id"] == app["id"])
            .expect("app node");
        assert_eq!(app_node["deps"][0]["name"], "util");
    }

    #[test]
    fn workspace_only_view_omits_resolve() {
        let (_dir, workspace) = workspace();
        let platform = Platform::host();
        let resolution = resolve(&workspace, &platform).expect("resolves");
        let toolchain = Toolchain::discover().expect("rustc is installed");
        let session = Session::new(&workspace, &resolution, &toolchain, &platform);

        let metadata = render(&session, false).expect("renders");

        assert_eq!(metadata["packages"].as_array().expect("packages").len(), 2);
        assert_eq!(metadata["resolve"], Value::Null);
    }
}
