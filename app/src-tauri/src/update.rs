//! Tells the user about a newer SwiftDL release on GitHub, and installs it.
//!
//! On Windows the installer is downloaded and run in place; elsewhere the
//! download opens in the browser, since a .dmg or Linux package needs the
//! user's hands anyway. The download streams to a uniquely named temp file
//! while its SHA256 is taken, and the installer only ever runs after the
//! hash matches the digest GitHub publishes with the asset. That is
//! integrity verification, not authenticity: digest and installer come from
//! the same release, so it catches a truncated or corrupted download, not a
//! compromised release.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use swiftdl_engine::Client;
use url::{Host, Url};

const REPO: &str = "nmapleaf/swiftdl";
const LATEST: &str = "https://api.github.com/repos/nmapleaf/swiftdl/releases/latest";
const RELEASE: &str = "https://github.com/nmapleaf/swiftdl/releases/latest";

/// One release asset, as GitHub reports it. `digest` is like `sha256:...`
/// and may be absent on older releases.
#[derive(Clone)]
struct Asset {
    name: String,
    url: String,
    digest: Option<String>,
    size: u64,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    pub version: String,
    /// The release page, with the full notes.
    pub page: String,
    /// The release notes (the GitHub release body).
    pub notes: String,
    /// The installer's size in bytes, for a progress bar.
    pub size: u64,
    /// True only when this platform can install in place and the asset
    /// carries a SHA256 digest to verify it against.
    pub can_install: bool,
    /// The installer's URL, file name and expected digest, kept apart from
    /// what the UI sees. Never serialized.
    #[serde(skip)]
    asset_url: Option<String>,
    #[serde(skip)]
    asset_name: Option<String>,
    #[serde(skip)]
    asset_digest: Option<String>,
}

