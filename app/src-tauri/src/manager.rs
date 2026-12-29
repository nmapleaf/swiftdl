//! The download list: queueing, persistence, live progress, and the bridge
//! between the engine and the UI. All state sits behind one mutex that is
//! never held across an `.await`.

use crate::power::{Action, Countdown, PowerEvent, Step};
use crate::settings::{normalize_update_interval, Settings};
use crate::update::{Update, UpdateSnapshot};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use swiftdl_engine::header::{HeaderMap, HeaderName, HeaderValue};
use swiftdl_engine::{CancellationToken, Client, Outcome, Progress, Request, SpeedLimiter};
use tauri::{AppHandle, Emitter, Runtime};

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Downloading,
    Paused,
    Completed,
    Error,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub id: u64,
    pub url: String,
    pub filename: String,
    pub path: PathBuf,
    pub size: Option<u64>,
    pub downloaded: u64,
    pub status: Status,
    pub error: Option<String>,
    pub category: String,
    pub added_at: u64,
    pub completed_at: Option<u64>,
    pub resumable: bool,
    /// Cookie/Referer/User-Agent captured by the browser extension. Kept so
    /// resuming still works on sites that need a login; cleared on completion.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// Missing byte ranges, for the connection map. Empty when complete or
    /// when the server can't do ranges.
    #[serde(default)]
    pub remaining: Vec<(u64, u64)>,
    /// Live `(start, pos, end)` per connection segment, for the download
    /// window's connection view.
    #[serde(default, skip_deserializing)]
    pub segments: Vec<(u64, u64, u64)>,
    /// Bytes per second, smoothed. Live only, not meaningful on disk.
    #[serde(default, skip_deserializing)]
    pub speed: f64,
    #[serde(default, skip_deserializing)]
    pub connections: usize,
    /// yt-dlp format for downloads from video sites (YouTube and others),
    /// which go through yt-dlp instead of the engine.
    #[serde(default)]
    pub format: Option<String>,
    /// For a torrent or magnet link: the files chosen (empty = all). Its
    /// presence marks the download as a torrent.
    #[serde(default)]
    pub torrent_files: Option<Vec<usize>>,
    /// Live status text, such as "Merging video and audio".
    #[serde(default, skip_deserializing)]
    pub note: Option<String>,
    /// SHA-256 the user gave to check the finished file against.
    #[serde(default)]
    pub checksum: Option<String>,
    /// Other addresses of the same file (from a Metalink).
    #[serde(default)]
    pub mirrors: Vec<String>,
    /// The finished file matched `checksum`.
    #[serde(default)]
    pub verified: bool,
}

/// A download sent by the browser extension, waiting for the user to
/// confirm it in the Add dialog.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Incoming {
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    /// A video's qualities, read by the extension from the page itself, so
    /// the New download window can show them without asking yt-dlp.
    #[serde(default)]
    pub qualities: Option<Vec<crate::media::Quality>>,
    /// Which of `qualities` the user clicked.
    #[serde(default)]
    pub pick: Option<usize>,
}

