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
    // Isolate the global CAS: a warm cache on the developer machine must not
    // change what these tests compile.
    let home = tempfile::tempdir().expect("home");
    Command::new(env!("CARGO_BIN_EXE_openbuild"))
        .args(args)
        .env("OPENBUILD_HOME", home.path())
        .output()
        .expect("runs openbuild")
}

fn run_with_home(args: &[&str], home: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_openbuild"))
        .args(args)
        .env("OPENBUILD_HOME", home)
        .output()
        .expect("runs openbuild")
}

fn run_with_env(args: &[&str], key: &str, value: &Path) -> Output {
    let home = tempfile::tempdir().expect("home");
    Command::new(env!("CARGO_BIN_EXE_openbuild"))
        .args(args)
        .env("OPENBUILD_HOME", home.path())
        .env(key, value)
        .output()
        .expect("runs openbuild")
}

const CHECKSUM: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MACRO_CHECKSUM: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// Creates `home/src/<checksum>` with a manifest and sources, matching the
/// layout `openbuild fetch` produces.
fn write_pool_crate(
    home: &Path,
    checksum: &str,
    _name: &str,
    _version: &str,
    manifest: &str,
    files: &[(&str, &str)],
) {
    let root = home.join("src").join(checksum);
    fs::create_dir_all(root.join("src")).expect("pool source dir");
    fs::write(root.join("Cargo.toml"), manifest).expect("pool manifest");

    for (path, contents) in files {
        let file = root.join(path);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).expect("pool file dir");
        }
        fs::write(file, contents).expect("pool source");
    }
}

