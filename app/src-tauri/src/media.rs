//! Video sites (YouTube and others), through yt-dlp.
//!
//! These sites don't serve a plain file. YouTube's player streams through a
//! private protocol with no download address, so SwiftDL hands these pages
//! to yt-dlp, which keeps up with such changes, and to ffmpeg, which joins
//! the separate video and audio streams. Both are fetched into the app's
//! data folder the first time they're needed, and yt-dlp is kept current.

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};
use swiftdl_engine::{CancellationToken, Client, Outcome, Progress, SpeedLimiter};

/// Sites sent to yt-dlp instead of the regular engine.
const SITES: &[&str] = &[
    "youtube.com",
    "youtu.be",
    "youtube-nocookie.com",
    "vimeo.com",
    "x.com",
    "twitter.com",
    "reddit.com",
    "instagram.com",
    "tiktok.com",
    "facebook.com",
    "twitch.tv",
    "dailymotion.com",
    "soundcloud.com",
    "bilibili.com",
];

/// A video stream: an HLS playlist (.m3u8) or a DASH manifest (.mpd). These
/// come in many small pieces, so yt-dlp fetches them and ffmpeg joins them.
pub fn is_stream_url(url: &str) -> bool {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    path.starts_with("http") && (path.ends_with(".m3u8") || path.ends_with(".mpd"))
}

pub fn is_media_url(url: &str) -> bool {
    if is_stream_url(url) {
        return true;
    }
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let host = host.split(':').next().unwrap_or("").to_ascii_lowercase();
    SITES
        .iter()
        .any(|s| host == *s || host.ends_with(&format!(".{s}")))
}

/// Spotify's music is copy-protected, so no downloader can save it.
pub const SPOTIFY_MSG: &str = "Spotify's music is copy-protected, so SwiftDL can't download it.";

pub fn is_spotify(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| h == "spotify.com" || h.ends_with(".spotify.com"))
}

/// A YouTube playlist page (/playlist?list=...). A watch link that only carries
/// `list=` is one video from a playlist and stays one video.
pub fn is_playlist_url(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    let youtube = host == "youtube.com" || host.ends_with(".youtube.com");
    youtube && u.path() == "/playlist" && u.query_pairs().any(|(k, v)| k == "list" && !v.is_empty())
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistEntry {
    pub url: String,
    pub title: String,
    pub duration: Option<f64>,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
    pub title: String,
    pub entries: Vec<PlaylistEntry>,
}

/// yt-dlp's flat playlist answer, without the videos that are gone.
fn parse_playlist(v: &Value) -> Result<Playlist> {
    let entries: Vec<PlaylistEntry> = v["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let title = e["title"].as_str()?.trim().to_string();
            if title.is_empty() || title == "[Private video]" || title == "[Deleted video]" {
                return None;
            }
            let url = match (e["url"].as_str(), e["id"].as_str()) {
                (Some(u), _) if u.starts_with("http") => u.to_string(),
                (_, Some(id)) => format!("https://www.youtube.com/watch?v={id}"),
                _ => return None,
            };
            Some(PlaylistEntry {
                url,
                title,
                duration: e["duration"].as_f64(),
            })
        })
        .take(500)
        .collect();
    if entries.is_empty() {
        bail!("that playlist has no videos SwiftDL can download");
    }
    Ok(Playlist {
        title: v["title"].as_str().unwrap_or("Playlist").to_string(),
        entries,
    })
}

/// The videos in a playlist, for the person to choose from.
pub async fn playlist(
    client: &Client,
    url: &str,
    headers: Vec<(String, String)>,
) -> Result<Playlist> {
    if is_spotify(url) {
        bail!("{SPOTIFY_MSG}");
    }
    let cancel = CancellationToken::new();
    let tools = ensure_tools(client, &PROBE_NOTE, false, &cancel)
        .await?
        .context("cancelled")?;
    *PROBE_NOTE.lock().unwrap() = None;
    let json = ytdlp_run(
        tools.ytdlp,
        url.to_string(),
        headers,
        false,
        &["--flat-playlist", "--yes-playlist"],
        None,
    )
    .await?;
    parse_playlist(&serde_json::from_slice(&json).context("yt-dlp gave an unexpected answer")?)
}

/// What a playlist choice means: the format, the file's extension and its category.
/// Audio is the best AAC; video is up to 1080p or the best there is.
pub fn playlist_format(mode: &str) -> (&'static str, &'static str, &'static str) {
    match mode {
        "audio" => ("ba[ext=m4a]/ba", "m4a", "Music"),
        "best" => ("bv*+ba/b", "mp4", "Video"),
        _ => (
            "bv*[height<=1080][vcodec^=avc1]+ba[ext=m4a]/bv*[height<=1080]+ba[ext=m4a]/bv*[height<=1080]+ba/b[height<=1080]/b",
            "mp4",
            "Video",
        ),
    }
}

/// Live status text for a media download ("Merging video and audio").
pub type Note = Arc<Mutex<Option<String>>>;

fn set_note(note: &Note, text: impl Into<String>) {
    *note.lock().unwrap() = Some(text.into());
}

// ---------- safe filesystem operations ----------

#[cfg(unix)]
fn nofollow_flag() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k"
        )
    ))]
    {
        0o100000
    }
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k"
        ))
    ))]
    {
        0o400000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux"
    )))]
    {
        0
    }
}

pub(crate) fn open_read_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to read a non-regular file: {}", path.display()),
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nofollow_flag());
    }
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to read a non-regular file: {}", path.display()),
        ));
    }
    Ok(file)
}

pub(crate) fn open_write_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to write a non-regular file: {}", path.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nofollow_flag()).mode(0o600);
    }
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to write a non-regular file: {}", path.display()),
        ));
    }
    Ok(file)
}

pub(crate) fn read_file_nofollow(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = open_read_nofollow(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn write_file_nofollow(
    path: &Path,
    bytes: &[u8],
    create_new: bool,
    private: bool,
) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if create_new || !meta.file_type().is_file() {
                return Err(std::io::Error::new(
                    if create_new {
                        std::io::ErrorKind::AlreadyExists
                    } else {
                        std::io::ErrorKind::InvalidInput
                    },
                    format!("refusing to write {}", path.display()),
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    if create_new {
        options.create_new(true);
    } else {
        options.create(true).truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nofollow_flag());
        if private || create_new {
            options.mode(0o600);
        }
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to write {}", path.display()),
        ));
    }
    file.write_all(bytes)
}

pub(crate) fn remove_regular_nofollow(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            std::fs::remove_file(path)?;
            Ok(true)
        }
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing to remove a non-regular file: {}", path.display()),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

// ---------- tools ----------

fn tools_dir() -> PathBuf {
    crate::browser::data_dir().join("tools")
}

fn ytdlp_path() -> PathBuf {
    if cfg!(target_os = "macos") {
        // The unpacked build: see `install_macos_ytdlp`.
        return tools_dir().join("yt-dlp-macos").join("yt-dlp_macos");
    }
    tools_dir().join(if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    })
}

fn ytdlp_asset() -> &'static str {
    if cfg!(windows) {
        "yt-dlp.exe"
    } else if cfg!(target_os = "macos") {
        "yt-dlp_macos"
    } else if cfg!(target_arch = "aarch64") {
        "yt-dlp_linux_aarch64"
    } else {
        "yt-dlp_linux"
    }
}

const FFMPEG_EXE: &str = if cfg!(windows) {
    "ffmpeg.exe"
} else {
    "ffmpeg"
};

const DENO_EXE: &str = if cfg!(windows) { "deno.exe" } else { "deno" };

fn deno_path() -> PathBuf {
    tools_dir().join("deno").join(DENO_EXE)
}

fn deno_asset() -> &'static str {
    match (
        cfg!(windows),
        cfg!(target_os = "macos"),
        cfg!(target_arch = "aarch64"),
    ) {
        (true, _, true) => "deno-aarch64-pc-windows-msvc.zip",
        (true, _, false) => "deno-x86_64-pc-windows-msvc.zip",
        (_, true, true) => "deno-aarch64-apple-darwin.zip",
        (_, true, false) => "deno-x86_64-apple-darwin.zip",
        (_, false, true) => "deno-aarch64-unknown-linux-gnu.zip",
        (_, false, false) => "deno-x86_64-unknown-linux-gnu.zip",
    }
}

/// Folder holding ffmpeg: our own copy (Windows), or the system's.
fn ffmpeg_dir() -> Option<PathBuf> {
    let own = tools_dir().join("ffmpeg");
    if own.join(FFMPEG_EXE).exists() {
        return Some(own);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from))
        .find(|d| d.join(FFMPEG_EXE).is_file())
}

static TOOLS: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

struct Tools {
    ytdlp: PathBuf,
    ffmpeg: Option<PathBuf>,
}

/// macOS marks files written by a program that was itself downloaded in a
/// browser, and a program launched from the browser's extension inherits that.
/// yt-dlp then unpacks its Python.framework into a quarantined folder and macOS
/// reports it "damaged" (#21). Clearing the mark from our tools folder avoids it.
#[cfg(target_os = "macos")]
fn strip_quarantine() {
    let _ = Command::new("xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(tools_dir())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}
#[cfg(not(target_os = "macos"))]
fn strip_quarantine() {}

/// On a Mac, yt-dlp comes as the build that is already unpacked (a program plus
/// an `_internal` folder). The single-file build unpacks its Python.framework
/// into a fresh temporary folder on every run, outside anything we can clean,
/// and macOS refuses it as "damaged" (#21). Unpacked once here, the mark can
/// be cleared from every file before yt-dlp ever runs.
async fn install_macos_ytdlp(
    client: &Client,
    note: &Note,
    cancel: &CancellationToken,
) -> Result<Option<()>> {
    let dir = tools_dir().join("yt-dlp-macos");
    let fresh = tools_dir().join("yt-dlp-macos.new");
    let zip = tools_dir().join("yt-dlp_macos.zip");
    let url = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_macos.zip";
    let Some(()) = fetch(client, url, &zip, note, "Getting yt-dlp", cancel)
        .await
        .context("couldn't download yt-dlp")?
    else {
        return Ok(None);
    };
    if cancel.is_cancelled() {
        *note.lock().unwrap() = None;
        return Ok(None);
    }
    set_note(note, "Unpacking yt-dlp");
    let _ = std::fs::remove_dir_all(&fresh);
    let unpacked = unpack_zip(&zip, &fresh);
    let _ = std::fs::remove_file(&zip);
    unpacked.context("couldn't unpack yt-dlp")?;
    let _ = std::fs::remove_file(tools_dir().join("yt-dlp")); // the old single-file build
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::rename(&fresh, &dir)?;
    strip_quarantine();
    stamp_update();
    Ok(Some(()))
}

/// Unpacks a whole zip, keeping each file's permissions.
fn unpack_zip(zip: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest)?;
    let mut archive = zip::ZipArchive::new(std::fs::File::open(zip)?)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        let out = dest.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::File::create(&out)?;
        std::io::copy(&mut entry, &mut file)?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&out, std::fs::Permissions::from_mode(mode & 0o777))?;
        }
    }
    Ok(())
}

fn remove_dir_all_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

type DenoVerifyCache = Mutex<Option<(PathBuf, u64, Option<SystemTime>)>>;

static VERIFIED_OWN_DENO: LazyLock<DenoVerifyCache> = LazyLock::new(|| Mutex::new(None));

fn verify_deno_binary(path: &Path) -> bool {
    command(path)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn deno_file_key(path: &Path) -> Option<(PathBuf, u64, Option<SystemTime>)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some((path.to_path_buf(), meta.len(), meta.modified().ok()))
}

fn usable_own_deno_with(
    path: &Path,
    cache: &DenoVerifyCache,
    verify: impl FnOnce(&Path) -> bool,
) -> bool {
    let Some(key) = deno_file_key(path) else {
        return false;
    };
    if cache.lock().unwrap().as_ref() == Some(&key) {
        return true;
    }
    let ok = verify(path);
    let mut slot = cache.lock().unwrap();
    if ok && deno_file_key(path).as_ref() == Some(&key) {
        *slot = Some(key);
        true
    } else {
        *slot = None;
        false
    }
}

fn usable_own_deno(path: &Path) -> bool {
    usable_own_deno_with(path, &VERIFIED_OWN_DENO, verify_deno_binary)
}

fn install_deno_archive(zip: &Path, dir: &Path) -> Result<()> {
    install_deno_archive_with(zip, dir, &verify_deno_binary)
}

/// Extracts only a non-empty regular `DENO_EXE` into a brand-new `dir.new`,
/// runs `verify` on it before replacing `dir`, and removes the completed zip.
fn install_deno_archive_with(zip: &Path, dir: &Path, verify: &dyn Fn(&Path) -> bool) -> Result<()> {
    let fresh = dir.with_extension("new");
    let mut created_fresh = false;
    let installed = (|| -> Result<()> {
        remove_dir_all_if_exists(&fresh)?;
        std::fs::create_dir(&fresh)?;
        created_fresh = true;
        let fresh_bin = fresh.join(DENO_EXE);
        let mut archive = zip::ZipArchive::new(std::fs::File::open(zip)?)?;
        if archive.has_duplicate_names() {
            bail!("Deno archive contains duplicate entries");
        }
        let mut written = false;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            if entry.is_dir() {
                continue;
            }
            let Some(rel) = entry.enclosed_name() else {
                continue;
            };
            if rel != Path::new(DENO_EXE) {
                continue;
            }
            if let Some(mode) = entry.unix_mode() {
                if mode & 0o170000 == 0o120000 {
                    bail!("refusing to install Deno from a symlink entry");
                }
            }
            if written {
                bail!("archive contains more than one Deno binary");
            }
            let mut out = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&fresh_bin)?;
            let bytes = std::io::copy(&mut entry, &mut out)?;
            if bytes == 0 {
                bail!("Deno binary in the archive is empty");
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                out.set_permissions(std::fs::Permissions::from_mode(0o755))?;
            }
            written = true;
        }
        if !written || deno_file_key(&fresh_bin).is_none() {
            bail!("Deno wasn't usable in the archive");
        }
        if !verify(&fresh_bin) {
            bail!("unpacked Deno failed to run");
        }
        remove_dir_all_if_exists(dir)?;
        std::fs::rename(&fresh, dir)?;
        *VERIFIED_OWN_DENO.lock().unwrap() = None;
        Ok(())
    })();
    let _ = remove_regular_nofollow(zip);
    match installed {
        Ok(()) => Ok(()),
        Err(e) => {
            if created_fresh {
                let _ = std::fs::remove_dir_all(&fresh);
            }
            Err(e)
        }
    }
}

/// Downloads Deno if no JavaScript runtime is available, for YouTube videos
/// that need a signed-in session to be read by yt-dlp.
async fn ensure_runtime(
    client: &Client,
    note: &Note,
    cancel: &CancellationToken,
) -> Result<Option<()>> {
    let _guard = tokio::select! {
        _ = cancel.cancelled() => {
            *note.lock().unwrap() = None;
            return Ok(None);
        }
        guard = TOOLS.lock() => guard,
    };
    if cancel.is_cancelled() {
        *note.lock().unwrap() = None;
        return Ok(None);
    }
    if js_runtime().is_some() {
        return Ok(Some(()));
    }
    crate::log::line(
        "this video needs your sign-in, and yt-dlp needs a JavaScript runtime for that: downloading Deno",
    );
    let zip = tools_dir().join("deno.zip");
    let dir = tools_dir().join("deno");
    let url = format!(
        "https://github.com/denoland/deno/releases/latest/download/{}",
        deno_asset()
    );
    let result: Result<Option<()>> = async {
        let Some(()) = fetch(client, &url, &zip, note, "Getting Deno", cancel).await? else {
            *note.lock().unwrap() = None;
            return Ok(None);
        };
        if cancel.is_cancelled() {
            let _ = remove_regular_nofollow(&zip);
            *note.lock().unwrap() = None;
            return Ok(None);
        }
        set_note(note, "Unpacking Deno");
        let (archive_zip, target_dir) = (zip.clone(), dir.clone());
        let installed = tauri::async_runtime::spawn_blocking(move || {
            install_deno_archive(&archive_zip, &target_dir)
        })
        .await;
        if cancel.is_cancelled() {
            *note.lock().unwrap() = None;
            return Ok(None);
        }
        installed.context("Deno install task failed")??;
        strip_quarantine();
        *note.lock().unwrap() = None;
        Ok(Some(()))
    }
    .await;
    match result {
        Ok(done) => Ok(done),
        Err(e) => {
            *note.lock().unwrap() = None;
            Err(e).context("couldn't download Deno")
        }
    }
}

/// Downloads yt-dlp (and ffmpeg on Windows) if they're missing.
#[cfg(unix)]
fn ensure_ytdlp_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let file = open_read_nofollow(path)?;
    let mode = file.metadata()?.permissions().mode();
    if mode & 0o100 == 0 {
        file.set_permissions(std::fs::Permissions::from_mode(mode | 0o100))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_ytdlp_executable(_path: &Path) -> Result<()> {
    Ok(())
}

async fn ensure_tools(
    client: &Client,
    note: &Note,
    need_ffmpeg: bool,
    cancel: &CancellationToken,
) -> Result<Option<Tools>> {
    let _guard = tokio::select! {
        _ = cancel.cancelled() => return Ok(None),
        guard = TOOLS.lock() => guard,
    };
    if cancel.is_cancelled() {
        return Ok(None);
    }
    std::fs::create_dir_all(tools_dir())?;
    let ytdlp = ytdlp_path();
    if cfg!(target_os = "macos") {
        if !ytdlp.exists() {
            if install_macos_ytdlp(client, note, cancel).await?.is_none() {
                *note.lock().unwrap() = None;
                return Ok(None);
            }
        } else {
            ensure_ytdlp_executable(&ytdlp)?;
            strip_quarantine();
            // The unpacked build can't update itself: fetch a fresh copy once a day.
            let stale = std::fs::metadata(stamp_path())
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .is_none_or(|age| age >= Duration::from_secs(24 * 3600));
            if stale {
                stamp_update();
                let (client, note) = (client.clone(), Note::default());
                tokio::spawn(async move {
                    // Runs only while nothing else is using the tools.
                    let _guard = TOOLS.lock().await;
                    let cancel = CancellationToken::new();
                    if let Err(e) = install_macos_ytdlp(&client, &note, &cancel).await {
                        crate::log::line(&format!("couldn't refresh yt-dlp: {e:#}"));
                    }
                });
            }
        }
    } else if !ytdlp.exists() {
        let tmp = tools_dir().join(".ytdlp.tmp");
        let _ = remove_regular_nofollow(&tmp);
        let url = format!(
            "https://github.com/yt-dlp/yt-dlp/releases/latest/download/{}",
            ytdlp_asset()
        );
        let Some(()) = fetch(client, &url, &tmp, note, "Getting yt-dlp", cancel)
            .await
            .context("couldn't download yt-dlp")?
        else {
            let _ = remove_regular_nofollow(&tmp);
            *note.lock().unwrap() = None;
            return Ok(None);
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = open_read_nofollow(&tmp)?;
            file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
        }
        strip_quarantine();
        if cancel.is_cancelled() {
            let _ = remove_regular_nofollow(&tmp);
            *note.lock().unwrap() = None;
            return Ok(None);
        }
        publish_file(&tmp, &ytdlp).context("couldn't install yt-dlp")?;
        stamp_update();
    } else {
        ensure_ytdlp_executable(&ytdlp)?;
        strip_quarantine();
        update_in_background(&ytdlp);
    }
    if need_ffmpeg {
        if ensure_windows_ffmpeg(client, note, cancel).await?.is_none() {
            *note.lock().unwrap() = None;
            return Ok(None);
        }
    }
    *note.lock().unwrap() = None;
    Ok(Some(Tools {
        ytdlp,
        ffmpeg: ffmpeg_dir(),
    }))
}

async fn ensure_windows_ffmpeg(
    client: &Client,
    note: &Note,
    cancel: &CancellationToken,
) -> Result<Option<()>> {
    if !cfg!(windows) || ffmpeg_dir().is_some() {
        return Ok(Some(()));
    }
    let own = tools_dir().join("ffmpeg").join(FFMPEG_EXE);
    crate::log::line(&format!(
        "ffmpeg not found ({}: {:?}), downloading it",
        own.display(),
        std::fs::metadata(&own).err()
    ));
    let zip = tools_dir().join("ffmpeg.zip");
    let url = "https://github.com/yt-dlp/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl-shared.zip";
    let Some(()) = fetch(client, url, &zip, note, "Getting ffmpeg", cancel)
        .await
        .context("couldn't download ffmpeg")?
    else {
        *note.lock().unwrap() = None;
        return Ok(None);
    };
    if cancel.is_cancelled() {
        *note.lock().unwrap() = None;
        return Ok(None);
    }
    set_note(note, "Unpacking ffmpeg");
    let unpacked = unpack_ffmpeg(&zip, &tools_dir().join("ffmpeg"));
    let _ = std::fs::remove_file(&zip);
    unpacked.context("couldn't unpack ffmpeg")?;
    Ok(Some(()))
}

/// Downloads `url` to `dest` with SwiftDL's own engine: many connections at
/// once, and resumable if the app is closed halfway. A single connection to
/// GitHub can crawl along at a few KB/s; ffmpeg alone is over 100 MB.
async fn fetch(
    client: &Client,
    url: &str,
    dest: &Path,
    note: &Note,
    label: &str,
    cancel: &CancellationToken,
) -> Result<Option<()>> {
    set_note(note, label);
    let req = swiftdl_engine::Request {
        url: url.to_string(),
        dest: dest.to_path_buf(),
        connections: 8,
        headers: Default::default(),
        restart: false,
        mirrors: vec![],
        max_request: None,
    };
    let progress = Arc::new(Progress::default());
    let ticker = {
        let (progress, note, label) = (progress.clone(), note.clone(), label.to_string());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let (got, total) = (
                    progress.downloaded.load(Ordering::Relaxed),
                    progress.total.load(Ordering::Relaxed),
                );
                if total > 0 {
                    set_note(&note, format!("{label} · {}%", got * 100 / total));
                }
            }
        })
    };
    let limiter = Arc::new(swiftdl_engine::SpeedLimiter::new(0));
    let done = swiftdl_engine::run(client, &req, progress, cancel.clone(), limiter).await;
    ticker.abort();
    let _ = ticker.await;
    match done? {
        Outcome::Completed => Ok(Some(())),
        Outcome::Paused => {
            *note.lock().unwrap() = None;
            Ok(None)
        }
    }
}

/// Copies the programs and libraries from the archive's `bin` folder.
fn unpack_ffmpeg(zip: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest)?;
    let mut archive = zip::ZipArchive::new(std::fs::File::open(zip)?)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name()?.replace('\\', "/");
        let Some((dir, file)) = name.rsplit_once('/') else {
            continue;
        };
        if !dir.ends_with("/bin") || file.is_empty() {
            continue;
        }
        let mut out = std::fs::File::create(dest.join(file))?;
        let mut buf = vec![];
        entry.read_to_end(&mut buf)?;
        out.write_all(&buf)?;
    }
    if !dest.join(FFMPEG_EXE).exists() {
        bail!("ffmpeg wasn't in the archive");
    }
    Ok(())
}

fn stamp_path() -> PathBuf {
    tools_dir().join("yt-dlp.checked")
}

fn stamp_update() {
    let _ = std::fs::write(stamp_path(), b"");
}

/// YouTube changes often and yt-dlp follows; check for a new yt-dlp once a day.
fn update_in_background(ytdlp: &Path) {
    let fresh = std::fs::metadata(stamp_path())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < Duration::from_secs(24 * 3600));
    if fresh {
        return;
    }
    stamp_update();
    let ytdlp = ytdlp.to_path_buf();
    std::thread::spawn(move || {
        let _ = command(&ytdlp)
            .arg("-U")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });
}

fn is_403_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("http error 403") || lower.contains("403: forbidden")
}

/// Updates yt-dlp (at most once every 10 minutes so a batch of blocked links
/// doesn't hammer GitHub) and clears its cache before retrying a 403 failure.
async fn refresh_ytdlp_and_cache(
    client: &Client,
    ytdlp: &Path,
    note: &Note,
    cancel: &CancellationToken,
) {
    let _guard = tokio::select! {
        _ = cancel.cancelled() => return,
        guard = TOOLS.lock() => guard,
    };
    if cancel.is_cancelled() {
        return;
    }
    let should_update = std::fs::metadata(stamp_path())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_none_or(|age| age >= Duration::from_secs(10 * 60));

    if should_update {
        set_note(note, "Updating yt-dlp");
        stamp_update();
        if cfg!(target_os = "macos") {
            match install_macos_ytdlp(client, note, cancel).await {
                Ok(Some(())) => {}
                Ok(None) => {
                    *note.lock().unwrap() = None;
                    return;
                }
                Err(e) => {
                    crate::log::line(&format!("couldn't update yt-dlp after 403: {e:#}"));
                }
            }
        } else {
            let mut cmd = command(ytdlp);
            cmd.arg("-U");
            match run_child_cancellable(cmd, cancel).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    *note.lock().unwrap() = None;
                    return;
                }
                Err(e) => {
                crate::log::line(&format!("couldn't run yt-dlp -U after 403: {e:#}"));
                }
            }
        }
    }

    if cancel.is_cancelled() {
        *note.lock().unwrap() = None;
        return;
    }
    set_note(note, "Clearing yt-dlp cache");
    let mut cmd = command(ytdlp);
    cmd.arg("--rm-cache-dir");
    match run_child_cancellable(cmd, cancel).await {
        Ok(Some(_)) | Ok(None) => {}
        Err(e) => {
            crate::log::line(&format!("couldn't clear yt-dlp cache after 403: {e:#}"));
        }
    }
}

