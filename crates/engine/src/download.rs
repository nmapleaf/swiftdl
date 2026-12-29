//! The download engine: runs N connections in parallel, writes every chunk
//! straight to its final offset, and keeps every connection busy until the
//! very end by splitting the largest unfinished segment whenever one frees up.

use crate::limiter::SpeedLimiter;
use crate::pace::{Conn, Pace};
use crate::probe::{RemoteFile, probe_with_cookies};
use crate::segment::{Segment, initial_segments};
use crate::state::{SavedState, open_nofollow, reject_symlink};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::{StatusCode, header};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Wraps the HTTP client so the engine can follow redirects itself, stripping
/// sensitive headers on every hop. Construct it with [`build_client`],
/// [`build_client_with`] or [`build_client_opts`] so the download engine gets
/// the no-auto-redirect channel with per-hop same-origin credential
/// isolation. `inner` keeps reqwest's normal redirect behaviour and the
/// default read timeout for ordinary requests.
#[derive(Clone, Debug)]
pub struct Client {
    inner: reqwest::Client,
    raw: reqwest::Client,
}

impl std::ops::Deref for Client {
    type Target = reqwest::Client;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Client {
    pub(crate) fn raw(&self) -> &reqwest::Client {
        &self.raw
    }

    /// GET `url` following redirects hop by hop via the raw client (no global
    /// read timeout, redirects disabled in reqwest) while keeping sensitive
    /// headers (`Cookie`, `Authorization`, `Proxy-Authorization`, `Referer`)
    /// restricted to `trusted_url`'s origin.
    pub async fn get_safe(
        &self,
        url: &str,
        headers: &header::HeaderMap,
        trusted_url: Option<&str>,
        range: Option<&str>,
    ) -> Result<reqwest::Response> {
        let trusted: Vec<Option<Origin>> =
            trusted_url.map(|u| vec![origin(u)]).unwrap_or_default();
        get_following_redirects(self, url, headers, &trusted, range, None, None).await
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopedCookie {
    pub pair: String,
    pub path: Option<String>,
    pub secure: bool,
}

pub(crate) type Origin = (String, String, Option<u16>);

pub(crate) fn origin(url: &str) -> Option<Origin> {
    let u = reqwest::Url::parse(url).ok()?;
    Some((
        u.scheme().to_ascii_lowercase(),
        u.host_str()?.to_ascii_lowercase(),
        u.port_or_known_default(),
    ))
}

/// Request headers are safe for `url` only when its origin is one of the
/// trusted origins; otherwise credentials and referrers would leak to a
/// different host, port or scheme.
pub(crate) fn headers_for(
    headers: &header::HeaderMap,
    trusted: &[Option<Origin>],
    url: &str,
    scoped_cookies: Option<&[ScopedCookie]>,
) -> header::HeaderMap {
    let target = origin(url);
    let allowed = target.is_some() && trusted.contains(&target);
    let mut out = if allowed {
        headers.clone()
    } else {
        stripped_headers(headers)
    };
    if let Some(cookies) = scoped_cookies {
        out.remove(header::COOKIE);
        if allowed {
            if let Some(value) = reqwest::Url::parse(url)
                .ok()
                .and_then(|u| scoped_cookie_header(&u, cookies))
            {
                out.insert(header::COOKIE, value);
            }
        }
    }
    out
}

fn cookie_path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    if !request_path.starts_with(cookie_path) {
        return false;
    }
    cookie_path.ends_with('/') || request_path[cookie_path.len()..].starts_with('/')
}

fn scoped_cookie_header(
    url: &reqwest::Url,
    cookies: &[ScopedCookie],
) -> Option<header::HeaderValue> {
    let https = url.scheme().eq_ignore_ascii_case("https");
    let request_path = url.path();
    let pairs: Vec<&str> = cookies
        .iter()
        .filter(|cookie| {
            if cookie.secure && !https {
                return false;
            }
            cookie
                .path
                .as_deref()
                .map_or(true, |p| cookie_path_matches(request_path, p))
        })
        .map(|cookie| cookie.pair.as_str())
        .collect();
    if pairs.is_empty() {
        return None;
    }
    header::HeaderValue::from_str(&pairs.join("; ")).ok()
}

fn stripped_headers(headers: &header::HeaderMap) -> header::HeaderMap {
    let mut out = headers.clone();
    out.remove(header::COOKIE);
    out.remove(header::AUTHORIZATION);
    out.remove(header::PROXY_AUTHORIZATION);
    out.remove(header::REFERER);
    out
}

const MAX_REDIRECTS: usize = 10;
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// GET `url` and follow redirects hop by hop, rebuilding the headers for each
/// target so sensitive ones never follow a cross-origin redirect. The raw
/// client has redirects disabled, so reqwest cannot add a Referer either.
pub(crate) async fn get_following_redirects(
    client: &Client,
    url: &str,
    headers: &header::HeaderMap,
    trusted: &[Option<Origin>],
    range: Option<&str>,
    scoped_cookies: Option<&[ScopedCookie]>,
    if_range: Option<&str>,
) -> Result<reqwest::Response> {
    let mut current =
        reqwest::Url::parse(url).with_context(|| format!("invalid URL {url}"))?;
    let mut redirects = 0usize;
    loop {
        let mut req = client
            .raw()
            .get(current.as_str())
            .headers(headers_for(headers, trusted, current.as_str(), scoped_cookies));
        if let Some(range) = range {
            req = req.header(header::RANGE, range);
        }
        if let Some(etag) = if_range {
            req = req.header(header::IF_RANGE, etag);
        }
        let resp = tokio::time::timeout(READ_TIMEOUT, req.send())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for the server at {current}"))?
            .with_context(|| format!("could not connect to {current}"))?;
        let status = resp.status();
        if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok(resp);
        }
        let invalid_redirect = || {
            anyhow::anyhow!(
                "server returned redirect ({}) without a valid Location header",
                status.as_u16()
            )
        };
        let location = resp
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(invalid_redirect)?;
        let next = current.join(location).map_err(|_| invalid_redirect())?;
        if !matches!(next.scheme(), "http" | "https") {
            bail!("refusing to follow redirect to unsupported scheme {}", next.scheme());
        }
        if redirects >= MAX_REDIRECTS {
            bail!("too many redirects (more than {MAX_REDIRECTS})");
        }
        redirects += 1;
        current = next;
    }
}

/// Marks the file sparse on Windows so the space reserved up front is not
/// zero-filled on disk. Off Windows this is a no-op.
#[cfg(windows)]
fn make_sparse(file: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn DeviceIoControl(
            device: *mut std::ffi::c_void,
            io_control_code: u32,
            in_buffer: *const std::ffi::c_void,
            in_buffer_size: u32,
            out_buffer: *mut std::ffi::c_void,
            out_buffer_size: u32,
            bytes_returned: *mut u32,
            overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn make_sparse(_file: &File) -> std::io::Result<()> {
    Ok(())
}

#[cfg(windows)]
fn check_disk_space(part: &Path, size: u64) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory_name: *const u16,
            free_bytes_available: *mut u64,
            total_number_of_bytes: *mut u64,
            total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }
    let dir = disk_space_dir(part);
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut available = 0u64;
    let mut total = 0u64;
    let mut total_free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut total_free)
    };
    if ok == 0 {
        // A path this API cannot query (for example a special volume) is left
        // to `set_len` below to report the real failure.
        return Ok(());
    }
    if available < size {
        return Err(std::io::Error::other(format!(
            "not enough disk space (need {size} bytes, {available} available)"
        )));
    }
    Ok(())
}

/// The directory whose free space `part` will consume, normalised for
/// `GetDiskFreeSpaceExW`: a UNC share path must end with a backslash.
#[cfg_attr(not(windows), allow(dead_code))]
fn disk_space_dir(part: &Path) -> std::ffi::OsString {
    if let Some(text) = part.as_os_str().to_str() {
        if let Some(rest) = text.strip_prefix(r"\\") {
            let trimmed = rest.trim_end_matches('\\');
            let mut parts: Vec<&str> = trimmed
                .split(['\\', '/'])
                .filter(|p| !p.is_empty())
                .collect();
            // `\\server\share` is the UNC root; a deeper path's last component
            // is the file name.
            if parts.len() > 2 {
                parts.pop();
            }
            let mut dir = format!(r"\\{}", parts.join("\\"));
            dir.push('\\');
            return dir.into();
        }
    }
    let mut dir = part
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .as_os_str()
        .to_os_string();
    let bytes = dir.as_encoded_bytes();
    if bytes.starts_with(b"\\\\") && !bytes.ends_with(b"\\") {
        dir.push("\\");
    }
    dir
}

#[cfg(windows)]
#[cfg_attr(not(test), allow(dead_code))]
fn preallocate(file: &File, part: &Path, size: u64) -> std::io::Result<()> {
    check_disk_space(part, size)?;
    allocate_file(file, size)
}

#[cfg(not(windows))]
#[allow(dead_code)]
fn preallocate(file: &File, _part: &Path, size: u64) -> std::io::Result<()> {
    allocate_file(file, size)
}

fn allocate_file(file: &File, size: u64) -> std::io::Result<()> {
    let _ = make_sparse(file);
    file.set_len(size)
}

fn precheck_disk_space(part: &Path, size: u64) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        check_disk_space(part, size)
    }
    #[cfg(not(windows))]
    {
        let _ = (part, size);
        Ok(())
    }
}

/// Starts a fresh `.part`: checks space before touching the old files, drops
/// the stale resume state before truncating, then reserves the full size.
fn prepare_fresh_part(
    part: &Path,
    state_path: &Path,
    size: u64,
    space_check: impl FnOnce(&Path, u64) -> std::io::Result<()>,
) -> Result<File> {
    reject_symlink(part)?;
    reject_symlink(state_path)?;
    space_check(part, size).context("not enough disk space?")?;
    // The old `.part` is about to be truncated; its resume state must not
    // outlive it even if creating or sizing the new file fails.
    reject_symlink(state_path)?;
    match std::fs::remove_file(state_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let file = open_part(part, true)?;
    // Reserve the full size up front so segments can write anywhere and
    // there is no join step at the end.
    allocate_file(&file, size).context("not enough disk space?")?;
    Ok(file)
}

fn open_part(path: &Path, create: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(create).truncate(create);
    open_nofollow(path, &mut options)
}

/// Never split a segment into halves smaller than this; a new connection's
/// handshake costs more than it saves below ~512 KiB.
const MIN_SPLIT_HALF: u64 = 512 * 1024;
const MAX_RETRIES: u32 = 8;
const SAVE_EVERY: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const LONGEST_PAUSE: Duration = Duration::from_secs(120);
const SLOT_PAUSE: Duration = Duration::from_secs(1);
const SLOT_PAUSE_DONE: Duration = Duration::from_millis(150);
const MIRROR_WAIT: Duration = Duration::from_millis(1500);
const MIN_MAX_REQUEST: u64 = 64 * 1024;

pub struct Request {
    pub url: String,
    /// Final file path. `<dest>.part` and `<dest>.swiftdl` live beside it
    /// until the download completes.
    pub dest: PathBuf,
    pub connections: usize,
    pub headers: header::HeaderMap,
    /// Ignore any saved progress and start over.
    pub restart: bool,
    /// Other addresses of the same file. Each is checked (same size, byte
    /// ranges allowed); the ones that pass share the connections, and a
    /// connection whose server fails moves on to another.
    pub mirrors: Vec<String>,
    /// Longest single request a connection may make when the server supports
    /// byte ranges (for example ~10 MB chunks on video hosts).
    pub max_request: Option<u64>,
}

/// Live numbers a front end can poll from any thread.
#[derive(Default)]
pub struct Progress {
    /// Total size in bytes; 0 while unknown.
    pub total: AtomicU64,
    pub downloaded: AtomicU64,
    pub connections: AtomicUsize,
    /// False when the server cannot resume (no range support).
    pub resumable: std::sync::atomic::AtomicBool,
    /// Byte ranges `[pos, end)` still missing; each one's `pos` is where a
    /// connection is writing. Lets a UI draw the connection map.
    pub remaining: Mutex<Vec<(u64, u64)>>,
    /// Every segment as `(start, pos, end)`, in file order, for a
    /// per-connection view.
    pub segments: Mutex<Vec<(u64, u64, u64)>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    /// Cancelled through the token. Progress is saved if the server
    /// supports resuming; otherwise the next run starts over.
    Paused,
}

#[derive(Clone)]
struct DownloadSource {
    url: String,
    send_credentials: bool,
    retry_at: Option<Instant>,
    dead: bool,
}

enum Pick {
    Source(DownloadSource),
    Cancelled,
    Exhausted,
}

fn same_source_origin(a: &str, b: &str) -> bool {
    match origin(a) {
        Some(target) => origin(b) == Some(target),
        None => a == b,
    }
}

fn cooldown_until(urls: &[DownloadSource], url: &str) -> Option<Instant> {
    urls.iter()
        .filter(|s| same_source_origin(&s.url, url))
        .filter_map(|s| s.retry_at)
        .max()
}

struct Shared {
    client: Client,
    /// The file's address, then any mirrors that passed the check.
    urls: Mutex<Vec<DownloadSource>>,
    headers: header::HeaderMap,
    scoped_cookies: Option<Vec<ScopedCookie>>,
    if_range_etag: Option<String>,
    expected_etag: Option<String>,
    /// Origins allowed to receive the sensitive request headers.
    trusted: [Option<Origin>; 1],
    file: File,
    size: u64,
    table: Mutex<Table>,
    progress: Arc<Progress>,
    limiter: Arc<SpeedLimiter>,
    pace: Pace,
    /// When each worker last delivered data; indexed by worker id.
    last_data_by: Mutex<Vec<Option<Instant>>>,
    /// True after a server asked us to slow down; idle slots then pause.
    capped: AtomicBool,
    /// Cancelled once no bytes remain, waking sleeps early.
    complete: CancellationToken,
    /// Mirrors whose probe is still running in the background.
    pending_mirrors: AtomicUsize,
    /// Wakes workers waiting for a mirror probe to finish.
    mirror_signal: Arc<Notify>,
    /// Effective cap on one range request; `u64::MAX` means no cap.
    max_request: u64,
}

struct Slot {
    seg: Arc<Segment>,
    active: usize,
}

struct Table {
    slots: Vec<Slot>,
}

struct ClaimedSegment<'a> {
    shared: &'a Shared,
    seg: Arc<Segment>,
}

impl ClaimedSegment<'_> {
    fn segment(&self) -> &Arc<Segment> {
        &self.seg
    }
}

impl Drop for ClaimedSegment<'_> {
    fn drop(&mut self) {
        self.shared.release(&self.seg);
    }
}

