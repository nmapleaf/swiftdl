//! Detects connections that drag behind the rest and watches the last small
//! piece for help: a sliding window samples how fast each connection delivers
//! bytes, a crawling one is hung up so its worker can reconnect, and an idle
//! worker may race the tail of a slow piece.

use crate::segment::Segment;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Width of the sliding window used to measure a connection's speed.
const WINDOW: Duration = Duration::from_secs(3);
/// A connection that has received data is given this long before it can be
/// considered too slow.
const PATIENCE: Duration = Duration::from_secs(2);
/// A connection that has not received its first byte yet gets a little more.
const PATIENCE_SILENT: Duration = Duration::from_secs(5);
/// Replacements per worker are capped and their grace period doubles after
/// each one, so a slow server cannot trigger a replacement storm.
const MAX_DOUBLINGS: u32 = 5;
/// A connection slower than this fraction of the fastest one is crawling.
const SLOW: f64 = 0.15;
/// A connection with no new bytes for this long needs help on its last piece.
const TAIL: Duration = Duration::from_millis(500);
/// How long a freshly opened connection is left alone before help is offered.
const TAIL_GRACE: Duration = Duration::from_secs(1);

pub struct Conn {
    pub segment: Arc<Segment>,
    worker: usize,
    opened: Instant,
    received: AtomicU64,
    first_data: OnceLock<Instant>,
    samples: Mutex<VecDeque<(Instant, u64)>>,
    replace: CancellationToken,
}

impl Conn {
    fn new(worker: usize, segment: Arc<Segment>) -> Self {
        let now = Instant::now();
        Self {
            segment,
            worker,
            opened: now,
            received: AtomicU64::new(0),
            first_data: OnceLock::new(),
            samples: Mutex::new(VecDeque::from([(now, 0)])),
            replace: CancellationToken::new(),
        }
    }

    pub fn add(&self, bytes: usize) {
        self.received.fetch_add(bytes as u64, Ordering::Relaxed);
        let _ = self.first_data.set(Instant::now());
    }

    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    pub fn worker(&self) -> usize {
        self.worker
    }

    pub async fn replaced(&self) {
        self.replace.cancelled().await;
    }

    /// Records the cumulative byte count at `now`, keeping the sliding window
    /// bounded.
    pub fn sample(&self, now: Instant) {
        let received = self.received();
        let mut samples = self.samples.lock().unwrap();
        samples.push_back((now, received));
        while samples.len() > 2
            && now.saturating_duration_since(samples.front().unwrap().0) > WINDOW
        {
            samples.pop_front();
        }
    }

    /// Bytes per second over the samples still in the window.
    pub fn speed(&self, now: Instant) -> f64 {
        let samples = self.samples.lock().unwrap();
        let (Some(&(t0, b0)), Some(&(t1, b1))) = (samples.front(), samples.back()) else {
            return 0.0;
        };
        let end = if now > t1 { now } else { t1 };
        let elapsed = end.saturating_duration_since(t0).as_secs_f64();
        if elapsed <= 0.0 {
            return 0.0;
        }
        b1.saturating_sub(b0) as f64 / elapsed
    }

    fn idle_for(&self, now: Instant) -> Duration {
        let samples = self.samples.lock().unwrap();
        let mut last = None;
        for i in (1..samples.len()).rev() {
            if samples[i].1 > samples[i - 1].1 {
                last = Some(samples[i].0);
                break;
            }
        }
        let last = last
            .or_else(|| samples.front().map(|&(t, _)| t))
            .unwrap_or(self.opened);
        now.saturating_duration_since(last)
    }
}

#[derive(Default)]
pub struct Pace {
    conns: Mutex<Vec<Arc<Conn>>>,
    replaced: Mutex<HashMap<usize, u32>>,
}

impl Pace {
    pub fn open(&self, worker: usize, segment: Arc<Segment>) -> Arc<Conn> {
        let conn = Arc::new(Conn::new(worker, segment));
        self.conns.lock().unwrap().push(conn.clone());
        conn
    }

    pub fn close(&self, conn: &Arc<Conn>) {
        self.conns.lock().unwrap().retain(|c| !Arc::ptr_eq(c, conn));
    }

    pub fn active_count(&self) -> usize {
        self.conns.lock().unwrap().len()
    }

    /// Samples every live connection and, when `replace` is allowed, hangs up
    /// crawling ones so their workers can reconnect (possibly to a mirror).
    pub fn tick(&self, replace: bool) {
        let now = Instant::now();
        let conns = self.conns.lock().unwrap();
        for conn in conns.iter() {
            conn.sample(now);
        }
        if !replace || conns.len() < 2 {
            return;
        }
        let mut replaced = self.replaced.lock().unwrap();
        let judged: Vec<(f64, bool)> = conns
            .iter()
            .map(|conn| {
                let doublings = replaced.get(&conn.worker).copied().unwrap_or(0);
                let base = if conn.first_data.get().is_some() {
                    PATIENCE
                } else {
                    PATIENCE_SILENT
                };
                let grace = base * 2u32.pow(doublings.min(MAX_DOUBLINGS));
                let waited = match conn.first_data.get() {
                    Some(t) => now.saturating_duration_since(*t),
                    None => now.saturating_duration_since(conn.opened),
                };
                let can_replace = !conn.replace.is_cancelled()
                    && doublings < MAX_DOUBLINGS
                    && waited >= grace;
                (conn.speed(now), can_replace)
            })
            .collect();
        for index in crawling(&judged) {
            let conn = &conns[index];
            conn.replace.cancel();
            *replaced.entry(conn.worker).or_insert(0) += 1;
        }
    }

