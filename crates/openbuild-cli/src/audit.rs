//! The `audit` subcommand: license policy and advisorydb scan over the
//! lockfile's packages. Licenses come from the parsed-manifest cache (or
//! the source pool); advisories come from a JSON database file in the
//! format documented in `--help`.

use std::fs;
use std::path::PathBuf;

use openbuild_manifest::{Lockfile, Package, Workspace};
use openbuild_pkg::{PkgConfig, SourcePool};
use semver::{Version, VersionReq};
use serde::Deserialize;

/// Usage text of the `audit` subcommand.
pub const USAGE: &str = "\
Usage: openbuild audit [OPTIONS]

Options:
  --manifest-path <PATH>   Path to a manifest or a directory (default: .)
  --deny-license <SPDX>    Fail when a package license mentions this token (repeatable, comma-separated)
  --advisory-db <PATH>     JSON array of {package, id, affected, summary?}
  --warn-only              Report findings without failing
  -h, --help               Print this help

Advisory `affected` is a semver requirement (for example \\\"<1.2.3\\\").";

/// One package considered by the audit, with its declared license.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditedPackage {
    /// Package name.
    pub name: String,
    /// Package version.
    pub version: Version,
    /// Declared license expression, when the manifest states one.
    pub license: Option<String>,
}

/// One advisory record from the advisory database.
#[derive(Debug, Clone, Deserialize)]
pub struct Advisory {
    /// Affected package name.
    pub package: String,
    /// Advisory identifier (for example `RUSTSEC-2024-0001`).
    pub id: String,
    /// Semver requirement matching affected versions.
    pub affected: String,
    /// Optional human-readable summary.
    #[serde(default)]
    pub summary: Option<String>,
}

/// A single audit finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// A package license mentions a denied token.
    DeniedLicense {
        /// Package name.
        package: String,
        /// Denied token that matched.
        token: String,
        /// License expression that matched.
        license: String,
    },
    /// A package version matches an advisory.
    AdvisoryHit {
        /// Package name.
        package: String,
        /// Advisory identifier.
        id: String,
        /// Advisory summary, when present.
        summary: Option<String>,
    },
    /// A package declares no license at all.
    MissingLicense {
        /// Package name.
        package: String,
    },
}

/// Runs the `audit` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let mut manifest_path = PathBuf::from(".");
    let mut denied: Vec<String> = Vec::new();
    let mut advisory_db: Option<PathBuf> = None;
    let mut warn_only = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest-path" => {
                manifest_path = PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "missing value for `--manifest-path`".to_owned())?,
                );
            }
            "--deny-license" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for `--deny-license`".to_owned())?;
                denied.extend(
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|token| !token.is_empty())
                        .map(ToOwned::to_owned),
                );
            }
            "--advisory-db" => {
                advisory_db =
                    Some(PathBuf::from(iter.next().ok_or_else(|| {
                        "missing value for `--advisory-db`".to_owned()
                    })?));
            }
            "--warn-only" => warn_only = true,
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    let workspace = Workspace::load(&manifest_path).map_err(|error| error.to_string())?;
    let lockfile = workspace
        .load_lockfile()
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!(
                "no lockfile found under `{}`; run `openbuild fetch` first",
                workspace.root.display()
            )
        })?;
    let config = PkgConfig::from_env();
    let packages = collect_packages(&workspace, &lockfile, &config);

    let advisories = match &advisory_db {
        Some(path) => load_advisories(path)?,
        None => Vec::new(),
    };
    let findings = evaluate(&packages, &denied, &advisories);

    for finding in &findings {
        println!("audit: {}", format_finding(finding));
    }
    println!(
        "audit: {} packages scanned, {} finding(s)",
        packages.len(),
        findings.len()
    );

    if !findings.is_empty() && !warn_only {
        return Err(format!("audit found {} issue(s)", findings.len()));
    }
    Ok(())
}

/// Loads and validates an advisory database file.
fn load_advisories(path: &PathBuf) -> Result<Vec<Advisory>, String> {
    let bytes = fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let advisories: Vec<Advisory> =
        serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))?;
    for advisory in &advisories {
        VersionReq::parse(&advisory.affected).map_err(|error| {
            format!(
                "advisory {} has an invalid `affected` requirement: {error}",
                advisory.id
            )
        })?;
    }
    Ok(advisories)
}

/// Collects every lockfile package with its license, best-effort: unknown
/// licenses stay `None` (reported as missing) rather than failing.
fn collect_packages(
    workspace: &Workspace,
    lockfile: &Lockfile,
    config: &PkgConfig,
) -> Vec<AuditedPackage> {
    let pool = SourcePool::new(config.source_pool()).ok();
    lockfile
        .packages
        .iter()
        .map(|locked| {
            let license = locked
                .checksum
                .as_deref()
                .and_then(|checksum| cached_license(config, checksum))
                .or_else(|| {
                    let checksum = locked.checksum.as_deref()?;
                    let dir = pool.as_ref()?.lookup(checksum)?;
                    openbuild_manifest::load_package(&dir)
                        .ok()
                        .and_then(|package| package.license)
                })
                .or_else(|| {
                    workspace
                        .packages
                        .iter()
                        .find(|member| {
                            member.name == locked.name && member.version == locked.version
                        })
                        .and_then(|member| member.license.clone())
                });
            AuditedPackage {
                name: locked.name.clone(),
                version: locked.version.clone(),
                license,
            }
        })
        .collect()
}

