//! Loads the repository fixtures through the public manifest API.

use std::path::{Path, PathBuf};

use openbuild_manifest::{Resolver, TargetKind, Workspace};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

#[test]
fn loads_minimal_bin() {
    let workspace = Workspace::load(fixture("minimal-bin")).expect("loads");

    assert_eq!(workspace.resolver, Resolver::V3);
    assert_eq!(workspace.packages.len(), 1);
    assert_eq!(workspace.packages[0].name, "minimal-bin");
    assert_eq!(workspace.packages[0].dependencies, Vec::new());
}

#[test]
fn loads_mini_workspace_with_path_dependency() {
    let workspace = Workspace::load(fixture("mini-workspace")).expect("loads");

    assert_eq!(workspace.resolver, Resolver::V3);
    assert_eq!(workspace.packages.len(), 2);

    let app = workspace.member("mini-workspace-app").expect("app member");
    let core = workspace
        .member("mini-workspace-core")
        .expect("core member");

    assert_eq!(app.version, core.version);
    assert!(app.dependencies.iter().any(|dependency| {
        dependency.name == "mini-workspace-core"
            && matches!(
                dependency.source,
                openbuild_manifest::DependencySource::Path { .. }
            )
    }));
}

#[test]
fn loads_build_script_demo() {
    let workspace = Workspace::load(fixture("build-script-demo")).expect("loads");
    let package = &workspace.packages[0];

    let build_script = package.build_script().expect("build script target");
    assert_eq!(build_script.kind, TargetKind::BuildScript);
    assert_eq!(build_script.src_path, PathBuf::from("build.rs"));
}

#[test]
fn prefers_native_openbuild_toml() {
    let workspace = Workspace::load(fixture("native-demo")).expect("loads");

    assert!(workspace.manifest_path.ends_with("openbuild.toml"));
    assert_eq!(workspace.packages[0].name, "native-demo");
    assert_eq!(
        workspace.packages[0].features.get("default"),
        Some(&vec!["greeting".to_owned()])
    );
}

#[test]
fn member_manifest_finds_workspace_root() {
    let workspace = Workspace::load(fixture("mini-workspace/app/Cargo.toml")).expect("loads");

    assert_eq!(workspace.packages.len(), 2);
    assert!(workspace.root.ends_with("mini-workspace"));
}