impl Incoming {
    /// A usable file name sent by the extension (e.g. a video page's title),
    /// if it has an extension; otherwise the server's name is better.
    pub fn suggested_name(&self) -> Option<String> {
        let name: String = self
            .filename
            .as_deref()?
            .chars()
            .map(|c| {
                if "<>:\"/\\|?*".contains(c) || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let name = name.trim().trim_end_matches('.').to_string();
        Path::new(&name).extension().is_some().then_some(name)
    }

    pub fn headers(&self) -> Vec<(String, String)> {
        let mut h = vec![];
        if let Some(c) = self.cookies.as_ref().filter(|c| !c.is_empty()) {
            h.push(("Cookie".into(), c.clone()));
        }
        if let Some(r) = self.referrer.as_ref().filter(|r| !r.is_empty()) {
            h.push(("Referer".into(), r.clone()));
        }
        if let Some(u) = self.user_agent.as_ref().filter(|u| !u.is_empty()) {
            h.push(("User-Agent".into(), u.clone()));
        }
        h
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddRequest {
    pub url: String,
    pub filename: String,
    pub dir: PathBuf,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// False adds it paused ("Download later").
    pub start: bool,
    /// Label of the window this was added from (the "New download"
    /// window), which then becomes the download's progress window.
    #[serde(default)]
    pub window: Option<String>,
    /// yt-dlp format, for a video-site download (see `Item::format`).
    #[serde(default)]
    pub format: Option<String>,
    /// Expected size, when known up front (video qualities).
    #[serde(default)]
    pub size: Option<u64>,
    /// SHA-256 to check the finished file against.
    #[serde(default)]
    pub checksum: Option<String>,
    /// Other addresses of the same file.
    #[serde(default)]
    pub mirrors: Vec<String>,
    /// A torrent: the files to download (see `Item::torrent_files`).
    #[serde(default)]
    pub torrent_files: Option<Vec<usize>>,
}

struct Running {
    path: PathBuf,
    cancel: CancellationToken,
    progress: Arc<Progress>,
    last: (u64, Instant),
    speed: f64,
    note: crate::media::Note,
}

struct Inner {
    items: Vec<Item>,
    settings: Settings,
    running: HashMap<u64, Running>,
    pending: Vec<Incoming>,
    /// Downloads caught from the browser, waiting in a "New download" window.
    confirms: HashMap<u64, Incoming>,
    next_confirm: u64,
    /// Download id -> label of the window showing its progress.
    windows: HashMap<u64, String>,
    /// Labels currently being constructed asynchronously by `windows::open_with_callback`.
    opening_windows: HashSet<String>,
    next_id: u64,
    dirty: bool,
    countdown: Option<ActiveCountdown>,
    next_countdown_id: u64,
    /// Bumped whenever settings change `when_done`, so an interrupted
    /// countdown never overwrites a newer user choice.
    when_done_gen: u64,
}

/// The sleep/shutdown countdown currently armed. It lives inside `Inner` so
/// starting, stepping, interrupting and cancelling it share one atomic lock.
struct ActiveCountdown {
    id: u64,
    countdown: Countdown,
    /// Snapshot of `Inner::when_done_gen` when this countdown began.
    when_done_gen: u64,
}

fn is_idle_locked(g: &Inner) -> bool {
    g.running.is_empty() && !g.items.iter().any(|i| i.status == Status::Queued)
}

/// Takes an active countdown under the `Inner` lock and restores the action
/// only when the user has not changed `when_done` since it began.
fn interrupt_countdown_locked(g: &mut Inner) -> Option<(u64, Option<Settings>)> {
    let active = g.countdown.take()?;
    if g.when_done_gen == active.when_done_gen {
        g.settings.when_done = active.countdown.action.setting().into();
        let settings = g.settings.clone();
        Some((active.id, Some(settings)))
    } else {
        Some((active.id, None))
    }
}

enum CountdownTick {
    Stale,
    Wait(Countdown),
    Busy(Option<(u64, Option<Settings>)>),
    Go,
}

/// Advances one awake second of the countdown with the `Inner` lock held.
fn tick_countdown_locked(g: &mut Inner, id: u64) -> CountdownTick {
    if g.countdown.as_ref().is_none_or(|active| active.id != id) {
        return CountdownTick::Stale;
    }
    let idle = is_idle_locked(g);
    let step = g
        .countdown
        .as_mut()
        .expect("active countdown checked above")
        .countdown
        .step(idle);
    match step {
        Step::Wait => CountdownTick::Wait(
            g.countdown
                .as_ref()
                .expect("active countdown still present")
                .countdown,
        ),
        Step::Busy => CountdownTick::Busy(interrupt_countdown_locked(g)),
        Step::Go => {
            // Commit the decision to go under the same lock: a cancel arriving
            // after this point must see None and return false.
            g.countdown = None;
            CountdownTick::Go
        }
    }
}

fn apply_settings_locked(g: &mut Inner, mut settings: Settings) {
    // Skipped versions are owned by set_skipped_update_version so a stale
    // full-settings form submission cannot undo a skip or a clear.
    settings.skipped_update_version = g.settings.skipped_update_version.clone();
    if g.settings.when_done != settings.when_done {
        g.when_done_gen = g.when_done_gen.wrapping_add(1);
    }
    g.settings = settings;
}

fn same_origin(a: &str, b: &str) -> bool {
    fn origin(value: &str) -> Option<(String, String, Option<u16>)> {
        let url = url::Url::parse(value).ok()?;
        Some((
            url.scheme().to_ascii_lowercase(),
            url.host_str()?.to_ascii_lowercase(),
            url.port_or_known_default(),
        ))
    }
    match (origin(a), origin(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

enum FinishedPower {
    Unchanged,
    ChangedOnly,
    Close,
    Countdown {
        id: u64,
        start: Countdown,
        replaced_id: Option<u64>,
    },
}

/// Consumes the one-shot `when_done` and arms the countdown in one critical
/// section, so a user setting change can never be overwritten by an older
/// countdown generation.
fn take_finished_power_locked(g: &mut Inner, completed: bool) -> FinishedPower {
    if !(completed && is_idle_locked(g) && g.settings.when_done != "nothing") {
        return FinishedPower::Unchanged;
    }
    let kind = std::mem::replace(&mut g.settings.when_done, "nothing".into());
    if kind == "close" {
        return FinishedPower::Close;
    }
    let Some(action) = Action::from_setting(&kind) else {
        return FinishedPower::ChangedOnly;
    };
    let start = Countdown::new(action);
    let replaced_id = g.countdown.take().map(|old| old.id);
    let id = g.next_countdown_id + 1;
    g.next_countdown_id = id;
    let when_done_gen = g.when_done_gen;
    g.countdown = Some(ActiveCountdown {
        id,
        countdown: start,
        when_done_gen,
    });
    FinishedPower::Countdown {
        id,
        start,
        replaced_id,
    }
}

/// Drives the background update check: a short first check after startup,
/// then the configured interval.
struct UpdateSchedule {
    next_due: Option<Instant>,
    last_interval: u32,
    last_disable_gen: u64,
}

impl UpdateSchedule {
    fn new() -> Self {
        Self {
            next_due: None,
            last_interval: 0,
            last_disable_gen: 0,
        }
    }

    /// Returns whether a check is due right now.
    fn step(&mut self, now: Instant, enabled: bool, interval_hours: u32, disable_gen: u64) -> bool {
        let hours = normalize_update_interval(interval_hours);
        if disable_gen != self.last_disable_gen {
            self.next_due = None;
            self.last_disable_gen = disable_gen;
        }
        if !enabled {
            self.next_due = None;
            self.last_interval = hours;
            return false;
        }
        match self.next_due {
            None => {
                self.next_due = Some(now + Duration::from_secs(5));
                self.last_interval = hours;
                false
            }
            Some(due) => {
                if hours != self.last_interval {
                    self.next_due =
                        Some(now + Duration::from_secs(u64::from(hours) * 3600));
                    self.last_interval = hours;
                    return false;
                }
                now >= due
            }
        }
    }

    fn mark_finished(&mut self, now: Instant, interval_hours: u32) {
        let hours = normalize_update_interval(interval_hours);
        self.last_interval = hours;
        self.next_due = Some(now + Duration::from_secs(u64::from(hours) * 3600));
    }

    fn defer(&mut self, now: Instant, wait: Duration) {
        self.next_due = Some(now + wait);
    }

    fn reset(&mut self) {
        self.next_due = None;
    }

    fn finish(&mut self, now: Instant, interval_hours: u32, disable_changed: bool) {
        if disable_changed {
            self.reset();
        } else {
            self.mark_finished(now, interval_hours);
        }
    }
}

pub struct DownloadManager<R: Runtime = tauri::Wry> {
    app: AppHandle<R>,
    client: Client,
    limiter: Arc<SpeedLimiter>,
    /// The tray's "Ignore speed limit" is on.
    limit_off: std::sync::atomic::AtomicBool,
    data_dir: PathBuf,
    /// Serializes reading the countdown state and updating always-on-top.
    /// Lock order: `power_ui_lock` then `inner`.
    power_ui_lock: Mutex<()>,
    /// Serializes snapshotting and emitting `"settings"` events.
    /// Lock order: `settings_emit_lock` then `inner`.
    settings_emit_lock: Mutex<()>,
    /// Serializes every write of `settings.json`. Always acquired outside `inner`.
    settings_io: Mutex<()>,
    /// Latest background/manual update check result. Innermost lock.
    latest_update: Mutex<UpdateSnapshot>,
    update_checking: AtomicBool,
    update_check_seq: AtomicU64,
    update_disable_gen: AtomicU64,
    update_config_gen: AtomicU64,
    inner: Mutex<Inner>,
}

impl<R: Runtime> DownloadManager<R> {
    pub fn new(
        app: AppHandle<R>,
        data_dir: PathBuf,
        default_download_dir: PathBuf,
    ) -> Result<Arc<Self>> {
        crate::media::cleanup_stale_lookups_in(&data_dir.join("cache"));
        std::fs::create_dir_all(&data_dir)?;
        let mut settings: Settings = load_json(&data_dir.join("settings.json")).unwrap_or_default();
        settings.tidy_categories();
        settings.update_interval_hours =
            normalize_update_interval(settings.update_interval_hours);
        settings.skipped_update_version = settings.skipped_update_version.trim().to_string();
        let forgot_power_action = settings.forget_power_action();
        if settings.download_dir.as_os_str().is_empty() {
            settings.download_dir = default_download_dir;
        }
        let mut items: Vec<Item> = load_json(&data_dir.join("downloads.json")).unwrap_or_default();
        for item in &mut items {
            // The app was closed mid-download: leave it paused, like IDM.
            if item.status == Status::Downloading {
                item.status = Status::Paused;
            }
            if item.status != Status::Completed && item.remaining.is_empty() {
                item.remaining = swiftdl_engine::saved_remaining(&item.path).unwrap_or_default();
            }
        }
        let next_id = items.iter().map(|i| i.id).max().unwrap_or(0) + 1;
        let mgr = Arc::new(Self {
            app,
            client: {
                crate::media::set_proxy(&settings.proxy);
                crate::media::set_bind(&settings.bind_address);
                swiftdl_engine::build_client_opts(&settings.proxy, &settings.bind_address)?
            },
            limit_off: std::sync::atomic::AtomicBool::new(false),
            limiter: Arc::new(SpeedLimiter::new(settings.speed_limit_kib * 1024)),
            data_dir,
            power_ui_lock: Mutex::new(()),
            settings_emit_lock: Mutex::new(()),
            settings_io: Mutex::new(()),
            latest_update: Mutex::new(UpdateSnapshot {
                seq: 0,
                update: None,
            }),
            update_checking: AtomicBool::new(false),
            update_check_seq: AtomicU64::new(0),
            update_disable_gen: AtomicU64::new(0),
            update_config_gen: AtomicU64::new(0),
            inner: Mutex::new(Inner {
                items,
                settings,
                running: HashMap::new(),
                pending: vec![],
                confirms: HashMap::new(),
                next_confirm: 1,
                windows: HashMap::new(),
                opening_windows: HashSet::new(),
                next_id,
                dirty: false,
                countdown: None,
                next_countdown_id: 0,
                when_done_gen: 0,
            }),
        });
        if forgot_power_action {
            let _io = mgr.settings_io.lock().unwrap();
            let settings = mgr.settings();
            if let Err(e) = save_json(&mgr.data_dir.join("settings.json"), &settings) {
                crate::log::line(&format!(
                    "could not save settings after clearing a leftover power action: {e}"
                ));
            }
        }
        Ok(mgr)
    }

    #[cfg(test)]
    fn test_manager() -> Arc<DownloadManager<tauri::test::MockRuntime>> {
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-manager-test-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let app = tauri::test::mock_app();
        DownloadManager::new(app.handle().clone(), dir, std::env::temp_dir()).unwrap()
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn app_handle(&self) -> &AppHandle<R> {
        &self.app
    }

    pub fn settings(&self) -> Settings {
        self.inner.lock().unwrap().settings.clone()
    }

    /// Samples the update checker's configuration and disable generation
    /// atomically under the same `inner` lock.
    fn update_checker_state(&self) -> (bool, u32, u64) {
        let g = self.inner.lock().unwrap();
        (
            g.settings.auto_check_updates,
            normalize_update_interval(g.settings.update_interval_hours),
            self.update_disable_gen.load(Ordering::SeqCst),
        )
    }

    pub fn latest_update(&self) -> UpdateSnapshot {
        self.latest_update.lock().unwrap().clone()
    }

    pub fn begin_update_check(&self) -> u64 {
        self.update_check_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Stores a check's result only when no newer check has started since it.
    pub fn commit_update_check(
        &self,
        seq: u64,
        update: Option<Update>,
        emit: bool,
    ) -> UpdateSnapshot {
        let (committed, snapshot) = {
            let mut current = self.latest_update.lock().unwrap();
            let committed = seq > current.seq;
            if committed {
                *current = UpdateSnapshot { seq, update };
            }
            (committed, current.clone())
        };
        if committed && emit {
            let _ = self.app.emit("update", &snapshot);
        }
        snapshot
    }

    /// Commits a background check only while auto-checking is still enabled
    /// and was never turned off since this check began. Returns None when the
    /// result must be discarded because of that toggle.
    pub fn commit_background_update_check(
        &self,
        seq: u64,
        start_disable_gen: u64,
        update: Option<Update>,
    ) -> Option<UpdateSnapshot> {
        // Lock order: inner -> latest_update (latest_update is always innermost).
        let g = self.inner.lock().unwrap();
        if !g.settings.auto_check_updates
            || self.update_disable_gen.load(Ordering::SeqCst) != start_disable_gen
        {
            return None;
        }
        let (committed, snapshot) = {
            let mut current = self.latest_update.lock().unwrap();
            let committed = seq > current.seq;
            if committed {
                *current = UpdateSnapshot { seq, update };
            }
            (committed, current.clone())
        };
        drop(g);
        if committed {
            let _ = self.app.emit("update", &snapshot);
        }
        Some(snapshot)
    }

    pub fn set_skipped_update_version(
        &self,
        version: String,
        only_if_empty: Option<bool>,
    ) -> Result<()> {
        let trimmed = version.trim().to_string();
        let only_if_empty = only_if_empty.unwrap_or(false);
        let _io = self.settings_io.lock().unwrap();
        let candidate = {
            let g = self.inner.lock().unwrap();
            if only_if_empty && !g.settings.skipped_update_version.is_empty() {
                return Ok(());
            }
            let mut candidate = g.settings.clone();
            candidate.skipped_update_version = trimmed.clone();
            candidate
        };
        save_json(&self.data_dir.join("settings.json"), &candidate)?;
        {
            let mut g = self.inner.lock().unwrap();
            g.settings.skipped_update_version = trimmed;
        }
        drop(_io);
        self.emit_latest_settings();
        Ok(())
    }

    pub fn snapshot(&self) -> Vec<Item> {
        self.inner.lock().unwrap().items.clone()
    }

    /// Where a file of this category goes by default.
    pub fn default_dir(&self, category: &str) -> PathBuf {
        self.settings().category_dir(category)
    }

    /// The category of a file name, by the extensions set in Settings.
    pub fn category(&self, filename: &str) -> String {
        self.settings().category_of(filename)
    }

    pub fn add(self: &Arc<Self>, req: AddRequest) -> u64 {
        let filename = req.filename.trim().to_string();
        let (id, interrupted) = {
            let mut g = self.inner.lock().unwrap();
            // Existing items own their final, `.part` and `.swiftdl` paths,
            // including paused items whose final file does not exist yet.
            // Allocate while holding the queue lock so two new IDs cannot
            // reserve the same path and truncate each other's progress.
            let occupied: HashSet<PathBuf> = g
                .items
                .iter()
                .map(|i| &i.path)
                .chain(g.running.values().map(|r| &r.path))
                .flat_map(|path| {
                    let mut state = path.as_os_str().to_owned();
                    state.push(".swiftdl");
                    let mut temp = state.clone();
                    temp.push(".tmp");
                    [
                        path.clone(),
                        swiftdl_engine::part_path(path),
                        PathBuf::from(state),
                        PathBuf::from(temp),
                        path.with_extension("parts"),
                    ]
                })
                .map(|p| path_key(&p))
                .collect();
            let path = available_dest(&req.dir, &filename, &occupied);
            let id = g.next_id;
            g.next_id += 1;
            let category = g.settings.category_of(&filename);
            g.items.push(Item {
                id,
                url: req.url,
                filename: path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or(filename.clone()),
                category,
                path,
                size: req.size,
                downloaded: 0,
                status: if req.start {
                    Status::Queued
                } else {
                    Status::Paused
                },
                error: None,
                added_at: now_ms(),
                completed_at: None,
                resumable: true,
                headers: req.headers,
                remaining: vec![],
                segments: vec![],
                speed: 0.0,
                connections: 0,
                format: req.format,
                torrent_files: req.torrent_files,
                note: None,
                checksum: req.checksum,
                mirrors: req.mirrors,
                verified: false,
            });
            if let Some(label) = req.window {
                g.windows.insert(id, label);
            }
            let interrupted = if !is_idle_locked(&g) {
                interrupt_countdown_locked(&mut g)
            } else {
                None
            };
            (id, interrupted)
        };
        self.finish_interrupted_countdown(interrupted);
        self.changed();
        self.schedule();
        id
    }

    pub fn pause(self: &Arc<Self>, ids: &[u64]) {
        {
            let mut g = self.inner.lock().unwrap();
            for id in ids {
                if let Some(r) = g.running.get(id) {
                    r.cancel.cancel(); // the task marks it paused when it stops
                } else if let Some(item) = g
                    .items
                    .iter_mut()
                    .find(|i| i.id == *id && i.status == Status::Queued)
                {
                    item.status = Status::Paused;
                }
            }
        }
        self.changed();
    }

    pub fn resume(self: &Arc<Self>, ids: &[u64]) {
        let interrupted = {
            let mut g = self.inner.lock().unwrap();
            for item in g.items.iter_mut().filter(|i| ids.contains(&i.id)) {
                if matches!(item.status, Status::Paused | Status::Error) {
                    item.status = Status::Queued;
                    item.error = None;
                }
            }
            if !is_idle_locked(&g) {
                interrupt_countdown_locked(&mut g)
            } else {
                None
            }
        };
        self.finish_interrupted_countdown(interrupted);
        self.changed();
        self.schedule();
    }

    pub fn remove(self: &Arc<Self>, ids: &[u64], delete_files: bool) {
        let (removed, running_ids): (Vec<Item>, HashSet<u64>) = {
            let mut g = self.inner.lock().unwrap();
            let running_ids: HashSet<u64> = ids
                .iter()
                .filter(|id| g.running.contains_key(id))
                .copied()
                .collect();
            for id in ids {
                if let Some(r) = g.running.get(id) {
                    r.cancel.cancel();
                }
            }
            let (gone, keep) = std::mem::take(&mut g.items)
                .into_iter()
                .partition(|i| ids.contains(&i.id));
            g.items = keep;
            (gone, running_ids)
        };
        for item in &removed {
            // Running ones clean up their own temp files when their task ends.
            if !running_ids.contains(&item.id) {
                remove_temp_files(&item.path);
            }
            if delete_files && item.status == Status::Completed {
                let _ = std::fs::remove_file(&item.path);
            }
        }
        self.changed();
    }

    /// Makes the computer's start-up list match the setting.
    pub fn apply_autostart(&self) {
        let want = self.settings().run_at_startup;
        let Some(launcher) = tauri::Manager::try_state::<
            tauri_plugin_autostart::AutoLaunchManager,
        >(&self.app)
        else {
            return;
        };
        match launcher.is_enabled() {
            Ok(now) if now != want => {
                if let Err(e) = if want {
                    launcher.enable()
                } else {
                    launcher.disable()
                } {
                    crate::log::line(&format!("could not change start with the computer: {e}"));
                }
            }
            Ok(_) => {}
            Err(e) => crate::log::line(&format!("could not read start with the computer: {e}")),
        }
    }

    pub fn set_settings(self: &Arc<Self>, mut settings: Settings) {
        settings.tidy_categories();
        settings.update_interval_hours =
            normalize_update_interval(settings.update_interval_hours);
        crate::media::set_proxy(&settings.proxy);
        crate::media::set_bind(&settings.bind_address);
        self.apply_limit(settings.speed_limit_kib);
        if let Err(e) = crate::browser::offer_extension(settings.offer_extension) {
            crate::log::line(&format!("could not update browser extension offer: {e:#}"));
        }
        // Only a submitted setting reaches this path: Cancel leaves native text alone.
        {
            let mut g = self.inner.lock().unwrap();
            let old_auto = g.settings.auto_check_updates;
            let old_interval = g.settings.update_interval_hours;
            apply_settings_locked(&mut g, settings.clone());
            let new_auto = g.settings.auto_check_updates;
            let new_interval = g.settings.update_interval_hours;
            if !new_auto {
                self.update_disable_gen.fetch_add(1, Ordering::SeqCst);
            }
            if old_auto != new_auto || old_interval != new_interval {
                self.update_config_gen.fetch_add(1, Ordering::SeqCst);
            }
        }
        if let Some(tray) = tauri::Manager::try_state::<crate::TrayLabels>(&self.app) {
            tray.update(&settings.language);
        }
        // Open windows (download windows) follow the theme at once.
        self.emit_latest_settings();
        self.apply_autostart();
        self.save();
        self.schedule();
    }

    fn emit_latest_settings(&self) {
        let _serial = self.settings_emit_lock.lock().unwrap();
        let settings = self.inner.lock().unwrap().settings.clone();
        let _ = self.app.emit("settings", &settings);
    }

    fn apply_limit(&self, kib: u64) {
        let off = self.limit_off.load(Ordering::Relaxed);
        self.limiter.set_rate(if off { 0 } else { kib * 1024 });
    }

    /// The tray's "Ignore speed limit": flips it, and returns whether it is on.
    pub fn toggle_limit(&self) -> bool {
        let off = !self.limit_off.fetch_xor(true, Ordering::Relaxed);
        let kib = self.inner.lock().unwrap().settings.speed_limit_kib;
        self.apply_limit(kib);
        off
    }

    /// A Metalink link: fetches the list, then downloads the file from all its
    /// mirrors, checking the checksum it lists. Returns the file's name and
    /// how many addresses it has.
    pub async fn add_metalink(self: &Arc<Self>, url: &str) -> Result<(String, usize), String> {
        let text = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?
            .text()
            .await
            .map_err(|e| e.to_string())?;
        let m = crate::metalink::parse(&text).map_err(|e| format!("{e:#}"))?;
        let dir = self.default_dir(&self.category(&m.name));
        let n = m.urls.len();
        self.add(AddRequest {
            url: m.urls[0].clone(),
            filename: m.name.clone(),
            dir,
            headers: vec![],
            start: true,
            window: None,
            format: None,
            size: m.size,
            torrent_files: None,
            checksum: m.sha256,
            mirrors: m.urls[1..].to_vec(),
        });
        Ok((m.name, n))
    }

    /// Moves a waiting download to the front of the queue.
    pub fn download_next(&self, id: u64) -> bool {
        let moved = {
            let mut g = self.inner.lock().unwrap();
            let pos = g
                .items
                .iter()
                .position(|i| i.id == id && i.status == Status::Queued);
            let first = g.items.iter().position(|i| i.status == Status::Queued);
            match (pos, first) {
                (Some(pos), Some(first)) => {
                    let item = g.items.remove(pos);
                    g.items.insert(first, item);
                    true
                }
                _ => false,
            }
        };
        if moved {
            self.changed();
            self.save();
        }
        moved
    }

    /// The chosen debrid service and its token.
    pub fn debrid(&self) -> (String, String) {
        let g = self.inner.lock().unwrap();
        (
            g.settings.debrid_provider.clone(),
            g.settings.debrid_token.clone(),
        )
    }

    pub fn item(&self, id: u64) -> Option<Item> {
        self.inner
            .lock()
            .unwrap()
            .items
            .iter()
            .find(|i| i.id == id)
            .cloned()
    }

    /// A download arrived from the browser extension. Like IDM, it gets its
    /// own small "New download" window rather than the main window.
    /// Starts looking a YouTube video up, so its download starts at once.
    pub fn prepare(self: &Arc<Self>, inc: &Incoming) {
        let (client, url, headers) = (self.client.clone(), inc.url.clone(), inc.headers());
        tauri::async_runtime::spawn(async move {
            let cancel = CancellationToken::new();
            crate::media::prepare(&client, &url, headers, &cancel).await
        });
    }

    pub fn incoming(self: &Arc<Self>, inc: Incoming) {
        self.prepare(&inc);
        // A new address for a paused or failed download (its link expired and
        // was clicked again on the page): that download continues instead.
        if !crate::media::is_media_url(&inc.url)
            && !crate::torrent::is_torrent(&inc.url, inc.filename.as_deref())
            && self.has_stopped_files()
        {
            let this = self.clone();
            tauri::async_runtime::spawn(async move {
                if !this.continue_with(&inc).await {
                    this.incoming_as_new(inc);
                }
            });
            return;
        }
        self.incoming_as_new(inc);
    }

    fn incoming_as_new(self: &Arc<Self>, inc: Incoming) {
        // Video sites always ask: there's a quality to choose.
        if self.settings().ask_before_download
            || crate::media::is_media_url(&inc.url)
            || crate::torrent::is_torrent(&inc.url, inc.filename.as_deref())
        {
            self.new_download_window(inc);
            return;
        }
        self.add_quiet(inc);
    }

    /// A link from an AI assistant (MCP) or a script: started straight away,
    /// with no window. Videos download at `quality` ("high" = up to 1080p,
    /// "best" or "audio"); files get their real name from the server first,
    /// and a fresh link for a stopped download continues it.
    pub fn add_unattended(
        self: &Arc<Self>,
        url: &str,
        quality: Option<&str>,
    ) -> Result<(), String> {
        let url = url.trim();
        if !(url.starts_with("http://")
            || url.starts_with("https://")
            || url.starts_with("ftp://")
            || url.starts_with("magnet:"))
        {
            return Err("Only http, https, ftp and magnet links".into());
        }
        let inc = Incoming {
            url: url.to_string(),
            filename: None,
            referrer: None,
            cookies: None,
            user_agent: None,
            qualities: None,
            pick: None,
        };
        let quality = match quality.unwrap_or("high") {
            q @ ("high" | "best" | "audio") => q.to_string(),
            other => {
                return Err(format!(
                    "Unknown quality \"{other}\": use high, best or audio"
                ));
            }
        };
        if crate::torrent::is_torrent(url, None) {
            // A torrent's files are chosen in its window.
            self.new_download_window(inc);
        } else if crate::media::is_media_url(url) {
            self.prepare(&inc);
            self.add_video_quietly(inc, quality);
        } else {
            self.add_quiet(inc);
        }
        Ok(())
    }

    /// Links pasted in bulk (a list, or a pattern like `file[01-50].zip`):
    /// each is probed for its name and started, without a window per file.
    pub fn add_links(self: &Arc<Self>, text: &str) -> usize {
        let links = crate::batch::expand_links(text);
        for url in &links {
            let inc = Incoming {
                url: url.clone(),
                filename: None,
                referrer: None,
                cookies: None,
                user_agent: None,
                qualities: None,
                pick: None,
            };
            if crate::media::is_media_url(url) || crate::torrent::is_torrent(url, None) {
                self.new_download_window(inc);
            } else {
                self.add_quiet(inc);
            }
        }
        links.len()
    }

    /// Probes for the real file name, then starts the download right away.
    fn add_quiet(self: &Arc<Self>, inc: Incoming) {
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            if this.has_stopped_files() && this.continue_with(&inc).await {
                return;
            }
            let headers = inc.headers();
            // The engine only speaks http(s); an ftp:// address names its file itself.
            let probed = if crate::ftp::is_ftp(&inc.url) {
                crate::ftp::file_name(&inc.url)
            } else {
                swiftdl_engine::probe(&this.client, &inc.url, &to_header_map(&headers))
                    .await
                    .ok()
                    .map(|r| r.filename)
            };
            let filename = inc
                .suggested_name()
                .or(probed)
                .unwrap_or_else(|| "download.bin".into());
            let dir = this.default_dir(&this.category(&filename));
            this.add(AddRequest {
                url: inc.url,
                filename,
                dir,
                headers,
                start: true,
                window: None,
                format: None,
                size: None,
                torrent_files: None,
                checksum: None,
                mirrors: vec![],
            });
        });
    }

    /// Opens a "New download" window for `inc`.
    /// The videos picked from a playlist, each as its own download in the chosen
    /// shape ("high", "best" or "audio"). Returns how many were added.
    pub fn add_playlist(self: &Arc<Self>, entries: &[(String, String)], mode: &str) -> usize {
        let (format, ext, category) = crate::media::playlist_format(mode);
        for (url, title) in entries {
            self.add(AddRequest {
                url: url.clone(),
                filename: format!("{}.{ext}", clean_name(title)),
                dir: self.default_dir(category),
                headers: vec![],
                start: true,
                window: None,
                format: Some(format.to_string()),
                size: None,
                torrent_files: None,
                checksum: None,
                mirrors: vec![],
            });
        }
        entries.len()
    }

    /// A video link: opens the New download window to choose a quality, unless
    /// Settings says to start straight away with a default.
    pub fn new_download_window(self: &Arc<Self>, inc: Incoming) {
        let mode = self.settings().video_default;
        if mode != "ask"
            && crate::media::is_media_url(&inc.url)
            && !crate::torrent::is_torrent(&inc.url, inc.filename.as_deref())
        {
            self.add_video_quietly(inc, mode);
            return;
        }
        self.open_confirm_window(inc);
    }

    /// Looks up the video's qualities (the extension may have sent them), picks
    /// one by the default, and starts. If anything goes wrong, the window opens
    /// so the person can see why and choose.
    fn add_video_quietly(self: &Arc<Self>, inc: Incoming, mode: String) {
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            let found: Result<(String, Vec<crate::media::Quality>), String> =
                match inc.qualities.clone().filter(|q| !q.is_empty()) {
                    Some(q) => Ok((inc.filename.clone().unwrap_or_default(), q)),
                    None => crate::media::probe(&this.client, &inc.url, inc.headers())
                        .await
                        .map(|i| (i.title, i.qualities))
                        .map_err(|e| format!("{e:#}")),
                };
            let picked = found.ok().and_then(|(title, qs)| {
                // A quality chosen on the page beats the default.
                let at = inc
                    .pick
                    .filter(|&n| n < qs.len())
                    .or_else(|| pick_quality(&qs, &mode))?;
                Some((title, qs[at].clone()))
            });
            let Some((title, q)) = picked else {
                this.open_confirm_window(inc);
                return;
            };
            let name = format!(
                "{}.{}",
                clean_name(if title.trim().is_empty() {
                    "video"
                } else {
                    &title
                }),
                q.ext
            );
            let category = if matches!(
                q.ext.as_str(),
                "m4a" | "mp3" | "opus" | "ogg" | "webm" | "aac" | "flac"
            ) && q.label == "Audio only"
            {
                "Music"
            } else {
                "Video"
            };
            let dir = this.default_dir(category);
            this.add(AddRequest {
                url: inc.url.clone(),
                filename: name,
                dir,
                headers: inc.headers(),
                start: true,
                window: None,
                format: Some(q.format),
                size: q.size,
                torrent_files: None,
                checksum: None,
                mirrors: vec![],
            });
        });
    }

    fn open_confirm_window(&self, inc: Incoming) {
        let language = self.settings().language;
        let token = {
            let mut g = self.inner.lock().unwrap();
            let token = g.next_confirm;
            g.next_confirm += 1;
            g.confirms.insert(token, inc);
            token
        };
        if let Err(e) = crate::windows::open(
            &self.app,
            &format!("new-{token}"),
            &format!("confirm={token}"),
            crate::i18n::saved_text(&language, "download.new"),
        ) {
            crate::log::line(&format!("could not open the New download window: {e:#}"));
        }
    }

    pub fn take_pending(&self) -> Vec<Incoming> {
        std::mem::take(&mut self.inner.lock().unwrap().pending)
    }

    /// What a "New download" window was opened for.
    pub fn confirm_info(&self, token: u64) -> Option<Incoming> {
        self.inner.lock().unwrap().confirms.get(&token).cloned()
    }

    pub fn forget_confirm(&self, token: u64) {
        self.inner.lock().unwrap().confirms.remove(&token);
    }

    /// Decides whether auto-opening a per-download progress window is helpful.
    /// Avoids spamming popups when a batch starts together, while a queue is
    /// draining, or when a progress window is already open.
    fn should_open_progress_window(starting: usize, queued: usize, open_windows: usize) -> bool {
        starting == 1 && queued == 0 && open_windows == 0
    }

    /// Claims progress windows to auto-open while holding the manager lock,
    /// recording them in `opening_windows` so concurrent starts cannot each
    /// spawn their own window before the first async `WebviewWindowBuilder`
    /// registers with Tauri.
    fn claim_progress_windows(&self, ids: &[u64]) -> Vec<(u64, String, String)> {
        use tauri::Manager as _;
        let mut g = self.inner.lock().unwrap();
        if !g.settings.show_progress_window {
            return vec![];
        }
        let queued = g.items.iter().filter(|i| i.status == Status::Queued).count();
        let open_windows = g
            .windows
            .values()
            .filter(|label| {
                g.opening_windows.contains(*label) || self.app.get_webview_window(label).is_some()
            })
            .count();
        if !Self::should_open_progress_window(ids.len(), queued, open_windows) {
            return vec![];
        }
        let missing: Vec<u64> = ids
            .iter()
            .copied()
            .filter(|id| {
                g.windows.get(id).is_none_or(|label| {
                    !g.opening_windows.contains(label)
                        && self.app.get_webview_window(label).is_none()
                })
            })
            .collect();
        missing
            .into_iter()
            .map(|id| {
                let label = format!("dl-{id}");
                g.windows.insert(id, label.clone());
                g.opening_windows.insert(label.clone());
                let title = g
                    .items
                    .iter()
                    .find(|i| i.id == id)
                    .map(|i| i.filename.clone())
                    .unwrap_or_default();
                (id, label, title)
            })
            .collect()
    }

    /// Opens (or keeps) the progress window for a single newly started
    /// download, unless the user turned that off or a batch/queue is running.
    fn open_progress_windows(self: &Arc<Self>, ids: &[u64]) {
        let to_open = self.claim_progress_windows(ids);
        for (id, label, title) in to_open {
            let this = Arc::clone(self);
            let label_done = label.clone();
            if let Err(e) = crate::windows::open_with_callback(
                &self.app,
                &label,
                &format!("id={id}"),
                &title,
                move |ok| {
                    let mut g = this.inner.lock().unwrap();
                    g.opening_windows.remove(&label_done);
                    if !ok && g.windows.get(&id).is_some_and(|l| l == &label_done) {
                        g.windows.remove(&id);
                    }
                },
            ) {
                let mut g = self.inner.lock().unwrap();
                g.opening_windows.remove(&label);
                if g.windows.get(&id).is_some_and(|l| l == &label) {
                    g.windows.remove(&id);
                }
                crate::log::line(&format!("could not open the download window: {e:#}"));
            }
        }
    }

    /// Starts queued downloads until `max_concurrent` are running.
    fn schedule(self: &Arc<Self>) {
        type StartJob = (
            u64,
            Request,
            Kind,
            Arc<Progress>,
            crate::media::Note,
            CancellationToken,
        );
        let (to_start, interrupted): (
            Vec<StartJob>,
            Option<(u64, Option<Settings>)>,
        ) = {
            let mut g = self.inner.lock().unwrap();
            let to_start = {
                let Inner {
                    items,
                    running,
                    settings,
                    ..
                } = &mut *g;
                // A start time in the future holds the whole queue.
                let held = settings.start_at > now_ms();
                let free = if held {
                    0
                } else {
                    settings.max_concurrent.max(1).saturating_sub(running.len())
                };
                let connections = settings.connections;
                items
                    .iter_mut()
                    .filter(|i| i.status == Status::Queued)
                    .take(free)
                    .map(|item| {
                        let id = item.id;
                        item.status = Status::Downloading;
                        let req = Request {
                            url: item.url.clone(),
                            dest: item.path.clone(),
                            connections,
                            headers: to_header_map(&item.headers),
                            restart: false,
                            mirrors: item.mirrors.clone(),
                            max_request: None,
                        };
                        let progress = Arc::new(Progress::default());
                        progress
                            .downloaded
                            .store(item.downloaded, Ordering::Relaxed);
                        progress
                            .total
                            .store(item.size.unwrap_or(0), Ordering::Relaxed);
                        let cancel = CancellationToken::new();
                        let note = crate::media::Note::default();
                        running.insert(
                            id,
                            Running {
                                path: item.path.clone(),
                                cancel: cancel.clone(),
                                progress: progress.clone(),
                                last: (item.downloaded, Instant::now()),
                                speed: 0.0,
                                note: note.clone(),
                            },
                        );
                        let kind = match (&item.torrent_files, &item.format) {
                            _ if crate::ftp::is_ftp(&item.url) => Kind::Ftp,
                            (Some(files), _) => Kind::Torrent(files.clone()),
                            (None, Some(format)) => Kind::Media(format.clone()),
                            (None, None) => Kind::File,
                        };
                        (id, req, kind, progress, note, cancel)
                    })
                    .collect::<Vec<StartJob>>()
            };
            let interrupted = if !is_idle_locked(&g) {
                interrupt_countdown_locked(&mut g)
            } else {
                None
            };
            (to_start, interrupted)
        };
        self.finish_interrupted_countdown(interrupted);
        if to_start.is_empty() {
            return;
        }
        self.open_progress_windows(&to_start.iter().map(|t| t.0).collect::<Vec<_>>());
        for (id, req, kind, progress, note, cancel) in to_start {
            let this = self.clone();
            tauri::async_runtime::spawn(async move {
                let check_note = note.clone();
                let result = match kind {
                    // A stream picked in the extension: our own downloader.
                    Kind::Media(format) if crate::stream::parse_format(&format).is_some() => {
                        let (video, audio) =
                            match crate::stream::parse_format(&format).unwrap_or_default() {
                                // Audio only: the sound track is the one to download.
                                (None, Some(a)) => (Some(a), None),
                                other => other,
                            };
                        let job = crate::stream::Job {
                            video: video.unwrap_or_else(|| req.url.clone()),
                            audio,
                            dest: req.dest.clone(),
                            headers: req.headers.clone(),
                            source_url: req.url.clone(),
                        };
                        crate::stream::run(
                            &this.client,
                            job,
                            progress,
                            note,
                            cancel,
                            this.limiter.clone(),
                        )
                        .await
                    }
                    Kind::Media(format) => {
                        let headers = req
                            .headers
                            .iter()
                            .filter_map(|(k, v)| {
                                Some((k.as_str().to_string(), v.to_str().ok()?.to_string()))
                            })
                            .collect();
                        let job = crate::media::Job {
                            url: req.url.clone(),
                            format,
                            dest: req.dest.clone(),
                            cache_dir: this.data_dir.join("cache"),
                            headers,
                            extras: this.settings().video_extras(),
                        };
                        crate::media::run(
                            &this.client,
                            job,
                            progress,
                            note,
                            cancel,
                            this.limiter.clone(),
                        )
                        .await
                    }
                    Kind::Torrent(files) => {
                        // A torrent saves into a folder; `dest` is its name inside it.
                        let dir = req.dest.parent().map(Path::to_path_buf).unwrap_or_default();
                        let seed = crate::torrent::Seed::from_setting(&this.settings().seed_until);
                        let job = crate::torrent::Job {
                            url: req.url.clone(),
                            headers: req.headers.clone(),
                            dir,
                            files,
                            seed,
                        };
                        crate::torrent::run(
                            &this.client,
                            job,
                            progress,
                            note,
                            cancel,
                            this.limiter.clone(),
                        )
                        .await
                    }
                    Kind::Ftp => {
                        crate::ftp::run(req.url.clone(), req.dest.clone(), progress, cancel).await
                    }
                    Kind::File => {
                        // A file-hosting link goes through Real-Debrid, when set up.
                        let mut req = req;
                        let (service, token) = this.debrid();
                        match crate::debrid::resolve(&this.client, &service, &token, &req.url).await
                        {
                            Ok(Some(direct)) => {
                                req.url = direct.url;
                                req.headers = Default::default();
                                swiftdl_engine::run(
                                    &this.client,
                                    &req,
                                    progress,
                                    cancel,
                                    this.limiter.clone(),
                                )
                                .await
                            }
                            Ok(None) => {
                                swiftdl_engine::run(
                                    &this.client,
                                    &req,
                                    progress,
                                    cancel,
                                    this.limiter.clone(),
                                )
                                .await
                            }
                            Err(e) => Err(e),
                        }
                    }
                };
                let result = this.verify(id, result, &check_note).await;
                this.finish(id, result);
            });
        }
        self.changed();
    }

    fn finish(self: &Arc<Self>, id: u64, result: Result<Outcome>) {
        let mut notify = None;
        let mut completed = false;
        let mut unpack: Option<PathBuf> = None;
        {
            let mut g = self.inner.lock().unwrap();
            let running = g.running.remove(&id);
            let removed_path_in_use = running.as_ref().is_some_and(|r| {
                let key = path_key(&r.path);
                g.items.iter().any(|i| path_key(&i.path) == key)
            });
            let notify_enabled = g.settings.notify_on_complete;
            let extract_enabled = g.settings.extract_archives;
            let language = g.settings.language.clone();
            match g.items.iter_mut().find(|i| i.id == id) {
                None => {
                    // Removed while running: drop what it left behind.
                    if let Some(r) = &running {
                        if !removed_path_in_use {
                            remove_temp_files(&r.path);
                        }
                    }
                }
                Some(item) => {
                    if let Some(r) = &running {
                        item.downloaded = r.progress.downloaded.load(Ordering::Relaxed);
                        let total = r.progress.total.load(Ordering::Relaxed);
                        if total > 0 {
                            item.size = Some(total);
                        }
                        item.resumable = r.progress.resumable.load(Ordering::Relaxed);
                        item.remaining = r.progress.remaining.lock().unwrap().clone();
                        item.segments = r.progress.segments.lock().unwrap().clone();
                    }
                    item.speed = 0.0;
                    item.connections = 0;
                    item.note = None;
                    match result {
                        Ok(Outcome::Completed) => {
                            completed = true;
                            if extract_enabled
                                && item.torrent_files.is_none()
                                && crate::extract::is_archive(&item.filename)
                            {
                                unpack = Some(item.path.clone());
                            }
                            item.status = Status::Completed;
                            item.completed_at = Some(now_ms());
                            item.size = item.size.or(Some(item.downloaded));
                            item.downloaded = item.size.unwrap_or(item.downloaded);
                            item.headers.clear();
                            item.remaining.clear();
                            if notify_enabled {
                                notify = Some(item.filename.clone());
                            }
                        }
                        Ok(Outcome::Paused) => item.status = Status::Paused,
                        Err(e) => {
                            item.status = Status::Error;
                            let plain = item.format.is_none() && item.torrent_files.is_none();
                            item.error = Some(explain_error(
                                &format!("{e:#}"),
                                plain && item.downloaded > 0,
                                &language,
                            ));
                            crate::log::line(&format!(
                                "download {} failed ({}): {e:#}",
                                item.filename, item.url
                            ));
                        }
                    }
                }
            }
        }
        if let Some(name) = notify {
            use tauri_plugin_notification::NotificationExt;
            let language = self.settings().language;
            let _ = self
                .app
                .notification()
                .builder()
                .title(crate::i18n::saved_text(&language, "download.complete"))
                .body(name)
                .show();
        }
        if let Some(path) = unpack {
            let app = self.app.clone();
            std::thread::spawn(move || {
                use tauri_plugin_notification::NotificationExt;
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let result = crate::extract::unpack(&path);
                // Settings saved while extracting still decide this notification.
                let language = tauri::Manager::state::<Arc<DownloadManager<R>>>(&app)
                    .settings()
                    .language;
                match result {
                    Ok(dir) => {
                        crate::log::line(&format!("unpacked {name} into {}", dir.display()));
                        let _ = app
                            .notification()
                            .builder()
                            .title(crate::i18n::saved_text(&language, "download.unpacked"))
                            .body(crate::i18n::unpacked_body(
                                &language,
                                &name,
                                &dir.display().to_string(),
                            ))
                            .show();
                    }
                    Err(e) => {
                        crate::log::line(&format!("couldn't unpack {name}: {e:#}"));
                        let _ = app
                            .notification()
                            .builder()
                            .title(crate::i18n::saved_text(&language, "download.unpackFailed"))
                            .body(format!("{name}: {e}"))
                            .show();
                    }
                }
            });
        }
        self.changed();
        self.save();
        self.schedule();
        // "When all downloads finish": once nothing is running or waiting.
        let action = {
            let mut g = self.inner.lock().unwrap();
            take_finished_power_locked(&mut g, completed)
        };
        match action {
            FinishedPower::Unchanged => {}
            FinishedPower::ChangedOnly => {
                self.save();
                self.emit_latest_settings();
            }
            FinishedPower::Close => {
                self.save();
                self.emit_latest_settings();
                crate::log::line("all downloads finished: close");
                crate::windows::remember_main(&self.app, true);
                self.app.exit(0);
            }
            FinishedPower::Countdown {
                id,
                start,
                replaced_id,
            } => {
                self.save();
                self.emit_latest_settings();
                self.start_power_countdown(id, start, replaced_id);
            }
        }
    }

    /// Checks a finished file against the SHA-256 the user gave, if any.
    async fn verify(
        self: &Arc<Self>,
        id: u64,
        result: Result<Outcome>,
        note: &crate::media::Note,
    ) -> Result<Outcome> {
        if !matches!(result, Ok(Outcome::Completed)) {
            return result;
        }
        let Some((want, path)) = self
            .item(id)
            .and_then(|i| i.checksum.clone().map(|c| (c, i.path.clone())))
        else {
            return result;
        };
        *note.lock().unwrap() = Some("Checking the file".into());
        match tauri::async_runtime::spawn_blocking(move || sha256_file(&path)).await {
            Ok(Ok(got)) if got.eq_ignore_ascii_case(want.trim()) => {
                if let Some(i) = self
                    .inner
                    .lock()
                    .unwrap()
                    .items
                    .iter_mut()
                    .find(|i| i.id == id)
                {
                    i.verified = true;
                }
                result
            }
            Ok(Ok(got)) => Err(anyhow::anyhow!(
                "The file's SHA-256 doesn't match. Expected {}, got {got}. It may be corrupted or not the file you meant.",
                want.trim()
            )),
            _ => Err(anyhow::anyhow!(
                "The file finished, but couldn't be read to check it."
            )),
        }
    }

    /// Paused or failed plain-file downloads that could take a new address.
    fn stopped_files(&self) -> Vec<(u64, PathBuf, String, String)> {
        let g = self.inner.lock().unwrap();
        g.items
            .iter()
            .filter(|i| {
                matches!(i.status, Status::Paused | Status::Error)
                    && i.format.is_none()
                    && i.torrent_files.is_none()
                    && i.size.is_some()
            })
            .map(|i| (i.id, i.path.clone(), i.filename.clone(), i.url.clone()))
            .collect()
    }

    fn has_stopped_files(&self) -> bool {
        !self.stopped_files().is_empty()
    }

    /// Automatic link refresh: `inc` must resolve to the original URL of a
    /// stopped item with only one recognized short-lived token changed. It
    /// also needs the same filename, size and strong ETag. Arbitrary query
    /// changes, timestamps, weak ETags or name and size alone create an
    /// independent queue item; no other item's bytes can be inherited.
    async fn continue_with(self: &Arc<Self>, inc: &Incoming) -> bool {
        let stopped = self.stopped_files();
        if stopped.is_empty() {
            return false;
        }
        let headers = inc.headers();
        let header_map = to_header_map(&headers);
        let probe = swiftdl_engine::probe(&self.client, &inc.url, &header_map);
        let Ok(Ok(remote)) = tokio::time::timeout(Duration::from_secs(10), probe).await else {
            return false;
        };
        let names: Vec<String> = [Some(remote.filename.clone()), inc.suggested_name()]
            .into_iter()
            .flatten()
            .map(|n| plain_name(&n))
            .collect();
        let Some((id, name)) = stopped
            .into_iter()
            .find_map(|(id, path, filename, old_url)| {
                match swiftdl_engine::saved_match_for_url(&path, &remote, &old_url, &inc.url) {
                    Some(true) if names.contains(&plain_name(&filename)) => Some((id, filename)),
                    _ => None,
                }
            })
        else {
            return false;
        };
        if let Err(e) = self.set_url_parts(id, &inc.url, Some(headers)) {
            crate::log::line(&format!("could not continue {name} with its new link: {e}"));
            return false;
        }
        crate::log::line(&format!("continued {name} with a new link"));
        use tauri_plugin_notification::NotificationExt;
        let saved = &self.settings().language;
        let _ = self
            .app
            .notification()
            .builder()
            .title(crate::i18n::saved_text(saved, "download.continue"))
            .body(crate::i18n::continue_body(saved, &name))
            .show();
        true
    }

    /// Replaces a stopped download's address (an expired link, refreshed) and
    /// resumes it where it left off.
    pub fn set_url(self: &Arc<Self>, id: u64, url: &str) -> Result<(), String> {
        self.set_url_parts(id, url, None)
    }

    fn set_url_parts(
        self: &Arc<Self>,
        id: u64,
        url: &str,
        headers: Option<Vec<(String, String)>>,
    ) -> Result<(), String> {
        let url = url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("That isn't a web link".into());
        }
        let interrupted = {
            let mut g = self.inner.lock().unwrap();
            {
                let Some(item) = g.items.iter_mut().find(|i| i.id == id) else {
                    return Err("Download not found".into());
                };
                if item.format.is_some() || item.torrent_files.is_some() {
                    return Err("Only regular file downloads can change address".into());
                }
                if !matches!(item.status, Status::Paused | Status::Error) {
                    return Err("Pause the download first".into());
                }
                if let Some(headers) = headers {
                    // Validate the item before replacing either its URL or captured
                    // credentials. An empty set removes stale cookies and referrers.
                    item.headers = headers;
                } else if !same_origin(&item.url, url) {
                    // A manually chosen cross-origin link must not receive the
                    // old site's credentials; keep harmless headers such as UA.
                    item.headers.retain(|(name, _)| {
                        !matches!(
                            name.to_ascii_lowercase().as_str(),
                            "cookie" | "authorization" | "proxy-authorization" | "referer"
                        )
                    });
                }
                item.url = url.to_string();
                item.error = None;
                item.status = Status::Queued;
                swiftdl_engine::rebase_saved(&item.path, url);
            }
            if !is_idle_locked(&g) {
                interrupt_countdown_locked(&mut g)
            } else {
                None
            }
        };
        self.finish_interrupted_countdown(interrupted);
        self.changed();
        self.schedule();
        Ok(())
    }

    fn finish_interrupted_countdown(&self, interrupted: Option<(u64, Option<Settings>)>) {
        let Some((id, restored_settings)) = interrupted else {
            return;
        };
        self.sync_keep_on_top();
        crate::log::line("a new download started; cancelled sleep/shutdown");
        let _ = self.app.emit(
            "power",
            PowerEvent {
                id,
                countdown: None,
            },
        );
        if restored_settings.is_some() {
            self.save();
            self.emit_latest_settings();
        }
    }

    pub fn cancel_power(&self, id: Option<u64>) -> bool {
        let active = {
            let mut g = self.inner.lock().unwrap();
            match g.countdown.as_ref() {
                Some(active) if id.is_none_or(|want| want == active.id) => g.countdown.take(),
                _ => None,
            }
        };
        let Some(active) = active else {
            return false;
        };
        self.sync_keep_on_top();
        crate::log::line("cancelled the sleep/shutdown countdown");
        let _ = self.app.emit(
            "power",
            PowerEvent {
                id: active.id,
                countdown: None,
            },
        );
        true
    }

    fn keep_on_top(&self, on: bool) {
        use tauri::Manager as _;
        if let Some(w) = self.app.get_webview_window("main") {
            let _ = w.set_always_on_top(on);
        }
    }

    fn sync_keep_on_top(&self) {
        let _guard = self.power_ui_lock.lock().unwrap();
        let active = self.inner.lock().unwrap().countdown.is_some();
        self.keep_on_top(active);
    }

    fn has_active_countdown(&self) -> bool {
        self.inner.lock().unwrap().countdown.is_some()
    }

    fn is_countdown_active(&self, id: u64) -> bool {
        self.inner
            .lock()
            .unwrap()
            .countdown
            .as_ref()
            .is_some_and(|active| active.id == id)
    }

    /// Sleep and shutdown wait 60 seconds while the user can cancel; a new
    /// download also cancels and restores the setting.
    fn start_power_countdown(
        self: &Arc<Self>,
        id: u64,
        start: Countdown,
        replaced_id: Option<u64>,
    ) {
        use tauri_plugin_notification::NotificationExt;
        let action = start.action;
        crate::log::line(&format!(
            "all downloads finished: {}",
            action.setting()
        ));
        if let Some(old_id) = replaced_id {
            let _ = self.app.emit(
                "power",
                PowerEvent {
                    id: old_id,
                    countdown: None,
                },
            );
        }
        if !self.is_countdown_active(id) {
            return;
        }
        let language = self.settings().language;
        let _ = self
            .app
            .notification()
            .builder()
            .title(crate::i18n::saved_text(&language, "download.allFinished"))
            .body(crate::i18n::power_text(&language, action.setting()))
            .show();
        {
            let guard = self.power_ui_lock.lock().unwrap();
            let current = self
                .inner
                .lock()
                .unwrap()
                .countdown
                .as_ref()
                .is_some_and(|active| active.id == id);
            if !current {
                drop(guard);
                self.sync_keep_on_top();
                return;
            }
            crate::show_main_window(&self.app);
            self.keep_on_top(true);
            let still_current = self
                .inner
                .lock()
                .unwrap()
                .countdown
                .as_ref()
                .is_some_and(|active| active.id == id);
            if !still_current {
                drop(guard);
                self.sync_keep_on_top();
                return;
            }
        }
        let _ = self.app.emit(
            "power",
            PowerEvent {
                id,
                countdown: Some(start),
            },
        );
        let this = self.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let tick = {
                let mut g = this.inner.lock().unwrap();
                tick_countdown_locked(&mut g, id)
            };
            match tick {
                CountdownTick::Stale => return,
                CountdownTick::Wait(snapshot) => {
                    let _ = this.app.emit(
                        "power",
                        PowerEvent {
                            id,
                            countdown: Some(snapshot),
                        },
                    );
                }
                CountdownTick::Busy(interrupted) => {
                    this.finish_interrupted_countdown(interrupted);
                    return;
                }
                CountdownTick::Go => {
                    let _ = this.app.emit(
                        "power",
                        PowerEvent {
                            id,
                            countdown: None,
                        },
                    );
                    this.sync_keep_on_top();
                    this.save();
                    crate::log::line(&format!("{} now", action.setting()));
                    if let Err(e) = action.execute() {
                        crate::log::line(&format!("could not {}: {e}", action.setting()));
                    }
                    return;
                }
            }
        });
    }

    /// Starts the held queue once its start time has come.
    fn check_start_time(self: &Arc<Self>) {
        let due = {
            let mut g = self.inner.lock().unwrap();
            if g.settings.start_at != 0 && now_ms() >= g.settings.start_at {
                g.settings.start_at = 0;
                true
            } else {
                false
            }
        };
        if due {
            self.save();
            self.emit_latest_settings();
            self.schedule();
        }
    }

    /// Called every 500 ms: copies live progress into items, computes
    /// speeds, and pushes a snapshot to the UI when something changed.
    pub fn tick(&self, n: u64) {
        let (snapshot, active) = {
            let mut g = self.inner.lock().unwrap();
            let Inner {
                items,
                running,
                dirty,
                ..
            } = &mut *g;
            let now = Instant::now();
            for (id, r) in running.iter_mut() {
                let done = r.progress.downloaded.load(Ordering::Relaxed);
                let dt = now.duration_since(r.last.1).as_secs_f64();
                if dt > 0.0 {
                    let instant = done.saturating_sub(r.last.0) as f64 / dt;
                    r.speed = if r.speed == 0.0 {
                        instant
                    } else {
                        r.speed * 0.6 + instant * 0.4
                    };
                }
                r.last = (done, now);
                if let Some(item) = items.iter_mut().find(|i| i.id == *id) {
                    item.downloaded = done;
                    let total = r.progress.total.load(Ordering::Relaxed);
                    if total > 0 {
                        item.size = Some(total);
                    }
                    item.speed = r.speed;
                    item.connections = r.progress.connections.load(Ordering::Relaxed);
                    item.remaining = r.progress.remaining.lock().unwrap().clone();
                    item.segments = r.progress.segments.lock().unwrap().clone();
                    item.note = r.note.lock().unwrap().clone();
                }
            }
            let active = !running.is_empty();
            if !active && !*dirty {
                return;
            }
            *dirty = false;
            (items.clone(), active)
        };
        self.taskbar_progress(&snapshot);
        let _ = self.app.emit("downloads", snapshot);
        if active && n % 10 == 0 {
            self.save();
        }
    }

    /// Progress on taskbar buttons (#28): the main window shows all running
    /// downloads together, and each download's own window shows that download,
    /// so it's there when the main window is closed to the tray. A bar while
    /// sizes are known, a pulse while they aren't.
    fn taskbar_progress(&self, items: &[Item]) {
        use tauri::Manager;
        use tauri::window::{ProgressBarState, ProgressBarStatus};
        static LAST: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);
        const NONE: u64 = u64::MAX;
        const PULSE: u64 = u64::MAX - 1;
        fn state(running: &[&Item]) -> u64 {
            let (done, total) = running
                .iter()
                .filter_map(|i| i.size.filter(|s| *s > 0).map(|s| (i.downloaded.min(s), s)))
                .fold((0u64, 0u64), |a, b| (a.0 + b.0, a.1 + b.1));
            match (running.is_empty(), total) {
                (true, _) => NONE,
                (false, 0) => PULSE,
                (false, t) => done * 100 / t,
            }
        }
        let running: Vec<&Item> = items
            .iter()
            .filter(|i| i.status == Status::Downloading)
            .collect();
        let mut wanted = vec![("main".to_string(), state(&running))];
        {
            let g = self.inner.lock().unwrap();
            for (id, label) in &g.windows {
                let one: Vec<&Item> = running.iter().copied().filter(|i| i.id == *id).collect();
                wanted.push((label.clone(), state(&one)));
            }
        }
        let mut last = LAST.lock().unwrap();
        let last = last.get_or_insert_with(HashMap::new);
        last.retain(|label, _| wanted.iter().any(|(l, _)| l == label));
        for (label, s) in wanted {
            if last.insert(label.clone(), s) == Some(s) {
                continue;
            }
            let Some(w) = self.app.get_webview_window(&label) else {
                // Not open (yet): try again on the next tick.
                last.remove(&label);
                continue;
            };
            let bar = match s {
                NONE => ProgressBarState {
                    status: Some(ProgressBarStatus::None),
                    progress: None,
                },
                PULSE => ProgressBarState {
                    status: Some(ProgressBarStatus::Indeterminate),
                    progress: None,
                },
                p => ProgressBarState {
                    status: Some(ProgressBarStatus::Normal),
                    progress: Some(p),
                },
            };
            let _ = w.set_progress_bar(bar);
        }
    }

    fn changed(&self) {
        self.inner.lock().unwrap().dirty = true;
    }

    pub fn save(&self) {
        let _io = self.settings_io.lock().unwrap();
        let (items, settings) = {
            let g = self.inner.lock().unwrap();
            (g.items.clone(), g.settings.clone())
        };
        let _ = save_json(&self.data_dir.join("downloads.json"), &items);
        let _ = save_json(&self.data_dir.join("settings.json"), &settings);
    }

    pub fn start_ticker(self: &Arc<Self>) {
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(500));
            for n in 0u64.. {
                tick.tick().await;
                this.check_start_time();
                this.tick(n);
            }
        });
        self.schedule();
    }

    pub fn start_update_checker(self: &Arc<Self>) {
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            let mut schedule = UpdateSchedule::new();
            loop {
                tick.tick().await;
                let now = Instant::now();
                let (enabled, hours, disable_gen) = this.update_checker_state();
                if !schedule.step(now, enabled, hours, disable_gen) {
                    continue;
                }
                if this
                    .update_checking
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    schedule.defer(now, Duration::from_secs(5));
                    continue;
                }
                let start_disable_gen = disable_gen;
                let start_config_gen = this.update_config_gen.load(Ordering::SeqCst);
                let seq = this.begin_update_check();
                let result = crate::update::check(this.client()).await;
                this.update_checking.store(false, Ordering::SeqCst);
                let disable_changed =
                    this.update_disable_gen.load(Ordering::SeqCst) != start_disable_gen;
                if disable_changed {
                    schedule.finish(Instant::now(), hours, true);
                    continue;
                }
                let hours_now =
                    if this.update_config_gen.load(Ordering::SeqCst) != start_config_gen {
                        this.inner.lock().unwrap().settings.update_interval_hours
                    } else {
                        hours
                    };
                schedule.finish(Instant::now(), hours_now, false);
                let Ok(update) = result else {
                    continue;
                };
                match this.commit_background_update_check(seq, start_disable_gen, update) {
                    Some(snapshot) => match &snapshot.update {
                        Some(u) => crate::log::line(&format!(
                            "update: found version {} (can_install: {})",
                            u.version, u.can_install
                        )),
                        None => crate::log::line("update: no newer release"),
                    },
                    None => schedule.reset(),
                }
            }
        });
    }
}

