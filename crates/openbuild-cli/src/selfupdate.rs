//! The `self-update` subcommand: checks the GitHub releases of this
//! repository, downloads the asset matching this platform, verifies an
//! optional `<asset>.sha256` companion, and swaps the running binary.

use std::fs;
use std::path::{Path, PathBuf};

use openbuild_pkg::{HttpRequest, HttpTransport, UreqTransport, sha256_hex};
use semver::Version;

/// Repository queried for releases (override with `OPENBUILD_UPDATE_REPO`).
const DEFAULT_REPO: &str = "alztrk/OpenBuild";

/// Usage text of the `self-update` subcommand.
pub const USAGE: &str = "\
Usage: openbuild self-update [OPTIONS]

Options:
  --check     Only report whether a newer release exists
  -h, --help  Print this help

Downloads the release asset for this platform from GitHub and replaces
the current executable. The current binary is kept beside the new one as
`<exe>.old` during the swap (and removed best-effort afterwards).";

/// Runs the `self-update` subcommand.
pub fn run(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let mut check_only = false;
    for arg in args {
        match arg.as_str() {
            "--check" => check_only = true,
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    let repo = std::env::var("OPENBUILD_UPDATE_REPO")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_REPO.to_owned());
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let message = execute(&UreqTransport::new(), &repo, check_only, &exe)?;
    println!("{message}");
    Ok(())
}

/// Fetches the latest release, compares versions and (unless `check_only`)
/// replaces `exe`. Returns the human-readable outcome.
fn execute(
    transport: &dyn HttpTransport,
    repo: &str,
    check_only: bool,
    exe: &Path,
) -> Result<String, String> {
    let current = Version::parse(env!("CARGO_PKG_VERSION"))
        .map_err(|error| format!("invalid built-in version: {error}"))?;
    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let release = get_json(transport, &api_url).map_err(|error| {
        format!(
            "{error}; check whether any release is published at https://github.com/{repo}/releases"
        )
    })?;
    let tag = release
        .get("tag_name")
        .and_then(|value| value.as_str())
        .ok_or_else(|| format!("release from `{repo}` has no `tag_name`"))?;
    let latest = parse_tag_version(tag)?;
    if latest <= current {
        return Ok(format!(
            "openbuild {current} is up to date (latest release {tag})"
        ));
    }
    if check_only {
        return Ok(format!(
            "openbuild {latest} is available (current {current}); run `openbuild self-update` to install it"
        ));
    }

    let (os_tokens, arch_tokens) = platform_tokens();
    let asset = pick_asset(&release, &os_tokens, &arch_tokens).ok_or_else(|| {
        format!(
            "release {tag} has no downloadable binary asset for this platform; see https://github.com/{repo}/releases/tag/{tag}"
        )
    })?;
    let url = asset
        .get("browser_download_url")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "release asset has no download URL".to_owned())?
        .to_owned();
    let name = asset
        .get("name")
        .and_then(|value| value.as_str())
        .unwrap_or("openbuild");
    let bytes = get_bytes(transport, &url)?;

    if let Ok(Some(expected)) = fetch_checksum(transport, &format!("{url}.sha256")) {
        let actual = sha256_hex(&bytes);
        if actual != expected {
            return Err(format!(
                "checksum mismatch for `{name}`: expected {expected}, got {actual}; refusing to install"
            ));
        }
    }

    replace_executable(exe, &bytes)?;
    Ok(format!(
        "updated openbuild {current} -> {latest} (asset `{name}`)"
    ))
}

/// Performs the swap next to the running binary: stage `<exe>.new`, move
/// the current binary to `<exe>.old`, move the new one into place, then
/// best-effort delete the old binary (Windows locks a running image, so
/// the `.old` file may survive until the next update).
fn replace_executable(exe: &Path, bytes: &[u8]) -> Result<(), String> {
    let staged = sibling(exe, ".new");
    let backup = sibling(exe, ".old");
    fs::write(&staged, bytes).map_err(|error| format!("{}: {error}", staged.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&staged, fs::Permissions::from_mode(0o755));
    }
    let _ = fs::remove_file(&backup);
    fs::rename(exe, &backup).map_err(|error| {
        let _ = fs::remove_file(&staged);
        format!("cannot move current binary aside: {error}")
    })?;
    if let Err(error) = fs::rename(&staged, exe) {
        let _ = fs::rename(&backup, exe);
        return Err(format!("cannot install new binary: {error}"));
    }
    let _ = fs::remove_file(&backup);
    Ok(())
}

