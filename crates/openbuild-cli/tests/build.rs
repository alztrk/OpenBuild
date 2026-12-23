//! Integration tests for `openbuild build` and `openbuild run`.
//!
//! Fixtures are copied into temporary directories so the repository is never
//! written to.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const EXE_SUFFIX: &str = if cfg!(windows) { ".exe" } else { "" };

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("creates directory");

    for entry in fs::read_dir(from).expect("reads fixture") {
        let entry = entry.expect("fixture entry");
        let name = entry.file_name();
        if name == "target" || name == "openbuild" {
            continue;
        }

        let target = to.join(&name);
        if entry.file_type().expect("file type").is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copies file");
        }
    }
}

fn fixture(name: &str) -> TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let destination = dir.path().join(name);
    copy_dir(&fixtures().join(name), &destination);

    dir
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_openbuild"))
        .args(args)
        .output()
        .expect("runs openbuild")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn path(dir: &TempDir, name: &str) -> String {
    dir.path().join(name).to_string_lossy().into_owned()
}

#[test]
fn build_compiles_a_binary() {
    let dir = fixture("minimal-bin");
    let project = path(&dir, "minimal-bin");

    let output = run(&["build", "--manifest-path", &project]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("build: 1 units"));

    let executable = dir
        .path()
        .join("minimal-bin")
        .join("target")
        .join("debug")
        .join(format!("minimal-bin{EXE_SUFFIX}"));
    assert!(executable.is_file(), "missing {}", executable.display());
}

#[test]
fn run_executes_the_binary() {
    let dir = fixture("minimal-bin");

    let output = run(&["run", "--manifest-path", &path(&dir, "minimal-bin")]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("minimal-bin: no dependencies"));
}

#[test]
fn builds_and_runs_a_workspace_with_a_path_dependency() {
    let dir = fixture("mini-workspace");

    let output = run(&["run", "--manifest-path", &path(&dir, "mini-workspace")]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("hello from mini-workspace-core"));
}

#[test]
fn build_scripts_set_cfg_flags() {
    let dir = fixture("build-script-demo");

    let output = run(&["run", "--manifest-path", &path(&dir, "build-script-demo")]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("demo_flag is set by build.rs"));
}

#[test]
fn build_reports_compile_errors() {
    let dir = tempfile::tempdir().expect("temp dir");
    let project = dir.path().join("broken");
    fs::create_dir_all(project.join("src")).expect("src dir");
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"broken\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("manifest");
    fs::write(
        project.join("src/main.rs"),
        "fn main() { missing_symbol() }\n",
    )
    .expect("source");

    let output = run(&["build", "--manifest-path", &project.to_string_lossy()]);

    assert!(!output.status.success());
    let stderr = stderr(&output);
    assert!(stderr.contains("failed to compile"), "stderr: {stderr}");
    assert!(stderr.contains("missing_symbol"), "stderr: {stderr}");
}

#[test]
fn run_requires_selecting_between_binaries() {
    let dir = tempfile::tempdir().expect("temp dir");
    let project = dir.path().join("many");
    fs::create_dir_all(project.join("src/bin")).expect("src dir");
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"many\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("manifest");
    fs::write(
        project.join("src/main.rs"),
        "fn main() { println!(\"main\"); }\n",
    )
    .expect("source");
    fs::write(
        project.join("src/bin/extra.rs"),
        "fn main() { println!(\"extra\"); }\n",
    )
    .expect("source");

    let output = run(&["run", "--manifest-path", &project.to_string_lossy()]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("--bin"),
        "stderr: {}",
        stderr(&output)
    );

    let output = run(&[
        "run",
        "--manifest-path",
        &project.to_string_lossy(),
        "--bin",
        "extra",
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("extra"));
}

#[test]
fn build_rejects_cross_compilation() {
    let dir = fixture("minimal-bin");

    let output = run(&[
        "build",
        "--manifest-path",
        &path(&dir, "minimal-bin"),
        "--target",
        "wasm32-unknown-unknown",
    ]);

    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("cross-compilation"),
        "stderr: {}",
        stderr(&output)
    );
}

#[test]
fn build_and_run_reject_unknown_arguments() {
    for command in ["build", "run"] {
        let output = run(&[command, "--nope"]);

        assert!(!output.status.success(), "{command} accepts no --nope");
        assert!(stderr(&output).contains("unrecognized argument"));
    }
}
