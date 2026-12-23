//! End-to-end tests of `openbuild tree` against the repository fixtures.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn manifest_arg(name: &str) -> String {
    fixture(name).to_string_lossy().into_owned()
}

fn run_tree(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_openbuild"))
        .arg("tree")
        .args(args)
        .output()
        .expect("openbuild runs")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn tree_minimal_bin() {
    let path = manifest_arg("minimal-bin");
    let output = run_tree(&["--manifest-path", &path]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "minimal-bin v0.1.0\n");
}

#[test]
fn tree_mini_workspace() {
    let path = manifest_arg("mini-workspace");
    let output = run_tree(&["--manifest-path", &path]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "mini-workspace-app v0.1.0\n\
         └── mini-workspace-core v0.1.0\n\
         mini-workspace-core v0.1.0\n"
    );
}

#[test]
fn tree_build_script_demo() {
    let path = manifest_arg("build-script-demo");
    let output = run_tree(&["--manifest-path", &path]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "build-script-demo v0.1.0\n");
}

#[test]
fn tree_native_openbuild_toml() {
    let path = manifest_arg("native-demo");
    let output = run_tree(&["--manifest-path", &path]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "native-demo v0.1.0\n└── minimal-bin v0.1.0\n"
    );
}

#[test]
fn tree_native_openbuild_toml_with_features() {
    let path = manifest_arg("native-demo");
    let output = run_tree(&["--manifest-path", &path, "-e", "features"]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "native-demo v0.1.0 (features: default, greeting)\n└── minimal-bin v0.1.0\n"
    );
}

#[test]
fn tree_from_member_finds_workspace_root() {
    let path = fixture("mini-workspace/app/Cargo.toml");
    let path = path.to_string_lossy().into_owned();
    let output = run_tree(&["--manifest-path", &path]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "mini-workspace-app v0.1.0\n\
         └── mini-workspace-core v0.1.0\n\
         mini-workspace-core v0.1.0\n"
    );
}

#[test]
fn tree_inverts_edges() {
    let path = manifest_arg("mini-workspace");
    let output = run_tree(&["--manifest-path", &path, "-i"]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "mini-workspace-app v0.1.0\n\
         mini-workspace-core v0.1.0\n\
         └── mini-workspace-app v0.1.0\n"
    );
}

#[test]
fn tree_accepts_an_explicit_target() {
    let path = manifest_arg("mini-workspace");
    let output = run_tree(&[
        "--manifest-path",
        &path,
        "--target",
        "x86_64-unknown-linux-gnu",
    ]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
}

#[test]
fn tree_rejects_an_unknown_target() {
    let path = manifest_arg("mini-workspace");
    let output = run_tree(&["--manifest-path", &path, "--target", "not-a-triple"]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("unknown target triple"));
}

#[test]
fn tree_reports_no_duplicates() {
    let path = manifest_arg("mini-workspace");
    let output = run_tree(&["--manifest-path", &path, "-d"]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "no duplicate packages\n");
}

#[test]
fn tree_locked_requires_a_lockfile() {
    let path = manifest_arg("minimal-bin");
    let output = run_tree(&["--manifest-path", &path, "--locked"]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("no lockfile"));
}

#[test]
fn tree_rejects_unknown_edge_kinds() {
    let path = manifest_arg("minimal-bin");
    let output = run_tree(&["--manifest-path", &path, "-e", "optional"]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("unsupported edge kind"));
}