/// How a download is fetched.
enum Kind {
    File,
    /// An ftp:// address.
    Ftp,
    /// A video site, through yt-dlp, with this format.
    Media(String),
    /// A torrent or magnet link, with these files (empty = all).
    Torrent(Vec<usize>),
}

pub fn to_header_map(headers: &[(String, String)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(k), Ok(v)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            map.insert(k, v);
        }
    }
    map
}

/// A failure in plain words. A started file whose server now refuses it
/// (401, 403, 410) almost always has a link that expired, and the fix is
/// clicking it on the site again, which continues it (`continue_with`).
fn explain_error(msg: &str, resumable_progress: bool, language: &str) -> String {
    let refused = ["401", "403", "410"].iter().any(|code| {
        msg.contains(&format!("returned {code}")) || msg.contains(&format!("got {code}"))
    });
    if refused && resumable_progress {
        crate::i18n::expired_link_error(language, msg)
    } else {
        msg.to_string()
    }
}

/// A file name to compare by: lowercase, without the " (2)" that a name
/// already taken in the folder gets.
fn plain_name(name: &str) -> String {
    let name = name.trim().to_lowercase();
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name.as_str(), ""),
    };
    let stem = match stem.strip_suffix(')').and_then(|s| s.rsplit_once(" (")) {
        Some((base, n)) if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => base,
        _ => stem,
    };
    format!("{stem}{ext}")
}