/// ffmpeg itself, if we have it.
pub fn ffmpeg_path() -> Option<PathBuf> {
    ffmpeg_dir().map(|d| d.join(FFMPEG_EXE))
}

/// Gets ffmpeg first if it's missing (Windows), for joining streams.
pub async fn ensure_ffmpeg(
    client: &Client,
    note: &Note,
    cancel: &CancellationToken,
) -> Result<Option<()>> {
    if !cfg!(windows) || ffmpeg_dir().is_some() {
        return Ok(Some(()));
    }
    let _guard = tokio::select! {
        _ = cancel.cancelled() => return Ok(None),
        guard = TOOLS.lock() => guard,
    };
    if cancel.is_cancelled() {
        return Ok(None);
    }
    if ffmpeg_dir().is_some() {
        return Ok(Some(()));
    }
    ensure_windows_ffmpeg(client, note, cancel).await
}

pub fn quiet_command(program: &Path) -> Command {
    command(program)
}

fn command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::null());
    cmd
}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;

    type Handle = *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> Handle;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    pub struct JobObject(Handle);

    unsafe impl Send for JobObject {}

    impl JobObject {
        pub fn attach(child: &std::process::Child) -> std::io::Result<Self> {
            use std::os::windows::io::AsRawHandle;
            let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            if handle.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let job = JobObject(handle);
            if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(job)
        }

        pub fn terminate(&self) -> std::io::Result<()> {
            if unsafe { TerminateJobObject(self.0, 1) } == 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }
}