impl Update {
    /// What the install path needs: URL, file name, expected digest, size.
    /// The webview never sees any of these.
    pub fn parts(&self) -> (String, String, Option<String>, u64) {
        (
            self.asset_url.clone().unwrap_or_default(),
            self.asset_name.clone().unwrap_or_default(),
            self.asset_digest.clone(),
            self.size,
        )
    }
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSnapshot {
    pub seq: u64,
    pub update: Option<Update>,
}

#[cfg(test)]
pub(crate) fn test_update(version: &str) -> Update {
    Update {
        version: version.to_string(),
        page: String::new(),
        notes: String::new(),
        size: 0,
        can_install: false,
        asset_url: None,
        asset_name: None,
        asset_digest: None,
    }
}

/// One install at a time: the UI hiding its buttons is not a guard.
static INSTALLING: AtomicBool = AtomicBool::new(false);

/// Claims the single install slot; false when one is already under way.
pub fn begin_install() -> bool {
    INSTALLING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// Releases the slot after a failed install or when the release page was
/// opened instead. A successful install leaves it held: the app is about to
/// exit and the installer replaces it.
pub fn end_install() {
    INSTALLING.store(false, Ordering::SeqCst);
}

/// The lowercase hex of a `sha256:<hex>` digest; anything else is refused.
/// Case-insensitive on both the algorithm and the hex.
fn parse_digest(raw: &str) -> Option<String> {
    let (algo, hex) = raw.split_once(':')?;
    let hex_ok = hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    if !algo.eq_ignore_ascii_case("sha256") || !hex_ok {
        return None;
    }
    Some(hex.to_ascii_lowercase())
}

/// Only used by the Windows install path; the tests exercise it everywhere.
#[cfg_attr(not(windows), allow(dead_code))]
fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

fn parts(v: &str) -> Vec<u64> {
    v.trim()
        .trim_start_matches('v')
        .split(['.', '-', '+'])
        .map_while(|p| p.parse().ok())
        .collect()
}

/// Whether `remote` is a later version than `local` (both like "0.3.1").
pub fn is_newer(remote: &str, local: &str) -> bool {
    let (r, l) = (parts(remote), parts(local));
    !r.is_empty() && r > l
}

/// Accept only an installer asset downloaded from this repository's Release.
/// Checking the parsed URL also rejects lookalike hosts, prefixes and credentials.
fn owned_asset(url: &str) -> Option<Url> {
    if url
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte == b'\\' || byte == b'%')
    {
        return None;
    }
    let parsed = Url::parse(url).ok()?;
    // Do not let the URL parser turn a different raw path into a trusted one.
    if parsed.as_str() != url {
        return None;
    }
    let url = parsed;
    let expected = ["nmapleaf", "swiftdl", "releases", "download"];
    (url.scheme() == "https"
        && url.host() == Some(Host::Domain("github.com"))
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path_segments().is_some_and(|mut path| {
            expected.into_iter().all(|part| path.next() == Some(part))
                && path.next().is_some_and(|tag| !tag.is_empty())
                && path.next().is_some_and(|name| {
                    !name.is_empty()
                        && !name.contains(['/', '\\'])
                        && !name
                            .bytes()
                            .any(|byte| byte.is_ascii_control() || byte == b'%')
                })
                && path.next().is_none()
        }))
    .then_some(url)
}

fn is_owned_asset(url: &str) -> bool {
    owned_asset(url).is_some()
}

/// This platform's installer among the release's assets.
fn pick_asset(assets: &[Asset]) -> Option<Asset> {
    if cfg!(windows) {
        return pick_windows(assets, cfg!(target_arch = "aarch64")).cloned();
    }
    if cfg!(target_os = "macos") {
        return assets
            .iter()
            .find(|a| a.name.ends_with(".dmg") && is_owned_asset(&a.url))
            .cloned();
    }
    None // Linux: .deb, .rpm or AppImage; let the user choose on the page.
}

/// The Windows installer for this CPU. An ARM64 PC takes the ARM64 one; every
/// other PC takes the x64 one and never the ARM64 one (Windows refuses to run it).
fn pick_windows(assets: &[Asset], arm: bool) -> Option<&Asset> {
    let x64 = assets
        .iter()
        .find(|a| a.name.ends_with("_x64-setup.exe") && is_owned_asset(&a.url));
    if !arm {
        return x64;
    }
    // An ARM64 PC with no ARM64 installer in the release runs the x64 one.
    assets
        .iter()
        .find(|a| a.name.ends_with("_arm64_installer.exe") && is_owned_asset(&a.url))
        .or(x64)
}

fn parse_asset(a: &Value) -> Option<Asset> {
    Some(Asset {
        name: a["name"].as_str()?.to_string(),
        url: a["browser_download_url"].as_str()?.to_string(),
        digest: a["digest"].as_str().map(str::to_string),
        size: a["size"].as_u64().unwrap_or(0),
    })
}

/// Maps a picked asset to what the app will act on. Pure, so the tests can
/// drive it without a network. A missing or malformed digest keeps the
/// release visible but refuses the in-place install.
fn to_update(tag: &str, page: &str, picked: Option<Asset>, notes: &str) -> Update {
    let digest = picked
        .as_ref()
        .and_then(|a| a.digest.as_deref())
        .and_then(parse_digest);
    Update {
        version: tag.trim_start_matches('v').to_string(),
        page: page.to_string(),
        notes: notes.to_string(),
        size: picked.as_ref().map_or(0, |a| a.size),
        can_install: digest.is_some() && cfg!(windows),
        asset_url: picked.as_ref().map(|a| a.url.clone()),
        asset_name: picked.as_ref().map(|a| a.name.clone()),
        asset_digest: digest,
    }
}

/// Maps a GitHub release to what the app will act on: `None` when the release
/// is not an update for this build.
fn from_release(rel: &Value) -> Option<Update> {
    let tag = rel["tag_name"].as_str().unwrap_or_default();
    if rel["draft"].as_bool() == Some(true)
        || rel["prerelease"].as_bool() == Some(true)
        || !is_newer(tag, env!("CARGO_PKG_VERSION"))
    {
        return None;
    }
    let assets: Vec<Asset> = rel["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(parse_asset)
        .collect();
    Some(to_update(
        tag,
        rel["html_url"].as_str().unwrap_or(RELEASE),
        pick_asset(&assets),
        rel["body"].as_str().unwrap_or(""),
    ))
}

/// The latest release, if it is newer than this build.
pub async fn check(client: &Client) -> Result<Option<Update>> {
    let body = client
        .get(LATEST)
        .header("User-Agent", "SwiftDL")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let rel: Value = serde_json::from_str(&body).context("GitHub sent an unexpected reply")?;
    Ok(from_release(&rel))
}

/// The installer's plain file name, refused unless it is a bare ".exe" name:
/// no path separators, no `..`, so joining it onto the temp dir stays put.
fn safe_installer_name(name: &str) -> Option<String> {
    if name.contains(['/', '\\']) || name != name.trim() || name.is_empty() {
        return None;
    }
    let n = Path::new(name).file_name()?.to_str()?;
    if n == "." || n == ".." || !n.ends_with(".exe") {
        return None;
    }
    Some(n.to_string())
}

/// Progress for the `update-progress` event, sent to the main window.
#[derive(Serialize, Clone)]
struct Progress<'a> {
    attempt: u64,
    phase: &'a str,
    downloaded: u64,
    total: Option<u64>,
}

fn emit_progress(app: &tauri::AppHandle, attempt: u64, phase: &str, downloaded: u64, total: Option<u64>) {
    use tauri::Emitter;
    let _ = app.emit_to(
        "main",
        "update-progress",
        Progress {
            attempt,
            phase,
            downloaded,
            total,
        },
    );
}

/// The banner's "starting" line, sent once the verified installer is about to
/// run. Public because `install_update` drives download, save and spawn.
pub fn emit_starting(app: &tauri::AppHandle, size: u64, attempt: u64) {
    emit_progress(
        app,
        attempt,
        "starting",
        size,
        if size > 0 { Some(size) } else { None },
    );
}

/// Deletes its file when dropped, so every error path and an interrupted
/// download leave nothing behind. Created before the file is opened, so on
/// drop the file handle closes first and the removal works even on Windows.
struct TempGuard(PathBuf);

impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A uniquely named temp file that cannot collide with the real installer or
/// anything else in the temp dir.
fn temp_path() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "SwiftDL-update-{}-{}.part",
        std::process::id(),
        nanos
    ))
}