impl Shared {
    /// Hands a worker its next job: an inactive segment if any are left,
    /// otherwise the back half of whichever segment has the most left, and
    /// finally a lone slow tail that another connection should race.
    fn claim(&self) -> Option<ClaimedSegment<'_>> {
        let mut t = self.table.lock().unwrap();
        let mut picked: Option<Arc<Segment>> = None;
        if let Some(slot) = t.slots.iter_mut().find(|s| s.active == 0 && s.seg.remaining() > 0) {
            slot.active += 1;
            picked = Some(slot.seg.clone());
        } else {
            let stolen = t
                .slots
                .iter()
                .max_by_key(|s| s.seg.remaining())
                .and_then(|victim| victim.seg.split(MIN_SPLIT_HALF));
            if let Some(stolen) = stolen {
                let seg = Arc::new(stolen);
                t.slots.push(Slot { seg: seg.clone(), active: 1 });
                picked = Some(seg);
            } else if !self.limiter.is_limited() {
                let target = t
                    .slots
                    .iter()
                    .enumerate()
                    .filter(|(_, slot)| {
                        slot.seg.remaining() > 0
                            && slot.active == 1
                            && self.pace.needs_help(&slot.seg)
                    })
                    .max_by_key(|(_, slot)| slot.seg.remaining())
                    .map(|(index, _)| index);
                if let Some(index) = target {
                    t.slots[index].active += 1;
                    picked = Some(t.slots[index].seg.clone());
                }
            }
        }
        picked.map(|seg| ClaimedSegment { shared: self, seg })
    }

    fn release(&self, seg: &Arc<Segment>) {
        let mut t = self.table.lock().unwrap();
        if let Some(slot) = t.slots.iter_mut().find(|s| Arc::ptr_eq(&s.seg, seg)) {
            slot.active = slot.active.saturating_sub(1);
        }
    }

    /// While the server has asked us to slow down, keep finished workers from
    /// immediately grabbing another slot (which would look like another
    /// parallel connection to the server). Wakes early once complete.
    async fn free_slot(&self, pause: Duration) {
        if self.capped.load(Ordering::Relaxed) {
            tokio::select! {
                _ = self.complete.cancelled() => {}
                _ = tokio::time::sleep(pause) => {}
            }
        }
    }

    fn remaining_ranges(&self) -> Vec<(u64, u64)> {
        let t = self.table.lock().unwrap();
        t.slots
            .iter()
            .map(|s| s.seg.range())
            .filter(|(p, e)| p < e)
            .collect()
    }

    fn remaining_bytes(&self) -> u64 {
        let t = self.table.lock().unwrap();
        t.slots.iter().map(|s| s.seg.remaining()).sum()
    }

    fn spans(&self) -> Vec<(u64, u64, u64)> {
        let t = self.table.lock().unwrap();
        let mut v: Vec<_> = t.slots.iter().map(|s| s.seg.span()).collect();
        v.sort_by_key(|s| s.0);
        v
    }

    fn publish(&self, size: u64) {
        let remaining = self.remaining_bytes();
        self.progress
            .downloaded
            .store(size.saturating_sub(remaining), Ordering::Relaxed);
        *self.progress.remaining.lock().unwrap() = self.remaining_ranges();
        *self.progress.segments.lock().unwrap() = self.spans();
        if remaining == 0 {
            self.complete.cancel();
        }
    }

    fn headers_for(&self, url: &str) -> header::HeaderMap {
        headers_for(
            &self.headers,
            &self.trusted,
            url,
            self.scoped_cookies.as_deref(),
        )
    }

    /// Picks the next live source in rotation, skipping sources whose
    /// `Retry-After` cooldown is still running and sources that permanently
    /// failed. If every live source is cooling down this waits for the
    /// earliest one to become available. If no live source remains it waits
    /// for pending mirror probes before reporting exhaustion.
    async fn pick_source(&self, server: usize) -> Pick {
        loop {
            let now = Instant::now();
            let mut earliest: Option<Instant> = None;
            let live_count = {
                let urls = self.urls.lock().unwrap();
                let live = urls.iter().filter(|s| !s.dead).count();
                if live > 0 {
                    let len = urls.len();
                    let mut available = None;
                    for offset in 0..len {
                        let source = &urls[(server + offset) % len];
                        if source.dead {
                            continue;
                        }
                        match cooldown_until(&urls, &source.url) {
                            Some(at) if at > now => {
                                earliest = Some(earliest.map_or(at, |e| e.min(at)));
                            }
                            _ => {
                                available = Some(source.clone());
                                break;
                            }
                        }
                    }
                    if let Some(source) = available {
                        return Pick::Source(source);
                    }
                }
                live
            };
            if live_count == 0 {
                let notified = self.mirror_signal.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let live = self.live_source_count();
                let pending = self.pending_mirrors.load(Ordering::Acquire);
                if live == 0 && pending == 0 {
                    if self.live_source_count() > 0 || notified.as_mut().enable() {
                        continue;
                    }
                    return Pick::Exhausted;
                }
                if live == 0 && pending > 0 {
                    tokio::select! {
                        _ = self.complete.cancelled() => return Pick::Cancelled,
                        _ = &mut notified => continue,
                    }
                }
                continue;
            }
            let wait = earliest
                .map(|at| at.saturating_duration_since(now))
                .unwrap_or(Duration::from_millis(250));
            tokio::select! {
                _ = self.complete.cancelled() => return Pick::Cancelled,
                _ = tokio::time::sleep(wait.max(Duration::from_millis(10))) => {}
            }
        }
    }

    fn mark_source_dead(&self, url: &str) {
        let mut urls = self.urls.lock().unwrap();
        for source in urls.iter_mut().filter(|s| s.url == url) {
            source.dead = true;
        }
    }

    fn live_source_count(&self) -> usize {
        self.urls
            .lock()
            .unwrap()
            .iter()
            .filter(|s| !s.dead)
            .count()
    }

    fn has_available_source(&self) -> bool {
        let now = Instant::now();
        let urls = self.urls.lock().unwrap();
        urls
            .iter()
            .filter(|s| !s.dead)
            .any(|s| cooldown_until(&urls, &s.url).map_or(true, |at| at <= now))
    }

    fn cool_source(&self, url: &str, wait: Duration) {
        let wait = wait.min(LONGEST_PAUSE);
        let now = Instant::now();
        let deadline = now
            .checked_add(wait)
            .unwrap_or_else(|| now + LONGEST_PAUSE);
        let mut urls = self.urls.lock().unwrap();
        for source in urls.iter_mut().filter(|s| same_source_origin(&s.url, url)) {
            source.retry_at =
                Some(source.retry_at.map_or(deadline, |old| old.max(deadline)));
        }
    }

    fn source_is_cooling(&self, url: &str) -> bool {
        let now = Instant::now();
        let urls = self.urls.lock().unwrap();
        cooldown_until(&urls, url).is_some_and(|at| at > now)
    }

    fn note_data(&self, worker: usize) {
        let mut data = self.last_data_by.lock().unwrap();
        if let Some(at) = data.get_mut(worker) {
            *at = Some(Instant::now());
        }
    }

    fn others_work_after(&self, id: usize, since: Instant) -> bool {
        self.last_data_by
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .any(|(other, at)| other != id && at.is_some_and(|t| t > since))
    }
}

pub fn build_client() -> Result<Client> {
    build_client_with("")
}

/// `proxy` is an address like `http://127.0.0.1:8080`; empty follows the
/// system's proxy settings.
pub fn build_client_with(proxy: &str) -> Result<Client> {
    build_client_opts(proxy, "")
}

/// As `build_client_with`, and `bind` is a local address (like a VPN adapter's)
/// that every connection must go out from. If that address disappears, for
/// example the VPN drops, connections fail rather than use another route.
pub fn build_client_opts(proxy: &str, bind: &str) -> Result<Client> {
    fn configured(proxy: &str, bind: &str) -> reqwest::ClientBuilder {
        let mut builder = reqwest::Client::builder();
        if let Ok(ip) = bind.trim().parse::<std::net::IpAddr>() {
            builder = builder.local_address(ip);
        }
        let proxy = proxy.trim();
        if !proxy.is_empty() {
            // An address reqwest can't use (say, a SOCKS one) is ignored: the
            // system's proxy settings apply instead.
            if let Ok(p) = reqwest::Proxy::all(proxy) {
                builder = builder.proxy(p);
            }
        }
        builder
            // HTTP/2 would multiplex every range over ONE connection and share
            // one congestion window, which defeats the point. Force HTTP/1.1 so
            // each segment gets its own TCP connection.
            .http1_only()
            .user_agent(concat!("swiftdl/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .referer(false)
    }
    let inner = configured(proxy, bind)
        .read_timeout(READ_TIMEOUT)
        .build()?;
    let raw = configured(proxy, bind)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    Ok(Client { inner, raw })
}

/// Downloads `req` until it completes, fails, or `cancel` fires.
pub async fn run(
    client: &Client,
    req: &Request,
    progress: Arc<Progress>,
    cancel: CancellationToken,
    limiter: Arc<SpeedLimiter>,
) -> Result<Outcome> {
    run_with_remote(client, req, progress, cancel, limiter)
        .await
        .map(|(outcome, _)| outcome)
}

/// Like [`run`], and also returns the probed remote file that was used for
/// this download (including its final redirected URL, size and ETag).
pub async fn run_with_remote(
    client: &Client,
    req: &Request,
    progress: Arc<Progress>,
    cancel: CancellationToken,
    limiter: Arc<SpeedLimiter>,
) -> Result<(Outcome, Option<RemoteFile>)> {
    run_with_remote_check(client, req, progress, cancel, limiter, None, |_| true).await
}

pub async fn run_with_remote_check<F>(
    client: &Client,
    req: &Request,
    progress: Arc<Progress>,
    cancel: CancellationToken,
    limiter: Arc<SpeedLimiter>,
    scoped_cookies: Option<Vec<ScopedCookie>>,
    allow_resume: F,
) -> Result<(Outcome, Option<RemoteFile>)>
where
    F: FnOnce(&RemoteFile) -> bool,
{
    let remote = tokio::select! {
        r = probe_with_cookies(client, &req.url, &req.headers, scoped_cookies.as_deref()) => r?,
        _ = cancel.cancelled() => return Ok((Outcome::Paused, None)),
    };
    let restart = req.restart || !allow_resume(&remote);
    if let Some(dir) = req.dest.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    progress
        .total
        .store(remote.size.unwrap_or(0), Ordering::Relaxed);
    progress
        .resumable
        .store(remote.resumable, Ordering::Relaxed);

    let part = part_path(&req.dest);
    let state_path = append_ext(&req.dest, "swiftdl");
    let outcome = match (remote.resumable, remote.size) {
        (true, Some(size)) => {
            download_segmented(
                client.clone(),
                req,
                &remote,
                size,
                &part,
                &state_path,
                restart,
                scoped_cookies.as_deref(),
                progress,
                cancel,
                limiter,
            )
            .await?
        }
        _ => {
            download_single(
                client,
                req,
                &remote,
                &part,
                scoped_cookies.as_deref(),
                progress,
                cancel,
                limiter,
            )
            .await?
        }
    };
    if outcome == Outcome::Completed {
        reject_symlink(&state_path)?;
        let _ = std::fs::remove_file(&state_path);
        if req.dest.exists() {
            std::fs::remove_file(&req.dest)?;
        }
        reject_symlink(&part)?;
        std::fs::rename(&part, &req.dest)
            .with_context(|| format!("could not rename to {}", req.dest.display()))?;
    }
    Ok((outcome, Some(remote)))
}

#[allow(clippy::too_many_arguments)]
async fn download_segmented(
    client: Client,
    req: &Request,
    remote: &RemoteFile,
    size: u64,
    part: &Path,
    state_path: &Path,
    restart: bool,
    scoped_cookies: Option<&[ScopedCookie]>,
    progress: Arc<Progress>,
    cancel: CancellationToken,
    limiter: Arc<SpeedLimiter>,
) -> Result<Outcome> {
    let saved = (!restart
        && part.exists()
        && part.metadata().ok().map(|m| m.len()) == Some(size))
        .then(|| SavedState::load(state_path))
        .flatten()
        .filter(|s| s.matches(&req.url, size, &remote.etag, &remote.last_modified));

    let (file, ranges) = match saved {
        Some(s) => (open_part(part, false)?, s.segments),
        None => {
            let file = prepare_fresh_part(part, state_path, size, precheck_disk_space)?;
            (file, initial_segments(size, req.connections, MIN_SPLIT_HALF))
        }
    };

    let req_origin = origin(&req.url);
    let trusted = [origin(&req.url)];
    let main_credentials =
        req_origin.is_some() && origin(&remote.url) == req_origin;
    let main = DownloadSource {
        url: remote.url.clone(),
        send_credentials: main_credentials,
        retry_at: None,
        dead: false,
    };
    let segments: Vec<Arc<Segment>> = ranges
        .into_iter()
        .map(|(p, e)| Arc::new(Segment::new(p, e)))
        .collect();
    let slots = segments.into_iter().map(|seg| Slot { seg, active: 0 }).collect();
    let max_request = req
        .max_request
        .filter(|&n| n >= MIN_MAX_REQUEST)
        .unwrap_or(u64::MAX);
    let shared = Arc::new(Shared {
        client,
        urls: Mutex::new(vec![main]),
        headers: req.headers.clone(),
        scoped_cookies: scoped_cookies.map(|c| c.to_vec()),
        if_range_etag: remote
            .etag
            .as_deref()
            .filter(|e| is_strong_etag(e))
            .map(str::to_string),
        expected_etag: remote
            .etag
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(str::to_string),
        trusted,
        file,
        size,
        table: Mutex::new(Table { slots }),
        progress: progress.clone(),
        limiter,
        pace: Pace::default(),
        last_data_by: Mutex::new(vec![None; req.connections.max(1)]),
        capped: AtomicBool::new(false),
        complete: CancellationToken::new(),
        pending_mirrors: AtomicUsize::new(req.mirrors.len()),
        mirror_signal: Arc::new(Notify::new()),
        max_request,
    });
    shared.publish(size);

    let mut mirrors = check_mirrors(&shared, req, size);
    if !req.mirrors.is_empty() {
        // Fast mirrors are ready before the first connection is handed out;
        // slow ones keep probing and join the download when they pass.
        let _ = tokio::time::timeout(MIRROR_WAIT, async {
            while mirrors.join_next().await.is_some() {}
        })
        .await;
    }

    let save = {
        let meta = SavedState {
            url: req.url.clone(),
            size,
            etag: remote.etag.clone(),
            last_modified: remote.last_modified.clone(),
            final_url: Some(remote.url.clone()),
            segments: vec![],
        };
        let shared = shared.clone();
        let state_path = state_path.to_path_buf();
        move || {
            SavedState {
                segments: shared.remaining_ranges(),
                ..meta.clone()
            }
            .save(&state_path)
        }
    };

    let background = {
        let save = save.clone();
        let shared = shared.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            for n in 0u64.. {
                tick.tick().await;
                shared.publish(size);
                shared.pace.tick(!shared.limiter.is_limited());
                if n % (SAVE_EVERY.as_millis() as u64 / 250) == 0 {
                    let _ = save();
                }
            }
        })
    };

    let mut workers = JoinSet::new();
    for id in 0..req.connections.max(1) {
        workers.spawn(worker(shared.clone(), id));
    }

    let result: Result<bool> = tokio::select! {
        r = async {
            while let Some(res) = workers.join_next().await {
                res??;
            }
            Ok(true)
        } => r,
        _ = cancel.cancelled() => Ok(false),
    };

    workers.shutdown().await;
    mirrors.abort_all();
    mirrors.shutdown().await;
    background.abort();
    let _ = background.await;
    progress.connections.store(0, Ordering::Relaxed);
    shared.publish(size);

    finish_segmented(result, shared.remaining_bytes(), &shared.file, &save)
}

fn finish_segmented(
    result: Result<bool>,
    remaining: u64,
    file: &File,
    save: &dyn Fn() -> Result<()>,
) -> Result<Outcome> {
    match result {
        Ok(true) if remaining == 0 => {
            file.sync_all()?;
            Ok(Outcome::Completed)
        }
        Ok(true) => bail!("workers finished but data is missing (this is a bug)"),
        Ok(false) => {
            let _ = save();
            Ok(Outcome::Paused)
        }
        Err(e) => match save() {
            Ok(()) => Err(e),
            Err(se) => Err(e.context(format!("could not save progress either: {se:#}"))),
        },
    }
}

/// Probes every mirror in the background. A mirror that answers, allows byte
/// ranges and reports the same size is appended to `shared.urls` as soon as
/// it passes; credentials are stripped before probing an alien origin.
fn check_mirrors(shared: &Arc<Shared>, req: &Request, size: u64) -> JoinSet<()> {
    let mut checks = JoinSet::new();
    for mirror in req.mirrors.iter().cloned() {
        let shared = shared.clone();
        checks.spawn(async move {
            let _pending = PendingMirror(shared.clone());
            let same_origin_mirror =
                shared.trusted[0].is_some() && origin(&mirror) == shared.trusted[0];
            let headers = headers_for(
                &shared.headers,
                &shared.trusted,
                &mirror,
                shared.scoped_cookies.as_deref(),
            );
            let scoped = if same_origin_mirror {
                shared.scoped_cookies.as_deref()
            } else {
                None
            };
            let r = tokio::time::timeout(
                Duration::from_secs(10),
                probe_with_cookies(&shared.client, &mirror, &headers, scoped),
            )
            .await
            .ok()
            .and_then(|r| r.ok());
            let Some(r) = r else { return };
            if !(r.resumable && r.size == Some(size)) {
                return;
            }
            let send_credentials =
                same_origin_mirror && origin(&r.url) == shared.trusted[0];
            let added = {
                let mut urls = shared.urls.lock().unwrap();
                if !urls.iter().any(|u| u.url == r.url) {
                    let retry_at = cooldown_until(&urls, &r.url);
                    urls.push(DownloadSource {
                        url: r.url,
                        send_credentials,
                        retry_at,
                        dead: false,
                    });
                    true
                } else {
                    false
                }
            };
            if added {
                shared.mirror_signal.notify_waiters();
            }
        });
    }
    checks
}

struct PendingMirror(Arc<Shared>);

impl Drop for PendingMirror {
    fn drop(&mut self) {
        let previous = self.0.pending_mirrors.fetch_sub(1, Ordering::AcqRel);
        if previous == 1 {
            self.0.mirror_signal.notify_waiters();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Finished,
    HungUp,
    Replaced,
    ClosedEarly,
    Cooled,
}

#[derive(Debug)]
struct Refused {
    status: StatusCode,
    retry_after: Option<Duration>,
    transient: bool,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "server returned {}", self.status)
    }
}

impl std::error::Error for Refused {}

fn retry_after(headers: &header::HeaderMap) -> Option<Duration> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<u64>().ok().map(Duration::from_secs)
}

fn request_refusal(status: StatusCode, headers: &header::HeaderMap) -> anyhow::Error {
    if matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504) {
        Refused { status, retry_after: retry_after(headers), transient: true }.into()
    } else if status.is_client_error() {
        Refused { status, retry_after: None, transient: false }.into()
    } else {
        anyhow::anyhow!("expected 206 for a range request, got {status}")
    }
}