/// Creates an app project with the given dependency lines and lockfile.
fn locked_project(dir: &Path, dependencies: &str, main: &str, lockfile: &str) -> PathBuf {
    let project = dir.join("project");
    fs::create_dir_all(project.join("src")).expect("project src");
    fs::write(
        project.join("Cargo.toml"),
        format!(
            "[package]\n\
             name = \"app\"\n\
             version = \"0.1.0\"\n\
             edition = \"2021\"\n\
             \n\
             [dependencies]\n\
             {dependencies}"
        ),
    )
    .expect("project manifest");
    fs::write(project.join("src/main.rs"), main).expect("project source");
    fs::write(project.join("Cargo.lock"), lockfile).expect("project lockfile");

    project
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

#[test]
fn builds_a_registry_crate_with_default_features() {
    let dir = tempfile::tempdir().expect("temp dir");
    let home = dir.path().join("home");
    write_pool_crate(
        &home,
        CHECKSUM,
        "helper",
        "0.1.0",
        "[package]\n\
         name = \"helper\"\n\
         version = \"0.1.0\"\n\
         edition = \"2021\"\n\
         \n\
         [features]\n\
         default = [\"loud\"]\n\
         loud = []\n",
        &[(
            "src/lib.rs",
            "#[cfg(feature = \"loud\")]\n\
             pub fn value() -> u32 { 42 }\n\
             #[cfg(not(feature = \"loud\"))]\n\
             pub fn value() -> u32 { 0 }\n",
        )],
    );

    let lockfile = format!(
        "version = 4\n\
         \n\
         [[package]]\n\
         name = \"app\"\n\
         version = \"0.1.0\"\n\
         dependencies = [\n\
         \x20\"helper\",\n\
         ]\n\
         \n\
         [[package]]\n\
         name = \"helper\"\n\
         version = \"0.1.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         checksum = \"{CHECKSUM}\"\n"
    );
    let project = locked_project(
        dir.path(),
        "helper = \"0.1.0\"\n",
        "fn main() { println!(\"{}\", helper::value()); }\n",
        &lockfile,
    );

    let output = run_with_home(
        &["run", "--manifest-path", &project.to_string_lossy()],
        &home,
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("42"),
        "stdout: {}",
        stdout(&output)
    );
}

#[test]
fn builds_and_loads_proc_macros() {
    let dir = tempfile::tempdir().expect("temp dir");
    let home = dir.path().join("home");
    write_pool_crate(
        &home,
        MACRO_CHECKSUM,
        "macro_helper",
        "0.1.0",
        "[package]\n\
         name = \"macro_helper\"\n\
         version = \"0.1.0\"\n\
         edition = \"2021\"\n\
         \n\
         [lib]\n\
         proc-macro = true\n",
        &[(
            "src/lib.rs",
            "use proc_macro::TokenStream;\n\
             \n\
             #[proc_macro]\n\
             pub fn answer(_input: TokenStream) -> TokenStream {\n\
             \x20   \"42u32\".parse().expect(\"valid tokens\")\n\
             }\n",
        )],
    );

    let lockfile = format!(
        "version = 4\n\
         \n\
         [[package]]\n\
         name = \"app\"\n\
         version = \"0.1.0\"\n\
         dependencies = [\n\
         \x20\"macro_helper\",\n\
         ]\n\
         \n\
         [[package]]\n\
         name = \"macro_helper\"\n\
         version = \"0.1.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         checksum = \"{MACRO_CHECKSUM}\"\n"
    );
    let project = locked_project(
        dir.path(),
        "macro_helper = \"0.1.0\"\n",
        "fn main() { println!(\"{}\", macro_helper::answer!()); }\n",
        &lockfile,
    );

    let output = run_with_home(
        &["run", "--manifest-path", &project.to_string_lossy()],
        &home,
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("42"),
        "stdout: {}",
        stdout(&output)
    );
}

#[test]
fn build_reports_missing_sources() {
    let dir = tempfile::tempdir().expect("temp dir");
    let home = dir.path().join("home");
    let lockfile = format!(
        "version = 4\n\
         \n\
         [[package]]\n\
         name = \"app\"\n\
         version = \"0.1.0\"\n\
         dependencies = [\n\
         \x20\"helper\",\n\
         ]\n\
         \n\
         [[package]]\n\
         name = \"helper\"\n\
         version = \"0.1.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         checksum = \"{CHECKSUM}\"\n"
    );
    let project = locked_project(
        dir.path(),
        "helper = \"0.1.0\"\n",
        "fn main() {}\n",
        &lockfile,
    );

    let output = run_with_home(
        &["build", "--manifest-path", &project.to_string_lossy()],
        &home,
    );

    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("openbuild fetch"),
        "stderr: {}",
        stderr(&output)
    );
}

#[test]
fn check_type_checks_without_linking() {
    let dir = fixture("minimal-bin");
    let project = path(&dir, "minimal-bin");

    let output = run(&["check", "--manifest-path", &project]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("check: 1 units"));
    assert!(
        !dir.path()
            .join("minimal-bin")
            .join("target")
            .join("debug")
            .join(format!("minimal-bin{EXE_SUFFIX}"))
            .exists(),
        "check must not link a binary"
    );
}

#[test]
fn check_reports_type_errors() {
    let dir = tempfile::tempdir().expect("temp dir");
    let project = dir.path().join("broken");
    fs::create_dir_all(project.join("src")).expect("src dir");
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"broken\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("manifest");
    fs::write(project.join("src/main.rs"), "fn main() { 1 + \"x\" }\n").expect("source");

    let output = run(&["check", "--manifest-path", &project.to_string_lossy()]);

    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("failed to compile"),
        "stderr: {}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("src/main.rs"),
        "diagnostics should show the package-relative source path, got: {}",
        stderr(&output)
    );
    assert!(
        !stderr(&output).contains("/openbuild/src/"),
        "diagnostics leaked the remapped source path: {}",
        stderr(&output)
    );
}

