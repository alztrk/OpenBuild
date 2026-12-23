//! Sparse registry index client built on `tame-index` (sans-io).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use openbuild_manifest::DependencyKind;
use semver::{Version, VersionReq};
use tame_index::flock::LockOptions;
use tame_index::index::sparse::{HttpRevision, Response as TameResponse};
use tame_index::index::{IndexLocation, IndexPath, IndexUrl, SparseIndex as TameSparseIndex};
use tame_index::{IndexDependency as TameDependency, IndexVersion as TameVersion, KrateName};

use crate::config::PkgConfig;
use crate::error::PkgError;
use crate::http::{HttpRequest, HttpTransport};

/// A single published version of a crate, as recorded in the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexVersion {
    /// Crate name.
    pub name: String,
    /// Published version.
    pub version: Version,
    /// SHA-256 of the `.crate` archive.
    pub checksum: String,
    /// Whether the version was yanked.
    pub yanked: bool,
    /// Minimal supported Rust version declared by the crate.
    pub rust_version: Option<Version>,
    /// Dependencies of this version.
    pub dependencies: Vec<IndexDependency>,
    /// Feature definitions of this version.
    pub features: BTreeMap<String, Vec<String>>,
}

impl IndexVersion {
    /// Creates an index version with no dependencies or features.
    #[must_use]
    pub fn new(name: &str, version: Version) -> Self {
        Self {
            name: name.to_owned(),
            version,
            checksum: String::new(),
            yanked: false,
            rust_version: None,
            dependencies: Vec::new(),
            features: BTreeMap::new(),
        }
    }
}

/// A dependency of one published crate version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDependency {
    /// Name the dependency is referred to by (it may be renamed).
    pub name: String,
    /// Real crate name when the dependency is renamed.
    pub package: Option<String>,
    /// Version requirement.
    pub req: VersionReq,
    /// Dependency kind.
    pub kind: DependencyKind,
    /// Whether the dependency is optional.
    pub optional: bool,
    /// Whether default features are enabled.
    pub default_features: bool,
    /// Requested features.
    pub features: Vec<String>,
    /// Target filter (`cfg(...)` expression or triple).
    pub target: Option<String>,
}

impl IndexDependency {
    /// Name of the crate this dependency refers to.
    #[must_use]
    pub fn package_name(&self) -> &str {
        self.package.as_deref().unwrap_or(&self.name)
    }
}

/// Source of crate version metadata.
pub trait PackageIndex: Send + Sync {
    /// Returns all published versions of a crate, or `None` if the crate does
    /// not exist.
    fn versions(&self, name: &str) -> Result<Option<Arc<[IndexVersion]>>, PkgError>;

    /// Best-effort parallel prefetch of multiple crate entries into the index
    /// cache. Implementations backed by local memory may leave this as a no-op.
    fn prefetch(&self, _names: &[&str], _jobs: usize) {}
}

/// Sparse index client with an on-disk ETag cache under the OpenBuild home.
///
/// The client performs no network I/O by itself: requests are delegated to an
/// [`HttpTransport`], and `tame-index` handles the sparse protocol caching
/// (ETag / `If-None-Match`, JSON-lines parsing) in `~/.openbuild/index`.
pub struct SparseIndex {
    index: TameSparseIndex,
    transport: Box<dyn HttpTransport>,
    offline: bool,
    cache: Mutex<BTreeMap<String, Arc<[IndexVersion]>>>,
    lock_path: tame_index::PathBuf,
}

impl SparseIndex {
    /// Creates a sparse index client.
    pub fn new(
        config: &PkgConfig,
        transport: Box<dyn HttpTransport>,
        offline: bool,
    ) -> Result<Self, PkgError> {
        let cache_dir = config.index_cache();
        std::fs::create_dir_all(&cache_dir).map_err(|source| PkgError::Io {
            path: cache_dir.clone(),
            source,
        })?;

        let cache_dir = tame_index::PathBuf::from_path_buf(cache_dir)
            .map_err(|path| PkgError::InvalidPath { path })?;

        let index = TameSparseIndex::new(IndexLocation {
            url: IndexUrl::from(config.index_url.as_str()),
            root: IndexPath::Exact(cache_dir.clone()),
            cargo_version: None,
        })
        .map_err(|source| PkgError::Index {
            source: Box::new(source),
        })?;

        Ok(Self {
            index,
            transport,
            offline,
            cache: Mutex::new(BTreeMap::new()),
            lock_path: cache_dir.join(".openbuild-index.lock"),
        })
    }

    /// Returns the sparse URL of a crate's index entry.
    #[must_use]
    pub fn crate_url(&self, name: &str) -> Option<String> {
        KrateName::crates_io(name)
            .ok()
            .map(|name| self.index.crate_url(name))
    }