/// Reads the license from the parsed-manifest cache, when present.
fn cached_license(config: &PkgConfig, checksum: &str) -> Option<String> {
    let path = config
        .home
        .join("cache")
        .join("manifests")
        .join(format!("{checksum}.json"));
    let bytes = fs::read(path).ok()?;
    let package: Package = serde_json::from_slice(&bytes).ok()?;
    package.license
}

/// Applies license policy and advisories, returning findings in a stable
/// order (per package: denied license, then advisories, then missing).
#[must_use]
pub fn evaluate(
    packages: &[AuditedPackage],
    denied_tokens: &[String],
    advisories: &[Advisory],
) -> Vec<Finding> {
    let mut findings = Vec::new();
    for package in packages {
        match &package.license {
            Some(license) => {
                for token in denied_tokens {
                    if license_mentions(license, token) {
                        findings.push(Finding::DeniedLicense {
                            package: package.name.clone(),
                            token: token.clone(),
                            license: license.clone(),
                        });
                    }
                }
            }
            None => findings.push(Finding::MissingLicense {
                package: package.name.clone(),
            }),
        }
        for advisory in advisories.iter().filter(|a| a.package == package.name) {
            let Ok(req) = VersionReq::parse(&advisory.affected) else {
                continue;
            };
            if req.matches(&package.version) {
                findings.push(Finding::AdvisoryHit {
                    package: package.name.clone(),
                    id: advisory.id.clone(),
                    summary: advisory.summary.clone(),
                });
            }
        }
    }
    findings
}

/// Whether a license expression mentions `token` as a word (so `MIT`
/// matches `MIT OR Apache-2.0` but not `MIT-0`-style substrings... except
/// that SPDX ids themselves contain hyphens, which count as word chars).
fn license_mentions(license: &str, token: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '.';
    let mut start = 0usize;
    while let Some(pos) = license[start..].find(token) {
        let at = start + pos;
        let before_ok = license[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word(c));
        let after_ok = license[at + token.len()..]
            .chars()
            .next()
            .is_none_or(|c| !is_word(c));
        if before_ok && after_ok {
            return true;
        }
        start = at + token.len();
    }
    false
}

fn format_finding(finding: &Finding) -> String {
    match finding {
        Finding::DeniedLicense {
            package,
            token,
            license,
        } => format!("{package}: license `{license}` mentions denied `{token}`"),
        Finding::AdvisoryHit {
            package,
            id,
            summary,
        } => match summary {
            Some(summary) => format!("{package}: {id} — {summary}"),
            None => format!("{package}: {id}"),
        },
        Finding::MissingLicense { package } => {
            format!("{package}: no license declared")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Advisory, AuditedPackage, Finding, evaluate, license_mentions};
    use semver::Version;

    fn pkg(name: &str, version: &str, license: Option<&str>) -> AuditedPackage {
        AuditedPackage {
            name: name.to_owned(),
            version: Version::parse(version).expect("version"),
            license: license.map(ToOwned::to_owned),
        }
    }

    #[test]
    fn license_token_matching_respects_word_boundaries() {
        assert!(license_mentions("MIT OR Apache-2.0", "MIT"));
        assert!(license_mentions("Apache-2.0", "Apache-2.0"));
        assert!(!license_mentions("MIT-0", "MIT"));
        assert!(!license_mentions("Apache-2.0", "MIT"));
    }

    #[test]
    fn evaluate_reports_denied_missing_and_advisories() {
        let packages = vec![
            pkg("good", "1.0.0", Some("MIT")),
            pkg("bad-license", "2.0.0", Some("GPL-3.0 OR MIT")),
            pkg("unlicensed", "0.1.0", None),
            pkg("vulnerable", "1.2.0", Some("Apache-2.0")),
        ];
        let advisories = vec![Advisory {
            package: "vulnerable".to_owned(),
            id: "RUSTSEC-2024-0001".to_owned(),
            affected: "<1.3".to_owned(),
            summary: Some("bad bug".to_owned()),
        }];
        let findings = evaluate(&packages, &["GPL-3.0".to_owned()], &advisories);
        assert_eq!(findings.len(), 3);
        assert!(matches!(
            &findings[0],
            Finding::DeniedLicense { package, .. } if package == "bad-license"
        ));
        assert!(matches!(
            &findings[1],
            Finding::MissingLicense { package } if package == "unlicensed"
        ));
        assert!(matches!(
            &findings[2],
            Finding::AdvisoryHit { package, .. } if package == "vulnerable"
        ));
    }

    #[test]
    fn advisory_requirement_must_match_version() {
        let packages = vec![pkg("vulnerable", "1.9.0", Some("MIT"))];
        let advisories = vec![Advisory {
            package: "vulnerable".to_owned(),
            id: "RUSTSEC-2024-0002".to_owned(),
            affected: "<1.3".to_owned(),
            summary: None,
        }];
        assert_eq!(evaluate(&packages, &[], &advisories), Vec::new());
    }
}
