//! A segment is a byte range `[pos, end)` still to be downloaded.
//!
//! `pos` moves forward as data is written. `end` can move *backward* when an
//! idle connection steals the second half of this range: that is dynamic
//! segmentation. Both live under one mutex so a write and a split can never
//! disagree about who owns a byte.

use std::fs::File;
use std::io;
use std::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub struct Segment {
    /// Where this segment began (for showing per-connection progress).
    start: u64,
    range: Mutex<(u64, u64)>,
    done: CancellationToken,
}

impl Segment {
    pub fn new(pos: u64, end: u64) -> Self {
        Self {
            start: pos,
            range: Mutex::new((pos, end)),
            done: CancellationToken::new(),
        }
    }

    pub fn range(&self) -> (u64, u64) {
        *self.range.lock().unwrap()
    }

    /// `(start, pos, end)`: began at `start`, has written up to `pos`, owns
    /// bytes up to `end`.
    pub fn span(&self) -> (u64, u64, u64) {
        let (pos, end) = self.range();
        (self.start, pos, end)
    }

    pub fn remaining(&self) -> u64 {
        let (pos, end) = self.range();
        end.saturating_sub(pos)
    }

    /// Resolves once this segment has been completely written.
    pub async fn finished(&self) {
        self.done.cancelled().await;
    }

    /// Writes as much of `data` as still belongs to this segment, straight
    /// to its final offset in the file. Returns `false` once the segment is
    /// complete (possibly early, because its tail was stolen), telling the
    /// caller to drop the connection.
    pub fn write_at(&self, file: &File, at: u64, data: &[u8]) -> io::Result<bool> {
        let mut r = self.range.lock().unwrap();
        let (mut pos, end) = *r;
        if pos >= end {
            return Ok(false);
        }
        if at > pos {
            return Err(io::Error::other(
                "a write would leave a gap in the file (this is a bug)",
            ));
        }
        let stop = end.min(at.saturating_add(data.len() as u64));
        if stop > pos {
            let from = (pos - at) as usize;
            let to = (stop - at) as usize;
            write_all_at(file, &data[from..to], pos)?;
            pos = stop;
            r.0 = pos;
        }
        if r.0 >= r.1 {
            self.done.cancel();
        }
        Ok(r.0 < r.1)
    }

    /// Gives away the back half of what is left and returns it as a new
    /// segment, or `None` if the remainder is too small to be worth a new
    /// connection.
    pub fn split(&self, min_half: u64) -> Option<Segment> {
        let mut r = self.range.lock().unwrap();
        let (pos, end) = *r;
        let remaining = end.saturating_sub(pos);
        if remaining < min_half * 2 {
            return None;
        }
        let mid = pos + remaining / 2;
        r.1 = mid;
        Some(Segment::new(mid, end))
    }
}

/// Splits `[0, size)` into `n` roughly equal segments, using fewer
/// connections when that would make any segment smaller than `min`.
pub fn initial_segments(size: u64, n: usize, min: u64) -> Vec<(u64, u64)> {
    let n = (n as u64).min(size / min.max(1)).max(1);
    let chunk = size / n;
    (0..n)
        .map(|i| {
            let start = i * chunk;
            let end = if i == n - 1 { size } else { start + chunk };
            (start, end)
        })
        .collect()
}

#[cfg(windows)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_split_covers_file() {
        let segs = initial_segments(1003, 4, 1);
        assert_eq!(segs.first().unwrap().0, 0);
        assert_eq!(segs.last().unwrap().1, 1003);
        for w in segs.windows(2) {
            assert_eq!(w[0].1, w[1].0);
        }
        assert_eq!(initial_segments(3, 8, 1).len(), 3);
        assert_eq!(initial_segments(1003, 4, 1000).len(), 1);
        assert_eq!(initial_segments(3000, 4, 1000).len(), 3);
    }

    #[test]
    fn split_halves_remaining() {
        let s = Segment::new(100, 300);
        let tail = s.split(10).unwrap();
        assert_eq!(s.range(), (100, 200));
        assert_eq!(tail.range(), (200, 300));
        assert!(Segment::new(0, 15).split(10).is_none());
    }

    #[tokio::test]
    async fn two_connections_can_share_a_segment() {
        use std::sync::Arc;
        let path = std::env::temp_dir().join(format!(
            "swiftdl-segment-race-{}.bin",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(100).unwrap();
        let seg = Arc::new(Segment::new(0, 100));

        let first = vec![0xAAu8; 40];
        assert!(seg.write_at(&file, 0, &first).unwrap());
        assert_eq!(seg.range(), (40, 100));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), seg.finished())
                .await
                .is_err(),
            "an unfinished segment must not signal finished"
        );

        // The second connection began at the same offset; its already
        // written prefix is skipped and only the new suffix is written.
        let second: Vec<u8> = (40..110u8).collect();
        assert!(seg.write_at(&file, 0, &second).unwrap());
        assert_eq!(seg.range(), (70, 100));

        // A write starting past the next byte would leave a hole.
        let err = seg.write_at(&file, 80, &[1]).unwrap_err();
        assert!(err.to_string().contains("would leave a gap"));

        // Data past the segment end is truncated, completing the segment.
        let tail = vec![0xCCu8; 50];
        assert!(!seg.write_at(&file, 70, &tail).unwrap());
        tokio::time::timeout(std::time::Duration::from_millis(100), seg.finished())
            .await
            .expect("finishing the segment must wake finished()");

        let got = std::fs::read(&path).unwrap();
        assert_eq!(got.len(), 100);
        assert_eq!(&got[..40], &first[..]);
        assert_eq!(&got[40..70], &second[40..70]);
        assert_eq!(&got[70..], &tail[..30]);
        drop(file);
        let _ = std::fs::remove_file(&path);
    }
}
