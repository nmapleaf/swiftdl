//! Tells the user about a newer SwiftDL release on GitHub, and installs it.
//!
//! On Windows the installer is downloaded and run in place; elsewhere the
//! download opens in the browser, since a .dmg or Linux package needs the
//! user's hands anyway.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;
use swiftdl_engine::Client;
use url::{Host, Url};

const REPO: &str = "nmapleaf/swiftdl";
const LATEST: &str = "https://api.github.com/repos/nmapleaf/swiftdl/releases/latest";
const RELEASE: &str = "https://github.com/nmapleaf/swiftdl/releases/latest";

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    pub version: String,
    /// The release page, with the full notes.
    pub page: String,
    /// This platform's installer, when the release has one.
    pub asset: Option<String>,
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
fn is_owned_asset(url: &str) -> bool {
    if url
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte == b'\\' || byte == b'%')
    {
        return false;
    }
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    // Do not let the URL parser turn a different raw path into a trusted one.
    if parsed.as_str() != url {
        return false;
    }
    let url = parsed;
    let expected = ["nmapleaf", "swiftdl", "releases", "download"];
    url.scheme() == "https"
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
        })
}

/// This platform's installer among the release's assets.
fn pick_asset(names: &[(String, String)]) -> Option<String> {
    if cfg!(windows) {
        return pick_windows(names, cfg!(target_arch = "aarch64"));
    }
    if cfg!(target_os = "macos") {
        return names
            .iter()
            .find(|(name, url)| name.ends_with(".dmg") && is_owned_asset(url))
            .map(|(_, url)| url.clone());
    }
    None // Linux: .deb, .rpm or AppImage; let the user choose on the page.
}

/// The Windows installer for this CPU. An ARM64 PC takes the ARM64 one; every
/// other PC takes the x64 one and never the ARM64 one (Windows refuses to run it).
fn pick_windows(names: &[(String, String)], arm: bool) -> Option<String> {
    let installers = names.iter().filter(|(n, url)| {
        (n.ends_with("-setup.exe") || n.ends_with("_installer.exe")) && is_owned_asset(url)
    });
    let for_arm = |n: &str| n.contains("arm64");
    let mut found = installers.clone().find(|(n, _)| for_arm(n) == arm);
    // An ARM64 PC with no ARM64 installer in the release runs the x64 one.
    if found.is_none() && arm {
        found = installers.clone().next();
    }
    found.map(|(_, url)| url.clone())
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
    let tag = rel["tag_name"].as_str().unwrap_or_default();
    if rel["draft"].as_bool() == Some(true)
        || rel["prerelease"].as_bool() == Some(true)
        || !is_newer(tag, env!("CARGO_PKG_VERSION"))
    {
        return Ok(None);
    }
    let assets: Vec<(String, String)> = rel["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            Some((
                a["name"].as_str()?.to_string(),
                a["browser_download_url"].as_str()?.to_string(),
            ))
        })
        .collect();
    Ok(Some(Update {
        version: tag.trim_start_matches('v').to_string(),
        page: rel["html_url"].as_str().unwrap_or(RELEASE).to_string(),
        asset: pick_asset(&assets),
    }))
}

/// Downloads the Windows installer and starts it. The caller then quits the
/// app so the installer can replace it; `/P` shows only a progress bar, `/UPDATE` keeps
/// the user's shortcuts, and `/R` starts SwiftDL again afterwards.
#[cfg(windows)]
pub async fn run_installer(client: &Client, url: &str) -> Result<()> {
    let Some(url) = Url::parse(url)
        .ok()
        .filter(|url| is_owned_asset(url.as_str()))
    else {
        bail!("refusing to install from an untrusted source");
    };
    let name = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or("SwiftDL-setup.exe");
    let bytes = client
        .get(url.as_str())
        .header("User-Agent", "SwiftDL")
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, &bytes).with_context(|| format!("could not save {}", path.display()))?;
    std::process::Command::new(&path)
        .args(["/P", "/R", "/UPDATE"])
        .spawn()
        .context("could not start the installer")?;
    Ok(())
}

#[cfg(not(windows))]
pub async fn run_installer(_client: &Client, _url: &str) -> Result<()> {
    bail!("installing in place is only supported on Windows")
}