#[cfg(unix)]
fn prepare_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
    }
    unsafe {
        cmd.pre_exec(|| {
            if setpgid(0, 0) != 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

#[cfg(not(unix))]
fn prepare_process_group(_cmd: &mut Command) {}

#[cfg(unix)]
fn terminate_process_group(pid: u32) {
    if pid > 0 && pid <= i32::MAX as u32 {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        unsafe {
            kill(-(pid as i32), 9);
        }
    }
}

struct ProcessTree {
    #[cfg(windows)]
    job: Option<win_job::JobObject>,
}

fn attach_process_tree(child: &Child) -> ProcessTree {
    #[cfg(not(windows))]
    let _ = child;
    ProcessTree {
        #[cfg(windows)]
        job: match win_job::JobObject::attach(child) {
            Ok(job) => Some(job),
            Err(e) => {
                crate::log::line(&format!(
                    "couldn't attach a child process to a job object: {e}"
                ));
                None
            }
        },
    }
}

#[cfg(windows)]
fn terminate_windows_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let pid = pid.to_string();
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", pid.as_str()])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

struct ChildTree {
    child: Child,
    tree: ProcessTree,
}

impl ChildTree {
    fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
        prepare_process_group(cmd);
        let child = cmd.spawn()?;
        let tree = attach_process_tree(&child);
        Ok(Self { child, tree })
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    fn terminate(&mut self) {
        let _ = &self.tree;
        #[cfg(unix)]
        terminate_process_group(self.child.id());
        #[cfg(windows)]
        {
            if let Some(job) = &self.tree.job {
                if let Err(e) = job.terminate() {
                    crate::log::line(&format!(
                        "couldn't terminate a child process job object: {e}"
                    ));
                }
            }
            terminate_windows_tree(self.child.id());
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const READER_POLL: Duration = Duration::from_millis(25);
const READER_EXIT_GRACE: Duration = Duration::from_secs(2);

enum ChildFinish {
    Exited(std::process::ExitStatus),
    Cancelled,
    TimedOut,
}

fn readers_all_done(readers: &[Arc<AtomicBool>]) -> bool {
    readers
        .iter()
        .all(|done| done.load(Ordering::SeqCst))
}

fn supervise_child(
    child: &mut ChildTree,
    readers: &[Arc<AtomicBool>],
    cancel: Option<&CancellationToken>,
    deadline: Option<std::time::Instant>,
) -> Result<ChildFinish> {
    let mut status = None;
    let mut exited_at = None;
    loop {
        if cancel.is_some_and(|cancel| cancel.is_cancelled()) {
            child.terminate();
            return Ok(ChildFinish::Cancelled);
        }
        if status.is_none() {
            if let Some(exit) = child.try_wait()? {
                status = Some(exit);
                exited_at = Some(std::time::Instant::now());
            }
        }
        if let Some(exit) = status {
            if readers_all_done(readers) {
                return Ok(ChildFinish::Exited(exit));
            }
            if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                child.terminate();
                return Ok(ChildFinish::TimedOut);
            }
            if exited_at.is_some_and(|at| at.elapsed() >= READER_EXIT_GRACE) {
                child.terminate();
                return Ok(ChildFinish::Exited(exit));
            }
        } else if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            child.terminate();
            return Ok(ChildFinish::TimedOut);
        }
        std::thread::sleep(READER_POLL);
    }
}

/// Runs a child process while watching for cancellation; `None` means it was
/// cancelled and reaped, with its partial output removed by the caller.
pub(crate) async fn run_child_cancellable(
    mut cmd: Command,
    cancel: &CancellationToken,
) -> Result<Option<(std::process::ExitStatus, String)>> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let cancel = cancel.clone();
    let result = tauri::async_runtime::spawn_blocking(
        move || -> Result<Option<(std::process::ExitStatus, String)>> {
            let mut child = ChildTree::spawn(&mut cmd)?;
            let stderr = child.child.stderr.take();
            let reader_done = Arc::new(AtomicBool::new(false));
            let done_flag = reader_done.clone();
            let reader = std::thread::spawn(move || {
                let mut bytes = vec![];
                if let Some(mut stderr) = stderr {
                    let _ = stderr.read_to_end(&mut bytes);
                }
                done_flag.store(true, Ordering::SeqCst);
                String::from_utf8_lossy(&bytes).into_owned()
            });
            match supervise_child(&mut child, &[reader_done], Some(&cancel), None)? {
                ChildFinish::Exited(status) => {
                    let stderr = reader.join().unwrap_or_default();
                    Ok(Some((status, stderr)))
                }
                ChildFinish::Cancelled | ChildFinish::TimedOut => {
                    let _ = reader.join();
                    Ok(None)
                }
            }
        },
    )
    .await
    .map_err(|e| anyhow!("couldn't wait for the child process: {e}"))??;
    Ok(result)
}

/// Passes the browser's headers on to yt-dlp. Stream servers often refuse
/// requests without the page's cookies, referrer or user agent.
/// The proxy from Settings, passed to yt-dlp (empty: its own default).
static PROXY: LazyLock<Mutex<String>> = LazyLock::new(Default::default);

pub fn set_proxy(proxy: &str) {
    *PROXY.lock().unwrap() = proxy.trim().to_string();
}

/// The local address from Settings, passed to yt-dlp as --source-address.
static BIND: LazyLock<Mutex<String>> = LazyLock::new(Default::default);

pub fn set_bind(address: &str) {
    *BIND.lock().unwrap() = address.trim().to_string();
}

fn add_headers(cmd: &mut Command, headers: &[(String, String)]) {
    let proxy = PROXY.lock().unwrap().clone();
    if !proxy.is_empty() {
        cmd.arg("--proxy").arg(proxy);
    }
    let bind = BIND.lock().unwrap().clone();
    if !bind.is_empty() {
        cmd.arg("--source-address").arg(bind);
    }
    for (name, value) in headers.iter().filter(|(_, v)| !v.is_empty()) {
        match name.to_ascii_lowercase().as_str() {
            "referer" => {
                cmd.arg("--referer").arg(value);
            }
            "user-agent" => {
                cmd.arg("--user-agent").arg(value);
            }
            _ => {
                cmd.arg("--add-headers").arg(format!("{name}:{value}"));
            }
        }
    }
}

/// The browser headers to give yt-dlp. On YouTube, a signed-in browser's
/// cookies make yt-dlp use a client whose formats need a JavaScript runtime:
/// without one it finds no formats at all ("Requested format is not
/// available"). So the quick, runtime-free tries go without cookies; the retry
/// with a runtime keeps them, for age-restricted and private videos.
fn headers_for(url: &str, headers: &[(String, String)], with_js: bool) -> Vec<(String, String)> {
    let drop_cookies = !with_js && youtube_id(url).is_some();
    headers
        .iter()
        .filter(|(k, _)| !(drop_cookies && k.eq_ignore_ascii_case("cookie")))
        .cloned()
        .collect()
}

/// A yt-dlp command, told which JavaScript runtime to use. Current yt-dlp
/// needs one for full YouTube extraction; without it some formats go missing.
fn ytdlp_command(ytdlp: &Path) -> Command {
    let mut cmd = command(ytdlp);
    if let Some(rt) = js_runtime() {
        cmd.arg("--js-runtimes").arg(rt);
    }
    cmd
}

/// Our own Deno when installed, otherwise the first JavaScript runtime yt-dlp
/// supports that's on PATH.
fn js_runtime() -> Option<String> {
    let own = deno_path();
    if usable_own_deno(&own) {
        return Some(format!("deno:{}", own.display()));
    }
    static FOUND: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    FOUND
        .get_or_init(|| {
            let path = std::env::var_os("PATH")?;
            let exts: &[&str] = if cfg!(windows) {
                &[".exe", ".cmd"]
            } else {
                &[""]
            };
            ["deno", "node", "bun", "quickjs"]
                .into_iter()
                .find(|name| {
                    let bin = if *name == "quickjs" { "qjs" } else { name };
                    std::env::split_paths(&path)
                        .any(|d| exts.iter().any(|e| d.join(format!("{bin}{e}")).is_file()))
                })
                .map(String::from)
        })
        .clone()
}

const FORMAT_UNAVAILABLE_JS_MSG: &str =
    "This site needs a JavaScript runtime for yt-dlp. Install Node.js or Deno, then try again.";

fn needs_runtime_with(
    url: &str,
    headers: &[(String, String)],
    error: &str,
    has_runtime: bool,
) -> bool {
    if has_runtime || youtube_id(url).is_none() || error.contains(FORMAT_UNAVAILABLE_JS_MSG) {
        return false;
    }
    let has_cookie = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("cookie") && !v.trim().is_empty());
    if !has_cookie {
        return false;
    }
    let lower = error.to_lowercase();
    if [
        "sign in",
        "signed in",
        "age-restricted",
        "inappropriate",
        "private video",
        "members",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return true;
    }
    lower.contains("javascript runtime") && !lower.contains("requested format is not available")
}

fn needs_runtime(url: &str, headers: &[(String, String)], error: &str) -> bool {
    needs_runtime_with(url, headers, error, js_runtime().is_some())
}

fn raw_last_error(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("ERROR:"))
        .map(str::trim)
}

fn runtime_attempt_paused(cancelled: bool, result: &Result<Option<()>>) -> bool {
    cancelled || matches!(result, Ok(None))
}

fn exit_after_cancel(exit: Option<bool>, cancelled: bool) -> Option<bool> {
    if cancelled { None } else { exit }
}

// ---------- probing ----------

#[derive(Serialize, serde::Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Quality {
    pub label: String,
    /// yt-dlp format selector.
    pub format: String,
    pub ext: String,
    pub size: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaInfo {
    pub title: String,
    pub site: String,
    pub duration: Option<f64>,
    pub qualities: Vec<Quality>,
}

fn enough_qualities(i: &MediaInfo) -> bool {
    i.qualities.iter().any(|q| {
        q.label
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap_or("")
            .parse::<u32>()
            .is_ok_and(|h| h > 480)
    })
}

/// Whether `probe` should follow its quick lookup with a runtime-enabled try.
/// Without a runtime it never retries, so a failed Deno install preserves the
/// first error instead of retrying with cookies and overwriting it.
fn probe_retry_with_runtime(quick: &Result<MediaInfo>, has_runtime: bool) -> bool {
    has_runtime
        && match quick {
            Ok(info) => !enough_qualities(info),
            Err(_) => true,
        }
}

/// What looking up a video is doing right now ("Getting yt-dlp · 40%"), for
/// the New download window. None while yt-dlp itself is reading the page.
pub static PROBE_NOTE: LazyLock<Note> = LazyLock::new(Note::default);

/// Longest wait for yt-dlp to read a page before giving up.
const PROBE_LIMIT: Duration = Duration::from_secs(90);

/// Asks yt-dlp what the page offers, as a short list of qualities.
///
/// The first try runs without a JavaScript runtime: listing the qualities
/// doesn't need one, and with one YouTube takes 30-40 s instead of about 5.
/// Only if that comes back short (an error, or nothing above 480p) does it
/// ask again with the runtime. The download itself always gets the runtime.
pub async fn probe(
    client: &Client,
    url: &str,
    headers: Vec<(String, String)>,
) -> Result<MediaInfo> {
    if is_spotify(url) {
        bail!("{SPOTIFY_MSG}");
    }
    let cancel = CancellationToken::new();
    let tools = ensure_tools(client, &PROBE_NOTE, false, &cancel)
        .await?
        .context("cancelled")?;
    *PROBE_NOTE.lock().unwrap() = None;
    let quick = read_info(tools.ytdlp.clone(), url.to_string(), headers.clone(), false).await;
    if let Err(e) = &quick {
        if needs_runtime(url, &headers, &format!("{e:#}")) {
            if let Err(err) = ensure_runtime(client, &PROBE_NOTE, &cancel).await {
                crate::log::line(&format!("{err:#}"));
            }
        }
    }
    if !probe_retry_with_runtime(&quick, js_runtime().is_some()) {
        return quick;
    }
    if let Err(e) = &quick {
        crate::log::line(&format!(
            "quick lookup failed, trying with {}: {e:#}",
            js_runtime().unwrap_or_default()
        ));
    }
    match read_info(tools.ytdlp, url.to_string(), headers, true).await {
        Ok(info) => Ok(info),
        // Keep a short list or the first error over nothing.
        Err(e) => quick.or(Err(e)),
    }
}

/// Runs `yt-dlp -J` and returns its JSON, giving up after PROBE_LIMIT.
async fn ytdlp_json(
    ytdlp: PathBuf,
    url: String,
    headers: Vec<(String, String)>,
    with_js: bool,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<u8>> {
    ytdlp_run(ytdlp, url, headers, with_js, &["--no-playlist"], cancel).await
}

/// `yt-dlp -J` with `mode` options (one video, or a flat list of a playlist's videos).
async fn ytdlp_run(
    ytdlp: PathBuf,
    url: String,
    headers: Vec<(String, String)>,
    with_js: bool,
    mode: &[&str],
    cancel: Option<&CancellationToken>,
) -> Result<Vec<u8>> {
    let mut args: Vec<String> = mode.iter().map(|s| s.to_string()).collect();
    args.push(url.clone());
    let Some(out) = ytdlp_output(ytdlp, url.clone(), headers, with_js, args, cancel).await?
    else {
        bail!("cancelled");
    };
    ytdlp_stdout(out, &url)
}

/// Asks yt-dlp for the chosen format(s) of a download without downloading them.
async fn ytdlp_pick_with_js(
    ytdlp: PathBuf,
    job: &Job,
    saved: Option<PathBuf>,
    cancel: Option<&CancellationToken>,
    with_js: bool,
) -> Result<Option<Value>> {
    let url = job.url.clone();
    let headers = job.headers.clone();
    let mut args = vec![
        "-f".to_string(),
        job.format.clone(),
        "--no-playlist".to_string(),
    ];
    match saved {
        Some(path) => {
            args.push("--load-info-json".into());
            args.push(path.to_string_lossy().into_owned());
        }
        None => args.push(url.clone()),
    }
    let Some(out) = ytdlp_output(ytdlp, url.clone(), headers, with_js, args, cancel).await?
    else {
        return Ok(None);
    };
    let stdout = ytdlp_stdout(out, &url)?;
    serde_json::from_slice(&stdout)
        .context("yt-dlp gave an unexpected answer")
        .map(Some)
}

fn ytdlp_stdout(out: std::process::Output, url: &str) -> Result<Vec<u8>> {
    if !out.status.success() {
        crate::log::line(&format!(
            "yt-dlp couldn't read {url}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
        bail!(
            "{}",
            last_error(&String::from_utf8_lossy(&out.stderr))
                .unwrap_or_else(|| "yt-dlp couldn't read this page".into())
        );
    }
    Ok(out.stdout)
}

async fn ytdlp_output(
    ytdlp: PathBuf,
    url: String,
    headers: Vec<(String, String)>,
    with_js: bool,
    args: Vec<String>,
    cancel: Option<&CancellationToken>,
) -> Result<Option<std::process::Output>> {
    let cancel = cancel.cloned();
    let out = tauri::async_runtime::spawn_blocking(
        move || -> Result<Option<std::process::Output>> {
        let mut cmd = if with_js {
            ytdlp_command(&ytdlp)
        } else {
            command(&ytdlp)
        };
        cmd.arg("-J")
            .args(&args)
            .args(["--no-warnings", "--socket-timeout", "20"]);
        add_headers(&mut cmd, &headers_for(&url, &headers, with_js));
        // Plain anonymous pipes, as the common Windows launchers make. Rust's own
        // `Stdio::piped()` is a named pipe, and on some PCs yt-dlp's Python can't
        // write to it ("[Errno 22] Invalid argument", seen on Bilibili).
        let (mut so, so_w) = os_pipe::pipe()?;
        let (mut se, se_w) = os_pipe::pipe()?;
        cmd.stdout(so_w).stderr(se_w);
        let mut child = ChildTree::spawn(&mut cmd).context("couldn't start yt-dlp")?;
        // The command still holds the write ends; without this the readers never see the end.
        drop(cmd);
        // Read both pipes on their own threads so a full pipe can't stall yt-dlp.
        let out_done = Arc::new(AtomicBool::new(false));
        let out_flag = out_done.clone();
        let mut out_reader = Some(std::thread::spawn(move || {
            let mut b = vec![];
            let _ = so.read_to_end(&mut b);
            out_flag.store(true, Ordering::SeqCst);
            b
        }));
        let err_done = Arc::new(AtomicBool::new(false));
        let err_flag = err_done.clone();
        let mut err_reader = Some(std::thread::spawn(move || {
            let mut b = vec![];
            let _ = se.read_to_end(&mut b);
            err_flag.store(true, Ordering::SeqCst);
            b
        }));
        let deadline = std::time::Instant::now() + PROBE_LIMIT;
        let finished = supervise_child(
            &mut child,
            &[out_done, err_done],
            cancel.as_ref(),
            Some(deadline),
        )?;
        let join_readers = |out: &mut Option<std::thread::JoinHandle<Vec<u8>>>,
                            err: &mut Option<std::thread::JoinHandle<Vec<u8>>>|
         -> (Vec<u8>, Vec<u8>) {
            (
                out.take()
                    .and_then(|handle| handle.join().ok())
                    .unwrap_or_default(),
                err.take()
                    .and_then(|handle| handle.join().ok())
                    .unwrap_or_default(),
            )
        };
        match finished {
            ChildFinish::Cancelled => {
                let _ = join_readers(&mut out_reader, &mut err_reader);
                Ok(None)
            }
            ChildFinish::TimedOut => {
                let _ = join_readers(&mut out_reader, &mut err_reader);
                bail!(
                    "The site didn't answer in {} seconds. Check your connection and try again.",
                    PROBE_LIMIT.as_secs()
                );
            }
            ChildFinish::Exited(status) => {
                let (stdout, stderr) = join_readers(&mut out_reader, &mut err_reader);
                Ok(Some(std::process::Output {
                    status,
                    stdout,
                    stderr,
                }))
            }
        }
    },
    )
    .await??;
    Ok(out)
}

// ---------- YouTube: look the video up before the download is started ----------
//
// Most of the wait before a YouTube download is yt-dlp unscrambling the
// video's addresses. SwiftDL starts that the moment the quality menu opens
// and saves the answer; the download then hands it to yt-dlp
// (--load-info-json) and starts right away.

/// The video id of a YouTube watch, shorts, live, embed or youtu.be link.
fn youtube_id(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let host = u
        .host_str()?
        .trim_start_matches("www.")
        .trim_start_matches("m.");
    let path_id = ["/shorts/", "/live/", "/embed/"].iter().find_map(|prefix| {
        u.path()
            .strip_prefix(prefix)
            .map(|s| s.trim_end_matches('/').to_string())
    });
    let id = match host {
        "youtube.com" | "music.youtube.com" => path_id.or_else(|| {
            u.query_pairs()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.into_owned())
        }),
        "youtu.be" => path_id.or_else(|| Some(u.path().trim_start_matches('/').to_string())),
        _ => None,
    }?;
    if id.eq_ignore_ascii_case("videoseries") || id.eq_ignore_ascii_case("live_stream") {
        return None;
    }
    (id.len() >= 6
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    .then_some(id)
}

#[cfg(test)]
static TEST_LOOKUP_DIR: LazyLock<Mutex<Option<PathBuf>>> = LazyLock::new(|| Mutex::new(None));

fn lookup_path(url: &str) -> Option<PathBuf> {
    let name = format!("yt-{}.json", youtube_id(url)?);
    #[cfg(test)]
    if let Some(dir) = TEST_LOOKUP_DIR.lock().unwrap().as_ref() {
        return Some(dir.join(name));
    }
    Some(crate::browser::data_dir().join("cache").join(name))
}

/// A saved lookup young enough that its addresses still work (YouTube's last
/// about six hours; keep well inside that).
fn fresh_lookup(url: &str) -> Option<PathBuf> {
    let p = lookup_path(url)?;
    let age = std::fs::metadata(&p)
        .ok()?
        .modified()
        .ok()?
        .elapsed()
        .ok()?;
    (age < Duration::from_secs(2 * 3600)).then_some(p)
}

/// A short-lived lookup for a site that isn't YouTube. It can carry the
/// site's cookies, so it is created owner-only on Unix and removed when the
/// download stops using it.
struct SavedLookup(PathBuf);

impl Drop for SavedLookup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

static NEXT_LOOKUP: AtomicU64 = AtomicU64::new(0);

fn write_private_lookup(dir: &Path, json: &[u8]) -> Result<SavedLookup> {
    std::fs::create_dir_all(dir)?;
    for _ in 0..100 {
        let next = NEXT_LOOKUP.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("site-{}-{next}.json", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(json) {
                    let _ = std::fs::remove_file(&path);
                    return Err(e.into());
                }
                return Ok(SavedLookup(path));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    bail!("couldn't create a temporary lookup file")
}

#[cfg(unix)]
fn is_process_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let result = unsafe { kill(pid as i32, 0) };
    if result == 0 {
        return true;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(3) => false, // ESRCH: no such process; safe to clean up
        _ => true,        // EPERM or any uncertainty: keep the file
    }
}

#[cfg(not(unix))]
fn is_process_alive(pid: u32) -> bool {
    pid == std::process::id()
}

/// Removes lookups left behind by an earlier abnormal exit. Files belonging
/// to a live or current process are still in use and are left alone.
pub fn cleanup_stale_lookups_in(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let current = std::process::id();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name
            .strip_prefix("site-")
            .and_then(|name| name.strip_suffix(".json"))
        else {
            continue;
        };
        let Some((pid, seq)) = rest.split_once('-') else {
            continue;
        };
        if pid.is_empty()
            || seq.is_empty()
            || !pid.chars().all(|c| c.is_ascii_digit())
            || !seq.chars().all(|c| c.is_ascii_digit())
        {
            continue;
        }
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        if pid == current {
            continue;
        }
        if cfg!(unix) {
            if is_process_alive(pid) {
                continue;
            }
        } else {
            let old_enough = entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age >= Duration::from_secs(3600));
            if !old_enough {
                continue;
            }
        }
        if entry.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Videos being looked up right now.
static PREPARING: LazyLock<Mutex<std::collections::HashSet<String>>> =
    LazyLock::new(Default::default);

/// Looks a YouTube video up in the background and saves the answer.
pub async fn prepare(
    client: &Client,
    url: &str,
    headers: Vec<(String, String)>,
    cancel: &CancellationToken,
) {
    let (Some(id), Some(path)) = (youtube_id(url), lookup_path(url)) else {
        return;
    };
    if fresh_lookup(url).is_some() || !PREPARING.lock().unwrap().insert(id.clone()) {
        return;
    }
    let done: Result<Option<()>> = async {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let Some(tools) = ensure_tools(client, &Note::default(), false, cancel).await? else {
            return Ok(None);
        };
        let watch = format!("https://www.youtube.com/watch?v={id}");
        // With a JS runtime when there is one: only then are YouTube's speed
        // checks solved, and without that its servers send the file at a
        // crawl. It takes a few seconds, but runs while the user picks a
        // quality. Without a runtime (or if that fails), the quick lookup.
        let quick = || {
            ytdlp_json(
                tools.ytdlp.clone(),
                watch.clone(),
                headers.clone(),
                false,
                Some(cancel),
            )
        };
        let json = if js_runtime().is_some() {
            match ytdlp_json(
                tools.ytdlp.clone(),
                watch.clone(),
                headers.clone(),
                true,
                Some(cancel),
            )
            .await
            {
                Ok(j) => j,
                Err(_) if cancel.is_cancelled() => return Ok(None),
                Err(e) => {
                    crate::log::line(&format!(
                        "lookup of {id} with {} failed, trying without: {e:#}",
                        js_runtime().unwrap_or_default()
                    ));
                    quick().await?
                }
            }
        } else {
            match quick().await {
                Ok(j) => j,
                Err(e)
                    if !cancel.is_cancelled()
                        && needs_runtime_with(url, &headers, &format!("{e:#}"), false) =>
                {
                    // Pass `has_runtime = false` above and check inside the tools
                    // lock so a concurrent Deno install still gets a retry here.
                    // Background lookups use their own note, never PROBE_NOTE.
                    let installed = ensure_runtime(client, &Note::default(), cancel).await?;
                    if cancel.is_cancelled() || installed.is_none() {
                        return Ok(None);
                    }
                    ytdlp_json(
                        tools.ytdlp.clone(),
                        watch.clone(),
                        headers.clone(),
                        true,
                        Some(cancel),
                    )
                    .await?
                }
                Err(e) => return Err(e),
            }
        };
        if cancel.is_cancelled() {
            return Ok(None);
        }
        std::fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, &json)?;
        std::fs::rename(&tmp, &path)?;
        Ok(Some(()))
    }
    .await;
    if let Err(e) = done.as_ref() {
        if !cancel.is_cancelled() {
            crate::log::line(&format!("couldn't look up {url} ahead of time: {e:#}"));
        }
    }
    PREPARING.lock().unwrap().remove(&id);
}

/// The saved lookup for `url`, waiting for one that is still running.
async fn wait_for_lookup(url: &str, cancel: &CancellationToken) -> Option<PathBuf> {
    let id = youtube_id(url)?;
    for _ in 0..300 {
        if cancel.is_cancelled() {
            return None;
        }
        if !PREPARING.lock().unwrap().contains(&id) {
            break;
        }
        tokio::select! {
            _ = cancel.cancelled() => return None,
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
    if cancel.is_cancelled() {
        return None;
    }
    fresh_lookup(url)
}

async fn read_info(
    ytdlp: PathBuf,
    url: String,
    headers: Vec<(String, String)>,
    with_js: bool,
) -> Result<MediaInfo> {
    let stdout = ytdlp_json(ytdlp, url, headers, with_js, None).await?;
    let info: Value =
        serde_json::from_slice(&stdout).context("yt-dlp gave an unexpected answer")?;
    Ok(MediaInfo {
        title: info["title"].as_str().unwrap_or("video").to_string(),
        site: info["extractor_key"].as_str().unwrap_or("").to_string(),
        duration: info["duration"].as_f64(),
        qualities: qualities(&info),
    })
}

fn size_of(f: &Value) -> Option<u64> {
    f["filesize"]
        .as_u64()
        .or_else(|| f["filesize_approx"].as_u64())
}

fn exact_size_of(f: &Value) -> Option<u64> {
    f["filesize"].as_u64()
}

/// One entry per video height, best first, then audio only.
fn qualities(info: &Value) -> Vec<Quality> {
    let formats = info["formats"].as_array().cloned().unwrap_or_default();
    let has = |f: &Value, key: &str| f[key].as_str().is_some_and(|c| c != "none");
    let videos: Vec<&Value> = formats
        .iter()
        .filter(|f| has(f, "vcodec") && f["height"].as_u64().unwrap_or(0) > 0)
        .collect();
    let audios: Vec<&Value> = formats
        .iter()
        .filter(|f| has(f, "acodec") && !has(f, "vcodec"))
        .collect();
    let tbr = |f: &&Value| f["tbr"].as_f64().unwrap_or(0.0);
    let best_audio = audios
        .iter()
        .copied()
        .max_by(|a, b| tbr(a).total_cmp(&tbr(b)));
    let audio_size = best_audio.and_then(size_of);

    let mut heights: Vec<u64> = videos.iter().filter_map(|f| f["height"].as_u64()).collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    heights.dedup();
    // HDR is its own choice: on a video with HDR10 or HLG, a plain "2160p" used
    // to pick the HDR stream, which looks washed out on an ordinary screen.
    let is_hdr = |f: &Value| f["dynamic_range"].as_str().is_some_and(|d| d != "SDR");
    let mut list: Vec<Quality> = heights
        .into_iter()
        .flat_map(|h| {
            let at: Vec<&&Value> = videos.iter().filter(|f| f["height"].as_u64() == Some(h)).collect();
            let hdr: Vec<&&Value> = at.iter().copied().filter(|f| is_hdr(f)).collect();
            let sdr: Vec<&&Value> = at.iter().copied().filter(|f| !is_hdr(f)).collect();
            let entry = |set: &Vec<&&Value>, hdr_label: bool, format: String| -> Quality {
                let best = set.iter().copied().max_by(|a, b| tbr(a).total_cmp(&tbr(b))).copied();
                let fps = set.iter().filter_map(|f| f["fps"].as_f64()).fold(0.0, f64::max);
                let progressive = best.is_some_and(|f| has(f, "acodec"));
                let size = best.and_then(size_of).map(|v| if progressive { v } else { v + audio_size.unwrap_or(0) });
                let base = if fps > 30.5 { format!("{h}p{}", fps.round()) } else { format!("{h}p") };
                Quality { label: if hdr_label { format!("{base} HDR") } else { base }, format, ext: "mp4".into(), size }
            };
            // H.264 + AAC first: it plays everywhere. AV1/VP9 only where YouTube has
            // nothing else (1440p and 4K). Where HDR exists, the plain choice stays SDR.
            let plain = if hdr.is_empty() {
                format!("bv*[height={h}][vcodec^=avc1]+ba[ext=m4a]/bv*[height={h}]+ba[ext=m4a]/bv*[height={h}]+ba/b[height={h}]/bv*[height<={h}]+ba/b")
            } else {
                format!("bv*[height={h}][vcodec^=avc1]+ba[ext=m4a]/bv*[height={h}][dynamic_range=?SDR]+ba[ext=m4a]/bv*[height={h}][dynamic_range=?SDR]+ba/b[height={h}]/bv*[height<={h}][dynamic_range=?SDR]+ba/b")
            };
            let hdr_format = format!("bv*[height={h}][dynamic_range~=\"HDR|HLG|DV\"]+ba[ext=m4a]/bv*[height={h}][dynamic_range~=\"HDR|HLG|DV\"]+ba");
            let mut out = vec![];
            if !hdr.is_empty() {
                out.push(entry(&hdr, true, hdr_format));
            }
            if !sdr.is_empty() || hdr.is_empty() {
                out.push(entry(if sdr.is_empty() { &at } else { &sdr }, false, plain));
            }
            out
        })
        .collect();
    if let Some(a) = best_audio {
        let m4a = audios.iter().any(|f| f["ext"].as_str() == Some("m4a"));
        list.push(Quality {
            label: "Audio only".into(),
            format: "ba[ext=m4a]/ba".into(),
            ext: if m4a {
                "m4a".into()
            } else {
                a["ext"].as_str().unwrap_or("m4a").into()
            },
            size: if m4a {
                audios
                    .iter()
                    .filter(|f| f["ext"].as_str() == Some("m4a"))
                    .filter_map(|f| size_of(f))
                    .max()
            } else {
                size_of(a)
            },
        });
    }
    if list.is_empty() {
        list.push(Quality {
            label: "Best quality".into(),
            format: "bv*+ba/b".into(),
            ext: info["ext"].as_str().unwrap_or("mp4").into(),
            size: None,
        });
    }
    list
}

fn last_error(stderr: &str) -> Option<String> {
    let e = stderr
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("ERROR: "))
        .map(|e| e.trim().to_string())?;
    if e.contains("Requested format is not available") && js_runtime().is_none() {
        return Some(FORMAT_UNAVAILABLE_JS_MSG.into());
    }
    // A stream address the site no longer serves: links like these expire, or
    // work once, and "generic" is yt-dlp's name for a plain address.
    if e.contains("[generic]")
        && (e.contains("HTTP Error 404")
            || e.contains("HTTP Error 403")
            || e.contains("HTTP Error 410"))
    {
        return Some("The site no longer gives out this stream link. Such links can expire or work only once: play the video again in the browser, then use SwiftDL on it.".into());
    }
    // yt-dlp's advice names its own flags, which mean nothing here.
    let lower = e.to_lowercase();
    if lower.contains("--cookies")
        || lower.contains("logged-in")
        || lower.contains("authentication is required")
        || lower.contains("login required")
    {
        return Some("This site needs you to be signed in. Download it with the SwiftDL extension in a browser where you're signed in, so your session is passed on.".into());
    }
    Some(e)
}

// ---------- downloading ----------

pub struct Job {
    pub url: String,
    pub format: String,
    pub dest: PathBuf,
    /// Where temporary site lookups shared with the download manager live.
    pub cache_dir: PathBuf,
    /// The browser's Cookie, Referer and User-Agent, when it came from one.
    pub headers: Vec<(String, String)>,
    /// Subtitles, SponsorBlock and the like, added once the file is down.
    pub extras: Extras,
}

/// What to add to a finished video (Settings, Video links).
#[derive(Clone, Default, Debug)]
pub struct Extras {
    /// Subtitle languages to embed, like "en" or "en, hi". Empty = none.
    pub subtitles: String,
    /// SponsorBlock: "off", "mark" (as chapters) or "remove" (cut out).
    pub sponsorblock: String,
    /// The thumbnail as cover art, the title and channel, and chapters.
    pub embed_info: bool,
}

impl Extras {
    /// yt-dlp's options for these extras; empty when there's nothing to add.
    pub fn args(&self, audio_only: bool) -> Vec<String> {
        let mut a: Vec<String> = vec![];
        if self.embed_info {
            a.extend(
                ["--embed-thumbnail", "--embed-metadata", "--embed-chapters"].map(String::from),
            );
        }
        // Exact languages only: a pattern like "en.*" also picks YouTube's
        // machine translations ("en-de"), which it rate-limits.
        let langs: Vec<String> = self
            .subtitles
            .split([',', ' ', ';'])
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if !langs.is_empty() && !audio_only {
            let with_orig: Vec<String> = langs
                .iter()
                .flat_map(|l| [l.clone(), format!("{l}-orig")])
                .collect();
            a.extend(
                [
                    "--write-subs",
                    "--write-auto-subs",
                    "--embed-subs",
                    "--sub-langs",
                ]
                .map(String::from),
            );
            a.push(with_orig.join(","));
        }
        match self.sponsorblock.as_str() {
            "mark" => a.extend(["--sponsorblock-mark", "all"].map(String::from)),
            "remove" => a.extend(
                [
                    "--sponsorblock-remove",
                    "sponsor,selfpromo,interaction,intro,outro",
                ]
                .map(String::from),
            ),
            _ => {}
        }
        a
    }

    fn describe(&self) -> &'static str {
        match (self.subtitles.trim().is_empty(), self.sponsorblock.as_str()) {
            (false, _) => "Adding subtitles",
            (true, "remove") => "Removing sponsor segments",
            _ => "Adding title and cover",
        }
    }
}

/// Runs yt-dlp for one download, reporting into `progress` and `note`.
/// Cancelling stops yt-dlp; its partial files stay, so running the same job
/// again continues where it left off.
pub async fn run(
    client: &Client,
    job: Job,
    progress: Arc<Progress>,
    note: Note,
    cancel: CancellationToken,
    limiter: Arc<SpeedLimiter>,
) -> Result<Outcome> {
    // Streams arrive in pieces that ffmpeg turns into one MP4.
    let stream = is_stream_url(&job.url);
    let merges = job.format.contains('+') || stream;
    let Some(tools) = ensure_tools(client, &note, merges, &cancel).await? else {
        return Ok(Outcome::Paused);
    };
    if merges && tools.ffmpeg.is_none() {
        bail!(
            "Joining video and audio needs ffmpeg. Install it (brew install ffmpeg, or sudo apt install ffmpeg) and try again."
        );
    }
    if cancel.is_cancelled() {
        return Ok(Outcome::Paused);
    }
    if let Some(dir) = job.dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    set_note(&note, "Starting");

    // Fetch plain media files ourselves, many connections each, the way IDM
    // does. yt-dlp is the fallback.
    let mut lookup = None;
    if !stream {
        match direct(
            client,
            &tools,
            &job,
            &progress,
            &note,
            &cancel,
            &limiter,
            &mut lookup,
        )
        .await
        {
            Ok(Some(done)) => {
                let outcome = finish(&tools, &job, done, &progress, &note, &cancel).await;
                if matches!(outcome, Outcome::Completed) {
                    remove_owned_work_dir(&job.dest);
                }
                return Ok(outcome);
            }
            Ok(None) => {}
            Err(e) => {
                crate::log::line(&format!(
                    "direct download of {} failed, using yt-dlp: {e:#}",
                    job.url
                ));
                progress.downloaded.store(0, Ordering::Relaxed);
                set_note(&note, "Starting");
            }
        }
    }

    // First without a JavaScript runtime: yt-dlp gets going several seconds
    // sooner, and it nearly always works. If it fails, try once more with one.
    let (mut exit, mut stderr) = attempt(
        &tools,
        &job,
        &progress,
        &note,
        &cancel,
        limiter.as_ref(),
        lookup.as_ref(),
        stream,
        merges,
        false,
        true,
    )
    .await?;
    if exit == Some(false) && !cancel.is_cancelled() {
        let error = raw_last_error(&stderr).unwrap_or_default();
        if needs_runtime(&job.url, &job.headers, error) {
            let installed = ensure_runtime(client, &note, &cancel).await;
            if runtime_attempt_paused(cancel.is_cancelled(), &installed) {
                progress.connections.store(0, Ordering::Relaxed);
                *note.lock().unwrap() = None;
                return Ok(Outcome::Paused);
            }
            if let Err(e) = installed {
                crate::log::line(&format!("{e:#}"));
            }
        }
    }
    if exit == Some(false) && js_runtime().is_some() && !cancel.is_cancelled() {
        crate::log::line(&format!(
            "yt-dlp failed without {}, retrying with it: {}",
            js_runtime().unwrap_or_default(),
            last_error(&stderr).unwrap_or_default()
        ));
        set_note(&note, "Starting");
        progress.downloaded.store(0, Ordering::Relaxed);
        (exit, stderr) = attempt(
            &tools,
            &job,
            &progress,
            &note,
            &cancel,
            limiter.as_ref(),
            None,
            stream,
            merges,
            true,
            false,
        )
        .await?;
    }
    // YouTube frequently returns HTTP 403 mid-download when yt-dlp or its cache
    // is stale. Automatically update yt-dlp, clear its cache, and retry once.
    if exit == Some(false) && !stream && !cancel.is_cancelled() && is_403_error(&stderr) {
        crate::log::line("yt-dlp hit HTTP 403; updating yt-dlp, clearing cache, and retrying once");
        refresh_ytdlp_and_cache(client, &tools.ytdlp, &note, &cancel).await;
        if cancel.is_cancelled() {
            exit = None;
        } else {
            set_note(&note, "Retrying");
            progress.downloaded.store(0, Ordering::Relaxed);
            (exit, stderr) = attempt(
                &tools,
                &job,
                &progress,
                &note,
                &cancel,
                limiter.as_ref(),
                None,
                stream,
                merges,
                js_runtime().is_some(),
                false,
            )
            .await?;
        }
    }
    progress.connections.store(0, Ordering::Relaxed);
    *note.lock().unwrap() = None;

    exit = exit_after_cancel(exit, cancel.is_cancelled());
    let outcome = match exit {
        None => Ok(Outcome::Paused),
        Some(true) if job.dest.exists() => {
            let size = std::fs::metadata(&job.dest).map(|m| m.len()).unwrap_or(0);
            progress.total.store(size, Ordering::Relaxed);
            progress.downloaded.store(size, Ordering::Relaxed);
            Ok(finish(&tools, &job, Outcome::Completed, &progress, &note, &cancel).await)
        }
        Some(true) => Err(anyhow!("yt-dlp finished but the file wasn't created")),
        Some(false) => Err(anyhow!(
            last_error(&stderr).unwrap_or_else(|| "yt-dlp stopped with an error".into())
        )),
    };
    if matches!(&outcome, Ok(Outcome::Completed)) {
        remove_owned_work_dir(&job.dest);
    }
    outcome
}

/// Adds the extras (subtitles, cover, SponsorBlock) to a finished video with
/// one more yt-dlp run over it: it sees the file is already there and only
/// post-processes it. The video is done either way, so a failure here is
/// logged and the download still counts as complete.
async fn finish(
    tools: &Tools,
    job: &Job,
    outcome: Outcome,
    progress: &Arc<Progress>,
    note: &Note,
    cancel: &CancellationToken,
) -> Outcome {
    let audio_only = job.format.starts_with("ba");
    let extra = job.extras.args(audio_only);
    if !matches!(outcome, Outcome::Completed)
        || extra.is_empty()
        || is_stream_url(&job.url)
        || cancel.is_cancelled()
    {
        return outcome;
    }
    set_note(note, job.extras.describe());
    let mut cmd = command(&tools.ytdlp);
    cmd.args([
        "-f",
        &job.format,
        "--no-playlist",
        "--no-colors",
        "--no-mtime",
        "--no-warnings",
    ])
    .args(&extra);
    if !audio_only {
        cmd.args(["--merge-output-format", "mp4"]);
    }
    if let Some(dir) = &tools.ffmpeg {
        cmd.arg("--ffmpeg-location").arg(dir);
    }
    add_headers(&mut cmd, &headers_for(&job.url, &job.headers, false));
    let dest = job.dest.clone();
    // Work on a copy and its sidecars in a folder of their own. The completed
    // video stays at its destination throughout processing, including on a
    // failure or cancellation. A hard link is not safe here: a tool opening
    // the staged file for writing could also modify the original inode.
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let Some(parent) = dest.parent() else {
        return outcome;
    };
    let tmp = parent.join(format!(".swiftdl-extras-{}-{nanos}", std::process::id()));
    // Only remove a directory this task actually created. Another process may
    // already own a colliding name and its recovery files.
    if let Err(e) = std::fs::create_dir(&tmp) {
        crate::log::line(&format!(
            "extras for {}: couldn't isolate the video: {e}",
            dest.display()
        ));
        *note.lock().unwrap() = None;
        return outcome;
    }
    let staged = tmp.join("work").join(dest.file_name().unwrap_or_default());
    let backup = tmp.join("backup").join("original");
    // A filesystem watch is advisory rather than an atomic lock: no rename,
    // link or exclusive-open flag can stop another program replacing dest.
    // Copy from the same open handle that commit writes through.
    let prepared = std::fs::create_dir(tmp.join("work"))
        .and_then(|_| std::fs::create_dir(tmp.join("backup")))
        .and_then(|_| prepare_original(&dest, &staged, &backup));
    if let Err(e) = prepared {
        crate::log::line(&format!(
            "extras for {}: couldn't isolate the video: {e}",
            dest.display()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        *note.lock().unwrap() = None;
        return outcome;
    }
    cmd.arg("-o")
        .arg(staged.to_string_lossy().replace('%', "%%"));
    let parts = tmp.join("x.%(ext)s").to_string_lossy().into_owned();
    cmd.arg("-o")
        .arg(format!("subtitle:{parts}"))
        .arg("-o")
        .arg(format!("thumbnail:{parts}"));
    match wait_for_lookup(&job.url, cancel).await {
        Some(saved) => {
            cmd.arg("--load-info-json").arg(saved);
        }
        None => {
            cmd.arg(&job.url);
        }
    }
    let ran: Result<(Option<bool>, String)> = async {
        cmd.stdout(Stdio::null()).stderr(Stdio::piped());
        let mut child = ChildTree::spawn(&mut cmd).context("couldn't start yt-dlp")?;
        let mut stderr = child
            .child
            .stderr
            .take()
            .context("couldn't read yt-dlp's errors")?;
        let reader_done = Arc::new(AtomicBool::new(false));
        let done_flag = reader_done.clone();
        let reader = std::thread::spawn(move || {
            let mut bytes = vec![];
            let _ = stderr.read_to_end(&mut bytes);
            done_flag.store(true, Ordering::SeqCst);
            String::from_utf8_lossy(&bytes).into_owned()
        });
        let child = Arc::new(Mutex::new(child));
        let waiter = tauri::async_runtime::spawn_blocking({
            let child = child.clone();
            let cancel = cancel.clone();
            move || wait(&child, &cancel, &[reader_done])
        });
        let exit = waiter.await??;
        let errors = reader.join().unwrap_or_default();
        Ok((exit, errors))
    }
    .await;
    let succeeded = matches!(ran, Ok((Some(true), _)));
    if let Ok((Some(false), ref errors)) = ran {
        crate::log::line(&format!(
            "extras for {} failed: {}",
            dest.display(),
            last_error(errors).unwrap_or_default()
        ));
    } else if let Err(ref e) = ran {
        crate::log::line(&format!(
            "extras for {}: couldn't run yt-dlp: {e:#}",
            dest.display()
        ));
    }
    // Commit only a successful post-process, through the original handle.
    let restored = if succeeded && !cancel.is_cancelled() {
        commit_extras(&staged, &backup, prepared.unwrap())
    } else {
        Ok(false)
    };
    if let Err(ref e) = restored {
        crate::log::line(&format!(
            "extras for {}: kept the processed file in {}: {e}",
            dest.display(),
            tmp.display()
        ));
    } else if !(succeeded && restored.as_ref().is_ok_and(|replaced| !*replaced)) {
        // Preserve the isolated original when a user replacement wins.
        let _ = std::fs::remove_dir_all(&tmp);
    }
    if restored.as_ref().is_ok_and(|replaced| *replaced) {
        if let Ok(m) = std::fs::metadata(&dest) {
            progress.total.store(m.len(), Ordering::Relaxed);
            progress.downloaded.store(m.len(), Ordering::Relaxed);
        }
    }
    *note.lock().unwrap() = None;
    if cancel.is_cancelled() || !dest.exists() {
        Outcome::Paused
    } else if succeeded && restored.as_ref().is_ok_and(|replaced| !*replaced) {
        // The user replaced the completed file while the tool was working.
        // Keep their bytes and let them retry extras instead of overwriting.
        Outcome::Paused
    } else if restored.is_err() {
        // A successful tool exit is not a successful file commit. Leave the
        // completed original untouched and let the user retry the extras.
        Outcome::Paused
    } else {
        // A yt-dlp failure before any rewrite leaves the completed original.
        outcome
    }
}

/// Keep the original open throughout preparation and commit. The handle is
/// the identity check: replacing the destination path cannot redirect our
/// write into the user's new file. This works on stable Rust on every OS.
struct PreparedFile {
    file: std::fs::File,
    meta: std::fs::Metadata,
    dest: PathBuf,
}

fn prepare_original(dest: &Path, staged: &Path, backup: &Path) -> std::io::Result<PreparedFile> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dest)?;
    let meta = file.metadata()?;
    for path in [staged, backup] {
        file.seek(SeekFrom::Start(0))?;
        let mut copy = std::fs::File::create(path)?;
        std::io::copy(&mut file, &mut copy)?;
    }
    Ok(PreparedFile {
        file,
        meta,
        dest: dest.to_path_buf(),
    })
}

/// Write through the already-open original handle, never rename over a path.
/// A replacement installed before or during this commit therefore survives.
fn commit_extras(
    staged: &Path,
    backup: &Path,
    mut original: PreparedFile,
) -> std::io::Result<bool> {
    use std::io::{Seek, SeekFrom, Write};
    let current = original.file.metadata()?;
    if current.len() != original.meta.len()
        || current.modified().ok() != original.meta.modified().ok()
    {
        return Ok(false);
    }
    // Open the result before touching the completed original. A missing or
    // unreadable staged file must never truncate the only good copy.
    let mut processed = std::fs::File::open(staged)?;
    original.file.set_len(0)?;
    original.file.seek(SeekFrom::Start(0))?;
    if let Err(error) = std::io::copy(&mut processed, &mut original.file)
        .and_then(|_| original.file.flush())
        .and_then(|_| original.file.sync_all())
    {
        // Once rewriting starts, completion requires a verified restoration.
        // Keep the isolated backup on failure instead of reporting a truncated
        // or partially flushed file as a completed download.
        let restore = (|| -> std::io::Result<()> {
            let mut saved = std::fs::File::open(backup)?;
            original.file.set_len(0)?;
            original.file.seek(SeekFrom::Start(0))?;
            std::io::copy(&mut saved, &mut original.file)?;
            original.file.flush()?;
            original.file.sync_all()
        })();
        if restore.is_err() {
            return Ok(false);
        }
        return Err(error);
    }
    if !destination_is_original(&original)? {
        // We updated the original file, not a replacement at the path. Keep
        // both the user's new file and our recovery backup; do not complete.
        return Ok(false);
    }
    Ok(true)
}

#[cfg(unix)]
fn destination_is_original(original: &PreparedFile) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let current = std::fs::metadata(&original.dest)?;
    Ok(current.dev() == original.meta.dev() && current.ino() == original.meta.ino())
}

#[cfg(windows)]
fn destination_is_original(original: &PreparedFile) -> std::io::Result<bool> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };

    #[derive(PartialEq)]
    enum Id {
        Wide(u64, [u8; 16]),
        Legacy(u32, u64),
    }
    fn id(file: &std::fs::File) -> std::io::Result<Id> {
        let handle = file.as_raw_handle();
        let mut wide = FILE_ID_INFO::default();
        // These are repr(C) output buffers of exactly the documented size;
        // both handles stay open until the comparison is finished.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle as _,
                FileIdInfo,
                (&mut wide as *mut FILE_ID_INFO).cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if ok != 0 {
            return Ok(Id::Wide(wide.VolumeSerialNumber, wide.FileId.Identifier));
        }
        let error = std::io::Error::last_os_error();
        if !matches!(
            error.raw_os_error().map(|e| e as u32),
            Some(ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED)
        ) {
            return Err(error);
        }
        legacy_id(handle)
    }
    fn legacy_id(handle: RawHandle) -> std::io::Result<Id> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // FAT32/exFAT have no 128-bit ID; their documented 64-bit fallback
        // is still useful for detecting a replacement during this operation.
        let ok = unsafe { GetFileInformationByHandle(handle as _, &mut info) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
        Ok(Id::Legacy(info.dwVolumeSerialNumber, index))
    }
    let path = std::fs::File::open(&original.dest)?;
    Ok(id(&path)? == id(&original.file)?)
}

/// The formats a quality choice means, picked from a saved lookup the same
/// way yt-dlp would: `(video, audio)`, either may be absent.
fn choose<'a>(info: &'a Value, format: &str) -> Option<(Option<&'a Value>, Option<&'a Value>)> {
    let formats = info["formats"].as_array()?;
    let plain = |f: &&Value| f["protocol"].as_str() == Some("https") && f["url"].is_string();
    let codec = |f: &Value, k: &str| f[k].as_str().is_some_and(|c| c != "none");
    let tbr = |f: &&&Value| f["tbr"].as_f64().unwrap_or(0.0);
    let audio = formats
        .iter()
        .filter(plain)
        .filter(|f| codec(f, "acodec") && !codec(f, "vcodec"));
    let best_m4a = audio
        .clone()
        .filter(|f| f["ext"].as_str() == Some("m4a"))
        .max_by(|a, b| tbr(&a).total_cmp(&tbr(&b)));
    let best_audio = best_m4a.or_else(|| audio.max_by(|a, b| tbr(&a).total_cmp(&tbr(&b))));
    if format.starts_with("ba") {
        return Some((None, Some(best_audio?)));
    }
    let h: u64 = format
        .split("height=")
        .nth(1)?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    let at: Vec<&Value> = formats
        .iter()
        .filter(plain)
        .filter(|f| codec(f, "vcodec") && !codec(f, "acodec") && f["height"].as_u64() == Some(h))
        .collect();
    // Same preference as the format string: H.264 first, it plays everywhere.
    let avc = at
        .iter()
        .copied()
        .filter(|f| f["vcodec"].as_str().is_some_and(|c| c.starts_with("avc1")))
        .max_by(|a, b| tbr(&a).total_cmp(&tbr(&b)));
    let video = avc.or_else(|| {
        at.iter()
            .copied()
            .max_by(|a, b| tbr(&a).total_cmp(&tbr(&b)))
    })?;
    Some((Some(video), Some(best_audio?)))
}

