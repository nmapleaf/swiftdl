//! Downloads HLS (.m3u8) and DASH (.mpd) streams itself, the way IDM does:
//! read the playlist or manifest, fetch its pieces many at a time with the
//! browser's cookies, and join them. No yt-dlp, so nothing to wait for before
//! the first byte.
//!
//! Pieces are saved one file each in `<dest>.parts/` while downloading, so a
//! paused or interrupted download carries on from the pieces it already has.

use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::{StreamExt, stream};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use swiftdl_engine::{
    CancellationToken, Client, Outcome, Progress, SpeedLimiter, header::HeaderMap,
};
use url::Url;

/// Pieces fetched at once.
const PARALLEL: usize = 8;
const SLOW_FACTOR: u32 = 3;
const SLOW_AT_LEAST: Duration = Duration::from_secs(3);
const LONGEST_WAIT: Duration = Duration::from_secs(60);
const NETWORK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq)]
enum Key {
    None,
    /// AES-128-CBC: key URL and IV (None: the piece's sequence number).
    Aes128 { uri: String, iv: Option<[u8; 16]> },
}

#[derive(Clone, Debug)]
struct Piece {
    url: String,
    /// `(length, offset)` from #EXT-X-BYTERANGE.
    range: Option<(u64, u64)>,
    key: Key,
    seq: u64,
}

#[derive(Debug, Default)]
struct Playlist {
    /// #EXT-X-MAP: the fMP4 header that goes before the pieces.
    init: Option<Piece>,
    pieces: Vec<Piece>,
}

fn join(base: &Url, uri: &str) -> Result<String> {
    Ok(base.join(uri.trim()).with_context(|| format!("bad address in playlist: {uri}"))?.to_string())
}

/// Reads `NAME=value` and `NAME="value"` pairs from a tag's attribute list.
fn attr(line: &str, name: &str) -> Option<String> {
    let mut rest = line.split_once(':')?.1;
    while !rest.is_empty() {
        let (k, after) = rest.split_once('=')?;
        let (v, tail) = if let Some(q) = after.strip_prefix('"') {
            let end = q.find('"')?;
            (&q[..end], q[end + 1..].trim_start_matches(','))
        } else {
            match after.split_once(',') {
                Some((v, t)) => (v, t),
                None => (after, ""),
            }
        };
        if k.trim().eq_ignore_ascii_case(name) {
            return Some(v.to_string());
        }
        rest = tail;
    }
    None
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let hex = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    let n = u128::from_str_radix(&format!("{hex:0>32}"), 16).ok()?;
    Some(n.to_be_bytes())
}

fn parse_range(s: &str, next: u64) -> Option<(u64, u64)> {
    let (len, off) = match s.split_once('@') {
        Some((l, o)) => (l.trim().parse().ok()?, o.trim().parse().ok()?),
        None => (s.trim().parse().ok()?, next),
    };
    Some((len, off))
}

/// A media playlist: the list of pieces. A master playlist (qualities) is an
/// error here; the extension picks the quality before sending it.
fn parse(text: &str, base: &Url) -> Result<Playlist> {
    if !text.trim_start().starts_with("#EXTM3U") {
        bail!("this isn't an HLS playlist");
    }
    if text.contains("#EXT-X-STREAM-INF") {
        // Fall back to the highest quality when given the master playlist.
        let mut best: Option<(u64, String)> = None;
        let mut bw = 0;
        for line in text.lines().map(str::trim) {
            if line.starts_with("#EXT-X-STREAM-INF") {
                bw = attr(line, "BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0);
            } else if !line.is_empty() && !line.starts_with('#') && best.as_ref().is_none_or(|(b, _)| bw > *b) {
                best = Some((bw, join(base, line)?));
            }
        }
        bail!("master:{}", best.map(|b| b.1).unwrap_or_default());
    }
    let mut out = Playlist::default();
    let mut key = Key::None;
    let mut seq: u64 = 0;
    let mut range: Option<(u64, u64)> = None;
    let mut next_off = 0;
    for line in text.lines().map(str::trim) {
        if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = v.trim().parse().unwrap_or(0);
        } else if line.starts_with("#EXT-X-KEY") {
            let method = attr(line, "METHOD").unwrap_or_default();
            key = match method.as_str() {
                "NONE" => Key::None,
                "AES-128" => Key::Aes128 { uri: join(base, &attr(line, "URI").context("key without address")?)?, iv: attr(line, "IV").and_then(|v| parse_iv(&v)) },
                // SAMPLE-AES and DRM: the browser decrypts these, we can't.
                other => bail!("this video is protected ({other}) and can't be downloaded"),
            };
        } else if line.starts_with("#EXT-X-MAP") {
            let uri = attr(line, "URI").context("map without address")?;
            let r = attr(line, "BYTERANGE").and_then(|r| parse_range(&r, 0));
            out.init = Some(Piece { url: join(base, &uri)?, range: r, key: key.clone(), seq: 0 });
        } else if let Some(v) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            range = parse_range(v, next_off);
        } else if !line.is_empty() && !line.starts_with('#') {
            if let Some((len, off)) = range {
                next_off = off + len;
            }
            out.pieces.push(Piece { url: join(base, line)?, range: range.take(), key: key.clone(), seq });
            seq += 1;
        }
    }
    if out.pieces.is_empty() {
        bail!("the playlist has no video in it");
    }
    Ok(out)
}

struct Fetcher {
    client: Client,
    headers: HeaderMap,
    trusted_url: String,
    limiter: Arc<SpeedLimiter>,
    cancel: CancellationToken,
    usual: std::sync::Mutex<Option<Duration>>,
    throttled_until: std::sync::Mutex<Option<Instant>>,
}

impl Fetcher {
    fn new(
        client: Client,
        headers: &HeaderMap,
        limiter: Arc<SpeedLimiter>,
        cancel: CancellationToken,
        trusted_url: String,
    ) -> Self {
        Self {
            client,
            headers: headers.clone(),
            trusted_url,
            limiter,
            cancel,
            usual: std::sync::Mutex::new(None),
            throttled_until: std::sync::Mutex::new(None),
        }
    }

    fn is_throttled(&self) -> bool {
        self.throttled_until
            .lock()
            .unwrap()
            .is_some_and(|until| until > Instant::now())
    }

    fn mark_throttled(&self, wait: Duration) {
        let until = Instant::now() + wait;
        let mut throttled = self.throttled_until.lock().unwrap();
        *throttled = Some(throttled.map_or(until, |old| old.max(until)));
    }

    async fn sleep(&self, wait: Duration) -> Result<()> {
        if !wait.is_zero() {
            tokio::select! {
                _ = self.cancel.cancelled() => bail!("cancelled"),
                _ = tokio::time::sleep(wait) => {}
            }
        }
        Ok(())
    }

    async fn body(&self, mut r: swiftdl_engine::Response) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let next = tokio::select! {
                _ = self.cancel.cancelled() => bail!("cancelled"),
                chunk = tokio::time::timeout(NETWORK_TIMEOUT, r.chunk()) => match chunk {
                    Ok(chunk) => chunk,
                    Err(_) => bail!("the site stopped sending the piece"),
                },
            };
            let Some(chunk) = next? else { break };
            tokio::select! {
                _ = self.cancel.cancelled() => bail!("cancelled"),
                _ = self.limiter.take(chunk.len()) => {}
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    async fn get(&self, url: &str, range: Option<(u64, u64)>) -> Result<Vec<u8>> {
        let mut last = None;
        let mut wait: Option<Duration> = None;
        // Pieces fail now and then on busy CDNs; a retry nearly always works.
        for attempt in 1..=4u64 {
            if let Some(wait) = wait.take() {
                self.sleep(wait).await?;
            }
            let range_header = range.map(|(len, off)| format!("bytes={off}-{}", off + len - 1));
            let sent = tokio::select! {
                _ = self.cancel.cancelled() => bail!("cancelled"),
                r = tokio::time::timeout(
                    NETWORK_TIMEOUT,
                    self.client.get_safe(
                        url,
                        &self.headers,
                        Some(&self.trusted_url),
                        range_header.as_deref(),
                    ),
                ) => r,
            };
            let r = match sent {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    last = Some(anyhow!(e));
                    if attempt < 4 {
                        wait = Some(Duration::from_millis(400 * attempt));
                    }
                    continue;
                }
                Err(_) => {
                    last = Some(anyhow!(
                        "the site didn't answer in {} seconds",
                        NETWORK_TIMEOUT.as_secs()
                    ));
                    if attempt < 4 {
                        wait = Some(Duration::from_millis(400 * attempt));
                    }
                    continue;
                }
            };
            if matches!(r.status().as_u16(), 429 | 503) {
                let asked = retry_after(r.headers());
                if asked.is_some_and(|wait| wait > LONGEST_WAIT) {
                    bail!("The site asks to wait before downloading more. Try again later.");
                }
                let wait_for = asked.unwrap_or(Duration::from_secs(2) * attempt as u32);
                self.mark_throttled(wait_for);
                last = Some(anyhow!("the site is busy ({})", r.status()));
                if attempt < 4 {
                    wait = Some(wait_for);
                }
                continue;
            }
            let r = match r.error_for_status() {
                Ok(r) => r,
                Err(e) => {
                    // A 403/404 won't change by asking again.
                    if e.status().is_some_and(|s| s.is_client_error()) {
                        return Err(anyhow!(e));
                    }
                    last = Some(anyhow!(e));
                    if attempt < 4 {
                        wait = Some(Duration::from_millis(400 * attempt));
                    }
                    continue;
                }
            };
            match self.body(r).await {
                Ok(b) => return Ok(b),
                Err(e) => {
                    if self.cancel.is_cancelled() {
                        return Err(anyhow!("cancelled"));
                    }
                    last = Some(e);
                    if attempt < 4 {
                        wait = Some(Duration::from_millis(400 * attempt));
                    }
                }
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("download failed")))
    }