/// Checks a finished download against the release's size and digest and moves
/// it where the installer expects it. Anything off deletes the file: an
/// unverified installer is never left on disk. Sync so the tests can drive it
/// without a network.
fn finish_download(
    temp: &Path,
    name: &str,
    downloaded: u64,
    size: u64,
    actual: &str,
    expected: &str,
) -> Result<PathBuf> {
    let final_path = safe_installer_name(name)
        .map(|n| std::env::temp_dir().join(n))
        .context("the release's installer has an unusable file name")?;
    let mismatch = |what: &str| -> anyhow::Error {
        let _ = std::fs::remove_file(temp);
        anyhow::anyhow!("{what}")
    };
    if size > 0 && downloaded != size {
        return Err(mismatch(&format!("update-size-mismatch:{downloaded}:{size}")));
    }
    if actual != expected {
        crate::log::line(&format!(
            "update: digest mismatch for {} (expected {expected}, got {actual})",
            temp.display()
        ));
        return Err(mismatch("update-digest-mismatch"));
    }
    // Windows rename fails when the target exists, and a previous install may
    // have left the same-named installer; removing first is safe, the name is
    // a bare .exe in the per-user temp dir.
    let _ = std::fs::remove_file(&final_path);
    std::fs::rename(temp, &final_path).with_context(|| {
        format!(
            "could not move the update into place at {}",
            final_path.display()
        )
    })?;
    Ok(final_path)
}