/// The direct HTTP files in a yt-dlp answer: one file, or a separate video
/// and sound track.
fn plain_files(info: &Value) -> Option<(Option<&Value>, Option<&Value>)> {
    fn plain(f: &Value) -> Option<&Value> {
        let url = f["url"].as_str()?;
        let protocol = f["protocol"].as_str()?;
        ((protocol == "http" || protocol == "https")
            && (url.starts_with("http://") || url.starts_with("https://")))
        .then_some(f)
    }
    let has_video = |f: &Value| f["vcodec"].as_str().is_some_and(|c| c != "none");
    let has_audio = |f: &Value| f["acodec"].as_str().is_some_and(|c| c != "none");
    let mut files: Vec<&Value> = vec![];
    if let Some(list) = info["requested_formats"]
        .as_array()
        .filter(|list| !list.is_empty())
    {
        for f in list {
            files.push(plain(f)?);
        }
    } else {
        files.push(plain(info)?);
    }
    match files.as_slice() {
        [f] if !has_video(f) && has_audio(f) => Some((None, Some(*f))),
        [f] => Some((Some(*f), None)),
        [a, b] if has_video(a) && !has_video(b) && has_audio(b) => {
            Some((Some(*a), Some(*b)))
        }
        [a, b] if has_video(b) && !has_video(a) && has_audio(a) => {
            Some((Some(*b), Some(*a)))
        }
        _ => None,
    }
}

const COOKIE_ATTRIBUTES: &[&str] = &[
    "domain",
    "path",
    "secure",
    "expires",
    "max-age",
    "httponly",
    "version",
    "samesite",
    "comment",
    "partitioned",
    "priority",
];

fn split_cookie_parts(cookies: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (i, ch) in cookies.char_indices() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
        } else if ch == '"' {
            quoted = true;
        } else if ch == ';' {
            parts.push(&cookies[start..i]);
            start = i + 1;
        }
    }
    parts.push(&cookies[start..]);
    parts
}

struct CookieGroup {
    pair: String,
    domain: Option<String>,
    path: Option<String>,
    secure: bool,
    invalid: bool,
}

/// yt-dlp's cookie string is a quoted-aware Set-Cookie style sequence. Each
/// `name=value` owns the attributes that follow it until the next cookie.
fn parse_scoped_cookies(
    cookies: &str,
    track_url: &str,
    same_origin: bool,
) -> Option<Vec<swiftdl_engine::ScopedCookie>> {
    if !same_origin {
        return None;
    }
    let target = url::Url::parse(track_url).ok()?;
    let mut groups: Vec<CookieGroup> = Vec::new();
    for raw in split_cookie_parts(cookies) {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        let (name, value) = match part.split_once('=') {
            Some((name, value)) => (name.trim(), Some(value.trim())),
            None => (part, None),
        };
        let lower = name.to_ascii_lowercase();
        if COOKIE_ATTRIBUTES.contains(&lower.as_str()) {
            let Some(group) = groups.last_mut() else {
                continue;
            };
            match lower.as_str() {
                "domain" => match value
                    .map(|value| value.trim_matches('"'))
                    .filter(|value| !value.is_empty())
                {
                    Some(raw) => {
                        let domain = raw.strip_prefix('.').unwrap_or(raw);
                        let valid = !domain.is_empty()
                            && !domain.starts_with('.')
                            && !domain.ends_with('.')
                            && !domain.contains("..")
                            && domain.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.'
                            });
                        if valid {
                            group.domain = Some(domain.to_ascii_lowercase());
                        } else {
                            group.invalid = true;
                        }
                    }
                    None => group.invalid = true,
                },
                "path" => match value
                    .map(|value| value.trim_matches('"'))
                    .filter(|value| !value.is_empty() && value.starts_with('/'))
                {
                    Some(path) => group.path = Some(path.to_string()),
                    None => group.invalid = true,
                },
                "secure" => group.secure = true,
                _ => {}
            }
            continue;
        }
        if value.is_some() {
            groups.push(CookieGroup {
                pair: part.to_string(),
                domain: None,
                path: None,
                secure: false,
                invalid: false,
            });
        }
    }
    let (host, host_is_ip) = match target.host() {
        Some(url::Host::Domain(domain)) => (domain.to_ascii_lowercase(), false),
        Some(url::Host::Ipv4(ip)) => (ip.to_string(), true),
        Some(url::Host::Ipv6(ip)) => (ip.to_string(), true),
        None => return None,
    };
    let mut kept = Vec::new();
    for group in groups {
        if group.invalid {
            continue;
        }
        match &group.domain {
            Some(domain) => {
                let d = domain.as_str();
                let d_is_ip = d.parse::<std::net::IpAddr>().is_ok();
                let matches = if host_is_ip || d_is_ip {
                    host == d
                } else {
                    host == d || host.ends_with(&format!(".{d}"))
                };
                if !matches {
                    continue;
                }
            }
            None => {}
        }
        kept.push(swiftdl_engine::ScopedCookie {
            pair: group.pair,
            path: group.path,
            secure: group.secure,
        });
    }
    Some(kept)
}

fn cookie_header_for_url(cookies: &str, track_url: &str, same_origin: bool) -> Option<String> {
    let scoped = parse_scoped_cookies(cookies, track_url, same_origin)?;
    let target = url::Url::parse(track_url).ok()?;
    let scheme = target.scheme();
    let target_path = target.path();
    let mut kept = Vec::new();
    for cookie in scoped {
        if cookie.secure && scheme != "https" {
            continue;
        }
        if let Some(path) = &cookie.path {
            let prefix = path.as_str();
            let under = target_path == prefix
                || (target_path.starts_with(prefix)
                    && (prefix.ends_with('/')
                        || target_path.as_bytes().get(prefix.len()) == Some(&b'/')));
            if !under {
                continue;
            }
        }
        kept.push(cookie.pair);
    }
    (!kept.is_empty()).then(|| kept.join("; "))
}

/// How many concurrent fragments yt-dlp should fetch, and the per-fragment
/// speed limit when the app's global limit is on.
fn pieces_for(rate: u64, segmented: bool) -> (u64, Option<u64>) {
    if !segmented {
        return (1, (rate > 0).then_some(rate));
    }
    if rate == 0 {
        return (YTDLP_PIECES, None);
    }
    let pieces = YTDLP_PIECES.min(rate.max(1));
    (pieces, Some((rate / pieces).max(1)))
}

fn is_plain_http_protocol(proto: &str) -> bool {
    !proto.is_empty() && proto.split('+').all(|part| matches!(part, "http" | "https"))
}

fn format_is_segmented(node: &Value) -> bool {
    let nested: Vec<&Value> = ["requested_formats", "requested_downloads"]
        .into_iter()
        .filter_map(|key| {
            node[key]
                .as_array()
                .filter(|list| !list.is_empty())
                .map(|list| list.iter().collect::<Vec<_>>())
        })
        .flatten()
        .collect();
    if !nested.is_empty() {
        return nested.into_iter().any(format_is_segmented);
    }
    if node["fragments"]
        .as_array()
        .is_some_and(|fragments| !fragments.is_empty())
    {
        return true;
    }
    node["protocol"]
        .as_str()
        .is_some_and(|protocol| !is_plain_http_protocol(protocol))
}

fn is_segmented_download(info: Option<&Value>, stream: bool) -> bool {
    if stream {
        return true;
    }
    let Some(info) = info else {
        return false;
    };
    for key in ["requested_downloads", "requested_formats"] {
        if let Some(list) = info[key].as_array().filter(|list| !list.is_empty()) {
            return list.iter().any(format_is_segmented);
        }
    }
    format_is_segmented(info)
}

fn chosen_formats_are_segmented(info: &Value, format: &str) -> Option<bool> {
    let (video, audio) = choose(info, format)?;
    let mut selected = Vec::new();
    if let Some(video) = video {
        selected.push(video.clone());
    }
    if let Some(audio) = audio {
        selected.push(audio.clone());
    }
    if selected.is_empty() {
        return Some(false);
    }
    let chosen = serde_json::json!({ "requested_formats": selected });
    Some(is_segmented_download(Some(&chosen), false))
}

fn attempt_segmentation(
    picked: Option<&Value>,
    prelookup: bool,
    saved: Option<&Value>,
    format: &str,
    stream: bool,
) -> bool {
    if let Some(info) = picked {
        is_segmented_download(Some(info), stream)
    } else if prelookup {
        saved
            .and_then(|info| chosen_formats_are_segmented(info, format))
            .unwrap_or_else(|| is_segmented_download(None, stream))
    } else {
        is_segmented_download(saved, stream)
    }
}

/// YouTube holds each connection to roughly 0.5 MB/s; 16 at once doubled the
/// speed of 8 in testing, and 32 was no faster than 16. Longer pieces on
/// other sites use 8 connections, and a separate sound track needs only 2.
const YOUTUBE_LONG_PARTS: usize = 16;
const SITE_CONNECTIONS: usize = 8;
const SOUND_CONNECTIONS: usize = 2;
const YTDLP_PIECES: u64 = 8;
const MIN_CHUNK_REQUEST: u64 = 64 * 1024;

fn direct_work_dir(dest: &Path) -> PathBuf {
    let parent = dest.parent().unwrap_or_else(|| Path::new(""));
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    parent.join(format!(".{name}.swiftdl.dir"))
}

fn safe_track_ext(raw: Option<&str>) -> Option<String> {
    let raw = raw.unwrap_or("");
    if raw.is_empty() {
        return Some("bin".to_string());
    }
    (raw.len() <= 16 && raw.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| raw.to_string())
}

const WORK_OWNER_FILE: &str = ".swiftdl-direct-owner";
const WORK_OWNER_MAGIC: &str = "swiftdl-direct-v1";

#[derive(serde::Serialize, serde::Deserialize)]
struct WorkOwner {
    magic: String,
    dest: String,
}

fn is_owned_work_dir(dir: &Path, dest: &Path) -> bool {
    if !std::fs::symlink_metadata(dir)
        .is_ok_and(|meta| meta.file_type().is_dir())
    {
        return false;
    }
    let Ok(bytes) = read_file_nofollow(&dir.join(WORK_OWNER_FILE)) else {
        return false;
    };
    let Ok(owner) = serde_json::from_slice::<WorkOwner>(&bytes) else {
        return false;
    };
    owner.magic == WORK_OWNER_MAGIC && owner.dest == dest.to_string_lossy()
}

