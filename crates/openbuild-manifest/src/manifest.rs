//! Loading of `Cargo.toml`, native `openbuild.toml` and lockfiles into the
//! shared workspace model.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use semver::{Version, VersionReq};
use toml::Value;
use toml::map::Map;

use crate::discovery::{self, AutoDiscovery};
use crate::error::ManifestError;
use crate::lockfile::{self, Lockfile};
use crate::model::{
    Dependency, DependencyKind, DependencySource, Edition, Package, PackageMetadata, Profile,
    Resolver, Target, TargetKind, Workspace,
};

/// Manifest file names recognized in a directory, in priority order.
const MANIFEST_NAMES: [&str; 2] = ["openbuild.toml", "Cargo.toml"];

impl Workspace {
    /// Loads the workspace that contains `path`.
    ///
    /// `path` may be a directory or a manifest file. In a directory,
    /// `openbuild.toml` takes priority over `Cargo.toml`. If the manifest is a
    /// member of a workspace defined in an ancestor directory, that workspace
    /// is loaded instead.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ManifestError> {
        // Absolute paths everywhere: relative roots leak into build-script
        // working directories, OUT_DIR paths and target directories, where a
        // second join against the process cwd corrupts them.
        let absolute = std::path::absolute(path.as_ref()).map_err(|source| ManifestError::Io {
            path: path.as_ref().to_path_buf(),
            source,
        })?;
        let path = discovery::normalize_path(&absolute);
        let manifest_path = locate_manifest(&path)?;
        let root_manifest = find_workspace_root(&manifest_path)?;

        Self::load_root(&root_manifest)
    }

    /// Returns the lockfile in use, if any (`openbuild.lock` takes priority
    /// over `Cargo.lock`).
    #[must_use]
    pub fn lockfile_path(&self) -> Option<PathBuf> {
        lockfile::lockfile_candidates(&self.root)
            .into_iter()
            .find(|path| path.is_file())
    }

    /// Loads the lockfile in use, if any.
    pub fn load_lockfile(&self) -> Result<Option<Lockfile>, ManifestError> {
        self.lockfile_path().map(Lockfile::read).transpose()
    }

    fn load_root(root_manifest: &Path) -> Result<Self, ManifestError> {
        let root = workspace_root_of(root_manifest);
        let value = read_manifest(root_manifest)?;

        let workspace_table = optional_table(&value, "workspace", root_manifest)?;
        let package_table = optional_table(&value, "package", root_manifest)?;

        let (metadata, workspace_dependencies) =
            parse_shared_tables(workspace_table, root_manifest)?;

        let exclude = string_list(
            workspace_table.and_then(|table| table.get("exclude")),
            "workspace.exclude",
            root_manifest,
        )?;
        let member_patterns = string_list(
            workspace_table.and_then(|table| table.get("members")),
            "workspace.members",
            root_manifest,
        )?;
        let default_members = string_list(
            workspace_table.and_then(|table| table.get("default-members")),
            "workspace.default-members",
            root_manifest,
        )?;

        let member_dirs =
            collect_member_dirs(&root, &member_patterns, &exclude, package_table.is_some())?;

        let mut packages = Vec::new();

        for dir in member_dirs {
            let member_manifest = locate_manifest(&dir)?;
            let member_value = read_manifest(&member_manifest)?;

            packages.push(parse_package(
                &dir,
                &member_manifest,
                &member_value,
                &metadata,
                &workspace_dependencies,
            )?);
        }

        packages.sort_by(|left, right| (&left.name, &left.root).cmp(&(&right.name, &right.root)));

        let resolver = parse_resolver(workspace_table, package_table, root_manifest)?;

        let profiles = parse_profiles(&value, root_manifest)?;

        Ok(Self {
            root,
            manifest_path: root_manifest.to_path_buf(),
            resolver,
            packages,
            default_members,
            exclude,
            dependencies: workspace_dependencies,
            package: metadata,
            profiles,
        })
    }
}

fn parse_shared_tables(
    workspace_table: Option<&Map<String, Value>>,
    manifest_path: &Path,
) -> Result<(PackageMetadata, BTreeMap<String, Dependency>), ManifestError> {
    let metadata = match workspace_table.and_then(|table| table.get("package")) {
        Some(value) => parse_package_metadata(value, manifest_path)?,
        None => PackageMetadata::default(),
    };

    let dependencies = match workspace_table.and_then(|table| table.get("dependencies")) {
        Some(Value::Table(table)) => {
            let mut dependencies: BTreeMap<String, Dependency> = parse_dependency_table(
                table,
                DependencyKind::Normal,
                None,
                &BTreeMap::new(),
                manifest_path,
            )?
            .into_iter()
            .map(|dependency| (dependency.name.clone(), dependency))
            .collect();

            // Paths in `workspace.dependencies` are relative to the workspace
            // root, not to the member that inherits them.
            let workspace_root = manifest_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf();

            for dependency in dependencies.values_mut() {
                if let DependencySource::Path { path } = &mut dependency.source
                    && path.is_relative()
                {
                    *path = discovery::normalize_path(&workspace_root.join(&*path));
                }
            }

            dependencies
        }
        Some(_) => {
            return Err(invalid_field(
                manifest_path,
                "workspace.dependencies",
                "expected a table",
            ));
        }
        None => BTreeMap::new(),
    };

    Ok((metadata, dependencies))
}

