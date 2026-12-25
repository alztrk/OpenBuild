//! Shared project scaffolding used by `init` and `new`.

use std::path::Path;

/// Values for the freshly written `Cargo.toml` and `src/main.rs`.
pub(crate) struct Scaffold {
    /// Package name.
    pub name: String,
    /// Package version.
    pub version: String,
    /// Rust edition.
    pub edition: String,
    /// License expression.
    pub license: String,
    /// MSRV.
    pub rust_version: String,
}

/// Creates a new project: writes `Cargo.toml` and the default `src/main.rs`.
///
/// The directory is reused as-is; only missing files are created.
pub(crate) fn create_project(dir: &Path, scaffold: &Scaffold) -> Result<(), String> {
    let manifest_file = dir.join("Cargo.toml");

    // Write Cargo.toml with explicit values (not workspace syntax, since this
    // is a new project).
    let cargo_toml = format!(
        "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"{edition}\"\nlicense = \"{license}\"\nrust-version = \"{rust_version}\"\n\n[lints]\nworkspace = true\n",
        name = scaffold.name,
        version = scaffold.version,
        edition = scaffold.edition,
        license = scaffold.license,
        rust_version = scaffold.rust_version,
    );

    std::fs::write(&manifest_file, cargo_toml)
        .map_err(|error| format!("failed to write Cargo.toml: {error}"))?;

    // Create default directory structure
    let src_dir = dir.join("src");
    let main_path = src_dir.join("main.rs");
    std::fs::create_dir_all(&src_dir)
        .map_err(|error| format!("failed to create src dir: {error}"))?;
    std::fs::write(&main_path, "fn main() {\n}\n")
        .map_err(|error| format!("failed to write main.rs: {error}"))?;

    println!("  manifest: {}", manifest_file.display());
    println!("  entry: {}", main_path.display());

    Ok(())
}