    async fn piece(&self, url: &str, range: Option<(u64, u64)>) -> Result<Vec<u8>> {
        let started = Instant::now();
        let usual = *self.usual.lock().unwrap();
        let mut first = Box::pin(self.get(url, range));
        let data = match usual.filter(|_| !self.limiter.is_limited() && !self.is_throttled()) {
            Some(usual) => {
                let slow = (usual * SLOW_FACTOR).max(SLOW_AT_LEAST);
                match tokio::time::timeout(slow, &mut first).await {
                    Ok(result) => result?,
                    Err(_) if self.cancel.is_cancelled() => bail!("cancelled"),
                    Err(_) if self.limiter.is_limited() || self.is_throttled() => first.await?,
                    Err(_) => {
                        let second = Box::pin(self.get(url, range));
                        let (result, pending) =
                            match futures_util::future::select(first, second).await {
                                futures_util::future::Either::Left((result, pending)) => {
                                    (result, pending)
                                }
                                futures_util::future::Either::Right((result, pending)) => {
                                    (result, pending)
                                }
                            };
                        match result {
                            Ok(data) => data,
                            Err(_) if self.cancel.is_cancelled() => bail!("cancelled"),
                            Err(_) => pending.await?,
                        }
                    }
                }
            }
            None => first.await?,
        };
        let took = started.elapsed();
        let mut usual = self.usual.lock().unwrap();
        *usual = Some(usual.map_or(took, |u| (u * 7 + took) / 8));
        Ok(data)
    }

    async fn text(&self, url: &str) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.get(url, None).await?).into_owned())
    }
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// One stream download: the video playlist, and optionally a separate audio
/// playlist, saved to `dest` (an .mp4).
pub struct Job {
    pub video: String,
    pub audio: Option<String>,
    pub dest: PathBuf,
    pub headers: HeaderMap,
    pub source_url: String,
}

const STREAM_OWNER_FILE: &str = ".swiftdl-stream-owner";
const STREAM_OWNER_MAGIC: &str = "swiftdl-stream-v1";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct StreamOwner {
    magic: String,
    dest: String,
    #[serde(default)]
    source_url: String,
    #[serde(default)]
    video: String,
    #[serde(default)]
    audio: Option<String>,
    #[serde(default)]
    pieces: Vec<String>,
}

fn read_stream_owner(parts: &Path, dest: &Path) -> Option<StreamOwner> {
    if !std::fs::symlink_metadata(parts).is_ok_and(|meta| meta.file_type().is_dir()) {
        return None;
    }
    let Ok(bytes) = crate::media::read_file_nofollow(&parts.join(STREAM_OWNER_FILE)) else {
        return None;
    };
    let Ok(owner) = serde_json::from_slice::<StreamOwner>(&bytes) else {
        return None;
    };
    (owner.magic == STREAM_OWNER_MAGIC && owner.dest == dest.to_string_lossy()).then_some(owner)
}

fn stream_owner_matches(parts: &Path, dest: &Path) -> bool {
    read_stream_owner(parts, dest).is_some()
}

fn reset_owned_parts_dir(parts: &Path, expected: &StreamOwner) -> Result<()> {
    for entry in std::fs::read_dir(parts)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    crate::media::write_file_nofollow(
        &parts.join(STREAM_OWNER_FILE),
        &serde_json::to_vec(expected)?,
        true,
        true,
    )?;
    Ok(())
}