fn parse_resolver(
    workspace_table: Option<&Map<String, Value>>,
    package_table: Option<&Map<String, Value>>,
    manifest_path: &Path,
) -> Result<Resolver, ManifestError> {
    match workspace_table.and_then(|table| table.get("resolver")) {
        Some(Value::String(resolver)) => Resolver::parse(resolver).ok_or_else(|| {
            invalid_field(
                manifest_path,
                "workspace.resolver",
                &format!("unknown resolver `{resolver}`"),
            )
        }),
        Some(_) => Err(invalid_field(
            manifest_path,
            "workspace.resolver",
            "expected a string",
        )),
        None => {
            let edition = package_table
                .and_then(|table| table.get("edition"))
                .and_then(Value::as_str)
                .and_then(Edition::parse)
                .unwrap_or_default();

            Ok(Resolver::for_edition(edition))
        }
    }
}

fn collect_member_dirs(
    root: &Path,
    members: &[String],
    exclude: &[String],
    include_root: bool,
) -> Result<Vec<PathBuf>, ManifestError> {
    let mut dirs = discovery::expand_members(root, members, exclude)?;

    if include_root && !discovery::is_excluded(".", exclude) {
        dirs.push(root.to_path_buf());
        dirs.sort();
        dirs.dedup();
    }

    Ok(dirs)
}

/// Loads a single package manifest without workspace context.
///
/// Workspace inheritance (`field.workspace = true`) is not available here;
/// use [`Workspace::load`] for packages that belong to a workspace.
pub fn load_package(path: &Path) -> Result<Package, ManifestError> {
    let manifest_path = locate_manifest(path)?;
    let root = manifest_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let value = read_manifest(&manifest_path)?;

    // Resolve workspace inheritance: when this manifest is a member of a
    // workspace defined in an ancestor directory, inherit that workspace's
    // shared `[workspace.package]` metadata and `[workspace.dependencies]`
    // table, mirroring `Workspace::load`. Standalone manifests (registry
    // packages) have no workspace ancestor and keep the defaults.
    let root_manifest = find_workspace_root(&manifest_path)?;
    let (metadata, workspace_dependencies) = if root_manifest == manifest_path {
        (PackageMetadata::default(), BTreeMap::new())
    } else {
        let root_value = read_manifest(&root_manifest)?;
        let workspace_table = optional_table(&root_value, "workspace", &root_manifest)?;
        parse_shared_tables(workspace_table, &root_manifest)?
    };

    parse_package(
        &root,
        &manifest_path,
        &value,
        &metadata,
        &workspace_dependencies,
    )
}