#[test]
fn clean_removes_artifacts() {
    let dir = fixture("minimal-bin");
    let project = path(&dir, "minimal-bin");

    assert!(
        run(&["build", "--manifest-path", &project])
            .status
            .success()
    );
    let target = dir.path().join("minimal-bin").join("target");
    assert!(target.exists());

    let output = run(&["clean", "--manifest-path", &project]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(
        !target.join("debug").exists(),
        "clean removes build artifacts"
    );
    assert!(
        target.join(".openbuild-lock").exists(),
        "the lock file survives clean"
    );

    let again = run(&["clean", "--manifest-path", &project]);
    assert!(again.status.success());
    assert!(stdout(&again).contains("nothing to remove"));
}

#[test]
fn clean_release_keeps_debug_artifacts() {
    let dir = fixture("minimal-bin");
    let project = path(&dir, "minimal-bin");

    assert!(
        run(&["build", "--manifest-path", &project, "--release"])
            .status
            .success()
    );
    assert!(
        run(&["build", "--manifest-path", &project])
            .status
            .success()
    );

    let target = dir.path().join("minimal-bin").join("target");
    let output = run(&["clean", "--manifest-path", &project, "--release"]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(!target.join("release").exists());
    assert!(target.join("debug").exists());
}

#[test]
fn rustflags_reach_rustc() {
    let dir = tempfile::tempdir().expect("temp dir");
    let project = dir.path().join("flags");
    fs::create_dir_all(project.join("src")).expect("src dir");
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"flags\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("manifest");
    fs::write(
        project.join("src/main.rs"),
        "fn main() {\n\
         #[cfg(extra_flag)]\n\
         println!(\"extra\");\n\
         #[cfg(not(extra_flag))]\n\
         println!(\"plain\");\n\
         }\n",
    )
    .expect("source");

    let plain = run(&["run", "--manifest-path", &project.to_string_lossy()]);
    assert!(plain.status.success(), "stderr: {}", stderr(&plain));
    assert!(stdout(&plain).contains("plain"));

    let flagged = Command::new(env!("CARGO_BIN_EXE_openbuild"))
        .args(["run", "--manifest-path", &project.to_string_lossy()])
        .env("RUSTFLAGS", "--cfg extra_flag")
        .output()
        .expect("runs openbuild");
    assert!(flagged.status.success(), "stderr: {}", stderr(&flagged));
    assert!(stdout(&flagged).contains("extra"));
}

#[test]
fn skips_unchanged_units_and_rebuilds_on_edit() {
    let dir = fixture("mini-workspace");
    let project = path(&dir, "mini-workspace");

    let first = run(&["build", "--manifest-path", &project, "-j", "2"]);
    assert!(first.status.success(), "stderr: {}", stderr(&first));
    assert!(
        stdout(&first).contains("2 compiled, 0 cached"),
        "stdout: {}",
        stdout(&first)
    );

    let second = run(&["build", "--manifest-path", &project, "-j", "2"]);
    assert!(second.status.success(), "stderr: {}", stderr(&second));
    assert!(
        stdout(&second).contains("0 compiled, 2 cached"),
        "stdout: {}",
        stdout(&second)
    );

    let main_rs = dir
        .path()
        .join("mini-workspace")
        .join("app")
        .join("src")
        .join("main.rs");
    let updated = format!(
        "{}\n// touched\n",
        fs::read_to_string(&main_rs).expect("reads main.rs")
    );
    fs::write(&main_rs, updated).expect("updates main.rs");

    let third = run(&["build", "--manifest-path", &project, "-j", "2"]);
    assert!(third.status.success(), "stderr: {}", stderr(&third));
    assert!(
        stdout(&third).contains("1 compiled, 1 cached"),
        "stdout: {}",
        stdout(&third)
    );
}

#[test]
fn builds_two_versions_of_the_same_crate_without_collision() {
    let dir = tempfile::tempdir().expect("temp dir");
    let home = dir.path().join("home");
    let v1_sum = "1111111111111111111111111111111111111111111111111111111111111111";
    let v2_sum = "2222222222222222222222222222222222222222222222222222222222222222";

    write_pool_crate(
        &home,
        v1_sum,
        "dup",
        "0.1.0",
        "[package]\nname = \"dup\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        &[("src/lib.rs", "pub fn version() -> u32 { 1 }\n")],
    );
    write_pool_crate(
        &home,
        v2_sum,
        "dup",
        "0.2.0",
        "[package]\nname = \"dup\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
        &[("src/lib.rs", "pub fn version() -> u32 { 2 }\n")],
    );

    let lockfile = format!(
        "version = 4\n\
         \n\
         [[package]]\n\
         name = \"app\"\n\
         version = \"0.1.0\"\n\
         dependencies = [\n\
         \x20\"dup 0.1.0\",\n\
         \x20\"dup 0.2.0\",\n\
         ]\n\
         \n\
         [[package]]\n\
         name = \"dup\"\n\
         version = \"0.1.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         checksum = \"{v1_sum}\"\n\
         \n\
         [[package]]\n\
         name = \"dup\"\n\
         version = \"0.2.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         checksum = \"{v2_sum}\"\n"
    );

    let project = locked_project(
        dir.path(),
        "dup_v1 = { package = \"dup\", version = \"0.1.0\" }\n\
         dup_v2 = { package = \"dup\", version = \"0.2.0\" }\n",
        "fn main() { println!(\"{}:{}\", dup_v1::version(), dup_v2::version()); }\n",
        &lockfile,
    );

    let output = run_with_home(
        &["run", "--manifest-path", &project.to_string_lossy()],
        &home,
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("1:2"),
        "stdout: {}",
        stdout(&output)
    );
}

#[test]
fn surfaces_warnings_on_successful_build() {
    let dir = tempfile::tempdir().expect("temp dir");
    let project = dir.path().join("warn-demo");
    fs::create_dir_all(project.join("src")).expect("src dir");
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"warn-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("manifest");
    fs::write(
        project.join("src/main.rs"),
        "fn main() { let unused_var = 123; }\n",
    )
    .expect("source");

    let output = run(&["build", "--manifest-path", &project.to_string_lossy()]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("unused_var"),
        "expected compiler warning on stderr, got: {}",
        stderr(&output)
    );
}

#[test]
fn respects_default_features_false_on_registry_deps() {
    let dir = tempfile::tempdir().expect("temp dir");
    let home = dir.path().join("home");
    write_pool_crate(
        &home,
        CHECKSUM,
        "helper",
        "0.1.0",
        "[package]\n\
         name = \"helper\"\n\
         version = \"0.1.0\"\n\
         edition = \"2021\"\n\
         \n\
         [features]\n\
         default = [\"loud\"]\n\
         loud = []\n",
        &[(
            "src/lib.rs",
            "#[cfg(feature = \"loud\")]\n\
             pub fn value() -> u32 { 42 }\n\
             #[cfg(not(feature = \"loud\"))]\n\
             pub fn value() -> u32 { 0 }\n",
        )],
    );

    let lockfile = format!(
        "version = 4\n\
         \n\
         [[package]]\n\
         name = \"app\"\n\
         version = \"0.1.0\"\n\
         dependencies = [\n\
         \x20\"helper\",\n\
         ]\n\
         \n\
         [[package]]\n\
         name = \"helper\"\n\
         version = \"0.1.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         checksum = \"{CHECKSUM}\"\n"
    );
    let project = locked_project(
        dir.path(),
        "helper = { version = \"0.1.0\", default-features = false }\n",
        "fn main() { println!(\"{}\", helper::value()); }\n",
        &lockfile,
    );

    let output = run_with_home(
        &["run", "--manifest-path", &project.to_string_lossy()],
        &home,
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains('0'), "stdout: {}", stdout(&output));
}

#[test]
fn skips_build_script_when_rerun_if_changed_is_fresh() {
    let dir = fixture("build-script-demo");
    let project = path(&dir, "build-script-demo");

    let first = run(&["build", "--manifest-path", &project]);
    assert!(first.status.success(), "stderr: {}", stderr(&first));
    assert!(
        stdout(&first).contains("2 compiled, 0 cached"),
        "stdout: {}",
        stdout(&first)
    );

    let second = run(&["build", "--manifest-path", &project]);
    assert!(second.status.success(), "stderr: {}", stderr(&second));
    assert!(
        stdout(&second).contains("0 compiled, 2 cached"),
        "stdout: {}",
        stdout(&second)
    );
}

#[test]
fn shares_compiled_registry_crates_across_projects_via_cas() {
    let dir = tempfile::tempdir().expect("temp dir");
    let home = dir.path().join("home");
    write_pool_crate(
        &home,
        CHECKSUM,
        "shared",
        "0.1.0",
        "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        &[(
            "src/lib.rs",
            "pub fn greeting() -> &'static str { \"cas-hit\" }\n",
        )],
    );

    let lockfile = format!(
        "version = 4\n\
         \n\
         [[package]]\n\
         name = \"app\"\n\
         version = \"0.1.0\"\n\
         dependencies = [\n\
         \x20\"shared\",\n\
         ]\n\
         \n\
         [[package]]\n\
         name = \"shared\"\n\
         version = \"0.1.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         checksum = \"{CHECKSUM}\"\n"
    );

    let proj_a = dir.path().join("proj-a");
    let proj_b = dir.path().join("proj-b");
    for proj in [&proj_a, &proj_b] {
        fs::create_dir_all(proj.join("src")).expect("project src");
        fs::write(
            proj.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             \n[dependencies]\nshared = \"0.1.0\"\n",
        )
        .expect("manifest");
        fs::write(
            proj.join("src/main.rs"),
            "fn main() { println!(\"{}\", shared::greeting()); }\n",
        )
        .expect("main.rs");
        fs::write(proj.join("Cargo.lock"), &lockfile).expect("lockfile");
    }

    let first = run_with_home(
        &["build", "--manifest-path", &proj_a.to_string_lossy()],
        &home,
    );
    assert!(first.status.success(), "stderr: {}", stderr(&first));
    assert!(
        stdout(&first).contains("2 compiled, 0 cached"),
        "stdout: {}",
        stdout(&first)
    );

    // Second completely separate project reuses `shared` directly from the global CAS.
    let second = run_with_home(
        &["run", "--manifest-path", &proj_b.to_string_lossy()],
        &home,
    );
    assert!(second.status.success(), "stderr: {}", stderr(&second));
    assert!(
        stdout(&second).contains("cas-hit"),
        "stdout: {}",
        stdout(&second)
    );

    let check_b = run_with_home(
        &["build", "--manifest-path", &proj_b.to_string_lossy()],
        &home,
    );
    assert!(check_b.status.success(), "stderr: {}", stderr(&check_b));
    assert!(
        stdout(&check_b).contains("0 compiled, 2 cached"),
        "stdout: {}",
        stdout(&check_b)
    );

    // After cleaning proj-b, rebuilding it still hits CAS for `shared`.
    let clean_b = run_with_home(
        &["clean", "--manifest-path", &proj_b.to_string_lossy()],
        &home,
    );
    assert!(clean_b.status.success(), "stderr: {}", stderr(&clean_b));

    let rebuilt_b = run_with_home(
        &["build", "--manifest-path", &proj_b.to_string_lossy()],
        &home,
    );
    assert!(rebuilt_b.status.success(), "stderr: {}", stderr(&rebuilt_b));
    assert!(
        stdout(&rebuilt_b).contains("0 compiled, 2 cached"),
        "expected CAS hits for shared and the app after clean, got: {}",
        stdout(&rebuilt_b)
    );
}