/// Streams the installer to a unique temp file while hashing it, then checks
/// size and digest and puts the verified file where the installer expects it.
/// Platform-neutral so CI on every OS compiles and tests it; only the spawn in
/// `spawn_installer` is Windows-only.
pub async fn download_installer(
    app: &tauri::AppHandle,
    client: &Client,
    url: &str,
    name: &str,
    digest: Option<&str>,
    size: u64,
    attempt: u64,
) -> Result<PathBuf> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let Some(url) = owned_asset(url) else {
        bail!("refusing to install from an untrusted source");
    };
    let Some(expected) = digest else {
        bail!(
            "the release has no SHA256 digest, so it cannot be verified; open the release page instead"
        );
    };

    let res = client
        .get(url.as_str())
        .header("User-Agent", "SwiftDL")
        .send()
        .await?
        .error_for_status()?;
    let total = if size > 0 {
        Some(size)
    } else {
        res.content_length()
    };
    let temp = temp_path();
    // The guard lives longer than the file handle, so a failed download is
    // deleted after the handle is closed (Windows refuses to remove open files).
    let guard = TempGuard(temp.clone());
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .await
        .with_context(|| format!("could not create {}", temp.display()))?;
    crate::log::line(&format!("update: downloading {}", temp.display()));

    let mut hasher = Sha256::new();
    let mut stream = res.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_emit = std::time::Instant::now();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("download interrupted: {}", url.as_str()))?;
        hasher.update(&chunk);
        downloaded += chunk.len() as u64;
        file.write_all(&chunk)
            .await
            .with_context(|| format!("could not save {}", temp.display()))?;
        // A rough bar needs few events; the UI computes the percent itself.
        if last_emit.elapsed().as_millis() >= 200 {
            last_emit = std::time::Instant::now();
            emit_progress(app, attempt, "downloading", downloaded, total);
        }
    }
    // Close the handle before anything can run the file; on Windows spawning
    // an .exe that is still open for writing fails with error 32.
    file.flush()
        .await
        .with_context(|| format!("could not save {}", temp.display()))?;
    drop(file);
    if let Some(total) = total {
        emit_progress(app, attempt, "downloading", downloaded.min(total), Some(total));
    }
    emit_progress(app, attempt, "verifying", downloaded, total);

    let actual = format!("{:x}", hasher.finalize());
    let path = finish_download(&temp, name, downloaded, size, &actual, expected)?;
    drop(guard);
    Ok(path)
}

/// Runs the verified installer. The caller saves state first, then quits the
/// app so the installer can replace it; `/P` shows only a progress bar,
/// `/UPDATE` keeps the user's shortcuts, and `/R` starts SwiftDL again
/// afterwards.
#[cfg(windows)]
pub async fn spawn_installer(path: &Path) -> Result<()> {
    crate::log::line("update: download verified, starting the installer");
    std::process::Command::new(path)
        .args(["/P", "/R", "/UPDATE"])
        .spawn()
        .context("could not start the installer")?;
    Ok(())
}

/// Never reached: every other platform opens the release page instead, and
/// `install_update` does that directly without calling this.
#[cfg(not(windows))]
pub async fn spawn_installer(_path: &Path) -> Result<()> {
    bail!("installing in place is only supported on Windows")
}

#[cfg(test)]
mod tests {
    use super::{
        Asset, LATEST, Progress, RELEASE, REPO, finish_download, from_release, is_newer,
        is_owned_asset, parse_digest, pick_asset, pick_windows, safe_installer_name, sha256_hex,
        temp_path,
    };

    fn asset_url(name: &str) -> String {
        format!("https://github.com/nmapleaf/swiftdl/releases/download/v1/{name}")
    }

    fn assets(names: &[&str]) -> Vec<Asset> {
        names
            .iter()
            .map(|n| Asset {
                name: n.to_string(),
                url: asset_url(n),
                digest: None,
                size: 1,
            })
            .collect()
    }