fn ensure_owned_work_dir(dest: &Path) -> Result<Option<PathBuf>> {
    let dir = direct_work_dir(dest);
    match std::fs::symlink_metadata(&dir) {
        Ok(_) => Ok(is_owned_work_dir(&dir, dest).then_some(dir)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    let owner = WorkOwner {
                        magic: WORK_OWNER_MAGIC.to_string(),
                        dest: dest.to_string_lossy().into_owned(),
                    };
                    if let Err(e) = write_file_nofollow(
                        &dir.join(WORK_OWNER_FILE),
                        &serde_json::to_vec(&owner)?,
                        true,
                        true,
                    ) {
                        let _ = std::fs::remove_dir(&dir);
                        return Err(e.into());
                    }
                    Ok(Some(dir))
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    Ok(is_owned_work_dir(&dir, dest).then_some(dir))
                }
                Err(e) => Err(e.into()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

fn remove_owned_work_dir(dest: &Path) {
    let dir = direct_work_dir(dest);
    if is_owned_work_dir(&dir, dest) {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn track_state_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".swiftdl");
    PathBuf::from(name)
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct TrackMeta {
    job_url: String,
    format_id: String,
    ext: String,
    track_url: String,
    #[serde(default)]
    final_url: Option<String>,
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(serde::Deserialize)]
struct SavedTrack {
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    final_url: Option<String>,
}

fn write_track_meta(path: &Path, meta: &TrackMeta) -> Result<()> {
    let bytes = serde_json::to_vec(meta)?;
    write_file_nofollow(path, &bytes, false, true)?;
    Ok(())
}

fn is_strong_etag(etag: &str) -> bool {
    let bytes = etag.trim().as_bytes();
    bytes.len() >= 3
        && bytes[0] == b'"'
        && bytes[bytes.len() - 1] == b'"'
        && bytes[1..bytes.len() - 1]
            .iter()
            .all(|&byte| byte == 0x21 || (0x23..=0x7E).contains(&byte) || byte >= 0x80)
}

fn strong_etag_value(etag: Option<&str>) -> Option<String> {
    etag.filter(|etag| is_strong_etag(etag))
        .map(|etag| etag.trim().to_string())
}

fn url_identity_matches(old: &str, new: &str) -> bool {
    old == new || token_refresh_allowed(old, new)
}

fn token_refresh_allowed(old_url: &str, new_url: &str) -> bool {
    let (Ok(old), Ok(new)) = (url::Url::parse(old_url), url::Url::parse(new_url)) else {
        return false;
    };
    if !matches!(old.scheme(), "http" | "https")
        || old.scheme() != new.scheme()
        || old.host_str() != new.host_str()
        || old.port_or_known_default() != new.port_or_known_default()
        || old.path() != new.path()
        || old.query() == new.query()
    {
        return false;
    }
    let old_params: Vec<_> = old.query_pairs().collect();
    let new_params: Vec<_> = new.query_pairs().collect();
    if old_params.len() != new_params.len() {
        return false;
    }
    let mut changed = 0;
    for ((old_key, old_value), (new_key, new_value)) in old_params.iter().zip(&new_params) {
        if old_key != new_key {
            return false;
        }
        if old_value == new_value {
            continue;
        }
        let token_key = matches!(
            old_key.to_ascii_lowercase().as_str(),
            "token"
                | "sig"
                | "signature"
                | "x-amz-signature"
                | "x-amz-credential"
                | "x-amz-date"
                | "x-amz-expires"
                | "x-amz-security-token"
                | "x-goog-signature"
                | "x-goog-credential"
                | "x-goog-date"
                | "expires"
                | "expire"
                | "exp"
        );
        if !token_key || old_value.is_empty() || new_value.is_empty() {
            return false;
        }
        changed += 1;
    }
    changed == 1
}

fn same_track_resource(
    path: &Path,
    meta: &TrackMeta,
    remote: &swiftdl_engine::RemoteFile,
    new_url: &str,
) -> bool {
    let Some(saved) = read_file_nofollow(&track_state_path(path))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SavedTrack>(&bytes).ok())
    else {
        return false;
    };
    let Some(remote_size) = remote.size.filter(|&size| size > 0) else {
        return false;
    };
    if saved.size != remote_size || saved.size == 0 {
        return false;
    }
    let saved_etag = saved.etag.as_deref().map(str::trim);
    let remote_etag = remote.etag.as_deref().map(str::trim);
    let same_strong_etag = saved_etag.zip(remote_etag).is_some_and(|(a, b)| {
        is_strong_etag(a) && is_strong_etag(b) && a == b
    });
    if !same_strong_etag {
        return false;
    }
    if !url_identity_matches(&meta.track_url, new_url) {
        return false;
    }
    saved
        .final_url
        .as_deref()
        .or(meta.final_url.as_deref())
        .is_some_and(|final_url| url_identity_matches(final_url, &remote.url))
}

fn completed_track_matches(
    meta: &TrackMeta,
    remote: &swiftdl_engine::RemoteFile,
    actual_len: u64,
    new_url: &str,
) -> bool {
    if meta.size != Some(actual_len) || remote.size != Some(actual_len) {
        return false;
    }
    if actual_len == 0 || !url_identity_matches(&meta.track_url, new_url) {
        return false;
    }
    if !meta
        .final_url
        .as_deref()
        .is_some_and(|final_url| url_identity_matches(final_url, &remote.url))
    {
        return false;
    }
    let meta_etag = meta
        .etag
        .as_deref()
        .map(str::trim);
    let remote_etag = remote
        .etag
        .as_deref()
        .map(str::trim);
    meta_etag.zip(remote_etag).is_some_and(|(meta, remote)| {
        is_strong_etag(meta) && is_strong_etag(remote) && meta == remote
    })
}

fn origin_of(url: &str) -> Option<(String, String, Option<u16>)> {
    let u = url::Url::parse(url).ok()?;
    Some((
        u.scheme().to_ascii_lowercase(),
        u.host_str()?.to_ascii_lowercase(),
        u.port_or_known_default(),
    ))
}

fn direct_track_headers(
    job_url: &str,
    _job_headers: &[(String, String)],
    track_url: &str,
    format: &Value,
) -> (
    swiftdl_engine::header::HeaderMap,
    Option<Vec<swiftdl_engine::ScopedCookie>>,
) {
    let same_origin =
        origin_of(job_url).is_some() && origin_of(job_url) == origin_of(track_url);
    let structured_cookies = format["cookies"].as_str();
    let mut headers = swiftdl_engine::header::HeaderMap::new();
    for (k, v) in format["http_headers"].as_object().into_iter().flatten() {
        let (Ok(name), Some(Ok(value))) = (
            k.parse::<swiftdl_engine::header::HeaderName>(),
            v.as_str()
                .map(|v| v.parse::<swiftdl_engine::header::HeaderValue>()),
        ) else {
            continue;
        };
        let lower = k.to_ascii_lowercase();
        if !same_origin {
            if matches!(
                lower.as_str(),
                "authorization" | "proxy-authorization" | "cookie" | "referer"
            ) {
                continue;
            }
        }
        if lower == "cookie" && structured_cookies.is_some() {
            continue;
        }
        headers.insert(name, value);
    }
    let scoped_cookies = if !same_origin {
        None
    } else {
        structured_cookies.map(|cookies| {
            parse_scoped_cookies(cookies, track_url, true).unwrap_or_default()
        })
    };
    (headers, scoped_cookies)
}

pub(crate) fn publish_file(source: &Path, dest: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(source)?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to publish a non-regular file: {}", source.display()),
        ));
    }
    let len = meta.len();
    if len == 0 {
        let _ = remove_regular_nofollow(source);
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the downloaded file is empty",
        ));
    }
    if let Some(parent) = dest.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(source, dest)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
        }
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        let wide = |path: &Path| {
            path.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
        let source = wide(source);
        let dest = wide(dest);
        let ok = unsafe {
            MoveFileExW(
                source.as_ptr(),
                dest.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

async fn merge_and_publish(
    ff: &Path,
    files: &[PathBuf],
    work_dir: &Path,
    dest: &Path,
    cancel: &CancellationToken,
) -> Result<Outcome> {
    let merged = work_dir.join("merged.mp4");
    if let Ok(meta) = std::fs::symlink_metadata(&merged) {
        if !meta.file_type().is_file() {
            bail!("refusing to replace a non-regular merge file: {}", merged.display());
        }
        let _ = std::fs::remove_file(&merged);
    }
    for file in files {
        let meta = std::fs::symlink_metadata(file)?;
        if !meta.file_type().is_file() {
            bail!("refusing to use a non-regular track file: {}", file.display());
        }
    }
    if cancel.is_cancelled() {
        return Ok(Outcome::Paused);
    }
    let mut cmd = command(ff);
    cmd.args(["-loglevel", "error", "-i"])
        .arg(&files[0])
        .arg("-i")
        .arg(&files[1])
        .args([
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
        ])
        .arg(&merged);
    let out = match run_child_cancellable(cmd, cancel).await {
        Ok(Some(out)) => out,
        Ok(None) => {
            let _ = remove_regular_nofollow(&merged);
            return Ok(Outcome::Paused);
        }
        Err(e) => {
            let _ = remove_regular_nofollow(&merged);
            return Err(e);
        }
    };
    if !out.0.success() {
        let _ = remove_regular_nofollow(&merged);
        bail!(
            "couldn't join video and audio: {}",
            out.1.lines().last().unwrap_or("")
        );
    }
    let merged_meta = std::fs::symlink_metadata(&merged)?;
    if !merged_meta.file_type().is_file() {
        bail!("refusing to publish a non-regular merge file: {}", merged.display());
    }
    if cancel.is_cancelled() {
        let _ = remove_regular_nofollow(&merged);
        return Ok(Outcome::Paused);
    }
    if let Err(e) = publish_file(&merged, dest) {
        let _ = remove_regular_nofollow(&merged);
        return Err(e.into());
    }
    Ok(Outcome::Completed)
}

/// Downloads a media file straight from yt-dlp's saved answer with SwiftDL's
/// engine. `None` when there is nothing that fits, so yt-dlp should do it
/// instead.
#[allow(clippy::too_many_arguments)]
async fn direct(
    client: &Client,
    tools: &Tools,
    job: &Job,
    progress: &Arc<Progress>,
    note: &Note,
    cancel: &CancellationToken,
    limiter: &Arc<SpeedLimiter>,
    lookup: &mut Option<SavedLookup>,
) -> Result<Option<Outcome>> {
    if cancel.is_cancelled() {
        return Ok(Some(Outcome::Paused));
    }
    let youtube = youtube_id(&job.url).is_some();
    let mut chosen: Option<(Option<Value>, Option<Value>)> = None;
    let mut saved_for_pick = None;
    if youtube {
        // Not looked up yet (a pasted link, say): do it now, then download directly.
        if wait_for_lookup(&job.url, cancel).await.is_none() {
            if cancel.is_cancelled() {
                return Ok(Some(Outcome::Paused));
            }
            set_note(note, "Getting video details");
            prepare(client, &job.url, job.headers.clone(), cancel).await;
            if cancel.is_cancelled() {
                *note.lock().unwrap() = None;
                return Ok(Some(Outcome::Paused));
            }
        }
        saved_for_pick = wait_for_lookup(&job.url, cancel).await;
        if cancel.is_cancelled() {
            return Ok(Some(Outcome::Paused));
        }
        if let Some(saved) = &saved_for_pick {
            let info: Value = serde_json::from_slice(&std::fs::read(saved)?)?;
            chosen = choose(&info, &job.format)
                .map(|(video, audio)| (video.cloned(), audio.cloned()));
        }
    }
    if chosen.is_none() {
        let Some(picked) = ytdlp_pick_with_js(
            tools.ytdlp.clone(),
            job,
            saved_for_pick,
            Some(cancel),
            js_runtime().is_some(),
        )
        .await?
        else {
            return Ok(Some(Outcome::Paused));
        };
        let json = serde_json::to_vec(&picked)?;
        *lookup = Some(write_private_lookup(&job.cache_dir, &json)?);
        chosen = plain_files(&picked).map(|(video, audio)| (video.cloned(), audio.cloned()));
    }
    if cancel.is_cancelled() {
        return Ok(Some(Outcome::Paused));
    }
    let Some((video, audio)) = chosen else {
        return Ok(None);
    };
    let video_ext = match &video {
        Some(f) => match safe_track_ext(f["ext"].as_str()) {
            Some(ext) => Some(ext),
            None => return Ok(None),
        },
        None => None,
    };
    let audio_ext = match &audio {
        Some(f) => match safe_track_ext(f["ext"].as_str()) {
            Some(ext) => Some(ext),
            None => return Ok(None),
        },
        None => None,
    };
    let Some(work_dir) = ensure_owned_work_dir(&job.dest)? else {
        return Ok(None);
    };
    let mut parts: Vec<(Value, PathBuf, &'static str)> = Vec::new();
    if let Some(f) = video {
        parts.push((
            f,
            work_dir.join(format!("video.{}", video_ext.unwrap_or_else(|| "bin".into()))),
            "video",
        ));
    }
    if let Some(f) = audio {
        parts.push((
            f,
            work_dir.join(format!("audio.{}", audio_ext.unwrap_or_else(|| "bin".into()))),
            "audio",
        ));
    }
    if parts.is_empty() {
        return Ok(None);
    }
    *note.lock().unwrap() = None;
    let estimates: Vec<u64> = parts
        .iter()
        .map(|(f, _, _)| size_of(f).unwrap_or(0))
        .collect();
    let total: u64 = estimates.iter().sum();
    progress.total.store(total, Ordering::Relaxed);

    let each: Vec<Arc<Progress>> = parts
        .iter()
        .map(|_| Arc::new(Progress::default()))
        .collect();
    let ticker = {
        let (each, estimates, progress) = (each.clone(), estimates.clone(), progress.clone());
        tokio::spawn(async move {
            loop {
                let got: u64 = each
                    .iter()
                    .map(|p| p.downloaded.load(Ordering::Relaxed))
                    .sum();
                let conns: usize = each
                    .iter()
                    .map(|p| p.connections.load(Ordering::Relaxed))
                    .sum();
                let total: u64 = each
                    .iter()
                    .zip(&estimates)
                    .map(|(p, estimate)| {
                        let known = p.total.load(Ordering::Relaxed);
                        if known > 0 { known } else { *estimate }
                    })
                    .sum();
                progress.downloaded.store(got, Ordering::Relaxed);
                progress.connections.store(conns, Ordering::Relaxed);
                if total > 0 {
                    progress.total.store(total, Ordering::Relaxed);
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
    };
    let started = std::time::Instant::now();
    let sub_cancel = cancel.child_token();
    let runs = parts.iter().zip(&each).map(|((f, path, tag), p)| {
        let f = f.clone();
        let path = path.clone();
        let tag = *tag;
        let p = p.clone();
        let work_dir = work_dir.clone();
        let limiter = Arc::clone(limiter);
        let track_cancel = sub_cancel.clone();
        let cancel_track = sub_cancel.clone();
        async move {
            let outcome = async move {
                let url = f["url"].as_str().unwrap_or_default().to_string();
                if url.is_empty() {
                    bail!("the site didn't give a download address");
                }
                let (headers, scoped_cookies) =
                    direct_track_headers(&job.url, &job.headers, &url, &f);
                let format_id = f["format_id"].as_str().unwrap_or_default().to_string();
                let ext = safe_track_ext(f["ext"].as_str()).unwrap_or_else(|| "bin".into());
                let exact_expected = exact_size_of(&f);
                let meta_path = work_dir.join(format!("{tag}.meta.json"));
                if std::fs::symlink_metadata(&path)
                    .is_ok_and(|meta| !meta.file_type().is_file())
                {
                    bail!("refusing to use a non-regular track file: {}", path.display());
                }
                let meta = read_file_nofollow(&meta_path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<TrackMeta>(&bytes).ok());
                let meta_matches = meta.as_ref().is_some_and(|meta| {
                    meta.job_url == job.url && meta.format_id == format_id && meta.ext == ext
                });
                let part = swiftdl_engine::part_path(&path);
                let state = track_state_path(&path);
                let actual_len = std::fs::symlink_metadata(&path)
                    .ok()
                    .filter(|meta| meta.file_type().is_file())
                    .map(|meta| meta.len());
                let has_partial = part.exists() || state.exists();
                let has_complete = meta_matches
                    && path.exists()
                    && !part.exists()
                    && actual_len.is_some_and(|len| len > 0);
                let partial_candidate = meta_matches && has_partial && !has_complete;
                let mut reused = false;
                let restart;
                let mut allow_partial = false;
                if has_complete {
                    let probe_headers = headers.clone();
                    let remote = tokio::select! {
                        _ = track_cancel.cancelled() => return Ok(Outcome::Paused),
                        remote = swiftdl_engine::probe_with_cookies(
                            client,
                            &url,
                            &probe_headers,
                            scoped_cookies.as_deref(),
                        ) => remote.ok(),
                    };
                    let meta_ref = meta.as_ref().expect("matched track metadata");
                    let len = actual_len.unwrap_or(0);
                    let exact_ok = exact_expected.is_none_or(|size| size == len);
                    if exact_ok
                        && remote.as_ref().is_some_and(|remote| {
                            completed_track_matches(meta_ref, remote, len, &url)
                        })
                    {
                        if let Some(remote) = remote.as_ref() {
                            let updated = TrackMeta {
                                job_url: job.url.clone(),
                                format_id: format_id.clone(),
                                ext: ext.clone(),
                                track_url: url.clone(),
                                final_url: Some(remote.url.clone()),
                                etag: strong_etag_value(remote.etag.as_deref()),
                                size: Some(len),
                            };
                            let _ = write_track_meta(&meta_path, &updated);
                        }
                        reused = true;
                        restart = false;
                    } else {
                        let _ = remove_regular_nofollow(&path);
                        restart = true;
                    }
                } else if partial_candidate {
                    restart = false;
                    allow_partial = true;
                } else {
                    let _ = remove_regular_nofollow(&path);
                    restart = true;
                }
                if reused {
                    let len = actual_len.unwrap_or(0);
                    p.total.store(len, Ordering::Relaxed);
                    p.downloaded.store(len, Ordering::Relaxed);
                    return Ok(Outcome::Completed);
                }
                if restart {
                    write_track_meta(
                        &meta_path,
                        &TrackMeta {
                            job_url: job.url.clone(),
                            format_id: format_id.clone(),
                            ext: ext.clone(),
                            track_url: url.clone(),
                            final_url: None,
                            etag: None,
                            size: None,
                        },
                    )?;
                }
                let max_request = f["downloader_options"]["http_chunk_size"]
                    .as_u64()
                    .filter(|&n| n >= MIN_CHUNK_REQUEST);
                let connections = match tag {
                    "audio" => SOUND_CONNECTIONS,
                    _ if youtube && max_request.is_none() => YOUTUBE_LONG_PARTS,
                    _ => SITE_CONNECTIONS,
                };
                let req = swiftdl_engine::Request {
                    url: url.clone(),
                    dest: path.clone(),
                    connections,
                    headers: headers.clone(),
                    restart,
                    mirrors: vec![],
                    max_request,
                };
                let old_meta = meta.clone();
                let allow_meta_path = meta_path.clone();
                let allow_url = url.clone();
                let allow_job_url = job.url.clone();
                let allow_format_id = format_id.clone();
                let allow_ext = ext.clone();
                let allow_path = path.clone();
                let (outcome, remote) = swiftdl_engine::run_with_remote_check(
                    client,
                    &req,
                    p,
                    track_cancel.clone(),
                    limiter,
                    scoped_cookies.clone(),
                    move |remote| {
                        if !allow_partial {
                            return false;
                        }
                        let Some(old) = old_meta.as_ref() else {
                            return false;
                        };
                        let mut verified =
                            same_track_resource(&allow_path, old, remote, &allow_url);
                        if verified && old.track_url != allow_url {
                            verified = swiftdl_engine::saved_match_for_url(
                                &allow_path, remote, &old.track_url, &allow_url,
                            ) == Some(true)
                                && swiftdl_engine::rebase_saved(&allow_path, &allow_url);
                        }
                        if verified {
                            let updated = TrackMeta {
                                job_url: allow_job_url,
                                format_id: allow_format_id,
                                ext: allow_ext,
                                track_url: allow_url,
                                final_url: Some(remote.url.clone()),
                                etag: strong_etag_value(remote.etag.as_deref()),
                                size: remote.size,
                            };
                            let _ = write_track_meta(&allow_meta_path, &updated);
                            true
                        } else {
                            let _ = remove_regular_nofollow(&allow_path);
                            let fresh = TrackMeta {
                                job_url: allow_job_url,
                                format_id: allow_format_id,
                                ext: allow_ext,
                                track_url: allow_url,
                                final_url: None,
                                etag: None,
                                size: None,
                            };
                            let _ = write_track_meta(&allow_meta_path, &fresh);
                            false
                        }
                    },
                )
                .await?;
                if matches!(outcome, Outcome::Completed) {
                    let size = std::fs::symlink_metadata(&path)
                        .ok()
                        .filter(|meta| meta.file_type().is_file())
                        .map(|meta| meta.len());
                    write_track_meta(
                        &meta_path,
                        &TrackMeta {
                            job_url: job.url.clone(),
                            format_id,
                            ext,
                            track_url: url,
                            final_url: remote.as_ref().map(|remote| remote.url.clone()),
                            etag: remote
                                .as_ref()
                                .and_then(|remote| strong_etag_value(remote.etag.as_deref())),
                            size,
                        },
                    )?;
                }
                Ok(outcome)
            }
            .await;
            if outcome.is_err() {
                cancel_track.cancel();
            }
            outcome
        }
    });
    let results = futures_util::future::join_all(runs).await;
    ticker.abort();
    let _ = ticker.await;
    progress.connections.store(0, Ordering::Relaxed);
    let got: u64 = each
        .iter()
        .map(|p| p.downloaded.load(Ordering::Relaxed))
        .sum();
    let total: u64 = each
        .iter()
        .zip(&estimates)
        .map(|(p, estimate)| {
            let known = p.total.load(Ordering::Relaxed);
            if known > 0 { known } else { *estimate }
        })
        .sum();
    progress.downloaded.store(got, Ordering::Relaxed);
    if total > 0 {
        progress.total.store(total, Ordering::Relaxed);
    }
    if cancel.is_cancelled() {
        return Ok(Some(Outcome::Paused));
    }
    let mut paused = false;
    for result in results {
        match result {
            Ok(Outcome::Completed) => {}
            Ok(Outcome::Paused) => paused = true,
            Err(e) => return Err(e),
        }
    }
    if paused {
        return Ok(Some(Outcome::Paused));
    }
    if cancel.is_cancelled() {
        *note.lock().unwrap() = None;
        return Ok(Some(Outcome::Paused));
    }

    let fetched = started.elapsed();
    set_note(note, "Joining video and audio");
    let files: Vec<PathBuf> = parts.iter().map(|(_, p, _)| p.clone()).collect();
    if files.len() == 1 {
        publish_file(&files[0], &job.dest)?;
    } else {
        let ff = ffmpeg_path().context("Joining video and audio needs ffmpeg.")?;
        if matches!(
            merge_and_publish(&ff, &files, &work_dir, &job.dest, cancel).await?,
            Outcome::Paused
        ) {
            *note.lock().unwrap() = None;
            return Ok(Some(Outcome::Paused));
        }
        for f in &files {
            let _ = std::fs::remove_file(f);
        }
    }
    *note.lock().unwrap() = None;
    let size = std::fs::metadata(&job.dest).map(|m| m.len()).unwrap_or(0);
    crate::log::line(&format!(
        "direct download: {} MB fetched in {:.1}s, joined in {:.1}s",
        size / 1_000_000,
        fetched.as_secs_f64(),
        (started.elapsed() - fetched).as_secs_f64()
    ));
    progress.total.store(size, Ordering::Relaxed);
    progress.downloaded.store(size, Ordering::Relaxed);
    Ok(Some(Outcome::Completed))
}

/// One yt-dlp run. Returns how it ended (None when cancelled) and its errors.
#[allow(clippy::too_many_arguments)]
async fn attempt(
    tools: &Tools,
    job: &Job,
    progress: &Arc<Progress>,
    note: &Note,
    cancel: &CancellationToken,
    limiter: &SpeedLimiter,
    lookup: Option<&SavedLookup>,
    stream: bool,
    merges: bool,
    with_js: bool,
    reuse_lookup: bool,
) -> Result<(Option<bool>, String)> {
    // A saved lookup skips yt-dlp's slowest step on the first try. Retries
    // look the video up afresh in case the saved address caused the failure.
    let prelookup = !stream && lookup.is_none();
    let mut saved = if with_js || !reuse_lookup {
        None
    } else if let Some(lookup) = lookup {
        Some(lookup.0.clone())
    } else {
        wait_for_lookup(&job.url, cancel).await
    };
    if cancel.is_cancelled() {
        return Ok((None, String::new()));
    }
    let mut _temp_lookup: Option<SavedLookup> = None;
    let mut picked_info: Option<Value> = None;
    if prelookup {
        match ytdlp_pick_with_js(
            tools.ytdlp.clone(),
            job,
            saved.clone(),
            Some(cancel),
            with_js,
        )
        .await
        {
            Ok(Some(info)) => {
                match serde_json::to_vec(&info) {
                    Ok(json) => match write_private_lookup(&job.cache_dir, &json) {
                        Ok(lookup) => {
                            saved = Some(lookup.0.clone());
                            _temp_lookup = Some(lookup);
                        }
                        Err(e) => {
                            crate::log::line(&format!(
                                "couldn't save the chosen format for {}: {e:#}",
                                job.url
                            ));
                        }
                    },
                    Err(e) => {
                        crate::log::line(&format!(
                            "couldn't save the chosen format for {}: {e:#}",
                            job.url
                        ));
                    }
                }
                picked_info = Some(info);
            }
            Ok(None) => return Ok((None, String::new())),
            Err(e) => {
                if cancel.is_cancelled() {
                    return Ok((None, String::new()));
                }
                crate::log::line(&format!(
                    "couldn't look up the chosen format for {}, using cached data if any: {e:#}",
                    job.url
                ));
            }
        }
    }
    let saved_info = saved
        .as_ref()
        .and_then(|path| read_file_nofollow(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let segmented = attempt_segmentation(
        picked_info.as_ref(),
        prelookup,
        saved_info.as_ref(),
        &job.format,
        stream,
    );
    let mut cmd = if with_js {
        ytdlp_command(&tools.ytdlp)
    } else {
        command(&tools.ytdlp)
    };
    let (pieces, each_limit) = pieces_for(limiter.rate(), segmented);
    cmd.args(["-f", &job.format, "--no-playlist", "--newline", "--no-colors", "--no-mtime", "-N"])
        .arg(pieces.to_string())
        .args(["--progress-template", "download:SDL|%(progress.status)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s"]);
    if let Some(limit) = each_limit {
        cmd.arg("--limit-rate").arg(limit.to_string());
    }
    if merges {
        cmd.args(["--merge-output-format", "mp4"]);
    }
    if stream {
        // yt-dlp's own HLS downloader fetches -N pieces at once; ffmpeg's
        // would take them one by one.
        cmd.arg("--hls-prefer-native");
    }
    if let Some(dir) = &tools.ffmpeg {
        cmd.arg("--ffmpeg-location").arg(dir);
    }
    add_headers(&mut cmd, &headers_for(&job.url, &job.headers, with_js));
    // yt-dlp treats % in the output name as a template field.
    cmd.arg("-o")
        .arg(job.dest.to_string_lossy().replace('%', "%%"));
    match saved {
        Some(saved) => {
            cmd.arg("--load-info-json").arg(saved);
        }
        None => {
            cmd.arg(&job.url);
        }
    }
    // Plain anonymous pipes; see ytdlp_json.
    let (stdout, out_w) = os_pipe::pipe()?;
    let (mut stderr, err_w) = os_pipe::pipe()?;
    cmd.stdout(out_w).stderr(err_w);
    let child = ChildTree::spawn(&mut cmd).context("couldn't start yt-dlp")?;
    drop(cmd);

    let errors = Arc::new(Mutex::new(String::new()));
    let err_done = Arc::new(AtomicBool::new(false));
    let err_reader = {
        let errors = errors.clone();
        let err_done = err_done.clone();
        std::thread::spawn(move || {
            // Read bytes, not lines of UTF-8: stopping at the first byte that isn't
            // valid UTF-8 (yt-dlp writes the PC's own code page) would close the pipe
            // on yt-dlp, and its next write fails with "[Errno 22]".
            let mut bytes = vec![];
            let _ = stderr.read_to_end(&mut bytes);
            err_done.store(true, Ordering::SeqCst);
            *errors.lock().unwrap() = String::from_utf8_lossy(&bytes).into_owned();
        })
    };
    let progress_done = Arc::new(AtomicBool::new(false));
    let reader = {
        let (progress, note) = (progress.clone(), note.clone());
        let progress_done = progress_done.clone();
        std::thread::spawn(move || {
            read_progress(stdout, &progress, &note);
            progress_done.store(true, Ordering::SeqCst);
        })
    };

    let child = Arc::new(Mutex::new(child));
    let waiter = {
        let (child, cancel) = (child.clone(), cancel.clone());
        let readers = vec![err_done, progress_done];
        tauri::async_runtime::spawn_blocking(move || wait(&child, &cancel, &readers))
    };
    let exit = waiter.await??;
    let _ = reader.join();
    let _ = err_reader.join();
    let stderr = errors.lock().unwrap().clone();
    Ok((exit, stderr))
}

/// Waits for yt-dlp. `None` when cancelled, else whether it succeeded.
fn wait(
    child: &Mutex<ChildTree>,
    cancel: &CancellationToken,
    readers: &[Arc<AtomicBool>],
) -> Result<Option<bool>> {
    let mut child = child.lock().unwrap();
    match supervise_child(&mut child, readers, Some(cancel), None)? {
        ChildFinish::Exited(status) => Ok(Some(status.success())),
        ChildFinish::Cancelled | ChildFinish::TimedOut => Ok(None),
    }
}

/// Turns yt-dlp's output into progress. A video download is two files
/// (video, then audio), each reported from zero, so finished files are
/// added to a running base.
fn read_progress(stdout: impl std::io::Read, progress: &Progress, note: &Note) {
    let num = |s: &str| {
        s.trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|n| n as u64)
    };
    let (mut base, mut cur) = (0u64, 0u64);
    let hint = progress.total.load(Ordering::Relaxed);
    // Lines as raw bytes, converted leniently: an odd byte must never end the
    // reading, or the pipe closes under yt-dlp (see attempt).
    let mut reader = BufReader::new(stdout);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        if !matches!(reader.read_until(b'\n', &mut raw), Ok(n) if n > 0) {
            break;
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim_end();
        if let Some(rest) = line.strip_prefix("SDL|") {
            let f: Vec<&str> = rest.split('|').collect();
            if f.len() < 4 {
                continue;
            }
            let done = num(f[1]).unwrap_or(0);
            let total = num(f[2]).or_else(|| num(f[3])).unwrap_or(0);
            let cur_total;
            if f[0] == "finished" {
                base += total.max(done).max(cur);
                (cur, cur_total) = (0, 0);
            } else {
                (cur, cur_total) = (done, total);
                *note.lock().unwrap() = None;
                progress.connections.store(1, Ordering::Relaxed);
            }
            progress.downloaded.store(base + cur, Ordering::Relaxed);
            progress
                .total
                .store(hint.max(base + cur_total), Ordering::Relaxed);
        } else if line.starts_with("[Merger]") || line.starts_with("[VideoRemuxer]") {
            set_note(note, "Merging video and audio");
            progress.connections.store(0, Ordering::Relaxed);
        } else if line.starts_with("[Fixup") || line.starts_with("[ExtractAudio]") {
            set_note(note, "Finishing");
        }
    }
}

/// Whether `candidate_name` is a partial file that `cleanup` removes for a
/// download saved as `base_name` in the same directory.
pub fn is_temp_file_for(candidate_name: &str, base_name: &str) -> bool {
    let partial = candidate_name.ends_with(".part")
        || candidate_name.ends_with(".ytdl")
        || candidate_name.contains(".part-Frag");
    if !partial {
        return false;
    }
    let stem = Path::new(base_name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    candidate_name.starts_with(base_name) || candidate_name.starts_with(&format!("{stem}.f"))
}

/// Removes yt-dlp's partial files for a download that was cancelled.
pub fn cleanup(dest: &Path) {
    remove_owned_work_dir(dest);
    let (Some(dir), Some(name)) = (
        dest.parent(),
        dest.file_name().map(|n| n.to_string_lossy().into_owned()),
    ) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if is_temp_file_for(&n, &name) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn youtube_cookies_only_with_a_runtime() {
        let h = vec![
            ("Cookie".to_string(), "SID=1".to_string()),
            ("Referer".to_string(), "x".to_string()),
        ];
        let yt = "https://www.youtube.com/watch?v=M5OCLifZK1w";
        assert_eq!(super::headers_for(yt, &h, false).len(), 1);
        assert_eq!(super::headers_for(yt, &h, true).len(), 2);
        assert_eq!(
            super::headers_for("https://vimeo.com/1", &h, false).len(),
            2
        );
    }

    #[test]
    fn sign_in_errors_are_put_plainly() {
        let vimeo = "ERROR: [vimeo] 1: The web client only works when logged-in. Use --cookies, --cookies-from-browser, --username and --password";
        assert!(
            super::last_error(vimeo)
                .unwrap()
                .starts_with("This site needs you to be signed in")
        );
        assert_eq!(
            super::last_error("ERROR: [x] 1: Video unavailable").unwrap(),
            "[x] 1: Video unavailable"
        );
    }

    #[test]
    fn expired_stream_links_are_explained() {
        let e = "ERROR: [generic] 82134615: Unable to download webpage: HTTP Error 404: Not Found (caused by <HTTPError 404: Not Found>)";
        assert!(
            super::last_error(e)
                .unwrap()
                .starts_with("The site no longer gives out this stream link")
        );
    }

    #[test]
    fn runtime_needed_only_for_signed_in_youtube_errors_without_runtime() {
        let url = "https://www.youtube.com/watch?v=M5OCLifZK1w";
        let cookie = vec![("cookie".to_string(), "SID=1".to_string())];
        for error in [
            "Sign in to confirm your age",
            "This video is age-restricted",
            "You must be signed in to view this video",
            "This content may be inappropriate",
            "Private video",
            "Join this channel to get access to members-only content",
            "No JavaScript runtime was found",
        ] {
            assert!(
                needs_runtime_with(url, &cookie, error, false),
                "expected {error} to need a runtime"
            );
            assert!(!needs_runtime_with(url, &cookie, error, true));
        }
        assert!(!needs_runtime_with(
            url,
            &cookie,
            "Video unavailable",
            false
        ));
        assert!(!needs_runtime_with(
            url,
            &cookie,
            FORMAT_UNAVAILABLE_JS_MSG,
            false
        ));
        assert!(!needs_runtime_with(
            url,
            &cookie,
            "ERROR: [youtube] M5OCLifZK1w: Requested format is not available",
            false
        ));
        assert!(!needs_runtime_with(
            url,
            &cookie,
            "Requested format is not available: JavaScript runtime unavailable",
            false
        ));
        assert!(needs_runtime_with(
            url,
            &cookie,
            "ERROR: [youtube] Sign in to confirm you're not a bot",
            false
        ));
        // Concurrent prepare paths pass `has_runtime = false` on purpose.
        assert!(needs_runtime_with(
            url,
            &cookie,
            "Please sign in to continue",
            false
        ));
        assert!(!needs_runtime_with(
            "https://vimeo.com/123456",
            &cookie,
            "Sign in required",
            false
        ));
        for headers in [
            vec![],
            vec![("Cookie".to_string(), "".to_string())],
            vec![("Cookie".to_string(), "   ".to_string())],
            vec![("X-Other".to_string(), "SID=1".to_string())],
        ] {
            assert!(!needs_runtime_with(
                url,
                &headers,
                "Please sign in to continue",
                false
            ));
        }
    }

    #[test]
    fn deno_asset_names_a_zip_archive() {
        let asset = deno_asset();
        assert!(asset.starts_with("deno-"));
        assert!(asset.ends_with(".zip"));
    }

    fn deno_archive_fixture(tag: &str, entries: &[(&str, &[u8])]) -> (PathBuf, PathBuf) {
        let entries: Vec<_> = entries.iter().map(|(n, b)| (*n, *b, None)).collect();
        deno_archive_with_modes(tag, &entries)
    }

    fn deno_archive_with_modes(
        tag: &str,
        entries: &[(&str, &[u8], Option<u32>)],
    ) -> (PathBuf, PathBuf) {
        use std::io::Write as _;
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("swiftdl-deno-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let zip = root.join("deno.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&zip).unwrap());
        let base = zip::write::SimpleFileOptions::default();
        for (name, body, mode) in entries {
            let options = match mode {
                Some(mode) => base
                    .system(zip::System::Unix)
                    .external_attributes(mode << 16),
                None => base,
            };
            writer.start_file(*name, options).unwrap();
            writer.write_all(body).unwrap();
        }
        writer.finish().unwrap();
        (root, zip)
    }

    #[test]
    fn install_deno_archive_rejects_symlinks_empty_and_dirty_fresh() {
        // Symlink entry plus unrelated files: nothing except a regular binary may land.
        let (root, zip) = deno_archive_with_modes(
            "symlink",
            &[
                ("other.txt", b"unrelated", None),
                ("target", b"#!/bin/sh\n", None),
                (DENO_EXE, b"target", Some(0o120777)),
            ],
        );
        let dir = root.join("deno");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keep"), b"old install").unwrap();
        assert!(install_deno_archive_with(&zip, &dir, &|_| true).is_err());
        assert_eq!(std::fs::read(dir.join("keep")).unwrap(), b"old install");
        assert!(!dir.join(DENO_EXE).exists());
        assert!(!dir.join("other.txt").exists());
        assert!(!dir.with_extension("new").exists());
        let _ = std::fs::remove_dir_all(root);

        // Zero-byte binary is rejected and does not replace the old directory.
        let (root, zip) = deno_archive_fixture("zero", &[(DENO_EXE, b"")]);
        let dir = root.join("deno");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keep"), b"old install").unwrap();
        assert!(install_deno_archive_with(&zip, &dir, &|_| true).is_err());
        assert_eq!(std::fs::read(dir.join("keep")).unwrap(), b"old install");
        assert!(!dir.with_extension("new").exists());
        let _ = std::fs::remove_dir_all(root);

        // A failed execution probe never replaces an existing install.
        let (root, zip) = deno_archive_fixture("badprobe", &[(DENO_EXE, b"#!/bin/sh\n")]);
        let dir = root.join("deno");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keep"), b"old install").unwrap();
        assert!(install_deno_archive_with(&zip, &dir, &|_| false).is_err());
        assert_eq!(std::fs::read(dir.join("keep")).unwrap(), b"old install");
        assert!(!zip.exists());
        assert!(!dir.with_extension("new").exists());
        let _ = std::fs::remove_dir_all(root);

        // A `deno.new` that cannot be removed (here a regular file) is never reused.
        let (root, zip) = deno_archive_fixture("blocked", &[(DENO_EXE, b"#!/bin/sh\n")]);
        let dir = root.join("deno");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keep"), b"old install").unwrap();
        let fresh = dir.with_extension("new");
        std::fs::write(&fresh, b"blocking leftover").unwrap();
        assert!(install_deno_archive_with(&zip, &dir, &|_| true).is_err());
        assert!(!zip.exists());
        assert_eq!(std::fs::read(&fresh).unwrap(), b"blocking leftover");
        assert_eq!(std::fs::read(dir.join("keep")).unwrap(), b"old install");
        assert!(!dir.join(DENO_EXE).exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn usable_own_deno_rejects_empty_symlink_and_non_executable() {
        let (root, _zip) = deno_archive_fixture("usable", &[]);
        let bin = root.join("deno");
        std::fs::write(&bin, b"binary").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Non-empty, executable-bit set, but not a runnable binary.
        assert!(!verify_deno_binary(&bin));
        assert!(!usable_own_deno(&bin));

        let empty = root.join("empty");
        std::fs::write(&empty, b"").unwrap();
        assert!(!usable_own_deno(&empty));
        assert!(!usable_own_deno(&root.join("missing")));
        assert!(!usable_own_deno(&root));

        // Cache hits skip repeat probes, and file changes invalidate the key.
        let local_cache: DenoVerifyCache = Mutex::new(None);
        let mut probes = 0usize;
        assert!(usable_own_deno_with(&bin, &local_cache, |_| {
            probes += 1;
            true
        }));
        assert!(usable_own_deno_with(&bin, &local_cache, |_| {
            probes += 1;
            true
        }));
        assert_eq!(probes, 1);
        std::fs::write(&bin, b"binary-longer").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(usable_own_deno_with(&bin, &local_cache, |_| {
            probes += 1;
            true
        }));
        assert_eq!(probes, 2);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let link = root.join("deno-link");
            std::os::unix::fs::symlink(&bin, &link).unwrap();
            assert!(!usable_own_deno(&link));

            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(!usable_own_deno(&bin));

            let script = root.join("working-deno");
            std::fs::write(&script, b"#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(verify_deno_binary(&script));
            assert!(usable_own_deno(&script));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn probe_preserves_first_error_without_runtime_and_cancellation_pauses() {
        let media = |label: &str| MediaInfo {
            title: "t".into(),
            site: "youtube".into(),
            duration: None,
            qualities: vec![Quality {
                label: label.into(),
                format: "bv".into(),
                ext: "mp4".into(),
                size: None,
            }],
        };
        let first_error = || anyhow!("first YouTube sign-in error");

        let quick: Result<MediaInfo> = Err(first_error());
        assert!(!probe_retry_with_runtime(&quick, false));
        if !probe_retry_with_runtime(&quick, false) {
            // Same `return quick` branch as `probe`.
            match &quick {
                Err(e) => assert_eq!(e.to_string(), "first YouTube sign-in error"),
                Ok(_) => panic!("expected the first lookup error to be returned"),
            }
        }
        let quick_low: Result<MediaInfo> = Ok(media("360p"));
        assert!(!probe_retry_with_runtime(&quick_low, false));
        assert!(probe_retry_with_runtime(&quick_low, true));
        assert!(probe_retry_with_runtime(&quick, true));
        let quick_hd: Result<MediaInfo> = Ok(media("1080p"));
        assert!(!probe_retry_with_runtime(&quick_hd, true));

        for cancelled in [false, true] {
            assert_eq!(runtime_attempt_paused(cancelled, &Ok(Some(()))), cancelled);
            assert!(runtime_attempt_paused(cancelled, &Ok(None)));
            assert_eq!(
                runtime_attempt_paused(cancelled, &Err(anyhow!("network failed"))),
                cancelled
            );
        }
        assert_eq!(exit_after_cancel(Some(false), true), None);
        assert_eq!(exit_after_cancel(Some(false), false), Some(false));
        assert_eq!(exit_after_cancel(Some(true), true), None);
        assert_eq!(exit_after_cancel(None, false), None);
    }

    #[test]
    fn raw_error_ignores_javascript_warnings_and_terminal_cancel_pauses() {
        let url = "https://www.youtube.com/watch?v=M5OCLifZK1w";
        let cookie = vec![("Cookie".to_string(), "SID=1".to_string())];
        let unavailable = concat!(
            "WARNING: [youtube] No supported JavaScript runtime could be found.\n",
            "ERROR: [youtube] x: Video unavailable\n"
        );
        let picked = raw_last_error(unavailable).unwrap();
        assert_eq!(picked, "[youtube] x: Video unavailable");
        assert!(!needs_runtime_with(url, &cookie, picked, false));

        let age_gate = concat!(
            "WARNING: [youtube] No supported JavaScript runtime could be found.\n",
            "ERROR: [youtube] x: Sign in to confirm your age\n",
            "WARNING: trailing JavaScript runtime note\n"
        );
        let picked = raw_last_error(age_gate).unwrap();
        assert_eq!(picked, "[youtube] x: Sign in to confirm your age");
        assert!(needs_runtime_with(url, &cookie, picked, false));
        assert_eq!(raw_last_error("WARNING: JavaScript runtime\n"), None);
    }

    fn duplicate_deno_zip_fixture() -> (PathBuf, PathBuf) {
        fn u16le(out: &mut Vec<u8>, v: u16) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        fn u32le(out: &mut Vec<u8>, v: u32) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= b as u32;
                for _ in 0..8 {
                    let mask = 0u32.wrapping_sub(crc & 1);
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        }

        let body = b"deno payload";
        let name = DENO_EXE.as_bytes();
        let mut out = Vec::new();
        let mut offsets = Vec::new();
        for _ in 0..2 {
            offsets.push(out.len() as u32);
            u32le(&mut out, 0x0403_4b50);
            u16le(&mut out, 20);
            u16le(&mut out, 0);
            u16le(&mut out, 0);
            u16le(&mut out, 0);
            u16le(&mut out, 0x21);
            u32le(&mut out, crc32(body));
            u32le(&mut out, body.len() as u32);
            u32le(&mut out, body.len() as u32);
            u16le(&mut out, name.len() as u16);
            u16le(&mut out, 0);
            out.extend_from_slice(name);
            out.extend_from_slice(body);
        }
        let cd_offset = out.len() as u32;
        for offset in &offsets {
            u32le(&mut out, 0x0201_4b50);
            u16le(&mut out, 0x0314);
            u16le(&mut out, 20);
            u16le(&mut out, 0);
            u16le(&mut out, 0);
            u16le(&mut out, 0);
            u16le(&mut out, 0x21);
            u32le(&mut out, crc32(body));
            u32le(&mut out, body.len() as u32);
            u32le(&mut out, body.len() as u32);
            u16le(&mut out, name.len() as u16);
            u16le(&mut out, 0);
            u16le(&mut out, 0);
            u16le(&mut out, 0);
            u16le(&mut out, 0);
            u32le(&mut out, 0o100755 << 16);
            u32le(&mut out, *offset);
            out.extend_from_slice(name);
        }
        let cd_size = out.len() as u32 - cd_offset;
        u32le(&mut out, 0x0605_4b50);
        u16le(&mut out, 0);
        u16le(&mut out, 0);
        u16le(&mut out, 2);
        u16le(&mut out, 2);
        u32le(&mut out, cd_size);
        u32le(&mut out, cd_offset);
        u16le(&mut out, 0);

        let (root, zip) = deno_archive_fixture("dupzip", &[]);
        std::fs::write(&zip, out).unwrap();
        let archive = zip::ZipArchive::new(std::fs::File::open(&zip).unwrap()).unwrap();
        assert!(archive.has_duplicate_names());
        drop(archive);
        (root, zip)
    }

    #[test]
    fn install_deno_archive_rejects_central_directory_duplicate_names() {
        let (root, zip) = duplicate_deno_zip_fixture();
        let dir = root.join("deno");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keep"), b"old install").unwrap();
        assert!(install_deno_archive_with(&zip, &dir, &|_| true).is_err());
        assert_eq!(std::fs::read(dir.join("keep")).unwrap(), b"old install");
        assert!(!dir.join(DENO_EXE).exists());
        assert!(!zip.exists());
        assert!(!dir.with_extension("new").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn install_deno_archive_replaces_dir_with_executable() {
        let (root, zip) =
            deno_archive_fixture("ok", &[(DENO_EXE, b"#!/bin/sh\n"), ("LICENSE", b"license")]);
        let dir = root.join("deno");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stale"), b"old").unwrap();

        install_deno_archive_with(&zip, &dir, &|_| true).unwrap();

        let bin = dir.join(DENO_EXE);
        assert_eq!(std::fs::read(&bin).unwrap(), b"#!/bin/sh\n");
        assert!(std::fs::symlink_metadata(&bin).unwrap().is_file());
        assert!(!dir.join("stale").exists());
        assert!(!dir.with_extension("new").exists());
        assert!(!zip.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn install_deno_archive_failure_keeps_existing_install_and_cleans_fresh() {
        for (tag, entries) in [
            ("missing", vec![("README.txt", &b"no binary"[..])]),
            ("empty", vec![]),
        ] {
            let (root, zip) = deno_archive_fixture(tag, &entries);
            let dir = root.join("deno");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("keep"), b"existing deno").unwrap();
            let fresh = dir.with_extension("new");
            std::fs::create_dir_all(&fresh).unwrap();
            std::fs::write(fresh.join("leftover"), b"partial").unwrap();

            assert!(install_deno_archive(&zip, &dir).is_err());
            assert_eq!(std::fs::read(dir.join("keep")).unwrap(), b"existing deno");
            assert!(!fresh.exists());

            std::fs::write(&zip, b"not a zip archive").unwrap();
            assert!(install_deno_archive(&zip, &dir).is_err());
            assert_eq!(std::fs::read(dir.join("keep")).unwrap(), b"existing deno");
            assert!(!fresh.exists());

            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn unpack_zip_blocks_zip_slip_entries() {
        let (root, zip) = deno_archive_fixture(
            "slip",
            &[("../escape", b"outside"), ("../deno-escape", b"outside")],
        );
        let out = root.join("out");
        unpack_zip(&zip, &out).unwrap();
        assert!(!root.join("escape").exists());
        assert!(!root.join("deno-escape").exists());
        assert!(!out.join("escape").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn spots_403_errors() {
        assert!(is_403_error("ERROR: unable to download video data: HTTP Error 403: Forbidden"));
        assert!(is_403_error("http error 403"));
        assert!(is_403_error("403: Forbidden from youtube.com"));
        assert!(!is_403_error("ERROR: HTTP Error 404: Not Found"));
        assert!(!is_403_error("Video unavailable"));
    }

    #[cfg(unix)]
    fn extras_fixture(body: &str) -> (PathBuf, Tools, Job) {
        use std::os::unix::fs::PermissionsExt as _;
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-extras-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let ytdlp = dir.join("fake-ytdlp");
        std::fs::write(&ytdlp, body).unwrap();
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dest = dir.join("video.m4a");
        std::fs::write(&dest, b"completed video").unwrap();
        std::fs::write(dest.with_extension("jpg"), b"the user's picture").unwrap();
        let tools = Tools {
            ytdlp,
            ffmpeg: None,
        };
        let job = Job {
            url: "https://example.invalid/video".into(),
            format: "ba".into(),
            dest,
            cache_dir: dir.join("cache"),
            headers: vec![],
            extras: Extras {
                embed_info: true,
                ..Default::default()
            },
        };
        (dir, tools, job)
    }

    #[cfg(unix)]
    #[test]
    fn extras_never_replace_neighbouring_files() {
        let (dir, tools, job) =
            extras_fixture("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\nexit 1\n");
        let dest = job.dest.clone();
        let out = tauri::async_runtime::block_on(finish(
            &tools,
            &job,
            Outcome::Completed,
            &Default::default(),
            &Default::default(),
            &Default::default(),
        ));
        assert!(matches!(out, Outcome::Completed));
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"completed video",
            "a failed post-processing pass restores the completed download"
        );
        assert_eq!(
            std::fs::read(dest.with_extension("jpg")).unwrap(),
            b"the user's picture"
        );
        assert!(!dest.with_extension("jpg.swiftdl-keep").exists());
        let args = std::fs::read_to_string(tools.ytdlp.with_extension("args")).unwrap();
        assert!(
            !args.lines().any(|a| a == &dest.to_string_lossy()),
            "yt-dlp must work in its isolated folder: {args}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_staged_file_never_truncates_the_completed_download() {
        let (dir, tools, job) = extras_fixture(
            "#!/bin/sh\nout=\"\"\nwhile [ $# -gt 0 ]; do if [ \"$1\" = \"-o\" ] && [ -z \"$out\" ]; then out=\"$2\"; shift; fi; shift; done\nout=$(printf '%s' \"$out\" | sed 's/%%/%/g')\nrm -f \"$out\"\nexit 0\n",
        );
        let dest = job.dest.clone();
        let out = tauri::async_runtime::block_on(finish(
            &tools,
            &job,
            Outcome::Completed,
            &Default::default(),
            &Default::default(),
            &Default::default(),
        ));
        assert!(matches!(out, Outcome::Paused));
        assert_eq!(std::fs::read(&dest).unwrap(), b"completed video");
        assert!(std::fs::read_dir(&dir).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".swiftdl-extras-")
        }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_video_named_original_has_a_separate_recovery_backup() {
        let (dir, tools, mut job) = extras_fixture(
            "#!/bin/sh\nout=\"\"\nwhile [ $# -gt 0 ]; do if [ \"$1\" = \"-o\" ] && [ -z \"$out\" ]; then out=\"$2\"; shift; fi; shift; done\nout=$(printf '%s' \"$out\" | sed 's/%%/%/g')\nrm -f \"$out\"\nexit 0\n",
        );
        job.dest = dir.join("original");
        std::fs::rename(dir.join("video.m4a"), &job.dest).unwrap();
        let dest = job.dest.clone();
        let out = tauri::async_runtime::block_on(finish(
            &tools,
            &job,
            Outcome::Completed,
            &Default::default(),
            &Default::default(),
            &Default::default(),
        ));
        assert!(matches!(out, Outcome::Paused));
        assert_eq!(std::fs::read(&dest).unwrap(), b"completed video");
        let mut backups = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".swiftdl-extras-")
            })
            .map(|e| e.path().join("backup").join("original"));
        let backup = backups.next().expect("recovery backup");
        assert_eq!(std::fs::read(backup).unwrap(), b"completed video");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn successful_extras_replace_the_download_without_hard_links() {
        let (dir, tools, job) = extras_fixture(
            "#!/bin/sh\nout=\"\"\nwhile [ $# -gt 0 ]; do if [ \"$1\" = \"-o\" ] && [ -z \"$out\" ]; then out=\"$2\"; shift; fi; shift; done\nout=$(printf '%s' \"$out\" | sed 's/%%/%/g')\nprintf 'processed video' > \"$out\"\nprintf '%s\\n' \"$out\" > \"$0.args\"\nexit 0\n",
        );
        let dest = job.dest.clone();
        let out = tauri::async_runtime::block_on(finish(
            &tools,
            &job,
            Outcome::Completed,
            &Default::default(),
            &Default::default(),
            &Default::default(),
        ));
        assert!(matches!(out, Outcome::Completed));
        assert_eq!(std::fs::read(&dest).unwrap(), b"processed video");
        assert_eq!(
            std::fs::read(dest.with_extension("jpg")).unwrap(),
            b"the user's picture"
        );
        assert!(!std::fs::read_dir(&dir).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".swiftdl-extras-")
        }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn extras_never_replace_a_users_new_file_at_the_destination() {
        let (dir, tools, job) = extras_fixture(
            "#!/bin/sh\nsleep 1\nout=\"\"\nwhile [ $# -gt 0 ]; do if [ \"$1\" = \"-o\" ] && [ -z \"$out\" ]; then out=\"$2\"; shift; fi; shift; done\nout=$(printf '%s' \"$out\" | sed 's/%%/%/g')\nprintf 'processed video' > \"$out\"\nexit 0\n",
        );
        let dest = job.dest.clone();
        let replacement = dest.with_extension("new");
        std::fs::write(&replacement, b"another user's new file").unwrap();
        let target = dest.clone();
        let (out, _) = tauri::async_runtime::block_on(async {
            let progress = Arc::new(Progress::default());
            let cancel = CancellationToken::new();
            let note = Arc::new(Mutex::new(None));
            tokio::join!(
                finish(&tools, &job, Outcome::Completed, &progress, &note, &cancel),
                async {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    // A rename installs a genuinely new inode at the path.
                    std::fs::rename(replacement, target).unwrap();
                }
            )
        });
        assert!(matches!(out, Outcome::Paused));
        assert_eq!(std::fs::read(&dest).unwrap(), b"another user's new file");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_exits_extras_and_stays_paused() {
        let (dir, tools, job) = extras_fixture("#!/bin/sh\nexec sleep 30\n");
        let dest = job.dest.clone();
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        let progress = Arc::new(Progress::default());
        let note = Note::default();
        let (out, _) = tauri::async_runtime::block_on(async {
            tokio::join!(
                finish(&tools, &job, Outcome::Completed, &progress, &note, &cancel),
                async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    cancel2.cancel();
                }
            )
        });
        assert!(
            matches!(out, Outcome::Paused),
            "a cancelled post-processing pass cannot be reported as complete"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"completed video");
        assert_eq!(
            std::fs::read(dest.with_extension("jpg")).unwrap(),
            b"the user's picture"
        );
        assert!(!dest.with_extension("jpg.swiftdl-keep").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn extras_become_ytdlp_options() {
        use super::Extras;
        assert!(
            Extras::default().args(false).is_empty(),
            "nothing on, nothing to run"
        );
        let e = Extras {
            subtitles: "en, hi".into(),
            sponsorblock: "remove".into(),
            embed_info: true,
        };
        let a = e.args(false).join(" ");
        assert!(
            a.contains("--embed-thumbnail") && a.contains("--embed-chapters"),
            "{a}"
        );
        assert!(a.contains("--sub-langs en,en-orig,hi,hi-orig"), "{a}");
        assert!(a.contains("--sponsorblock-remove sponsor,"), "{a}");
        assert!(
            !e.args(true).join(" ").contains("--embed-subs"),
            "no subtitles in a sound file"
        );
        let mark = Extras {
            sponsorblock: "mark".into(),
            ..Default::default()
        };
        assert_eq!(mark.args(false), ["--sponsorblock-mark", "all"]);
    }

    #[test]
    fn hdr_is_its_own_choice() {
        let info = serde_json::json!({ "formats": [
            { "format_id": "313", "height": 2160, "vcodec": "vp9", "acodec": "none", "dynamic_range": "SDR", "tbr": 9000.0, "filesize": 400, "fps": 24.0 },
            { "format_id": "701", "height": 2160, "vcodec": "av01.0.12M.10", "acodec": "none", "dynamic_range": "HDR10", "tbr": 12000.0, "filesize": 600, "fps": 24.0 },
            { "format_id": "137", "height": 1080, "vcodec": "avc1.640028", "acodec": "none", "dynamic_range": "SDR", "tbr": 4000.0, "filesize": 100, "fps": 24.0 },
            { "format_id": "140", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2", "tbr": 128.0, "filesize": 10 },
        ]});
        let q = super::qualities(&info);
        let labels: Vec<&str> = q.iter().map(|q| q.label.as_str()).collect();
        assert_eq!(labels, ["2160p HDR", "2160p", "1080p", "Audio only"]);
        assert!(
            q[0].format.contains("dynamic_range~="),
            "the HDR choice asks for HDR streams"
        );
        assert!(
            q[1].format.contains("dynamic_range=?SDR"),
            "the plain 2160p must not fall back to HDR"
        );
        assert!(
            !q[2].format.contains("dynamic_range"),
            "a height with no HDR keeps the old selector"
        );
        assert_eq!((q[0].size, q[1].size), (Some(610), Some(410)));
    }

    #[test]
    fn playlists_are_spotted_and_read() {
        assert!(is_playlist_url(
            "https://www.youtube.com/playlist?list=PLabc123"
        ));
        assert!(is_playlist_url(
            "https://music.youtube.com/playlist?list=OLAK5uy"
        ));
        assert!(
            !is_playlist_url("https://www.youtube.com/watch?v=abc&list=PLabc123"),
            "one video from a playlist stays one video"
        );
        assert!(
            !is_playlist_url("https://www.youtube.com/playlist")
                && !is_playlist_url("https://vimeo.com/playlist?list=1")
        );
        let v = serde_json::json!({ "title": "Mix", "entries": [
            { "id": "aaa", "url": "https://www.youtube.com/watch?v=aaa", "title": "First", "duration": 235 },
            { "id": "bbb", "title": "No address given", "duration": null },
            { "id": "ccc", "title": "[Private video]" },
            { "id": "ddd", "title": "[Deleted video]" },
            { "url": "https://www.youtube.com/watch?v=eee", "title": "  Fifth  " },
        ]});
        let p = parse_playlist(&v).unwrap();
        assert_eq!(p.title, "Mix");
        assert_eq!(
            p.entries,
            vec![
                PlaylistEntry {
                    url: "https://www.youtube.com/watch?v=aaa".into(),
                    title: "First".into(),
                    duration: Some(235.0)
                },
                PlaylistEntry {
                    url: "https://www.youtube.com/watch?v=bbb".into(),
                    title: "No address given".into(),
                    duration: None
                },
                PlaylistEntry {
                    url: "https://www.youtube.com/watch?v=eee".into(),
                    title: "Fifth".into(),
                    duration: None
                },
            ]
        );
        assert!(parse_playlist(&serde_json::json!({ "entries": [] })).is_err());
        assert_eq!(playlist_format("audio").1, "m4a");
        assert!(
            playlist_format("high").0.contains("height<=1080")
                && !playlist_format("best").0.contains("height")
        );
        assert!(
            is_spotify("https://open.spotify.com/playlist/37i9")
                && !is_spotify("https://notspotify.com/x")
        );
    }

    #[test]
    fn finds_youtube_ids() {
        assert_eq!(
            super::youtube_id("https://www.youtube.com/watch?v=M5OCLifZK1w&list=RD").as_deref(),
            Some("M5OCLifZK1w")
        );
        assert_eq!(
            super::youtube_id("https://youtu.be/M5OCLifZK1w").as_deref(),
            Some("M5OCLifZK1w")
        );
        assert_eq!(
            super::youtube_id("https://www.youtube.com/shorts/abcDEF12345").as_deref(),
            Some("abcDEF12345")
        );
        assert_eq!(
            super::youtube_id("https://www.youtube.com/live/M5OCLifZK1w?feature=share").as_deref(),
            Some("M5OCLifZK1w")
        );
        assert_eq!(
            super::youtube_id("https://www.youtube.com/embed/abcDEF12345/").as_deref(),
            Some("abcDEF12345")
        );
        assert_eq!(
            super::youtube_id("https://www.youtube.com/embed/M5OCLifZK1w?v=WRONG123456").as_deref(),
            Some("M5OCLifZK1w")
        );
        assert_eq!(
            super::youtube_id("https://www.youtube.com/live/abcDEF12345?v=WRONG123456").as_deref(),
            Some("abcDEF12345")
        );
        assert_eq!(
            super::youtube_id("https://www.youtube.com/shorts/abcDEF12345?v=WRONG123456").as_deref(),
            Some("abcDEF12345")
        );
        for non_video in [
            "https://www.youtube.com/live",
            "https://www.youtube.com/live/",
            "https://www.youtube.com/embed",
            "https://www.youtube.com/embed/",
            "https://www.youtube.com/embed/short",
            "https://www.youtube.com/embed/M5OCLifZK1w/extra",
            "https://www.youtube.com/embed/videoseries?list=PL1234567890",
            "https://www.youtube.com/embed/Videoseries",
            "https://www.youtube.com/embed/live_stream?channel=UC1234567890",
            "https://www.youtube.com/embed/LIVE_STREAM",
            "https://www.youtube.com/live/videoseries",
            "https://www.youtube.com/channel/UC1234567890",
            "https://www.youtube.com/@somecreator/live",
            "https://vimeo.com/123",
        ] {
            assert_eq!(super::youtube_id(non_video), None, "{non_video}");
        }
    }

    #[test]
    fn recognises_streams() {
        assert!(is_stream_url("https://cdn.example.com/live/master.m3u8"));
        assert!(is_stream_url(
            "https://cdn.example.com/v/index.M3U8?token=abc#t=5"
        ));
        assert!(is_stream_url("https://cdn.example.com/dash/manifest.mpd"));
        assert!(is_media_url("https://cdn.example.com/live/master.m3u8"));
        assert!(!is_stream_url("https://cdn.example.com/video.mp4"));
        assert!(!is_stream_url(
            "https://cdn.example.com/page?file=master.m3u8"
        ));
        assert!(!is_stream_url("magnet:?xt=urn:btih:abc&dn=x.m3u8"));
    }

    #[test]
    fn recognises_video_sites() {
        assert!(is_media_url("https://www.youtube.com/watch?v=aqz-KE-bpKQ"));
        assert!(is_media_url("https://youtu.be/aqz-KE-bpKQ"));
        assert!(is_media_url("https://m.youtube.com/shorts/x"));
        assert!(!is_media_url(
            "https://drive.usercontent.google.com/download?id=1"
        ));
        assert!(!is_media_url("https://notyoutube.com/watch"));
    }

    #[test]
    fn lists_one_quality_per_height_then_audio() {
        let info = serde_json::json!({ "formats": [
            { "format_id": "137", "vcodec": "avc1", "acodec": "none", "height": 1080, "fps": 60, "tbr": 4000, "filesize": 400 },
            { "format_id": "248", "vcodec": "vp9", "acodec": "none", "height": 1080, "fps": 60, "tbr": 3000, "filesize": 300 },
            { "format_id": "136", "vcodec": "avc1", "acodec": "none", "height": 720, "fps": 30, "tbr": 2000, "filesize_approx": 200 },
            { "format_id": "140", "vcodec": "none", "acodec": "mp4a", "ext": "m4a", "tbr": 128, "filesize": 10 },
            { "format_id": "251", "vcodec": "none", "acodec": "opus", "ext": "webm", "tbr": 160, "filesize": 12 },
        ]});
        let q = qualities(&info);
        let labels: Vec<&str> = q.iter().map(|q| q.label.as_str()).collect();
        assert_eq!(labels, ["1080p60", "720p", "Audio only"]);
        assert_eq!(q[0].size, Some(400 + 12), "best video plus best audio");
        assert_eq!(q[2].ext, "m4a");
        assert_eq!(q[2].size, Some(10));
    }

    #[test]
    fn adds_up_progress_across_video_and_audio() {
        let out = "[download] Destination: a.f396.mp4\nSDL|downloading|1024|15298808|NA\nSDL|finished|15298808|15298808|NA\n\
                   [download] Destination: a.f251.webm\nSDL|downloading|5000000|10202210|NA\nSDL|finished|10202210|10202210|NA\n\
                   [Merger] Merging formats into \"a.mp4\"\n";
        let progress = Progress::default();
        progress.total.store(25_000_000, Ordering::Relaxed);
        let note = Note::default();
        read_progress(out.as_bytes(), &progress, &note);
        assert_eq!(
            progress.downloaded.load(Ordering::Relaxed),
            15298808 + 10202210
        );
        assert_eq!(progress.total.load(Ordering::Relaxed), 15298808 + 10202210);
        assert_eq!(
            note.lock().unwrap().as_deref(),
            Some("Merging video and audio")
        );
    }

    #[test]
    fn finds_the_plain_files_in_an_answer() {
        let single = serde_json::json!({
            "url": "https://cdn.example/v.mp4",
            "protocol": "https",
            "ext": "mp4",
            "vcodec": "avc1",
            "acodec": "mp4a",
        });
        let (video, audio) = super::plain_files(&single).unwrap();
        assert_eq!(video.unwrap()["url"], "https://cdn.example/v.mp4");
        assert!(audio.is_none());

        let pair = serde_json::json!({
            "requested_formats": [
                { "url": "https://cdn.example/a.m4a", "protocol": "https", "vcodec": "none", "acodec": "mp4a" },
                { "url": "https://cdn.example/v.mp4", "protocol": "https", "vcodec": "avc1", "acodec": "none" },
            ]
        });
        let (video, audio) = super::plain_files(&pair).unwrap();
        assert_eq!(video.unwrap()["url"], "https://cdn.example/v.mp4");
        assert_eq!(audio.unwrap()["url"], "https://cdn.example/a.m4a");

        let audio_only = serde_json::json!({
            "url": "https://cdn.example/a.m4a",
            "protocol": "https",
            "vcodec": "none",
            "acodec": "mp4a",
        });
        let (video, audio) = super::plain_files(&audio_only).unwrap();
        assert!(video.is_none());
        assert_eq!(audio.unwrap()["url"], "https://cdn.example/a.m4a");

        let manifest = serde_json::json!({
            "url": "https://cdn.example/v.m3u8",
            "protocol": "m3u8_native",
        });
        assert!(super::plain_files(&manifest).is_none());
    }

    #[test]
    fn a_speed_limit_is_shared_between_the_pieces() {
        assert_eq!(super::pieces_for(0, true), (super::YTDLP_PIECES, None));
        assert_eq!(super::pieces_for(0, false), (1, None));
        assert_eq!(super::pieces_for(500_000, false), (1, Some(500_000)));
        let (pieces, each) = super::pieces_for(1_000_000, true);
        assert_eq!(pieces, super::YTDLP_PIECES);
        assert_eq!(each, Some(1_000_000 / pieces));
        assert!(each.unwrap() * pieces <= 1_000_000);
        let (pieces, each) = super::pieces_for(4, true);
        assert_eq!(pieces, 4);
        assert_eq!(each, Some(1));
    }

    #[test]
    fn reads_yt_dlps_cookies() {
        assert_eq!(
            super::cookie_header_for_url(
                "a=1;Domain=.site.org;Path=/;HttpOnly;b=\"x=y\";SameSite=Lax",
                "https://www.site.org/video",
                true
            ).as_deref(),
            Some("a=1; b=\"x=y\"")
        );
        assert_eq!(
            super::cookie_header_for_url(
                "a=1;Domain=.site.org;Path=/;HttpOnly;b=\"x=y\";SameSite=Lax",
                "https://cdn.other.example/video",
                false
            ),
            None
        );
        assert_eq!(
            super::cookie_header_for_url(
                r#"a="x;y";Domain=.site.org;b=2"#,
                "https://www.site.org/video",
                true
            )
            .as_deref(),
            Some(r#"a="x;y"; b=2"#)
        );
        assert_eq!(
            super::cookie_header_for_url(
                r#"a="x\";y";b=2"#,
                "https://www.site.org/video",
                true
            )
            .as_deref(),
            Some(r#"a="x\";y"; b=2"#)
        );
        assert_eq!(
            super::cookie_header_for_url(
                "Domain=.x; Path=/; HttpOnly",
                "https://site.example/video",
                true
            ),
            None
        );
        assert_eq!(
            super::cookie_header_for_url(
                "plain=1; Domain=.cdn.example; secure=1; Secure; cdn=2; Domain=cdn.other.example; Path=/video",
                "https://cdn.other.example/video/x.mp4",
                false
            ),
            None
        );
        assert_eq!(
            super::cookie_header_for_url(
                "secureonly=1; Secure",
                "http://cdn.other.example/video",
                true
            ),
            None
        );
        for malformed in [
            "a=1; Domain=..cdn.example",
            "a=1; Domain=",
            "a=1; Domain=.",
            "a=1; Domain=cdn.example.",
            "a=1; Domain=cdn..example",
            "a=1; Domain=cdn example",
            "a=1; Domain",
            "a=1; Path=",
            "a=1; Path=rel",
            "a=1; Path",
        ] {
            assert_eq!(
                super::cookie_header_for_url(malformed, "https://cdn.example/video", true),
                None,
                "{malformed:?} must be rejected"
            );
        }
    }

    #[test]
    fn saved_lookup_uses_private_permissions_and_cleans_up() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-lookup-test-{}-{nanos}",
            std::process::id()
        ));
        let saved = super::write_private_lookup(&dir, br#"{"formats":[]}"#).unwrap();
        let path = saved.0.clone();
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("site-"));
        assert!(path.to_string_lossy().ends_with(".json"));
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"formats":[]}"#);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        super::cleanup_stale_lookups_in(&dir);
        assert!(path.exists(), "the current process's live lookup is kept");
        drop(saved);
        assert!(!path.exists(), "SavedLookup removes its file on drop");

        let current = std::process::id();
        let dead = u32::MAX / 2;
        let dead_path = dir.join(format!("site-{dead}-7.json"));
        std::fs::write(&dead_path, b"stale").unwrap();
        let old_time = SystemTime::now() - Duration::from_secs(2 * 3600);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&dead_path)
            .unwrap();
        file.set_modified(old_time).unwrap();
        let zero_path = dir.join("site-0-1.json");
        let max_path = dir.join("site-4294967295-1.json");
        for path in [&zero_path, &max_path] {
            std::fs::write(path, b"edge").unwrap();
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap();
            file.set_modified(old_time).unwrap();
        }
        std::fs::write(dir.join(format!("site-{current}-9.json")), b"live").unwrap();
        std::fs::write(dir.join("site-abc-1.json"), b"bad").unwrap();
        std::fs::write(dir.join("site-1-abc.json"), b"bad").unwrap();
        std::fs::write(dir.join("site-1-2-3.json"), b"bad").unwrap();
        std::fs::write(dir.join("site-4.json"), b"bad").unwrap();
        std::fs::write(dir.join("yt-other.json"), b"keep").unwrap();
        std::fs::create_dir(dir.join("site-dir.json")).unwrap();
        super::cleanup_stale_lookups_in(&dir);
        assert!(!dead_path.exists());
        assert!(!zero_path.exists());
        assert!(!max_path.exists());
        assert!(dir.join(format!("site-{current}-9.json")).exists());
        assert!(dir.join("site-abc-1.json").exists());
        assert!(dir.join("site-1-abc.json").exists());
        assert!(dir.join("site-1-2-3.json").exists());
        assert!(dir.join("site-4.json").exists());
        assert!(dir.join("yt-other.json").exists());
        assert!(dir.join("site-dir.json").is_dir());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn direct_work_dir_does_not_collide_with_users_files() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-workdir-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("movie.mp4");
        let existing = dir.join("movie.video.mp4");
        std::fs::write(&existing, b"the user's own file").unwrap();
        let work = super::direct_work_dir(&dest);
        assert_eq!(work.parent(), Some(dir.as_path()));
        assert_ne!(work, existing);
        assert_ne!(work, dest);
        assert!(work
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with('.'));
        assert_eq!(super::direct_work_dir(&dest), work);
        assert_ne!(work.join("video.mp4"), existing);
        assert_eq!(std::fs::read(&existing).unwrap(), b"the user's own file");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn direct_headers_keep_credentials_only_on_the_same_origin() {
        let job_url = "https://site.example/watch?v=1";
        let job_headers = vec![
            ("Cookie".to_string(), "session=original".to_string()),
            ("Authorization".to_string(), "Bearer original".to_string()),
            ("Referer".to_string(), job_url.to_string()),
        ];
        let format = serde_json::json!({
            "http_headers": {
                "Authorization": "Bearer original",
                "Proxy-Authorization": "Basic proxy",
                "Cookie": "session=original",
                "Referer": job_url,
                "X-Keep": "yes",
            }
        });
        let (cross, scoped) = super::direct_track_headers(
            job_url,
            &job_headers,
            "https://cdn.other.example/video.mp4",
            &format,
        );
        assert!(cross.get("authorization").is_none());
        assert!(cross.get("proxy-authorization").is_none());
        assert!(cross.get("cookie").is_none());
        assert!(cross.get("referer").is_none());
        assert!(scoped.is_none());
        assert_eq!(
            cross.get("x-keep").and_then(|v| v.to_str().ok()),
            Some("yes")
        );

        let with_format_cookies = serde_json::json!({
            "http_headers": { "Cookie": "other=1; sid=secret" },
            "cookies": "cdn=allowed; Domain=.other.example",
        });
        let (cross, scoped) = super::direct_track_headers(
            job_url,
            &job_headers,
            "https://cdn.other.example/video.mp4",
            &with_format_cookies,
        );
        assert!(
            cross.get("cookie").is_none(),
            "cross-origin requests must never inject a matching Domain cookie"
        );
        assert!(scoped.is_none());
        let domain_mismatch = serde_json::json!({
            "http_headers": { "Cookie": "different=format; sid=secret" },
            "cookies": "cdn=allowed; Domain=.cdn.example",
        });
        let (cross, scoped) = super::direct_track_headers(
            job_url,
            &job_headers,
            "https://cdn.other.example/video.mp4",
            &domain_mismatch,
        );
        assert!(cross.get("cookie").is_none());
        assert!(scoped.is_none());
        let no_domain = serde_json::json!({
            "cookies": "original=1; Path=/",
        });
        let (cross, scoped) = super::direct_track_headers(
            job_url,
            &job_headers,
            "https://cdn.other.example/video.mp4",
            &no_domain,
        );
        assert!(cross.get("cookie").is_none());
        assert!(scoped.is_none());
        let third_party_referer = serde_json::json!({
            "http_headers": { "Referer": "https://third.example/page?token=secret" },
        });
        let (cross, scoped) = super::direct_track_headers(
            job_url,
            &job_headers,
            "https://cdn.other.example/video.mp4",
            &third_party_referer,
        );
        assert!(
            cross.get("referer").is_none(),
            "a cross-origin referer is always stripped"
        );
        assert!(scoped.is_none());
        let rejected_structured = serde_json::json!({
            "http_headers": { "Cookie": "raw=fallback" },
            "cookies": "bad=1; Domain=..site.example",
        });
        let (same, scoped) = super::direct_track_headers(
            job_url,
            &job_headers,
            job_url,
            &rejected_structured,
        );
        assert!(
            same.get("cookie").is_none(),
            "structured cookie rejection must not fall back to http_headers.cookie"
        );
        assert_eq!(scoped, Some(Vec::new()));

        let (same, scoped) = super::direct_track_headers(job_url, &job_headers, job_url, &format);
        assert!(scoped.is_none());
        assert_eq!(
            same.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer original")
        );
        assert_eq!(
            same.get("cookie").and_then(|v| v.to_str().ok()),
            Some("session=original")
        );
        assert_eq!(
            same.get("referer").and_then(|v| v.to_str().ok()),
            Some(job_url)
        );
        assert_eq!(
            same.get("x-keep").and_then(|v| v.to_str().ok()),
            Some("yes")
        );
        let structured = serde_json::json!({
            "http_headers": { "Cookie": "raw=1" },
            "cookies": "sid=ok; Path=/watch; Secure",
        });
        let track_url = "https://site.example/watch?v=1";
        let (same, scoped) =
            super::direct_track_headers(job_url, &job_headers, track_url, &structured);
        assert!(same.get("cookie").is_none());
        let scoped = scoped.expect("structured cookies are returned for the engine");
        assert_eq!(
            scoped,
            vec![swiftdl_engine::ScopedCookie {
                pair: "sid=ok".into(),
                path: Some("/watch".into()),
                secure: true,
            }]
        );
    }

    #[test]
    fn scoped_cookies_are_resifted_on_same_origin_redirects() {
        use tiny_http::{Header, ListenAddr, Response, Server};
        let server = Server::http("127.0.0.1:0").unwrap();
        let ListenAddr::IP(addr) = server.server_addr() else {
            panic!("expected an IPv4 server address");
        };
        let base = format!("http://{addr}");
        let seen = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
        let seen2 = seen.clone();
        let base2 = base.clone();
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let path = request.url().to_string();
                let cookie = request
                    .headers()
                    .iter()
                    .find(|header| header.field.equiv("cookie"))
                    .map(|header| header.value.as_str().to_string());
                seen2.lock().unwrap().push((path.clone(), cookie));
                if path == "/video/track.mp4" {
                    let mut response = Response::from_data(Vec::new()).with_status_code(302);
                    response.add_header(
                        Header::from_bytes(
                            "Location",
                            format!("{base2}/other/track.mp4").as_bytes(),
                        )
                        .unwrap(),
                    );
                    let _ = request.respond(response);
                } else {
                    let _ = request.respond(
                        Response::from_data(b"ok".to_vec()).with_status_code(200),
                    );
                }
            }
        });
        let job_url = format!("{base}/watch");
        let track_url = format!("{base}/video/track.mp4");
        let format = serde_json::json!({
            "http_headers": { "Cookie": "raw=must-not-win" },
            "cookies": "sid=ok; Path=/video",
        });
        let (headers, scoped) =
            super::direct_track_headers(&job_url, &[], &track_url, &format);
        assert!(headers.get("cookie").is_none());
        let scoped = scoped.expect("same-origin structured cookies");
        assert_eq!(
            scoped,
            vec![swiftdl_engine::ScopedCookie {
                pair: "sid=ok".into(),
                path: Some("/video".into()),
                secure: false,
            }]
        );
        let client = swiftdl_engine::build_client().unwrap();
        let probed = tauri::async_runtime::block_on(swiftdl_engine::probe_with_cookies(
            &client,
            &track_url,
            &headers,
            Some(&scoped),
        ));
        assert!(probed.is_ok(), "{probed:?}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0].0, "/video/track.mp4");
        assert_eq!(seen[0].1.as_deref(), Some("sid=ok"));
        assert_eq!(seen[1].0, "/other/track.mp4");
        assert_eq!(seen[1].1, None);
    }

    #[test]
    fn track_resume_needs_a_matching_strong_validator() {
        for bad in [
            "*",
            "abc",
            "",
            "\"\"",
            "\"a b\"",
            "W/\"abc\"",
            "w/\"abc\"",
            "\"a\"b\"",
            "\"a\nb\"",
        ] {
            assert!(!super::is_strong_etag(bad), "{bad:?} must not be strong");
        }
        assert!(super::is_strong_etag("\"abc\""));
        assert!(super::is_strong_etag("  \"a!b\"  "));

        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-track-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("video.mp4");
        std::fs::write(
            super::track_state_path(&path),
            br#"{"url":"https://cdn.example/v.mp4?token=old","final_url":"https://cdn.example/v.mp4?token=old","size":10,"etag":"\"abc\"","last_modified":null,"segments":[[0,10]]}"#,
        )
        .unwrap();
        let old = "https://cdn.example/v.mp4?token=old";
        let new = "https://cdn.example/v.mp4?token=new";
        let meta = super::TrackMeta {
            job_url: "https://site.example/watch".into(),
            format_id: "18".into(),
            ext: "mp4".into(),
            track_url: old.into(),
            final_url: Some(old.into()),
            etag: Some("\"abc\"".into()),
            size: Some(10),
        };
        let remote = swiftdl_engine::RemoteFile {
            url: new.to_string(),
            size: Some(10),
            resumable: true,
            filename: "v.mp4".into(),
            etag: Some("\"abc\"".into()),
            last_modified: None,
        };
        assert!(super::same_track_resource(&path, &meta, &remote, new));
        let weak = swiftdl_engine::RemoteFile {
            etag: Some("W/\"abc\"".into()),
            ..remote.clone()
        };
        assert!(!super::same_track_resource(&path, &meta, &weak, new));
        let other = swiftdl_engine::RemoteFile {
            etag: Some("\"def\"".into()),
            ..remote.clone()
        };
        assert!(!super::same_track_resource(&path, &meta, &other, new));
        let no_etag = swiftdl_engine::RemoteFile {
            etag: None,
            ..remote.clone()
        };
        assert!(!super::same_track_resource(&path, &meta, &no_etag, new));

        let different_path = swiftdl_engine::RemoteFile {
            url: "https://cdn.example/v2.mp4?token=new".into(),
            ..remote.clone()
        };
        assert!(
            !super::same_track_resource(&path, &meta, &different_path, new),
            "the same strong ETag on another path is not the same resource"
        );

        std::fs::write(
            super::track_state_path(&path),
            br#"{"url":"https://cdn.example/v.mp4?token=old","final_url":"https://cdn.example/v.mp4?token=old","size":10,"etag":"W/\"abc\"","last_modified":null,"segments":[[0,10]]}"#,
        )
        .unwrap();
        let weak = swiftdl_engine::RemoteFile {
            etag: Some("W/\"abc\"".into()),
            ..remote.clone()
        };
        assert!(
            !super::same_track_resource(&path, &meta, &weak, new),
            "weak ETags never prove resumable identity"
        );

        assert!(super::completed_track_matches(&meta, &remote, 10, new));
        assert!(!super::completed_track_matches(
            &meta,
            &different_path,
            10,
            "https://cdn.example/v2.mp4?token=new"
        ));
        let different_etag = swiftdl_engine::RemoteFile {
            etag: Some("\"def\"".into()),
            ..remote.clone()
        };
        assert!(!super::completed_track_matches(
            &meta,
            &different_etag,
            10,
            new
        ));
        assert!(!super::completed_track_matches(&meta, &other, 10, new));

        // Same final URL, content changed with the same length: neither a
        // completed nor a partial track may be reused.
        let same_meta = super::TrackMeta {
            job_url: "https://site.example/watch".into(),
            format_id: "18".into(),
            ext: "mp4".into(),
            track_url: new.into(),
            final_url: Some(new.into()),
            etag: Some("\"abc\"".into()),
            size: Some(10),
        };
        let same_remote = swiftdl_engine::RemoteFile {
            url: new.to_string(),
            size: Some(10),
            resumable: true,
            filename: "v.mp4".into(),
            etag: Some("\"def\"".into()),
            last_modified: None,
        };
        assert!(!super::completed_track_matches(&same_meta, &same_remote, 10, new));
        std::fs::write(
            super::track_state_path(&path),
            format!(
                r#"{{"url":"{new}","final_url":"{new}","size":10,"etag":"\"abc\"","last_modified":null,"segments":[[0,10]]}}"#
            ),
        )
        .unwrap();
        assert!(!super::same_track_resource(
            &path,
            &same_meta,
            &same_remote,
            new
        ));

        // Entry URL only changed its token, but the final redirect went to a
        // different path with the same length and strong ETag.
        let entry_old = "https://cdn.example/entry?token=old";
        let entry_new = "https://cdn.example/entry?token=new";
        let redirect_meta = super::TrackMeta {
            job_url: "https://site.example/watch".into(),
            format_id: "18".into(),
            ext: "mp4".into(),
            track_url: entry_old.into(),
            final_url: Some("https://cdn.example/path-a/v.mp4".into()),
            etag: Some("\"abc\"".into()),
            size: Some(10),
        };
        let redirect_remote = swiftdl_engine::RemoteFile {
            url: "https://cdn.example/path-b/v.mp4".into(),
            size: Some(10),
            resumable: true,
            filename: "v.mp4".into(),
            etag: Some("\"abc\"".into()),
            last_modified: None,
        };
        assert!(!super::completed_track_matches(
            &redirect_meta,
            &redirect_remote,
            10,
            entry_new
        ));
        std::fs::write(
            super::track_state_path(&path),
            r#"{"url":"https://cdn.example/entry?token=old","final_url":"https://cdn.example/path-a/v.mp4","size":10,"etag":"\"abc\"","last_modified":null,"segments":[[0,10]]}"#,
        )
        .unwrap();
        assert!(!super::same_track_resource(
            &path,
            &redirect_meta,
            &redirect_remote,
            entry_new
        ));
        assert_eq!(
            super::exact_size_of(&serde_json::json!({
                "filesize": 10,
                "filesize_approx": 99,
            })),
            Some(10)
        );
        assert_eq!(
            super::exact_size_of(&serde_json::json!({"filesize_approx": 99})),
            None
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_merge_never_touches_the_destination() {
        use std::os::unix::fs::PermissionsExt;
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-merge-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("movie.mp4");
        let work = super::direct_work_dir(&dest);
        std::fs::create_dir_all(&work).unwrap();
        let video = work.join("video.mp4");
        let audio = work.join("audio.m4a");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(&audio, b"audio").unwrap();
        let ff = dir.join("fake-ffmpeg");
        std::fs::write(
            &ff,
            "#!/bin/sh\nfor last; do :; done\nprintf 'partial' > \"$last\"\necho 'ffmpeg failed' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&ff, std::fs::Permissions::from_mode(0o755)).unwrap();
        let result = tauri::async_runtime::block_on(super::merge_and_publish(
            &ff,
            &[video.clone(), audio.clone()],
            &work,
            &dest,
            &CancellationToken::new(),
        ));
        assert!(result.is_err());
        assert!(!dest.exists(), "a failed merge must not publish a file");
        assert!(!work.join("merged.mp4").exists());
        assert_eq!(std::fs::read(&video).unwrap(), b"video");
        assert_eq!(std::fs::read(&audio).unwrap(), b"audio");

        std::fs::write(
            &ff,
            "#!/bin/sh\nfor last; do :; done\nprintf 'merged' > \"$last\"\nexit 0\n",
        )
        .unwrap();
        let outcome = tauri::async_runtime::block_on(super::merge_and_publish(
            &ff,
            &[video, audio],
            &work,
            &dest,
            &CancellationToken::new(),
        ))
        .unwrap();
        assert!(matches!(outcome, Outcome::Completed));
        assert_eq!(std::fs::read(&dest).unwrap(), b"merged");
        assert!(!work.join("merged.mp4").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn work_dir_ownership_blocks_reusing_or_deleting_foreign_directories() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-owner-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("movie.mp4");
        let work = super::direct_work_dir(&dest);
        std::fs::create_dir_all(&work).unwrap();
        let precious = work.join("precious.txt");
        std::fs::write(&precious, b"keep me").unwrap();
        assert!(super::ensure_owned_work_dir(&dest).unwrap().is_none());
        super::cleanup(&dest);
        assert_eq!(std::fs::read(&precious).unwrap(), b"keep me");
        super::remove_owned_work_dir(&dest);
        assert_eq!(std::fs::read(&precious).unwrap(), b"keep me");
        std::fs::write(
            work.join(super::WORK_OWNER_FILE),
            br#"{"magic":"swiftdl-direct-v1","dest":"/somebody/else.mp4"}"#,
        )
        .unwrap();
        assert!(super::ensure_owned_work_dir(&dest).unwrap().is_none());
        super::cleanup(&dest);
        assert_eq!(std::fs::read(&precious).unwrap(), b"keep me");

        std::fs::remove_dir_all(&work).unwrap();
        let owned = super::ensure_owned_work_dir(&dest).unwrap().unwrap();
        assert!(super::is_owned_work_dir(&owned, &dest));
        std::fs::write(owned.join("track.mp4"), b"partial").unwrap();
        super::remove_owned_work_dir(&dest);
        assert!(!owned.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn publish_keeps_existing_target_when_replacement_fails() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-publish-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.mp4");
        std::fs::write(&source, b"new bytes").unwrap();
        let dest = dir.join("target.mp4");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("keep.txt"), b"old bytes").unwrap();
        let result = super::publish_file(&source, &dest);
        assert!(result.is_err());
        assert_eq!(std::fs::read(dest.join("keep.txt")).unwrap(), b"old bytes");
        assert!(source.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn publish_keeps_locked_windows_target() {
        use std::os::windows::fs::OpenOptionsExt;
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-publish-win-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.mp4");
        std::fs::write(&source, b"new bytes").unwrap();
        let dest = dir.join("target.mp4");
        std::fs::write(&dest, b"old bytes").unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&dest)
            .unwrap();
        let result = super::publish_file(&source, &dest);
        drop(lock);
        assert!(result.is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"old bytes");
        assert!(source.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_cancelled_merge_keeps_tracks_and_never_publishes() {
        use std::os::unix::fs::PermissionsExt;
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-merge-cancel-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("movie.mp4");
        let work = super::direct_work_dir(&dest);
        std::fs::create_dir_all(&work).unwrap();
        let video = work.join("video.mp4");
        let audio = work.join("audio.m4a");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(&audio, b"audio").unwrap();
        let ff = dir.join("fake-ffmpeg");
        std::fs::write(
            &ff,
            "#!/bin/sh\nfor last; do :; done\nprintf 'partial' > \"$last\"\nexec sleep 5\n",
        )
        .unwrap();
        std::fs::set_permissions(&ff, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        let files = vec![video.clone(), audio.clone()];
        let started = std::time::Instant::now();
        let result = tauri::async_runtime::block_on(async {
            tokio::join!(
                super::merge_and_publish(
                    &ff,
                    &files,
                    &work,
                    &dest,
                    &cancel,
                ),
                async {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    cancel2.cancel();
                }
            )
            .0
        });
        assert!(matches!(result, Ok(Outcome::Paused)), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!dest.exists());
        assert!(!work.join("merged.mp4").exists());
        assert_eq!(std::fs::read(&video).unwrap(), b"video");
        assert_eq!(std::fs::read(&audio).unwrap(), b"audio");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_pre_cancelled_merge_returns_paused_without_publishing() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-merge-pre-cancel-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("movie.mp4");
        let work = super::direct_work_dir(&dest);
        std::fs::create_dir_all(&work).unwrap();
        let video = work.join("video.mp4");
        let audio = work.join("audio.m4a");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(&audio, b"audio").unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = tauri::async_runtime::block_on(super::merge_and_publish(
            &dir.join("missing-ffmpeg"),
            &[video.clone(), audio.clone()],
            &work,
            &dest,
            &cancel,
        ));
        assert!(matches!(result, Ok(Outcome::Paused)), "{result:?}");
        assert!(!dest.exists());
        assert_eq!(std::fs::read(&video).unwrap(), b"video");
        assert_eq!(std::fs::read(&audio).unwrap(), b"audio");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plain_http_format_is_not_treated_as_segmented() {
        let info = serde_json::json!({
            "requested_downloads": [{
                "protocol": "https",
                "url": "https://cdn.example/v.mp4",
            }]
        });
        assert!(!super::is_segmented_download(Some(&info), false));
        assert_eq!(
            super::pieces_for(800_000, super::is_segmented_download(Some(&info), false)),
            (1, Some(800_000))
        );
        let fragments = serde_json::json!({
            "requested_formats": [{
                "protocol": "https",
                "fragments": [{"url": "https://cdn.example/v.mp4"}],
            }]
        });
        assert!(super::is_segmented_download(Some(&fragments), false));
        let hls = serde_json::json!({
            "protocol": "m3u8_native",
        });
        assert!(super::is_segmented_download(Some(&hls), false));
        let combined = serde_json::json!({
            "requested_downloads": [{ "protocol": "https+https" }]
        });
        assert!(!super::is_segmented_download(Some(&combined), false));
        assert_eq!(
            super::pieces_for(924_000, super::is_segmented_download(Some(&combined), false)),
            (1, Some(924_000))
        );
        let nested = serde_json::json!({
            "requested_downloads": [{
                "requested_formats": [
                    { "protocol": "https" },
                    { "protocol": "https+dash" }
                ]
            }]
        });
        assert!(super::is_segmented_download(Some(&nested), false));
        assert!(super::is_segmented_download(None, true));
        assert!(!super::is_segmented_download(None, false));
    }

    #[test]
    fn safe_track_ext_rejects_path_escape() {
        assert_eq!(super::safe_track_ext(None).as_deref(), Some("bin"));
        assert_eq!(super::safe_track_ext(Some("")).as_deref(), Some("bin"));
        assert_eq!(super::safe_track_ext(Some("mp4")).as_deref(), Some("mp4"));
        assert_eq!(
            super::safe_track_ext(Some("A1b2")).as_deref(),
            Some("A1b2")
        );
        for bad in ["../escape", "a/b", "a\\b", "a.b", "a b", &"a".repeat(17)] {
            assert!(super::safe_track_ext(Some(bad)).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn youtube_cached_default_selection_does_not_split_the_limit() {
        let info = serde_json::json!({
            "requested_downloads": [{
                "protocol": "m3u8_native",
                "url": "https://cdn.example/hls.m3u8",
            }],
            "formats": [
                {
                    "format_id": "137",
                    "protocol": "https",
                    "url": "https://cdn.example/v.mp4",
                    "ext": "mp4",
                    "vcodec": "avc1.4d401f",
                    "acodec": "none",
                    "height": 720,
                    "tbr": 2000.0,
                },
                {
                    "format_id": "140",
                    "protocol": "https",
                    "url": "https://cdn.example/a.m4a",
                    "ext": "m4a",
                    "vcodec": "none",
                    "acodec": "mp4a.40.2",
                    "tbr": 128.0,
                },
            ],
        });
        assert!(
            super::is_segmented_download(Some(&info), false),
            "the raw cached requested_downloads looks segmented"
        );
        let segmented = super::attempt_segmentation(
            None,
            true,
            Some(&info),
            "bestvideo[height=720]+bestaudio",
            false,
        );
        assert!(!segmented);
        let (pieces, each) = super::pieces_for(800_000, segmented);
        assert_eq!(pieces, 1);
        assert_eq!(each, Some(800_000));
    }

    #[cfg(unix)]
    #[test]
    fn direct_rejects_a_path_escape_extension_without_touching_files() {
        use std::os::unix::fs::PermissionsExt;
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-ext-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let external = dir.join("escape");
        std::fs::write(&external, b"outside").unwrap();
        let ytdlp = dir.join("fake-ytdlp");
        std::fs::write(
            &ytdlp,
            "#!/bin/sh\nprintf '%s' '{\"url\":\"https://cdn.example/v.mp4\",\"protocol\":\"https\",\"ext\":\"../escape\",\"vcodec\":\"avc1\",\"acodec\":\"mp4a\"}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools {
            ytdlp,
            ffmpeg: Some(dir.clone()),
        };
        let dest = dir.join("movie.mp4");
        let job = Job {
            url: "https://example.invalid/video".into(),
            format: "b".into(),
            dest: dest.clone(),
            cache_dir: dir.join("cache"),
            headers: vec![],
            extras: Default::default(),
        };
        let client = swiftdl_engine::build_client().unwrap();
        let mut lookup = None;
        let result = tauri::async_runtime::block_on(super::direct(
            &client,
            &tools,
            &job,
            &Arc::new(Progress::default()),
            &super::Note::default(),
            &CancellationToken::new(),
            &Arc::new(SpeedLimiter::new(0)),
            &mut lookup,
        ));
        assert!(matches!(result, Ok(None)), "{result:?}");
        assert_eq!(std::fs::read(&external).unwrap(), b"outside");
        assert!(!super::direct_work_dir(&dest).exists());
        drop(lookup);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn work_dir_symlinks_are_refused_without_touching_targets() {
        use std::os::unix::fs::symlink;
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-symlink-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("movie.mp4");
        let work = super::direct_work_dir(&dest);
        std::fs::create_dir_all(&work).unwrap();
        let external = dir.join("external.txt");
        std::fs::write(&external, b"precious").unwrap();
        symlink(&external, work.join(super::WORK_OWNER_FILE)).unwrap();
        assert!(super::ensure_owned_work_dir(&dest).unwrap().is_none());
        assert!(!super::is_owned_work_dir(&work, &dest));
        super::cleanup(&dest);
        assert_eq!(std::fs::read(&external).unwrap(), b"precious");
        std::fs::remove_dir_all(&work).unwrap();

        let work = super::ensure_owned_work_dir(&dest).unwrap().unwrap();
        let meta_target = dir.join("meta-target.json");
        std::fs::write(&meta_target, b"meta target").unwrap();
        let meta = work.join("video.meta.json");
        symlink(&meta_target, &meta).unwrap();
        assert!(super::read_file_nofollow(&meta).is_err());
        let track_meta = super::TrackMeta {
            job_url: "https://example.invalid/video".into(),
            format_id: "18".into(),
            ext: "mp4".into(),
            track_url: "https://cdn.example/v.mp4".into(),
            final_url: None,
            etag: None,
            size: None,
        };
        assert!(super::write_track_meta(&meta, &track_meta).is_err());
        assert_eq!(std::fs::read(&meta_target).unwrap(), b"meta target");

        let video = work.join("video.mp4");
        let audio = work.join("audio.m4a");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(&audio, b"audio").unwrap();
        let merged_target = dir.join("merged-target.mp4");
        std::fs::write(&merged_target, b"merged target").unwrap();
        symlink(&merged_target, work.join("merged.mp4")).unwrap();
        let result = tauri::async_runtime::block_on(super::merge_and_publish(
            &dir.join("missing-ffmpeg"),
            &[video.clone(), audio.clone()],
            &work,
            &dest,
            &CancellationToken::new(),
        ));
        assert!(result.is_err());
        assert_eq!(std::fs::read(&merged_target).unwrap(), b"merged target");

        std::fs::remove_file(work.join("merged.mp4")).unwrap();
        let bad_track = work.join("bad-track.mp4");
        symlink(&merged_target, &bad_track).unwrap();
        let result = tauri::async_runtime::block_on(super::merge_and_publish(
            &dir.join("missing-ffmpeg"),
            &[bad_track, audio],
            &work,
            &dest,
            &CancellationToken::new(),
        ));
        let error = result.unwrap_err().to_string();
        assert!(error.contains("track"), "unexpected error: {error}");
        assert_eq!(std::fs::read(&merged_target).unwrap(), b"merged target");
        let _ = std::fs::remove_dir_all(&work);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_child_cancellable_kills_the_whole_process_tree() {
        use std::os::unix::fs::PermissionsExt;
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-tree-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("grandchild.pid");
        let script = dir.join("tree.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > \"{}\"\nwait\n",
                pidfile.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cmd = Command::new("sh");
        cmd.arg(&script);
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        let started = std::time::Instant::now();
        let result = tauri::async_runtime::block_on(async {
            tokio::join!(
                super::run_child_cancellable(cmd, &cancel),
                async {
                    while !pidfile.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    cancel2.cancel();
                }
            )
            .0
        });
        assert!(matches!(result, Ok(None)), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut gone = false;
        for _ in 0..100 {
            if !super::is_process_alive(pid) {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !gone {
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            unsafe {
                kill(pid as i32, 9);
            }
        }
        assert!(gone, "the grandchild kept the pipe and process group alive");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    fn detached_grandchild_command(pidfile: &Path) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!(
            "(sleep 30) >&2 & echo $! > \"{}\"; exit 0",
            pidfile.display()
        ));
        cmd
    }

    #[cfg(unix)]
    fn wait_until_gone(pid: u32) -> bool {
        for _ in 0..100 {
            if !super::is_process_alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_after_parent_exit_stops_a_pipe_holding_grandchild() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-detached-cancel-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("grandchild.pid");
        let cmd = detached_grandchild_command(&pidfile);
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        let started = std::time::Instant::now();
        let result = tauri::async_runtime::block_on(async {
            tokio::join!(
                super::run_child_cancellable(cmd, &cancel),
                async {
                    while !pidfile.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    cancel2.cancel();
                }
            )
            .0
        });
        assert!(matches!(result, Ok(None)), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = wait_until_gone(pid);
        assert!(gone, "the grandchild survived cancellation");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_parent_exit_grace_timeout_reaps_a_pipe_holding_grandchild() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-detached-grace-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("grandchild.pid");
        let cmd = detached_grandchild_command(&pidfile);
        let started = std::time::Instant::now();
        let result = tauri::async_runtime::block_on(super::run_child_cancellable(
            cmd,
            &CancellationToken::new(),
        ));
        let elapsed = started.elapsed();
        let (status, _) = result.expect("the parent exited successfully").expect("not cancelled");
        assert!(status.success());
        assert!(
            elapsed >= Duration::from_millis(1500) && elapsed < Duration::from_secs(5),
            "grace timeout returned after {elapsed:?}"
        );
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = wait_until_gone(pid);
        assert!(gone, "the grandchild survived the post-exit grace timeout");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn supervise_child_honors_deadline_after_parent_exits() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-detached-deadline-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("grandchild.pid");
        let mut cmd = detached_grandchild_command(&pidfile);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = super::ChildTree::spawn(&mut cmd).unwrap();
        let stderr = child.child.stderr.take();
        let done = Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        let reader = std::thread::spawn(move || {
            let mut bytes = vec![];
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_end(&mut bytes);
            }
            flag.store(true, Ordering::SeqCst);
        });
        let deadline = std::time::Instant::now() + Duration::from_millis(200);
        let started = std::time::Instant::now();
        let finish = super::supervise_child(&mut child, &[done], None, Some(deadline)).unwrap();
        let elapsed = started.elapsed();
        assert!(
            matches!(finish, super::ChildFinish::TimedOut),
            "the deadline must win over the post-exit reader grace"
        );
        assert!(
            elapsed < super::READER_EXIT_GRACE,
            "returned only after {elapsed:?}"
        );
        let _ = reader.join();
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = wait_until_gone(pid);
        assert!(gone, "the grandchild survived the deadline termination");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn retry_prelooks_the_chosen_format_for_segmented_limits() {
        use std::os::unix::fs::PermissionsExt;
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-retry-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let args_log = dir.join("args.log");
        let script = dir.join("fake-ytdlp");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"-J\" ]; then\n  printf '%s' '{{\"requested_downloads\":[{{\"protocol\":\"https+https\",\"url\":\"https://cdn.example/v.mp4\"}}]}}'\n  exit 0\nfi\n: > \"{}\"\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> \"{}\"; done\nexit 0\n",
                args_log.display(),
                args_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools {
            ytdlp: script,
            ffmpeg: None,
        };
        let job = Job {
            url: "https://example.invalid/video".into(),
            format: "bv*+ba/b".into(),
            dest: dir.join("video.mp4"),
            cache_dir: dir.join("cache"),
            headers: vec![],
            extras: Default::default(),
        };
        let progress = Arc::new(Progress::default());
        let note = super::Note::default();
        let result = tauri::async_runtime::block_on(super::attempt(
            &tools,
            &job,
            &progress,
            &note,
            &CancellationToken::new(),
            &SpeedLimiter::new(500_000),
            None,
            false,
            true,
            false,
            false,
        ))
        .unwrap();
        assert_eq!(result.0, Some(true), "stderr: {}", result.1);
        let args = std::fs::read_to_string(&args_log).unwrap();
        let args: Vec<&str> = args.lines().collect();
        assert!(args.contains(&"--load-info-json"));
        let n = args.iter().position(|arg| *arg == "-N").unwrap();
        assert_eq!(args[n + 1], "1");
        let rate = args.iter().position(|arg| *arg == "--limit-rate").unwrap();
        assert_eq!(args[rate + 1], "500000");
        assert!(!dir.join("cache").read_dir().unwrap().any(|_| true));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn youtube_cached_lookup_is_resolved_with_the_chosen_format() {
        use std::os::unix::fs::PermissionsExt;
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-youtube-cache-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pick_log = dir.join("pick.args");
        let download_log = dir.join("download.args");
        let script = dir.join("fake-ytdlp");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"-J\" ]; then\n  : > \"{}\"\n  for a in \"$@\"; do printf '%s\\n' \"$a\" >> \"{}\"; done\n  exit 1\nfi\n: > \"{}\"\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> \"{}\"; done\nexit 0\n",
                pick_log.display(),
                pick_log.display(),
                download_log.display(),
                download_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools {
            ytdlp: script,
            ffmpeg: None,
        };
        let url = format!("https://www.youtube.com/watch?v=ytcache{nanos}");
        let cache_dir = dir.join("yt-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        *super::TEST_LOOKUP_DIR.lock().unwrap() = Some(cache_dir);
        let cache_path = super::lookup_path(&url).unwrap();
        let cached = serde_json::json!({
            "requested_downloads": [{
                "protocol": "m3u8_native",
                "url": "https://cdn.example/hls.m3u8",
            }],
            "formats": [
                {
                    "format_id": "137",
                    "protocol": "https",
                    "url": "https://cdn.example/v.mp4",
                    "ext": "mp4",
                    "vcodec": "avc1.4d401f",
                    "acodec": "none",
                    "height": 720,
                    "tbr": 2000.0,
                },
                {
                    "format_id": "140",
                    "protocol": "https",
                    "url": "https://cdn.example/a.m4a",
                    "ext": "m4a",
                    "vcodec": "none",
                    "acodec": "mp4a.40.2",
                    "tbr": 128.0,
                },
            ],
        });
        std::fs::write(&cache_path, serde_json::to_vec(&cached).unwrap()).unwrap();
        let job = Job {
            url,
            format: "bestvideo[height=720]+bestaudio".into(),
            dest: dir.join("video.mp4"),
            cache_dir: dir.join("cache"),
            headers: vec![],
            extras: Default::default(),
        };
        let progress = Arc::new(Progress::default());
        let note = super::Note::default();
        let result = tauri::async_runtime::block_on(super::attempt(
            &tools,
            &job,
            &progress,
            &note,
            &CancellationToken::new(),
            &SpeedLimiter::new(800_000),
            None,
            false,
            true,
            false,
            true,
        ))
        .unwrap();
        *super::TEST_LOOKUP_DIR.lock().unwrap() = None;
        assert_eq!(result.0, Some(true), "stderr: {}", result.1);

        let pick = std::fs::read_to_string(&pick_log).unwrap();
        let pick: Vec<&str> = pick.lines().collect();
        assert_eq!(pick.first(), Some(&"-J"));
        let f = pick.iter().position(|arg| *arg == "-f").unwrap();
        assert_eq!(pick[f + 1], job.format);
        let info = pick.iter().position(|arg| *arg == "--load-info-json").unwrap();
        assert_eq!(pick[info + 1], cache_path.to_string_lossy());

        let download = std::fs::read_to_string(&download_log).unwrap();
        let download: Vec<&str> = download.lines().collect();
        let n = download.iter().position(|arg| *arg == "-N").unwrap();
        assert_eq!(download[n + 1], "1");
        let rate = download
            .iter()
            .position(|arg| *arg == "--limit-rate")
            .unwrap();
        assert_eq!(download[rate + 1], "800000");
        let _ = std::fs::remove_file(&cache_path);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn existing_ytdlp_gains_the_execute_permission() {
        use std::os::unix::fs::PermissionsExt;
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-exec-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ytdlp = dir.join("yt-dlp");
        std::fs::write(&ytdlp, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o644)).unwrap();
        super::ensure_ytdlp_executable(&ytdlp).unwrap();
        let mode = std::fs::metadata(&ytdlp).unwrap().permissions().mode();
        assert_ne!(mode & 0o100, 0);
        assert_eq!(mode & 0o011, 0, "private bits must not expand to 0o755");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn ytdlp_permission_fix_refuses_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-exec-link-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let external = dir.join("external-yt-dlp");
        std::fs::write(&external, b"external").unwrap();
        std::fs::set_permissions(&external, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("yt-dlp");
        symlink(&external, &link).unwrap();
        let result = super::ensure_ytdlp_executable(&link);
        assert!(result.is_err(), "{result:?}");
        let mode = std::fs::metadata(&external).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ensure_ffmpeg_does_not_need_ytdlp_off_windows() {
        if cfg!(windows) {
            return;
        }
        let client = swiftdl_engine::build_client().unwrap();
        let note = super::Note::default();
        let cancel = CancellationToken::new();
        let result = tauri::async_runtime::block_on(super::ensure_ffmpeg(
            &client,
            &note,
            &cancel,
        ));
        assert!(matches!(result, Ok(Some(()))));
    }
}

#[cfg(test)]
mod live {
    /// `cargo test --release live_youtube -- --ignored --nocapture` with
    /// SWIFTDL_YT_URL and SWIFTDL_YT_OUT set. Downloads 1080p for real.
    /// Runs the same lookup the app does, for any URL in SWIFTDL_PROBE_URL.
    /// SWIFTDL_PL_URL=https://www.youtube.com/playlist?list=... cargo test live_playlist -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_playlist() {
        let url = std::env::var("SWIFTDL_PL_URL").unwrap();
        let client = swiftdl_engine::build_client().unwrap();
        let t = std::time::Instant::now();
        let p = tauri::async_runtime::block_on(super::playlist(&client, &url, vec![])).unwrap();
        println!(
            "PLAYLIST {:?}: {} videos in {:.1}s; first: {:?}",
            p.title,
            p.entries.len(),
            t.elapsed().as_secs_f64(),
            p.entries.first()
        );
    }

    #[test]
    #[ignore]
    fn live_probe() {
        let url = std::env::var("SWIFTDL_PROBE_URL").unwrap();
        let ytdlp = super::ytdlp_path();
        for with_js in [false, true] {
            let r = tauri::async_runtime::block_on(super::ytdlp_json(
                ytdlp.clone(),
                url.clone(),
                vec![],
                with_js,
                None,
            ));
            match r {
                Ok(j) => println!("with_js={with_js}: ok, {} bytes", j.len()),
                Err(e) => println!("with_js={with_js}: FAILED: {e:#}"),
            }
        }
    }

    /// Downloads the smallest quality of SWIFTDL_DL_URL to SWIFTDL_DL_OUT through
    /// the same code path as the app. Run it with PYTHONIOENCODING=gbk to act
    /// like a Chinese-language Windows.
    #[test]
    #[ignore]
    fn live_download() {
        let url = std::env::var("SWIFTDL_DL_URL").unwrap();
        let dest = std::path::PathBuf::from(std::env::var("SWIFTDL_DL_OUT").unwrap());
        let client = swiftdl_engine::build_client().unwrap();
        let job = super::Job {
            url,
            format: "wv*+wa/w".into(),
            dest: dest.clone(),
            cache_dir: std::env::temp_dir().join("swiftdl-live-cache"),
            headers: vec![],
            extras: Default::default(),
        };
        let r = tauri::async_runtime::block_on(super::run(
            &client,
            job,
            Default::default(),
            Default::default(),
            Default::default(),
            std::sync::Arc::new(swiftdl_engine::SpeedLimiter::new(0)),
        ));
        match r {
            Ok(o) => println!(
                "RESULT {o:?}, {} bytes",
                std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)
            ),
            Err(e) => println!("RESULT FAILED: {e:#}"),
        }
    }

    #[test]
    #[ignore]
    fn live_youtube() {
        let url = std::env::var("SWIFTDL_YT_URL").unwrap();
        let dest = std::path::PathBuf::from(std::env::var("SWIFTDL_YT_OUT").unwrap());
        let client = swiftdl_engine::build_client().unwrap();
        let format = "bv*[height=1080][vcodec^=avc1]+ba[ext=m4a]/bv*[height=1080]+ba[ext=m4a]/bv*[height=1080]+ba/b[height=1080]/bv*[height<=1080]+ba/b".to_string();
        tauri::async_runtime::block_on(async {
            let t = std::time::Instant::now();
            let cancel = swiftdl_engine::CancellationToken::new();
            super::prepare(&client, &url, vec![], &cancel).await;
            println!("lookup: {:.1}s", t.elapsed().as_secs_f64());
            let t = std::time::Instant::now();
            let extras = super::Extras {
                subtitles: std::env::var("SWIFTDL_YT_SUBS").unwrap_or_default(),
                sponsorblock: std::env::var("SWIFTDL_YT_SB").unwrap_or_default(),
                embed_info: true,
            };
            let job = super::Job {
                url,
                format,
                dest: dest.clone(),
                cache_dir: std::env::temp_dir().join("swiftdl-live-cache"),
                headers: vec![],
                extras,
            };
            let r = super::run(
                &client,
                job,
                Default::default(),
                Default::default(),
                Default::default(),
                std::sync::Arc::new(swiftdl_engine::SpeedLimiter::new(0)),
            )
            .await
            .unwrap();
            println!(
                "{r:?}: download + join {:.1}s, {} bytes",
                t.elapsed().as_secs_f64(),
                std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)
            );
        });
    }
}