fn ensure_owned_parts_dir(dest: &Path, expected: &StreamOwner) -> Result<PathBuf> {
    let parts = dest.with_extension("parts");
    match std::fs::symlink_metadata(&parts) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                bail!(
                    "refusing to use a non-directory stream parts path: {}",
                    parts.display()
                );
            }
            match read_stream_owner(&parts, dest) {
                None => bail!(
                    "refusing to use a stream parts directory not owned by this download: {}",
                    parts.display()
                ),
                Some(owner) if &owner == expected => Ok(parts),
                Some(_) => {
                    reset_owned_parts_dir(&parts, expected)?;
                    Ok(parts)
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = parts.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            match std::fs::create_dir(&parts) {
                Ok(()) => {
                    if let Err(e) = crate::media::write_file_nofollow(
                        &parts.join(STREAM_OWNER_FILE),
                        &serde_json::to_vec(expected)?,
                        true,
                        true,
                    ) {
                        let _ = std::fs::remove_dir(&parts);
                        return Err(e.into());
                    }
                    Ok(parts)
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    match read_stream_owner(&parts, dest) {
                        None => bail!(
                            "refusing to use a stream parts directory not owned by this download: {}",
                            parts.display()
                        ),
                        Some(owner) if &owner == expected => Ok(parts),
                        Some(_) => {
                            reset_owned_parts_dir(&parts, expected)?;
                            Ok(parts)
                        }
                    }
                }
                Err(e) => Err(e.into()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

fn remove_owned_parts_dir(parts: &Path, dest: &Path) {
    if stream_owner_matches(parts, dest) {
        let _ = std::fs::remove_dir_all(parts);
    }
}

pub fn cleanup(dest: &Path) {
    remove_owned_parts_dir(&dest.with_extension("parts"), dest);
}

fn write_piece_nofollow(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut file = crate::media::open_write_nofollow(&tmp)?;
        file.write_all(data)?;
        file.flush()?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            let _ = crate::media::remove_regular_nofollow(&tmp);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to replace a non-regular stream piece: {}", path.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::rename(&tmp, path)
}

fn piece_fingerprint(path: &Path, piece: &Piece) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let range = match piece.range {
        Some((length, offset)) => format!("{length}@{offset}"),
        None => "none".to_string(),
    };
    let key = match &piece.key {
        Key::None => "none".to_string(),
        Key::Aes128 { uri, iv } => match iv {
            Some(iv) => {
                let bytes: String = iv.iter().map(|byte| format!("{byte:02x}")).collect();
                format!("aes128:{uri}:{bytes}")
            }
            None => format!("aes128:{uri}:sequence"),
        },
    };
    format!("{name}\n{}\n{range}\n{key}\n{}", piece.url, piece.seq)
}

fn expected_stream_owner(job: &Job, all: &[(PathBuf, Piece)]) -> StreamOwner {
    StreamOwner {
        magic: STREAM_OWNER_MAGIC.to_string(),
        dest: job.dest.to_string_lossy().into_owned(),
        source_url: job.source_url.clone(),
        video: job.video.clone(),
        audio: job.audio.clone(),
        pieces: all
            .iter()
            .map(|(path, piece)| piece_fingerprint(path, piece))
            .collect(),
    }
}

#[cfg(test)]
mod test_hooks {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, Mutex};

    pub type Gate = Arc<(Mutex<bool>, Condvar)>;
    pub static WRITE_GATE: Mutex<Option<(PathBuf, Gate, Gate)>> = Mutex::new(None);

    pub fn pass_write_gate(path: &Path) {
        let gates = {
            let gate = WRITE_GATE.lock().unwrap();
            match gate.as_ref() {
                Some((parts, entered, release)) if path.starts_with(parts) => {
                    Some((entered.clone(), release.clone()))
                }
                _ => None,
            }
        };
        let Some((entered, release)) = gates else {
            return;
        };
        let (lock, condvar) = &*entered;
        *lock.lock().unwrap() = true;
        condvar.notify_all();
        let (lock, condvar) = &*release;
        let mut released = lock.lock().unwrap();
        while !*released {
            released = condvar.wait(released).unwrap();
        }
    }
}

/// What a `format` string means for a stream picked in the extension, as
/// `(video, audio)` sources:
/// - `hls|<video playlist>|<audio playlist>`
/// - `dash|<manifest>|<video representation id>|<audio representation id>`
///
/// Any part may be empty. A DASH source is `dash:<manifest>#<id>`.
pub fn parse_format(format: &str) -> Option<(Option<String>, Option<String>)> {
    let part = |s: Option<&str>| s.filter(|s| !s.is_empty()).map(str::to_string);
    if let Some(rest) = format.strip_prefix("dash|") {
        let mut it = rest.splitn(3, '|');
        let mpd = it.next()?.to_string();
        let src = |id: Option<String>| id.map(|id| format!("dash:{mpd}#{id}"));
        return Some((src(part(it.next())), src(part(it.next()))));
    }
    let rest = format.strip_prefix("hls")?;
    let mut it = rest.strip_prefix('|').unwrap_or("").splitn(2, '|');
    Some((part(it.next()), part(it.next())))
}

// ---------- DASH ----------

/// `PT1H2M3.5S` and the like, in seconds.
fn iso_duration(s: &str) -> Option<f64> {
    let t = s.trim().strip_prefix('P')?;
    let (days, time) = match t.split_once('T') {
        Some((d, t)) => (d, t),
        None => (t, ""),
    };
    let mut secs = 0.0;
    let mut num = String::new();
    for c in days.chars() {
        if c == 'D' { secs += num.parse::<f64>().ok()? * 86400.0; num.clear(); } else { num.push(c); }
    }
    num.clear();
    for c in time.chars() {
        match c {
            'H' => { secs += num.parse::<f64>().ok()? * 3600.0; num.clear(); }
            'M' => { secs += num.parse::<f64>().ok()? * 60.0; num.clear(); }
            'S' => { secs += num.parse::<f64>().ok()?; num.clear(); }
            _ => num.push(c),
        }
    }
    Some(secs)
}

/// Fills in `$RepresentationID$`, `$Number%05d$`, `$Time$` and `$Bandwidth$`.
fn fill(template: &str, id: &str, bandwidth: u64, number: u64, time: u64) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let Some(j) = after.find('$') else { out.push_str(&rest[i..]); return out };
        let tag = &after[..j];
        let (name, width) = match tag.split_once('%') {
            Some((n, f)) => (n, f.trim_start_matches('0').trim_end_matches('d').parse::<usize>().unwrap_or(0)),
            None => (tag, 0),
        };
        let num = |v: u64| format!("{v:0width$}");
        match name {
            "" => out.push('$'),
            "RepresentationID" => out.push_str(id),
            "Number" => out.push_str(&num(number)),
            "Time" => out.push_str(&num(time)),
            "Bandwidth" => out.push_str(&num(bandwidth)),
            _ => { out.push('$'); out.push_str(tag); out.push('$'); }
        }
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    out
}

fn byte_range(r: &str) -> Option<(u64, u64)> {
    let (a, b) = r.split_once('-')?;
    let (a, b): (u64, u64) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    Some((b - a + 1, a))
}

/// The first child element called `tag`.
fn el<'a, 'i>(n: roxmltree::Node<'a, 'i>, tag: &str) -> Option<roxmltree::Node<'a, 'i>> {
    n.children().find(|c| c.is_element() && c.tag_name().name() == tag)
}

/// The pieces of one representation of a DASH manifest. `Err("whole:<url>")`
/// means it is one plain file (SegmentBase), which is fetched in chunks.
fn parse_dash(text: &str, base: &Url, rep_id: &str) -> Result<Playlist> {
    let doc = roxmltree::Document::parse(text).context("the stream's manifest isn't valid XML")?;
    let root = doc.root_element();
    if root.attribute("type") == Some("dynamic") {
        bail!("live streams can't be downloaded yet");
    }
    let total = root.attribute("mediaPresentationDuration").and_then(iso_duration).unwrap_or(0.0);
    let rep = root
        .descendants()
        .find(|n| n.tag_name().name() == "Representation" && n.attribute("id") == Some(rep_id))
        .with_context(|| format!("the stream has no track {rep_id}"))?;
    let set = rep.parent().context("track outside an adaptation set")?;
    let period = set.parent().context("adaptation set outside a period")?;
    let period_secs = period.attribute("duration").and_then(iso_duration).unwrap_or(total);
    // BaseURLs stack from the manifest down to the track.
    let mut url = base.clone();
    for n in [root, period, set, rep] {
        if let Some(b) = el(n, "BaseURL").and_then(|b| b.text()) {
            url = url.join(b.trim())?;
        }
    }
    let id = rep.attribute("id").unwrap_or_default();
    let bw: u64 = rep.attribute("bandwidth").and_then(|b| b.parse().ok()).unwrap_or(0);
    let piece = |u: String, range: Option<(u64, u64)>, seq: u64| Piece { url: u, range, key: Key::None, seq };
    let mut out = Playlist::default();

    // Segment information lives on the track, or else on its adaptation set.
    let find = |tag: &str| el(rep, tag).or_else(|| el(set, tag)).or_else(|| el(period, tag));
    if let Some(t) = find("SegmentTemplate") {
        let attr = |k: &str| t.attribute(k).or_else(|| el(set, "SegmentTemplate").and_then(|s| s.attribute(k)));
        let timescale: u64 = attr("timescale").and_then(|v| v.parse().ok()).unwrap_or(1);
        let start: u64 = attr("startNumber").and_then(|v| v.parse().ok()).unwrap_or(1);
        let media = attr("media").context("segment template without media")?;
        if let Some(init) = attr("initialization") {
            out.init = Some(piece(url.join(&fill(init, id, bw, 0, 0))?.to_string(), None, 0));
        }
        let timeline = el(t, "SegmentTimeline").or_else(|| el(set, "SegmentTemplate").and_then(|s| el(s, "SegmentTimeline")));
        let mut number = start;
        if let Some(tl) = timeline {
            let mut time = 0u64;
            let end = (period_secs * timescale as f64) as u64;
            for s in tl.children().filter(|c| c.tag_name().name() == "S") {
                if let Some(t) = s.attribute("t").and_then(|v| v.parse().ok()) {
                    time = t;
                }
                let d: u64 = s.attribute("d").and_then(|v| v.parse().ok()).context("timeline entry without length")?;
                let r: i64 = s.attribute("r").and_then(|v| v.parse().ok()).unwrap_or(0);
                // r = -1: repeat until the end of the period.
                let repeats = if r < 0 { if d > 0 { end.saturating_sub(time).div_ceil(d) } else { 0 } } else { r as u64 + 1 };
                for _ in 0..repeats {
                    out.pieces.push(piece(url.join(&fill(media, id, bw, number, time))?.to_string(), None, number));
                    time += d;
                    number += 1;
                }
            }
        } else {
            let d: f64 = attr("duration").and_then(|v| v.parse().ok()).context("segment template without length")?;
            let count = ((period_secs * timescale as f64) / d).ceil() as u64;
            if count == 0 {
                bail!("the stream's length is unknown");
            }
            for _ in 0..count {
                out.pieces.push(piece(url.join(&fill(media, id, bw, number, 0))?.to_string(), None, number));
                number += 1;
            }
        }
    } else if let Some(list) = find("SegmentList") {
        if let Some(init) = el(list, "Initialization") {
            let u = init.attribute("sourceURL").map(|u| url.join(u)).transpose()?.unwrap_or_else(|| url.clone());
            out.init = Some(piece(u.to_string(), init.attribute("range").and_then(byte_range), 0));
        }
        for (i, s) in list.children().filter(|c| c.tag_name().name() == "SegmentURL").enumerate() {
            let u = s.attribute("media").map(|u| url.join(u)).transpose()?.unwrap_or_else(|| url.clone());
            out.pieces.push(piece(u.to_string(), s.attribute("mediaRange").and_then(byte_range), i as u64));
        }
    } else {
        // SegmentBase, or nothing: the track is one plain file.
        bail!("whole:{url}");
    }
    if out.pieces.is_empty() {
        bail!("the stream has no video in it");
    }
    Ok(out)
}

/// Chunk size for a plain file split across connections.
const CHUNK: u64 = 4 << 20;

/// A plain file as byte-range pieces, so it downloads many at a time too.
async fn chunks(f: &Fetcher, url: &str) -> Result<Playlist> {
    let r = tokio::select! {
        _ = f.cancel.cancelled() => bail!("cancelled"),
        r = tokio::time::timeout(
            NETWORK_TIMEOUT,
            f.client.get_safe(
                url,
                &f.headers,
                Some(&f.trusted_url),
                Some("bytes=0-0"),
            ),
        ) => match r {
            Ok(r) => r?,
            Err(_) => bail!(
                "the site didn't answer in {} seconds",
                NETWORK_TIMEOUT.as_secs()
            ),
        },
    };
    let r = r.error_for_status()?;
    let total = r.headers().get("content-range").and_then(|v| v.to_str().ok()).and_then(|v| v.rsplit('/').next()).and_then(|v| v.parse::<u64>().ok());
    let piece = |range| Piece { url: url.to_string(), range, key: Key::None, seq: 0 };
    let pieces = match total {
        Some(total) => (0..total.div_ceil(CHUNK)).map(|i| piece(Some((CHUNK.min(total - i * CHUNK), i * CHUNK)))).collect(),
        // No ranges: one piece, one connection.
        None => vec![piece(None)],
    };
    Ok(Playlist { init: None, pieces })
}

async fn load(f: &Fetcher, url: &str) -> Result<Playlist> {
    if let Some(src) = url.strip_prefix("dash:") {
        let (mpd, id) = src.rsplit_once('#').context("bad stream address")?;
        let text = f.text(mpd).await.context("couldn't read the stream's manifest")?;
        return match parse_dash(&text, &Url::parse(mpd)?, id) {
            Err(e) if e.to_string().starts_with("whole:") => chunks(f, &e.to_string()["whole:".len()..]).await,
            other => other,
        };
    }
    let mut url = url.to_string();
    for _ in 0..2 {
        let text = f.text(&url).await.context("couldn't read the stream's playlist")?;
        match parse(&text, &Url::parse(&url)?) {
            Err(e) if e.to_string().starts_with("master:") => url = e.to_string()["master:".len()..].to_string(),
            other => return other,
        }
    }
    bail!("couldn't find the video in the playlist")
}

pub async fn run(
    client: &Client,
    job: Job,
    progress: Arc<Progress>,
    note: crate::media::Note,
    cancel: CancellationToken,
    limiter: Arc<SpeedLimiter>,
) -> Result<Outcome> {
    let f = Arc::new(Fetcher::new(
        client.clone(),
        &job.headers,
        limiter,
        cancel.clone(),
        job.source_url.clone(),
    ));
    let set = |t: &str| *note.lock().unwrap() = Some(t.to_string());
    if cancel.is_cancelled() {
        return Ok(Outcome::Paused);
    }
    set("Starting");
    let video = match load(&f, &job.video).await {
        Ok(video) => video,
        Err(_) if cancel.is_cancelled() => return Ok(Outcome::Paused),
        Err(e) => return Err(e),
    };
    let audio = match &job.audio {
        Some(a) => match load(&f, a).await {
            Ok(audio) => Some(audio),
            Err(_) if cancel.is_cancelled() => return Ok(Outcome::Paused),
            Err(e) => return Err(e),
        },
        None => None,
    };
    if cancel.is_cancelled() {
        *note.lock().unwrap() = None;
        return Ok(Outcome::Paused);
    }
    *note.lock().unwrap() = None;

    let parts = job.dest.with_extension("parts");
    // Every piece of both playlists, numbered so they sort back into order.
    let mut all: Vec<(PathBuf, Piece)> = vec![];
    for (tag, list) in [("v", Some(&video)), ("a", audio.as_ref())] {
        let Some(list) = list else { continue };
        if let Some(init) = &list.init {
            all.push((parts.join(format!("{tag}-init")), init.clone()));
        }
        for (i, p) in list.pieces.iter().enumerate() {
            all.push((parts.join(format!("{tag}-{i:06}")), p.clone()));
        }
    }
    let expected_owner = expected_stream_owner(&job, &all);
    ensure_owned_parts_dir(&job.dest, &expected_owner)?;

    // Progress in bytes: done pieces exactly, the rest estimated from them.
    let count = all.len() as u64;
    let done_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let done_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut todo: Vec<_> = Vec::new();
    for (path, piece) in &all {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => {
                done_bytes.fetch_add(meta.len(), Ordering::Relaxed);
                done_count.fetch_add(1, Ordering::Relaxed);
            }
            Ok(_) => {
                bail!(
                    "refusing to use a non-regular stream piece: {}",
                    path.display()
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                todo.push((path.clone(), piece.clone()));
            }
            Err(e) => return Err(e.into()),
        }
    }
    let report = {
        let (progress, done_bytes, done_count) = (progress.clone(), done_bytes.clone(), done_count.clone());
        move || {
            let (b, n) = (done_bytes.load(Ordering::Relaxed), done_count.load(Ordering::Relaxed));
            progress.downloaded.store(b, Ordering::Relaxed);
            if n > 0 {
                progress.total.store((b as f64 / n as f64 * count as f64) as u64, Ordering::Relaxed);
            }
        }
    };
    report();
    progress.connections.store(PARALLEL, Ordering::Relaxed);

    let keys = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::<String, Vec<u8>>::new()));
    let writes = Arc::new(tokio::sync::Semaphore::new(PARALLEL));
    let mut tasks = stream::iter(todo.into_iter().map(|(path, piece)| {
        let (f, keys, cancel, writes) =
            (f.clone(), keys.clone(), cancel.clone(), writes.clone());
        async move {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let mut data = match f.piece(&piece.url, piece.range).await {
                Ok(data) => data,
                Err(_) if cancel.is_cancelled() => return Ok(None),
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("couldn't download a piece of the video ({})", piece.url)
                    });
                }
            };
            if let Key::Aes128 { uri, iv } = &piece.key {
                let key = {
                    let mut k = keys.lock().await;
                    if !k.contains_key(uri) {
                        let got = match f.get(uri, None).await {
                            Ok(got) => got,
                            Err(_) if cancel.is_cancelled() => return Ok(None),
                            Err(e) => return Err(e.context("couldn't get the video's key")),
                        };
                        k.insert(uri.clone(), got);
                    }
                    k[uri].clone()
                };
                let iv = iv.unwrap_or_else(|| (piece.seq as u128).to_be_bytes());
                let dec = cbc::Decryptor::<aes::Aes128>::new_from_slices(&key, &iv).map_err(|_| anyhow!("the video's key is invalid"))?;
                data = dec.decrypt_padded_vec_mut::<Pkcs7>(&data).map_err(|_| anyhow!("couldn't decrypt a piece of the video"))?;
            }
            // Writing can stall (antivirus scans each new file); keep it off
            // the downloads so the other pieces keep coming.
            let permit = writes
                .acquire_owned()
                .await
                .map_err(|_| anyhow!("stream download stopped"))?;
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let n = data.len() as u64;
            tauri::async_runtime::spawn_blocking(move || -> Result<()> {
                let _permit = permit;
                #[cfg(test)]
                crate::stream::test_hooks::pass_write_gate(&path);
                write_piece_nofollow(&path, &data)?;
                Ok(())
            })
            .await??;
            Ok::<_, anyhow::Error>(Some(n))
        }
    }))
    .buffer_unordered(PARALLEL);

    let mut first_error = None;
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            r = tasks.next() => r,
        };
        let Some(r) = next else { break };
        match r {
            Ok(Some(n)) => {
                done_bytes.fetch_add(n, Ordering::Relaxed);
                done_count.fetch_add(1, Ordering::Relaxed);
                report();
            }
            Ok(None) => {}
            Err(_) if cancel.is_cancelled() => break,
            Err(e) => {
                first_error = Some(e);
                break;
            }
        }
        if cancel.is_cancelled() {
            break;
        }
    }
    drop(tasks);
    let _ = writes.acquire_many(PARALLEL as u32).await;
    progress.connections.store(0, Ordering::Relaxed);
    if let Some(e) = first_error {
        return Err(e);
    }
    if cancel.is_cancelled() {
        *note.lock().unwrap() = None;
        return Ok(Outcome::Paused);
    }

    // Joining needs ffmpeg; fetch it now (first time only) if it's missing.
    if crate::media::ensure_ffmpeg(client, &note, &cancel).await?.is_none()
        || cancel.is_cancelled()
    {
        *note.lock().unwrap() = None;
        return Ok(Outcome::Paused);
    }
    set("Joining");
    let Some(v) = joined("v", &all, &parts, &cancel).await? else {
        *note.lock().unwrap() = None;
        return Ok(Outcome::Paused);
    };
    let a = if audio.is_some() {
        match joined("a", &all, &parts, &cancel).await? {
            Some(path) => Some(path),
            None => {
                *note.lock().unwrap() = None;
                return Ok(Outcome::Paused);
            }
        }
    } else {
        None
    };
    if matches!(
        finish(&v, a.as_deref(), &job.dest, &parts, &cancel).await?,
        Outcome::Paused
    ) {
        *note.lock().unwrap() = None;
        return Ok(Outcome::Paused);
    }
    remove_owned_parts_dir(&parts, &job.dest);
    *note.lock().unwrap() = None;
    let size = std::fs::metadata(&job.dest).map(|m| m.len()).unwrap_or(0);
    progress.total.store(size, Ordering::Relaxed);
    progress.downloaded.store(size, Ordering::Relaxed);
    Ok(Outcome::Completed)
}

