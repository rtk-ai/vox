//! Self-update for `vox` from GitHub Releases (`rtk-ai/vox`).
//!
//! Supports macOS (Apple Silicon Metal), Linux (x86_64/arm64, CPU & CUDA),
//! and Windows (x86_64 `.zip` with safe `.old` swap for running executables).
//! Verifies SHA-256 checksums against `checksums.txt` before replacing the binary.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};

const REPO: &str = "rtk-ai/vox";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Options for `vox update`.
#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    /// Only check whether a newer release exists without downloading it.
    pub check_only: bool,
    /// Reinstall even when already on the latest version.
    pub force: bool,
    /// Pin a specific tag (e.g. `v0.17.1`).
    pub version: Option<String>,
}

/// Result of an update check or installation.
#[derive(Debug, Clone)]
pub struct UpdateOutcome {
    pub current: String,
    pub latest: String,
    pub updated: bool,
    pub installed_path: Option<PathBuf>,
}

/// Parse a semver string like `"v0.17.1"` or `"0.17.1"` into `(major, minor, patch)`.
pub fn parse_semver(s: &str) -> Option<(u64, u64, u64)> {
    let trimmed = s.trim().strip_prefix('v').unwrap_or(s.trim());
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

/// Returns `true` if `candidate` is strictly newer than `current`.
pub fn is_newer(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(c), Some(n)) => n > c,
        _ => current.trim_start_matches('v') != candidate.trim_start_matches('v'),
    }
}

/// Return the primary (and optional fallback) release asset names for this platform.
pub fn platform_asset_names() -> Result<(&'static str, Option<&'static str>)> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Ok(("vox-aarch64-apple-darwin.tar.gz", None))
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64", feature = "cuda"))]
    {
        Ok((
            "vox-x86_64-unknown-linux-gnu-cuda.tar.gz",
            Some("vox-x86_64-unknown-linux-gnu.tar.gz"),
        ))
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64", not(feature = "cuda")))]
    {
        Ok(("vox-x86_64-unknown-linux-gnu.tar.gz", None))
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        Ok(("vox-aarch64-unknown-linux-gnu.tar.gz", None))
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Ok(("vox-x86_64-pc-windows-msvc.zip", None))
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
    )))]
    {
        bail!(
            "No prebuilt release asset for this platform ({}/{}). Build from source with `cargo install --git https://github.com/{REPO}`.",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    }
}

/// Extract the expected SHA-256 hex digest for `asset_name` from a `checksums.txt` body.
pub fn find_checksum(checksums_txt: &str, asset_name: &str) -> Option<String> {
    for line in checksums_txt.lines() {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let file = parts.next()?.trim_start_matches('*');
        if file == asset_name && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Compute lowercase hex SHA-256 of a byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn http_client() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(format!("vox/{CURRENT_VERSION}"))
        .timeout(Duration::from_secs(60))
        .build()
        .context("failed to build HTTP client")
}

/// Resolve the latest release tag via `/releases/latest` redirect (no API rate limit),
/// falling back to the GitHub REST API.
pub fn fetch_latest_tag() -> Result<String> {
    // 1. Try 302 redirect on github.com/<repo>/releases/latest
    let no_redirect = reqwest::blocking::Client::builder()
        .user_agent(format!("vox/{CURRENT_VERSION}"))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?;

    if let Ok(resp) = no_redirect
        .head(format!("https://github.com/{REPO}/releases/latest"))
        .send()
        && let Some(loc) = resp.headers().get(reqwest::header::LOCATION)
        && let Ok(loc_str) = loc.to_str()
        && let Some(tag) = loc_str.rsplit("/tag/").next()
        && tag != loc_str
        && !tag.is_empty()
    {
        return Ok(tag.trim().to_string());
    }

    // 2. Fallback to GitHub REST API
    let client = http_client()?;
    let resp: serde_json::Value = client
        .get(format!(
            "https://api.github.com/repos/{REPO}/releases/latest"
        ))
        .send()
        .context("failed to query GitHub releases API")?
        .error_for_status()
        .context("GitHub releases API returned an error")?
        .json()
        .context("invalid JSON from GitHub releases API")?;

    resp.get("tag_name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("missing tag_name in GitHub release response"))
}

/// Remove any leftover `vox.exe.old` created by a previous Windows self-update.
pub fn cleanup_old_binary() {
    if let Ok(exe) = std::env::current_exe() {
        let old = old_backup_path(&exe);
        if old.is_file() {
            let _ = fs::remove_file(old);
        }
    }
}

fn old_backup_path(exe: &Path) -> PathBuf {
    let mut os = exe.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

/// Extract the `vox` / `vox.exe` binary from a `.tar.gz` or `.zip` archive into `dest_file`.
pub fn extract_binary(archive_bytes: &[u8], asset_name: &str, dest_file: &Path) -> Result<()> {
    let expected_bin = if cfg!(target_os = "windows") || asset_name.ends_with(".zip") {
        "vox.exe"
    } else {
        "vox"
    };

    if asset_name.ends_with(".zip") {
        let reader = io::Cursor::new(archive_bytes);
        let mut zip = zip::ZipArchive::new(reader).context("invalid zip archive")?;
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i)?;
            let name = Path::new(entry.name())
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if name == expected_bin {
                let mut out = fs::File::create(dest_file)?;
                io::copy(&mut entry, &mut out)?;
                return Ok(());
            }
        }
        bail!("binary '{expected_bin}' not found inside {asset_name}");
    } else {
        let gz = flate2::read::GzDecoder::new(io::Cursor::new(archive_bytes));
        let mut tar = tar::Archive::new(gz);
        for entry in tar.entries().context("invalid tar.gz archive")? {
            let mut entry = entry?;
            let path = entry.path()?;
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == expected_bin {
                let mut out = fs::File::create(dest_file)?;
                io::copy(&mut entry, &mut out)?;
                return Ok(());
            }
        }
        bail!("binary '{expected_bin}' not found inside {asset_name}");
    }
}

/// Replace `target_exe` with `staged_bin` safely on Unix and Windows.
fn replace_executable(staged_bin: &Path, target_exe: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(staged_bin, fs::Permissions::from_mode(0o755))
            .context("failed to set executable permissions")?;
        fs::rename(staged_bin, target_exe).with_context(|| {
            format!(
                "cannot replace {} (try running with sudo or moving vox to ~/.local/bin)",
                target_exe.display()
            )
        })?;
    }

    #[cfg(windows)]
    {
        let backup = old_backup_path(target_exe);
        let _ = fs::remove_file(&backup);
        fs::rename(target_exe, &backup).with_context(|| {
            format!("cannot move running binary {} aside", target_exe.display())
        })?;
        if let Err(err) = fs::rename(staged_bin, target_exe) {
            // Best-effort rollback so the user is never left without vox.exe
            let _ = fs::rename(&backup, target_exe);
            return Err(err)
                .with_context(|| format!("cannot install new binary to {}", target_exe.display()));
        }
    }

    Ok(())
}