    /// True when nobody is working on `segment` or its only connection is
    /// stalling, so an idle worker should race the same piece.
    pub fn needs_help(&self, segment: &Arc<Segment>) -> bool {
        if segment.remaining() == 0 {
            return false;
        }
        let now = Instant::now();
        let conns = self.conns.lock().unwrap();
        let mine: Vec<&Arc<Conn>> = conns
            .iter()
            .filter(|c| Arc::ptr_eq(&c.segment, segment))
            .collect();
        match mine.as_slice() {
            [] => true,
            [conn] => {
                if now.saturating_duration_since(conn.opened) < TAIL_GRACE {
                    return false;
                }
                conn.sample(now);
                if conn.idle_for(now) >= TAIL {
                    return true;
                }
                let speed = conn.speed(now);
                let fastest = conns
                    .iter()
                    .filter(|c| !Arc::ptr_eq(&c.segment, segment))
                    .map(|c| c.speed(now))
                    .fold(0.0_f64, f64::max);
                fastest > 0.0 && speed < fastest * SLOW
            }
            _ => false,
        }
    }
}

/// Indices of connections that are crawling behind the fastest connection.
/// The bool says whether a connection may be replaced (its grace period has
/// passed and its worker still has replacements left).
fn crawling(conns: &[(f64, bool)]) -> Vec<usize> {
    let fastest = conns.iter().map(|(speed, _)| *speed).fold(0.0_f64, f64::max);
    conns
        .iter()
        .enumerate()
        .filter(|(_, (speed, can_replace))| *can_replace && *speed < fastest * SLOW)
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_crawling_connections_are_replaced() {
        let conns = [(100.0, true), (50.0, true), (10.0, true), (1.0, false), (0.0, true)];
        assert_eq!(crawling(&conns), vec![2, 4]);
        assert!(crawling(&[(10.0, true)]).is_empty());
        assert!(crawling(&[(0.0, true), (0.0, true)]).is_empty());
    }

    #[tokio::test]
    async fn a_piece_nobody_works_on_needs_help() {
        let pace = Pace::default();
        let seg = Arc::new(Segment::new(0, 1000));
        assert!(pace.needs_help(&seg));
        let conn = pace.open(0, seg.clone());
        assert!(
            !pace.needs_help(&seg),
            "a fresh connection is given time before help is sent"
        );
        pace.close(&conn);
        assert!(pace.needs_help(&seg));
        let finished = Arc::new(Segment::new(0, 0));
        assert!(!pace.needs_help(&finished));
    }

    #[test]
    fn a_crawling_connection_gets_replacement_signal_and_count() {
        let pace = Pace::default();
        let now = Instant::now();
        let slow_seg = Arc::new(Segment::new(0, 100));
        let fast_seg = Arc::new(Segment::new(100, 200));
        let aged = |worker: usize, seg: Arc<Segment>, bytes: u64, at: Instant| {
            let mut conn = Conn::new(worker, seg);
            conn.opened = at - PATIENCE - Duration::from_secs(1);
            let _ = conn.first_data.set(at - PATIENCE - Duration::from_secs(1));
            conn.received.store(bytes, Ordering::Relaxed);
            {
                let mut samples = conn.samples.lock().unwrap();
                samples.clear();
                samples.push_back((at - PATIENCE, 0));
            }
            Arc::new(conn)
        };
        let slow = aged(0, slow_seg, 1, now);
        let fast = aged(1, fast_seg, 1_000_000, now);
        {
            let mut conns = pace.conns.lock().unwrap();
            conns.push(slow.clone());
            conns.push(fast.clone());
        }
        assert_eq!(pace.active_count(), 2);
        pace.tick(false);
        assert!(!slow.replace.is_cancelled(), "limited mode keeps slow connections");
        pace.tick(true);
        assert!(slow.replace.is_cancelled(), "the slow connection gets a replacement signal");
        assert!(!fast.replace.is_cancelled(), "the fastest connection is left alone");
        assert_eq!(pace.replaced.lock().unwrap().get(&0), Some(&1));
        assert_eq!(pace.replaced.lock().unwrap().get(&1), None);
        pace.close(&slow);
        assert_eq!(pace.active_count(), 1);
        pace.close(&fast);
        assert_eq!(pace.active_count(), 0);
    }
}