async fn joined(
    tag: &str,
    all: &[(PathBuf, Piece)],
    parts: &Path,
    cancel: &CancellationToken,
) -> Result<Option<PathBuf>> {
    let out_path = parts.join(format!("{tag}.joined"));
    let prefix = format!("{tag}-");
    let sources: Vec<PathBuf> = all
        .iter()
        .filter(|(path, _)| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
        })
        .map(|(path, _)| path.clone())
        .collect();
    let cancel = cancel.clone();
    let out = out_path.clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<Option<PathBuf>> {
        let mut writer = crate::media::open_write_nofollow(&out)?;
        let mut buffer = vec![0u8; 64 * 1024];
        let result: Result<bool> = (|| {
            for source in &sources {
                let mut input = crate::media::open_read_nofollow(source)?;
                loop {
                    if cancel.is_cancelled() {
                        return Ok(false);
                    }
                    let n = input.read(&mut buffer)?;
                    if n == 0 {
                        break;
                    }
                    writer.write_all(&buffer[..n])?;
                }
            }
            Ok(true)
        })();
        match result {
            Ok(true) => {
                if cancel.is_cancelled() {
                    drop(writer);
                    let _ = crate::media::remove_regular_nofollow(&out);
                    return Ok(None);
                }
                writer.flush()?;
                Ok(Some(out))
            }
            Ok(false) => {
                drop(writer);
                let _ = crate::media::remove_regular_nofollow(&out);
                Ok(None)
            }
            Err(e) => {
                drop(writer);
                let _ = crate::media::remove_regular_nofollow(&out);
                Err(e)
            }
        }
    })
    .await
    .map_err(|e| anyhow!("couldn't join the stream pieces: {e}"))?
}