#[test]
fn propagates_links_metadata_to_direct_dependents() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().join("ws");
    let sys_dir = root.join("native-sys");
    let app_dir = root.join("app");
    fs::create_dir_all(sys_dir.join("src")).expect("sys src");
    fs::create_dir_all(app_dir.join("src")).expect("app src");

    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"native-sys\", \"app\"]\n",
    )
    .expect("ws manifest");

    fs::write(
        sys_dir.join("Cargo.toml"),
        "[package]\nname = \"native-sys\"\nversion = \"0.1.0\"\nedition = \"2021\"\nlinks = \"my-native\"\n",
    )
    .expect("sys manifest");
    fs::write(
        sys_dir.join("build.rs"),
        "fn main() { println!(\"cargo::metadata=include-dir=/opt/native/inc\"); }\n",
    )
    .expect("sys build.rs");
    fs::write(sys_dir.join("src/lib.rs"), "pub fn ok() {}\n").expect("sys lib.rs");

    fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         \n[dependencies]\nnative-sys = { path = \"../native-sys\" }\n",
    )
    .expect("app manifest");
    fs::write(
        app_dir.join("build.rs"),
        "fn main() {\n\
         let val = std::env::var(\"DEP_MY_NATIVE_INCLUDE_DIR\").expect(\"missing DEP var\");\n\
         println!(\"cargo::rustc-env=GOT_DEP={val}\");\n\
         }\n",
    )
    .expect("app build.rs");
    fs::write(
        app_dir.join("src/main.rs"),
        "fn main() { native_sys::ok(); println!(\"{}\", env!(\"GOT_DEP\")); }\n",
    )
    .expect("app main.rs");

    let output = run(&["run", "--manifest-path", &root.to_string_lossy()]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("/opt/native/inc"),
        "stdout: {}",
        stdout(&output)
    );
}

