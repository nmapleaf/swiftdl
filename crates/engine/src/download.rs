//! The download engine: runs N connections in parallel, writes every chunk
//! straight to its final offset, and keeps every connection busy until the
//! very end by splitting the largest unfinished segment whenever one frees up.

use crate::limiter::SpeedLimiter;
use crate::probe::{RemoteFile, probe};
use crate::segment::{Segment, initial_segments};
use crate::state::SavedState;
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::{StatusCode, header};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Wraps the HTTP client so the engine can follow redirects itself, stripping
/// sensitive headers on every hop. Construct it with [`build_client`],
/// [`build_client_with`] or [`build_client_opts`] so the download engine gets
/// the no-auto-redirect channel with per-hop same-origin credential
/// isolation. `inner` keeps reqwest's normal redirect behaviour for front-end
/// requests, with automatic Referer generation off.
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
) -> header::HeaderMap {
    let target = origin(url);
    if target.is_none() || !trusted.contains(&target) {
        return stripped_headers(headers);
    }
    headers.clone()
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

/// GET `url` and follow redirects hop by hop, rebuilding the headers for each
/// target so sensitive ones never follow a cross-origin redirect. The raw
/// client has redirects disabled, so reqwest cannot add a Referer either.
pub(crate) async fn get_following_redirects(
    client: &Client,
    url: &str,
    headers: &header::HeaderMap,
    trusted: &[Option<Origin>],
    range: Option<&str>,
) -> Result<reqwest::Response> {
    let mut current =
        reqwest::Url::parse(url).with_context(|| format!("invalid URL {url}"))?;
    let mut redirects = 0usize;
    loop {
        let mut req = client
            .raw()
            .get(current.as_str())
            .headers(headers_for(headers, trusted, current.as_str()));
        if let Some(range) = range {
            req = req.header(header::RANGE, range);
        }
        let resp = req
            .send()
            .await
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
    space_check(part, size).context("not enough disk space?")?;
    // The old `.part` is about to be truncated; its resume state must not
    // outlive it even if creating or sizing the new file fails.
    match std::fs::remove_file(state_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(part)?;
    // Reserve the full size up front so segments can write anywhere and
    // there is no join step at the end.
    allocate_file(&file, size).context("not enough disk space?")?;
    Ok(file)
}

/// Never split a segment into halves smaller than this; a new connection's
/// handshake costs more than it saves below ~512 KiB.
const MIN_SPLIT_HALF: u64 = 512 * 1024;
const MAX_RETRIES: u32 = 8;
const SAVE_EVERY: Duration = Duration::from_secs(1);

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

struct DownloadSource {
    url: String,
    send_credentials: bool,
}

struct Shared {
    client: Client,
    /// The file's address, then any mirrors that passed the check.
    urls: Vec<DownloadSource>,
    headers: header::HeaderMap,
    /// Origins allowed to receive the sensitive request headers.
    trusted: [Option<Origin>; 1],
    file: File,
    table: Mutex<Table>,
    progress: Arc<Progress>,
    limiter: Arc<SpeedLimiter>,
}

struct Table {
    segments: Vec<Arc<Segment>>,
    /// Segments before this index have been handed to a worker.
    next: usize,
}

impl Shared {
    /// Hands a worker its next job: an unclaimed segment if any are left,
    /// otherwise the back half of whichever segment has the most left.
    fn claim(&self) -> Option<Arc<Segment>> {
        let mut t = self.table.lock().unwrap();
        while t.next < t.segments.len() {
            let seg = t.segments[t.next].clone();
            t.next += 1;
            if seg.remaining() > 0 {
                return Some(seg);
            }
        }
        let victim = t.segments.iter().max_by_key(|s| s.remaining())?.clone();
        let stolen = Arc::new(victim.split(MIN_SPLIT_HALF)?);
        t.segments.push(stolen.clone());
        t.next = t.segments.len();
        Some(stolen)
    }

    fn remaining_ranges(&self) -> Vec<(u64, u64)> {
        let t = self.table.lock().unwrap();
        t.segments
            .iter()
            .map(|s| s.range())
            .filter(|(p, e)| p < e)
            .collect()
    }

    fn remaining_bytes(&self) -> u64 {
        let t = self.table.lock().unwrap();
        t.segments.iter().map(|s| s.remaining()).sum()
    }

    fn spans(&self) -> Vec<(u64, u64, u64)> {
        let t = self.table.lock().unwrap();
        let mut v: Vec<_> = t.segments.iter().map(|s| s.span()).collect();
        v.sort_by_key(|s| s.0);
        v
    }

    fn publish(&self, size: u64) {
        self.progress
            .downloaded
            .store(size - self.remaining_bytes(), Ordering::Relaxed);
        *self.progress.remaining.lock().unwrap() = self.remaining_ranges();
        *self.progress.segments.lock().unwrap() = self.spans();
    }

    fn headers_for(&self, url: &str) -> header::HeaderMap {
        headers_for(&self.headers, &self.trusted, url)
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
            .read_timeout(Duration::from_secs(30))
            .referer(false)
    }
    let inner = configured(proxy, bind).build()?;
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
    let remote = tokio::select! {
        r = probe(client, &req.url, &req.headers) => r?,
        _ = cancel.cancelled() => return Ok(Outcome::Paused),
    };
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
                progress,
                cancel,
                limiter,
            )
            .await?
        }
        _ => download_single(client, req, &remote, &part, progress, cancel, limiter).await?,
    };
    if outcome == Outcome::Completed {
        let _ = std::fs::remove_file(&state_path);
        if req.dest.exists() {
            std::fs::remove_file(&req.dest)?;
        }
        std::fs::rename(&part, &req.dest)
            .with_context(|| format!("could not rename to {}", req.dest.display()))?;
    }
    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
async fn download_segmented(
    client: Client,
    req: &Request,
    remote: &RemoteFile,
    size: u64,
    part: &Path,
    state_path: &Path,
    progress: Arc<Progress>,
    cancel: CancellationToken,
    limiter: Arc<SpeedLimiter>,
) -> Result<Outcome> {
    let saved = (!req.restart
        && part.exists()
        && part.metadata().ok().map(|m| m.len()) == Some(size))
        .then(|| SavedState::load(state_path))
        .flatten()
        .filter(|s| s.matches(&req.url, size, &remote.etag, &remote.last_modified));

    let (file, ranges) = match saved {
        Some(s) => (OpenOptions::new().write(true).open(part)?, s.segments),
        None => {
            let file = prepare_fresh_part(part, state_path, size, precheck_disk_space)?;
            (file, initial_segments(size, req.connections))
        }
    };

    let req_origin = origin(&req.url);
    let trusted = [origin(&req.url)];
    let main_credentials =
        req_origin.is_some() && origin(&remote.url) == req_origin;
    let mut urls = vec![DownloadSource {
        url: remote.url.clone(),
        send_credentials: main_credentials,
    }];
    urls.extend(usable_mirrors(&client, req, &trusted, size).await);
    let shared = Arc::new(Shared {
        client,
        urls,
        headers: req.headers.clone(),
        trusted,
        file,
        table: Mutex::new(Table {
            segments: ranges
                .into_iter()
                .map(|(p, e)| Arc::new(Segment::new(p, e)))
                .collect(),
            next: 0,
        }),
        progress: progress.clone(),
        limiter,
    });
    shared.publish(size);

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

/// The mirrors that really hold this file: they answer, allow byte ranges and
/// report the same size.
async fn usable_mirrors(
    client: &Client,
    req: &Request,
    trusted: &[Option<Origin>],
    size: u64,
) -> Vec<DownloadSource> {
    let checks = req.mirrors.iter().map(|m| async move {
        let headers = headers_for(&req.headers, trusted, m);
        let r = tokio::time::timeout(Duration::from_secs(10), probe(client, m, &headers))
            .await
            .ok()?
            .ok()?;
        if !(r.resumable && r.size == Some(size)) {
            return None;
        }
        let req_origin = origin(&req.url);
        let same_origin_mirror = req_origin.is_some() && origin(m) == req_origin;
        Some(DownloadSource {
            send_credentials: same_origin_mirror && origin(&r.url) == req_origin,
            url: r.url,
        })
    });
    futures_util::future::join_all(checks)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// One connection's life: take a segment, download it, take another (or
/// steal half of someone else's), until there is nothing worth taking.
async fn worker(shared: Arc<Shared>, id: usize) -> Result<()> {
    while let Some(seg) = shared.claim() {
        download_segment(&shared, &seg, id).await?;
    }
    Ok(())
}

/// Downloads one segment, reconnecting from where it left off on errors.
/// The retry counter resets whenever an attempt makes progress, so only a
/// connection that is truly stuck gives up.
async fn download_segment(shared: &Shared, seg: &Segment, id: usize) -> Result<()> {
    let mut failures = 0u32;
    loop {
        let (pos, end) = seg.range();
        if pos >= end {
            return Ok(());
        }
        // Each connection has its own server; after a failure, the next one.
        let source = &shared.urls[(id + failures as usize) % shared.urls.len()];
        let result = fetch_range(shared, source, seg, pos, end).await;
        let progressed = seg.range().0 > pos;
        if progressed {
            failures = 0;
        }
        match result {
            Ok(()) if progressed => continue,
            // Server closed the stream early without sending anything.
            Ok(()) => {
                failures += 1;
                if failures > MAX_RETRIES {
                    bail!("server keeps closing the connection at byte {pos}");
                }
            }
            Err(e) => {
                failures += 1;
                if failures > MAX_RETRIES {
                    return Err(e);
                }
            }
        }
        let backoff = Duration::from_millis(250 * 2u64.pow(failures.min(5)));
        tokio::time::sleep(backoff).await;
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

async fn fetch_range(
    shared: &Shared,
    source: &DownloadSource,
    seg: &Segment,
    pos: u64,
    end: u64,
) -> Result<()> {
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
    )
    .await?;
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        bail!("expected 206 for a range request, got {}", resp.status());
    }
    // Counted only while data is really flowing: a worker waiting to retry
    // after a refusal is not a connection (it used to be, so the app could say
    // "8 connections" while the server let just one through).
    let _live = LiveConnection::open(&shared.progress);
    let mut body = resp.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        shared.limiter.take(chunk.len()).await;
        if !seg.write(&shared.file, &chunk)? {
            break; // segment complete (or its tail was stolen): hang up
        }
    }
    Ok(())
}

/// Fallback for servers without range support: one plain sequential stream.
/// Pausing it loses progress, because the server cannot resume.
async fn download_single(
    client: &Client,
    req: &Request,
    remote: &RemoteFile,
    part: &Path,
    progress: Arc<Progress>,
    cancel: CancellationToken,
    limiter: Arc<SpeedLimiter>,
) -> Result<Outcome> {
    use std::io::Write;
    let trusted = [origin(&req.url)];
    let headers = headers_for(&req.headers, &trusted, &remote.url);
    let resp = get_following_redirects(client, &remote.url, &headers, &trusted, None)
        .await?;
    if !resp.status().is_success() {
        bail!("server returned {}", resp.status());
    }
    let mut file = std::io::BufWriter::new(File::create(part)?);
    let mut body = resp.bytes_stream();
    progress.downloaded.store(0, Ordering::Relaxed);
    progress.connections.store(1, Ordering::Relaxed);
    let result = async {
        loop {
            let chunk = tokio::select! {
                c = body.next() => c,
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
            let remote = probe(&client, &url, &Default::default()).await.unwrap();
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
        assert_kept(&headers_for(&h, &trusted, "https://example.com/other?x=1"));
        assert_kept(&headers_for(&h, &trusted, "https://EXAMPLE.com:443/file"));
        assert_kept(&headers_for(&h, &trusted, "https://cdn.example.com/file"));
        assert_stripped(&headers_for(&h, &trusted, "https://evil.example/file"));
        assert_stripped(&headers_for(&h, &trusted, "http://example.com/file"));
        assert_stripped(&headers_for(&h, &trusted, "https://example.com:8443/file"));
        assert_stripped(&headers_for(&h, &trusted, "not a url"));
        assert_stripped(&headers_for(&h, &[None, None], "https://example.com/file"));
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
        let remote = probe(&client, &probe_url, &headers).await.unwrap();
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
        let data: Arc<Vec<u8>> = Arc::new((0..200_000u32).map(|i| (i % 251) as u8).collect());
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
        let data: Arc<Vec<u8>> = Arc::new((0..200_000u32).map(|i| (i % 251) as u8).collect());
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
}
