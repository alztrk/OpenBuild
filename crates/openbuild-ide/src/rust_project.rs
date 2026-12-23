//! `rust-project.json` generation for `rust-analyzer`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use openbuild_engine::{BuildError, Session};
use openbuild_manifest::{Package, Target, TargetKind};
use openbuild_resolve::PackageKey;
use serde_json::{Map, Value, json};

/// Renders a `rust-project.json` describing every crate of the session.
///
/// `target_dir` is the workspace target directory, used to point
/// `rust-analyzer` at build script output and proc-macro libraries.
///
/// # Errors
///
/// Returns an error when a package source cannot be loaded.
pub fn render(session: &Session<'_>, target_dir: &Path) -> Result<Value, BuildError> {
    let packages = session.packages()?;

    let mut entries: Vec<(&PackageKey, &Package, &Target)> = Vec::new();
    let mut lib_index: BTreeMap<PackageKey, usize> = BTreeMap::new();

    // Libraries and proc-macros first, so every dependency has an index.
    for (key, package) in &packages {
        if let Some(target) = package
            .targets
            .iter()
            .find(|target| matches!(target.kind, TargetKind::Lib | TargetKind::ProcMacro))
        {
            lib_index.insert(key.clone(), entries.len());
            entries.push((key, package, target));
        }
    }
    // Then binaries of workspace members.
    for (key, package) in &packages {
        if key.source.is_some() {
            continue;
        }
        for target in &package.targets {
            if target.kind == TargetKind::Bin {
                entries.push((key, package, target));
            }
        }
    }

    let crates: Vec<Value> = entries
        .iter()
        .map(|(key, package, target)| {
            crate_json(session, &lib_index, key, package, target, target_dir)
        })
        .collect();

    let mut root = Map::new();
    root.insert(
        "sysroot".to_owned(),
        Value::String(session.toolchain.sysroot().to_string_lossy().into_owned()),
    );
    let sysroot_src = session
        .toolchain
        .sysroot()
        .join("lib")
        .join("rustlib")
        .join("src")
        .join("rust")
        .join("library");
    if sysroot_src.is_dir() {
        root.insert(
            "sysroot_src".to_owned(),
            Value::String(sysroot_src.to_string_lossy().into_owned()),
        );
    }
    root.insert("crates".to_owned(), Value::Array(crates));

    Ok(Value::Object(root))
}

#[allow(clippy::too_many_arguments)] // one crate entry from graph data
fn crate_json(
    session: &Session<'_>,
    lib_index: &BTreeMap<PackageKey, usize>,
    key: &PackageKey,
    package: &Package,
    target: &Target,
    target_dir: &Path,
) -> Value {
    let mut deps: BTreeSet<(usize, String)> = BTreeSet::new();

    if let Some(resolved) = session.resolution.packages.get(key) {
        for dependency in &resolved.dependencies {
            let Some(&index) = lib_index.get(dependency) else {
                continue;
            };
            let names: Vec<String> = package
                .dependencies
                .iter()
                .filter(|declaration| declaration.package_name() == dependency.name)
                .map(|declaration| declaration.name.clone())
                .collect();

            if names.is_empty() {
                deps.insert((index, dependency.name.replace('-', "_")));
            } else {
                for name in names {
                    deps.insert((index, name));
                }
            }
        }
    }

    // A binary can use its own package's library.
    if target.kind == TargetKind::Bin {
        if let Some(&index) = lib_index.get(key) {
            if let Some(library) = package
                .targets
                .iter()
                .find(|candidate| matches!(candidate.kind, TargetKind::Lib | TargetKind::ProcMacro))
            {
                deps.insert((index, library.name.replace('-', "_")));
            }
        }
    }

    let deps: Vec<Value> = deps
        .into_iter()
        .map(|(index, name)| json!({"crate": index, "name": name}))
        .collect();

    let env = if package.build_script().is_some() {
        json!({"OUT_DIR": out_dir(target_dir, package).to_string_lossy()})
    } else {
        json!({})
    };

    let proc_macro_dylib_path = if target.kind == TargetKind::ProcMacro {
        proc_macro_dylib(target_dir, &target.name).map_or(Value::Null, |path| {
            Value::String(path.to_string_lossy().into_owned())
        })
    } else {
        Value::Null
    };

    json!({
        "display_name": target.name,
        "root_module": target.src_path.to_string_lossy().replace('\\', "/"),
        "source": {"directory": absolute(&package.root).to_string_lossy()},
        "edition": package.edition.as_str(),
        "deps": deps,
        "cfg": cfg_list(session, key),
        "env": env,
        "is_workspace_member": key.source.is_none(),
        "proc_macro_dylib_path": proc_macro_dylib_path,
    })
}

fn cfg_list(session: &Session<'_>, key: &PackageKey) -> Vec<String> {
    let mut cfgs = Vec::new();

    for (name, values) in session.toolchain.cfg() {
        if values.is_empty() {
            cfgs.push(name.clone());
        } else {
            for value in values {
                cfgs.push(format!("{name}=\"{value}\""));
            }
        }
    }

    if let Some(resolved) = session.resolution.packages.get(key) {
        for feature in &resolved.features {
            cfgs.push(format!("feature=\"{feature}\""));
        }
    }

    cfgs.sort();
    cfgs.dedup();

    cfgs
}

/// Directory `OUT_DIR` points to for a package with a build script.
fn out_dir(target_dir: &Path, package: &Package) -> PathBuf {
    target_dir
        .join("debug")
        .join("build")
        .join(format!(
            "{}-{}",
            package.name,
            package.version.to_string().replace('.', "_")
        ))
        .join("out")
}

/// Compiled proc-macro library for `crate_name`, if it was built.
fn proc_macro_dylib(target_dir: &Path, crate_name: &str) -> Option<PathBuf> {
    let deps = target_dir.join("debug").join("deps");
    let prefix = format!("lib{}", crate_name.replace('-', "_"));
    let mut found: Vec<PathBuf> = std::fs::read_dir(deps)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            let matches_name = path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| name.starts_with(&prefix));
            let is_library = path
                .extension()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|extension| matches!(extension, "dll" | "so" | "dylib"));

            matches_name && is_library
        })
        .collect();
    found.sort();

    found.pop()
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

    use super::render;

    #[test]
    fn describes_crates_and_their_dependencies() {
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
        let platform = Platform::host();
        let resolution = resolve(&workspace, &platform).expect("resolves");
        let toolchain = Toolchain::discover().expect("rustc is installed");
        let session = Session::new(&workspace, &resolution, &toolchain, &platform);

        let project = render(&session, &root.join("target")).expect("renders");
        let crates = project["crates"].as_array().expect("crates");
        assert_eq!(crates.len(), 2, "one lib and one bin: {crates:#?}");

        let app = crates
            .iter()
            .find(|entry| entry["display_name"] == "app")
            .expect("app crate");
        assert_eq!(app["is_workspace_member"], true);
        assert_eq!(app["edition"], "2021");
        assert!(
            app["deps"]
                .as_array()
                .expect("deps")
                .iter()
                .any(|dependency| dependency["name"] == "util"),
            "{app:#?}"
        );

        let util = crates
            .iter()
            .find(|entry| entry["display_name"] == "util")
            .expect("util crate");
        assert!(
            util["cfg"]
                .as_array()
                .expect("cfg")
                .iter()
                .any(|cfg| cfg == "feature=\"extra\""),
            "{util:#?}"
        );
    }
}
