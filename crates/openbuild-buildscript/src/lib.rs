//! `build.rs` compilation, execution and output protocol for OpenBuild.
//!
//! Interprets the `cargo:` / `cargo::` directives a build script prints on
//! stdout (`rustc-cfg`, `rustc-check-cfg`, `rustc-env`, `rustc-link-lib`,
//! `rustc-link-search`, `rerun-if-changed`, ...). Compilation and execution of
//! the script are driven by the build engine. Depends on `openbuild-manifest`
//! and `openbuild-toolchain`.

use openbuild_manifest::Package;
use openbuild_toolchain::Toolchain;

/// Everything a build script reported through its stdout directives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildScriptOutput {
    /// `rustc-cfg` values, passed as `--cfg`.
    pub cfgs: Vec<String>,
    /// `rustc-check-cfg` values, passed as `--check-cfg`.
    pub check_cfgs: Vec<String>,
    /// `rustc-env` variables, set while compiling the package.
    pub env: Vec<(String, String)>,
    /// `rustc-link-lib` values.
    pub link_libs: Vec<String>,
    /// `rustc-link-search` values.
    pub link_search: Vec<String>,
    /// Paths the script wants to be re-run for when they change.
    pub rerun_if_changed: Vec<String>,
    /// Environment variables the script wants to be re-run for.
    pub rerun_if_env_changed: Vec<String>,
    /// `cargo:warning` messages.
    pub warnings: Vec<String>,
    /// Key/value metadata emitted via `cargo::metadata=KEY=VALUE` or legacy
    /// `cargo:KEY=VALUE` for downstream `DEP_<LINKS>_<KEY>` env vars.
    pub metadata: Vec<(String, String)>,
}

/// A build-script plan for one package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildScript {
    /// Package the script belongs to.
    pub package: String,
    /// Toolchain used to compile and run the script.
    pub toolchain: Toolchain,
}

impl BuildScript {
    /// Plans the build script of a package for a toolchain.
    #[must_use]
    pub fn new(manifest: &Package, toolchain: &Toolchain) -> Self {
        Self {
            package: manifest.name.clone(),
            toolchain: toolchain.clone(),
        }
    }
}

/// Parses the `cargo:` / `cargo::` directives a build script printed.
///
/// `cargo::metadata=KEY=VALUE` and unknown legacy `cargo:KEY=VALUE` directives
/// are recorded in [`BuildScriptOutput::metadata`] so packages with `links`
/// can pass `DEP_<LINKS>_<KEY>` to direct dependents.
#[must_use]
pub fn parse_output(stdout: &str) -> BuildScriptOutput {
    let mut output = BuildScriptOutput::default();

    for line in stdout.lines() {
        let line = line.trim_end();
        let (is_v2, directive) = if let Some(rest) = line.strip_prefix("cargo::") {
            (true, rest)
        } else if let Some(rest) = line.strip_prefix("cargo:") {
            (false, rest)
        } else {
            continue;
        };

        let (key, value) = directive.split_once('=').unwrap_or((directive, ""));

        match key {
            "rustc-cfg" => output.cfgs.push(value.to_owned()),
            "rustc-check-cfg" => output.check_cfgs.push(value.to_owned()),
            "rustc-env" => {
                if let Some((name, value)) = value.split_once('=') {
                    output.env.push((name.to_owned(), value.to_owned()));
                }
            }
            "rustc-link-lib" => output.link_libs.push(value.to_owned()),
            "rustc-link-search" => output.link_search.push(value.to_owned()),
            "rerun-if-changed" => output.rerun_if_changed.push(value.to_owned()),
            "rerun-if-env-changed" => output.rerun_if_env_changed.push(value.to_owned()),
            "warning" => output.warnings.push(value.to_owned()),
            "metadata" if is_v2 => {
                if let Some((name, val)) = value.split_once('=') {
                    output.metadata.push((name.to_owned(), val.to_owned()));
                }
            }
            _ if !is_v2 && !key.is_empty() && directive.contains('=') => {
                output.metadata.push((key.to_owned(), value.to_owned()));
            }
            _ => {}
        }
    }

    output
}

#[cfg(test)]
mod tests {
    use openbuild_manifest::Package;
    use openbuild_toolchain::Toolchain;
    use semver::Version;

    use super::{BuildScript, parse_output};

    #[test]
    fn keeps_package_and_toolchain() {
        let script = BuildScript::new(
            &Package::new("demo", Version::new(0, 1, 0)),
            &Toolchain::discover().expect("rustc is installed"),
        );

        assert_eq!(script.package, "demo");
        assert_ne!(script.toolchain.host(), "");
    }

    #[test]
    fn parses_both_directive_syntaxes() {
        let output = parse_output(
            "cargo::rustc-check-cfg=cfg(demo_flag)\n\
             cargo::rustc-cfg=demo_flag\n\
             cargo:rustc-cfg=legacy_flag\n\
             cargo::rustc-env=DEMO=1\n\
             cargo::rustc-link-lib=static=demo\n\
             cargo::rustc-link-search=native=/tmp/lib\n\
             cargo::rerun-if-changed=build.rs\n\
             cargo::warning=minding the gap\n\
             cargo::metadata=include=/usr/include\n\
             cargo:root=/opt/demo\n\
             not a directive\n",
        );

        assert_eq!(output.cfgs, ["demo_flag", "legacy_flag"]);
        assert_eq!(output.check_cfgs, ["cfg(demo_flag)"]);
        assert_eq!(output.env, [("DEMO".to_owned(), "1".to_owned())]);
        assert_eq!(output.link_libs, ["static=demo"]);
        assert_eq!(output.link_search, ["native=/tmp/lib"]);
        assert_eq!(output.rerun_if_changed, ["build.rs"]);
        assert_eq!(output.warnings, ["minding the gap"]);
        assert_eq!(
            output.metadata,
            [
                ("include".to_owned(), "/usr/include".to_owned()),
                ("root".to_owned(), "/opt/demo".to_owned())
            ]
        );
    }
}