/// Finds the manifest file for `path` (file or directory).
fn locate_manifest(path: &Path) -> Result<PathBuf, ManifestError> {
    if path.is_file() {
        return Ok(path.to_path_buf());
    }

    for name in MANIFEST_NAMES {
        let candidate = path.join(name);

        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    Err(ManifestError::MissingManifest {
        path: path.to_path_buf(),
    })
}

/// Reads a manifest into a TOML table.
fn read_manifest(path: &Path) -> Result<Map<String, Value>, ManifestError> {
    let content = fs::read_to_string(path).map_err(|source| ManifestError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    toml::from_str(&content).map_err(|source| ManifestError::Toml {
        path: path.to_path_buf(),
        source: Box::new(source),
    })
}

/// Walks up from `manifest_path` to find the workspace root manifest.
/// Directory containing `manifest_path`.
///
/// `Path::parent` returns an empty path for a bare file name such as
/// `Cargo.toml`; the current directory is the correct root in that case.
fn workspace_root_of(manifest_path: &Path) -> PathBuf {
    manifest_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

fn find_workspace_root(manifest_path: &Path) -> Result<PathBuf, ManifestError> {
    let value = read_manifest(manifest_path)?;

    if value.contains_key("workspace") {
        return Ok(manifest_path.to_path_buf());
    }

    let Some(manifest_dir) = manifest_path.parent() else {
        return Ok(manifest_path.to_path_buf());
    };

    for ancestor in manifest_dir.ancestors().skip(1) {
        for name in MANIFEST_NAMES {
            let candidate = ancestor.join(name);

            if !candidate.is_file() {
                continue;
            }

            let candidate_value = read_manifest(&candidate)?;

            let Some(Value::Table(workspace)) = candidate_value.get("workspace") else {
                continue;
            };

            let exclude = string_list(workspace.get("exclude"), "workspace.exclude", &candidate)?;
            let relative = discovery::relative_path(ancestor, manifest_dir);

            if !discovery::is_excluded(&relative, &exclude) {
                return Ok(candidate);
            }
        }
    }

    Ok(manifest_path.to_path_buf())
}

#[allow(clippy::too_many_lines)] // one manifest table walk
fn parse_package(
    root: &Path,
    manifest_path: &Path,
    value: &Map<String, Value>,
    metadata: &PackageMetadata,
    workspace_dependencies: &BTreeMap<String, Dependency>,
) -> Result<Package, ManifestError> {
    let package = value
        .get("package")
        .and_then(Value::as_table)
        .ok_or_else(|| ManifestError::MissingField {
            path: manifest_path.to_path_buf(),
            field: "package".to_owned(),
        })?;

    let name = package
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| ManifestError::MissingField {
            path: manifest_path.to_path_buf(),
            field: "package.name".to_owned(),
        })?
        .to_owned();

    let workspace_version = metadata.version.as_ref().map(ToString::to_string);
    let version = match inherited_string(
        package.get("version"),
        workspace_version.as_deref(),
        "package.version",
        manifest_path,
    )? {
        Some(version) => Version::parse(&version).map_err(|source| ManifestError::Version {
            path: manifest_path.to_path_buf(),
            version,
            source,
        })?,
        None => {
            return Err(ManifestError::MissingField {
                path: manifest_path.to_path_buf(),
                field: "package.version".to_owned(),
            });
        }
    };

    let edition = match inherited_string(
        package.get("edition"),
        metadata.edition.map(Edition::as_str),
        "package.edition",
        manifest_path,
    )? {
        Some(edition) => Edition::parse(&edition).ok_or_else(|| {
            invalid_field(
                manifest_path,
                "package.edition",
                &format!("unknown edition `{edition}`"),
            )
        })?,
        None => Edition::default(),
    };

    let rust_version = inherited_string(
        package.get("rust-version"),
        metadata.rust_version.as_deref(),
        "package.rust-version",
        manifest_path,
    )?;
    let license = inherited_string(
        package.get("license"),
        metadata.license.as_deref(),
        "package.license",
        manifest_path,
    )?;
    let links = package
        .get("links")
        .map(|value| expect_str(value, "package.links", manifest_path).map(str::to_owned))
        .transpose()?;
    let authors = inherited_list(
        package.get("authors"),
        metadata.authors.as_deref(),
        "package.authors",
        manifest_path,
    )?;
    let description = inherited_string(
        package.get("description"),
        metadata.description.as_deref(),
        "package.description",
        manifest_path,
    )?;
    let homepage = inherited_string(
        package.get("homepage"),
        metadata.homepage.as_deref(),
        "package.homepage",
        manifest_path,
    )?;
    let repository = inherited_string(
        package.get("repository"),
        metadata.repository.as_deref(),
        "package.repository",
        manifest_path,
    )?;
    let documentation = inherited_string(
        package.get("documentation"),
        metadata.documentation.as_deref(),
        "package.documentation",
        manifest_path,
    )?;

    let dependencies = collect_dependencies(value, workspace_dependencies, manifest_path)?;
    let features = parse_features(value, manifest_path)?;
    let targets = collect_targets(root, &name, package, value, manifest_path)?;

    Ok(Package {
        name,
        version,
        edition,
        rust_version,
        license,
        authors,
        description,
        homepage,
        repository,
        documentation,
        links,
        root: root.to_path_buf(),
        manifest_path: manifest_path.to_path_buf(),
        targets,
        dependencies,
        features,
    })
}

fn collect_dependencies(
    value: &Map<String, Value>,
    workspace_dependencies: &BTreeMap<String, Dependency>,
    manifest_path: &Path,
) -> Result<Vec<Dependency>, ManifestError> {
    let mut dependencies = Vec::new();

    let kinds = [
        DependencyKind::Normal,
        DependencyKind::Dev,
        DependencyKind::Build,
    ];

    for kind in kinds {
        match value.get(kind.section()) {
            Some(Value::Table(table)) => dependencies.extend(parse_dependency_table(
                table,
                kind,
                None,
                workspace_dependencies,
                manifest_path,
            )?),
            Some(_) => {
                return Err(invalid_field(
                    manifest_path,
                    kind.section(),
                    "expected a table",
                ));
            }
            None => {}
        }
    }

    if let Some(target_value) = value.get("target") {
        let target_table = target_value
            .as_table()
            .ok_or_else(|| invalid_field(manifest_path, "target", "expected a table"))?;

        for (target_key, target_value) in target_table {
            let per_target = target_value.as_table().ok_or_else(|| {
                invalid_field(
                    manifest_path,
                    &format!("target.{target_key}"),
                    "expected a table",
                )
            })?;

            for kind in kinds {
                if let Some(Value::Table(table)) = per_target.get(kind.section()) {
                    dependencies.extend(parse_dependency_table(
                        table,
                        kind,
                        Some(target_key.as_str()),
                        workspace_dependencies,
                        manifest_path,
                    )?);
                }
            }
        }
    }

    dependencies.sort_by(|left, right| {
        (
            left.kind,
            &left.name,
            left.target.as_ref().map_or("", String::as_str),
        )
            .cmp(&(
                right.kind,
                &right.name,
                right.target.as_ref().map_or("", String::as_str),
            ))
    });

    Ok(dependencies)
}

fn collect_targets(
    root: &Path,
    package_name: &str,
    package: &Map<String, Value>,
    value: &Map<String, Value>,
    manifest_path: &Path,
) -> Result<Vec<Target>, ManifestError> {
    let mut targets = parse_explicit_targets(value, package_name, manifest_path)?;

    let auto = AutoDiscovery {
        bins: auto_flag(package, "autobins", manifest_path)?,
        tests: auto_flag(package, "autotests", manifest_path)?,
        examples: auto_flag(package, "autoexamples", manifest_path)?,
        benches: auto_flag(package, "autobenches", manifest_path)?,
    };

    for discovered in discovery::discover_targets(root, package_name, auto) {
        // Cargo's target auto-discovery rules: an explicit `[lib]` (plain or
        // proc-macro) replaces the discovered library target, and an
        // explicit target suppresses a discovered target of the same kind
        // at the same source path (e.g. `[[bin]] name = "App",
        // path = "src/main.rs"` replaces the default `src/main.rs` binary
        // rather than adding a second one).
        let duplicate = if discovered.kind == TargetKind::Lib {
            targets
                .iter()
                .any(|target| matches!(target.kind, TargetKind::Lib | TargetKind::ProcMacro))
        } else {
            let discovered_path = discovery::normalize_path(&discovered.src_path);
            targets.iter().any(|target| {
                target.kind == discovered.kind
                    && discovery::normalize_path(&target.src_path) == discovered_path
            })
        };

        if !duplicate {
            targets.push(discovered);
        }
    }

    match package.get("build") {
        Some(Value::Boolean(false)) => {}
        Some(Value::String(path)) => targets.push(Target {
            name: "build-script".to_owned(),
            kind: TargetKind::BuildScript,
            src_path: PathBuf::from(path),
        }),
        Some(_) => {
            return Err(invalid_field(
                manifest_path,
                "package.build",
                "expected a string or `false`",
            ));
        }
        None => {
            if root.join("build.rs").is_file() {
                targets.push(Target {
                    name: "build-script".to_owned(),
                    kind: TargetKind::BuildScript,
                    src_path: PathBuf::from("build.rs"),
                });
            }
        }
    }

    targets.sort_by(|left, right| {
        (left.kind, &left.name, &left.src_path).cmp(&(right.kind, &right.name, &right.src_path))
    });

    Ok(targets)
}

fn auto_flag(
    package: &Map<String, Value>,
    key: &str,
    manifest_path: &Path,
) -> Result<bool, ManifestError> {
    match package.get(key) {
        Some(Value::Boolean(enabled)) => Ok(*enabled),
        Some(_) => Err(invalid_field(manifest_path, key, "expected a boolean")),
        None => Ok(true),
    }
}

fn parse_explicit_targets(
    value: &Map<String, Value>,
    package_name: &str,
    manifest_path: &Path,
) -> Result<Vec<Target>, ManifestError> {
    let mut targets = Vec::new();

    if let Some(lib_value) = value.get("lib") {
        let lib = lib_value
            .as_table()
            .ok_or_else(|| invalid_field(manifest_path, "lib", "expected a table"))?;
        let name = lib
            .get("name")
            .and_then(Value::as_str)
            .map_or_else(|| package_name.replace('-', "_"), str::to_owned);
        let src_path = lib
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("src/lib.rs");
        let kind = match lib.get("proc-macro") {
            Some(Value::Boolean(true)) => TargetKind::ProcMacro,
            Some(Value::Boolean(false)) | None => TargetKind::Lib,
            Some(_) => {
                return Err(invalid_field(
                    manifest_path,
                    "lib.proc-macro",
                    "expected a boolean",
                ));
            }
        };

        targets.push(Target {
            name,
            kind,
            src_path: PathBuf::from(src_path),
        });
    }

    let sections = [
        ("bin", TargetKind::Bin, "src/bin"),
        ("test", TargetKind::Test, "tests"),
        ("example", TargetKind::Example, "examples"),
        ("bench", TargetKind::Bench, "benches"),
    ];

    for (section, kind, default_dir) in sections {
        let Some(Value::Array(items)) = value.get(section) else {
            if value.get(section).is_some() {
                return Err(invalid_field(
                    manifest_path,
                    section,
                    "expected an array of tables",
                ));
            }
            continue;
        };

        for item in items {
            let table = item.as_table().ok_or_else(|| {
                invalid_field(manifest_path, section, "expected an array of tables")
            })?;
            let name = table.get("name").and_then(Value::as_str).ok_or_else(|| {
                ManifestError::MissingField {
                    path: manifest_path.to_path_buf(),
                    field: format!("{section}.name"),
                }
            })?;
            let src_path = table.get("path").and_then(Value::as_str).map_or_else(
                || PathBuf::from(default_dir).join(format!("{name}.rs")),
                PathBuf::from,
            );

            targets.push(Target {
                name: name.to_owned(),
                kind,
                src_path,
            });
        }
    }

    Ok(targets)
}

fn parse_features(
    value: &Map<String, Value>,
    manifest_path: &Path,
) -> Result<BTreeMap<String, Vec<String>>, ManifestError> {
    let mut features = BTreeMap::new();

    let Some(features_value) = value.get("features") else {
        return Ok(features);
    };

    let table = features_value
        .as_table()
        .ok_or_else(|| invalid_field(manifest_path, "features", "expected a table"))?;

    for (name, entries) in table {
        features.insert(
            name.clone(),
            string_array(entries, &format!("features.{name}"), manifest_path)?,
        );
    }

    Ok(features)
}

fn parse_dependency_table(
    table: &Map<String, Value>,
    kind: DependencyKind,
    target: Option<&str>,
    workspace_dependencies: &BTreeMap<String, Dependency>,
    manifest_path: &Path,
) -> Result<Vec<Dependency>, ManifestError> {
    table
        .iter()
        .map(|(name, value)| {
            parse_dependency(
                name,
                value,
                kind,
                target,
                workspace_dependencies,
                manifest_path,
            )
        })
        .collect()
}

fn parse_dependency(
    name: &str,
    value: &Value,
    kind: DependencyKind,
    target: Option<&str>,
    workspace_dependencies: &BTreeMap<String, Dependency>,
    manifest_path: &Path,
) -> Result<Dependency, ManifestError> {
    let field = format!("dependencies.{name}");

    match value {
        Value::String(req) => Ok(Dependency {
            name: name.to_owned(),
            package: None,
            source: DependencySource::Registry {
                req: parse_version_req(name, req, manifest_path)?,
                registry: None,
            },
            kind,
            target: target.map(str::to_owned),
            features: Vec::new(),
            default_features: true,
            optional: false,
        }),
        Value::Table(table) => parse_dependency_entry(
            name,
            table,
            kind,
            target,
            workspace_dependencies,
            manifest_path,
        ),
        _ => Err(invalid_field(
            manifest_path,
            &field,
            "expected a version string or a table",
        )),
    }
}

fn parse_dependency_entry(
    name: &str,
    table: &Map<String, Value>,
    kind: DependencyKind,
    target: Option<&str>,
    workspace_dependencies: &BTreeMap<String, Dependency>,
    manifest_path: &Path,
) -> Result<Dependency, ManifestError> {
    let field = format!("dependencies.{name}");

    if table.get("workspace").and_then(Value::as_bool) == Some(true) {
        let mut dependency = workspace_dependencies.get(name).cloned().ok_or_else(|| {
            ManifestError::UnknownWorkspaceDependency {
                path: manifest_path.to_path_buf(),
                name: name.to_owned(),
            }
        })?;

        dependency.kind = kind;
        dependency.target = target.map(str::to_owned);

        if let Some(features) = table.get("features") {
            dependency.features.extend(string_array(
                features,
                &format!("{field}.features"),
                manifest_path,
            )?);
            dependency.features.sort();
            dependency.features.dedup();
        }

        if let Some(optional) = table.get("optional") {
            dependency.optional =
                expect_bool(optional, &format!("{field}.optional"), manifest_path)?;
        }

        if let Some(default_features) = table.get("default-features") {
            dependency.default_features = expect_bool(
                default_features,
                &format!("{field}.default-features"),
                manifest_path,
            )?;
        }

        return Ok(dependency);
    }

    let package = table
        .get("package")
        .map(|value| {
            expect_str(value, &format!("{field}.package"), manifest_path).map(str::to_owned)
        })
        .transpose()?;

    let source = if let Some(path) = table.get("path") {
        DependencySource::Path {
            path: PathBuf::from(expect_str(path, &format!("{field}.path"), manifest_path)?),
        }
    } else if let Some(git) = table.get("git") {
        let url = expect_str(git, &format!("{field}.git"), manifest_path)?.to_owned();
        let reference = ["branch", "tag", "rev"]
            .iter()
            .find_map(|key| table.get(*key).and_then(Value::as_str).map(str::to_owned));

        DependencySource::Git { url, reference }
    } else if let Some(req) = table.get("version") {
        let req = expect_str(req, &format!("{field}.version"), manifest_path)?;
        let registry = table
            .get("registry")
            .map(|value| {
                expect_str(value, &format!("{field}.registry"), manifest_path).map(str::to_owned)
            })
            .transpose()?;

        DependencySource::Registry {
            req: parse_version_req(name, req, manifest_path)?,
            registry,
        }
    } else {
        return Err(invalid_field(
            manifest_path,
            &field,
            "expected one of `version`, `path` or `git`",
        ));
    };

    let features = match table.get("features") {
        Some(features) => string_array(features, &format!("{field}.features"), manifest_path)?,
        None => Vec::new(),
    };

    let default_features = match table.get("default-features") {
        Some(value) => expect_bool(value, &format!("{field}.default-features"), manifest_path)?,
        None => true,
    };

    let optional = match table.get("optional") {
        Some(value) => expect_bool(value, &format!("{field}.optional"), manifest_path)?,
        None => false,
    };

    Ok(Dependency {
        name: name.to_owned(),
        package,
        source,
        kind,
        target: target.map(str::to_owned),
        features,
        default_features,
        optional,
    })
}

fn parse_version_req(
    name: &str,
    req: &str,
    manifest_path: &Path,
) -> Result<VersionReq, ManifestError> {
    VersionReq::parse(req).map_err(|source| ManifestError::VersionReq {
        path: manifest_path.to_path_buf(),
        name: name.to_owned(),
        req: req.to_owned(),
        source,
    })
}

fn parse_package_metadata(
    value: &Value,
    manifest_path: &Path,
) -> Result<PackageMetadata, ManifestError> {
    let table = value
        .as_table()
        .ok_or_else(|| invalid_field(manifest_path, "workspace.package", "expected a table"))?;

    let version = table
        .get("version")
        .map(|value| {
            let version = expect_str(value, "workspace.package.version", manifest_path)?;

            Version::parse(version).map_err(|source| ManifestError::Version {
                path: manifest_path.to_path_buf(),
                version: version.to_owned(),
                source,
            })
        })
        .transpose()?;

    let edition = table
        .get("edition")
        .map(|value| {
            let edition = expect_str(value, "workspace.package.edition", manifest_path)?;

            Edition::parse(edition).ok_or_else(|| {
                invalid_field(
                    manifest_path,
                    "workspace.package.edition",
                    &format!("unknown edition `{edition}`"),
                )
            })
        })
        .transpose()?;

    let rust_version = table
        .get("rust-version")
        .map(|value| {
            expect_str(value, "workspace.package.rust-version", manifest_path).map(str::to_owned)
        })
        .transpose()?;

    let license = table
        .get("license")
        .map(|value| {
            expect_str(value, "workspace.package.license", manifest_path).map(str::to_owned)
        })
        .transpose()?;

    let authors = table
        .get("authors")
        .map(|value| string_array(value, "workspace.package.authors", manifest_path))
        .transpose()?;

    let description = table
        .get("description")
        .map(|value| {
            expect_str(value, "workspace.package.description", manifest_path).map(str::to_owned)
        })
        .transpose()?;

    let homepage = table
        .get("homepage")
        .map(|value| {
            expect_str(value, "workspace.package.homepage", manifest_path).map(str::to_owned)
        })
        .transpose()?;

    let repository = table
        .get("repository")
        .map(|value| {
            expect_str(value, "workspace.package.repository", manifest_path).map(str::to_owned)
        })
        .transpose()?;

    let documentation = table
        .get("documentation")
        .map(|value| {
            expect_str(value, "workspace.package.documentation", manifest_path).map(str::to_owned)
        })
        .transpose()?;

    Ok(PackageMetadata {
        version,
        edition,
        rust_version,
        license,
        authors,
        description,
        homepage,
        repository,
        documentation,
    })
}

fn parse_profiles(
    value: &Map<String, Value>,
    manifest_path: &Path,
) -> Result<BTreeMap<String, Profile>, ManifestError> {
    let mut profiles = BTreeMap::new();

    let Some(profile_value) = value.get("profile") else {
        return Ok(profiles);
    };

    let table = profile_value
        .as_table()
        .ok_or_else(|| invalid_field(manifest_path, "profile", "expected a table"))?;

    for (name, profile) in table {
        let settings = profile.as_table().ok_or_else(|| {
            invalid_field(
                manifest_path,
                &format!("profile.{name}"),
                "expected a table",
            )
        })?;

        profiles.insert(
            name.clone(),
            Profile {
                name: name.clone(),
                settings: settings.clone().into_iter().collect(),
            },
        );
    }

    Ok(profiles)
}

fn optional_table<'a>(
    value: &'a Map<String, Value>,
    key: &str,
    manifest_path: &Path,
) -> Result<Option<&'a Map<String, Value>>, ManifestError> {
    match value.get(key) {
        Some(Value::Table(table)) => Ok(Some(table)),
        Some(_) => Err(invalid_field(manifest_path, key, "expected a table")),
        None => Ok(None),
    }
}

