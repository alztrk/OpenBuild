//! The `fetch` subcommand.

use std::path::PathBuf;
use std::time::Instant;

use openbuild_manifest::{Lockfile, Workspace};
use openbuild_pkg::{
    CrateDownload, GitProvider, GitReference, GitSpec, GixGitProvider, PkgConfig, SourcePool,
    SparseIndex, UreqTransport, ensure_crates, parse_partial_version, sha256_hex,
};
use openbuild_resolve::{
    Platform, RegistryOptions, compose_lockfile, registry_requirements, resolve, resolve_registry,
};

/// Usage text of the `fetch` subcommand.
pub const USAGE: &str = "\
Usage: openbuild fetch [OPTIONS]

Options:
  --manifest-path <PATH>  Path to a manifest or a directory (default: .)
  --target <TRIPLE>       Target triple used for cfg() evaluation
  --locked                Require a lockfile and use it as-is
  --frozen                Equivalent to --locked --offline
  --offline               Do not access the network
  -h, --help              Print this help";

/// Options accepted by `openbuild fetch`.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // one field per CLI flag, by design
pub struct FetchOptions {
    /// Manifest or directory to load.
    pub manifest_path: PathBuf,
    /// Target triple used for `cfg()` evaluation.
    pub target: Option<String>,
    /// Require an existing lockfile.
    pub locked: bool,
    /// Require an existing lockfile and forbid network access.
    pub frozen: bool,
    /// Forbid network access.
    pub offline: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            manifest_path: PathBuf::from("."),
            target: None,
            locked: false,
            frozen: false,
            offline: false,
        }
    }
}

/// Runs the `fetch` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let options = parse_args(args)?;
    let workspace = Workspace::load(&options.manifest_path).map_err(|error| error.to_string())?;
    let platform = match options.target.as_deref() {
        Some(triple) => Platform::from_triple(triple),
        None => Ok(Platform::host()),
    }
    .map_err(|error| error.to_string())?;

    let offline = options.offline || options.frozen;
    let locked = options.locked || options.frozen;
    let config = PkgConfig::from_env();
    let started = Instant::now();

    let lockfile = workspace
        .load_lockfile()
        .map_err(|error| error.to_string())?;

    let (crates, git_specs) = match lockfile {
        Some(lockfile) => locked_sources(&lockfile)?,
        None if locked => {
            return Err(format!(
                "--locked was passed, but no lockfile was found under `{}`",
                workspace.root.display()
            ));
        }
        None => (
            resolve_and_lock(&workspace, &platform, &config, offline)?,
            Vec::new(),
        ),
    };

    let pool = SourcePool::new(config.source_pool()).map_err(|error| error.to_string())?;
    let jobs = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    let transport = UreqTransport::new();
    let report = ensure_crates(
        &crates,
        &pool,
        &transport,
        &config.download_url,
        offline,
        jobs,
    )
    .map_err(|error| error.to_string())?;

    let git = ensure_git(&git_specs, &config, offline)?;

    println!(
        "fetch: {} downloaded, {} cached, {} git, {} total in {:.2?}",
        report.downloaded,
        report.cached,
        git,
        report.downloaded + report.cached + git,
        started.elapsed()
    );

    Ok(())
}

/// Materializes locked Git dependencies into `~/.openbuild/git/checkouts`.
///
/// Already materialized checkouts are reused, so repeated runs stay offline.
fn ensure_git(specs: &[GitSpec], config: &PkgConfig, offline: bool) -> Result<usize, String> {
    let provider = GixGitProvider::new(config.home.join("git"));
    let checkouts = config.home.join("git").join("checkouts");
    let mut materialized = 0;

    for spec in specs {
        let destination = checkouts.join(sha256_hex(spec.key().as_bytes()));

        if destination.is_dir() {
            continue;
        }

        if offline {
            return Err(format!(
                "git dependency `{}` is not checked out in `{}` and network access is disabled (--offline)",
                spec.url,
                destination.display()
            ));
        }

        provider
            .checkout(spec, &destination)
            .map_err(|error| error.to_string())?;
        materialized += 1;
    }

    Ok(materialized)
}