/// `exe` with `suffix` appended to the full file name (`openbuild.exe.new`).
fn sibling(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().map_or_else(
        || "openbuild".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    name.push_str(suffix);
    exe.with_file_name(name)
}

/// Lowers a release tag (`v0.2.0`) to a version; untagged names are an error.
fn parse_tag_version(tag: &str) -> Result<Version, String> {
    let stripped = tag.strip_prefix('v').unwrap_or(tag);
    Version::parse(stripped).map_err(|error| format!("unparsable release tag `{tag}`: {error}"))
}

/// Asset names that are checksum/signature sidecars, never the binary.
const SIDECAR_SUFFIXES: &[&str] = &[".sha256", ".sig", ".asc", ".txt", ".json", ".md"];

/// Picks the release asset whose name mentions this OS and architecture
/// and looks like a bare executable (no archive).
fn pick_asset<'a>(
    release: &'a serde_json::Value,
    os_tokens: &[&str],
    arch_tokens: &[&str],
) -> Option<&'a serde_json::Value> {
    let assets = release.get("assets")?.as_array()?;
    assets.iter().find(|asset| {
        let name = asset
            .get("name")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let lower = name.to_ascii_lowercase();
        if SIDECAR_SUFFIXES
            .iter()
            .any(|suffix| lower.ends_with(suffix))
        {
            return false;
        }
        #[allow(clippy::case_sensitive_file_extension_comparisons)] // `lower` is already lowercased
        if lower.ends_with(".zip") || lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            return false;
        }
        let has_os = os_tokens.iter().any(|token| lower.contains(token));
        let has_arch = arch_tokens.iter().any(|token| lower.contains(token));
        has_os && has_arch
    })
}

/// Token spellings used in release asset names for this platform.
fn platform_tokens() -> (Vec<&'static str>, Vec<&'static str>) {
    let os: Vec<&'static str> = if cfg!(target_os = "windows") {
        vec!["windows"]
    } else if cfg!(target_os = "macos") {
        vec!["macos", "darwin"]
    } else {
        vec!["linux"]
    };
    let arch: Vec<&'static str> = if cfg!(target_arch = "aarch64") {
        vec!["aarch64", "arm64"]
    } else {
        vec!["x86_64", "amd64"]
    };
    (os, arch)
}

/// GETs JSON from `url` (GitHub asks for a user agent and an accept type).
fn get_json(transport: &dyn HttpTransport, url: &str) -> Result<serde_json::Value, String> {
    let response = transport
        .get(&HttpRequest {
            url: url.to_owned(),
            headers: vec![
                (
                    "User-Agent".to_owned(),
                    format!("openbuild/{}", env!("CARGO_PKG_VERSION")),
                ),
                (
                    "Accept".to_owned(),
                    "application/vnd.github+json".to_owned(),
                ),
            ],
        })
        .map_err(|error| error.to_string())?;
    if response.status != 200 {
        return Err(format!("GET {url} failed with HTTP {}", response.status));
    }
    serde_json::from_slice(&response.body).map_err(|error| format!("{url}: {error}"))
}

/// GETs raw bytes from `url`.
fn get_bytes(transport: &dyn HttpTransport, url: &str) -> Result<Vec<u8>, String> {
    let response = transport
        .get(&HttpRequest {
            url: url.to_owned(),
            headers: vec![(
                "User-Agent".to_owned(),
                format!("openbuild/{}", env!("CARGO_PKG_VERSION")),
            )],
        })
        .map_err(|error| error.to_string())?;
    if response.status != 200 {
        return Err(format!("GET {url} failed with HTTP {}", response.status));
    }
    Ok(response.body)
}

