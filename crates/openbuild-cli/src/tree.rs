//! The `tree` subcommand.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use openbuild_manifest::{DependencyKind, Workspace};
use openbuild_resolve::{PackageKey, Platform, Resolution, resolve};

/// Usage text of the `tree` subcommand.
pub const USAGE: &str = "\
Usage: openbuild tree [OPTIONS]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple used for cfg() evaluation
  --locked                Require a lockfile (openbuild.lock or Cargo.lock)
  -d, --duplicates        Show packages that appear with multiple versions
  -i, --invert            Show reverse dependency trees
  -e, --edges <KINDS>     Comma-separated edge kinds to display
                          (normal, build, dev, features, all)
  -h, --help              Print this help";

/// Options accepted by `openbuild tree`.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // one field per CLI flag, by design
pub struct TreeOptions {
    /// Manifest or directory to load.
    pub manifest_path: PathBuf,
    /// Target triple used for `cfg()` evaluation.
    pub target: Option<String>,
    /// Print the duplicate-version report instead of the tree.
    pub duplicates: bool,
    /// Print reverse dependency trees.
    pub invert: bool,
    /// Annotate packages with their enabled features.
    pub show_features: bool,
    /// Edge kinds to display; `None` shows every kind.
    pub edge_kinds: Option<BTreeSet<DependencyKind>>,
    /// Require a lockfile to exist.
    pub locked: bool,
}

impl Default for TreeOptions {
    fn default() -> Self {
        Self {
            manifest_path: PathBuf::from("."),
            target: None,
            duplicates: false,
            invert: false,
            show_features: false,
            edge_kinds: None,
            locked: false,
        }
    }
}

/// Runs the `tree` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    let workspace = Workspace::load(&options.manifest_path).map_err(|error| error.to_string())?;

    if options.locked && workspace.lockfile_path().is_none() {
        return Err(format!(
            "--locked was passed, but no lockfile was found under `{}`",
            workspace.root.display()
        ));
    }

    let platform = match options.target.as_deref() {
        Some(triple) => Platform::from_triple(triple),
        None => Ok(Platform::host()),
    }
    .map_err(|error| error.to_string())?;

    let resolution = resolve(&workspace, &platform).map_err(|error| error.to_string())?;

    if options.duplicates {
        print!("{}", render_duplicates(&resolution));
    } else {
        print!("{}", render(&resolution, &options));
    }

    Ok(())
}

fn parse_args(args: &[String]) -> Result<TreeOptions, String> {
    let mut options = TreeOptions::default();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                options.manifest_path = PathBuf::from(next_value(&mut iter, arg)?);
            }
            "--target" => options.target = Some(next_value(&mut iter, arg)?.to_owned()),
            "--locked" => options.locked = true,
            "-d" | "--duplicates" => options.duplicates = true,
            "-i" | "--invert" => options.invert = true,
            "-e" | "--edges" => {
                let value = next_value(&mut iter, arg)?;

                for kind in value.split(',') {
                    match kind.trim() {
                        "features" => options.show_features = true,
                        "normal" => select_kind(&mut options, DependencyKind::Normal),
                        "build" => select_kind(&mut options, DependencyKind::Build),
                        "dev" => select_kind(&mut options, DependencyKind::Dev),
                        "all" => {
                            select_kind(&mut options, DependencyKind::Normal);
                            select_kind(&mut options, DependencyKind::Build);
                            select_kind(&mut options, DependencyKind::Dev);
                        }
                        other => {
                            return Err(format!(
                                "unsupported edge kind `{other}` \
                                 (expected normal, build, dev, features or all)"
                            ));
                        }
                    }
                }
            }
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    Ok(options)
}

/// Restricts displayed edges to `kind` (first restriction fills the set).
fn select_kind(options: &mut TreeOptions, kind: DependencyKind) {
    options
        .edge_kinds
        .get_or_insert_with(BTreeSet::new)
        .insert(kind);
}

fn next_value<'a>(
    iter: &mut impl Iterator<Item = &'a String>,
    flag: &str,
) -> Result<&'a str, String> {
    iter.next()
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

fn render(resolution: &Resolution, options: &TreeOptions) -> String {
    let mut renderer = Renderer {
        resolution,
        reverse: options.invert.then(|| resolution.reverse_dependencies()),
        show_features: options.show_features,
        edge_kinds: options.edge_kinds.clone(),
        output: String::new(),
        seen: BTreeSet::new(),
    };

    for root in &resolution.roots {
        renderer.render_root(root);
    }

    renderer.output
}