    fn cached_versions(&self, name: &str) -> Result<Option<Arc<[IndexVersion]>>, PkgError> {
        let krate_name = KrateName::crates_io(name).map_err(|source| PkgError::Index {
            source: Box::new(source),
        })?;
        let lock = self.lock()?;

        let Some(entry) = self
            .index
            .cached_krate(krate_name, &lock)
            .map_err(|source| PkgError::Index {
                source: Box::new(source),
            })?
        else {
            return Ok(None);
        };

        let krate = entry.deserialize().map_err(|source| PkgError::Index {
            source: Box::new(source),
        })?;

        convert_krate(&krate).map(|versions| Some(Arc::from(versions)))
    }

    fn fetch_versions(&self, name: &str) -> Result<Option<Arc<[IndexVersion]>>, PkgError> {
        if let Some(cached) = self
            .cache
            .lock()
            .expect("index cache lock")
            .get(name)
            .cloned()
        {
            return Ok(Some(cached));
        }

        if self.offline {
            return self
                .cached_versions(name)?
                .map(Some)
                .ok_or_else(|| PkgError::OfflineIndex {
                    name: name.to_owned(),
                });
        }

        let krate_name = KrateName::crates_io(name).map_err(|source| PkgError::Index {
            source: Box::new(source),
        })?;
        let http_request = {
            let lock = self.lock()?;
            let request = self
                .index
                .make_remote_request(krate_name, None, &lock)
                .map_err(|source| PkgError::Index {
                    source: Box::new(source),
                })?;

            HttpRequest {
                url: request.uri,
                headers: request
                    .headers
                    .iter()
                    .map(|(name, value)| {
                        (
                            name.as_str().to_owned(),
                            value.to_str().unwrap_or_default().to_owned(),
                        )
                    })
                    .collect(),
            }
        };

        // Execute network I/O without holding any index lock so parallel
        // prefetch requests run concurrently.
        let response = self.transport.get(&http_request)?;
        let revision = response.header("etag").map(HttpRevision::Etag);
        let status_code = tame_index::external::http::StatusCode::from_u16(response.status)
            .map_err(|error| PkgError::Http {
                url: http_request.url.clone(),
                message: error.to_string(),
            })?;

        let tame_response = TameResponse {
            status_code,
            revision,
            body: &response.body,
        };

        let lock = self.lock()?;
        let entry = self
            .index
            .parse_remote_response(krate_name, tame_response, true, &lock)
            .map_err(|source| PkgError::Index {
                source: Box::new(source),
            })?;

        let Some(entry) = entry else {
            return Ok(None);
        };

        let krate = entry.deserialize().map_err(|source| PkgError::Index {
            source: Box::new(source),
        })?;
        let versions: Arc<[IndexVersion]> = Arc::from(convert_krate(&krate)?);

        self.cache
            .lock()
            .expect("index cache lock")
            .insert(name.to_owned(), Arc::clone(&versions));

        Ok(Some(versions))
    }

    fn lock(&self) -> Result<tame_index::flock::FileLock, PkgError> {
        LockOptions::new(&self.lock_path)
            .exclusive(false)
            .lock(|_| Some(std::time::Duration::from_secs(30)))
            .map_err(|source| PkgError::Index {
                source: Box::new(source),
            })
    }
}

impl PackageIndex for SparseIndex {
    fn versions(&self, name: &str) -> Result<Option<Arc<[IndexVersion]>>, PkgError> {
        self.fetch_versions(name)
    }

    fn prefetch(&self, names: &[&str], jobs: usize) {
        if self.offline || names.len() <= 1 {
            return;
        }

        let uncached: Vec<&str> = {
            let cache = self.cache.lock().expect("index cache lock");
            let mut unique: Vec<&str> = names
                .iter()
                .copied()
                .filter(|&name| !cache.contains_key(name))
                .collect();
            unique.sort_unstable();
            unique.dedup();
            unique
        };

        if uncached.is_empty() {
            return;
        }

        let workers = jobs.clamp(1, uncached.len());
        let cursor = std::sync::atomic::AtomicUsize::new(0);

        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let index = cursor.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&name) = uncached.get(index) else {
                            break;
                        };
                        // Best-effort warming: any real error surfaces when the
                        // resolver explicitly requests this crate.
                        let _ = self.fetch_versions(name);
                    }
                });
            }
        });
    }
}

/// In-memory package index, primarily for tests and fixtures.
#[derive(Debug, Default, Clone)]
pub struct MemoryIndex {
    entries: BTreeMap<String, Vec<IndexVersion>>,
}

impl MemoryIndex {
    /// Creates an empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a published version.
    pub fn insert(&mut self, version: IndexVersion) {
        self.entries
            .entry(version.name.clone())
            .or_default()
            .push(version);
    }