#[test]
fn gc_command_prunes_cas_and_supports_dry_run() {
    let dir = tempfile::tempdir().expect("temp dir");
    let home = dir.path().join("home");
    write_pool_crate(
        &home,
        CHECKSUM,
        "gc_dep",
        "0.1.0",
        "[package]\nname = \"gc_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        &[("src/lib.rs", "pub fn val() -> u32 { 1 }\n")],
    );

    let lockfile = format!(
        "version = 4\n\
         \n\
         [[package]]\n\
         name = \"app\"\n\
         version = \"0.1.0\"\n\
         dependencies = [\n\
         \x20\"gc_dep\",\n\
         ]\n\
         \n\
         [[package]]\n\
         name = \"gc_dep\"\n\
         version = \"0.1.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         checksum = \"{CHECKSUM}\"\n"
    );
    let project = locked_project(
        dir.path(),
        "gc_dep = \"0.1.0\"\n",
        "fn main() { println!(\"{}\", gc_dep::val()); }\n",
        &lockfile,
    );

    let built = run_with_home(
        &["build", "--manifest-path", &project.to_string_lossy()],
        &home,
    );
    assert!(built.status.success(), "stderr: {}", stderr(&built));

    let dry = run_with_home(&["gc", "--max-size", "0", "--dry-run"], &home);
    assert!(dry.status.success(), "stderr: {}", stderr(&dry));
    let dry_out = stdout(&dry);
    let actions: usize = dry_out
        .split("would remove ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| panic!("no action count in: {dry_out}"));
    assert!(actions > 0, "stdout: {dry_out}");

    let pruned = run_with_home(&["gc", "--max-size", "0"], &home);
    assert!(pruned.status.success(), "stderr: {}", stderr(&pruned));
    assert!(
        stdout(&pruned).contains(&format!("removed {actions} actions")),
        "stdout: {}",
        stdout(&pruned)
    );
}

#[test]
fn metadata_command_prints_cargo_shaped_json() {
    let dir = fixture("minimal-bin");
    let project = path(&dir, "minimal-bin");

    let output = run(&["metadata", "--manifest-path", &project]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let value: serde_json::Value = serde_json::from_str(&stdout(&output)).expect("valid JSON");
    assert_eq!(value["version"], 1);
    assert_eq!(value["packages"].as_array().expect("packages").len(), 1);
    assert_eq!(
        value["workspace_members"]
            .as_array()
            .expect("members")
            .len(),
        1
    );
    assert_eq!(
        value["resolve"]["nodes"].as_array().expect("nodes").len(),
        1
    );
}

#[test]
fn metadata_no_deps_omits_resolve() {
    let dir = fixture("minimal-bin");
    let project = path(&dir, "minimal-bin");

    let output = run(&["metadata", "--manifest-path", &project, "--no-deps"]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let value: serde_json::Value = serde_json::from_str(&stdout(&output)).expect("valid JSON");
    assert!(value["resolve"].is_null());
}

#[test]
fn ide_writes_rust_project_json() {
    let dir = fixture("mini-workspace");
    let project = path(&dir, "mini-workspace");
    let out = dir.path().join("rust-project.json");

    let output = run(&[
        "ide",
        "rust-project",
        "--manifest-path",
        &project,
        "--output",
        &out.to_string_lossy(),
    ]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let value: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&out).expect("written file")).expect("valid JSON");
    assert!(value["sysroot"].is_string());
    let crates = value["crates"].as_array().expect("crates");
    assert!(crates.len() >= 2, "crates: {crates:?}");
    assert!(
        crates
            .iter()
            .any(|entry| entry["is_workspace_member"] == true)
    );
    assert!(crates.iter().any(|entry| {
        entry["deps"]
            .as_array()
            .is_some_and(|deps| !deps.is_empty())
    }));
}

#[test]
fn build_honors_target_dir_override() {
    let dir = fixture("minimal-bin");
    let project = path(&dir, "minimal-bin");
    let shared = dir.path().join("shared-target");

    let output = run(&[
        "build",
        "--manifest-path",
        &project,
        "--target-dir",
        &shared.to_string_lossy(),
    ]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(
        shared.join("debug").is_dir(),
        "artifacts go to the override"
    );
    assert!(
        !dir.path().join("minimal-bin").join("target").exists(),
        "the workspace target dir stays untouched"
    );
}

#[test]
fn target_dir_env_var_is_used() {
    let dir = fixture("minimal-bin");
    let project = path(&dir, "minimal-bin");
    let shared = dir.path().join("env-target");

    let output = run_with_env(
        &["build", "--manifest-path", &project],
        "OPENBUILD_TARGET_DIR",
        &shared,
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(shared.join("debug").is_dir());
}

#[test]
fn worktrees_sharing_a_target_dir_reuse_artifacts() {
    let home = tempfile::tempdir().expect("home");
    let first = fixture("minimal-bin");
    let second = fixture("minimal-bin");
    let shared = first.path().join("shared-target");
    let shared = shared.to_string_lossy().into_owned();

    let one = run_with_home(
        &[
            "build",
            "--manifest-path",
            &path(&first, "minimal-bin"),
            "--target-dir",
            &shared,
        ],
        home.path(),
    );
    assert!(one.status.success(), "stderr: {}", stderr(&one));

    let two = run_with_home(
        &[
            "build",
            "--manifest-path",
            &path(&second, "minimal-bin"),
            "--target-dir",
            &shared,
        ],
        home.path(),
    );
    assert!(two.status.success(), "stderr: {}", stderr(&two));
    assert!(
        stdout(&two).contains("0 compiled"),
        "second worktree reuses the shared target: {}",
        stdout(&two)
    );
}

#[test]
fn clean_honors_target_dir_override() {
    let dir = fixture("minimal-bin");
    let project = path(&dir, "minimal-bin");
    let shared = dir.path().join("clean-target");

    assert!(
        run(&[
            "build",
            "--manifest-path",
            &project,
            "--target-dir",
            &shared.to_string_lossy(),
        ])
        .status
        .success()
    );

    let output = run(&[
        "clean",
        "--manifest-path",
        &project,
        "--target-dir",
        &shared.to_string_lossy(),
    ]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(!shared.join("debug").exists());
}