/// Reserves a fresh path for a new queue item. Unlike `resolve_dest`, a new
/// ID never adopts an orphaned or another item's partial download.
/// Windows' default folders are case-insensitive even though PathBuf's Eq
/// is not. Reserve queue paths with the same case semantics as that folder.
fn path_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    return PathBuf::from(path.to_string_lossy().to_lowercase());
    #[cfg(not(windows))]
    path.to_path_buf()
}

fn available_dest(dir: &Path, filename: &str, occupied: &HashSet<PathBuf>) -> PathBuf {
    let base = dir.join(filename);
    let stem = base.file_stem().unwrap_or_default().to_string_lossy();
    let ext = base
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (0..)
        .map(|i| {
            if i == 0 {
                base.clone()
            } else {
                base.with_file_name(format!("{stem} ({i}){ext}"))
            }
        })
        .find(|path| {
            let mut state = path.as_os_str().to_owned();
            state.push(".swiftdl");
            let mut temp = state.clone();
            temp.push(".tmp");
            let parts = path.with_extension("parts");
            !occupied.contains(&path_key(path))
                && !occupied.contains(&path_key(&swiftdl_engine::part_path(path)))
                && !occupied.contains(&path_key(&PathBuf::from(&state)))
                && !occupied.contains(&path_key(&PathBuf::from(&temp)))
                && !occupied.contains(&path_key(&parts))
                && !path.exists()
                && !swiftdl_engine::part_path(path).exists()
                && !PathBuf::from(state).exists()
                && !PathBuf::from(temp).exists()
                && !parts.exists()
        })
        .unwrap()
}