#[cfg(test)]
mod tests {
    use super::{LATEST, RELEASE, REPO, is_newer, is_owned_asset, pick_asset, pick_windows};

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
        let own =
            "https://github.com/nmapleaf/swiftdl/releases/download/v1/SwiftDL_1_x64-setup.exe";
        let upstream =
            "https://github.com/harshsinghsv/swiftdl/releases/download/v1/SwiftDL_1_x64-setup.exe";
        assert_eq!(
            pick_windows(&[("SwiftDL_1_x64-setup.exe".into(), own.into())], false).as_deref(),
            Some(own)
        );
        assert_eq!(
            pick_windows(
                &[("SwiftDL_1_x64-setup.exe".into(), upstream.into())],
                false
            ),
            None
        );
        assert_eq!(
            pick_windows(
                &[
                    ("SwiftDL_1_x64-setup.exe".into(), upstream.into()),
                    ("SwiftDL_1_x64-setup.exe".into(), own.into())
                ],
                false
            )
            .as_deref(),
            Some(own)
        );

        if cfg!(windows) {
            assert_eq!(
                pick_asset(&[("SwiftDL_1_x64-setup.exe".into(), upstream.into())]),
                None
            );
            assert_eq!(
                pick_asset(&[("SwiftDL_1_x64-setup.exe".into(), own.into())]).as_deref(),
                Some(own)
            );
        } else if cfg!(target_os = "macos") {
            assert_eq!(
                pick_asset(&[("SwiftDL_1_x64.dmg".into(), upstream.into())]),
                None
            );
            let own_dmg = own.replace("-setup.exe", ".dmg");
            assert_eq!(
                pick_asset(&[("SwiftDL_1_x64.dmg".into(), own_dmg.clone())]).as_deref(),
                Some(own_dmg.as_str())
            );
        } else {
            assert_eq!(
                pick_asset(&[("SwiftDL_1_x64-setup.exe".into(), own.into())]),
                None
            );
        }
    }

    #[test]
    fn each_pc_gets_its_own_windows_installer() {
        let names = |list: &[&str]| {
            list.iter()
                .map(|n| {
                    (
                        n.to_string(),
                        format!("https://github.com/nmapleaf/swiftdl/releases/download/v1/{n}"),
                    )
                })
                .collect::<Vec<_>>()
        };
        // Alphabetical, as GitHub lists them: arm64 comes before x64.
        let both = names(&[
            "SwiftDL_1_arm64-setup.exe",
            "SwiftDL_1_arm64_en-US.msi",
            "SwiftDL_1_x64-setup.exe",
            "SwiftDL_1_x64_en-US.msi",
        ]);
        let x64 =
            "https://github.com/nmapleaf/swiftdl/releases/download/v1/SwiftDL_1_x64-setup.exe";
        let arm64 =
            "https://github.com/nmapleaf/swiftdl/releases/download/v1/SwiftDL_1_arm64-setup.exe";
        assert_eq!(
            pick_windows(&both, false).as_deref(),
            Some(x64),
            "x64 must never get the ARM64 file"
        );
        assert_eq!(pick_windows(&both, true).as_deref(), Some(arm64));
        // The ARM64 installer renamed away from "-setup.exe" so old updaters skip it.
        let renamed = names(&["SwiftDL_1_arm64_installer.exe", "SwiftDL_1_x64-setup.exe"]);
        let arm64_installer = "https://github.com/nmapleaf/swiftdl/releases/download/v1/SwiftDL_1_arm64_installer.exe";
        assert_eq!(pick_windows(&renamed, false).as_deref(), Some(x64));
        assert_eq!(
            pick_windows(&renamed, true).as_deref(),
            Some(arm64_installer)
        );
        // Only an x64 installer: an ARM64 PC runs it under emulation; nothing at all: None.
        let only_x64 = names(&["SwiftDL_1_x64-setup.exe"]);
        assert_eq!(pick_windows(&only_x64, true).as_deref(), Some(x64));
        assert_eq!(
            pick_windows(&names(&["SwiftDL_1_arm64_installer.exe"]), false),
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
}