/// Resolves registry dependencies from the sparse index and writes
/// `openbuild.lock` next to the workspace manifest.
fn resolve_and_lock(
    workspace: &Workspace,
    platform: &Platform,
    config: &PkgConfig,
    offline: bool,
) -> Result<Vec<CrateDownload>, String> {
    let requirements =
        registry_requirements(workspace, platform).map_err(|error| error.to_string())?;

    let index = SparseIndex::new(config, Box::new(UreqTransport::new()), offline)
        .map_err(|error| error.to_string())?;

    let mut options = RegistryOptions::new(platform.clone());
    if workspace.resolver.msrv_aware() {
        if let Some(msrv) = workspace
            .package
            .rust_version
            .as_deref()
            .and_then(parse_partial_version)
        {
            options = options.with_rust_version(msrv);
        }
    }

    let resolution =
        resolve_registry(&index, &requirements, &options).map_err(|error| error.to_string())?;

    if !resolution.packages.is_empty() {
        let local = resolve(workspace, platform).map_err(|error| error.to_string())?;
        let lockfile = compose_lockfile(&local, &resolution, &config.registry_source());
        let path = workspace.root.join("openbuild.lock");
        lockfile.write(&path).map_err(|error| error.to_string())?;
        println!("wrote {}", path.display());
    }

    resolution
        .packages
        .iter()
        .map(|package| {
            let checksum = package.checksum.clone().ok_or_else(|| {
                format!(
                    "`{} {}` has no checksum in the index",
                    package.name, package.version
                )
            })?;

            Ok(CrateDownload {
                name: package.name.clone(),
                version: package.version.clone(),
                checksum,
            })
        })
        .collect()
}

/// Registry archives and Git checkouts recorded in a lockfile.
fn locked_sources(lockfile: &Lockfile) -> Result<(Vec<CrateDownload>, Vec<GitSpec>), String> {
    let mut crates = Vec::new();
    let mut git = Vec::new();

    for package in &lockfile.packages {
        let Some(source) = &package.source else {
            continue;
        };

        if let Some((url, rev)) = parse_git_source(source) {
            git.push(GitSpec {
                url,
                reference: GitReference::Named(rev),
            });
            continue;
        }

        if !source.starts_with("registry+") {
            continue;
        }

        let checksum = package.checksum.clone().ok_or_else(|| {
            format!(
                "`{} {}` has no checksum in the lockfile",
                package.name, package.version
            )
        })?;

        crates.push(CrateDownload {
            name: package.name.clone(),
            version: package.version.clone(),
            checksum,
        });
    }

    git.sort_by_key(GitSpec::key);
    git.dedup_by(|left, right| left.key() == right.key());

    Ok((crates, git))
}

/// Splits a lockfile Git source (`git+URL?branch=x#rev`) into its URL and
/// resolved revision.
fn parse_git_source(source: &str) -> Option<(String, String)> {
    let rest = source.strip_prefix("git+")?;
    let (url, rev) = rest.split_once('#')?;
    let url = url.split('?').next().unwrap_or(url);

    Some((url.to_owned(), rev.to_owned()))
}

fn parse_args(args: &[String]) -> Result<FetchOptions, String> {
    let mut options = FetchOptions::default();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                options.manifest_path = PathBuf::from(next_value(&mut iter, arg)?);
            }
            "--target" => options.target = Some(next_value(&mut iter, arg)?.to_owned()),
            "--locked" => options.locked = true,
            "--frozen" => options.frozen = true,
            "--offline" => options.offline = true,
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    Ok(options)
}

fn next_value<'a>(
    iter: &mut impl Iterator<Item = &'a String>,
    flag: &str,
) -> Result<&'a str, String> {
    iter.next()
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

#[cfg(test)]
mod tests {
    use super::{FetchOptions, parse_args, parse_git_source};

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_flags() {
        let options = parse_args(&args(&[
            "--manifest-path",
            "demo",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--frozen",
        ]))
        .expect("valid args");

        assert_eq!(options.manifest_path, std::path::Path::new("demo"));
        assert_eq!(options.target.as_deref(), Some("x86_64-unknown-linux-gnu"));
        assert!(options.frozen);
        assert!(!options.offline);
    }

    #[test]
    fn rejects_unknown_arguments() {
        assert!(parse_args(&args(&["--nope"])).is_err());
        assert!(parse_args(&args(&["--manifest-path"])).is_err());
    }

    #[test]
    fn parses_git_sources() {
        assert_eq!(
            parse_git_source("git+https://example.com/demo.git?branch=main#abc123"),
            Some((
                "https://example.com/demo.git".to_owned(),
                "abc123".to_owned()
            ))
        );
        assert_eq!(parse_git_source("git+https://example.com/demo.git"), None);
        assert_eq!(
            parse_git_source("registry+https://github.com/rust-lang/crates.io-index"),
            None
        );
    }

    #[test]
    fn defaults_to_the_current_directory() {
        assert_eq!(
            FetchOptions::default().manifest_path,
            std::path::Path::new(".")
        );
    }
}