fn remove_temp_files(path: &Path) {
    crate::media::cleanup(path);
    crate::stream::cleanup(path);
    let _ = std::fs::remove_file(swiftdl_engine::part_path(path));
    let mut state = path.as_os_str().to_owned();
    state.push(".swiftdl");
    let _ = std::fs::remove_file(PathBuf::from(state));
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn load_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn save_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod checksum_tests {
    #[test]
    fn hashes_a_file() {
        let p = std::env::temp_dir().join("swiftdl-sha-test.txt");
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(
            super::sha256_file(&p).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_file(p);
    }
}

/// The quality a default means: "audio" is sound only, "best" the first (highest)
/// video, "high" the best up to 1080p that isn't HDR.
fn pick_quality(qs: &[crate::media::Quality], mode: &str) -> Option<usize> {
    let height = |q: &crate::media::Quality| {
        q.label
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|d| d.parse::<u32>().ok())
    };
    let video = |q: &crate::media::Quality| q.label != "Audio only";
    match mode {
        "audio" => qs.iter().position(|q| q.label == "Audio only"),
        "best" => qs.iter().position(video),
        _ => qs
            .iter()
            .position(|q| {
                video(q) && !q.label.contains("HDR") && height(q).is_some_and(|h| h <= 1080)
            })
            .or_else(|| qs.iter().position(video)),
    }
}

/// A file name from a video's title: no characters Windows refuses, no extension left over.
pub fn clean_name(title: &str) -> String {
    let t = title.trim();
    let t = match t.rsplit_once('.') {
        Some((stem, ext))
            if (2..=4).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
                && !stem.is_empty() =>
        {
            stem
        }
        _ => t,
    };
    let cleaned: String = t
        .chars()
        .map(|c| {
            if "\\/:*?\"<>|".contains(c) || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = cleaned.chars().take(120).collect();
    let cut = cut.trim().trim_end_matches('.').to_string();
    if cut.is_empty() { "video".into() } else { cut }
}

#[cfg(test)]
mod video_default_tests {
    use super::*;
    use crate::media::Quality;

    fn q(label: &str, ext: &str) -> Quality {
        Quality {
            label: label.into(),
            format: format!("f-{label}"),
            ext: ext.into(),
            size: None,
        }
    }

    #[test]
    fn picks_by_default() {
        let qs = [
            q("2160p HDR", "mp4"),
            q("2160p", "mp4"),
            q("1080p60", "mp4"),
            q("1080p HDR", "mp4"),
            q("720p", "mp4"),
            q("Audio only", "m4a"),
        ];
        assert_eq!(
            pick_quality(&qs, "high"),
            Some(2),
            "best up to 1080p, never HDR by default"
        );
        assert_eq!(pick_quality(&qs, "best"), Some(0));
        assert_eq!(pick_quality(&qs, "audio"), Some(5));
        assert_eq!(
            pick_quality(&[q("4320p", "mp4")], "high"),
            Some(0),
            "nothing at or under 1080p: take the first video"
        );
        assert_eq!(pick_quality(&[q("720p", "mp4")], "audio"), None);
    }

    #[test]
    fn names_from_titles() {
        assert_eq!(
            clean_name("Noor, Khan - Aarzu (Official Music Video).mp4"),
            "Noor, Khan - Aarzu (Official Music Video)"
        );
        assert_eq!(clean_name("a/b: c*d?"), "a b c d");
        assert_eq!(
            clean_name("Version 2.0"),
            "Version 2.0",
            "a long tail after the dot isn't an extension"
        );
        assert_eq!(clean_name("  "), "video");
    }
}

#[cfg(test)]
mod lock_regression_tests {
    use super::*;

    #[test]
    fn new_queue_ids_never_share_an_old_partial_file() {
        let mgr = DownloadManager::<tauri::test::MockRuntime>::test_manager();
        mgr.inner.lock().unwrap().settings.max_concurrent = 0;
        let dir = mgr.data_dir.clone();
        let old = dir.join("same.bin.part");
        std::fs::write(&old, b"unfinished bytes belonging to the old download").unwrap();
        let request = || AddRequest {
            url: "https://example.invalid/new-resource".into(),
            filename: "same.bin".into(),
            dir: dir.clone(),
            headers: vec![],
            start: false,
            window: None,
            format: None,
            size: Some(100),
            torrent_files: None,
            checksum: None,
            mirrors: vec![],
        };
        let first = mgr.add(request());
        let second = mgr.add(request());
        let items = mgr.snapshot();
        let a = items.iter().find(|i| i.id == first).unwrap();
        let b = items.iter().find(|i| i.id == second).unwrap();
        assert_ne!(a.path, b.path);
        assert_eq!(a.path, dir.join("same (1).bin"));
        assert_eq!(b.path, dir.join("same (2).bin"));
        assert_eq!(
            std::fs::read(&old).unwrap(),
            b"unfinished bytes belonging to the old download"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn queued_partial_paths_are_reserved_in_both_directions() {
        let dir =
            std::env::temp_dir().join(format!("swiftdl-reserved-paths-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let occupied: HashSet<PathBuf> = [
            dir.join("a.bin"),
            dir.join("a.bin.part"),
            dir.join("a.bin.swiftdl"),
            dir.join("a.bin.swiftdl.tmp"),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            available_dest(&dir, "a.bin.part", &occupied),
            dir.join("a.bin (1).part")
        );
        assert_eq!(
            available_dest(&dir, "a.bin.swiftdl.tmp", &occupied),
            dir.join("a.bin.swiftdl (1).tmp")
        );
        let occupied: HashSet<PathBuf> = [dir.join("b.bin.part")].into_iter().collect();
        assert_eq!(
            available_dest(&dir, "b.bin", &occupied),
            dir.join("b (1).bin")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn available_dest_avoids_existing_and_occupied_parts_dirs() {
        let dir =
            std::env::temp_dir().join(format!("swiftdl-parts-paths-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(dir.join("existing.parts")).unwrap();
        assert_eq!(
            available_dest(&dir, "existing.bin", &HashSet::new()),
            dir.join("existing (1).bin")
        );
        let occupied: HashSet<PathBuf> = [path_key(&dir.join("occupied.parts"))]
            .into_iter()
            .collect();
        assert_eq!(
            available_dest(&dir, "occupied.bin", &occupied),
            dir.join("occupied (1).bin")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn removed_running_task_still_reserves_its_path_until_cleanup() {
        let mgr = DownloadManager::<tauri::test::MockRuntime>::test_manager();
        mgr.inner.lock().unwrap().settings.max_concurrent = 0;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-removed-running-path-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let request = || AddRequest {
            url: "https://example.invalid/movie".into(),
            filename: "movie.mp4".into(),
            dir: dir.clone(),
            headers: vec![],
            start: false,
            window: None,
            format: None,
            size: Some(100),
            torrent_files: None,
            checksum: None,
            mirrors: vec![],
        };
        let old_id = mgr.add(request());
        let old_path = mgr
            .snapshot()
            .into_iter()
            .find(|item| item.id == old_id)
            .unwrap()
            .path;
        assert_eq!(old_path, dir.join("movie.mp4"));
        mgr.inner.lock().unwrap().running.insert(
            old_id,
            Running {
                path: old_path.clone(),
                cancel: CancellationToken::new(),
                progress: Arc::new(Progress::default()),
                last: (0, Instant::now()),
                speed: 0.0,
                note: Default::default(),
            },
        );
        mgr.remove(&[old_id], false);
        assert!(mgr.snapshot().iter().all(|item| item.id != old_id));
        assert!(mgr.inner.lock().unwrap().running.contains_key(&old_id));

        let new_id = mgr.add(request());
        let new_item = mgr
            .snapshot()
            .into_iter()
            .find(|item| item.id == new_id)
            .unwrap();
        assert_eq!(new_item.path, dir.join("movie (1).mp4"));
        let new_parts = new_item.path.with_extension("parts");
        std::fs::create_dir_all(&new_parts).unwrap();
        let protected = new_parts.join("v-000000");
        std::fs::write(&protected, b"new task parts").unwrap();

        mgr.finish(old_id, Ok(Outcome::Paused));
        assert!(!mgr.inner.lock().unwrap().running.contains_key(&old_id));
        assert_eq!(std::fs::read(&protected).unwrap(), b"new task parts");
        assert!(new_parts.is_dir());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn queue_path_keys_respect_windows_case_insensitive_folders() {
        let dir = Path::new("C:\\Downloads");
        let occupied: HashSet<PathBuf> = [path_key(&dir.join("a.bin"))].into_iter().collect();
        assert_ne!(
            available_dest(dir, "A.BIN.PART", &occupied),
            dir.join("a.bin.part")
        );
    }

    #[test]
    fn adding_a_download_and_reporting_an_error_release_the_manager_lock() {
        let mgr = DownloadManager::<tauri::test::MockRuntime>::test_manager();
        let dir = mgr.data_dir.clone();
        {
            let mut g = mgr.inner.lock().unwrap();
            g.settings.language = "zh-CN".into();
            g.settings.max_concurrent = 0;
        }
        let id = mgr.add(AddRequest {
            url: "https://example.invalid/recording.mp3".into(),
            filename: "recording.mp3".into(),
            dir: dir.clone(),
            headers: vec![],
            start: false,
            window: None,
            format: None,
            size: Some(100),
            torrent_files: None,
            checksum: None,
            mirrors: vec![],
        });
        assert_eq!(
            mgr.snapshot()[0].category,
            "Music",
            "adding must not deadlock while reading custom categories"
        );
        {
            let mut g = mgr.inner.lock().unwrap();
            g.items[0].downloaded = 40;
            let path = g.items[0].path.clone();
            let progress = Arc::new(Progress::default());
            progress.downloaded.store(40, Ordering::Relaxed);
            g.running.insert(
                id,
                Running {
                    path,
                    cancel: CancellationToken::new(),
                    progress,
                    last: (0, Instant::now()),
                    speed: 0.0,
                    note: crate::media::Note::default(),
                },
            );
        }
        mgr.finish(id, Err(anyhow::anyhow!("server returned 403 Forbidden")));
        let item = mgr.snapshot().into_iter().next().unwrap();
        assert_eq!(item.status, Status::Error);
        assert!(item.error.unwrap().starts_with("链接已过期。"));
        mgr.set_url_parts(
            id,
            "https://example.invalid/new.mp3",
            Some(vec![("Cookie".into(), "fresh".into())]),
        )
        .unwrap();
        assert_eq!(
            mgr.snapshot()[0].headers,
            vec![("Cookie".into(), "fresh".into())],
            "fresh request credentials replace the old set"
        );
        mgr.inner.lock().unwrap().items[0].status = Status::Error;
        mgr.set_url_parts(id, "https://example.invalid/newer.mp3", Some(vec![]))
            .unwrap();
        assert!(
            mgr.snapshot()[0].headers.is_empty(),
            "a new link without credentials clears the old ones"
        );

        let queued = mgr.add(AddRequest {
            url: "https://example.invalid/queued.mp3".into(),
            filename: "queued.mp3".into(),
            dir: dir.clone(),
            headers: vec![("Cookie".into(), "keep".into())],
            start: false,
            window: None,
            format: None,
            size: Some(1),
            torrent_files: None,
            checksum: None,
            mirrors: vec![],
        });
        mgr.inner
            .lock()
            .unwrap()
            .items
            .iter_mut()
            .find(|i| i.id == queued)
            .unwrap()
            .status = Status::Downloading;
        assert!(
            mgr.set_url_parts(queued, "https://example.invalid/rejected.mp3", Some(vec![]))
                .is_err()
        );
        let rejected = mgr.snapshot().into_iter().find(|i| i.id == queued).unwrap();
        assert_eq!(rejected.url, "https://example.invalid/queued.mp3");
        assert_eq!(
            rejected.headers,
            vec![("Cookie".into(), "keep".into())],
            "a rejected URL update cannot erase credentials"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod link_refresh_tests {
    #[test]
    fn compares_names_without_the_taken_name_number() {
        let p = super::plain_name;
        assert_eq!(p("Win11_25H2.iso"), p("win11_25h2 (1).iso"));
        assert_eq!(p("report (2).pdf"), "report.pdf");
        // A year in brackets reads like a number too; that only loosens the
        // name check, and the size must still match.
        assert_eq!(p("Album (2024).zip"), "album.zip");
        assert_ne!(p("a.zip"), p("b.zip"));
        assert_eq!(p("noext (3)"), "noext");
    }

    #[test]
    fn explains_an_expired_link() {
        let original = "server returned 403 Forbidden";
        let e = super::explain_error(original, true, "en");
        assert!(e.starts_with("The link expired."), "{e}");
        assert!(e.ends_with(&format!("({original})")), "{e}");
        let zh = super::explain_error(original, true, "zh-CN");
        assert!(zh.starts_with("链接已过期。"), "{zh}");
        assert!(zh.ends_with(&format!("({original})")), "{zh}");
        assert_eq!(
            super::explain_error(original, false, "zh-CN"),
            original,
            "nothing saved yet: nothing to continue"
        );
        assert_eq!(
            super::explain_error("server returned 404 Not Found", true, "en"),
            "server returned 404 Not Found"
        );
    }

    #[test]
    fn skips_progress_popup_spam_for_batches_and_queues() {
        assert!(super::DownloadManager::<tauri::Wry>::should_open_progress_window(1, 0, 0));
        assert!(!super::DownloadManager::<tauri::Wry>::should_open_progress_window(3, 17, 0));
        assert!(!super::DownloadManager::<tauri::Wry>::should_open_progress_window(2, 0, 0));
        assert!(!super::DownloadManager::<tauri::Wry>::should_open_progress_window(1, 5, 0));
        assert!(!super::DownloadManager::<tauri::Wry>::should_open_progress_window(1, 0, 1));
        assert!(!super::DownloadManager::<tauri::Wry>::should_open_progress_window(0, 0, 0));
    }

    #[test]
    fn concurrent_claims_block_second_popup_while_first_window_is_opening() {
        let mgr = super::DownloadManager::<tauri::test::MockRuntime>::test_manager();
        let dir = mgr.data_dir.clone();
        mgr.inner.lock().unwrap().settings.show_progress_window = true;
        let first = mgr.claim_progress_windows(&[1]);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1, "dl-1");
        // Before the async builder finishes registering `dl-1`, a second
        // concurrent start must see it as already opening and skip popping up.
        assert!(mgr.claim_progress_windows(&[2]).is_empty());
        // Once the opening slot is cleared (e.g. build failed), a single start can open again.
        {
            let mut g = mgr.inner.lock().unwrap();
            g.opening_windows.remove("dl-1");
            g.windows.remove(&1);
        }
        assert_eq!(mgr.claim_progress_windows(&[2]).len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod power_tests {
    use super::*;
    use crate::power::{Action, Countdown};

    fn manager_with_settings(
        tag: &str,
        when_done: &str,
    ) -> (Arc<DownloadManager<tauri::test::MockRuntime>>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-power-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            format!(r#"{{"whenDone":"{when_done}"}}"#),
        )
        .unwrap();
        let app = tauri::test::mock_app();
        let mgr =
            DownloadManager::new(app.handle().clone(), dir.clone(), std::env::temp_dir()).unwrap();
        (mgr, dir)
    }

    fn arm_countdown(
        mgr: &DownloadManager<tauri::test::MockRuntime>,
        action: Action,
        left: u32,
    ) -> u64 {
        let mut g = mgr.inner.lock().unwrap();
        let id = g.next_countdown_id + 1;
        g.next_countdown_id = id;
        g.countdown = Some(ActiveCountdown {
            id,
            countdown: Countdown { action, left },
            when_done_gen: g.when_done_gen,
        });
        id
    }

    fn add_request(dir: &Path, start: bool) -> AddRequest {
        AddRequest {
            url: "https://example.invalid/file.bin".into(),
            filename: "file.bin".into(),
            dir: dir.to_path_buf(),
            headers: vec![],
            start,
            window: None,
            format: None,
            size: Some(100),
            torrent_files: None,
            checksum: None,
            mirrors: vec![],
        }
    }

    fn hold_queue(mgr: &DownloadManager<tauri::test::MockRuntime>) {
        mgr.inner.lock().unwrap().settings.start_at = now_ms() + 60_000;
    }

    #[test]
    fn restart_forgets_leftover_sleep_and_shutdown_but_keeps_close() {
        for value in ["sleep", "shutdown"] {
            let (mgr, dir) = manager_with_settings(value, value);
            assert_eq!(mgr.settings().when_done, "nothing", "{value}");
            let on_disk: Settings = serde_json::from_str(
                &std::fs::read_to_string(dir.join("settings.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(on_disk.when_done, "nothing", "{value} saved to disk");
            let _ = std::fs::remove_dir_all(dir);
        }
        let (mgr, dir) = manager_with_settings("close", "close");
        assert_eq!(mgr.settings().when_done, "close");
        let on_disk: Settings =
            serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(on_disk.when_done, "close");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancel_power_only_matches_the_active_id() {
        let (mgr, dir) = manager_with_settings("cancel-id", "nothing");
        let id = arm_countdown(&mgr, Action::Shutdown, 30);
        assert!(!mgr.cancel_power(Some(id + 1)), "wrong id does nothing");
        assert!(!mgr.cancel_power(Some(0)));
        assert!(mgr.cancel_power(Some(id)), "matching id cancels");
        assert!(!mgr.cancel_power(Some(id)), "already cancelled");

        let _second = arm_countdown(&mgr, Action::Sleep, 20);
        assert!(!mgr.cancel_power(Some(id)), "old id cannot cancel new one");
        assert!(mgr.cancel_power(None), "no id cancels the active countdown");
        assert!(!mgr.cancel_power(None), "nothing left to cancel");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn enqueueing_a_download_interrupts_the_countdown_and_restores_when_done() {
        let (mgr, dir) = manager_with_settings("add-interrupt", "nothing");
        hold_queue(&mgr);
        let _id = arm_countdown(&mgr, Action::Sleep, 60);
        mgr.add(add_request(&dir, true));
        {
            let g = mgr.inner.lock().unwrap();
            assert!(g.countdown.is_none(), "countdown interrupted atomically");
        }
        assert_eq!(mgr.settings().when_done, "sleep", "action restored");
        assert!(
            mgr.snapshot()
                .iter()
                .any(|i| i.status == Status::Queued)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resuming_a_download_interrupts_the_countdown_and_restores_when_done() {
        let (mgr, dir) = manager_with_settings("resume-interrupt", "nothing");
        hold_queue(&mgr);
        let item = mgr.add(add_request(&dir, false));
        let _id = arm_countdown(&mgr, Action::Shutdown, 60);
        mgr.resume(&[item]);
        assert!(mgr.inner.lock().unwrap().countdown.is_none());
        assert_eq!(mgr.settings().when_done, "shutdown");
        let items = mgr.snapshot();
        assert_eq!(
            items.iter().find(|i| i.id == item).unwrap().status,
            Status::Queued
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn setting_a_new_url_interrupts_the_countdown_and_restores_when_done() {
        let (mgr, dir) = manager_with_settings("url-interrupt", "nothing");
        hold_queue(&mgr);
        let item = mgr.add(add_request(&dir, false));
        let _id = arm_countdown(&mgr, Action::Sleep, 60);
        mgr.set_url(item, "https://example.invalid/new.bin")
            .unwrap();
        assert!(mgr.inner.lock().unwrap().countdown.is_none());
        assert_eq!(mgr.settings().when_done, "sleep");
        let items = mgr.snapshot();
        let updated = items.iter().find(|i| i.id == item).unwrap();
        assert_eq!(updated.status, Status::Queued);
        assert_eq!(updated.url, "https://example.invalid/new.bin");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_user_when_done_change_is_not_overwritten_by_an_interruption() {
        let (mgr, dir) = manager_with_settings("gen", "nothing");
        hold_queue(&mgr);
        let id = arm_countdown(&mgr, Action::Shutdown, 60);
        let mut changed = mgr.settings();
        changed.when_done = "close".into();
        mgr.set_settings(changed);
        {
            let g = mgr.inner.lock().unwrap();
            assert_eq!(g.when_done_gen, 1, "changing when_done bumps generation");
            assert_eq!(g.settings.when_done, "close");
        }
        mgr.add(add_request(&dir, true));
        let g = mgr.inner.lock().unwrap();
        assert!(g.countdown.is_none(), "new task interrupted {id}");
        assert_eq!(
            g.settings.when_done, "close",
            "the user's new choice must survive"
        );
        drop(g);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_setting_changed_after_finish_consumption_is_not_overwritten() {
        let (mgr, dir) = manager_with_settings("s3-race", "nothing");
        hold_queue(&mgr);
        let (id, start) = {
            let mut g = mgr.inner.lock().unwrap();
            g.settings.when_done = "shutdown".into();
            match take_finished_power_locked(&mut g, true) {
                FinishedPower::Countdown {
                    id,
                    start,
                    replaced_id: None,
                } => (id, start),
                _ => panic!("expected an armed shutdown countdown"),
            }
        };
        assert_eq!(start.action, Action::Shutdown);
        assert_eq!(mgr.settings().when_done, "nothing");
        assert!(mgr.is_countdown_active(id));

        let mut changed = mgr.settings();
        changed.when_done = "sleep".into();
        mgr.set_settings(changed);
        assert_eq!(mgr.inner.lock().unwrap().when_done_gen, 1);

        mgr.add(add_request(&dir, true));
        assert!(mgr.inner.lock().unwrap().countdown.is_none());
        assert_eq!(
            mgr.settings().when_done,
            "sleep",
            "the later user choice must survive the interruption"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_interrupted_countdown_is_inactive_for_a_stale_start() {
        let (mgr, dir) = manager_with_settings("m3-stale", "nothing");
        hold_queue(&mgr);
        let id = arm_countdown(&mgr, Action::Shutdown, 60);
        assert!(mgr.is_countdown_active(id));
        mgr.add(add_request(&dir, true));
        assert!(!mgr.is_countdown_active(id));

        // A stale startup flow must return before touching the window or top state.
        mgr.start_power_countdown(id, Countdown::new(Action::Shutdown), None);
        assert!(!mgr.is_countdown_active(id));
        assert!(mgr.inner.lock().unwrap().countdown.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_old_countdown_compensation_keeps_a_newer_countdown_active() {
        let (mgr, dir) = manager_with_settings("m3a-compensate", "nothing");
        hold_queue(&mgr);
        let a_id = arm_countdown(&mgr, Action::Sleep, 60);
        mgr.add(add_request(&dir, true));
        assert!(!mgr.is_countdown_active(a_id));
        assert!(!mgr.has_active_countdown());

        let b_id = arm_countdown(&mgr, Action::Shutdown, 60);
        assert!(mgr.has_active_countdown());
        assert!(mgr.is_countdown_active(b_id));

        // A stale A flow must reconcile with the real state, keeping B on top.
        mgr.sync_keep_on_top();
        mgr.start_power_countdown(a_id, Countdown::new(Action::Sleep), None);

        assert!(mgr.has_active_countdown());
        assert!(!mgr.is_countdown_active(a_id));
        assert!(mgr.is_countdown_active(b_id));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_manual_cross_origin_url_change_drops_credentials_and_keeps_other_headers() {
        let (mgr, dir) = manager_with_settings("set-url-cross", "nothing");
        hold_queue(&mgr);
        let mut headers = vec![
            ("Cookie".to_string(), "sid=secret".to_string()),
            ("authorization".to_string(), "Bearer secret".to_string()),
            (
                "Proxy-Authorization".to_string(),
                "Basic secret".to_string(),
            ),
            (
                "Referer".to_string(),
                "https://example.com/page".to_string(),
            ),
            ("User-Agent".to_string(), "SwiftDL".to_string()),
        ];
        headers.sort();
        for target in [
            "https://other.example/file.bin",
            "https://example.com:8443/file.bin",
            "http://example.com/file.bin",
        ] {
            let mut req = add_request(&dir, false);
            req.url = "https://example.com/file.bin".into();
            req.headers = headers.clone();
            let id = mgr.add(req);
            mgr.set_url(id, target).unwrap();
            let item = mgr.item(id).unwrap();
            assert_eq!(item.url, target);
            assert_eq!(
                item.headers,
                vec![("User-Agent".to_string(), "SwiftDL".to_string())],
                "{target}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_manual_same_origin_url_change_keeps_all_headers() {
        let (mgr, dir) = manager_with_settings("set-url-same", "nothing");
        hold_queue(&mgr);
        let headers = vec![
            ("Cookie".to_string(), "sid=secret".to_string()),
            ("Authorization".to_string(), "Bearer secret".to_string()),
            (
                "Proxy-Authorization".to_string(),
                "Basic secret".to_string(),
            ),
            (
                "Referer".to_string(),
                "https://example.com/page".to_string(),
            ),
            ("User-Agent".to_string(), "SwiftDL".to_string()),
        ];
        let mut req = add_request(&dir, false);
        req.url = "https://Example.com/file.bin".into();
        req.headers = headers.clone();
        let id = mgr.add(req);
        mgr.set_url(id, "https://example.com:443/other/file.bin")
            .unwrap();
        let item = mgr.item(id).unwrap();
        assert_eq!(item.headers, headers);
        assert!(!same_origin("not a url", "https://example.com"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_busy_tick_interrupts_and_restores_only_the_unchanged_setting() {
        let (mgr, dir) = manager_with_settings("tick-busy", "nothing");
        hold_queue(&mgr);
        let item = mgr.add(add_request(&dir, false));
        let id = arm_countdown(&mgr, Action::Sleep, 60);
        let mut g = mgr.inner.lock().unwrap();
        g.items
            .iter_mut()
            .find(|i| i.id == item)
            .unwrap()
            .status = Status::Queued;
        match tick_countdown_locked(&mut g, id) {
            CountdownTick::Busy(Some((ended_id, restored))) => {
                assert_eq!(ended_id, id);
                assert_eq!(
                    restored.expect("restored settings").when_done,
                    "sleep"
                );
            }
            _ => panic!("expected the busy countdown to be interrupted"),
        }
        assert!(g.countdown.is_none());
        assert_eq!(g.settings.when_done, "sleep");
        drop(g);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn going_clears_the_countdown_before_a_late_cancel() {
        let (mgr, dir) = manager_with_settings("go", "nothing");
        let id = arm_countdown(&mgr, Action::Shutdown, 1);
        let tick = {
            let mut g = mgr.inner.lock().unwrap();
            tick_countdown_locked(&mut g, id)
        };
        assert!(matches!(tick, CountdownTick::Go));
        assert!(mgr.inner.lock().unwrap().countdown.is_none());
        assert!(!mgr.cancel_power(Some(id)), "too late once Go committed");
        assert!(!mgr.cancel_power(None));
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;

    #[test]
    fn schedule_waits_five_seconds_after_start() {
        let base = Instant::now();
        let mut schedule = UpdateSchedule::new();
        assert!(!schedule.step(base, true, 12, 0));
        assert!(!schedule.step(base + Duration::from_secs(4), true, 12, 0));
        assert!(schedule.step(base + Duration::from_secs(5), true, 12, 0));
    }

    #[test]
    fn schedule_disabling_clears_and_re_enabling_waits_five_seconds() {
        let base = Instant::now();
        let mut schedule = UpdateSchedule::new();
        assert!(!schedule.step(base, true, 12, 0));
        assert!(!schedule.step(base + Duration::from_secs(5), false, 12, 0));
        assert_eq!(schedule.next_due, None);
        assert!(!schedule.step(base + Duration::from_secs(5), true, 12, 0));
        assert!(!schedule.step(base + Duration::from_secs(9), true, 12, 0));
        assert!(schedule.step(base + Duration::from_secs(10), true, 12, 0));
    }

    #[test]
    fn schedule_interval_change_restarts_timer_without_immediate_check() {
        let base = Instant::now();
        let mut schedule = UpdateSchedule::new();
        assert!(!schedule.step(base, true, 12, 0));
        let changed = base + Duration::from_secs(2);
        assert!(!schedule.step(changed, true, 24, 0));
        assert!(!schedule.step(
            changed + Duration::from_secs(24 * 3600 - 1),
            true,
            24,
            0
        ));
        assert!(schedule.step(changed + Duration::from_secs(24 * 3600), true, 24, 0));
    }

    #[test]
    fn schedule_unrelated_saves_do_not_move_due_time() {
        let base = Instant::now();
        let mut schedule = UpdateSchedule::new();
        assert!(!schedule.step(base, true, 12, 0));
        let due = schedule.next_due.expect("first check scheduled");
        // Repeated steps with the same enabled flag and interval keep the deadline.
        assert!(!schedule.step(base + Duration::from_secs(2), true, 12, 0));
        assert_eq!(schedule.next_due, Some(due));
        assert!(schedule.step(due, true, 12, 0));

        // After a finished check the next check is one interval away, and
        // further steps before it do not push it back.
        schedule.mark_finished(due, 12);
        let next = due + Duration::from_secs(12 * 3600);
        assert_eq!(schedule.next_due, Some(next));
        assert!(!schedule.step(due + Duration::from_secs(60), true, 12, 0));
        assert_eq!(schedule.next_due, Some(next));
        assert!(schedule.step(next, true, 12, 0));
    }

    #[test]
    fn schedule_defer_moves_due_time() {
        let base = Instant::now();
        let mut schedule = UpdateSchedule::new();
        assert!(!schedule.step(base, true, 12, 0));
        assert!(schedule.step(base + Duration::from_secs(5), true, 12, 0));
        schedule.defer(base + Duration::from_secs(5), Duration::from_secs(5));
        assert!(!schedule.step(base + Duration::from_secs(9), true, 12, 0));
        assert!(schedule.step(base + Duration::from_secs(10), true, 12, 0));
    }

    #[test]
    fn schedule_rechecks_soon_when_disable_gen_advances_between_polls() {
        let base = Instant::now();
        let mut schedule = UpdateSchedule::new();
        assert!(!schedule.step(base, true, 12, 0));
        schedule.mark_finished(base, 12);
        // A full disable -> re-enable happened between two 1-second polls, so
        // the next poll sees only the advanced generation.
        let poll = base + Duration::from_secs(1);
        assert!(!schedule.step(poll, true, 12, 1));
        assert_eq!(schedule.last_disable_gen, 1);
        assert_eq!(schedule.next_due, Some(poll + Duration::from_secs(5)));
        assert!(!schedule.step(poll + Duration::from_secs(4), true, 12, 1));
        assert!(schedule.step(poll + Duration::from_secs(5), true, 12, 1));
    }

    #[test]
    fn a_stale_update_check_never_overwrites_a_newer_result() {
        let mgr = DownloadManager::<tauri::test::MockRuntime>::test_manager();
        let old = mgr.begin_update_check();
        let fresh = mgr.begin_update_check();
        let snapshot = mgr.commit_update_check(
            fresh,
            Some(crate::update::test_update("2.0.0")),
            false,
        );
        assert_eq!(snapshot.seq, fresh);
        assert_eq!(snapshot.update.unwrap().version, "2.0.0");
        assert_eq!(mgr.latest_update().seq, fresh);

        let snapshot = mgr.commit_update_check(
            old,
            Some(crate::update::test_update("1.0.0")),
            false,
        );
        assert_eq!(snapshot.seq, fresh, "a stale check returns the canonical snapshot");
        assert_eq!(snapshot.update.unwrap().version, "2.0.0");
        let snapshot = mgr.commit_update_check(old, None, false);
        assert_eq!(snapshot.seq, fresh);
        assert_eq!(snapshot.update.unwrap().version, "2.0.0");

        let latest = mgr.begin_update_check();
        let snapshot = mgr.commit_update_check(latest, None, false);
        assert_eq!(snapshot.seq, latest);
        assert!(snapshot.update.is_none());
        assert!(mgr.latest_update().update.is_none());
    }

    #[test]
    fn skipped_update_version_is_trimmed_and_persisted() {
        let mgr = DownloadManager::<tauri::test::MockRuntime>::test_manager();
        mgr.set_skipped_update_version("  0.6.9 \n".into(), None)
            .unwrap();
        assert_eq!(mgr.settings().skipped_update_version, "0.6.9");
        let saved: Settings =
            load_json(&mgr.data_dir.join("settings.json")).expect("settings persisted");
        assert_eq!(saved.skipped_update_version, "0.6.9");
    }

    #[test]
    fn concurrent_save_and_skip_keep_the_latest_skipped_version() {
        let mgr = DownloadManager::<tauri::test::MockRuntime>::test_manager();
        mgr.set_skipped_update_version(String::new(), None).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let saver = {
            let mgr = mgr.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..200 {
                    mgr.save();
                }
            })
        };
        let skipper = {
            let mgr = mgr.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                for i in 0..200 {
                    mgr.set_skipped_update_version(format!("0.7.{i}"), None)
                        .unwrap();
                }
            })
        };
        saver.join().unwrap();
        skipper.join().unwrap();
        assert_eq!(mgr.settings().skipped_update_version, "0.7.199");
        let saved: Settings =
            load_json(&mgr.data_dir.join("settings.json")).expect("settings persisted");
        assert_eq!(saved.skipped_update_version, "0.7.199");
    }

    #[test]
    fn failed_settings_write_leaves_skipped_version_unchanged() {
        let mgr = DownloadManager::<tauri::test::MockRuntime>::test_manager();
        mgr.set_skipped_update_version("1.0.0".into(), None)
            .unwrap();
        let tmp_path = mgr.data_dir.join("settings.json").with_extension("json.tmp");
        let _ = std::fs::remove_file(&tmp_path);
        let _ = std::fs::remove_dir_all(&tmp_path);
        std::fs::create_dir_all(&tmp_path).unwrap();
        assert!(mgr.set_skipped_update_version("2.0.0".into(), None).is_err());
        assert_eq!(mgr.settings().skipped_update_version, "1.0.0");
        let saved: Settings =
            load_json(&mgr.data_dir.join("settings.json")).expect("settings persisted");
        assert_eq!(saved.skipped_update_version, "1.0.0");
        let _ = std::fs::remove_dir_all(&tmp_path);
    }

    #[test]
    fn only_if_empty_never_overwrites_an_existing_skip() {
        let mgr = DownloadManager::<tauri::test::MockRuntime>::test_manager();
        mgr.set_skipped_update_version(String::new(), None).unwrap();
        mgr.set_skipped_update_version("1.0.0".into(), Some(true))
            .unwrap();
        assert_eq!(mgr.settings().skipped_update_version, "1.0.0");
        mgr.set_skipped_update_version("2.0.0".into(), Some(true))
            .unwrap();
        assert_eq!(mgr.settings().skipped_update_version, "1.0.0");
        let saved: Settings =
            load_json(&mgr.data_dir.join("settings.json")).expect("settings persisted");
        assert_eq!(saved.skipped_update_version, "1.0.0");
        mgr.set_skipped_update_version("2.0.0".into(), Some(false))
            .unwrap();
        assert_eq!(mgr.settings().skipped_update_version, "2.0.0");
    }

    #[test]
    fn stale_set_settings_keeps_the_backend_skipped_version() {
        let mgr = DownloadManager::<tauri::test::MockRuntime>::test_manager();
        mgr.set_skipped_update_version("1.2.3".into(), None)
            .unwrap();
        let mut stale = mgr.settings();
        stale.skipped_update_version = "0.0.1".into();
        stale.language = "zh-CN".into();
        mgr.set_settings(stale);
        assert_eq!(mgr.settings().skipped_update_version, "1.2.3");
        assert_eq!(mgr.settings().language, "zh-CN");
        let saved: Settings =
            load_json(&mgr.data_dir.join("settings.json")).expect("settings persisted");
        assert_eq!(saved.skipped_update_version, "1.2.3");
    }

    #[test]
    fn disabling_and_re_enabling_during_a_check_discards_it_and_rechecks_soon() {
        let mgr = DownloadManager::<tauri::test::MockRuntime>::test_manager();
        let base = Instant::now();
        let mut schedule = UpdateSchedule::new();
        assert!(!schedule.step(base, true, 12, 0));
        let due = base + Duration::from_secs(5);
        assert!(schedule.step(due, true, 12, 0));

        let seq = mgr.begin_update_check();
        let start_disable_gen = mgr.update_disable_gen.load(Ordering::SeqCst);
        let mut off = mgr.settings();
        off.auto_check_updates = false;
        mgr.set_settings(off);
        assert_ne!(
            mgr.update_disable_gen.load(Ordering::SeqCst),
            start_disable_gen
        );
        let mut on = mgr.settings();
        on.auto_check_updates = true;
        mgr.set_settings(on);

        let disable_changed =
            mgr.update_disable_gen.load(Ordering::SeqCst) != start_disable_gen;
        assert!(disable_changed);
        schedule.finish(due + Duration::from_secs(1), 12, true);
        assert!(
            mgr.commit_background_update_check(
                seq,
                start_disable_gen,
                Some(crate::update::test_update("9.9.9"))
            )
            .is_none(),
            "the result of a check that spanned a disable must be discarded"
        );
        assert!(mgr.latest_update().update.is_none());
        assert_eq!(mgr.latest_update().seq, 0);

        let back = due + Duration::from_secs(2);
        assert!(!schedule.step(back, true, 12, 0));
        assert_eq!(schedule.next_due, Some(back + Duration::from_secs(5)));
        assert!(schedule.step(back + Duration::from_secs(5), true, 12, 0));
    }

    #[test]
    fn background_check_commits_while_auto_check_stays_enabled() {
        let mgr = DownloadManager::<tauri::test::MockRuntime>::test_manager();
        let seq = mgr.begin_update_check();
        let disable_gen = mgr.update_disable_gen.load(Ordering::SeqCst);
        let snapshot = mgr
            .commit_background_update_check(
                seq,
                disable_gen,
                Some(crate::update::test_update("3.0.0")),
            )
            .expect("enabled background check commits");
        assert_eq!(snapshot.seq, seq);
        assert_eq!(snapshot.update.unwrap().version, "3.0.0");
    }
}
