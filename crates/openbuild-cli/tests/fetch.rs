//! Integration tests for `openbuild fetch`.
//!
//! Every test runs offline against a temporary `OPENBUILD_HOME`, so they are
//! deterministic and never touch the network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const CHECKSUM: &str = "8f4a2b1c9d3e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8";

fn run_fetch(manifest: &Path, home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_openbuild"));
    command
        .arg("fetch")
        .arg("--manifest-path")
        .arg(manifest)
        .args(args)
        .env("OPENBUILD_HOME", home);

    command.output().expect("runs openbuild fetch")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Creates a project with a registry dependency and, optionally, a lockfile.
fn project(with_lockfile: bool) -> TempDir {
    let dir = tempfile::tempdir().expect("temp dir");

    fs::write(
        dir.path().join("openbuild.toml"),
        "[package]\n\
         name = \"fetch-demo\"\n\
         version = \"0.1.0\"\n\
         edition = \"2021\"\n\
         \n\
         [dependencies]\n\
         demo = \"0.1.0\"\n",
    )
    .expect("writes manifest");

    if with_lockfile {
        fs::write(
            dir.path().join("openbuild.lock"),
            format!(
                "version = 4\n\
                 \n\
                 [[package]]\n\
                 name = \"fetch-demo\"\n\
                 version = \"0.1.0\"\n\
                 \n\
                 [[package]]\n\
                 name = \"demo\"\n\
                 version = \"0.1.0\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
                 checksum = \"{CHECKSUM}\"\n"
            ),
        )
        .expect("writes lockfile");
    }

    dir
}

/// Populates the content-addressed pool with an extracted crate.
fn populate_pool(home: &Path) {
    let package = home.join("src").join(CHECKSUM).join("demo-0.1.0");
    fs::create_dir_all(package.join("src")).expect("creates pool entry");
    fs::write(package.join("src").join("lib.rs"), "pub fn demo() {}\n").expect("writes source");
}

fn home(dir: &Path) -> PathBuf {
    dir.join("home")
}

#[test]
fn fetch_offline_uses_the_source_pool() {
    let project = project(true);
    let home = home(project.path());
    populate_pool(&home);

    let output = run_fetch(project.path(), &home, &["--offline"]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let stdout = stdout(&output);
    assert!(stdout.contains("0 downloaded"), "stdout: {stdout}");
    assert!(stdout.contains("1 cached"), "stdout: {stdout}");
}

#[test]
fn fetch_is_idempotent() {
    let project = project(true);
    let home = home(project.path());
    populate_pool(&home);

    assert!(
        run_fetch(project.path(), &home, &["--offline"])
            .status
            .success()
    );
    let second = run_fetch(project.path(), &home, &["--offline"]);

    assert!(second.status.success(), "stderr: {}", stderr(&second));
    assert!(stdout(&second).contains("1 cached"));
}

#[test]
fn fetch_offline_reports_missing_crates() {
    let project = project(true);
    let home = home(project.path());

    let output = run_fetch(project.path(), &home, &["--offline"]);

    assert!(!output.status.success());
    let stderr = stderr(&output);
    assert!(stderr.contains("--offline"), "stderr: {stderr}");
    assert!(stderr.contains("demo 0.1.0"), "stderr: {stderr}");
}

#[test]
fn fetch_locked_requires_a_lockfile() {
    let project = project(false);
    let home = home(project.path());

    let output = run_fetch(project.path(), &home, &["--locked"]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("no lockfile"));
}

#[test]
fn fetch_frozen_implies_locked_and_offline() {
    let project = project(false);
    let home = home(project.path());

    let output = run_fetch(project.path(), &home, &["--frozen"]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("no lockfile"));
}

#[test]
fn fetch_without_lockfile_needs_the_index() {
    let project = project(false);
    let home = home(project.path());

    let output = run_fetch(project.path(), &home, &["--offline"]);

    assert!(!output.status.success());
    let stderr = stderr(&output);
    assert!(stderr.contains("--offline"), "stderr: {stderr}");
}

#[test]
fn fetch_rejects_unknown_arguments() {
    let project = project(true);
    let home = home(project.path());

    let output = run_fetch(project.path(), &home, &["--nope"]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("unrecognized argument"));
}