    #[test]
    fn each_pc_gets_its_own_windows_installer() {
        // Alphabetical, as GitHub lists them: arm64 comes before x64.
        let both = assets(&[
            "SwiftDL_1_arm64_installer.exe",
            "SwiftDL_1_arm64_en-US.msi",
            "SwiftDL_1_x64-setup.exe",
            "SwiftDL_1_x64_en-US.msi",
        ]);
        assert_eq!(
            pick_windows(&both, false).map(|a| a.url.as_str()),
            Some("https://github.com/nmapleaf/swiftdl/releases/download/v1/SwiftDL_1_x64-setup.exe"),
            "x64 must never get the ARM64 file"
        );
        assert_eq!(
            pick_windows(&both, true).map(|a| a.url.as_str()),
            Some("https://github.com/nmapleaf/swiftdl/releases/download/v1/SwiftDL_1_arm64_installer.exe")
        );
        // The ARM64 installer renamed away from "-setup.exe" so old updaters skip it.
        let renamed = assets(&["SwiftDL_1_arm64_installer.exe", "SwiftDL_1_x64-setup.exe"]);
        assert_eq!(
            pick_windows(&renamed, false).map(|a| a.url.as_str()),
            Some("https://github.com/nmapleaf/swiftdl/releases/download/v1/SwiftDL_1_x64-setup.exe")
        );
        assert_eq!(
            pick_windows(&renamed, true).map(|a| a.url.as_str()),
            Some("https://github.com/nmapleaf/swiftdl/releases/download/v1/SwiftDL_1_arm64_installer.exe")
        );
        // Legacy ARM64 NSIS names and other architectures are not candidates.
        let legacy = assets(&[
            "SwiftDL_1_arm64-setup.exe",
            "SwiftDL_1_x86-setup.exe",
            "SwiftDL_1_x64-setup.exe",
        ]);
        for arm in [false, true] {
            assert_eq!(
                pick_windows(&legacy, arm).map(|a| a.url.as_str()),
                Some("https://github.com/nmapleaf/swiftdl/releases/download/v1/SwiftDL_1_x64-setup.exe")
            );
        }
        // Only an x64 installer: an ARM64 PC runs it under emulation; nothing at all: None.
        let only_x64 = assets(&["SwiftDL_1_x64-setup.exe"]);
        assert_eq!(
            pick_windows(&only_x64, true).map(|a| a.url.as_str()),
            Some("https://github.com/nmapleaf/swiftdl/releases/download/v1/SwiftDL_1_x64-setup.exe")
        );
        assert_eq!(
            pick_windows(&assets(&["SwiftDL_1_arm64_installer.exe"]), false)
                .map(|a| a.url.as_str()),
            None
        );
    }

