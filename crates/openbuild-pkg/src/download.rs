//! Parallel `.crate` downloads, checksum verification and extraction.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use semver::Version;

use crate::error::PkgError;
use crate::hash::sha256_hex;
use crate::http::{HttpRequest, HttpTransport};
use crate::pool::SourcePool;

/// A crate archive to ensure in the source pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrateDownload {
    /// Crate name.
    pub name: String,
    /// Crate version.
    pub version: Version,
    /// Expected SHA-256 of the `.crate` archive.
    pub checksum: String,
}

/// Result of ensuring crates are available.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DownloadReport {
    /// Crates downloaded (and verified) during this run.
    pub downloaded: usize,
    /// Crates that were already in the pool.
    pub cached: usize,
}

/// Returns the download URL of a crate archive.
#[must_use]
pub fn crate_url(download_url: &str, krate: &CrateDownload) -> String {
    format!(
        "{}/{}/{}-{}.crate",
        download_url.trim_end_matches('/'),
        krate.name,
        krate.name,
        krate.version
    )
}

/// Ensures every crate is present in `pool`.
///
/// Missing crates are downloaded in parallel from `download_url`, verified
/// against their SHA-256 checksum and extracted atomically. In offline mode
/// only the local pool is consulted.
pub fn ensure_crates(
    crates: &[CrateDownload],
    pool: &SourcePool,
    transport: &dyn HttpTransport,
    download_url: &str,
    offline: bool,
    jobs: usize,
) -> Result<DownloadReport, PkgError> {
    let mut missing: Vec<&CrateDownload> = Vec::new();
    let mut cached = 0;

    for krate in crates {
        if pool.lookup(&krate.checksum).is_some() {
            cached += 1;
        } else {
            missing.push(krate);
        }
    }

    if offline && !missing.is_empty() {
        let krate = missing[0];

        return Err(PkgError::Offline {
            name: krate.name.clone(),
            version: krate.version.to_string(),
            pool: pool.root().to_path_buf(),
        });
    }

    if missing.is_empty() {
        return Ok(DownloadReport {
            downloaded: 0,
            cached,
        });
    }

    let jobs = jobs.clamp(1, missing.len());
    let cursor = AtomicUsize::new(0);
    let errors: Mutex<Vec<(usize, PkgError)>> = Mutex::new(Vec::new());

    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                loop {
                    let index = cursor.fetch_add(1, Ordering::Relaxed);
                    let Some(krate) = missing.get(index) else {
                        break;
                    };

                    if let Err(error) = download_crate(krate, pool, transport, download_url) {
                        errors.lock().expect("error lock").push((index, error));
                    }
                }
            });
        }
    });

    let mut errors = errors.into_inner().expect("error lock");
    errors.sort_by_key(|(index, _)| *index);

    if let Some((_, error)) = errors.into_iter().next() {
        return Err(error);
    }

    Ok(DownloadReport {
        downloaded: missing.len(),
        cached,
    })
}

fn download_crate(
    krate: &CrateDownload,
    pool: &SourcePool,
    transport: &dyn HttpTransport,
    download_url: &str,
) -> Result<(), PkgError> {
    let url = crate_url(download_url, krate);
    let response = transport.get(&HttpRequest {
        url: url.clone(),
        headers: Vec::new(),
    })?;

    if response.status != 200 {
        return Err(PkgError::HttpStatus {
            url,
            status: response.status,
        });
    }

    let actual = sha256_hex(&response.body);

    if !actual.eq_ignore_ascii_case(&krate.checksum) {
        return Err(PkgError::ChecksumMismatch {
            name: krate.name.clone(),
            version: krate.version.to_string(),
            expected: krate.checksum.clone(),
            actual,
        });
    }

    let staging = pool.staging_dir()?;
    let extracted = extract_archive(&response.body, &staging, krate)?;

    pool.insert_extracted(&krate.checksum, &extracted)?;
    let _ = std::fs::remove_dir_all(&staging);

    Ok(())
}