/// Fetches a `<asset>.sha256` companion when one exists; `Ok(None)` when
/// the server has none (older releases), `Ok(Some(hex))` when verified text.
fn fetch_checksum(transport: &dyn HttpTransport, url: &str) -> Result<Option<String>, String> {
    let response = transport
        .get(&HttpRequest {
            url: url.to_owned(),
            headers: vec![(
                "User-Agent".to_owned(),
                format!("openbuild/{}", env!("CARGO_PKG_VERSION")),
            )],
        })
        .map_err(|error| error.to_string())?;
    if response.status != 200 {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&response.body);
    let token = text
        .split_whitespace()
        .find(|token| token.len() == 64 && token.chars().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase);
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::{execute, parse_tag_version, pick_asset, platform_tokens, sibling};
    use openbuild_pkg::{HttpRequest, HttpResponse, HttpTransport, PkgError};
    use std::collections::BTreeMap;
    use std::path::Path;

    /// Serves a canned release document plus asset/checksum bodies.
    struct FakeTransport {
        routes: BTreeMap<String, (u16, Vec<u8>)>,
    }

    impl HttpTransport for FakeTransport {
        fn get(&self, request: &HttpRequest) -> Result<HttpResponse, PkgError> {
            match self.routes.get(&request.url) {
                Some((status, body)) => Ok(HttpResponse {
                    status: *status,
                    headers: Vec::new(),
                    body: body.clone(),
                }),
                None => Ok(HttpResponse {
                    status: 404,
                    headers: Vec::new(),
                    body: Vec::new(),
                }),
            }
        }
    }

    fn release_json(tag: &str) -> Vec<u8> {
        format!(
            r#"{{"tag_name":"{tag}","assets":[
                {{"name":"openbuild-v1-windows-x86_64.zip","browser_download_url":"https://example.com/a.zip"}},
                {{"name":"openbuild-windows-x86_64.exe","browser_download_url":"https://example.com/ob.exe"}},
                {{"name":"openbuild-linux-x86_64","browser_download_url":"https://example.com/ob-linux"}},
                {{"name":"openbuild-macos-x86_64","browser_download_url":"https://example.com/ob-mac"}},
                {{"name":"openbuild-windows-x86_64.exe.sha256","browser_download_url":"https://example.com/ob.exe.sha256"}}
            ]}}"#
        )
        .into_bytes()
    }

    #[test]
    fn parses_release_tags() {
        assert_eq!(parse_tag_version("v1.2.3").unwrap().to_string(), "1.2.3");
        assert_eq!(parse_tag_version("0.2.0").unwrap().to_string(), "0.2.0");
        assert!(parse_tag_version("nightly").is_err());
    }

    #[test]
    fn picks_platform_asset_skipping_archives_and_sidecars() {
        let value: serde_json::Value =
            serde_json::from_slice(&release_json("v9.9.9")).expect("json");
        let (os, arch) = platform_tokens();
        let asset = pick_asset(&value, &os, &arch).expect("asset");
        let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
        assert!(
            !name.to_ascii_lowercase().ends_with(".zip"),
            "archive skipped: {name}"
        );
        assert!(!name.ends_with(".sha256"), "sidecar skipped: {name}");
        if cfg!(target_os = "windows") {
            assert_eq!(name, "openbuild-windows-x86_64.exe");
        }
    }

    #[test]
    fn sibling_appends_suffix_to_file_name() {
        assert_eq!(
            sibling(Path::new("/tmp/openbuild.exe"), ".new"),
            Path::new("/tmp/openbuild.exe.new")
        );
    }

    #[test]
    fn check_only_reports_without_replacing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let exe = dir.path().join("openbuild");
        std::fs::write(&exe, b"old").expect("seed exe");
        let transport = FakeTransport {
            routes: BTreeMap::from([(
                "https://api.github.com/repos/o/r/releases/latest".to_owned(),
                (200, release_json("v99.0.0")),
            )]),
        };
        let message = execute(&transport, "o/r", true, &exe).expect("runs");
        assert!(message.contains("99.0.0"), "{message}");
        assert_eq!(std::fs::read(&exe).expect("read"), b"old");
    }

    #[test]
    fn update_replaces_binary_and_verifies_checksum() {
        let dir = tempfile::tempdir().expect("temp dir");
        let exe = dir.path().join("openbuild");
        std::fs::write(&exe, b"old").expect("seed exe");
        let (os, _) = platform_tokens();
        let asset_url = if cfg!(target_os = "windows") {
            "https://example.com/ob.exe"
        } else if os.contains(&"macos") {
            "https://example.com/ob-mac"
        } else {
            "https://example.com/ob-linux"
        };
        let body = b"new-binary-bytes".to_vec();
        let checksum = format!("{}  openbuild\n", openbuild_pkg::sha256_hex(&body));
        let transport = FakeTransport {
            routes: BTreeMap::from([
                (
                    "https://api.github.com/repos/o/r/releases/latest".to_owned(),
                    (200, release_json("v99.0.0")),
                ),
                (asset_url.to_owned(), (200, body)),
                (format!("{asset_url}.sha256"), (200, checksum.into_bytes())),
            ]),
        };
        let message = execute(&transport, "o/r", false, &exe).expect("runs");
        assert!(message.contains("99.0.0"), "{message}");
        assert_eq!(std::fs::read(&exe).expect("read"), b"new-binary-bytes");
    }

    #[test]
    fn checksum_mismatch_refuses_install() {
        let dir = tempfile::tempdir().expect("temp dir");
        let exe = dir.path().join("openbuild");
        std::fs::write(&exe, b"old").expect("seed exe");
        let (os, _) = platform_tokens();
        let asset_url = if cfg!(target_os = "windows") {
            "https://example.com/ob.exe"
        } else if os.contains(&"macos") {
            "https://example.com/ob-mac"
        } else {
            "https://example.com/ob-linux"
        };
        let transport = FakeTransport {
            routes: BTreeMap::from([
                (
                    "https://api.github.com/repos/o/r/releases/latest".to_owned(),
                    (200, release_json("v99.0.0")),
                ),
                (asset_url.to_owned(), (200, b"tampered".to_vec())),
                (
                    format!("{asset_url}.sha256"),
                    (200, format!("{}  openbuild\n", "0".repeat(64)).into_bytes()),
                ),
            ]),
        };
        let error = execute(&transport, "o/r", false, &exe).expect_err("refused");
        assert!(error.contains("checksum mismatch"), "{error}");
        assert_eq!(std::fs::read(&exe).expect("read"), b"old");
    }
}
