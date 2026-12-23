//! Workspace member expansion and automatic target discovery.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::ManifestError;
use crate::model::{Target, TargetKind};

/// Which automatic target kinds are enabled for a package.
#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)] // mirrors Cargo's four independent `auto*` switches
pub(crate) struct AutoDiscovery {
    /// Discover `src/bin/*` binaries.
    pub bins: bool,
    /// Discover `tests/*`.
    pub tests: bool,
    /// Discover `examples/*`.
    pub examples: bool,
    /// Discover `benches/*`.
    pub benches: bool,
}

/// Expands `workspace.members` glob patterns into existing directories,
/// filtering out anything matched by `workspace.exclude`.
pub(crate) fn expand_members(
    root: &Path,
    members: &[String],
    exclude: &[String],
) -> Result<Vec<PathBuf>, ManifestError> {
    let mut dirs = Vec::new();

    for pattern in members {
        let expanded = expand_pattern(root, pattern);

        if expanded.is_empty() {
            return Err(ManifestError::MissingMember {
                root: root.to_path_buf(),
                member: pattern.clone(),
            });
        }

        for dir in expanded {
            let relative = relative_path(root, &dir);

            if !is_excluded(&relative, exclude) {
                dirs.push(dir);
            }
        }
    }

    dirs.sort();
    dirs.dedup();

    Ok(dirs)
}

/// Returns whether a workspace-relative path is matched by any exclude
/// pattern.
pub(crate) fn is_excluded(relative: &str, exclude: &[String]) -> bool {
    exclude.iter().any(|pattern| match_glob(pattern, relative))
}

/// Matches a `/`-separated glob pattern against a `/`-separated path.
/// Supports `*` (within a component) and `**` (any number of components).
pub(crate) fn match_glob(pattern: &str, candidate: &str) -> bool {
    let pattern: Vec<&str> = pattern
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let candidate: Vec<&str> = candidate
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();

    match_components(&pattern, &candidate)
}

fn match_components(pattern: &[&str], candidate: &[&str]) -> bool {
    match pattern.split_first() {
        // A matched directory also covers everything below it.
        None => true,
        Some((&"**", rest)) => {
            (0..=candidate.len()).any(|skip| match_components(rest, &candidate[skip..]))
        }
        Some((part, rest)) => match candidate.split_first() {
            Some((value, tail)) if component_matches(part, value) => match_components(rest, tail),
            _ => false,
        },
    }
}

/// Matches a single path component against a pattern with `*` wildcards.
fn component_matches(pattern: &str, value: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();

    match_chars(&pattern, &value)
}

fn match_chars(pattern: &[char], value: &[char]) -> bool {
    match pattern.split_first() {
        None => value.is_empty(),
        Some(('*', rest)) => (0..=value.len()).any(|skip| match_chars(rest, &value[skip..])),
        Some((character, rest)) => match value.split_first() {
            Some((first, tail)) if first == character => match_chars(rest, tail),
            _ => false,
        },
    }
}

/// Expands one member pattern against the filesystem.
fn expand_pattern(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut current = vec![root.to_path_buf()];

    for component in pattern
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
    {
        let mut next = Vec::new();

        for dir in &current {
            match component {
                "*" => {
                    for entry in read_dir_sorted(dir) {
                        if entry.is_dir() {
                            next.push(entry);
                        }
                    }
                }
                "**" => {
                    collect_dirs_recursively(dir, &mut next);
                }
                literal => {
                    let candidate = dir.join(literal);

                    if candidate.is_dir() {
                        next.push(candidate);
                    }
                }
            }
        }

        next.sort();
        current = next;
    }

    current
}

fn collect_dirs_recursively(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in read_dir_sorted(dir) {
        if entry.is_dir() {
            out.push(entry.clone());
            collect_dirs_recursively(&entry, out);
        }
    }
}

fn read_dir_sorted(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();

    paths
}

/// Lexically normalizes a path (resolving `.` and `..` without touching the
/// filesystem). Leading `..` components of relative paths are preserved.
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                _ if normalized.has_root() => {}
                _ => normalized.push(".."),
            },
            other => normalized.push(other),
        }
    }

    normalized
}

/// Returns `path` relative to `root`, using `/` separators.
pub(crate) fn relative_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Discovers conventional targets of a package.
pub(crate) fn discover_targets(
    root: &Path,
    package_name: &str,
    auto: AutoDiscovery,
) -> Vec<Target> {
    let mut targets = Vec::new();
    let lib_name = package_name.replace('-', "_");

    if root.join("src/lib.rs").is_file() {
        targets.push(Target {
            name: lib_name,
            kind: TargetKind::Lib,
            src_path: PathBuf::from("src/lib.rs"),
        });
    }

    if root.join("src/main.rs").is_file() {
        targets.push(Target {
            name: package_name.to_owned(),
            kind: TargetKind::Bin,
            src_path: PathBuf::from("src/main.rs"),
        });
    }

    if auto.bins {
        discover_dir_targets(root, "src/bin", TargetKind::Bin, &mut targets);
    }

    if auto.tests {
        discover_dir_targets(root, "tests", TargetKind::Test, &mut targets);
    }

    if auto.examples {
        discover_dir_targets(root, "examples", TargetKind::Example, &mut targets);
    }

    if auto.benches {
        discover_dir_targets(root, "benches", TargetKind::Bench, &mut targets);
    }

    targets.sort_by(|left, right| {
        (left.kind, &left.name, &left.src_path).cmp(&(right.kind, &right.name, &right.src_path))
    });

    targets
}

fn discover_dir_targets(root: &Path, dir: &str, kind: TargetKind, out: &mut Vec<Target>) {
    let base = root.join(dir);

    if !base.is_dir() {
        return;
    }

    for path in read_dir_sorted(&base) {
        if path.is_file() {
            if path.extension().is_some_and(|ext| ext == "rs") {
                if let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) {
                    out.push(Target {
                        name: name.to_owned(),
                        kind,
                        src_path: PathBuf::from(dir).join(path.file_name().unwrap_or_default()),
                    });
                }
            }
        } else if path.join("main.rs").is_file() {
            if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                out.push(Target {
                    name: name.to_owned(),
                    kind,
                    src_path: PathBuf::from(dir).join(name).join("main.rs"),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{component_matches, match_glob};

    #[test]
    fn matches_glob_patterns() {
        assert!(match_glob("crates/*", "crates/openbuild-cas"));
        assert!(match_glob(
            "tests/fixtures",
            "tests/fixtures/mini-workspace"
        ));
        assert!(match_glob("**/fixtures", "tests/fixtures"));
        assert!(!match_glob("crates/*", "crates"));
        assert!(!match_glob("tests/fixtures", "crates/openbuild-cas"));
    }

    #[test]
    fn matches_component_wildcards() {
        assert!(component_matches("openbuild-*", "openbuild-cas"));
        assert!(component_matches("*-cas", "openbuild-cas"));
        assert!(component_matches("open*-*", "openbuild-cas"));
        assert!(!component_matches("openbuild-*", "crates"));
    }
}