    #[test]
    fn compares_versions() {
        assert!(is_newer("v0.3.2", "0.3.1"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("v1.0.0", "0.99.0"));
        assert!(!is_newer("v0.3.1", "0.3.1"));
        assert!(!is_newer("v0.3.0", "0.3.1"));
        assert!(!is_newer("nightly", "0.3.1"));
    }

    #[test]
    fn progress_events_identify_their_install_attempt() {
        let event = serde_json::to_value(Progress {
            attempt: 42,
            phase: "downloading",
            downloaded: 20,
            total: Some(100),
        })
        .unwrap();
        assert_eq!(event["attempt"], 42);
        assert_eq!(event["phase"], "downloading");
    }

    #[test]
    fn parses_sha256_digests() {
        let hex = "a".repeat(64);
        assert_eq!(
            parse_digest(&format!("sha256:{hex}")).as_deref(),
            Some(hex.as_str())
        );
        // Case-insensitive on the algorithm and the hex; the hex comes back lowercase.
        assert_eq!(
            parse_digest(&format!("SHA256:{}", "ABCdef0123456789".repeat(4))).as_deref(),
            Some("abcdef0123456789".repeat(4).as_str())
        );
        // Wrong algorithm, wrong length, wrong characters, missing colon, missing digest.
        assert_eq!(parse_digest(&format!("sha512:{hex}")), None);
        assert_eq!(parse_digest(&format!("md5:{hex}")), None);
        assert_eq!(parse_digest(&format!("sha256:{}", "a".repeat(63))), None);
        assert_eq!(parse_digest(&format!("sha256:{}", "a".repeat(65))), None);
        assert_eq!(parse_digest(&format!("sha256:{}", "g".repeat(64))), None);
        assert_eq!(parse_digest(&"a".repeat(64)), None);
        assert_eq!(parse_digest(""), None);
    }

    #[test]
    fn verifies_downloads_against_the_digest() {
        // SHA256 of b"SwiftDL", taken with the same crate the download uses.
        let of_swiftdl = sha256_hex(b"SwiftDL");
        assert_eq!(
            of_swiftdl,
            parse_digest(&format!("sha256:{of_swiftdl}")).unwrap()
        );
        assert_eq!(
            of_swiftdl,
            sha256_hex(b"SwiftDL"),
            "hashing is deterministic, so a matching digest verifies"
        );
        assert_ne!(
            of_swiftdl,
            sha256_hex(b"swiftdl"),
            "any change in the bytes must change the hash"
        );
    }

    #[test]
    fn queries_only_our_repository() {
        assert_eq!(REPO, "nmapleaf/swiftdl");
        assert_eq!(
            LATEST,
            "https://api.github.com/repos/nmapleaf/swiftdl/releases/latest"
        );
        assert_eq!(
            RELEASE,
            "https://github.com/nmapleaf/swiftdl/releases/latest"
        );
    }

    #[test]
    fn accepts_only_our_release_asset_urls() {
        for valid in [
            "https://github.com/nmapleaf/swiftdl/releases/download/v0.5.2/SwiftDL_0.5.2_x64-setup.exe",
            "https://github.com/nmapleaf/swiftdl/releases/download/v0.5.2/SwiftDL_0.5.2_x64.dmg",
        ] {
            assert!(is_owned_asset(valid), "must accept {valid}");
        }
        for invalid in [
            "https://github.com/harshsinghsv/swiftdl/releases/download/v0.5.2/SwiftDL_0.5.2_x64-setup.exe",
            "https://github.com/other/swiftdl/releases/download/v0.5.2/SwiftDL_0.5.2_x64-setup.exe",
            "https://github.com/nmapleaf/other/releases/download/v0.5.2/SwiftDL_0.5.2_x64-setup.exe",
            "https://github.com/nmapleaf/swiftdl-evil/releases/download/v0.5.2/SwiftDL_0.5.2_x64-setup.exe",
            "https://github.com/nmapleaf/swiftdl/releases/download",
            "https://github.com/nmapleaf/swiftdl/releases/download/v1/",
            "https://github.com/nmapleaf/swiftdl/releases/download//file.exe",
            "https://github.com/nmapleaf/swiftdl/releases/download/v1/dir/file.exe",
            "https://github.com/nmapleaf/swiftdl/releases/download/v1/file.exe/extra",
            "https://github.com/nmapleaf/swiftdl/releases/download/v1\\SwiftDL_1_x64-setup.exe",
            "https://github.com/..\nmapleaf\\swiftdl\\releases\\download\\v1\\SwiftDL_1_x64-setup.exe",
            "https://github.com/nmapleaf/swiftdl/releases/download/v1/..%2Fother.exe",
            "https://github.com/nmapleaf/swiftdl/releases/download/v1/%2E%2E%2Fother.exe",
            "https://github.com/nmapleaf/swiftdl/releases",
            "https://github.com.evil.test/nmapleaf/swiftdl/releases/download/v0.5.2/SwiftDL_0.5.2_x64-setup.exe",
            "https://github.com@evil.test/nmapleaf/swiftdl/releases/download/v0.5.2/SwiftDL_0.5.2_x64-setup.exe",
            "http://github.com/nmapleaf/swiftdl/releases/download/v0.5.2/SwiftDL_0.5.2_x64-setup.exe",
            "https://github.com:444/nmapleaf/swiftdl/releases/download/v0.5.2/SwiftDL_0.5.2_x64-setup.exe",
            "https://github.com/nmapleaf/swiftdl/releases/download/v0.5.2/SwiftDL_0.5.2_x64-setup.exe?redirect=evil.test",
            "https://github.com/nmapleaf/swiftdl/releases/download/v0.5.2/SwiftDL_0.5.2_x64-setup.exe#evil.test",
            "not a URL",
        ] {
            assert!(!is_owned_asset(invalid), "must reject {invalid}");
        }
    }

    #[test]
    fn drops_untrusted_assets_before_platform_selection() {
        let own = asset_url("SwiftDL_1_x64-setup.exe");
        let upstream = own.replace("nmapleaf", "harshsinghsv");
        let asset = |url: &str| Asset {
            name: "SwiftDL_1_x64-setup.exe".into(),
            url: url.into(),
            digest: None,
            size: 1,
        };
        assert_eq!(
            pick_windows(&[asset(&own)], false).map(|a| a.url.as_str()),
            Some(own.as_str())
        );
        assert!(pick_windows(&[asset(&upstream)], false).is_none());
        assert_eq!(
            pick_windows(&[asset(&upstream), asset(&own)], false).map(|a| a.url.as_str()),
            Some(own.as_str())
        );

        if cfg!(windows) {
            assert!(pick_asset(&[asset(&upstream)]).is_none());
            assert_eq!(
                pick_asset(&[asset(&own)]).map(|a| a.url),
                Some(own.clone())
            );
        } else if cfg!(target_os = "macos") {
            let mut dmg = asset(&own);
            dmg.name = "SwiftDL_1_x64.dmg".into();
            dmg.url = own.replace("-setup.exe", ".dmg");
            let mut bad_dmg = dmg.clone();
            bad_dmg.url = upstream.replace("-setup.exe", ".dmg");
            assert!(pick_asset(&[bad_dmg]).is_none());
            assert_eq!(pick_asset(&[dmg.clone()]).map(|a| a.url), Some(dmg.url));
        } else {
            assert!(pick_asset(&[asset(&own)]).is_none());
        }
    }

    #[test]
    fn a_picked_asset_keeps_its_digest() {
        let hex = "ab".repeat(32);
        let asset = Asset {
            name: "SwiftDL_0.6.3_x64-setup.exe".into(),
            url: "https://github.com/nmapleaf/swiftdl/releases/download/v0.6.3/SwiftDL_0.6.3_x64-setup.exe".into(),
            digest: Some(format!("sha256:{hex}")),
            size: 31_000_000,
        };
        let up = super::to_update(
            "v0.6.3",
            "https://github.com/nmapleaf/swiftdl/releases/tag/v0.6.3",
            Some(asset),
            "",
        );
        assert_eq!(up.version, "0.6.3");
        assert_eq!(up.size, 31_000_000);
        assert_eq!(
            up.asset_digest.as_deref(),
            Some(hex.as_str()),
            "the picked asset keeps its digest"
        );
        assert_eq!(
            up.can_install,
            cfg!(windows),
            "in place only on Windows, and only with a digest"
        );
    }

    #[test]
    fn release_json_maps_to_the_update() {
        // The pick is this platform's (in place on Windows only), but the
        // version and page come through everywhere.
        let rel = serde_json::json!({
            "tag_name": "v99.0.0",
            "html_url": "https://github.com/nmapleaf/swiftdl/releases/tag/v99.0.0",
            "body": "## Changes\n- Fixed things",
            "assets": [{ "name": "SwiftDL_99.0.0_x64-setup.exe", "browser_download_url": "https://github.com/nmapleaf/swiftdl/releases/download/v99.0.0/SwiftDL_99.0.0_x64-setup.exe", "digest": format!("sha256:{}", "ab".repeat(32)), "size": 31_000_000u64 }]
        });
        let up = from_release(&rel).expect("a newer release maps to an update");
        assert_eq!(up.version, "99.0.0");
        assert_eq!(
            up.page,
            "https://github.com/nmapleaf/swiftdl/releases/tag/v99.0.0"
        );
        assert_eq!(up.notes, "## Changes\n- Fixed things");
        assert_eq!(up.can_install, cfg!(windows));
        // Notes are optional: missing, null and empty all map to "".
        for body in [serde_json::Value::Null, serde_json::json!("")] {
            let rel = serde_json::json!({
                "tag_name": "v99.0.0",
                "body": body,
            });
            let up = from_release(&rel).expect("release still maps to an update");
            assert_eq!(up.notes, "");
        }
        let rel = serde_json::json!({ "tag_name": "v99.0.0" });
        assert_eq!(from_release(&rel).unwrap().notes, "");
        // An old version, a draft or a prerelease is not an update at all.
        assert!(from_release(&serde_json::json!({ "tag_name": "v0.0.1" })).is_none());
        assert!(
            from_release(&serde_json::json!({ "tag_name": "v9.0.0", "draft": true })).is_none()
        );
        assert!(
            from_release(&serde_json::json!({ "tag_name": "v9.0.0", "prerelease": true }))
                .is_none()
        );
    }

    #[test]
    fn update_snapshot_serializes_with_its_sequence() {
        let snapshot = super::UpdateSnapshot {
            seq: 7,
            update: Some(crate::update::test_update("1.2.3")),
        };
        let value = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(value["seq"], 7);
        assert_eq!(value["update"]["version"], "1.2.3");
        let empty = super::UpdateSnapshot {
            seq: 0,
            update: None,
        };
        let value = serde_json::to_value(&empty).unwrap();
        assert_eq!(value["seq"], 0);
        assert!(value["update"].is_null());
    }

    #[test]
    fn a_missing_or_malformed_digest_never_installs_in_place() {
        let asset = |digest: Option<&str>| {
            Asset {
            name: "SwiftDL_9_x64-setup.exe".into(),
            url: "https://github.com/nmapleaf/swiftdl/releases/download/v9/SwiftDL_9_x64-setup.exe".into(),
            digest: digest.map(str::to_string),
            size: 100,
        }
        };
        let bad = [
            None,
            Some(""),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"), // no sha256: prefix
            Some("sha512:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
            Some("sha256:0123456789abcdef"), // far too short
        ];
        for digest in bad {
            let up = super::to_update("v9.0.0", "https://x/", Some(asset(digest)), "");
            assert_eq!(up.asset_digest, None, "an unverifiable digest is dropped");
            assert!(
                !up.can_install,
                "no digest, no in-place install, no 'run anyway'"
            );
        }
    }

    #[test]
    fn installer_names_must_be_bare_exe_files() {
        assert_eq!(
            safe_installer_name("SwiftDL_1_x64-setup.exe").as_deref(),
            Some("SwiftDL_1_x64-setup.exe")
        );
        assert_eq!(safe_installer_name("../SwiftDL-setup.exe"), None);
        assert_eq!(safe_installer_name("dir/SwiftDL-setup.exe"), None);
        assert_eq!(safe_installer_name("dir\\SwiftDL-setup.exe"), None);
        assert_eq!(safe_installer_name(".."), None);
        assert_eq!(safe_installer_name("SwiftDL-setup.msi"), None);
        assert_eq!(safe_installer_name(""), None);
    }

    #[test]
    fn a_size_mismatch_deletes_the_download() {
        let temp = temp_path();
        std::fs::write(&temp, b"SwiftDL").unwrap();
        let ok = sha256_hex(b"SwiftDL");
        assert_eq!(
            finish_download(&temp, "SwiftDL-setup.exe", 8, 7, &ok, &ok)
                .unwrap_err()
                .to_string(),
            "update-size-mismatch:8:7",
            "wrong size must be refused with a stable UI error"
        );
        assert!(!temp.exists(), "the refused download must be deleted");
    }

    #[test]
    fn a_digest_mismatch_deletes_the_download() {
        let temp = temp_path();
        std::fs::write(&temp, b"SwiftDL").unwrap();
        let real = sha256_hex(b"SwiftDL");
        let tampered = finish_download(
            &temp,
            "SwiftDL-setup.exe",
            7,
            7,
            &sha256_hex(b"swiftdl"),
            &real,
        );
        assert_eq!(
            tampered.unwrap_err().to_string(),
            "update-digest-mismatch",
            "a wrong hash must be refused with a stable UI error"
        );
        assert!(!temp.exists(), "the tampered download must be deleted");
    }

    #[test]
    fn a_verified_download_is_renamed_into_place() {
        let temp = temp_path();
        std::fs::write(&temp, b"SwiftDL").unwrap();
        let real = sha256_hex(b"SwiftDL");
        let name = format!("{}.exe", temp.file_name().unwrap().to_string_lossy());
        let final_path = finish_download(&temp, &name, 7, 7, &real, &real).unwrap();
        assert_eq!(final_path.file_name().unwrap().to_str(), Some(name.as_str()));
        assert_eq!(
            std::fs::read(&final_path).unwrap(),
            b"SwiftDL",
            "the bytes on disk are the ones that were hashed"
        );
        assert!(!temp.exists(), "the temp file is gone once renamed");
        let _ = std::fs::remove_file(&final_path);
    }
}