/// Turns the joined pieces into one .mp4. ffmpeg only copies (no
/// re-encoding), so this takes seconds. Without ffmpeg, a video-only stream is
/// kept as it came (.ts plays in VLC and most players).
async fn finish(
    video: &Path,
    audio: Option<&Path>,
    dest: &Path,
    parts_dir: &Path,
    cancel: &CancellationToken,
) -> Result<Outcome> {
    if cancel.is_cancelled() {
        return Ok(Outcome::Paused);
    }
    let ffmpeg = crate::media::ffmpeg_path();
    match ffmpeg {
        Some(ff) => {
            let merged = parts_dir.join("merged.mp4");
            match std::fs::symlink_metadata(&merged) {
                Ok(meta) if meta.file_type().is_file() => {
                    std::fs::remove_file(&merged)?;
                }
                Ok(_) => bail!(
                    "refusing to replace a non-regular merge file: {}",
                    merged.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            let mut cmd = crate::media::quiet_command(&ff);
            cmd.args(["-loglevel", "error", "-i"]).arg(video);
            if let Some(a) = audio {
                cmd.arg("-i")
                    .arg(a)
                    .args(["-map", "0:v?", "-map", "0:a?", "-map", "1:a"]);
            }
            cmd.args([
                "-c",
                "copy",
                "-bsf:a",
                "aac_adtstoasc",
                "-movflags",
                "+faststart",
            ])
            .arg(&merged);
            let out = match crate::media::run_child_cancellable(cmd, cancel).await? {
                Some(out) => out,
                None => {
                    let _ = crate::media::remove_regular_nofollow(&merged);
                    return Ok(Outcome::Paused);
                }
            };
            if !out.0.success() {
                let _ = crate::media::remove_regular_nofollow(&merged);
                bail!(
                    "couldn't join the video: {}",
                    out.1.lines().last().unwrap_or("ffmpeg failed")
                );
            }
            let meta = std::fs::symlink_metadata(&merged)?;
            if !meta.file_type().is_file() {
                bail!(
                    "refusing to publish a non-regular merge file: {}",
                    merged.display()
                );
            }
            if cancel.is_cancelled() {
                let _ = crate::media::remove_regular_nofollow(&merged);
                return Ok(Outcome::Paused);
            }
            if let Err(e) = crate::media::publish_file(&merged, dest) {
                let _ = crate::media::remove_regular_nofollow(&merged);
                return Err(anyhow!("couldn't move the joined stream into place: {e}"));
            }
            Ok(Outcome::Completed)
        }
        None if audio.is_none() => {
            if cancel.is_cancelled() {
                return Ok(Outcome::Paused);
            }
            let out = dest.with_extension("ts");
            crate::media::publish_file(video, &out)
                .with_context(|| "couldn't move the stream video into place")?;
            Ok(Outcome::Completed)
        }
        None => bail!("Joining video and audio needs ffmpeg."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_media_playlist() {
        let base = Url::parse("https://cdn.example/v/720/index.m3u8").unwrap();
        let p = parse(
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:5\n#EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\"\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\nseg0.m4s\n#EXTINF:4,\nhttps://other.example/seg1.m4s\n#EXT-X-ENDLIST\n",
            &base,
        )
        .unwrap();
        assert_eq!(p.init.unwrap().url, "https://cdn.example/v/720/init.mp4");
        assert_eq!(p.pieces.len(), 2);
        assert_eq!(p.pieces[0].seq, 5);
        assert_eq!(p.pieces[1].url, "https://other.example/seg1.m4s");
        assert_eq!(p.pieces[0].key, Key::Aes128 { uri: "https://cdn.example/v/720/k.bin".into(), iv: None });
    }

    #[test]
    fn master_points_to_best() {
        let base = Url::parse("https://cdn.example/master.m3u8").unwrap();
        let e = parse("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720\nhi.m3u8\n", &base).unwrap_err();
        assert_eq!(e.to_string(), "master:https://cdn.example/hi.m3u8");
    }

    #[test]
    fn reads_dash() {
        let base = Url::parse("https://cdn.example/v/manifest.mpd").unwrap();
        let mpd = r#"<MPD type="static" mediaPresentationDuration="PT0M10S"><Period>
          <AdaptationSet mimeType="video/mp4">
            <SegmentTemplate timescale="1000" duration="4000" startNumber="1" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/seg-$Number%03d$.m4s"/>
            <Representation id="720" bandwidth="2000000" height="720"/>
          </AdaptationSet>
          <AdaptationSet mimeType="audio/mp4">
            <Representation id="a1" bandwidth="128000"><SegmentTemplate timescale="10" initialization="a/init.mp4" media="a/$Time$.m4s"><SegmentTimeline><S t="0" d="40" r="1"/><S d="20"/></SegmentTimeline></SegmentTemplate></Representation>
          </AdaptationSet>
          <AdaptationSet mimeType="video/mp4"><Representation id="whole" bandwidth="1"><BaseURL>files/v.mp4</BaseURL><SegmentBase indexRange="0-99"/></Representation></AdaptationSet>
        </Period></MPD>"#;
        let v = parse_dash(mpd, &base, "720").unwrap();
        assert_eq!(v.init.unwrap().url, "https://cdn.example/v/720/init.mp4");
        assert_eq!(v.pieces.len(), 3);
        assert_eq!(v.pieces[2].url, "https://cdn.example/v/720/seg-003.m4s");
        let a = parse_dash(mpd, &base, "a1").unwrap();
        let urls: Vec<_> = a.pieces.iter().map(|p| p.url.rsplit('/').next().unwrap().to_string()).collect();
        assert_eq!(urls, ["0.m4s", "40.m4s", "80.m4s"]);
        assert_eq!(parse_dash(mpd, &base, "whole").unwrap_err().to_string(), "whole:https://cdn.example/v/files/v.mp4");
        assert_eq!(iso_duration("PT1H2M3.5S"), Some(3723.5));
        assert_eq!(parse_format("dash|https://x/m.mpd|720|a1"), Some((Some("dash:https://x/m.mpd#720".into()), Some("dash:https://x/m.mpd#a1".into()))));
    }

    #[test]
    fn reads_attributes() {
        assert_eq!(attr("#EXT-X-KEY:METHOD=AES-128,URI=\"a,b\",IV=0x1", "IV").as_deref(), Some("0x1"));
        assert_eq!(attr("#EXT-X-KEY:METHOD=AES-128,URI=\"a,b\",IV=0x1", "URI").as_deref(), Some("a,b"));
        assert_eq!(parse_format("hls|https://a/v.m3u8|https://a/a.m3u8"), Some((Some("https://a/v.m3u8".into()), Some("https://a/a.m3u8".into()))));
        assert_eq!(parse_format("hls|https://a/v.m3u8|"), Some((Some("https://a/v.m3u8".into()), None)));
        assert_eq!(parse_format("hls"), Some((None, None)));
        assert_eq!(parse_format("bv*+ba"), None);
    }
}

#[cfg(test)]
mod piece_tests {
    use super::*;
    use swiftdl_engine::header::HeaderValue;
    use std::io::Cursor;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tiny_http::{Header, ListenAddr, Response, Server};

    type Reply = Response<Cursor<Vec<u8>>>;

    fn answer(status: u16, body: &[u8], headers: &[(&str, &str)]) -> Reply {
        let mut response = Response::from_data(body.to_vec()).with_status_code(status);
        for (name, value) in headers {
            response.add_header(Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap());
        }
        response
    }

    fn serve<F>(handler: F) -> String
    where
        F: Fn(&tiny_http::Request) -> Reply + Send + Sync + 'static,
    {
        let server = Server::http("127.0.0.1:0").unwrap();
        let ListenAddr::IP(addr) = server.server_addr() else {
            panic!("expected an IPv4 server address");
        };
        let url = format!("http://{addr}/piece");
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let handler = handler.clone();
                std::thread::spawn(move || {
                    let response = handler(&request);
                    let _ = request.respond(response);
                });
            }
        });
        url
    }

    fn fetcher(
        client: Client,
        limiter: Arc<SpeedLimiter>,
        cancel: CancellationToken,
    ) -> Fetcher {
        Fetcher::new(client, &HeaderMap::new(), limiter, cancel, String::new())
    }

    #[test]
    fn a_stuck_piece_is_asked_for_again() {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let url = serve(move |_| match seen.fetch_add(1, Ordering::SeqCst) {
            0 => answer(200, b"warm", &[]),
            1 => {
                std::thread::sleep(Duration::from_secs(6));
                answer(200, b"stuck", &[])
            }
            _ => answer(200, b"hedged", &[]),
        });
        let client = swiftdl_engine::build_client().unwrap();
        let f = fetcher(
            client,
            Arc::new(SpeedLimiter::new(0)),
            CancellationToken::new(),
        );
        let (data, took) = tauri::async_runtime::block_on(async {
            assert_eq!(f.piece(&url, None).await.unwrap(), b"warm");
            let started = Instant::now();
            let data = f.piece(&url, None).await.unwrap();
            (data, started.elapsed())
        });
        assert_eq!(data, b"hedged");
        assert!(
            took >= SLOW_AT_LEAST,
            "a slow piece must wait before hedging: {took:?}"
        );
        assert!(took < Duration::from_secs(5), "hedged piece took {took:?}");
        assert!(count.load(Ordering::SeqCst) >= 3);
    }

    #[test]
    fn a_busy_server_is_given_the_time_it_asks_for() {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let url = serve(move |_| match seen.fetch_add(1, Ordering::SeqCst) {
            0 => answer(429, b"busy", &[("Retry-After", "1")]),
            _ => answer(200, b"ok", &[]),
        });
        let client = swiftdl_engine::build_client().unwrap();
        let f = fetcher(
            client,
            Arc::new(SpeedLimiter::new(0)),
            CancellationToken::new(),
        );
        let started = Instant::now();
        let data = tauri::async_runtime::block_on(f.get(&url, None)).unwrap();
        let took = started.elapsed();
        assert_eq!(data, b"ok");
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert!(
            took >= Duration::from_millis(900),
            "the retry came before Retry-After: {took:?}"
        );
    }

    #[test]
    fn a_throttled_piece_does_not_launch_a_hedged_request() {
        let count = Arc::new(AtomicUsize::new(0));
        let first_at = Arc::new(Mutex::new(None::<Instant>));
        let (seen, when) = (count.clone(), first_at.clone());
        let url = serve(move |_| {
            let n = seen.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                *when.lock().unwrap() = Some(Instant::now());
                answer(429, b"busy", &[("Retry-After", "4")])
            } else {
                let early = (*when.lock().unwrap())
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(3500));
                if early {
                    answer(429, b"busy", &[("Retry-After", "1")])
                } else {
                    answer(200, b"ok", &[])
                }
            }
        });
        let client = swiftdl_engine::build_client().unwrap();
        let f = fetcher(
            client,
            Arc::new(SpeedLimiter::new(0)),
            CancellationToken::new(),
        );
        *f.usual.lock().unwrap() = Some(Duration::from_millis(10));
        let data = tauri::async_runtime::block_on(f.piece(&url, None)).unwrap();
        assert_eq!(data, b"ok");
        assert_eq!(
            count.load(Ordering::SeqCst),
            2,
            "a throttled piece must not be hedged"
        );
    }

    #[test]
    fn cancelling_during_retry_backoff_stops_immediately() {
        let notified = Arc::new(tokio::sync::Notify::new());
        let signal = notified.clone();
        let url = serve(move |_| {
            signal.notify_one();
            answer(429, b"busy", &[("Retry-After", "30")])
        });
        let client = swiftdl_engine::build_client().unwrap();
        let cancel = CancellationToken::new();
        let f = fetcher(
            client,
            Arc::new(SpeedLimiter::new(0)),
            cancel.clone(),
        );
        let started = Instant::now();
        let result = tauri::async_runtime::block_on(async {
            let cancel = cancel.clone();
            tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(
                    async { f.get(&url, None).await },
                    async {
                        notified.notified().await;
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        cancel.cancel();
                    }
                )
                .0
            })
            .await
        })
        .expect("cancellation stopped the wait");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_missing_piece_fails_at_once() {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let url = serve(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            answer(404, b"missing", &[])
        });
        let client = swiftdl_engine::build_client().unwrap();
        let f = fetcher(
            client,
            Arc::new(SpeedLimiter::new(0)),
            CancellationToken::new(),
        );
        let started = Instant::now();
        let data = tauri::async_runtime::block_on(f.get(&url, None));
        assert!(data.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn body_respects_speed_limiter() {
        let body = vec![b'x'; 64 * 1024];
        let url = {
            let body = body.clone();
            serve(move |_| answer(200, &body, &[]))
        };
        let client = swiftdl_engine::build_client().unwrap();
        let f = fetcher(
            client,
            Arc::new(SpeedLimiter::new(64 * 1024)),
            CancellationToken::new(),
        );
        let started = Instant::now();
        let got = tauri::async_runtime::block_on(f.get(&url, None)).unwrap();
        let took = started.elapsed();
        assert_eq!(got.len(), 64 * 1024);
        assert!(
            took >= Duration::from_millis(500),
            "the body bypassed the speed limiter: {took:?}"
        );
    }

    #[test]
    fn quick_pieces_keep_their_completed_branch() {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let url = serve(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            answer(200, b"ok", &[])
        });
        let client = swiftdl_engine::build_client().unwrap();
        let f = fetcher(
            client,
            Arc::new(SpeedLimiter::new(0)),
            CancellationToken::new(),
        );
        tauri::async_runtime::block_on(async {
            for _ in 0..4 {
                assert_eq!(f.piece(&url, None).await.unwrap(), b"ok");
            }
        });
        assert_eq!(count.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn a_known_piece_fails_fast_on_404() {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let url = serve(move |_| match seen.fetch_add(1, Ordering::SeqCst) {
            0 => answer(200, b"warm", &[]),
            _ => answer(404, b"missing", &[]),
        });
        let client = swiftdl_engine::build_client().unwrap();
        let f = fetcher(
            client,
            Arc::new(SpeedLimiter::new(0)),
            CancellationToken::new(),
        );
        let (result, took) = tauri::async_runtime::block_on(async {
            assert_eq!(f.piece(&url, None).await.unwrap(), b"warm");
            let started = Instant::now();
            let result = f.piece(&url, None).await;
            (result, started.elapsed())
        });
        assert!(result.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert!(took < Duration::from_secs(1), "404 took {took:?}");
    }

    #[test]
    fn a_known_piece_stops_when_cancelled() {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let url = serve(move |_| match seen.fetch_add(1, Ordering::SeqCst) {
            0 => answer(200, b"warm", &[]),
            _ => {
                std::thread::sleep(Duration::from_secs(5));
                answer(200, b"late", &[])
            }
        });
        let client = swiftdl_engine::build_client().unwrap();
        let cancel = CancellationToken::new();
        let f = fetcher(
            client,
            Arc::new(SpeedLimiter::new(0)),
            cancel.clone(),
        );
        let started = Instant::now();
        let (result, _) = tauri::async_runtime::block_on(async {
            assert_eq!(f.piece(&url, None).await.unwrap(), b"warm");
            let cancel = cancel.clone();
            let count = count.clone();
            tokio::join!(
                async { f.piece(&url, None).await },
                async {
                    while count.load(Ordering::SeqCst) < 2 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    cancel.cancel();
                }
            )
        });
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn stream_run_returns_paused_when_cancelled_during_backoff() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let ListenAddr::IP(addr) = server.server_addr() else {
            panic!("expected an IPv4 server address");
        };
        let base = format!("http://{addr}");
        let notified = Arc::new(tokio::sync::Notify::new());
        let signal = notified.clone();
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let signal = signal.clone();
                std::thread::spawn(move || {
                    let path = request.url().to_string();
                    let response = if path.starts_with("/master.m3u8") {
                        answer(
                            200,
                            format!("#EXTM3U\n#EXTINF:4,\nseg0.ts\n").as_bytes(),
                            &[],
                        )
                    } else if path.contains("seg0.ts") {
                        signal.notify_one();
                        answer(429, b"busy", &[("Retry-After", "30")])
                    } else {
                        answer(404, b"missing", &[])
                    };
                    let _ = request.respond(response);
                });
            }
        });
        let client = swiftdl_engine::build_client().unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-stream-cancel-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("video.mp4");
        let job = Job {
            video: format!("{base}/master.m3u8"),
            audio: None,
            dest,
            headers: HeaderMap::new(),
            source_url: format!("{base}/page"),
        };
        let progress = Arc::new(Progress::default());
        let note = crate::media::Note::default();
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        let outcome = tauri::async_runtime::block_on(async {
            tokio::join!(
                async {
                    super::run(
                        &client,
                        job,
                        progress,
                        note,
                        cancel,
                        Arc::new(SpeedLimiter::new(0)),
                    )
                    .await
                },
                async {
                    notified.notified().await;
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    cancel2.cancel();
                }
            )
            .0
        });
        assert!(
            matches!(outcome, Ok(Outcome::Paused)),
            "stream::run returned {outcome:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn sensitive(request: &tiny_http::Request) -> String {
        let mut seen = String::new();
        for header in request.headers() {
            for name in ["cookie", "authorization", "referer", "proxy-authorization"] {
                if header.field.equiv(name) {
                    seen.push_str(&format!("{}={}\n", name, header.value.as_str()));
                }
            }
        }
        seen
    }

    #[test]
    fn stream_credentials_stay_on_the_source_origin() {
        type Seen = Arc<Mutex<std::collections::HashMap<String, String>>>;
        let secondary_seen: Seen = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let secondary = Server::http("127.0.0.1:0").unwrap();
        let ListenAddr::IP(secondary_addr) = secondary.server_addr() else {
            panic!("expected an IPv4 server address");
        };
        let secondary_base = format!("http://{secondary_addr}");
        {
            let seen = secondary_seen.clone();
            std::thread::spawn(move || {
                for request in secondary.incoming_requests() {
                    let seen = seen.clone();
                    std::thread::spawn(move || {
                        let path = request.url().to_string();
                        let headers = sensitive(&request);
                        seen.lock().unwrap().insert(path.clone(), headers);
                        let body: &[u8] = match path.as_str() {
                            "/cross" => b"cross",
                            "/key" => b"key",
                            "/redirected" => b"redirected",
                            _ => b"missing",
                        };
                        let _ = request.respond(answer(
                            if body == b"missing" { 404 } else { 200 },
                            body,
                            &[],
                        ));
                    });
                }
            });
        }

        let primary_seen: Seen = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let primary = Server::http("127.0.0.1:0").unwrap();
        let ListenAddr::IP(primary_addr) = primary.server_addr() else {
            panic!("expected an IPv4 server address");
        };
        let primary_base = format!("http://{primary_addr}");
        {
            let seen = primary_seen.clone();
            let secondary_base = secondary_base.clone();
            std::thread::spawn(move || {
                for request in primary.incoming_requests() {
                    let seen = seen.clone();
                    let secondary_base = secondary_base.clone();
                    std::thread::spawn(move || {
                        let path = request.url().to_string();
                        let headers = sensitive(&request);
                        seen.lock().unwrap().insert(path.clone(), headers);
                        if path == "/redirect" {
                            let mut response = answer(302, b"", &[]);
                            response.add_header(
                                Header::from_bytes(
                                    "Location",
                                    format!("{secondary_base}/redirected").as_bytes(),
                                )
                                .unwrap(),
                            );
                            let _ = request.respond(response);
                        } else {
                            let _ = request.respond(answer(200, b"same", &[]));
                        }
                    });
                }
            });
        }

        let client = swiftdl_engine::build_client().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            swiftdl_engine::header::COOKIE,
            HeaderValue::from_static("sid=same-origin"),
        );
        headers.insert(
            swiftdl_engine::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret"),
        );
        headers.insert(
            swiftdl_engine::header::PROXY_AUTHORIZATION,
            HeaderValue::from_static("Basic proxy-secret"),
        );
        headers.insert(
            swiftdl_engine::header::REFERER,
            format!("{primary_base}/page").parse().unwrap(),
        );
        let trusted = format!("{primary_base}/page");
        let f = Fetcher::new(
            client,
            &headers,
            Arc::new(SpeedLimiter::new(0)),
            CancellationToken::new(),
            trusted,
        );
        tauri::async_runtime::block_on(async {
            assert_eq!(f.get(&format!("{primary_base}/same"), None).await.unwrap(), b"same");
            assert_eq!(
                f.get(&format!("{secondary_base}/cross"), None).await.unwrap(),
                b"cross"
            );
            assert_eq!(
                f.get(&format!("{secondary_base}/key"), None).await.unwrap(),
                b"key"
            );
            assert_eq!(
                f.get(&format!("{primary_base}/redirect"), None)
                    .await
                    .unwrap(),
                b"redirected"
            );
        });
        let primary_seen = primary_seen.lock().unwrap();
        let same = primary_seen.get("/same").expect("same-origin request seen");
        assert!(same.contains("cookie=sid=same-origin"));
        assert!(same.contains("authorization=Bearer secret"));
        assert!(same.contains("proxy-authorization=Basic proxy-secret"));
        assert!(same.contains(&format!("referer={primary_base}/page")));
        let secondary_seen = secondary_seen.lock().unwrap();
        for path in ["/cross", "/key", "/redirected"] {
            let seen = secondary_seen.get(path).expect("cross-origin request seen");
            assert!(
                seen.is_empty(),
                "sensitive headers leaked to {path}: {seen:?}"
            );
        }
    }

    #[test]
    fn cross_origin_dash_and_aes_key_requests_receive_no_credentials() {
        type Seen = Arc<Mutex<std::collections::HashMap<String, String>>>;
        let secondary_seen: Seen = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let secondary = Server::http("127.0.0.1:0").unwrap();
        let ListenAddr::IP(secondary_addr) = secondary.server_addr() else {
            panic!("expected an IPv4 server address");
        };
        let secondary_base = format!("http://{secondary_addr}");
        {
            let seen = secondary_seen.clone();
            std::thread::spawn(move || {
                for request in secondary.incoming_requests() {
                    let path = request.url().to_string();
                    seen.lock().unwrap().insert(path.clone(), sensitive(&request));
                    let body = if path == "/key" {
                        vec![0u8; 16]
                    } else {
                        b"x".to_vec()
                    };
                    let _ = request.respond(answer(200, &body, &[]));
                }
            });
        }

        let primary = Server::http("127.0.0.1:0").unwrap();
        let ListenAddr::IP(primary_addr) = primary.server_addr() else {
            panic!("expected an IPv4 server address");
        };
        let primary_base = format!("http://{primary_addr}");
        let manifest = format!(
            r#"<MPD type="static" mediaPresentationDuration="PT8S"><Period><BaseURL>{secondary_base}/dash/</BaseURL><AdaptationSet mimeType="video/mp4"><SegmentTemplate timescale="1000" duration="4000" startNumber="1" initialization="init.mp4" media="seg-$Number%03d$.m4s"/><Representation id="v" bandwidth="1000"/></AdaptationSet></Period></MPD>"#
        );
        let hls = format!(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"{secondary_base}/key\",IV=0x00000000000000000000000000000000\n#EXTINF:4,\nseg0.ts\n"
        );
        {
            std::thread::spawn(move || {
                for request in primary.incoming_requests() {
                    let path = request.url().to_string();
                    let body = if path == "/manifest.mpd" {
                        manifest.clone()
                    } else if path == "/hls.m3u8" {
                        hls.clone()
                    } else {
                        "segment".to_string()
                    };
                    let _ = request.respond(answer(200, body.as_bytes(), &[]));
                }
            });
        }
        let client = swiftdl_engine::build_client().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            swiftdl_engine::header::COOKIE,
            HeaderValue::from_static("sid=source-only"),
        );
        headers.insert(
            swiftdl_engine::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer source-only"),
        );
        headers.insert(
            swiftdl_engine::header::PROXY_AUTHORIZATION,
            HeaderValue::from_static("Basic proxy-only"),
        );
        headers.insert(
            swiftdl_engine::header::REFERER,
            format!("{primary_base}/page").parse().unwrap(),
        );
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-cross-stream-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dash_job = Job {
            video: format!("dash:{primary_base}/manifest.mpd#v"),
            audio: None,
            dest: dir.join("dash.mp4"),
            headers: headers.clone(),
            source_url: format!("{primary_base}/page"),
        };
        let _ = tauri::async_runtime::block_on(super::run(
            &client,
            dash_job,
            Arc::new(Progress::default()),
            crate::media::Note::default(),
            CancellationToken::new(),
            Arc::new(SpeedLimiter::new(0)),
        ));
        let hls_job = Job {
            video: format!("{primary_base}/hls.m3u8"),
            audio: None,
            dest: dir.join("hls.mp4"),
            headers,
            source_url: format!("{primary_base}/page"),
        };
        let _ = tauri::async_runtime::block_on(super::run(
            &client,
            hls_job,
            Arc::new(Progress::default()),
            crate::media::Note::default(),
            CancellationToken::new(),
            Arc::new(SpeedLimiter::new(0)),
        ));
        let seen = secondary_seen.lock().unwrap();
        for path in [
            "/dash/init.mp4",
            "/dash/seg-001.m4s",
            "/dash/seg-002.m4s",
            "/key",
        ] {
            let headers = seen
                .get(path)
                .unwrap_or_else(|| panic!("no request reached {path}: {seen:?}"));
            assert!(
                headers.is_empty(),
                "sensitive headers leaked to {path}: {headers:?}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn foreign_stream_parts_directory_is_refused_untouched() {
        let playlist = "#EXTM3U\n#EXTINF:4,\nseg0.ts\n";
        let url = serve(move |_| answer(200, playlist.as_bytes(), &[]));
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-parts-owner-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("movie.mp4");
        let parts = dest.with_extension("parts");
        std::fs::create_dir_all(&parts).unwrap();
        let precious = parts.join("precious.txt");
        std::fs::write(&precious, b"precious").unwrap();
        let client = swiftdl_engine::build_client().unwrap();
        let job = Job {
            video: url.clone(),
            audio: None,
            dest,
            headers: HeaderMap::new(),
            source_url: url,
        };
        let result = tauri::async_runtime::block_on(super::run(
            &client,
            job,
            Arc::new(Progress::default()),
            crate::media::Note::default(),
            CancellationToken::new(),
            Arc::new(SpeedLimiter::new(0)),
        ));
        assert!(result.is_err());
        assert_eq!(std::fs::read(&precious).unwrap(), b"precious");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn joined_cancellation_removes_half_joined_and_keeps_pieces() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-joined-test-{}-{nanos}",
            std::process::id()
        ));
        let parts = dir.join("movie.parts");
        std::fs::create_dir_all(&parts).unwrap();
        let piece = parts.join("v-000000");
        std::fs::write(&piece, b"piece bytes").unwrap();
        let all = vec![(
            piece.clone(),
            super::Piece {
                url: "https://example.invalid/seg".into(),
                range: None,
                key: super::Key::None,
                seq: 0,
            },
        )];
        let joined = parts.join("v.joined");
        std::fs::write(&joined, b"half written").unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result =
            tauri::async_runtime::block_on(super::joined("v", &all, &parts, &cancel)).unwrap();
        assert!(result.is_none());
        assert!(!joined.exists());
        assert_eq!(std::fs::read(&piece).unwrap(), b"piece bytes");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn user_finish_named_file_is_never_touched() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-finish-user-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("movie.mp4");
        let user_file = dir.join("movie.swiftdl-finish.mp4");
        std::fs::write(&user_file, b"user's own file").unwrap();
        let parts = dest.with_extension("parts");
        std::fs::create_dir_all(&parts).unwrap();
        let video = parts.join("v.joined");
        std::fs::write(&video, b"not a video").unwrap();

        let cancel = CancellationToken::new();
        cancel.cancel();
        let paused = tauri::async_runtime::block_on(super::finish(
            &video,
            None,
            &dest,
            &parts,
            &cancel,
        ))
        .unwrap();
        assert!(matches!(paused, Outcome::Paused));
        assert_eq!(std::fs::read(&user_file).unwrap(), b"user's own file");

        let audio = parts.join("a.joined");
        std::fs::write(&audio, b"not audio").unwrap();
        let failed = tauri::async_runtime::block_on(super::finish(
            &video,
            Some(&audio),
            &dest,
            &parts,
            &CancellationToken::new(),
        ));
        assert!(failed.is_err());
        assert_eq!(std::fs::read(&user_file).unwrap(), b"user's own file");

        if let Some(ff) = crate::media::ffmpeg_path() {
            let valid = dir.join("valid.ts");
            let status = std::process::Command::new(&ff)
                .args([
                    "-y",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=16x16:rate=1:duration=1",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=1",
                    "-c:v",
                    "mpeg2video",
                    "-c:a",
                    "aac",
                    "-f",
                    "mpegts",
                ])
                .arg(&valid)
                .status();
            if status.is_ok_and(|status| status.success()) {
                let valid_video = parts.join("valid-v.joined");
                std::fs::copy(&valid, &valid_video).unwrap();
                let done = tauri::async_runtime::block_on(super::finish(
                    &valid_video,
                    None,
                    &dest,
                    &parts,
                    &CancellationToken::new(),
                ))
                .unwrap();
                assert!(matches!(done, Outcome::Completed), "{done:?}");
                assert_eq!(std::fs::read(&user_file).unwrap(), b"user's own file");
            }
        } else {
            let ok_video = parts.join("plain-v.joined");
            std::fs::write(&ok_video, b"plain video").unwrap();
            let done = tauri::async_runtime::block_on(super::finish(
                &ok_video,
                None,
                &dest,
                &parts,
                &CancellationToken::new(),
            ))
            .unwrap();
            assert!(matches!(done, Outcome::Completed), "{done:?}");
            assert_eq!(std::fs::read(&user_file).unwrap(), b"user's own file");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancelled_stream_drains_in_flight_writes() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let ListenAddr::IP(addr) = server.server_addr() else {
            panic!("expected an IPv4 server address");
        };
        let base = format!("http://{addr}");
        let body = Arc::new(b"blocked write".to_vec());
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let body = body.clone();
                std::thread::spawn(move || {
                    let path = request.url().to_string();
                    if path.starts_with("/playlist.m3u8") {
                        let text = "#EXTM3U\n#EXTINF:4,\nseg0.ts\n";
                        let _ = request.respond(answer(200, text.as_bytes(), &[]));
                    } else if path.ends_with(".ts") {
                        let _ = request.respond(answer(200, &body, &[]));
                    } else {
                        let _ = request.respond(answer(404, b"missing", &[]));
                    }
                });
            }
        });
        let client = swiftdl_engine::build_client().unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-drain-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("movie.mp4");
        let parts = dest.with_extension("parts");
        let entered: super::test_hooks::Gate = Arc::new((
            Mutex::new(false),
            std::sync::Condvar::new(),
        ));
        let release: super::test_hooks::Gate = Arc::new((
            Mutex::new(false),
            std::sync::Condvar::new(),
        ));
        *super::test_hooks::WRITE_GATE.lock().unwrap() =
            Some((parts.clone(), entered.clone(), release.clone()));
        let job = Job {
            video: format!("{base}/playlist.m3u8"),
            audio: None,
            dest,
            headers: HeaderMap::new(),
            source_url: format!("{base}/page"),
        };
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        let entered2 = entered.clone();
        let release2 = release.clone();
        let outcome = tauri::async_runtime::block_on(async {
            let mut running = Box::pin(super::run(
                &client,
                job,
                Arc::new(Progress::default()),
                crate::media::Note::default(),
                cancel,
                Arc::new(SpeedLimiter::new(0)),
            ));
            tokio::select! {
                result = &mut running => {
                    panic!("stream ended before the write gate was entered: {result:?}");
                }
                _ = async {
                    loop {
                        if *entered2.0.lock().unwrap() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                } => {}
            }
            cancel2.cancel();
            let early =
                tokio::time::timeout(Duration::from_millis(150), &mut running).await;
            assert!(
                early.is_err(),
                "run returned before the in-flight write finished"
            );
            {
                let (lock, condvar) = &*release2;
                *lock.lock().unwrap() = true;
                condvar.notify_all();
            }
            running.await
        });
        *super::test_hooks::WRITE_GATE.lock().unwrap() = None;
        assert!(matches!(outcome, Ok(Outcome::Paused)), "{outcome:?}");
        let piece = parts.join("v-000000");
        assert_eq!(std::fs::read(&piece).unwrap(), b"blocked write");
        let snapshot = || -> Vec<(String, Vec<u8>)> {
            let mut files: Vec<_> = std::fs::read_dir(&parts)
                .unwrap()
                .flatten()
                .map(|entry| {
                    (
                        entry.file_name().to_string_lossy().into_owned(),
                        std::fs::read(entry.path()).unwrap_or_default(),
                    )
                })
                .collect();
            files.sort_by(|a, b| a.0.cmp(&b.0));
            files
        };
        let before = snapshot();
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(snapshot(), before, "late writes changed the parts directory");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stream_parts_owner_tracks_task_identity() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-owner-identity-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("movie.mp4");
        let parts = dest.with_extension("parts");
        let owner_a = super::StreamOwner {
            magic: super::STREAM_OWNER_MAGIC.into(),
            dest: dest.to_string_lossy().into_owned(),
            source_url: "https://site.example/a/page".into(),
            video: "https://cdn.example/a.m3u8".into(),
            audio: None,
            pieces: vec!["v-000000\nhttps://cdn.example/a0.ts\nnone\nnone\n0".into()],
        };
        assert_eq!(
            super::ensure_owned_parts_dir(&dest, &owner_a).unwrap(),
            parts
        );
        let piece = parts.join("v-000000");
        std::fs::write(&piece, b"task A piece").unwrap();
        super::ensure_owned_parts_dir(&dest, &owner_a).unwrap();
        assert_eq!(std::fs::read(&piece).unwrap(), b"task A piece");

        let owner_b = super::StreamOwner {
            source_url: "https://site.example/b/page".into(),
            video: "https://cdn.example/b.m3u8".into(),
            pieces: vec!["v-000000\nhttps://cdn.example/b0.ts\nnone\nnone\n0".into()],
            ..owner_a
        };
        super::ensure_owned_parts_dir(&dest, &owner_b).unwrap();
        assert!(
            !piece.exists(),
            "task B must not reuse task A's pieces"
        );
        assert_eq!(
            super::read_stream_owner(&parts, &dest).unwrap(),
            owner_b
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stream_cleanup_removes_only_owned_parts_dirs() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-cleanup-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let dest = dir.join("owned.mp4");
        let owner = super::StreamOwner {
            magic: super::STREAM_OWNER_MAGIC.into(),
            dest: dest.to_string_lossy().into_owned(),
            source_url: "https://site.example/page".into(),
            video: "https://cdn.example/v.m3u8".into(),
            audio: None,
            pieces: Vec::new(),
        };
        let parts = super::ensure_owned_parts_dir(&dest, &owner).unwrap();
        std::fs::write(parts.join("v-000000"), b"piece").unwrap();
        super::cleanup(&dest);
        assert!(!parts.exists());

        let foreign = dir.join("foreign.mp4");
        let foreign_parts = foreign.with_extension("parts");
        std::fs::create_dir_all(&foreign_parts).unwrap();
        let precious = foreign_parts.join("precious.txt");
        std::fs::write(&precious, b"precious").unwrap();
        super::cleanup(&foreign);
        assert_eq!(std::fs::read(&precious).unwrap(), b"precious");
        assert!(foreign_parts.is_dir());
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod live {
    /// Downloads a real public stream: `cargo test live_hls -- --ignored --nocapture`
    /// with SWIFTDL_HLS_URL and SWIFTDL_HLS_OUT set.
    #[test]
    #[ignore]
    fn live_hls() {
        let url = std::env::var("SWIFTDL_HLS_URL").unwrap();
        let out = std::path::PathBuf::from(std::env::var("SWIFTDL_HLS_OUT").unwrap());
        let client = swiftdl_engine::build_client().unwrap();
        let progress = std::sync::Arc::new(swiftdl_engine::Progress::default());
        let start = std::time::Instant::now();
        let job = super::Job { video: url.clone(), audio: std::env::var("SWIFTDL_HLS_AUDIO").ok(), dest: out.clone(), headers: Default::default(), source_url: url };
        let r = tauri::async_runtime::block_on(super::run(
            &client,
            job,
            progress,
            Default::default(),
            Default::default(),
            std::sync::Arc::new(swiftdl_engine::SpeedLimiter::new(0)),
        ))
        .unwrap();
        println!("{r:?} in {:.1}s, {} bytes", start.elapsed().as_secs_f64(), std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0));
    }
}
