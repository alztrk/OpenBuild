//! `build.rs` compilation, execution and output protocol for OpenBuild.
//!
//! Will compile and run build scripts with the full `CARGO_*` environment and
//! interpret `cargo:` / `cargo::` directives (`rustc-cfg`, `rustc-check-cfg`,
//! `rustc-link-lib`, `rustc-env`, `rerun-if-changed`, ...). Depends on
//! `openbuild-manifest` and `openbuild-toolchain`.

use openbuild_manifest::Package;
use openbuild_toolchain::Toolchain;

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

#[cfg(test)]
mod tests {
    use openbuild_manifest::Package;
    use openbuild_toolchain::Toolchain;
    use semver::Version;

    use super::BuildScript;

    #[test]
    fn keeps_package_and_toolchain() {
        let script = BuildScript::new(
            &Package::new("demo", Version::new(0, 1, 0)),
            &Toolchain::new("stable"),
        );

        assert_eq!(script.package, "demo");
        assert_eq!(script.toolchain.name, "stable");
    }
}