fn inherited_string(
    value: Option<&Value>,
    workspace_value: Option<&str>,
    field: &str,
    manifest_path: &Path,
) -> Result<Option<String>, ManifestError> {
    match value {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(Value::Table(table))
            if table.get("workspace").and_then(Value::as_bool) == Some(true) =>
        {
            workspace_value.map(str::to_owned).map(Some).ok_or_else(|| {
                ManifestError::MissingWorkspaceField {
                    path: manifest_path.to_path_buf(),
                    field: field.to_owned(),
                }
            })
        }
        Some(_) => Err(invalid_field(
            manifest_path,
            field,
            "expected a string or `{ workspace = true }`",
        )),
    }
}

fn string_list(
    value: Option<&Value>,
    field: &str,
    manifest_path: &Path,
) -> Result<Vec<String>, ManifestError> {
    match value {
        Some(value) => string_array(value, field, manifest_path),
        None => Ok(Vec::new()),
    }
}

/// Resolves a string-array field that may inherit the workspace value via
/// `{ workspace = true }`. Omitting the field entirely does not inherit,
/// matching Cargo.
fn inherited_list(
    value: Option<&Value>,
    workspace_value: Option<&[String]>,
    field: &str,
    manifest_path: &Path,
) -> Result<Vec<String>, ManifestError> {
    match value {
        None => Ok(Vec::new()),
        Some(Value::Table(table))
            if table.get("workspace").and_then(Value::as_bool) == Some(true) =>
        {
            Ok(workspace_value.map_or_else(Vec::new, <[String]>::to_vec))
        }
        Some(value) => string_array(value, field, manifest_path),
    }
}