/// Run `vox update`.
pub fn run_update(opts: &UpdateOptions) -> Result<UpdateOutcome> {
    cleanup_old_binary();

    let latest_tag = match &opts.version {
        Some(v) => {
            if v.starts_with('v') {
                v.clone()
            } else {
                format!("v{v}")
            }
        }
        None => fetch_latest_tag()?,
    };

    let needs_update =
        opts.force || opts.version.is_some() || is_newer(CURRENT_VERSION, &latest_tag);
    if opts.check_only || !needs_update {
        return Ok(UpdateOutcome {
            current: CURRENT_VERSION.to_string(),
            latest: latest_tag,
            updated: false,
            installed_path: None,
        });
    }

    let (primary, fallback) = platform_asset_names()?;
    let client = http_client()?;
    let base_url = format!("https://github.com/{REPO}/releases/download/{latest_tag}");

    // Download checksums.txt
    let checksums_txt = client
        .get(format!("{base_url}/checksums.txt"))
        .send()
        .context("failed to download checksums.txt")?
        .error_for_status()
        .with_context(|| format!("release {latest_tag} has no checksums.txt"))?
        .text()?;

    // Download primary asset (or fallback CPU asset if CUDA asset is absent)
    let (asset_name, archive_bytes) = {
        let resp = client
            .get(format!("{base_url}/{primary}"))
            .send()
            .with_context(|| format!("failed to download {primary}"))?;
        if resp.status().is_success() {
            let mut bytes = Vec::new();
            resp.take(512 * 1024 * 1024).read_to_end(&mut bytes)?;
            (primary, bytes)
        } else if let Some(fb) = fallback {
            eprintln!("Note: {primary} not found in {latest_tag}, falling back to {fb}");
            let fb_resp = client
                .get(format!("{base_url}/{fb}"))
                .send()
                .with_context(|| format!("failed to download {fb}"))?
                .error_for_status()
                .with_context(|| format!("failed to download {fb}"))?;
            let mut bytes = Vec::new();
            fb_resp.take(512 * 1024 * 1024).read_to_end(&mut bytes)?;
            (fb, bytes)
        } else {
            bail!("failed to download {primary}: HTTP {}", resp.status());
        }
    };

    // Verify SHA-256
    let expected_sha = find_checksum(&checksums_txt, asset_name)
        .ok_or_else(|| anyhow!("checksum for {asset_name} not found in checksums.txt"))?;
    let actual_sha = sha256_hex(&archive_bytes);
    if actual_sha != expected_sha {
        bail!("SHA-256 mismatch for {asset_name}: expected {expected_sha}, got {actual_sha}");
    }

    // Stage next to current executable so rename is atomic (same filesystem)
    let target_exe = std::env::current_exe().context("cannot determine current vox binary path")?;
    let parent = target_exe
        .parent()
        .ok_or_else(|| anyhow!("cannot determine install directory"))?;
    let staged_name = format!(".vox-update-{}.tmp", std::process::id());
    let staged_path = parent.join(staged_name);

    extract_binary(&archive_bytes, asset_name, &staged_path)?;
    if let Err(err) = replace_executable(&staged_path, &target_exe) {
        let _ = fs::remove_file(&staged_path);
        return Err(err);
    }

    Ok(UpdateOutcome {
        current: CURRENT_VERSION.to_string(),
        latest: latest_tag,
        updated: true,
        installed_path: Some(target_exe),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_works() {
        assert!(is_newer("0.17.1", "v0.18.0"));
        assert!(is_newer("0.17.1", "v0.17.2"));
        assert!(is_newer("0.17.1", "1.0.0"));
        assert!(!is_newer("0.17.1", "v0.17.1"));
        assert!(!is_newer("0.17.1", "v0.16.0"));
    }

    #[test]
    fn finds_checksum_in_sha256sum_output() {
        let sample = "\
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  vox-x86_64-unknown-linux-gnu.tar.gz\n\
fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210 *vox-x86_64-pc-windows-msvc.zip\n";
        assert_eq!(
            find_checksum(sample, "vox-x86_64-unknown-linux-gnu.tar.gz").as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            find_checksum(sample, "vox-x86_64-pc-windows-msvc.zip").as_deref(),
            Some("fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210")
        );
        assert_eq!(find_checksum(sample, "missing.tar.gz"), None);
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"vox"),
            "b675469b940b1853ca2b177b23048bc3275f45949864ce82cbdadc786109c192"
        );
    }
}