    /// Registers many published versions.
    pub fn insert_all(&mut self, versions: impl IntoIterator<Item = IndexVersion>) {
        for version in versions {
            self.insert(version);
        }
    }
}

impl PackageIndex for MemoryIndex {
    fn versions(&self, name: &str) -> Result<Option<Arc<[IndexVersion]>>, PkgError> {
        Ok(self.entries.get(name).map(|v| Arc::from(v.as_slice())))
    }
}

fn convert_krate(krate: &tame_index::IndexKrate) -> Result<Vec<IndexVersion>, PkgError> {
    krate.versions.iter().map(convert_version).collect()
}

fn convert_version(version: &TameVersion) -> Result<IndexVersion, PkgError> {
    let name = version.name.to_string();
    let parsed = Version::parse(&version.version).map_err(|error| PkgError::InvalidIndex {
        name: name.clone(),
        message: format!("invalid version `{}`: {error}", version.version),
    })?;

    let dependencies = version
        .deps
        .iter()
        .map(convert_dependency)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(IndexVersion {
        name,
        version: parsed,
        checksum: version.checksum.to_string(),
        yanked: version.yanked,
        rust_version: version
            .rust_version
            .as_deref()
            .and_then(parse_partial_version),
        dependencies,
        features: version
            .features()
            .map(|(name, entries)| (name.clone(), entries.clone()))
            .collect(),
    })
}

fn convert_dependency(dependency: &TameDependency) -> Result<IndexDependency, PkgError> {
    let req = VersionReq::parse(&dependency.req).map_err(|error| PkgError::InvalidIndex {
        name: dependency.name.to_string(),
        message: format!("invalid version requirement `{}`: {error}", dependency.req),
    })?;

    Ok(IndexDependency {
        name: dependency.name.to_string(),
        package: dependency.package.as_ref().map(ToString::to_string),
        req,
        kind: match dependency.kind {
            tame_index::krate::DependencyKind::Normal => DependencyKind::Normal,
            tame_index::krate::DependencyKind::Dev => DependencyKind::Dev,
            tame_index::krate::DependencyKind::Build => DependencyKind::Build,
        },
        optional: dependency.optional,
        default_features: dependency.default_features,
        features: dependency.features().to_vec(),
        target: dependency.target.as_ref().map(ToString::to_string),
    })
}