fn string_array(
    value: &Value,
    field: &str,
    manifest_path: &Path,
) -> Result<Vec<String>, ManifestError> {
    let array = value
        .as_array()
        .ok_or_else(|| invalid_field(manifest_path, field, "expected an array of strings"))?;

    array
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| invalid_field(manifest_path, field, "expected an array of strings"))
        })
        .collect()
}

fn expect_str<'a>(
    value: &'a Value,
    field: &str,
    manifest_path: &Path,
) -> Result<&'a str, ManifestError> {
    value
        .as_str()
        .ok_or_else(|| invalid_field(manifest_path, field, "expected a string"))
}

fn expect_bool(value: &Value, field: &str, manifest_path: &Path) -> Result<bool, ManifestError> {
    value
        .as_bool()
        .ok_or_else(|| invalid_field(manifest_path, field, "expected a boolean"))
}

fn invalid_field(path: &Path, field: &str, message: &str) -> ManifestError {
    ManifestError::InvalidField {
        path: path.to_path_buf(),
        field: field.to_owned(),
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::model::{DependencyKind, DependencySource, Edition, Resolver, TargetKind};

    use super::{Workspace, workspace_root_of};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let unique = format!(
                "openbuild-manifest-{label}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(unique);
            fs::create_dir_all(&path).expect("create temp dir");

            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, relative: &str, content: &str) {
            let path = self.0.join(relative);

            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create parent dir");
            }

            fs::write(path, content).expect("write fixture file");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn loads_a_single_package_workspace() {
        let dir = TempDir::new("single");
        dir.write(
            "Cargo.toml",
            r#"
[package]
name = "minimal-bin"
version = "0.1.0"
edition = "2024"

[dependencies]
serde = { version = "1", features = ["derive"], optional = true }
"#,
        );
        dir.write("src/main.rs", "fn main() {}");

        let workspace = Workspace::load(dir.path()).expect("loads");

        assert_eq!(workspace.resolver, Resolver::V3);
        assert_eq!(workspace.packages.len(), 1);

        let package = &workspace.packages[0];
        assert_eq!(package.name, "minimal-bin");
        assert_eq!(package.edition, Edition::E2024);
        assert!(
            package
                .targets
                .iter()
                .any(|target| target.kind == TargetKind::Bin && target.name == "minimal-bin")
        );

        let serde = package
            .dependencies
            .iter()
            .find(|dependency| dependency.name == "serde")
            .expect("serde is declared");
        assert!(serde.optional);
        assert_eq!(serde.features, vec!["derive"]);
        assert!(matches!(serde.source, DependencySource::Registry { .. }));
    }

    #[test]
    fn inherits_workspace_fields_and_dependencies() {
        let dir = TempDir::new("inherit");
        dir.write(
            "Cargo.toml",
            r#"
[workspace]
resolver = "2"
members = ["crates/*", "tools/cli"]

[workspace.package]
version = "1.2.3"
edition = "2021"
license = "MIT"

[workspace.dependencies]
serde = { version = "1", features = ["derive"] }
core = { path = "crates/core" }
"#,
        );
        dir.write(
            "crates/core/Cargo.toml",
            r#"
[package]
name = "core"
version.workspace = true
edition.workspace = true
license.workspace = true
"#,
        );
        dir.write("crates/core/src/lib.rs", "");
        dir.write(
            "tools/cli/Cargo.toml",
            r#"
[package]
name = "cli"
version.workspace = true
edition.workspace = true

[dependencies]
serde = { workspace = true, features = ["extra"] }
core = { workspace = true }
"#,
        );
        dir.write("tools/cli/src/main.rs", "fn main() {}");

        let workspace = Workspace::load(dir.path()).expect("loads");

        assert_eq!(workspace.resolver, Resolver::V2);
        assert_eq!(workspace.packages.len(), 2);

        let cli = workspace.member("cli").expect("cli is a member");
        assert_eq!(cli.version.to_string(), "1.2.3");
        assert_eq!(cli.edition, Edition::E2021);

        let core_package = workspace.member("core").expect("core is a member");
        assert_eq!(core_package.license.as_deref(), Some("MIT"));

        let serde = cli
            .dependencies
            .iter()
            .find(|dependency| dependency.name == "serde")
            .expect("serde is inherited");
        assert_eq!(serde.features, vec!["derive", "extra"]);

        let core = cli
            .dependencies
            .iter()
            .find(|dependency| dependency.name == "core")
            .expect("core is inherited");
        assert!(matches!(core.source, DependencySource::Path { .. }));
    }

    #[test]
    fn parses_target_specific_and_kinded_dependencies() {
        let dir = TempDir::new("targets");
        dir.write(
            "Cargo.toml",
            r#"
[package]
name = "demo"
version = "0.1.0"

[dependencies]
nom = "7"

[dev-dependencies]
pretty_assertions = "1"

[build-dependencies]
cc = "1"

[target.'cfg(windows)'.dependencies]
windows = "0.62"

[target.x86_64-unknown-linux-gnu.dependencies]
inotify = "0.10"
"#,
        );
        dir.write("src/lib.rs", "");

        let workspace = Workspace::load(dir.path()).expect("loads");
        let package = &workspace.packages[0];

        let windows = package
            .dependencies
            .iter()
            .find(|dependency| dependency.name == "windows")
            .expect("windows dep");
        assert_eq!(windows.target.as_deref(), Some("cfg(windows)"));

        let inotify = package
            .dependencies
            .iter()
            .find(|dependency| dependency.name == "inotify")
            .expect("inotify dep");
        assert_eq!(inotify.target.as_deref(), Some("x86_64-unknown-linux-gnu"));

        assert_eq!(package.dependencies_of_kind(DependencyKind::Dev).count(), 1);
        assert_eq!(
            package.dependencies_of_kind(DependencyKind::Build).count(),
            1
        );
    }

    #[test]
    fn prefers_openbuild_toml_over_cargo_toml() {
        let dir = TempDir::new("native");
        dir.write(
            "openbuild.toml",
            r#"
[package]
name = "native-demo"
version = "9.9.9"
edition = "2024"
"#,
        );
        dir.write(
            "Cargo.toml",
            r#"
[package]
name = "cargo-demo"
version = "0.1.0"
"#,
        );

        let workspace = Workspace::load(dir.path()).expect("loads");

        assert_eq!(workspace.packages[0].name, "native-demo");
        assert_eq!(workspace.packages[0].version.to_string(), "9.9.9");
    }

    #[test]
    fn honors_workspace_excludes() {
        let dir = TempDir::new("exclude");
        dir.write(
            "Cargo.toml",
            r#"
[workspace]
members = ["crates/*"]
exclude = ["crates/skip"]
"#,
        );
        dir.write(
            "crates/included/Cargo.toml",
            "[package]\nname = \"included\"\nversion = \"0.1.0\"\n",
        );
        dir.write(
            "crates/skip/Cargo.toml",
            "[package]\nname = \"skip\"\nversion = \"0.1.0\"\n",
        );

        let workspace = Workspace::load(dir.path()).expect("loads");

        assert_eq!(workspace.packages.len(), 1);
        assert_eq!(workspace.packages[0].name, "included");
    }

    #[test]
    fn detects_proc_macro_targets() {
        let dir = TempDir::new("proc-macro");
        dir.write(
            "Cargo.toml",
            "[package]
name = \"macros\"
version = \"0.1.0\"

[lib]
proc-macro = true
",
        );
        dir.write("src/lib.rs", "");

        let workspace = Workspace::load(dir.path()).expect("loads");
        let kinds: Vec<TargetKind> = workspace.packages[0]
            .targets
            .iter()
            .map(|target| target.kind)
            .collect();

        assert_eq!(kinds, [TargetKind::ProcMacro]);
    }

    #[test]
    fn discovers_conventional_targets() {
        let dir = TempDir::new("discover");
        dir.write(
            "Cargo.toml",
            "[package]\nname = \"demo-pkg\"\nversion = \"0.1.0\"\n",
        );
        dir.write("src/lib.rs", "");
        dir.write("src/main.rs", "fn main() {}");
        dir.write("src/bin/tool.rs", "fn main() {}");
        dir.write("tests/integration.rs", "");
        dir.write("examples/demo.rs", "fn main() {}");
        dir.write("benches/bench.rs", "");
        dir.write("build.rs", "fn main() {}");

        let workspace = Workspace::load(dir.path()).expect("loads");
        let package = &workspace.packages[0];
        let kinds: Vec<TargetKind> = package.targets.iter().map(|target| target.kind).collect();

        assert!(kinds.contains(&TargetKind::Lib));
        assert!(kinds.contains(&TargetKind::Bin));
        assert!(kinds.contains(&TargetKind::Test));
        assert!(kinds.contains(&TargetKind::Example));
        assert!(kinds.contains(&TargetKind::Bench));
        assert!(kinds.contains(&TargetKind::BuildScript));
        assert_eq!(
            package
                .build_script()
                .map(|target| target.src_path.as_path()),
            Some(Path::new("build.rs"))
        );
    }

    #[test]
    fn explicit_bin_replaces_discovered_main_bin() {
        let dir = TempDir::new("explicit-bin");
        dir.write(
            "Cargo.toml",
            r#"[package]
name = "demo-pkg"
version = "0.1.0"

[[bin]]
name = "Demo"
path = "src/main.rs"
"#,
        );
        dir.write("src/main.rs", "fn main() {}");

        let workspace = Workspace::load(dir.path()).expect("loads");
        let bins: Vec<(&str, &Path)> = workspace.packages[0]
            .targets
            .iter()
            .filter(|target| target.kind == TargetKind::Bin)
            .map(|target| (target.name.as_str(), target.src_path.as_path()))
            .collect();
        assert_eq!(bins, [("Demo", Path::new("src/main.rs"))]);
    }

    #[test]
    fn explicit_lib_replaces_discovered_lib() {
        let dir = TempDir::new("explicit-lib");
        dir.write(
            "Cargo.toml",
            r#"[package]
name = "demo-pkg"
version = "0.1.0"

[lib]
name = "custom"
path = "src/lib.rs"
"#,
        );
        dir.write("src/lib.rs", "");

        let workspace = Workspace::load(dir.path()).expect("loads");
        let libs: Vec<&str> = workspace.packages[0]
            .targets
            .iter()
            .filter(|target| target.kind == TargetKind::Lib)
            .map(|target| target.name.as_str())
            .collect();
        assert_eq!(libs, ["custom"]);
    }

    #[test]
    fn workspace_root_of_a_bare_manifest_is_the_current_dir() {
        assert_eq!(workspace_root_of(Path::new("Cargo.toml")), Path::new("."));
        assert_eq!(
            workspace_root_of(Path::new("crates/demo/Cargo.toml")),
            Path::new("crates/demo")
        );
    }
}