/// One connection's life: claim a piece, fetch it (retrying from where it
/// left off), then claim another or help with a slow tail.
async fn worker(shared: Arc<Shared>, id: usize) -> Result<()> {
    let mut server = id;
    let mut failures = 0u32;
    let mut last_fail_at: Option<Instant> = None;
    let mut last_err: Option<anyhow::Error> = None;
    loop {
        let Some(guard) = shared.claim() else {
            if shared.remaining_bytes() == 0 {
                return Ok(());
            }
            tokio::select! {
                _ = shared.complete.cancelled() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_millis(250)) => continue,
            }
        };
        let seg = guard.segment().clone();
        let source = match shared.pick_source(server).await {
            Pick::Source(source) => source,
            Pick::Cancelled => return Ok(()),
            Pick::Exhausted => {
                return Err(last_err
                    .unwrap_or_else(|| anyhow::anyhow!("all download sources failed")));
            }
        };
        let attempt_started = Instant::now();
        let conn = shared.pace.open(id, seg.clone());
        let result = fetch_range(&shared, &source, &conn).await;
        shared.pace.close(&conn);
        if conn.received() > 0 {
            failures = 0;
            last_fail_at = None;
        }
        match result {
            Ok(End::Finished) => {
                drop(guard);
                shared.free_slot(SLOT_PAUSE_DONE).await;
            }
            Ok(End::HungUp) => {
                drop(guard);
                shared.free_slot(SLOT_PAUSE).await;
            }
            Ok(End::Replaced) => {
                server += 1;
                drop(guard);
                shared.free_slot(SLOT_PAUSE).await;
            }
            Ok(End::ClosedEarly) if conn.received() > 0 => {
                drop(guard);
                continue;
            }
            Ok(End::Cooled) => {
                drop(guard);
                continue;
            }
            other => {
                let error = match other {
                    Ok(_) => {
                        let (pos, _) = seg.range();
                        anyhow::anyhow!("server keeps closing the connection at byte {pos}")
                    }
                    Err(e) => e,
                };
                let refused = error.downcast_ref::<Refused>();
                let asked = refused.and_then(|r| r.retry_after);
                let transient = refused.is_some_and(|r| r.transient);
                let permanent = refused.is_some_and(|r| !r.transient);
                if permanent {
                    shared.mark_source_dead(&source.url);
                    last_err = Some(anyhow::anyhow!("{error:#}"));
                    let notified = shared.mirror_signal.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let live = shared.live_source_count();
                    let pending = shared.pending_mirrors.load(Ordering::Acquire);
                    if live > 0 {
                        drop(guard);
                        server += 1;
                        last_fail_at = Some(Instant::now());
                        continue;
                    }
                    if pending > 0 {
                        drop(guard);
                        tokio::select! {
                            _ = shared.complete.cancelled() => return Ok(()),
                            _ = &mut notified => {}
                        }
                        last_fail_at = Some(Instant::now());
                        continue;
                    }
                    if shared.live_source_count() > 0 || notified.as_mut().enable() {
                        drop(guard);
                        server += 1;
                        last_fail_at = Some(Instant::now());
                        continue;
                    }
                    let since = last_fail_at.unwrap_or(attempt_started);
                    let others_work = shared.others_work_after(id, since);
                    if !others_work && shared.pace.active_count() == 0 {
                        return Err(error);
                    }
                }
                let since = last_fail_at.unwrap_or(attempt_started);
                let others_work = shared.others_work_after(id, since);
                failures += 1;
                if transient {
                    shared.capped.store(true, Ordering::Relaxed);
                }
                let backoff =
                    Duration::from_millis(250 * 2u64.pow(failures.min(5))).min(MAX_BACKOFF);
                let pause = asked.map_or(backoff, |a| a.max(backoff));
                if transient {
                    shared.cool_source(&source.url, pause);
                }
                if !others_work && failures > MAX_RETRIES {
                    return Err(error);
                }
                let long_retry = asked.is_some_and(|a| a > LONGEST_PAUSE);
                if long_retry {
                    let recent_others = shared.others_work_after(id, attempt_started);
                    if !recent_others && !shared.has_available_source() {
                        return Err(error);
                    }
                }
                let urls_len = shared.urls.lock().unwrap().len();
                if urls_len > 1 {
                    server += 1;
                }
                let pause = if long_retry && shared.has_available_source() {
                    pause.min(SLOT_PAUSE)
                } else if !transient
                    && (shared.pending_mirrors.load(Ordering::Acquire) > 0
                        || (permanent && urls_len > 1))
                {
                    pause.min(Duration::from_millis(250))
                } else {
                    pause
                };
                let sleep_for = pause.min(LONGEST_PAUSE);
                last_fail_at = Some(Instant::now());
                drop(guard);
                tokio::select! {
                    _ = shared.complete.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(sleep_for) => {}
                }
            }
        }
    }
}

struct LiveConnection<'a>(&'a Progress);

impl<'a> LiveConnection<'a> {
    fn open(progress: &'a Progress) -> Self {
        progress.connections.fetch_add(1, Ordering::Relaxed);
        Self(progress)
    }
}

impl Drop for LiveConnection<'_> {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn fetch_range(shared: &Shared, source: &DownloadSource, conn: &Conn) -> Result<End> {
    loop {
        let (pos, end) = conn.segment.range();
        if pos >= end {
            return Ok(End::Finished);
        }
        if shared.source_is_cooling(&source.url) {
            return Ok(End::Cooled);
        }
        let stop = end.min(pos.saturating_add(shared.max_request));
        let transfer = fetch_part(shared, source, conn, pos, stop);
        let result = tokio::select! {
            biased;
            r = transfer => r?,
            _ = conn.segment.finished() => return Ok(End::HungUp),
            _ = conn.replaced() => return Ok(End::Replaced),
        };
        match result {
            End::Finished => continue,
            other => return Ok(other),
        }
    }
}

fn parse_header_u64(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

pub(crate) fn is_strong_etag(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return false;
    }
    bytes[1..bytes.len() - 1]
        .iter()
        .all(|&b| b == 0x21 || (0x23..=0x7E).contains(&b) || b >= 0x80)
}

fn valid_content_range(value: &str, start: u64, end: u64, total: u64) -> bool {
    if end <= start {
        return false;
    }
    let mut parts = value.trim().split_whitespace();
    let (Some(unit), Some(spec), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if !unit.eq_ignore_ascii_case("bytes") {
        return false;
    }
    let Some((range, total_text)) = spec.split_once('/') else {
        return false;
    };
    if total_text.contains('/') || parse_header_u64(total_text) != Some(total) {
        return false;
    }
    let Some((a, b)) = range.split_once('-') else {
        return false;
    };
    if b.contains('-') {
        return false;
    }
    parse_header_u64(a) == Some(start) && parse_header_u64(b) == Some(end - 1)
}

async fn fetch_part(
    shared: &Shared,
    source: &DownloadSource,
    conn: &Conn,
    pos: u64,
    end: u64,
) -> Result<End> {
    let headers = if source.send_credentials {
        shared.headers_for(&source.url)
    } else {
        stripped_headers(&shared.headers)
    };
    let trusted: &[Option<Origin>] = if source.send_credentials {
        &shared.trusted
    } else {
        &[]
    };
    let range = format!("bytes={}-{}", pos, end - 1);
    let resp = get_following_redirects(
        &shared.client,
        &source.url,
        &headers,
        trusted,
        Some(&range),
        shared.scoped_cookies.as_deref(),
        shared.if_range_etag.as_deref(),
    )
    .await?;
    let status = resp.status();
    if status != StatusCode::PARTIAL_CONTENT {
        return Err(request_refusal(status, resp.headers()));
    }
    if let Some(expected) = shared.expected_etag.as_deref() {
        if let Some(raw) = resp.headers().get(header::ETAG) {
            if raw.as_bytes().trim_ascii() != expected.as_bytes() {
                bail!(
                    "server returned ETag {:?} for a range response, expected {expected:?}",
                    raw.as_bytes()
                );
            }
        }
    }
    let content_range = resp
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !valid_content_range(content_range, pos, end, shared.size) {
        bail!(
            "server returned an invalid Content-Range {content_range:?} for bytes {pos}-{}",
            end - 1
        );
    }
    if let Some(length) = resp.content_length() {
        if length != end - pos {
            bail!("The server returned an unexpected byte range length.");
        }
    }
    // Counted only while data is really flowing: a worker waiting to retry
    // after a refusal is not a connection (it used to be, so the app could say
    // "8 connections" while the server let just one through).
    let _live = LiveConnection::open(&shared.progress);
    let mut body = resp.bytes_stream();
    let mut at = pos;
    loop {
        let next = tokio::time::timeout(READ_TIMEOUT, body.next())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for data from the server"))?;
        let Some(chunk) = next else { break };
        let chunk = chunk?;
        let remaining = end.saturating_sub(at);
        if chunk.len() as u64 > remaining {
            bail!("The server sent more bytes than the requested range.");
        }
        shared.limiter.take(chunk.len()).await;
        let more = conn.segment.write_at(&shared.file, at, &chunk)?;
        at += chunk.len() as u64;
        conn.add(chunk.len());
        shared.note_data(conn.worker());
        if !more {
            return Ok(End::Finished);
        }
    }
    if at >= end {
        Ok(End::Finished)
    } else {
        Ok(End::ClosedEarly)
    }
}

/// Fallback for servers without range support: one plain sequential stream.
/// Pausing it loses progress, because the server cannot resume.
async fn download_single(
    client: &Client,
    req: &Request,
    remote: &RemoteFile,
    part: &Path,
    scoped_cookies: Option<&[ScopedCookie]>,
    progress: Arc<Progress>,
    cancel: CancellationToken,
    limiter: Arc<SpeedLimiter>,
) -> Result<Outcome> {
    use std::io::Write;
    let trusted = [origin(&req.url)];
    let headers = headers_for(&req.headers, &trusted, &remote.url, scoped_cookies);
    let resp = get_following_redirects(
        client,
        &remote.url,
        &headers,
        &trusted,
        None,
        scoped_cookies,
        None,
    )
    .await?;
    if !resp.status().is_success() {
        bail!("server returned {}", resp.status());
    }
    let mut file = std::io::BufWriter::new(open_part(part, true)?);
    let mut body = resp.bytes_stream();
    progress.downloaded.store(0, Ordering::Relaxed);
    progress.connections.store(1, Ordering::Relaxed);
    let result = async {
        loop {
            let chunk = tokio::select! {
                next = tokio::time::timeout(READ_TIMEOUT, body.next()) => {
                    next.map_err(|_| anyhow::anyhow!("timed out waiting for data from the server"))?
                }
                _ = cancel.cancelled() => return Ok(Outcome::Paused),
            };
            let Some(chunk) = chunk else { break };
            let chunk = chunk?;
            limiter.take(chunk.len()).await;
            file.write_all(&chunk)?;
            progress
                .downloaded
                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        file.flush()?;
        Ok(Outcome::Completed)
    }
    .await;
    progress.connections.store(0, Ordering::Relaxed);
    result
}

/// Picks a free path for `filename` inside `dir`, adding " (1)", " (2)"...
/// rather than overwriting an existing file. A path with an unfinished
/// `.part` beside it is reused so the download can resume.
pub fn resolve_dest(dir: &Path, filename: &str) -> PathBuf {
    let path = dir.join(filename);
    if !path.exists() || part_path(&path).exists() {
        return path;
    }
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (1..)
        .map(|i| path.with_file_name(format!("{stem} ({i}){ext}")))
        .find(|p| !p.exists() && !part_path(p).exists())
        .unwrap()
}

pub fn part_path(dest: &Path) -> PathBuf {
    append_ext(dest, "part")
}

/// The still-missing ranges of a paused download, from its resume file.
/// Points a paused download's saved progress at a new address for the same
/// file (a link that expired and was replaced). The size and the server's
/// validators are still checked when it resumes, so a different file starts over.
pub fn rebase_saved(dest: &Path, new_url: &str) -> bool {
    let path = append_ext(dest, "swiftdl");
    let Some(mut s) = SavedState::load(&path) else {
        return false;
    };
    s.url = new_url.to_string();
    s.save(&path).is_ok()
}

/// Whether the browser's fresh URL is a safe replacement for the original
/// URL of this stopped item. Only a single explicitly token-like query value
/// may change: arbitrary resource IDs and query rewrites are independent
/// downloads. A changed resource can never inherit another item's bytes.
fn token_refresh(old_url: &str, new_url: &str) -> bool {
    let (Ok(old), Ok(new)) = (reqwest::Url::parse(old_url), reqwest::Url::parse(new_url)) else {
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

/// Automatic continuation additionally needs the saved filename to match
/// the new remote name. Every caller supplies the original and fresh URL of
/// the same queue item, never another item chosen by name or size alone.
pub fn saved_match_for_url(
    dest: &Path,
    remote: &crate::RemoteFile,
    old_url: &str,
    new_url: &str,
) -> Option<bool> {
    if old_url != new_url && !token_refresh(old_url, new_url) {
        return None;
    }
    let s = SavedState::load(&append_ext(dest, "swiftdl"))?;
    // The entry URL can redirect to a different resource. Only a record
    // written by this version proves the old final resource identity.
    let final_url = s.final_url.as_deref()?;
    if final_url != remote.url && !token_refresh(final_url, &remote.url) {
        return None;
    }
    let size = remote.size?;
    if s.size != size || !remote.resumable {
        return None;
    }
    let differs =
        |a: &Option<String>, b: &Option<String>| matches!((a, b), (Some(a), Some(b)) if a != b);
    if differs(&s.etag, &remote.etag) || differs(&s.last_modified, &remote.last_modified) {
        return None;
    }
    fn strong_etag(etag: &Option<String>) -> Option<&str> {
        etag.as_deref().filter(|e| !e.starts_with("W/"))
    }
    Some(matches!((strong_etag(&s.etag), strong_etag(&remote.etag)), (Some(a), Some(b)) if a == b))
}

pub fn saved_remaining(dest: &Path) -> Option<Vec<(u64, u64)>> {
    SavedState::load(&append_ext(dest, "swiftdl")).map(|s| s.segments)
}

fn append_ext(path: &Path, ext: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

#[cfg(test)]
mod rebase_tests {
    use super::*;

    #[test]
    fn a_refreshed_link_keeps_its_progress() {
        let dest = std::env::temp_dir().join("swiftdl-rebase-test.bin");
        let state = SavedState {
            url: "https://x/f?token=old".into(),
            size: 100,
            etag: Some("e".into()),
            last_modified: None,
            final_url: None,
            segments: vec![(40, 100)],
        };
        state.save(&append_ext(&dest, "swiftdl")).unwrap();
        assert!(
            !state.matches("https://x/f?token=new", 100, &Some("e".into()), &None),
            "a different address would start over"
        );
        assert!(rebase_saved(&dest, "https://x/f?token=new"));
        let moved = SavedState::load(&append_ext(&dest, "swiftdl")).unwrap();
        assert!(moved.matches("https://x/f?token=new", 100, &Some("e".into()), &None));
        assert!(
            !moved.matches("https://x/f?token=new", 101, &Some("e".into()), &None),
            "a different size still starts over"
        );
        assert_eq!(moved.segments, vec![(40, 100)]);
        let _ = std::fs::remove_file(append_ext(&dest, "swiftdl"));
        assert!(
            !rebase_saved(&dest, "https://x/f"),
            "nothing saved, nothing to move"
        );
    }

    #[test]
    fn tells_whether_a_new_link_is_the_same_file() {
        let dest = std::env::temp_dir().join("swiftdl-match-test.bin");
        let old_url = "https://x/f?token=old";
        let new_url = "https://x/f?token=new";
        let matches = |dest: &Path, remote: &crate::RemoteFile| {
            saved_match_for_url(dest, remote, old_url, new_url)
        };
        let saved = |etag: Option<&str>| {
            SavedState {
                url: old_url.into(),
                size: 100,
                etag: etag.map(Into::into),
                last_modified: None,
                final_url: Some(old_url.into()),
                segments: vec![(40, 100)],
            }
            .save(&append_ext(&dest, "swiftdl"))
            .unwrap()
        };
        let remote = |size, etag: Option<&str>| crate::RemoteFile {
            url: new_url.into(),
            size: Some(size),
            resumable: true,
            filename: "f.bin".into(),
            etag: etag.map(Into::into),
            last_modified: None,
        };
        saved(Some("e1"));
        assert_eq!(matches(&dest, &remote(100, Some("e1"))), Some(true));
        assert_eq!(
            matches(&dest, &remote(100, Some("W/\"e1\""))),
            None,
            "a weak validator is not the same byte version"
        );
        assert_eq!(
            matches(&dest, &remote(100, Some("e2"))),
            None,
            "a new version of the file"
        );
        assert_eq!(
            matches(&dest, &remote(101, Some("e1"))),
            None,
            "a different size"
        );
        assert_eq!(
            matches(&dest, &remote(100, None)),
            Some(false),
            "only the size to go on"
        );
        saved(None);
        assert_eq!(matches(&dest, &remote(100, Some("e1"))), Some(false));
        saved(None);
        let mut dated = remote(100, None);
        dated.last_modified = Some("Mon, 30 Nov 2026 00:00:00 GMT".into());
        assert_eq!(
            matches(&dest, &dated),
            Some(false),
            "a timestamp alone is not a byte validator"
        );
        let same_date = SavedState {
            url: old_url.into(),
            size: 100,
            etag: None,
            last_modified: dated.last_modified.clone(),
            final_url: Some(old_url.into()),
            segments: vec![(40, 100)],
        };
        same_date.save(&append_ext(&dest, "swiftdl")).unwrap();
        assert_eq!(
            matches(&dest, &dated),
            Some(false),
            "the same timestamp may describe another resource"
        );
        saved(Some("e1"));
        let mut other = remote(100, Some("e1"));
        other.url = "https://other.invalid/f?token=new".into();
        assert_eq!(
            matches(&dest, &other),
            None,
            "an ETag is not globally unique"
        );
        other.url = "https://x/another-file?token=new".into();
        assert_eq!(
            matches(&dest, &other),
            None,
            "a different resource path is not a token refresh"
        );
        let mut resource = remote(100, Some("e1"));
        resource.url = "https://x/download?id=B".into();
        assert_eq!(
            saved_match_for_url(&dest, &resource, "https://x/download?id=A", &resource.url),
            None,
            "a resource id is not a refresh token even with the same ETag"
        );
        resource.url = "https://x/f?token=new&policy=another".into();
        assert_eq!(
            saved_match_for_url(
                &dest,
                &resource,
                "https://x/f?token=old&policy=original",
                &resource.url
            ),
            None,
            "signed policy and other query changes are not assumed equivalent"
        );
        resource.url = "https://x/f?token=new".into();
        assert_eq!(
            matches(&dest, &resource),
            Some(true),
            "a recognized one-token refresh with matching bytes validators"
        );
        let redirected = SavedState {
            final_url: Some("https://x/f?token=old".into()),
            ..SavedState::load(&append_ext(&dest, "swiftdl")).unwrap()
        };
        redirected.save(&append_ext(&dest, "swiftdl")).unwrap();
        assert_eq!(
            matches(&dest, &resource),
            Some(true),
            "the probe records and verifies the final resource URL"
        );
        let mut unchanged_cdn = resource.clone();
        unchanged_cdn.url = "https://cdn.x/file?signature=stable".into();
        let redirected = SavedState {
            final_url: Some(unchanged_cdn.url.clone()),
            ..SavedState::load(&append_ext(&dest, "swiftdl")).unwrap()
        };
        redirected.save(&append_ext(&dest, "swiftdl")).unwrap();
        assert_eq!(
            matches(&dest, &unchanged_cdn),
            Some(true),
            "an entry-token refresh may leave the final CDN URL unchanged"
        );
        let mut moved = resource.clone();
        moved.url = "https://x/another-file?token=new".into();
        assert_eq!(
            matches(&dest, &moved),
            None,
            "the same entry URL must not hide a redirect to another resource"
        );
        let legacy = SavedState {
            final_url: None,
            ..redirected
        };
        legacy.save(&append_ext(&dest, "swiftdl")).unwrap();
        assert_eq!(
            matches(&dest, &resource),
            None,
            "legacy records without a final resource do not auto-continue"
        );
        let _ = std::fs::remove_file(append_ext(&dest, "swiftdl"));
        assert_eq!(
            matches(&dest, &remote(100, Some("e1"))),
            None,
            "nothing saved"
        );
    }

    #[tokio::test]
    async fn an_unverified_refresh_never_mixes_old_and_new_bytes() {
        use std::io::{Read as _, Write as _};
        let new = Arc::new(
            b"NEW VERSION: every byte comes from the refreshed resource, never the old prefix."
                .to_vec(),
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = new.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let data = served.clone();
                std::thread::spawn(move || {
                    let mut s = stream;
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    let (a, b) = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("range: bytes=")
                                .map(str::to_string)
                        })
                        .and_then(|r| {
                            r.trim()
                                .split_once('-')
                                .map(|(a, b)| (a.to_string(), b.to_string()))
                        })
                        .unwrap_or(("0".into(), "0".into()));
                    let a: usize = a.parse().unwrap_or(0);
                    let b: usize = b.parse().unwrap_or(0);
                    let end = b.min(data.len() - 1);
                    let body = &data[a.min(end)..=end];
                    let headers = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{end}/{}\r\nContent-Length: {}\r\nLast-Modified: Mon, 30 Nov 2026 00:00:00 GMT\r\nConnection: close\r\n\r\n",
                        data.len(),
                        body.len()
                    );
                    let _ = s.write_all(headers.as_bytes());
                    let _ = s.write_all(body);
                });
            }
        });
        for label in ["same timestamp", "no validator"] {
            let dest = std::env::temp_dir().join(
                format!("swiftdl-refresh-bytes-{}-{label}.bin", std::process::id())
                    .replace(' ', "-"),
            );
            let part = append_ext(&dest, "part");
            let mut old =
                b"OLD PREFIX: these bytes must not survive an unverified refresh!!!!!!!!".to_vec();
            old.resize(new.len(), b'!');
            std::fs::write(&part, old).unwrap();
            let state = SavedState {
                url: "https://old.invalid/file".into(),
                size: new.len() as u64,
                etag: None,
                last_modified: (label == "same timestamp")
                    .then(|| "Mon, 30 Nov 2026 00:00:00 GMT".into()),
                final_url: None,
                segments: vec![(32, new.len() as u64)],
            };
            state.save(&append_ext(&dest, "swiftdl")).unwrap();
            let url = format!("http://127.0.0.1:{port}/file.bin");
            let client = build_client().unwrap();
            let remote = probe_with_cookies(&client, &url, &Default::default(), None)
                .await
                .unwrap();
            let reuse =
                saved_match_for_url(&dest, &remote, "https://old.invalid/file", &url) == Some(true);
            assert!(
                !reuse,
                "{label} cannot establish that old and new bytes are the same version"
            );
            let req = Request {
                url,
                dest: dest.clone(),
                connections: 2,
                headers: Default::default(),
                restart: !reuse,
                mirrors: vec![],
                max_request: None,
            };
            let out = run(
                &client,
                &req,
                Default::default(),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            )
            .await
            .unwrap();
            assert_eq!(out, Outcome::Completed);
            assert_eq!(
                std::fs::read(&dest).unwrap(),
                *new,
                "{label} produced a mixed file"
            );
            let _ = std::fs::remove_file(&dest);
            let _ = std::fs::remove_file(&part);
            let _ = std::fs::remove_file(append_ext(&dest, "swiftdl"));
        }
    }
}