fn extract_archive(
    body: &[u8],
    staging: &Path,
    krate: &CrateDownload,
) -> Result<PathBuf, PkgError> {
    let extract_error = |source| PkgError::Extract {
        name: krate.name.clone(),
        version: krate.version.to_string(),
        source,
    };

    let decoder = flate2::read::GzDecoder::new(body);
    let mut archive = tar::Archive::new(decoder);

    for entry in archive.entries().map_err(extract_error)? {
        let mut entry = entry.map_err(extract_error)?;
        entry.unpack_in(staging).map_err(extract_error)?;
    }

    // A `.crate` archive contains exactly one top-level directory.
    let mut top_level = std::fs::read_dir(staging)
        .map_err(extract_error)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir());

    let Some(top) = top_level.next() else {
        return Err(extract_error(std::io::Error::other(
            "archive has no top-level directory",
        )));
    };

    if top_level.next().is_some() {
        return Err(extract_error(std::io::Error::other(
            "archive has multiple top-level directories",
        )));
    }

    Ok(top)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::sync::Mutex;

    use tempfile::tempdir;

    use super::{CrateDownload, DownloadReport, ensure_crates};
    use crate::error::PkgError;
    use crate::hash::sha256_hex;
    use crate::http::{HttpRequest, HttpResponse, HttpTransport};
    use crate::pool::SourcePool;

    fn crate_archive(name: &str, version: &str, files: &[(&str, &str)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());

        for (path, contents) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    format!("{name}-{version}/{path}"),
                    contents.as_bytes(),
                )
                .expect("append");
        }

        let tar_bytes = builder.into_inner().expect("finish tar");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&tar_bytes).expect("compress");
        encoder.finish().expect("finish gzip")
    }

    struct FixedTransport {
        response: HttpResponse,
        requests: Mutex<usize>,
    }

    impl FixedTransport {
        fn new(response: HttpResponse) -> Self {
            Self {
                response,
                requests: Mutex::new(0),
            }
        }

        fn requests(&self) -> usize {
            *self.requests.lock().expect("requests")
        }
    }

    impl HttpTransport for FixedTransport {
        fn get(&self, _request: &HttpRequest) -> Result<HttpResponse, PkgError> {
            *self.requests.lock().expect("requests") += 1;
            Ok(self.response.clone())
        }
    }

    fn ok_response(body: Vec<u8>) -> HttpResponse {
        HttpResponse {
            status: 200,
            headers: Vec::new(),
            body,
        }
    }

    #[test]
    fn downloads_verifies_and_extracts() {
        let dir = tempdir().expect("temp dir");
        let pool = SourcePool::new(dir.path().join("src")).expect("pool");
        let archive = crate_archive(
            "demo",
            "0.1.0",
            &[
                ("Cargo.toml", "[package]"),
                ("src/lib.rs", "pub fn demo() {}"),
            ],
        );
        let checksum = sha256_hex(&archive);
        let transport = FixedTransport::new(ok_response(archive));
        let downloads = [CrateDownload {
            name: "demo".to_owned(),
            version: semver::Version::new(0, 1, 0),
            checksum: checksum.clone(),
        }];

        let report = ensure_crates(
            &downloads,
            &pool,
            &transport,
            "http://example.com/crates",
            false,
            2,
        )
        .expect("downloads");

        assert_eq!(
            report,
            DownloadReport {
                downloaded: 1,
                cached: 0
            }
        );
        let stored = pool.lookup(&checksum).expect("stored");
        assert!(stored.join("src/lib.rs").is_file());

        let report = ensure_crates(
            &downloads,
            &pool,
            &transport,
            "http://example.com/crates",
            false,
            2,
        )
        .expect("cache hit");
        assert_eq!(
            report,
            DownloadReport {
                downloaded: 0,
                cached: 1
            }
        );
        assert_eq!(transport.requests(), 1);
    }

    #[test]
    fn rejects_checksum_mismatches() {
        let dir = tempdir().expect("temp dir");
        let pool = SourcePool::new(dir.path().join("src")).expect("pool");
        let archive = crate_archive("demo", "0.1.0", &[("src/lib.rs", "")]);
        let transport = FixedTransport::new(ok_response(archive));
        let downloads = [CrateDownload {
            name: "demo".to_owned(),
            version: semver::Version::new(0, 1, 0),
            checksum: "0".repeat(64),
        }];

        let error = ensure_crates(
            &downloads,
            &pool,
            &transport,
            "http://example.com/crates",
            false,
            2,
        )
        .expect_err("mismatch is rejected");

        assert!(matches!(error, PkgError::ChecksumMismatch { .. }));
        assert_eq!(pool.lookup(&"0".repeat(64)), None, "nothing is published");
    }

    #[test]
    fn offline_requires_the_pool() {
        let dir = tempdir().expect("temp dir");
        let pool = SourcePool::new(dir.path().join("src")).expect("pool");
        let transport = FixedTransport::new(ok_response(Vec::new()));
        let downloads = [CrateDownload {
            name: "demo".to_owned(),
            version: semver::Version::new(0, 1, 0),
            checksum: "0".repeat(64),
        }];

        let error = ensure_crates(
            &downloads,
            &pool,
            &transport,
            "http://example.com/crates",
            true,
            1,
        )
        .expect_err("offline without cache");

        assert!(matches!(error, PkgError::Offline { .. }));
        assert_eq!(transport.requests(), 0);
    }

    #[test]
    fn reports_http_status_errors() {
        let dir = tempdir().expect("temp dir");
        let pool = SourcePool::new(dir.path().join("src")).expect("pool");
        let transport = FixedTransport::new(HttpResponse {
            status: 404,
            headers: Vec::new(),
            body: Vec::new(),
        });
        let downloads = [CrateDownload {
            name: "demo".to_owned(),
            version: semver::Version::new(0, 1, 0),
            checksum: "0".repeat(64),
        }];

        let error = ensure_crates(
            &downloads,
            &pool,
            &transport,
            "http://example.com/crates",
            false,
            1,
        )
        .expect_err("status error");

        assert!(matches!(error, PkgError::HttpStatus { status: 404, .. }));
    }
}
