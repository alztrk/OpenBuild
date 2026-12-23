//! Configuration for package sources.
//!
//! Everything OpenBuild caches lives under `~/.openbuild` unless overridden
//! with [`HOME_ENV`]. The Cargo home is never consulted.

use std::path::PathBuf;

/// Environment variable overriding the OpenBuild home directory.
pub const HOME_ENV: &str = "OPENBUILD_HOME";
/// Environment variable overriding the sparse index URL.
pub const INDEX_URL_ENV: &str = "OPENBUILD_INDEX_URL";
/// Environment variable overriding the `.crate` download URL base.
pub const DOWNLOAD_URL_ENV: &str = "OPENBUILD_DOWNLOAD_URL";

/// The default crates.io sparse index URL (with the `sparse+` scheme prefix).
pub const DEFAULT_INDEX_URL: &str = "sparse+https://index.crates.io/";
/// The default crates.io `.crate` download base URL.
pub const DEFAULT_DOWNLOAD_URL: &str = "https://static.crates.io/crates";

/// Locations and URLs used by package sources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkgConfig {
    /// Root of all OpenBuild state (`~/.openbuild` unless overridden).
    pub home: PathBuf,
    /// Sparse index URL, including the `sparse+` scheme prefix.
    pub index_url: String,
    /// Base URL for `.crate` downloads.
    pub download_url: String,
}

impl PkgConfig {
    /// Creates a configuration.
    #[must_use]
    pub fn new(
        home: impl Into<PathBuf>,
        index_url: impl Into<String>,
        download_url: impl Into<String>,
    ) -> Self {
        Self {
            home: home.into(),
            index_url: index_url.into(),
            download_url: download_url.into(),
        }
    }

    /// Builds the configuration from the environment.
    #[must_use]
    pub fn from_env() -> Self {
        let home = std::env::var_os(HOME_ENV).map_or_else(default_home, PathBuf::from);
        let index_url =
            std::env::var(INDEX_URL_ENV).unwrap_or_else(|_| DEFAULT_INDEX_URL.to_owned());
        let download_url =
            std::env::var(DOWNLOAD_URL_ENV).unwrap_or_else(|_| DEFAULT_DOWNLOAD_URL.to_owned());

        Self {
            home,
            index_url,
            download_url,
        }
    }

    /// Directory of the immutable source pool.
    #[must_use]
    pub fn source_pool(&self) -> PathBuf {
        self.home.join("src")
    }

    /// Directory of the sparse index cache.
    #[must_use]
    pub fn index_cache(&self) -> PathBuf {
        self.home.join("index")
    }

    /// Source string used for registry packages in lockfiles.
    #[must_use]
    pub fn registry_source(&self) -> String {
        if self.index_url == DEFAULT_INDEX_URL {
            "registry+https://github.com/rust-lang/crates.io-index".to_owned()
        } else {
            format!("registry+{}", self.index_url.trim_start_matches("sparse+"))
        }
    }
}

/// The default OpenBuild home: `~/.openbuild`.
#[must_use]
pub fn default_home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map_or_else(
            || PathBuf::from(".openbuild"),
            |home| PathBuf::from(home).join(".openbuild"),
        )
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_INDEX_URL, PkgConfig};

    #[test]
    fn derives_pool_and_index_paths() {
        let config = PkgConfig::new("home", DEFAULT_INDEX_URL, "downloads");

        assert_eq!(
            config.source_pool(),
            std::path::Path::new("home").join("src")
        );
        assert_eq!(
            config.index_cache(),
            std::path::Path::new("home").join("index")
        );
    }

    #[test]
    fn uses_canonical_crates_io_source() {
        let config = PkgConfig::new("home", DEFAULT_INDEX_URL, "downloads");

        assert_eq!(
            config.registry_source(),
            "registry+https://github.com/rust-lang/crates.io-index"
        );
    }

    #[test]
    fn keeps_custom_registry_source() {
        let config = PkgConfig::new("home", "sparse+http://localhost:8080/", "downloads");

        assert_eq!(config.registry_source(), "registry+http://localhost:8080/");
    }
}