#[cfg(test)]
mod mirror_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::AtomicUsize;

    /// A small server for one file. `total` is the size it claims; `flaky`
    /// makes it fail every request except the first byte (which passes the check).
    fn serve(data: Arc<Vec<u8>>, total: usize, flaky: bool, hits: Arc<AtomicUsize>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (data, hits) = (data.clone(), hits.clone());
                std::thread::spawn(move || {
                    let mut s = stream;
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    hits.fetch_add(1, Ordering::Relaxed);
                    let range = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("range: bytes=")
                                .map(str::to_string)
                        })
                        .unwrap_or_default();
                    let (a, b) = range.trim().split_once('-').unwrap_or(("0", "0"));
                    let (a, b): (usize, usize) = (a.parse().unwrap_or(0), b.parse().unwrap_or(0));
                    if flaky && a != 0 {
                        let _ = s.write_all(
                            b"HTTP/1.1 500 Oops\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        return;
                    }
                    let end = b.min(data.len() - 1);
                    let body = &data[a.min(end)..=end];
                    let _ = s.write_all(format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
                    let _ = s.write_all(body);
                });
            }
        });
        format!("http://127.0.0.1:{port}/file.bin")
    }

    async fn download(urls: Vec<String>, name: &str) -> Vec<u8> {
        let dest =
            std::env::temp_dir().join(format!("swiftdl-mirror-{name}-{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&dest);
        let req = Request {
            url: urls[0].clone(),
            dest: dest.clone(),
            connections: 4,
            headers: Default::default(),
            restart: true,
            mirrors: urls[1..].to_vec(),
            max_request: None,
        };
        let client = build_client().unwrap();
        let out = run(
            &client,
            &req,
            Arc::new(Progress::default()),
            CancellationToken::new(),
            Arc::new(SpeedLimiter::new(0)),
        )
        .await
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        let got = std::fs::read(&dest).unwrap();
        let _ = std::fs::remove_file(&dest);
        got
    }

    #[tokio::test]
    async fn mirrors_share_the_download_and_cover_for_a_failing_one() {
        let data: Arc<Vec<u8>> = Arc::new((0..2_000_000u32).map(|i| (i % 251) as u8).collect());
        let (ha, hb, hc, hd) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let a = serve(data.clone(), data.len(), false, ha.clone());
        let b = serve(data.clone(), data.len(), false, hb.clone());
        // Same bytes but it claims another size: must be left out.
        let wrong = serve(data.clone(), data.len() + 5, false, hc.clone());
        // Passes the check, then fails every real request.
        let flaky = serve(data.clone(), data.len(), true, hd.clone());

        let got = download(vec![a, b, wrong, flaky], "all").await;
        assert!(got == *data, "the file must come out byte for byte");
        assert!(
            ha.load(Ordering::Relaxed) > 1 && hb.load(Ordering::Relaxed) > 1,
            "both good mirrors carried parts"
        );
        assert_eq!(
            hc.load(Ordering::Relaxed),
            1,
            "a mirror with the wrong size is only asked once, for the check"
        );
    }
}

#[cfg(test)]
mod socks_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::atomic::AtomicUsize;

    fn web() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi",
                );
            }
        });
        port
    }

    /// A bare SOCKS5 server (no login, CONNECT only) that counts what it carries.
    fn socks(hits: Arc<AtomicUsize>) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut client in listener.incoming().flatten() {
                let hits = hits.clone();
                std::thread::spawn(move || {
                    let mut b = [0u8; 300];
                    client.read_exact(&mut b[..2]).unwrap();
                    let n = b[1] as usize;
                    client.read_exact(&mut b[..n]).unwrap();
                    client.write_all(&[5, 0]).unwrap();
                    client.read_exact(&mut b[..4]).unwrap();
                    let host = match b[3] {
                        1 => {
                            client.read_exact(&mut b[..4]).unwrap();
                            format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
                        }
                        3 => {
                            client.read_exact(&mut b[..1]).unwrap();
                            let len = b[0] as usize;
                            client.read_exact(&mut b[..len]).unwrap();
                            String::from_utf8_lossy(&b[..len]).into_owned()
                        }
                        _ => return,
                    };
                    client.read_exact(&mut b[..2]).unwrap();
                    let port = u16::from_be_bytes([b[0], b[1]]);
                    let Ok(target) = TcpStream::connect((host.as_str(), port)) else {
                        return;
                    };
                    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
                    hits.fetch_add(1, Ordering::Relaxed);
                    let (mut c2, mut t2) =
                        (client.try_clone().unwrap(), target.try_clone().unwrap());
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut c2, &mut t2);
                    });
                    let mut target = target;
                    let _ = std::io::copy(&mut target, &mut client);
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn downloads_through_a_socks5_proxy() {
        let target = web();
        let hits = Arc::new(AtomicUsize::new(0));
        let proxy = socks(hits.clone());
        let client = build_client_opts(&format!("socks5h://127.0.0.1:{proxy}"), "").unwrap();
        let body = client
            .get(format!("http://localhost:{target}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "hi");
        assert!(
            hits.load(Ordering::Relaxed) >= 1,
            "the request went through the proxy"
        );
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::Mutex as StdMutex;

    fn sensitive_headers() -> header::HeaderMap {
        let mut h = header::HeaderMap::new();
        h.insert(header::COOKIE, "session=secret".parse().unwrap());
        h.insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
        h.insert(header::PROXY_AUTHORIZATION, "Basic secret".parse().unwrap());
        h.insert(header::REFERER, "https://example.com/page".parse().unwrap());
        h.insert(header::USER_AGENT, "swiftdl-test".parse().unwrap());
        h.insert(header::ACCEPT, "application/octet-stream".parse().unwrap());
        h
    }

    fn value(h: &header::HeaderMap, name: header::HeaderName) -> Option<&str> {
        h.get(name).and_then(|v| v.to_str().ok())
    }

    fn assert_kept(h: &header::HeaderMap) {
        assert_eq!(value(h, header::COOKIE), Some("session=secret"));
        assert_eq!(value(h, header::AUTHORIZATION), Some("Bearer secret"));
        assert_eq!(value(h, header::PROXY_AUTHORIZATION), Some("Basic secret"));
        assert_eq!(value(h, header::REFERER), Some("https://example.com/page"));
        assert_eq!(value(h, header::USER_AGENT), Some("swiftdl-test"));
    }

    fn assert_stripped(h: &header::HeaderMap) {
        assert_eq!(value(h, header::COOKIE), None);
        assert_eq!(value(h, header::AUTHORIZATION), None);
        assert_eq!(value(h, header::PROXY_AUTHORIZATION), None);
        assert_eq!(value(h, header::REFERER), None);
        assert_eq!(value(h, header::USER_AGENT), Some("swiftdl-test"));
        assert_eq!(value(h, header::ACCEPT), Some("application/octet-stream"));
    }

    #[test]
    fn headers_stay_only_on_trusted_origins() {
        let h = sensitive_headers();
        let trusted = [
            origin("https://example.com/file"),
            origin("https://cdn.example.com/file"),
        ];
        assert_kept(&headers_for(&h, &trusted, "https://example.com/other?x=1", None));
        assert_kept(&headers_for(&h, &trusted, "https://EXAMPLE.com:443/file", None));
        assert_kept(&headers_for(&h, &trusted, "https://cdn.example.com/file", None));
        assert_stripped(&headers_for(&h, &trusted, "https://evil.example/file", None));
        assert_stripped(&headers_for(&h, &trusted, "http://example.com/file", None));
        assert_stripped(&headers_for(&h, &trusted, "https://example.com:8443/file", None));
        assert_stripped(&headers_for(&h, &trusted, "not a url", None));
        assert_stripped(&headers_for(&h, &[None, None], "https://example.com/file", None));
    }

    #[cfg(not(windows))]
    #[test]
    fn make_sparse_is_a_noop_off_windows() {
        let path = std::env::temp_dir().join(format!("swiftdl-sparse-{}.bin", std::process::id()));
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        make_sparse(&file).unwrap();
        drop(file);
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(windows)]
    #[test]
    fn preallocate_is_sparse_and_checks_disk_space() {
        use std::os::windows::fs::MetadataExt;
        let path =
            std::env::temp_dir().join(format!("swiftdl-prealloc-{}.part", std::process::id()));
        let probe_path =
            std::env::temp_dir().join(format!("swiftdl-sparse-probe-{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&probe_path);
        let err = check_disk_space(&path, u64::MAX).unwrap_err();
        assert!(
            err.to_string().contains("not enough disk space"),
            "the disk space check must reject an impossible size itself: {err}"
        );
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        preallocate(&file, &path, 1 << 20).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 1 << 20);
        let probe = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&probe_path)
            .unwrap();
        if make_sparse(&probe).is_ok() {
            const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
            assert_ne!(
                std::fs::metadata(&path).unwrap().file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE,
                0
            );
        }
        drop(probe);
        let _ = std::fs::remove_file(&probe_path);
        drop(file);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn disk_space_dir_normalises_relative_and_unc_paths() {
        use std::ffi::OsString;
        assert_eq!(disk_space_dir(Path::new("file.part")), OsString::from("."));
        assert_eq!(
            disk_space_dir(Path::new("sub/file.part")),
            OsString::from("sub")
        );
        assert_eq!(
            disk_space_dir(Path::new(r"\\server\share")),
            OsString::from(r"\\server\share\")
        );
        assert_eq!(
            disk_space_dir(Path::new(r"\\server\share\")),
            OsString::from(r"\\server\share\")
        );
    }

    /// Serves `data` with byte ranges and records every request head. `delay`
    /// keeps requests in flight long enough for all connections to start.
    fn recording_server(
        data: Arc<Vec<u8>>,
        delay: Duration,
    ) -> (String, Arc<StdMutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(StdMutex::new(Vec::new()));
        let logged = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (data, log) = (data.clone(), logged.clone());
                std::thread::spawn(move || {
                    let mut s = stream;
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    log.lock().unwrap().push(head.to_ascii_lowercase());
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                    let range = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("range: bytes=")
                                .map(str::to_string)
                        })
                        .unwrap_or_default();
                    let (a, b) = range.trim().split_once('-').unwrap_or(("0", "0"));
                    let a: usize = a.parse().unwrap_or(0);
                    let b: usize = b.parse().unwrap_or(0);
                    let end = b.min(data.len() - 1);
                    let body = &data[a.min(end)..=end];
                    let _ = s.write_all(format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len(), body.len()).as_bytes());
                    let _ = s.write_all(body);
                });
            }
        });
        (format!("http://127.0.0.1:{port}/file.bin"), log)
    }

    fn origin_headers() -> header::HeaderMap {
        let mut headers = header::HeaderMap::new();
        headers.insert(header::COOKIE, "session=secret".parse().unwrap());
        headers.insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
        headers.insert(header::PROXY_AUTHORIZATION, "Basic secret".parse().unwrap());
        headers.insert(header::REFERER, "https://origin.example/page".parse().unwrap());
        headers.insert(header::USER_AGENT, "swiftdl-header-test".parse().unwrap());
        headers
    }

    fn request_path(head: &str) -> &str {
        head.lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("")
    }

    fn request_range(head: &str) -> Option<(usize, usize)> {
        let range = head.lines().find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("range: bytes=")
                .map(str::to_string)
        })?;
        let (a, b) = range.trim().split_once('-')?;
        Some((a.parse().ok()?, b.parse().ok()?))
    }

    fn redirect_response(location: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }

    fn range_response(head: &str, data: &[u8]) -> Vec<u8> {
        match request_range(head) {
            Some((a, b)) => {
                let end = b.min(data.len() - 1);
                let body = &data[a.min(end)..=end];
                let mut out = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len(),
                    body.len()
                )
                .into_bytes();
                out.extend_from_slice(body);
                out
            }
            None => {
                let mut out = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                )
                .into_bytes();
                out.extend_from_slice(data);
                out
            }
        }
    }

    fn not_found() -> Vec<u8> {
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
    }

    fn scripted_server<F>(respond: F) -> (String, Arc<StdMutex<Vec<String>>>)
    where
        F: Fn(&str) -> Vec<u8> + Send + Sync + 'static,
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(StdMutex::new(Vec::new()));
        let logged = log.clone();
        let respond = Arc::new(respond);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let log = logged.clone();
                let respond = respond.clone();
                std::thread::spawn(move || {
                    let mut s = stream;
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    log.lock().unwrap().push(head.to_ascii_lowercase());
                    let _ = s.write_all(&respond(&head));
                });
            }
        });
        (format!("http://127.0.0.1:{port}"), log)
    }

    #[tokio::test]
    async fn redirects_never_leak_sensitive_headers() {
        let data: Arc<Vec<u8>> = Arc::new((0..300_000u32).map(|i| (i % 251) as u8).collect());
        let (b_base, b_log) = scripted_server({
            let data = data.clone();
            move |head| match request_path(head) {
                "/step1" => redirect_response("/step2"),
                "/step2" => range_response(head, &data),
                _ => not_found(),
            }
        });
        let (a_base, a_log) = scripted_server({
            let data = data.clone();
            let b_base = b_base.clone();
            move |head| match request_path(head) {
                "/file" => {
                    if request_range(head) == Some((0, 0)) {
                        range_response(head, &data)
                    } else {
                        redirect_response(&format!("{b_base}/step1"))
                    }
                }
                "/probe-redir" => redirect_response(&format!("{b_base}/step1")),
                _ => not_found(),
            }
        });
        let dest = std::env::temp_dir().join(format!("swiftdl-redir-{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(part_path(&dest));
        let _ = std::fs::remove_file(append_ext(&dest, "swiftdl"));
        let headers = origin_headers();
        let client = build_client().unwrap();
        let req = Request {
            url: format!("{a_base}/file"),
            dest: dest.clone(),
            connections: 2,
            headers: headers.clone(),
            restart: true,
            mirrors: vec![],
            max_request: None,
        };
        let out = run(
            &client,
            &req,
            Arc::new(Progress::default()),
            CancellationToken::new(),
            Arc::new(SpeedLimiter::new(0)),
        )
        .await
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);

        let probe_url = format!("{a_base}/probe-redir");
        let remote = probe_with_cookies(&client, &probe_url, &headers, None)
            .await
            .unwrap();
        assert_eq!(remote.size, Some(data.len() as u64));
        assert!(remote.resumable);

        let a_requests = a_log.lock().unwrap().clone();
        let b_requests = b_log.lock().unwrap().clone();
        assert!(!a_requests.is_empty());
        assert!(
            b_requests.iter().any(|h| h.starts_with("get /step1 ")),
            "the redirect chain must pass through B/step1"
        );
        assert!(
            b_requests.iter().any(|h| h.starts_with("get /step2 ")),
            "the redirect chain must pass through B/step2"
        );
        for head in &a_requests {
            for needle in [
                "cookie: session=secret",
                "authorization: bearer secret",
                "proxy-authorization: basic secret",
                "referer: https://origin.example/page",
                "user-agent: swiftdl-header-test",
            ] {
                assert!(head.contains(needle), "origin should get {needle}: {head}");
            }
        }
        for head in &b_requests {
            assert!(
                head.contains("user-agent: swiftdl-header-test"),
                "third party keeps user-agent: {head}"
            );
            for needle in ["cookie:", "authorization:", "referer:"] {
                assert!(
                    !head.contains(needle),
                    "third party must not get {needle}: {head}"
                );
            }
        }
        let _ = std::fs::remove_file(&dest);
    }

    #[tokio::test]
    async fn a_mirror_redirecting_back_to_the_origin_carries_no_credentials() {
        let data: Arc<Vec<u8>> = Arc::new((0..1_500_000u32).map(|i| (i % 251) as u8).collect());
        let (a_base, a_log) = scripted_server({
            let data = data.clone();
            move |head| match request_path(head) {
                "/file" | "/from-mirror" => {
                    std::thread::sleep(Duration::from_millis(30));
                    range_response(head, &data)
                }
                _ => not_found(),
            }
        });
        let (m_base, m_log) = scripted_server({
            let a_base = a_base.clone();
            move |_head| redirect_response(&format!("{a_base}/from-mirror"))
        });
        let dest =
            std::env::temp_dir().join(format!("swiftdl-mirror-back-{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(part_path(&dest));
        let _ = std::fs::remove_file(append_ext(&dest, "swiftdl"));
        let client = build_client().unwrap();
        let req = Request {
            url: format!("{a_base}/file"),
            dest: dest.clone(),
            connections: 2,
            headers: origin_headers(),
            restart: true,
            mirrors: vec![format!("{m_base}/mirror")],
            max_request: None,
        };
        let out = run(
            &client,
            &req,
            Arc::new(Progress::default()),
            CancellationToken::new(),
            Arc::new(SpeedLimiter::new(0)),
        )
        .await
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);

        let a_requests = a_log.lock().unwrap().clone();
        let m_requests = m_log.lock().unwrap().clone();
        let from_mirror: Vec<String> = a_requests
            .iter()
            .filter(|h| h.starts_with("get /from-mirror "))
            .cloned()
            .collect();
        let origin_file: Vec<String> = a_requests
            .iter()
            .filter(|h| h.starts_with("get /file "))
            .cloned()
            .collect();
        assert!(!m_requests.is_empty(), "the mirror must be probed");
        assert!(
            !from_mirror.is_empty(),
            "the mirror redirect must reach the origin"
        );
        let from_mirror_ranges = from_mirror
            .iter()
            .filter(|h| h.contains("range: bytes=") && !h.contains("range: bytes=0-0"))
            .count();
        assert!(
            from_mirror_ranges > 0,
            "the mirror redirect target must carry range segments, not just the probe"
        );
        assert!(!origin_file.is_empty());
        for head in &origin_file {
            assert!(head.contains("cookie: session=secret"), "{head}");
            assert!(head.contains("authorization: bearer secret"), "{head}");
            assert!(head.contains("referer: https://origin.example/page"), "{head}");
        }
        for head in &from_mirror {
            assert!(
                head.contains("user-agent: swiftdl-header-test"),
                "the mirror redirect target keeps user-agent: {head}"
            );
            for needle in [
                "cookie:",
                "authorization:",
                "proxy-authorization:",
                "referer:",
            ] {
                assert!(
                    !head.contains(needle),
                    "the mirror redirect target must not get {needle}: {head}"
                );
            }
        }
        for head in &m_requests {
            assert!(
                head.contains("user-agent: swiftdl-header-test"),
                "the mirror chain keeps user-agent: {head}"
            );
            for needle in [
                "cookie:",
                "authorization:",
                "proxy-authorization:",
                "referer:",
            ] {
                assert!(
                    !head.contains(needle),
                    "the mirror chain must not get {needle}: {head}"
                );
            }
        }
        let _ = std::fs::remove_file(&dest);
    }

    #[tokio::test]
    async fn a_truncated_part_does_not_resume_from_stale_state() {
        let data: Arc<Vec<u8>> = Arc::new((0..200_000u32).map(|i| (i % 251) as u8).collect());
        let (url, _) = recording_server(data.clone(), Duration::ZERO);
        let size = data.len() as u64;
        let client = build_client().unwrap();
        let cases: [(&str, usize); 2] = [("empty", 0), ("wrong-length", data.len() - 1024)];
        for (idx, (label, part_len)) in cases.into_iter().enumerate() {
            let dest = std::env::temp_dir().join(format!(
                "swiftdl-stale-{}-{idx}-{label}.bin",
                std::process::id()
            ));
            let part = part_path(&dest);
            let state_path = append_ext(&dest, "swiftdl");
            let _ = std::fs::remove_file(&dest);
            let _ = std::fs::remove_file(&part);
            let _ = std::fs::remove_file(&state_path);
            std::fs::write(&part, vec![0xABu8; part_len]).unwrap();
            SavedState {
                url: url.clone(),
                size,
                etag: None,
                last_modified: None,
                final_url: Some(url.clone()),
                segments: vec![(size / 2, size)],
            }
            .save(&state_path)
            .unwrap();
            let req = Request {
                url: url.clone(),
                dest: dest.clone(),
                connections: 2,
                headers: Default::default(),
                restart: false,
                mirrors: vec![],
                max_request: None,
            };
            let out = run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            )
            .await
            .unwrap();
            assert_eq!(out, Outcome::Completed);
            assert_eq!(
                std::fs::read(&dest).unwrap(),
                *data,
                "{label}: stale state must not skip bytes missing from a truncated .part"
            );
            let _ = std::fs::remove_file(&dest);
            let _ = std::fs::remove_file(&part);
            let _ = std::fs::remove_file(&state_path);
        }
    }

    #[test]
    fn fresh_part_checks_space_before_touching_old_files() {
        let dest =
            std::env::temp_dir().join(format!("swiftdl-restart-{}.bin", std::process::id()));
        let part = part_path(&dest);
        let state_path = append_ext(&dest, "swiftdl");
        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(&part);
        let _ = std::fs::remove_dir_all(&part);
        let _ = std::fs::remove_file(&state_path);
        let old = b"old partial bytes".to_vec();
        std::fs::write(&part, &old).unwrap();
        let save_state = || {
            SavedState {
                url: "https://example.test/file".into(),
                size: old.len() as u64,
                etag: None,
                last_modified: None,
                final_url: None,
                segments: vec![(4, old.len() as u64)],
            }
            .save(&state_path)
            .unwrap()
        };
        save_state();
        let err = prepare_fresh_part(&part, &state_path, 4096, |_, _| {
            Err(std::io::Error::other("not enough disk space"))
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("not enough disk space"));
        assert_eq!(
            std::fs::read(&part).unwrap(),
            old,
            "a failed space check must leave the old .part intact"
        );
        assert!(
            SavedState::load(&state_path).is_some(),
            "a failed space check must leave the old .swiftdl intact"
        );

        let file = prepare_fresh_part(&part, &state_path, 4096, |_, _| Ok(())).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 4096);
        assert!(
            !state_path.exists(),
            "the old resume state must be removed when the .part is recreated"
        );
        drop(file);

        let _ = std::fs::remove_file(&part);
        std::fs::create_dir_all(&part).unwrap();
        save_state();
        assert!(prepare_fresh_part(&part, &state_path, 4096, |_, _| Ok(())).is_err());
        assert!(
            !state_path.exists(),
            "removing the stale state must happen before opening the fresh .part"
        );
        let _ = std::fs::remove_dir_all(&part);
        let _ = std::fs::remove_file(state_path.with_extension("swiftdl.tmp"));
        let _ = std::fs::remove_file(&state_path);
        let _ = std::fs::remove_file(&dest);
    }

    #[test]
    fn an_undeletable_stale_state_leaves_the_old_part_intact() {
        let dest = std::env::temp_dir().join(format!(
            "swiftdl-undeletable-state-{}.bin",
            std::process::id()
        ));
        let part = part_path(&dest);
        let state_path = append_ext(&dest, "swiftdl");
        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(&part);
        let _ = std::fs::remove_dir_all(&part);
        let _ = std::fs::remove_dir_all(&state_path);
        let old = b"old partial bytes must survive".to_vec();
        std::fs::write(&part, &old).unwrap();
        std::fs::create_dir_all(&state_path).unwrap();
        std::fs::write(state_path.join("keep"), b"x").unwrap();

        assert!(
            prepare_fresh_part(&part, &state_path, 4096, |_, _| Ok(())).is_err(),
            "an undeletable stale state must fail before truncating the .part"
        );
        assert_eq!(
            std::fs::read(&part).unwrap(),
            old,
            "the old .part must be untouched when the stale state cannot be removed"
        );

        let _ = std::fs::remove_dir_all(&state_path);
        let _ = std::fs::remove_file(&part);
        let _ = std::fs::remove_file(&dest);
    }

    #[tokio::test]
    async fn an_invalid_redirect_fails_the_download_without_creating_a_file() {
        let cases = [
            (
                "missing-location",
                "HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ),
            (
                "bad-location",
                "HTTP/1.1 302 Found\r\nLocation: http://[\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ),
        ];
        for (idx, (label, response)) in cases.into_iter().enumerate() {
            let response = response.to_string();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let response = response.clone();
                    std::thread::spawn(move || {
                        let mut s = stream;
                        let mut buf = [0u8; 4096];
                        let n = s.read(&mut buf).unwrap_or(0);
                        let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                        if head.contains("\r\nrange:") {
                            let _ = s.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n",
                            );
                        } else {
                            let _ = s.write_all(response.as_bytes());
                        }
                    });
                }
            });
            let dest = std::env::temp_dir().join(format!(
                "swiftdl-badredir-{}-{idx}-{label}.bin",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&dest);
            let _ = std::fs::remove_file(part_path(&dest));
            let _ = std::fs::remove_file(append_ext(&dest, "swiftdl"));
            let client = build_client().unwrap();
            let req = Request {
                url: format!("http://127.0.0.1:{port}/file.bin"),
                dest: dest.clone(),
                connections: 1,
                headers: Default::default(),
                restart: true,
                mirrors: vec![],
                max_request: None,
            };
            let err = run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            )
            .await
            .unwrap_err();
            let text = format!("{err:#}");
            assert!(
                text.contains("without a valid Location header"),
                "{label}: {text}"
            );
            assert!(!dest.exists(), "{label}: target file must not be created");
            assert!(
                !part_path(&dest).exists(),
                "{label}: .part must not be created"
            );
            let _ = std::fs::remove_file(append_ext(&dest, "swiftdl"));
        }
    }

    #[tokio::test]
    async fn sensitive_headers_only_reach_the_original_origin() {
        let data: Arc<Vec<u8>> = Arc::new((0..1_500_000u32).map(|i| (i % 251) as u8).collect());
        let (origin_url, origin_log) = recording_server(data.clone(), Duration::from_millis(30));
        let (mirror_url, mirror_log) = recording_server(data.clone(), Duration::from_millis(30));
        let dest =
            std::env::temp_dir().join(format!("swiftdl-headers-{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(part_path(&dest));
        let _ = std::fs::remove_file(append_ext(&dest, "swiftdl"));
        let mut headers = header::HeaderMap::new();
        headers.insert(header::COOKIE, "session=secret".parse().unwrap());
        headers.insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
        headers.insert(header::PROXY_AUTHORIZATION, "Basic secret".parse().unwrap());
        headers.insert(header::REFERER, "https://origin.example/page".parse().unwrap());
        headers.insert(header::USER_AGENT, "swiftdl-header-test".parse().unwrap());
        let req = Request {
            url: origin_url,
            dest: dest.clone(),
            connections: 8,
            headers,
            restart: true,
            mirrors: vec![mirror_url],
            max_request: None,
        };
        let client = build_client().unwrap();
        let out = run(
            &client,
            &req,
            Arc::new(Progress::default()),
            CancellationToken::new(),
            Arc::new(SpeedLimiter::new(0)),
        )
        .await
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);

        let origin_requests = origin_log.lock().unwrap().clone();
        let mirror_requests = mirror_log.lock().unwrap().clone();
        assert!(!origin_requests.is_empty());
        for head in &origin_requests {
            for needle in [
                "cookie: session=secret",
                "authorization: bearer secret",
                "referer: https://origin.example/page",
                "user-agent: swiftdl-header-test",
            ] {
                assert!(head.contains(needle), "origin should get {needle}: {head}");
            }
        }
        let mirror_ranges = mirror_requests
            .iter()
            .filter(|h| h.contains("range: bytes=") && !h.contains("range: bytes=0-0"))
            .count();
        assert!(
            mirror_ranges > 0,
            "the mirror must get range requests, not just the probe"
        );
        for head in &mirror_requests {
            assert!(
                head.contains("user-agent: swiftdl-header-test"),
                "the mirror keeps the user agent: {head}"
            );
            for needle in ["cookie:", "authorization:", "referer:"] {
                assert!(!head.contains(needle), "the mirror must not get {needle}: {head}");
            }
        }
        let _ = std::fs::remove_file(&dest);
    }

    #[tokio::test]
    async fn a_failed_save_does_not_turn_a_pause_into_an_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let cancel = server_cancel.clone();
                std::thread::spawn(move || {
                    let mut s = stream;
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    let range = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("range: bytes=")
                                .map(str::to_string)
                        })
                        .unwrap_or_default();
                    if range.trim() == "0-0" {
                        let _ = s.write_all(
                            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/1000\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx",
                        );
                    } else {
                        cancel.cancel();
                        std::thread::sleep(Duration::from_millis(100));
                    }
                });
            }
        });
        let dest = std::env::temp_dir().join(format!(
            "swiftdl-savefail-pause-{}.bin",
            std::process::id()
        ));
        let state_path = append_ext(&dest, "swiftdl");
        let tmp_path = state_path.with_extension("swiftdl.tmp");
        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(part_path(&dest));
        let _ = std::fs::remove_file(&state_path);
        let _ = std::fs::remove_dir_all(&state_path);
        let _ = std::fs::remove_file(&tmp_path);
        let _ = std::fs::remove_dir_all(&tmp_path);
        // `SavedState::save` writes `path.with_extension("swiftdl.tmp")` first;
        // a directory there makes saving fail without blocking the fresh start.
        std::fs::create_dir_all(&tmp_path).unwrap();

        let client = build_client().unwrap();
        let req = Request {
            url: format!("http://127.0.0.1:{port}/file.bin"),
            dest: dest.clone(),
            connections: 1,
            headers: Default::default(),
            restart: true,
            mirrors: vec![],
            max_request: None,
        };
        let out = run(
            &client,
            &req,
            Arc::new(Progress::default()),
            cancel,
            Arc::new(SpeedLimiter::new(0)),
        )
        .await
        .unwrap();
        assert_eq!(out, Outcome::Paused);

        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(part_path(&dest));
        let _ = std::fs::remove_file(&state_path);
        let _ = std::fs::remove_dir_all(&state_path);
        let _ = std::fs::remove_dir_all(&tmp_path);
    }

    #[test]
    fn a_failed_save_does_not_hide_the_download_error() {
        let dest =
            std::env::temp_dir().join(format!("swiftdl-savefail-err-{}.bin", std::process::id()));
        let state_path = append_ext(&dest, "swiftdl");
        let _ = std::fs::remove_dir_all(&state_path);
        std::fs::create_dir_all(&state_path).unwrap();
        let part = part_path(&dest);
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&part)
            .unwrap();
        let save = || {
            SavedState {
                url: "https://example.test/file".into(),
                size: 10,
                etag: None,
                last_modified: None,
                final_url: None,
                segments: vec![(0, 10)],
            }
            .save(&state_path)
        };
        assert!(save().is_err(), "the directory blocks SavedState::save");
        let err = finish_segmented(
            Err(anyhow::anyhow!("server returned 500")),
            10,
            &file,
            &save,
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("server returned 500"),
            "the original error must survive: {text}"
        );
        assert!(
            text.contains("could not save progress either"),
            "the save failure must be reported too: {text}"
        );
        drop(file);
        let _ = std::fs::remove_file(&part);
        let _ = std::fs::remove_file(state_path.with_extension("swiftdl.tmp"));
        let _ = std::fs::remove_dir_all(&state_path);
    }

    fn batch2_dest(name: &str) -> PathBuf {
        let dest = std::env::temp_dir().join(format!(
            "swiftdl-batch2-{name}-{}.bin",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(part_path(&dest));
        let _ = std::fs::remove_file(append_ext(&dest, "swiftdl"));
        dest
    }

    fn batch2_cleanup(dest: &Path) {
        let _ = std::fs::remove_file(dest);
        let _ = std::fs::remove_file(part_path(dest));
        let _ = std::fs::remove_file(append_ext(dest, "swiftdl"));
    }

    fn batch2_request(url: String, dest: PathBuf, connections: usize) -> Request {
        Request {
            url,
            dest,
            connections,
            headers: Default::default(),
            restart: true,
            mirrors: vec![],
            max_request: None,
        }
    }

    #[test]
    fn content_range_must_match_the_requested_part_and_total() {
        assert!(valid_content_range("bytes 0-99/100", 0, 100, 100));
        assert!(valid_content_range("BYTES 5-9/10", 5, 10, 10));
        assert!(valid_content_range("bytes 0-0/1", 0, 1, 1));
        assert!(!valid_content_range("bytes 1-99/100", 0, 100, 100));
        assert!(!valid_content_range("bytes 0-98/100", 0, 100, 100));
        assert!(!valid_content_range("bytes 0-100/100", 0, 100, 100));
        assert!(!valid_content_range("bytes 0-99/101", 0, 100, 100));
        assert!(!valid_content_range("bytes 0-99", 0, 100, 100));
        assert!(!valid_content_range("bytes */100", 0, 100, 100));
        assert!(!valid_content_range("chunks 0-99/100", 0, 100, 100));
        assert!(!valid_content_range("bytes 0-99/100 extra", 0, 100, 100));
        assert!(!valid_content_range("bytes a-b/c", 0, 100, 100));
        assert!(!valid_content_range("bytes 0-99/100/1", 0, 100, 100));
        assert!(!valid_content_range("bytes 0-99/100", 0, 0, 100));
        assert!(!valid_content_range("", 0, 100, 100));
    }

    #[tokio::test]
    async fn never_asks_for_more_than_allowed_at_once() {
        let data: Arc<Vec<u8>> = Arc::new((0..300_000u32).map(|i| (i % 251) as u8).collect());
        let (url, log) = recording_server(data.clone(), Duration::ZERO);
        let dest = batch2_dest("max-request");
        let req = Request {
            max_request: Some(64 * 1024),
            ..batch2_request(url, dest.clone(), 1)
        };
        let client = build_client().unwrap();
        let out = run(
            &client,
            &req,
            Arc::new(Progress::default()),
            CancellationToken::new(),
            Arc::new(SpeedLimiter::new(0)),
        )
        .await
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        let ranges: Vec<(usize, usize)> = log
            .lock()
            .unwrap()
            .iter()
            .filter_map(|h| request_range(h))
            .filter(|r| *r != (0, 0))
            .collect();
        assert!(ranges.len() >= 5, "expected several capped parts, got {ranges:?}");
        for &(a, b) in &ranges {
            assert!(b >= a);
            assert!(
                b - a + 1 <= 64 * 1024,
                "range {a}-{b} exceeded max_request"
            );
        }
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn tiny_max_request_does_not_degenerate_to_one_byte_requests() {
        let data: Arc<Vec<u8>> = Arc::new((0..200_000u32).map(|i| (i % 251) as u8).collect());
        let client = build_client().unwrap();
        for small in [Some(0), Some(1), Some(64 * 1024 - 1)] {
            let (url, log) = recording_server(data.clone(), Duration::ZERO);
            let dest = batch2_dest(&format!(
                "small-max-request-{}",
                small.unwrap_or(0)
            ));
            let req = Request {
                max_request: small,
                ..batch2_request(url, dest.clone(), 1)
            };
            let out = run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            )
            .await
            .unwrap();
            assert_eq!(out, Outcome::Completed);
            assert_eq!(std::fs::read(&dest).unwrap(), *data);
            let ranges: Vec<(usize, usize)> = log
                .lock()
                .unwrap()
                .iter()
                .filter_map(|h| request_range(h))
                .filter(|r| *r != (0, 0))
                .collect();
            assert_eq!(
                ranges.len(),
                1,
                "max_request {small:?} must not split the request: {ranges:?}"
            );
            assert_eq!(ranges[0], (0, data.len() - 1));
            batch2_cleanup(&dest);
        }
    }

    #[tokio::test]
    async fn a_throttled_connection_respects_retry_after_while_others_finish() {
        let data: Arc<Vec<u8>> = Arc::new((0..1_500_000u32).map(|i| (i % 251) as u8).collect());
        let failures = Arc::new(AtomicUsize::new(0));
        let count = failures.clone();
        let data_for_server = data.clone();
        let (base, _log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) | None => range_response(head, &data_for_server),
            Some((a, _)) if a == 0 => {
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                } else {
                    range_response(head, &data_for_server)
                }
            }
            _ => range_response(head, &data_for_server),
        });
        let dest = batch2_dest("retry-after");
        let req = batch2_request(format!("{base}/file.bin"), dest.clone(), 2);
        let client = build_client().unwrap();
        let started = Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(8),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("a single 503 must not stall the download")
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        assert!(failures.load(Ordering::SeqCst) >= 1);
        assert!(started.elapsed() < Duration::from_secs(5));
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn retry_after_pauses_the_only_connection() {
        let data: Arc<Vec<u8>> = Arc::new((0..100_000u32).map(|i| (i % 251) as u8).collect());
        let failures = Arc::new(AtomicUsize::new(0));
        let count = failures.clone();
        let data_for_server = data.clone();
        let (base, _log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) | None => range_response(head, &data_for_server),
            Some((a, _)) if a == 0 => {
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                } else {
                    range_response(head, &data_for_server)
                }
            }
            _ => range_response(head, &data_for_server),
        });
        let dest = batch2_dest("retry-after-only");
        let req = batch2_request(format!("{base}/file.bin"), dest.clone(), 1);
        let client = build_client().unwrap();
        let started = Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(6),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("a 429 must be retried after its pause")
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        assert!(failures.load(Ordering::SeqCst) >= 1);
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "Retry-After: 1 should be respected"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn a_slow_tail_piece_is_raced_by_an_idle_connection() {
        let data: Arc<Vec<u8>> = Arc::new((0..1_500_000u32).map(|i| (i % 251) as u8).collect());
        let slow_requests = Arc::new(AtomicUsize::new(0));
        let seen = slow_requests.clone();
        let data_for_server = data.clone();
        let (base, _log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) | None => range_response(head, &data_for_server),
            Some((a, _)) if a < 750_000 => {
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    std::thread::sleep(Duration::from_secs(5));
                    return Vec::new();
                }
                range_response(head, &data_for_server)
            }
            _ => range_response(head, &data_for_server),
        });
        let dest = batch2_dest("tail-race");
        let req = batch2_request(format!("{base}/file.bin"), dest.clone(), 2);
        let client = build_client().unwrap();
        let started = Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(6),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("an idle connection must race the slow tail")
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        assert!(
            slow_requests.load(Ordering::SeqCst) >= 2,
            "a second connection must race the slow tail"
        );
        assert!(started.elapsed() >= Duration::from_millis(900));
        assert!(started.elapsed() < Duration::from_secs(5));
        batch2_cleanup(&dest);
    }

    fn streaming_slow_server(data: Arc<Vec<u8>>, slow_attempts: Arc<AtomicUsize>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let data = data.clone();
                let slow_attempts = slow_attempts.clone();
                std::thread::spawn(move || {
                    let mut s = stream;
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    let (a, b) = request_range(&head).unwrap_or((0, 0));
                    let mid = data.len() / 2;
                    let end = b.min(data.len() - 1);
                    let body = &data[a.min(end)..=end];
                    let head_text = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        body.len()
                    );
                    if a == 0 && b == 0 {
                        let _ = s.write_all(head_text.as_bytes());
                        let _ = s.write_all(body);
                        return;
                    }
                    if a < mid && slow_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        let _ = s.write_all(head_text.as_bytes());
                        let _ = s.flush();
                        let _ = s.write_all(&body[..1.min(body.len())]);
                        let _ = s.flush();
                        std::thread::sleep(Duration::from_secs(6));
                        return;
                    }
                    if a < mid {
                        let _ = s.write_all(head_text.as_bytes());
                        let _ = s.write_all(body);
                        return;
                    }
                    let _ = s.write_all(head_text.as_bytes());
                    let _ = s.flush();
                    for chunk in body.chunks(125 * 1024) {
                        let _ = s.write_all(chunk);
                        let _ = s.flush();
                        std::thread::sleep(Duration::from_millis(400));
                    }
                });
            }
        });
        format!("http://127.0.0.1:{port}/file.bin")
    }

    #[tokio::test]
    async fn a_crawling_connection_is_replaced() {
        let data: Arc<Vec<u8>> = Arc::new((0..1_500_000u32).map(|i| (i % 251) as u8).collect());
        let slow_attempts = Arc::new(AtomicUsize::new(0));
        let url = streaming_slow_server(data.clone(), slow_attempts.clone());
        let dest = batch2_dest("replace-crawling");
        let req = batch2_request(url, dest.clone(), 2);
        let client = build_client().unwrap();
        let started = Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(8),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("a crawling connection must be replaced instead of stalling")
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        assert!(
            slow_attempts.load(Ordering::SeqCst) >= 2,
            "the slow connection must reconnect"
        );
        assert!(started.elapsed() < Duration::from_secs(6));
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn a_permanent_client_error_on_the_only_source_fails_fast() {
        let data: Arc<Vec<u8>> = Arc::new((0..100_000u32).map(|i| (i % 251) as u8).collect());
        let client = build_client().unwrap();
        for code in [403u16, 404u16] {
            let attempts = Arc::new(AtomicUsize::new(0));
            let seen = attempts.clone();
            let data_for_server = data.clone();
            let (base, _log) = scripted_server(move |head| match request_range(head) {
                Some((0, 0)) | None => range_response(head, &data_for_server),
                Some(_) => {
                    seen.fetch_add(1, Ordering::SeqCst);
                    format!(
                        "HTTP/1.1 {code} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .into_bytes()
                }
            });
            let dest = batch2_dest(&format!("permanent-{code}"));
            let req = batch2_request(format!("{base}/file.bin"), dest.clone(), 2);
            let started = Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                run(
                    &client,
                    &req,
                    Arc::new(Progress::default()),
                    CancellationToken::new(),
                    Arc::new(SpeedLimiter::new(0)),
                ),
            )
            .await
            .expect("a permanent client error must fail instead of backing off");
            let err = result.unwrap_err();
            let text = format!("{err:#}");
            assert!(
                text.contains(&code.to_string()),
                "the error should mention {code}: {text}"
            );
            assert!(started.elapsed() < Duration::from_secs(2));
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                1,
                "a permanent error on the only source must not be retried"
            );
            batch2_cleanup(&dest);
        }
    }

    fn batch2_test_shared(
        name: &str,
        size: u64,
        segments: Vec<Arc<Segment>>,
        connections: usize,
    ) -> (Shared, PathBuf) {
        let path = batch2_dest(name);
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(size).unwrap();
        let slots = segments
            .into_iter()
            .map(|seg| Slot { seg, active: 0 })
            .collect();
        let shared = Shared {
            client: build_client().unwrap(),
            urls: Mutex::new(vec![DownloadSource {
                url: "http://127.0.0.1/file".into(),
                send_credentials: false,
                retry_at: None,
                dead: false,
            }]),
            headers: header::HeaderMap::new(),
            scoped_cookies: None,
            if_range_etag: None,
            expected_etag: None,
            trusted: [None],
            file,
            size,
            table: Mutex::new(Table { slots }),
            progress: Arc::new(Progress::default()),
            limiter: Arc::new(SpeedLimiter::new(0)),
            pace: Pace::default(),
            last_data_by: Mutex::new(vec![None; connections.max(1)]),
            capped: AtomicBool::new(false),
            complete: CancellationToken::new(),
            pending_mirrors: AtomicUsize::new(0),
            mirror_signal: Arc::new(Notify::new()),
            max_request: u64::MAX,
        };
        (shared, path)
    }

    #[tokio::test]
    async fn claim_and_release_keep_active_counts_exact() {
        let seg = Arc::new(Segment::new(0, 10));
        let (shared, path) = batch2_test_shared("claim-cycle", 10, vec![seg.clone()], 2);
        let guard = shared.claim().expect("an inactive segment can be claimed");
        assert!(Arc::ptr_eq(guard.segment(), &seg));
        assert_eq!(shared.table.lock().unwrap().slots[0].active, 1);
        drop(guard);
        assert_eq!(shared.table.lock().unwrap().slots[0].active, 0);
        let guard = shared.claim().expect("a released segment can be claimed again");
        assert_eq!(shared.table.lock().unwrap().slots[0].active, 1);
        drop(guard);
        assert_eq!(shared.table.lock().unwrap().slots[0].active, 0);
        drop(shared);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn racing_claims_never_exceed_two_and_release_cleanly() {
        let seg = Arc::new(Segment::new(0, 10));
        let (shared, path) = batch2_test_shared("claim-race", 10, vec![seg.clone()], 3);
        let first = shared.claim().expect("the first connection claims the piece");
        let second = shared.claim().expect("a second connection may race the same piece");
        assert!(Arc::ptr_eq(first.segment(), second.segment()));
        assert_eq!(shared.table.lock().unwrap().slots[0].active, 2);
        assert!(
            shared.claim().is_none(),
            "a piece must never have more than two connections"
        );
        assert_eq!(shared.table.lock().unwrap().slots[0].active, 2);
        drop(first);
        assert_eq!(shared.table.lock().unwrap().slots[0].active, 1);
        drop(second);
        assert_eq!(shared.table.lock().unwrap().slots[0].active, 0);
        let again = shared.claim().expect("a piece can be reclaimed after both fail");
        assert_eq!(shared.table.lock().unwrap().slots[0].active, 1);
        drop(again);
        assert_eq!(shared.table.lock().unwrap().slots[0].active, 0);
        drop(shared);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn fetch_part_rejects_unexpected_length_and_extra_bytes() {
        let data: Arc<Vec<u8>> = Arc::new((0..200_000u32).map(|i| (i % 251) as u8).collect());
        for chunked in [false, true] {
            let data_for_server = data.clone();
            let (base, _log) = scripted_server(move |_head| {
                let body = &data_for_server[..70_000];
                if chunked {
                    let mut out = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/200000\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                        body.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(body);
                    out.extend_from_slice(b"\r\n0\r\n\r\n");
                    out
                } else {
                    let mut out = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/200000\r\nContent-Length: 70000\r\nConnection: close\r\n\r\n".to_vec();
                    out.extend_from_slice(body);
                    out
                }
            });
            let (shared, path) = batch2_test_shared(
                &format!("s2-direct-{chunked}"),
                200_000,
                vec![Arc::new(Segment::new(0, 65536))],
                1,
            );
            let url = format!("{base}/file.bin");
            shared.urls.lock().unwrap()[0].url = url;
            let source = shared.urls.lock().unwrap()[0].clone();
            let conn = shared.pace.open(0, Arc::new(Segment::new(0, 65536)));
            let err = fetch_part(&shared, &source, &conn, 0, 65536).await.unwrap_err();
            let text = format!("{err:#}");
            if chunked {
                assert!(
                    text.contains("more bytes than the requested range"),
                    "{text}"
                );
            } else {
                assert!(text.contains("unexpected byte range length"), "{text}");
            }
            drop(conn);
            drop(shared);
            let _ = std::fs::remove_file(&path);
        }
    }

    #[tokio::test]
    async fn run_rejects_an_overlong_range_body_instead_of_writing_it() {
        let data: Arc<Vec<u8>> = Arc::new((0..200_000u32).map(|i| (i % 251) as u8).collect());
        let malformed = Arc::new(AtomicUsize::new(0));
        let count = malformed.clone();
        let seen_ranges = Arc::new(StdMutex::new(Vec::new()));
        let ranges_log = seen_ranges.clone();
        let data_for_server = data.clone();
        let (base, _log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) | None => range_response(head, &data_for_server),
            Some((a, b)) => {
                ranges_log.lock().unwrap().push((a, b));
                if a == 0 && b == 65_535 && count.fetch_add(1, Ordering::SeqCst) == 0 {
                    let body = &data_for_server[..70_000];
                    let mut out = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/200000\r\nContent-Length: 70000\r\nConnection: close\r\n\r\n".to_vec();
                    out.extend_from_slice(body);
                    out
                } else if a == 0 {
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_vec()
                } else {
                    range_response(head, &data_for_server)
                }
            }
        });
        let dest = batch2_dest("overlong-range-body");
        let req = Request {
            max_request: Some(64 * 1024),
            ..batch2_request(format!("{base}/file.bin"), dest.clone(), 1)
        };
        let client = build_client().unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("an overlong body must fail instead of hanging")
        .unwrap_err();
        assert!(format!("{result:#}").contains("403"), "{result:#}");
        let ranges = seen_ranges.lock().unwrap().clone();
        assert!(
            ranges.len() >= 2,
            "the rejected body must be retried from the same start: {ranges:?}"
        );
        assert!(
            ranges.iter().all(|&(a, _)| a == 0),
            "no bytes from the overlong body may be kept: {ranges:?}"
        );
        assert!(malformed.load(Ordering::SeqCst) >= 1);
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn retry_after_cools_the_source_for_other_workers() {
        let data: Arc<Vec<u8>> = Arc::new((0..100_000u32).map(|i| (i % 251) as u8).collect());
        let times = Arc::new(StdMutex::new(Vec::<Instant>::new()));
        let logged = times.clone();
        let first = Arc::new(AtomicUsize::new(0));
        let count = first.clone();
        let data_for_server = data.clone();
        let (base, _log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) | None => range_response(head, &data_for_server),
            Some(_) => {
                logged.lock().unwrap().push(Instant::now());
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                } else {
                    range_response(head, &data_for_server)
                }
            }
        });
        let dest = batch2_dest("retry-after-cooldown");
        let req = batch2_request(format!("{base}/file.bin"), dest.clone(), 2);
        let client = build_client().unwrap();
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("the retry must finish after the cooldown")
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        let times = times.lock().unwrap().clone();
        assert!(times.len() >= 2, "expected a retry request: {times:?}");
        let gap = times[1].duration_since(times[0]);
        assert!(gap >= Duration::from_millis(900), "the retry came too early: {gap:?}");
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn max_request_chunks_respect_another_workers_cooldown() {
        let data: Arc<Vec<u8>> = Arc::new((0..1_500_000u32).map(|i| (i % 251) as u8).collect());
        let times = Arc::new(StdMutex::new(Vec::<Instant>::new()));
        let logged = times.clone();
        let cooled_at = Arc::new(StdMutex::new(None));
        let cooled_log = cooled_at.clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let data_for_server = data.clone();
        let (base, _log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) | None => range_response(head, &data_for_server),
            Some(_) => {
                logged.lock().unwrap().push(Instant::now());
                let n = count.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    std::thread::sleep(Duration::from_millis(150));
                    *cooled_log.lock().unwrap() = Some(Instant::now());
                    b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                } else {
                    if n == 1 {
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    range_response(head, &data_for_server)
                }
            }
        });
        let dest = batch2_dest("chunk-cooldown");
        let req = Request {
            max_request: Some(64 * 1024),
            ..batch2_request(format!("{base}/file.bin"), dest.clone(), 2)
        };
        let client = build_client().unwrap();
        let out = tokio::time::timeout(
            Duration::from_secs(7),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("the download must finish after the cooldown")
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        let cooled = cooled_at
            .lock()
            .unwrap()
            .expect("the first range request must hit the 429");
        let times = times.lock().unwrap().clone();
        let late: Vec<_> = times
            .into_iter()
            .filter(|t| *t > cooled + Duration::from_millis(100))
            .collect();
        assert!(
            !late.is_empty(),
            "the download must continue after the cooldown"
        );
        for t in late {
            let waited = t.duration_since(cooled);
            assert!(
                waited >= Duration::from_millis(900),
                "a chunk was requested during the Retry-After cooldown: {waited:?}"
            );
        }
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn own_progress_does_not_hide_a_permanent_error() {
        let data: Arc<Vec<u8>> = Arc::new((0..200_000u32).map(|i| (i % 251) as u8).collect());
        let blocked = Arc::new(AtomicUsize::new(0));
        let hits = blocked.clone();
        let data_for_server = data.clone();
        let (base, _log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) | None => range_response(head, &data_for_server),
            Some((a, _)) if a == 65_536 => {
                hits.fetch_add(1, Ordering::SeqCst);
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
            Some(_) => range_response(head, &data_for_server),
        });
        let dest = batch2_dest("own-progress-permanent-error");
        let req = Request {
            max_request: Some(64 * 1024),
            ..batch2_request(format!("{base}/file.bin"), dest.clone(), 1)
        };
        let client = build_client().unwrap();
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("a permanent error after progress must fail fast")
        .unwrap_err();
        assert!(format!("{result:#}").contains("403"), "{result:#}");
        assert_eq!(
            blocked.load(Ordering::SeqCst),
            1,
            "the 403 must not be retried"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn a_slow_mirror_joining_after_mirror_wait_saves_the_download() {
        let data: Arc<Vec<u8>> = Arc::new((0..100_000u32).map(|i| (i % 251) as u8).collect());
        let main_hits = Arc::new(AtomicUsize::new(0));
        let main_seen = main_hits.clone();
        let data_main = data.clone();
        let (main_base, _main_log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) | None => range_response(head, &data_main),
            Some(_) => {
                main_seen.fetch_add(1, Ordering::SeqCst);
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        });
        let mirror_hits = Arc::new(AtomicUsize::new(0));
        let mirror_seen = mirror_hits.clone();
        let data_mirror = data.clone();
        let (mirror_base, _mirror_log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) => {
                std::thread::sleep(Duration::from_millis(4200));
                range_response(head, &data_mirror)
            }
            None => range_response(head, &data_mirror),
            Some(_) => {
                mirror_seen.fetch_add(1, Ordering::SeqCst);
                range_response(head, &data_mirror)
            }
        });
        let dest = batch2_dest("late-mirror");
        let mut req = batch2_request(format!("{main_base}/file.bin"), dest.clone(), 1);
        req.mirrors = vec![format!("{mirror_base}/file.bin")];
        let client = build_client().unwrap();
        let started = Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(8),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("the download must wait for the slow mirror to join")
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        assert!(main_hits.load(Ordering::SeqCst) >= 1, "the main source was tried first");
        assert!(
            mirror_hits.load(Ordering::SeqCst) >= 1,
            "the slow mirror had to carry the download"
        );
        assert!(started.elapsed() >= Duration::from_millis(4000));
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn a_failed_slow_mirror_ends_the_download_quickly() {
        let data: Arc<Vec<u8>> = Arc::new((0..100_000u32).map(|i| (i % 251) as u8).collect());
        let main_hits = Arc::new(AtomicUsize::new(0));
        let main_seen = main_hits.clone();
        let data_main = data.clone();
        let (main_base, _main_log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) | None => range_response(head, &data_main),
            Some(_) => {
                main_seen.fetch_add(1, Ordering::SeqCst);
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        });
        let failed_at = Arc::new(StdMutex::new(None));
        let stamp = failed_at.clone();
        let (mirror_base, _mirror_log) = scripted_server(move |_head| {
            std::thread::sleep(Duration::from_millis(2200));
            *stamp.lock().unwrap() = Some(Instant::now());
            not_found()
        });
        let dest = batch2_dest("failed-slow-mirror");
        let mut req = batch2_request(format!("{main_base}/file.bin"), dest.clone(), 1);
        req.mirrors = vec![format!("{mirror_base}/file.bin")];
        let client = build_client().unwrap();
        let started = Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("the download must fail after the slow mirror fails instead of hanging")
        .unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
        let mirror_failed = failed_at
            .lock()
            .unwrap()
            .expect("the mirror probe must have failed");
        let ended = Instant::now();
        assert!(
            ended.duration_since(mirror_failed) < Duration::from_secs(1),
            "the download waited too long after the mirror failed: {:?}",
            ended.duration_since(mirror_failed)
        );
        assert!(started.elapsed() < Duration::from_secs(4));
        assert!(main_hits.load(Ordering::SeqCst) >= 1);
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn a_long_retry_after_fails_fast_after_earlier_worker_progress() {
        let data: Arc<Vec<u8>> = Arc::new((0..1_500_000u32).map(|i| (i % 251) as u8).collect());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let data_for_server = data.clone();
        let (base, _log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) | None => range_response(head, &data_for_server),
            Some(_) => {
                let n = count.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_vec()
                } else if n == 1 {
                    range_response(head, &data_for_server)
                } else {
                    b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_vec()
                }
            }
        });
        let dest = batch2_dest("long-retry-after");
        let req = Request {
            max_request: Some(64 * 1024),
            ..batch2_request(format!("{base}/file.bin"), dest.clone(), 2)
        };
        let client = build_client().unwrap();
        let started = Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(3),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("a long Retry-After must fail fast instead of stalling")
        .unwrap_err();
        assert!(format!("{err:#}").contains("429"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(requests.load(Ordering::SeqCst) >= 2);
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn fast_mirror_failure_waits_for_slow_mirror_instead_of_spending_retries() {
        let data: Arc<Vec<u8>> = Arc::new((0..100_000u32).map(|i| (i % 251) as u8).collect());
        let main_hits = Arc::new(AtomicUsize::new(0));
        let main_seen = main_hits.clone();
        let data_main = data.clone();
        let (main_base, _main_log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) | None => range_response(head, &data_main),
            Some(_) => {
                main_seen.fetch_add(1, Ordering::SeqCst);
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        });
        let fast_hits = Arc::new(AtomicUsize::new(0));
        let fast_seen = fast_hits.clone();
        let data_fast = data.clone();
        let (fast_base, _fast_log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) | None => range_response(head, &data_fast),
            Some(_) => {
                fast_seen.fetch_add(1, Ordering::SeqCst);
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        });
        let slow_hits = Arc::new(AtomicUsize::new(0));
        let slow_seen = slow_hits.clone();
        let data_slow = data.clone();
        let (slow_base, _slow_log) = scripted_server(move |head| match request_range(head) {
            Some((0, 0)) => {
                std::thread::sleep(Duration::from_millis(1800));
                range_response(head, &data_slow)
            }
            None => range_response(head, &data_slow),
            Some(_) => {
                slow_seen.fetch_add(1, Ordering::SeqCst);
                range_response(head, &data_slow)
            }
        });
        let dest = batch2_dest("multi-mirror-slow");
        let mut req = batch2_request(format!("{main_base}/file.bin"), dest.clone(), 1);
        req.mirrors = vec![
            format!("{fast_base}/file.bin"),
            format!("{slow_base}/file.bin"),
        ];
        let client = build_client().unwrap();
        let started = Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(6),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("the download must wait for the slow second mirror")
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        assert!(main_hits.load(Ordering::SeqCst) >= 1);
        assert!(fast_hits.load(Ordering::SeqCst) >= 1);
        assert!(slow_hits.load(Ordering::SeqCst) >= 1);
        assert!(started.elapsed() >= Duration::from_millis(1700));
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn cooldown_is_capped_and_matches_the_same_origin() {
        let seg = Arc::new(Segment::new(0, 10));
        let (shared, path) = batch2_test_shared("cooldown-origin", 10, vec![seg], 1);
        {
            let mut urls = shared.urls.lock().unwrap();
            urls[0].url = "http://127.0.0.1:1111/a".into();
            urls.push(DownloadSource {
                url: "http://127.0.0.1:1111/other".into(),
                send_credentials: false,
                retry_at: None,
                dead: false,
            });
            urls.push(DownloadSource {
                url: "http://127.0.0.1:2222/other".into(),
                send_credentials: false,
                retry_at: None,
                dead: false,
            });
        }
        let before = Instant::now();
        shared.cool_source("http://127.0.0.1:1111/a", Duration::from_secs(3600));
        {
            let urls = shared.urls.lock().unwrap();
            for source in &urls[..2] {
                let deadline = source.retry_at.expect("same-origin sources must be cooled");
                assert!(deadline.duration_since(before) <= LONGEST_PAUSE + Duration::from_secs(1));
            }
            assert!(urls[2].retry_at.is_none(), "other origins must not be cooled");
        }
        assert!(shared.source_is_cooling("http://127.0.0.1:1111/any-path"));
        assert!(!shared.source_is_cooling("http://127.0.0.1:2222/other"));
        drop(shared);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn run_with_remote_returns_the_used_remote_file() {
        let data: Arc<Vec<u8>> = Arc::new((0..100_000u32).map(|i| (i % 251) as u8).collect());
        let data_for_server = data.clone();
        let (base, _log) = scripted_server(move |head| range_response(head, &data_for_server));
        let dest = batch2_dest("run-with-remote");
        let url = format!("{base}/file.bin");
        let req = batch2_request(url.clone(), dest.clone(), 1);
        let client = build_client().unwrap();
        let (out, remote) = run_with_remote(
            &client,
            &req,
            Arc::new(Progress::default()),
            CancellationToken::new(),
            Arc::new(SpeedLimiter::new(0)),
        )
        .await
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        let remote = remote.expect("the probed remote file must be returned");
        assert_eq!(remote.url, url);
        assert_eq!(remote.size, Some(data.len() as u64));
        assert!(remote.resumable);
        batch2_cleanup(&dest);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_part_and_state_are_refused_without_touching_targets() {
        use std::os::unix::fs::symlink;
        let data: Arc<Vec<u8>> = Arc::new((0..100_000u32).map(|i| (i % 251) as u8).collect());
        let data_for_server = data.clone();
        let (base, _log) = scripted_server(move |head| range_response(head, &data_for_server));
        let client = build_client().unwrap();
        for case in ["part", "state", "both"] {
            let dest = batch2_dest(&format!("symlink-{case}"));
            batch2_cleanup(&dest);
            let part = part_path(&dest);
            let state_path = append_ext(&dest, "swiftdl");
            let _ = std::fs::remove_file(&part);
            let _ = std::fs::remove_file(&state_path);
            let part_target = std::env::temp_dir().join(format!(
                "swiftdl-protected-part-{}-{case}",
                std::process::id()
            ));
            let state_target = std::env::temp_dir().join(format!(
                "swiftdl-protected-state-{}-{case}",
                std::process::id()
            ));
            let protected = vec![0x5Au8; data.len()];
            std::fs::write(&part_target, &protected).unwrap();
            std::fs::write(&state_target, &protected).unwrap();
            if case == "part" || case == "both" {
                symlink(&part_target, &part).unwrap();
            }
            if case == "state" || case == "both" {
                symlink(&state_target, &state_path).unwrap();
            }
            let mut req = batch2_request(format!("{base}/file.bin"), dest.clone(), 1);
            req.restart = false;
            let result = run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            )
            .await;
            assert!(result.is_err(), "{case}: symlinked files must be refused");
            assert_eq!(
                std::fs::read(&part_target).unwrap(),
                protected,
                "{case}: the .part target must be untouched"
            );
            assert_eq!(
                std::fs::read(&state_target).unwrap(),
                protected,
                "{case}: the .swiftdl target must be untouched"
            );
            let _ = std::fs::remove_file(&part);
            let _ = std::fs::remove_file(&state_path);
            let _ = std::fs::remove_file(&part_target);
            let _ = std::fs::remove_file(&state_target);
            batch2_cleanup(&dest);
        }
    }

    #[tokio::test]
    async fn a_late_same_origin_mirror_inherits_the_main_cooldown() {
        let data: Arc<Vec<u8>> = Arc::new((0..1_500_000u32).map(|i| (i % 251) as u8).collect());
        let main_429_at = Arc::new(StdMutex::new(None));
        let main_429_log = main_429_at.clone();
        let mirror_times = Arc::new(StdMutex::new(Vec::<Instant>::new()));
        let mirror_log = mirror_times.clone();
        let main_a_hits = Arc::new(AtomicUsize::new(0));
        let main_a_count = main_a_hits.clone();
        let slow_b_done = Arc::new(AtomicUsize::new(0));
        let slow_b_flag = slow_b_done.clone();
        let data_for_server = data.clone();
        let (base, _log) = scripted_server(move |head| {
            let path = request_path(head);
            match request_range(head) {
                Some((0, 0)) | None => {
                    if path == "/mirror" {
                        std::thread::sleep(Duration::from_millis(1800));
                    }
                    range_response(head, &data_for_server)
                }
                Some(_) if path == "/mirror" => {
                    mirror_log.lock().unwrap().push(Instant::now());
                    range_response(head, &data_for_server)
                }
                Some((a, _)) if path == "/file" && a == 0 => {
                    if main_a_count.fetch_add(1, Ordering::SeqCst) == 0 {
                        *main_429_log.lock().unwrap() = Some(Instant::now());
                        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    } else {
                        range_response(head, &data_for_server)
                    }
                }
                Some((a, _)) if path == "/file" && a >= 750_000 => {
                    if slow_b_flag.fetch_add(1, Ordering::SeqCst) == 0 {
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    range_response(head, &data_for_server)
                }
                _ => range_response(head, &data_for_server),
            }
        });
        let dest = batch2_dest("late-same-origin-mirror");
        let mut req = batch2_request(format!("{base}/file"), dest.clone(), 2);
        req.mirrors = vec![format!("{base}/mirror")];
        req.max_request = Some(64 * 1024);
        let client = build_client().unwrap();
        let out = tokio::time::timeout(
            Duration::from_secs(8),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("a late same-origin mirror must not busy-loop while the origin is cooling")
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        let main_429 = main_429_at
            .lock()
            .unwrap()
            .expect("the main source must have answered 429");
        let mirror_times = mirror_times.lock().unwrap().clone();
        assert!(!mirror_times.is_empty(), "the slow mirror must be used");
        for t in mirror_times {
            assert!(
                t.duration_since(main_429) >= Duration::from_millis(1500),
                "the mirror was requested before the inherited cooldown expired: {:?}",
                t.duration_since(main_429)
            );
        }
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn a_long_retry_after_ignores_progress_from_the_previous_backoff() {
        let data: Arc<Vec<u8>> = Arc::new((0..1_500_000u32).map(|i| (i % 251) as u8).collect());
        let a_hits = Arc::new(AtomicUsize::new(0));
        let b_hits = Arc::new(AtomicUsize::new(0));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        {
            let data = data.clone();
            let a_hits = a_hits.clone();
            let b_hits = b_hits.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let data = data.clone();
                    let a_hits = a_hits.clone();
                    let b_hits = b_hits.clone();
                    std::thread::spawn(move || {
                        let mut s = stream;
                        let mut buf = [0u8; 4096];
                        let n = s.read(&mut buf).unwrap_or(0);
                        let head = String::from_utf8_lossy(&buf[..n]).to_string();
                        let lower = head.to_ascii_lowercase();
                        let range = lower
                            .lines()
                            .find_map(|l| l.strip_prefix("range: bytes=").map(str::to_string))
                            .and_then(|r| {
                                let (a, b) = r.trim().split_once('-')?;
                                Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                            });
                        match range {
                            Some((0, 0)) | None => {
                                let resp = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{}\r\nContent-Length: 1\r\nConnection: close\r\n\r\n",
                                    data.len()
                                );
                                let _ = s.write_all(resp.as_bytes());
                                let _ = s.write_all(&data[..1]);
                            }
                            Some((a, _)) if a == 0 => {
                                if a_hits.fetch_add(1, Ordering::SeqCst) == 0 {
                                    let _ = s.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                } else {
                                    let _ = s.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                }
                            }
                            Some((a, _)) if a >= 750_000 => {
                                if b_hits.fetch_add(1, Ordering::SeqCst) == 0 {
                                    let resp = format!(
                                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                                        a,
                                        a + 65535,
                                        data.len()
                                    );
                                    if s.write_all(resp.as_bytes()).is_err() {
                                        return;
                                    }
                                    let _ = s.flush();
                                    std::thread::sleep(Duration::from_millis(250));
                                    if s.write_all(b"1\r\nX\r\n").is_err() {
                                        return;
                                    }
                                    let _ = s.flush();
                                    std::thread::sleep(Duration::from_secs(4));
                                } else {
                                    let _ = s.write_all(range_response(&head, &data).as_slice());
                                }
                            }
                            Some(_) => {
                                let _ = s.write_all(range_response(&head, &data).as_slice());
                            }
                        }
                    });
                }
            });
        }
        let base = format!("http://127.0.0.1:{port}");
        let dest = batch2_dest("long-retry-after-old-progress");
        let req = Request {
            max_request: Some(64 * 1024),
            ..batch2_request(format!("{base}/file.bin"), dest.clone(), 2)
        };
        let client = build_client().unwrap();
        let started = Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(3),
            run(
                &client,
                &req,
                Arc::new(Progress::default()),
                CancellationToken::new(),
                Arc::new(SpeedLimiter::new(0)),
            ),
        )
        .await
        .expect("the long Retry-After must fail fast after the previous backoff")
        .unwrap_err();
        assert!(format!("{err:#}").contains("429"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(a_hits.load(Ordering::SeqCst) >= 2);
        assert!(b_hits.load(Ordering::SeqCst) >= 1);
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn run_with_remote_check_lets_allow_resume_reject_stale_resume() {
        let data: Arc<Vec<u8>> =
            Arc::new((0..100_000u32).map(|i| ((i * 7) % 251) as u8).collect());
        let starts = Arc::new(AtomicUsize::new(0));
        let start_count = starts.clone();
        let data_for_server = data.clone();
        let (base, _log) = scripted_server(move |head| match request_path(head) {
            "/start" => {
                start_count.fetch_add(1, Ordering::SeqCst);
                redirect_response("/new")
            }
            "/new" => range_response(head, &data_for_server),
            _ => not_found(),
        });
        let dest = batch2_dest("run-check-resume");
        batch2_cleanup(&dest);
        let part = part_path(&dest);
        let state_path = append_ext(&dest, "swiftdl");
        std::fs::write(&part, vec![0xEEu8; data.len()]).unwrap();
        SavedState {
            url: format!("{base}/start"),
            size: data.len() as u64,
            etag: None,
            last_modified: None,
            final_url: Some(format!("{base}/old")),
            segments: vec![((data.len() / 2) as u64, data.len() as u64)],
        }
        .save(&state_path)
        .unwrap();
        let mut req = batch2_request(format!("{base}/start"), dest.clone(), 1);
        req.restart = false;
        let client = build_client().unwrap();
        let seen = Arc::new(StdMutex::new(None::<(String, Option<String>)>));
        let seen_ref = seen.clone();
        let (out, remote) = run_with_remote_check(
            &client,
            &req,
            Arc::new(Progress::default()),
            CancellationToken::new(),
            Arc::new(SpeedLimiter::new(0)),
            None,
            move |remote| {
                *seen_ref.lock().unwrap() = Some((remote.url.clone(), remote.etag.clone()));
                false
            },
        )
        .await
        .unwrap();
        assert_eq!(out, Outcome::Completed);
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            *data,
            "old bytes must not be mixed with the newly downloaded file"
        );
        let remote = remote.unwrap();
        assert_eq!(remote.url, format!("{base}/new"));
        assert!(remote.etag.is_none());
        assert_eq!(
            starts.load(Ordering::SeqCst),
            1,
            "the URL must be probed exactly once"
        );
        let seen = seen.lock().unwrap().clone().expect("allow_resume must be called");
        assert_eq!(seen.0, format!("{base}/new"));
        assert!(seen.1.is_none());
        batch2_cleanup(&dest);
    }

    #[tokio::test]
    async fn fetch_part_rejects_a_changed_etag_on_206() {
        let data: Arc<Vec<u8>> = Arc::new((0..200_000u32).map(|i| (i % 251) as u8).collect());
        let data_for_server = data.clone();
        let (base, log) = scripted_server(move |_head| {
            let mut out = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/200000\r\nETag: \"new\"\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n".to_vec();
            out.extend_from_slice(&data_for_server[..65536]);
            out
        });
        let (mut shared, path) = batch2_test_shared(
            "etag-change",
            200_000,
            vec![Arc::new(Segment::new(0, 200_000))],
            1,
        );
        shared.urls.lock().unwrap()[0].url = format!("{base}/file.bin");
        shared.if_range_etag = Some("\"old\"".to_string());
        shared.expected_etag = Some("\"old\"".to_string());
        let source = shared.urls.lock().unwrap()[0].clone();
        let conn = shared.pace.open(0, Arc::new(Segment::new(0, 65536)));
        let err = fetch_part(&shared, &source, &conn, 0, 65536).await.unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("ETag"), "{text}");
        let request_log = log.lock().unwrap().join("\n");
        assert!(
            request_log.contains("if-range: \"old\""),
            "the strong ETag must be sent in If-Range: {request_log}"
        );
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.iter().all(|&b| b == 0),
            "no bytes may be written after an ETag mismatch"
        );
        drop(conn);
        drop(shared);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn fetch_part_rejects_a_changed_weak_etag_on_206() {
        let data: Arc<Vec<u8>> = Arc::new((0..200_000u32).map(|i| (i % 251) as u8).collect());
        let data_for_server = data.clone();
        let (base, log) = scripted_server(move |_head| {
            let mut out = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/200000\r\nETag: W/\"v2\"\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n".to_vec();
            out.extend_from_slice(&data_for_server[..65536]);
            out
        });
        let (mut shared, path) = batch2_test_shared(
            "weak-etag-change",
            200_000,
            vec![Arc::new(Segment::new(0, 200_000))],
            1,
        );
        shared.urls.lock().unwrap()[0].url = format!("{base}/file.bin");
        shared.expected_etag = Some("W/\"v1\"".to_string());
        let source = shared.urls.lock().unwrap()[0].clone();
        let conn = shared.pace.open(0, Arc::new(Segment::new(0, 65536)));
        let err = fetch_part(&shared, &source, &conn, 0, 65536).await.unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("ETag"), "{text}");
        let request_log = log.lock().unwrap().join("\n");
        assert!(
            !request_log.contains("if-range"),
            "a weak ETag must not be sent in If-Range: {request_log}"
        );
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.iter().all(|&b| b == 0),
            "no bytes may be written after an ETag mismatch"
        );
        drop(conn);
        drop(shared);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn fetch_part_rejects_a_non_ascii_etag_on_206() {
        let data: Arc<Vec<u8>> = Arc::new((0..200_000u32).map(|i| (i % 251) as u8).collect());
        let data_for_server = data.clone();
        let (base, log) = scripted_server(move |_head| {
            let mut out = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/200000\r\nETag: \"".to_vec();
            out.push(0xFF);
            out.extend_from_slice(b"\"\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n");
            out.extend_from_slice(&data_for_server[..65536]);
            out
        });
        let (mut shared, path) = batch2_test_shared(
            "non-ascii-etag-change",
            200_000,
            vec![Arc::new(Segment::new(0, 200_000))],
            1,
        );
        shared.urls.lock().unwrap()[0].url = format!("{base}/file.bin");
        shared.if_range_etag = Some("\"v1\"".to_string());
        shared.expected_etag = Some("\"v1\"".to_string());
        let source = shared.urls.lock().unwrap()[0].clone();
        let conn = shared.pace.open(0, Arc::new(Segment::new(0, 65536)));
        let err = fetch_part(&shared, &source, &conn, 0, 65536).await.unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("ETag"), "{text}");
        let request_log = log.lock().unwrap().join("\n");
        assert!(
            request_log.contains("if-range: \"v1\""),
            "the strong ETag must be sent in If-Range: {request_log}"
        );
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.iter().all(|&b| b == 0),
            "no bytes may be written after an ETag mismatch"
        );
        drop(conn);
        drop(shared);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn strong_etags_are_validated() {
        assert!(is_strong_etag("\"abc\""));
        assert!(is_strong_etag("\"\""));
        assert!(!is_strong_etag("W/\"abc\""));
        assert!(!is_strong_etag("abc"));
        assert!(!is_strong_etag("\"a b\""));
        assert!(!is_strong_etag("\"a\"b\""));
        assert!(!is_strong_etag(""));
    }

    #[tokio::test]
    async fn scoped_cookies_respect_path_secure_and_redirects() {
        let data: Arc<Vec<u8>> = Arc::new((0..100_000u32).map(|i| (i % 251) as u8).collect());
        let data_for_server = data.clone();
        let (base, log) = scripted_server(move |head| match request_path(head) {
            "/video/a.mp4" => redirect_response("/other/a.mp4"),
            "/other/a.mp4" => range_response(head, &data_for_server),
            _ => not_found(),
        });
        let client = build_client().unwrap();
        let url = format!("{base}/video/a.mp4");
        let mut headers = header::HeaderMap::new();
        headers.insert(header::COOKIE, header::HeaderValue::from_static("raw=1"));
        let cookies = vec![
            ScopedCookie {
                pair: "sid=abc".into(),
                path: Some("/video".into()),
                secure: false,
            },
            ScopedCookie {
                pair: "secure=1".into(),
                path: None,
                secure: true,
            },
        ];
        let https = reqwest::Url::parse("https://example.com/video/a.mp4").unwrap();
        let https_header = scoped_cookie_header(&https, &cookies).unwrap();
        let text = https_header.to_str().unwrap();
        assert!(text.contains("sid=abc"));
        assert!(text.contains("secure=1"));
        let other = reqwest::Url::parse("https://example.com/other/a.mp4").unwrap();
        let other_header = scoped_cookie_header(&other, &cookies).unwrap();
        let other_text = other_header.to_str().unwrap();
        assert!(!other_text.contains("sid=abc"));
        assert!(other_text.contains("secure=1"));

        let remote = probe_with_cookies(&client, &url, &headers, Some(&cookies))
            .await
            .unwrap();
        assert_eq!(remote.size, Some(data.len() as u64));
        let logs = log.lock().unwrap().clone();
        let initial = logs
            .iter()
            .find(|h| h.starts_with("get /video/a.mp4 "))
            .expect("initial request");
        let redirected = logs
            .iter()
            .find(|h| h.starts_with("get /other/a.mp4 "))
            .expect("redirected request");
        assert!(
            initial.contains("\r\ncookie: sid=abc\r\n"),
            "Path=/video must match /video/a.mp4: {initial}"
        );
        assert!(
            !initial.contains("raw=1"),
            "the raw Cookie header must be removed: {initial}"
        );
        assert!(
            !initial.contains("secure=1"),
            "a secure cookie must not be sent over http: {initial}"
        );
        assert!(
            !redirected.contains("sid=abc"),
            "a Path=/video cookie must not follow to /other: {redirected}"
        );
        assert!(
            !redirected.contains("\r\ncookie:"),
            "no cookie may be sent after the redirect: {redirected}"
        );
    }
}
