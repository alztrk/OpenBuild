//! Toolchain, SDK and linker discovery for OpenBuild.
//!
//! Locates `rustc`, rustup overrides, the MSVC toolchain and SDK on Windows,
//! and fast linkers (`lld-link`, `mold`, `ld64`) on other platforms, then
//! fingerprints them for the action cache. Independent of other
//! `openbuild-*` crates.

/// A discovered Rust toolchain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    /// Human-readable toolchain name, e.g. `stable`.
    pub name: String,
}

impl Toolchain {
    /// Creates a toolchain descriptor.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

#[cfg(test)]
mod tests {
    use super::Toolchain;

    #[test]
    fn keeps_name() {
        let toolchain = Toolchain::new("stable");

        assert_eq!(toolchain.name, "stable");
    }
}