/// Parses a possibly partial version such as `1.60` or `1.85.1`.
#[must_use]
pub fn parse_partial_version(value: &str) -> Option<Version> {
    let mut parts = value.trim().split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next().unwrap_or("0").parse().ok()?;
    let patch: u64 = parts.next().unwrap_or("0").parse().ok()?;

    if parts.next().is_some() {
        return None;
    }

    Some(Version::new(major, minor, patch))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use tempfile::tempdir;

    use super::{IndexVersion, PackageIndex, SparseIndex, parse_partial_version};
    use crate::config::PkgConfig;
    use crate::error::PkgError;
    use crate::http::{HttpRequest, HttpResponse, HttpTransport};

    const CHECKSUM: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn index_body(name: &str, version: &str) -> Vec<u8> {
        format!(
            r#"{{"name":"{name}","vers":"{version}","deps":[],"cksum":"{CHECKSUM}","features":{{}},"yanked":false}}"#
        )
        .into_bytes()
    }

    #[derive(Clone, Default)]
    struct MockTransport {
        responses: Arc<Mutex<VecDeque<HttpResponse>>>,
        requests: Arc<Mutex<Vec<HttpRequest>>>,
    }

    impl MockTransport {
        fn respond(&self, response: HttpResponse) {
            self.responses
                .lock()
                .expect("responses")
                .push_back(response);
        }

        fn requests(&self) -> Vec<HttpRequest> {
            self.requests.lock().expect("requests").clone()
        }
    }

    impl HttpTransport for MockTransport {
        fn get(&self, request: &HttpRequest) -> Result<HttpResponse, PkgError> {
            self.requests
                .lock()
                .expect("requests")
                .push(request.clone());

            self.responses
                .lock()
                .expect("responses")
                .pop_front()
                .ok_or_else(|| PkgError::Http {
                    url: request.url.clone(),
                    message: "no canned response".to_owned(),
                })
        }
    }

    fn config(dir: &tempfile::TempDir) -> PkgConfig {
        PkgConfig::new(
            dir.path().join("home"),
            "sparse+http://localhost:1/",
            "http://localhost:1/crates",
        )
    }

    #[test]
    fn builds_sparse_paths_for_all_name_lengths() {
        let dir = tempdir().expect("temp dir");
        let transport = MockTransport::default();

        for name in ["a", "ab", "abc", "serde"] {
            transport.respond(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: index_body(name, "0.1.0"),
            });
        }

        let index =
            SparseIndex::new(&config(&dir), Box::new(transport.clone()), false).expect("index");

        for name in ["a", "ab", "abc", "serde"] {
            index.versions(name).expect("fetches").expect("entry");
        }

        let urls: Vec<String> = transport
            .requests()
            .into_iter()
            .map(|request| request.url)
            .collect();

        assert!(urls[0].ends_with("/1/a"), "url: {}", urls[0]);
        assert!(urls[1].ends_with("/2/ab"), "url: {}", urls[1]);
        assert!(urls[2].ends_with("/3/a/abc"), "url: {}", urls[2]);
        assert!(urls[3].ends_with("/se/rd/serde"), "url: {}", urls[3]);
    }

    #[test]
    fn caches_index_entries_with_etags() {
        let dir = tempdir().expect("temp dir");
        let transport = MockTransport::default();

        transport.respond(HttpResponse {
            status: 200,
            headers: vec![("etag".to_owned(), "\"v1\"".to_owned())],
            body: index_body("demo", "0.1.0"),
        });
        transport.respond(HttpResponse {
            status: 304,
            headers: Vec::new(),
            body: Vec::new(),
        });

        {
            let index =
                SparseIndex::new(&config(&dir), Box::new(transport.clone()), false).expect("index");
            let versions = index.versions("demo").expect("fetches").expect("entry");
            assert_eq!(versions.len(), 1);
        }

        {
            let index =
                SparseIndex::new(&config(&dir), Box::new(transport.clone()), false).expect("index");
            let versions = index.versions("demo").expect("fetches").expect("entry");
            assert_eq!(versions.len(), 1);
        }

        let requests = transport.requests();
        assert_eq!(requests.len(), 2);

        let if_none_match = |request: &HttpRequest| {
            request
                .headers
                .iter()
                .find(|(name, _)| name == "if-none-match")
                .map(|(_, value)| value.clone())
        };

        assert_eq!(if_none_match(&requests[0]).as_deref(), Some(""));
        assert_eq!(if_none_match(&requests[1]).as_deref(), Some("\"v1\""));
    }

    #[test]
    fn offline_uses_only_the_cache() {
        let dir = tempdir().expect("temp dir");
        let transport = MockTransport::default();

        {
            let index =
                SparseIndex::new(&config(&dir), Box::new(transport.clone()), true).expect("index");
            let error = index.versions("demo").expect_err("not cached");
            assert!(error.to_string().contains("--offline"));
        }

        transport.respond(HttpResponse {
            status: 200,
            headers: Vec::new(),
            body: index_body("demo", "0.1.0"),
        });

        {
            let index =
                SparseIndex::new(&config(&dir), Box::new(transport.clone()), false).expect("index");
            assert!(index.versions("demo").expect("fetches").is_some());
        }

        {
            let index =
                SparseIndex::new(&config(&dir), Box::new(transport.clone()), true).expect("index");
            let versions = index.versions("demo").expect("cached").expect("entry");
            assert_eq!(versions.len(), 1);
        }

        assert_eq!(
            transport.requests().len(),
            1,
            "offline never hits the network"
        );
    }

    #[test]
    fn parses_partial_versions() {
        assert_eq!(
            parse_partial_version("1.60"),
            Some(semver::Version::new(1, 60, 0))
        );
        assert_eq!(
            parse_partial_version("1.85.1"),
            Some(semver::Version::new(1, 85, 1))
        );
        assert_eq!(parse_partial_version("1.2.3.4"), None);
        assert_eq!(parse_partial_version("nope"), None);
    }

    #[test]
    fn memory_index_serves_entries() {
        let mut index = super::MemoryIndex::new();
        index.insert(IndexVersion::new("demo", semver::Version::new(0, 1, 0)));

        assert_eq!(
            index.versions("demo").expect("query").map(|v| v.len()),
            Some(1)
        );
        assert_eq!(index.versions("missing").expect("query"), None);
    }

    #[test]
    fn sparse_index_prefetches_multiple_crates_in_parallel() {
        let dir = tempdir().expect("temp dir");
        let transport = MockTransport::default();

        for name in ["alpha", "beta", "gamma"] {
            transport.respond(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: index_body(name, "0.1.0"),
            });
        }

        let index =
            SparseIndex::new(&config(&dir), Box::new(transport.clone()), false).expect("index");
        index.prefetch(&["alpha", "beta", "gamma", "alpha"], 3);

        assert_eq!(
            transport.requests().len(),
            3,
            "duplicates must be skipped during prefetch"
        );
        assert_eq!(index.cache.lock().expect("cache").len(), 3);
    }
}
