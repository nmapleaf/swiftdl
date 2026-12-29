//! Probing: one small request that tells us how big the file is, whether the
//! server supports byte ranges (i.e. we can split it), and what to call it.

use crate::download::{Client, ScopedCookie, get_following_redirects, origin};
use anyhow::{Result, bail};
use percent_encoding::percent_decode_str;
use reqwest::{StatusCode, header};

#[derive(Debug, Clone)]
pub struct RemoteFile {
    /// URL after following redirects; segment requests go straight here.
    pub url: String,
    pub size: Option<u64>,
    /// True when the server honours `Range` requests and reports a total size.
    pub resumable: bool,
    pub filename: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// Google Drive's normal share links answer with a "can't scan for viruses"
/// web page, not the file. This address serves the file itself.
fn direct_url(url: &str) -> String {
    let Ok(u) = reqwest::Url::parse(url) else { return url.to_string() };
    if u.host_str() != Some("drive.google.com") {
        return url.to_string();
    }
    let id = u.query_pairs().find(|(k, _)| k == "id").map(|(_, v)| v.into_owned()).or_else(|| {
        let mut parts = u.path_segments()?;
        (parts.next()? == "file" && parts.next()? == "d").then(|| parts.next().map(str::to_string)).flatten()
    });
    match id.filter(|i| !i.is_empty() && i.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')) {
        Some(id) => format!("https://drive.usercontent.google.com/download?id={id}&export=download&confirm=t"),
        None => url.to_string(),
    }
}

/// Asks for byte 0 only. A `206` with `Content-Range: bytes 0-0/N` proves
/// range support and gives the size. A `200` means the server ignored the
/// range, so we must download in a single stream.
pub async fn probe(client: &Client, url: &str, headers: &header::HeaderMap) -> Result<RemoteFile> {
    probe_with_cookies(client, url, headers, None).await
}

pub async fn probe_with_cookies(
    client: &Client,
    url: &str,
    headers: &header::HeaderMap,
    scoped_cookies: Option<&[ScopedCookie]>,
) -> Result<RemoteFile> {
    let target_url = direct_url(url);
    let trusted = [origin(url)];
    let mut resp = get_following_redirects(
        client,
        &target_url,
        headers,
        &trusted,
        Some("bytes=0-0"),
        scoped_cookies,
        None,
    )
    .await?;

    // Some endpoints reject `Range: bytes=0-0` even though a plain GET succeeds.
    if matches!(
        resp.status(),
        StatusCode::RANGE_NOT_SATISFIABLE | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
    ) {
        resp = get_following_redirects(
            client,
            &target_url,
            headers,
            &trusted,
            None,
            scoped_cookies,
            None,
        )
        .await?;
    }

    let status = resp.status();
    if !status.is_success() {
        bail!("server returned {status}");
    }

    let h = resp.headers();
    let (size, resumable) = if status == StatusCode::PARTIAL_CONTENT {
        let total = header_str(h, header::CONTENT_RANGE)
            .and_then(|s| s.rsplit('/').next())
            .and_then(|s| s.trim().parse::<u64>().ok());
        (total, total.is_some())
    } else {
        (resp.content_length(), false)
    };

    let final_url = resp.url().clone();
    let filename = header_str(h, header::CONTENT_DISPOSITION)
        .and_then(filename_from_disposition)
        .or_else(|| filename_from_url(&final_url))
        .map(|n| sanitize(&n))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "download.bin".to_string());

    // A web page where a file should be: a sign-in or "are you sure" page.
    // Saving it as the download would only leave a small broken file.
    let ctype = header_str(h, header::CONTENT_TYPE).unwrap_or("").to_ascii_lowercase();
    let attachment = header_str(h, header::CONTENT_DISPOSITION).is_some_and(|d| d.to_ascii_lowercase().contains("attachment"));
    let wants_html = [".html", ".htm", ".xhtml"].iter().any(|e| filename.to_ascii_lowercase().ends_with(e));
    if ctype.starts_with("text/html") && !attachment && !wants_html {
        bail!("This link opens a web page, not a file. The site may need you to sign in or confirm first.");
    }

    let remote = RemoteFile {
        url: final_url.to_string(),
        size,
        resumable,
        filename,
        etag: header_str(h, header::ETAG).map(str::to_string),
        last_modified: header_str(h, header::LAST_MODIFIED).map(str::to_string),
    };
    // Reading the one byte leaves the connection open, so the download's first
    // request can use it instead of connecting again.
    if status == StatusCode::PARTIAL_CONTENT && resp.content_length() == Some(1) {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), resp.bytes()).await;
    }
    Ok(remote)
}

fn header_str(h: &header::HeaderMap, name: header::HeaderName) -> Option<&str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