fn render_duplicates(resolution: &Resolution) -> String {
    let duplicates = resolution.duplicates();

    if duplicates.is_empty() {
        return "no duplicate packages\n".to_owned();
    }

    let mut output = String::new();

    for (name, versions) in duplicates {
        let _ = writeln!(output, "{} versions of `{name}`:", versions.len());

        for (index, version) in versions.iter().enumerate() {
            let connector = if index + 1 == versions.len() {
                "└── "
            } else {
                "├── "
            };
            let _ = writeln!(output, "{connector}{name} v{version}");
        }
    }

    output
}

struct Renderer<'a> {
    resolution: &'a Resolution,
    reverse: Option<BTreeMap<PackageKey, BTreeSet<PackageKey>>>,
    show_features: bool,
    edge_kinds: Option<BTreeSet<DependencyKind>>,
    output: String,
    seen: BTreeSet<PackageKey>,
}

impl Renderer<'_> {
    fn render_root(&mut self, root: &PackageKey) {
        self.seen.clear();
        self.line("", root, false);
        self.children(root, "");
    }

    fn children(&mut self, key: &PackageKey, prefix: &str) {
        let dependencies: Vec<PackageKey> = match &self.reverse {
            Some(reverse) => reverse
                .get(key)
                .map(|dependents| {
                    dependents
                        .iter()
                        .filter(|dependent| self.edge_visible(dependent, key))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
            None => self
                .resolution
                .packages
                .get(key)
                .map(|package| {
                    package
                        .dependencies
                        .iter()
                        .filter(|dependency| self.edge_visible(key, dependency))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
        };

        for (index, dependency) in dependencies.iter().enumerate() {
            let last = index + 1 == dependencies.len();
            let connector = if last { "└── " } else { "├── " };
            let repeated = self.seen.contains(dependency);

            self.line(&format!("{prefix}{connector}"), dependency, repeated);

            if !repeated {
                let child_prefix = format!("{prefix}{}", if last { "    " } else { "│   " });
                self.children(dependency, &child_prefix);
            }
        }
    }

    /// Whether an edge is shown under the `-e` filter.
    ///
    /// Edges without recorded kind information (reconstructed from a
    /// lockfile) count as normal dependencies.
    fn edge_visible(&self, from: &PackageKey, to: &PackageKey) -> bool {
        let Some(filter) = &self.edge_kinds else {
            return true;
        };

        self.resolution
            .packages
            .get(from)
            .and_then(|package| package.dependency_kinds.get(to))
            .map_or_else(
                || filter.contains(&DependencyKind::Normal),
                |kinds| kinds.iter().any(|kind| filter.contains(kind)),
            )
    }

    fn line(&mut self, prefix: &str, key: &PackageKey, repeated: bool) {
        self.seen.insert(key.clone());

        self.output.push_str(prefix);
        self.output.push_str(&key.to_string());

        if repeated {
            self.output.push_str(" (*)");
        }

        if self.show_features {
            if let Some(package) = self.resolution.packages.get(key) {
                if !package.features.is_empty() {
                    let features: Vec<&str> = package.features.iter().map(String::as_str).collect();
                    let _ = write!(self.output, " (features: {})", features.join(", "));
                }
            }
        }

        self.output.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::slice::from_ref;

    use openbuild_resolve::{PackageKey, Resolution, ResolvedPackage};
    use semver::Version;

    use super::{TreeOptions, render, render_duplicates};

    fn key(name: &str, version: &str) -> PackageKey {
        PackageKey {
            name: name.to_owned(),
            version: Some(Version::parse(version).expect("valid version")),
            source: None,
        }
    }

    fn graph(roots: &[PackageKey], edges: &[(&PackageKey, &[PackageKey])]) -> Resolution {
        let mut packages: BTreeMap<PackageKey, ResolvedPackage> = BTreeMap::new();

        for root in roots {
            packages.entry(root.clone()).or_default();
        }

        for (from, to) in edges {
            packages.entry((*from).clone()).or_default();
            for dependency in *to {
                packages.entry(dependency.clone()).or_default();
                let package = packages.get_mut(*from).expect("from exists");
                package.dependencies.insert(dependency.clone());
                package
                    .dependency_kinds
                    .entry(dependency.clone())
                    .or_default()
                    .insert(openbuild_manifest::DependencyKind::Normal);
            }
        }

        Resolution {
            packages,
            roots: roots.to_vec(),
        }
    }

    fn options(invert: bool, show_features: bool) -> TreeOptions {
        TreeOptions {
            invert,
            show_features,
            ..TreeOptions::default()
        }
    }

    #[test]
    fn renders_a_forward_tree() {
        let app = key("app", "0.1.0");
        let core = key("core", "0.1.0");
        let resolution = graph(from_ref(&app), &[(&app, from_ref(&core))]);

        assert_eq!(
            render(&resolution, &options(false, false)),
            "app v0.1.0\n└── core v0.1.0\n"
        );
    }

    #[test]
    fn marks_repeated_nodes() {
        let app = key("app", "0.1.0");
        let core = key("core", "0.1.0");
        let tool = key("tool", "0.1.0");
        let resolution = graph(
            from_ref(&app),
            &[
                (&app, &[core.clone(), tool.clone()]),
                (&tool, from_ref(&core)),
            ],
        );

        let rendered = render(&resolution, &options(false, false));

        assert_eq!(
            rendered,
            "app v0.1.0\n├── core v0.1.0\n└── tool v0.1.0\n    └── core v0.1.0 (*)\n"
        );
    }

    #[test]
    fn renders_reverse_trees() {
        let app = key("app", "0.1.0");
        let core = key("core", "0.1.0");
        let resolution = graph(&[app.clone(), core.clone()], &[(&app, &[core])]);

        assert_eq!(
            render(&resolution, &options(true, false)),
            "app v0.1.0\ncore v0.1.0\n└── app v0.1.0\n"
        );
    }

    #[test]
    fn annotates_features() {
        let app = key("app", "0.1.0");
        let mut resolution = graph(from_ref(&app), &[]);
        resolution
            .packages
            .get_mut(&app)
            .expect("app exists")
            .features
            .insert("default".to_owned());

        assert_eq!(
            render(&resolution, &options(false, true)),
            "app v0.1.0 (features: default)\n"
        );
    }

    #[test]
    fn filters_edges_by_kind() {
        use openbuild_manifest::DependencyKind;

        let app = key("app", "0.1.0");
        let core = key("core", "0.1.0");
        let tool = key("tool", "0.1.0");
        let mut resolution = graph(from_ref(&app), &[(&app, from_ref(&core))]);

        {
            let package = resolution.packages.get_mut(&app).expect("app exists");
            package.dependencies.insert(tool.clone());
            package
                .dependency_kinds
                .insert(tool.clone(), BTreeSet::from([DependencyKind::Build]));
        }
        resolution.packages.entry(tool).or_default();

        let mut build_only = options(false, false);
        build_only.edge_kinds = Some(BTreeSet::from([DependencyKind::Build]));
        assert_eq!(
            render(&resolution, &build_only),
            "app v0.1.0\n└── tool v0.1.0\n"
        );

        let mut normal_only = options(false, false);
        normal_only.edge_kinds = Some(BTreeSet::from([DependencyKind::Normal]));
        assert_eq!(
            render(&resolution, &normal_only),
            "app v0.1.0\n└── core v0.1.0\n"
        );
    }

    #[test]
    fn reports_duplicates() {
        let first = key("serde", "1.0.0");
        let second = key("serde", "2.0.0");
        let resolution = graph(&[first, second], &[]);

        assert_eq!(
            render_duplicates(&resolution),
            "2 versions of `serde`:\n├── serde v1.0.0\n└── serde v2.0.0\n"
        );
    }

    #[test]
    fn reports_no_duplicates() {
        let resolution = graph(&[key("app", "0.1.0")], &[]);

        assert_eq!(render_duplicates(&resolution), "no duplicate packages\n");
    }

    #[test]
    fn reverse_map_is_symmetric() {
        let app = key("app", "0.1.0");
        let core = key("core", "0.1.0");
        let resolution = graph(from_ref(&app), &[(&app, from_ref(&core))]);
        let reverse = resolution.reverse_dependencies();

        assert_eq!(
            reverse.get(&core).cloned().unwrap_or_default(),
            BTreeSet::from([app])
        );
    }
}