/// Handles both `filename*=UTF-8''na%20me.zip` (RFC 6266/5987) and
/// `filename="name.zip"`, preferring the encoded form.
fn filename_from_disposition(value: &str) -> Option<String> {
    let params: Vec<&str> = value.split(';').map(str::trim).collect();
    for p in &params {
        if p.to_ascii_lowercase().starts_with("filename*=") {
            let raw = &p["filename*=".len()..];
            let encoded = raw.splitn(3, '\'').nth(2).unwrap_or(raw);
            return Some(percent_decode_str(encoded.trim_matches('"')).decode_utf8_lossy().into_owned());
        }
    }
    for p in &params {
        if p.to_ascii_lowercase().starts_with("filename=") {
            return Some(p["filename=".len()..].trim_matches('"').to_string());
        }
    }
    None
}

fn filename_from_url(url: &reqwest::Url) -> Option<String> {
    let last = url.path_segments()?.filter(|s| !s.is_empty()).last()?;
    Some(percent_decode_str(last).decode_utf8_lossy().into_owned())
}

/// Strips characters Windows forbids in file names, plus any path parts.
fn sanitize(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    base.chars()
        .map(|c| if "<>:\"|?*".contains(c) || c.is_control() { '_' } else { c })
        .collect::<String>()
        .trim()
        .trim_end_matches('.')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_links_go_to_the_file() {
        let want = "https://drive.usercontent.google.com/download?id=AbC_1-x&export=download&confirm=t";
        assert_eq!(direct_url("https://drive.google.com/uc?id=AbC_1-x&export=download"), want);
        assert_eq!(direct_url("https://drive.google.com/file/d/AbC_1-x/view?usp=sharing"), want);
        assert_eq!(direct_url("https://drive.google.com/open?id=AbC_1-x"), want);
        assert_eq!(direct_url("https://example.com/uc?id=AbC_1-x"), "https://example.com/uc?id=AbC_1-x");
        assert_eq!(direct_url("https://drive.google.com/drive/folders/zzz"), "https://drive.google.com/drive/folders/zzz");
    }

    #[test]
    fn parses_disposition() {
        assert_eq!(filename_from_disposition(r#"attachment; filename="a b.zip""#).as_deref(), Some("a b.zip"));
        assert_eq!(
            filename_from_disposition("attachment; filename=x.bin; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf").as_deref(),
            Some("résumé.pdf")
        );
        assert_eq!(filename_from_disposition("inline"), None);
    }

    #[test]
    fn sanitizes() {
        assert_eq!(sanitize("../evil/na:me?.txt"), "na_me_.txt");
        assert_eq!(sanitize("trailing..."), "trailing");
    }

    #[tokio::test]
    async fn probe_falls_back_to_plain_get_on_416_without_content_length() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                if req.contains("\r\nrange:") {
                    let _ = s.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n");
                } else {
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
                    );
                }
            }
        });
        let client = crate::build_client().unwrap();
        let remote = probe(&client, &format!("http://127.0.0.1:{port}/stream.bin"), &header::HeaderMap::new()).await.unwrap();
        assert_eq!(remote.filename, "stream.bin");
        assert_eq!(remote.size, None);
        assert!(!remote.resumable);
    }

    #[tokio::test]
    async fn probe_reuses_the_connection_for_the_next_request() {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let data: Arc<Vec<u8>> = Arc::new((0..1000u32).map(|i| (i % 251) as u8).collect());
        let size = data.len() as u64;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let counted = accepts.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                counted.fetch_add(1, Ordering::SeqCst);
                let data = data.clone();
                std::thread::spawn(move || {
                    let mut writer = stream.try_clone().unwrap();
                    let mut reader = BufReader::new(stream);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut range = None;
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).unwrap_or(0) == 0 {
                                return;
                            }
                            if h == "\r\n" {
                                break;
                            }
                            if let Some(v) = h.to_ascii_lowercase().strip_prefix("range: bytes=") {
                                let v = v.trim().to_string();
                                if let Some((a, b)) = v.split_once('-') {
                                    range = Some((
                                        a.parse::<usize>().unwrap_or(0),
                                        b.parse::<usize>().unwrap_or(0),
                                    ));
                                }
                            }
                        }
                        let (a, b) = range.unwrap_or((0, data.len() - 1));
                        let end = b.min(data.len() - 1);
                        let body = &data[a.min(end)..=end];
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{end}/{}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                            data.len(),
                            body.len()
                        );
                        if writer.write_all(head.as_bytes()).is_err() {
                            return;
                        }
                        if writer.write_all(body).is_err() {
                            return;
                        }
                        let _ = writer.flush();
                    }
                });
            }
        });
        let client = crate::build_client().unwrap();
        let url = format!("http://127.0.0.1:{port}/file.bin");
        let first = probe(&client, &url, &header::HeaderMap::new()).await.unwrap();
        let second = probe(&client, &url, &header::HeaderMap::new()).await.unwrap();
        assert_eq!(first.size, Some(size));
        assert_eq!(second.size, Some(size));
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "the second request must reuse the kept-alive connection"
        );
    }
}
