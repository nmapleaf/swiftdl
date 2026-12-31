//! Small per-download windows, like IDM's: "New download" when the browser
//! hands over a file, then live progress, then "Download complete".

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

const LIGHT_BORDER: (u8, u8, u8) = (207, 207, 212);
/// Matches dark mode's outer `body` background (`--bg: #090a0c`) so the 1px
/// border blends into the page instead of drawing a mismatched gray line.
const DARK_BORDER: (u8, u8, u8) = (9, 10, 12);

/// Win32 COLORREF (`0x00bbggrr`) for the theme's border color.
fn border_color_ref(light: bool) -> u32 {
    let (r, g, b) = if light { LIGHT_BORDER } else { DARK_BORDER };
    u32::from_le_bytes([r, g, b, 0])
}

#[cfg(windows)]
fn set_dwm(window: &WebviewWindow, attr: u32, value: u32) {
    use std::ffi::c_void;
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: *mut c_void,
            attr: u32,
            value: *const c_void,
            size: u32,
        ) -> i32;
    }
    if let Ok(hwnd) = window.hwnd() {
        unsafe {
            DwmSetWindowAttribute(hwnd.0, attr, (&value as *const u32).cast(), 4);
        }
    }
}

/// Colors the 1px border DWM draws around a frameless window on Windows 11.
pub fn set_border(window: &WebviewWindow, light: bool) {
    #[cfg(windows)]
    {
        const DWMWA_BORDER_COLOR: u32 = 34;
        set_dwm(window, DWMWA_BORDER_COLOR, border_color_ref(light));
    }
    #[cfg(not(windows))]
    let _ = (window, border_color_ref(light));
}

/// Frameless windows on Windows 11 get rounded corners and a 1px DWM border
/// colored to match the initial dark theme; the UI updates it on theme change.
pub fn polish(window: &WebviewWindow) {
    #[cfg(windows)]
    {
        const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
        const DWMWCP_ROUND: u32 = 2;
        set_dwm(window, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND);
        set_border(window, false);
    }
    #[cfg(not(windows))]
    let _ = window;
}

/// Card width plus the transparent margin the page uses for its shadow.
const WINDOW_WIDTH: f64 = 520.0 + 2.0 * 16.0;

fn is_download_card(label: &str) -> bool {
    label.starts_with("dl-") || label.starts_with("new-")
}

/// The top of a window that becomes `height` tall with its top edge staying
/// put, so nothing already on screen moves. Where the screen (`limits`: its
/// top and bottom) has no room below, it moves up by what is missing, and a
/// window already dragged off the screen is never pulled back in.
fn grow_down(top: i32, old_height: u32, height: u32, limits: (i32, i32)) -> i32 {
    let top = i64::from(top);
    let old_height = i64::from(old_height);
    let height = i64::from(height);
    let low = i64::from(limits.0);
    let high = i64::from(limits.1);
    let bottom = top + old_height;
    top.min(high.max(bottom) - height)
        .max(low.min(top))
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Expands or shrinks a window around its middle, moving away from the
/// screen edge when it would cross one, but never pulling back a window
/// that was already partly off-screen.
fn resize_around_middle(top: i32, old_height: u32, height: u32, limits: (i32, i32)) -> i32 {
    let top = i64::from(top);
    let old_height = i64::from(old_height);
    let height = i64::from(height);
    let low = i64::from(limits.0);
    let high = i64::from(limits.1);
    let mut new_top = top - (height - old_height) / 2;
    let old_bottom = top + old_height;
    let new_bottom = new_top + height;
    if new_top < low && top >= low {
        new_top = low;
    } else if new_bottom > high && old_bottom <= high {
        new_top = high - height;
    }
    new_top.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn widen_around_middle(left: i32, old_width: u32, width: u32, limits: (i32, i32)) -> i32 {
    if width == old_width {
        left
    } else {
        resize_around_middle(left, old_width, width, limits)
    }
}

/// The page's zoom ratio on Windows, so window geometry matches the scaled
/// content there; elsewhere the window scale factor is already the match.
fn page_scale(scale: f64, ratio: f64) -> f64 {
    if cfg!(windows) && ratio.is_finite() && (0.5..=16.0).contains(&ratio) {
        ratio
    } else if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

/// Computes a window's new placement and clamped physical size inside the
/// desktop work area `(x, y, width, height)`.
fn fit_geometry(
    pos: (i32, i32),
    size: (u32, u32),
    req_width: u32,
    req_height: u32,
    work_area: (i32, i32, u32, u32),
) -> (i32, i32, u32, u32) {
    let (area_x, area_y, area_width, area_height) = work_area;
    let width = req_width.min(area_width.max(1));
    let height = req_height.min(area_height.max(1));
    let clamp_i32 = |v: i64| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let left_edge = i64::from(area_x);
    let right_edge = left_edge + i64::from(area_width);
    let top_edge = i64::from(area_y);
    let bottom_edge = top_edge + i64::from(area_height);
    let sides = (clamp_i32(left_edge), clamp_i32(right_edge));
    let limits = (clamp_i32(top_edge), clamp_i32(bottom_edge));
    let left = widen_around_middle(pos.0, size.0, width, sides);
    let top = grow_down(pos.1, size.1, height, limits);
    (left, top, width, height)
}

/// Resizes a download window to the height the page asks for, keeping it on
/// screen, and returns the display's usable height in page pixels so the page
/// can clamp its content.
pub fn fit(w: &WebviewWindow, height: f64, ratio: f64) -> tauri::Result<f64> {
    if !is_download_card(w.label()) {
        return Ok(f64::MAX);
    }
    if !height.is_finite() {
        return Err(tauri::Error::Anyhow(anyhow::anyhow!(
            "invalid window height"
        )));
    }
    let (scale, pos, size) = (w.scale_factor()?, w.outer_position()?, w.outer_size()?);
    let scale = page_scale(scale, ratio);
    let req_height = (height.clamp(120.0, 1200.0) * scale).round() as u32;
    let req_width = (WINDOW_WIDTH * scale).round() as u32;
    let (room, geometry) = match w.current_monitor()? {
        Some(monitor) => {
            let area = monitor.work_area();
            let geometry = fit_geometry(
                (pos.x, pos.y),
                (size.width, size.height),
                req_width,
                req_height,
                (
                    area.position.x,
                    area.position.y,
                    area.size.width,
                    area.size.height,
                ),
            );
            (
                f64::from(area.size.height) / scale,
                geometry,
            )
        }
        None => {
            let top =
                grow_down(pos.y, size.height, req_height, (i32::MIN, i32::MAX));
            let left =
                widen_around_middle(pos.x, size.width, req_width, (i32::MIN, i32::MAX));
            (f64::MAX, (left, top, req_width, req_height))
        }
    };
    let (left, top, width, height) = geometry;
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SetWindowPos(
                hwnd: *mut c_void,
                insert_after: *mut c_void,
                x: i32,
                y: i32,
                cx: i32,
                cy: i32,
                flags: u32,
            ) -> i32;
        }
        const SWP_NOZORDER: u32 = 0x0004;
        const SWP_NOACTIVATE: u32 = 0x0010;
        let hwnd = w.hwnd()?;
        let ok = unsafe {
            SetWindowPos(
                hwnd.0,
                std::ptr::null_mut(),
                left,
                top,
                width as i32,
                height as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
        if ok == 0 {
            return Err(tauri::Error::Io(std::io::Error::last_os_error()));
        }
    }
    #[cfg(not(windows))]
    {
        w.set_size(tauri::PhysicalSize::new(width, height))?;
        w.set_position(tauri::PhysicalPosition::new(left, top))?;
    }
    Ok(room)
}

/// Puts a window in front of whatever the user is doing, like IDM's dialogs.
/// Windows only lets a background app flash its taskbar button, but a
/// window that is briefly "always on top" still appears above everything;
/// it then drops back to a normal window, staying in front.
fn bring_to_front<R: tauri::Runtime>(w: &WebviewWindow<R>) {
    let _ = w.unminimize();
    let _ = w.show();
    let _ = w.set_always_on_top(true);
    let _ = w.set_focus();
    // Linux desktops refuse to let a background app take focus, so also ask the
    // shell to point at the window (#24), and leave the "New download" dialog
    // on top: it is small, and waits for an answer.
    #[cfg(target_os = "linux")]
    {
        let _ = w.request_user_attention(Some(tauri::UserAttentionType::Critical));
        if w.label().starts_with("new-") {
            return;
        }
    }
    let w = w.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(600));
        let _ = w.set_focus();
        let _ = w.set_always_on_top(false);
    });
}

/// Opens `download.html?{query}` in a window called `label`, or brings an
/// existing one forward.
///
/// The window is built on its own thread. Building one on the main thread,
/// which is where synchronous commands run, deadlocks WebView2 on Windows:
/// pasting a YouTube link froze the whole app (#4).
pub fn open<R: tauri::Runtime>(
    app: &AppHandle<R>,
    label: &str,
    query: &str,
    title: &str,
) -> tauri::Result<()> {
    open_with_callback(app, label, query, title, |_| {})
}

/// Like [`open`], but runs `on_done(ok)` once the background build finishes
/// (or immediately if the window already exists).
pub fn open_with_callback<R: tauri::Runtime, F>(
    app: &AppHandle<R>,
    label: &str,
    query: &str,
    title: &str,
    on_done: F,
) -> tauri::Result<()>
where
    F: FnOnce(bool) + Send + 'static,
{
    if let Some(w) = app.get_webview_window(label) {
        bring_to_front(&w);
        on_done(true);
        return Ok(());
    }
    let (app, label, query, title) = (
        app.clone(),
        label.to_string(),
        query.to_string(),
        title.to_string(),
    );
    std::thread::spawn(move || {
        // Transparent and frameless: the page draws the whole window (rounded
        // card and shadow), so no native frame, border or unpainted edge shows.
        let built = WebviewWindowBuilder::new(
            &app,
            &label,
            WebviewUrl::App(format!("download.html?{query}").into()),
        )
        .title(&title)
        // Tall enough for the New download window with every row (it has
        // grown since 0.4.0); the page then shrinks it to what it shows.
        .inner_size(WINDOW_WIDTH, 560.0)
        .resizable(false)
        .maximizable(false)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .center()
        .focused(true)
        .always_on_top(true)
        .build();
        match built {
            Ok(w) => {
                bring_to_front(&w);
                on_done(true);
            }
            Err(e) => {
                crate::log::line(&format!("could not open window {label}: {e:#}"));
                on_done(false);
            }
        }
    });
    Ok(())
}

/// How much of the window's top drag strip must overlap a monitor's work
/// area to count as reachable. Only the top strip counts: the main window is
/// frameless, so seeing just its bottom edge does not let the user grab it.
const MIN_VISIBLE_WIDTH: f64 = 80.0;
const MIN_VISIBLE_HEIGHT: f64 = 24.0;
const DRAG_STRIP_HEIGHT: f64 = 48.0;

/// The main window's logical size limits from `tauri.conf.json` and the
/// physical size ceiling accepted from disk.
pub const MIN_MAIN_WIDTH: u32 = 820;
pub const MIN_MAIN_HEIGHT: u32 = 520;
pub const MAX_MAIN_SIZE: u32 = 16_384;

/// The main window's last normal (unmaximized) position and inner size, and
/// whether it was maximized, in physical pixels. Position pairs with
/// `set_position` on restore and inner size with `set_size`, so the window
/// does not grow by its frame or shadow margins on every restart. Kept in
/// `window.json` beside `settings.json`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct MainWindowState {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

#[derive(Clone, Copy, Debug)]
struct MonitorArea {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f64,
}

fn valid_window_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

fn clamped_main_size(width: u32, height: u32, scale: f64) -> (u32, u32) {
    let scale = valid_window_scale(scale);
    let min_width = ((f64::from(MIN_MAIN_WIDTH) * scale).round() as u32).min(MAX_MAIN_SIZE);
    let min_height = ((f64::from(MIN_MAIN_HEIGHT) * scale).round() as u32).min(MAX_MAIN_SIZE);
    (width.max(min_width), height.max(min_height))
}

/// Picks the monitor whose top drag strip overlap is largest among those
/// with a grabbable strip, and clamps the restored size to that monitor's
/// scale. With no monitors to check against, `fallback_scale` is used.
fn restored_rect(
    state: &MainWindowState,
    monitors: &[MonitorArea],
    fallback_scale: f64,
) -> Option<(i32, i32, u32, u32)> {
    if state.width == 0
        || state.height == 0
        || state.width > MAX_MAIN_SIZE
        || state.height > MAX_MAIN_SIZE
    {
        return None;
    }
    if monitors.is_empty() {
        let (width, height) = clamped_main_size(state.width, state.height, fallback_scale);
        return Some((state.x, state.y, width, height));
    }

    let left = i64::from(state.x);
    let top = i64::from(state.y);
    let mut best: Option<(i64, f64)> = None;
    for m in monitors {
        let scale = valid_window_scale(m.scale);
        // Score monitors on the raw saved rect so a neighbor's larger DPI
        // minimum cannot inflate overlap before a target is chosen.
        let strip_height = ((DRAG_STRIP_HEIGHT * scale).round() as i64)
            .max(1)
            .min(i64::from(state.height));
        let strip_bottom = top + strip_height;
        let right = left + i64::from(state.width);
        let overlap_w =
            (right.min(i64::from(m.x) + i64::from(m.width)) - left.max(i64::from(m.x))).max(0);
        let overlap_h =
            (strip_bottom.min(i64::from(m.y) + i64::from(m.height)) - top.max(i64::from(m.y))).max(0);
        let min_visible_w = ((MIN_VISIBLE_WIDTH * scale).round() as i64).max(1);
        let min_visible_h = ((MIN_VISIBLE_HEIGHT * scale).round() as i64).max(1);
        if overlap_w >= min_visible_w && overlap_h >= min_visible_h {
            let area = overlap_w * overlap_h;
            if best.is_none_or(|(prev_area, _)| area > prev_area) {
                best = Some((area, scale));
            }
        }
    }

    best.map(|(_, scale)| {
        let (width, height) = clamped_main_size(state.width, state.height, scale);
        (state.x, state.y, width, height)
    })
}

fn main_window_path<R: tauri::Runtime>(app: &AppHandle<R>) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|dir| dir.join("window.json"))
}

fn load_main_state(app: &AppHandle) -> Option<MainWindowState> {
    let raw = std::fs::read_to_string(main_window_path(app)?).ok()?;
    serde_json::from_str(&raw).ok()
}

/// A snapshot of the main window taken by `remember_main`.
#[derive(Clone, Copy, Debug)]
struct MainWindowSample {
    minimized: bool,
    visible: bool,
    maximized: bool,
    rect: Option<(i32, i32, u32, u32)>,
    work_area: Option<(u32, u32)>,
}

/// Tracks the main window's latest known geometry and decides when it is
/// worth writing to disk. Pure state machine so timing and event ordering
/// edge cases are unit-tested without a window or filesystem.
struct MainWindowTracker {
    restored: bool,
    observed: bool,
    pending_maximize: bool,
    awaiting_maximize: Option<Instant>,
    normal: Option<(i32, i32, u32, u32)>,
    prev_normal: Option<(i32, i32, u32, u32)>,
    maximized: bool,
    last_written: Option<(MainWindowState, Instant)>,
}

impl MainWindowTracker {
    const fn new() -> Self {
        Self {
            restored: false,
            observed: false,
            pending_maximize: false,
            awaiting_maximize: None,
            normal: None,
            prev_normal: None,
            maximized: false,
            last_written: None,
        }
    }

    fn finish_restore(
        &mut self,
        restored_normal: Option<(i32, i32, u32, u32)>,
        maximized: bool,
        defer_maximize: bool,
        now: Instant,
    ) {
        self.restored = true;
        self.observed = false;
        self.prev_normal = None;
        // Disk still holds the file's values; only an actual write records
        // `last_written`, so clamped/restored-in-memory state is never marked
        // as already persisted.
        self.last_written = None;
        self.normal = restored_normal.filter(|r| r.2 > 0 && r.3 > 0);
        self.maximized = maximized;
        // Only Windows defers maximize until after the window is shown; the
        // 2000ms guard window starts when maximize is actually triggered.
        self.pending_maximize = maximized && defer_maximize;
        self.awaiting_maximize = (maximized && !defer_maximize).then_some(now);
    }

    /// Consumes a deferred maximize once the window is visible, returning
    /// whether the caller should now call `maximize()`.
    fn take_pending_maximize(&mut self, visible: bool, now: Instant) -> bool {
        if !self.pending_maximize || !visible {
            return false;
        }
        self.pending_maximize = false;
        self.awaiting_maximize = Some(now);
        true
    }

    fn observe(&mut self, sample: MainWindowSample, now: Instant) {
        if !self.restored || sample.minimized || !sample.visible || self.pending_maximize {
            return;
        }
        if let Some(since) = self.awaiting_maximize {
            if sample.maximized {
                self.awaiting_maximize = None;
            } else if now.saturating_duration_since(since) >= Duration::from_millis(2000) {
                self.awaiting_maximize = None;
            } else {
                // Transitional non-maximized event before async maximize lands.
                return;
            }
        }
        self.observed = true;

        if sample.maximized {
            if !self.maximized {
                // Only a transient size already covering the whole work area
                // is treated as Windows' pre-WM_SIZE maximize geometry. Real
                // user moves of a smaller window are never rolled back by time.
                if let (Some((work_w, work_h)), Some(normal), Some(prev)) =
                    (sample.work_area, self.normal, self.prev_normal)
                {
                    if work_w > 0
                        && work_h > 0
                        && normal.2 >= work_w
                        && normal.3 >= work_h
                        && (prev.2 < work_w || prev.3 < work_h)
                    {
                        self.normal = Some(prev);
                    }
                }
            }
            self.maximized = true;
        } else {
            self.maximized = false;
            if let Some(rect) = sample.rect {
                if rect.2 > 0 && rect.3 > 0 && self.normal != Some(rect) {
                    self.prev_normal = self.normal;
                    self.normal = Some(rect);
                }
            }
        }
    }

    fn candidate(&self) -> Option<MainWindowState> {
        if self.normal.is_none() && !self.maximized {
            return None;
        }
        let (x, y, width, height) = self.normal.unwrap_or((0, 0, 0, 0));
        Some(MainWindowState {
            x,
            y,
            width,
            height,
            maximized: self.maximized,
        })
    }

    fn should_write(&self, state: MainWindowState, force: bool, now: Instant) -> bool {
        // Never overwrite disk with pre-restore/placeholder state before a
        // real visible window has been observed and deferred maximize ran.
        if !self.observed || self.pending_maximize {
            return false;
        }
        let Some((last, at)) = self.last_written else {
            return true;
        };
        if last == state {
            return false;
        }
        if force {
            return true;
        }
        state.maximized != last.maximized
            || now.saturating_duration_since(at) >= Duration::from_millis(400)
    }

    fn record_written(&mut self, state: MainWindowState, now: Instant) {
        self.last_written = Some((state, now));
    }
}

static MAIN_TRACKER: Mutex<MainWindowTracker> = Mutex::new(MainWindowTracker::new());
static LAST_SAVE_ERROR: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// Same atomic replacement as `manager::save_json`: write a sibling temp
/// file, then rename it over `window.json`.
fn write_main_state(path: &Path, state: &MainWindowState) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn save_main_state<R: tauri::Runtime>(app: &AppHandle<R>, state: &MainWindowState) -> io::Result<()> {
    let result = match main_window_path(app) {
        Some(path) => write_main_state(&path, state),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "app data directory unavailable",
        )),
    };
    result.map_err(|e| {
        let msg = e.to_string();
        let should_log = match LAST_SAVE_ERROR.lock() {
            Ok(mut last) => {
                let now = Instant::now();
                let repeat = last
                    .as_ref()
                    .is_some_and(|(prev, at)| prev == &msg && now.saturating_duration_since(*at) < Duration::from_secs(60));
                if !repeat {
                    *last = Some((msg, now));
                }
                !repeat
            }
            Err(_) => true,
        };
        if should_log {
            crate::log::line(&format!("could not save main window state: {e}"));
        }
        e
    })
}

fn place_main_at<R: tauri::Runtime>(w: &WebviewWindow<R>, x: i32, y: i32) {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SetWindowPos(
                hwnd: *mut c_void,
                insert_after: *mut c_void,
                x: i32,
                y: i32,
                cx: i32,
                cy: i32,
                flags: u32,
            ) -> i32;
        }
        const SWP_NOSIZE: u32 = 0x0001;
        const SWP_NOZORDER: u32 = 0x0004;
        const SWP_NOACTIVATE: u32 = 0x0010;
        let placed = w.hwnd().is_ok_and(|hwnd| unsafe {
            SetWindowPos(
                hwnd.0,
                std::ptr::null_mut(),
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            ) != 0
        });
        if placed {
            return;
        }
    }
    let _ = w.set_position(PhysicalPosition::new(x, y));
}

/// Normal-bounds seed kept in memory for maximized saves. When `rect` is None
/// (saved monitor unplugged), valid historical bounds still seed the tracker
/// so a maximized session never persists (0, 0, 0, 0) over them.
fn normal_seed(
    state: &MainWindowState,
    rect: Option<(i32, i32, u32, u32)>,
) -> Option<(i32, i32, u32, u32)> {
    if rect.is_some() {
        return rect;
    }
    (state.width > 0
        && state.height > 0
        && state.width <= MAX_MAIN_SIZE
        && state.height <= MAX_MAIN_SIZE)
        .then_some((state.x, state.y, state.width, state.height))
}

/// Restores the main window's saved geometry and maximized state in `setup`,
/// before the window is shown. Marks the tracker restored on every exit path.
pub fn restore_main(app: &AppHandle) {
    struct RestoreGuard {
        normal: Option<(i32, i32, u32, u32)>,
        maximized: bool,
        defer_maximize: bool,
    }
    impl Drop for RestoreGuard {
        fn drop(&mut self) {
            if let Ok(mut tracker) = MAIN_TRACKER.lock() {
                tracker.finish_restore(
                    self.normal,
                    self.maximized,
                    self.defer_maximize,
                    Instant::now(),
                );
            }
        }
    }
    let mut guard = RestoreGuard { normal: None, maximized: false, defer_maximize: false };

    let Some(w) = app.get_webview_window("main") else {
        return;
    };
    let Some(state) = load_main_state(app) else {
        return;
    };
    let monitors: Vec<MonitorArea> = w
        .available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|m| {
            let area = m.work_area();
            MonitorArea {
                x: area.position.x,
                y: area.position.y,
                width: area.size.width,
                height: area.size.height,
                scale: m.scale_factor(),
            }
        })
        .collect();
    let rect = restored_rect(&state, &monitors, w.scale_factor().unwrap_or(1.0));
    if let Some((x, y, width, height)) = rect {
        // Move to the target monitor first so Windows' WM_DPICHANGED scale
        // change does not rescale an already-applied physical size.
        place_main_at(&w, x, y);
        let _ = w.set_size(PhysicalSize::new(width, height));
    }
    // Only Windows needs deferring because maximizing a hidden window is
    // unreliable there; elsewhere keep maximizing before the first show.
    // `pending_maximize` does not depend on `rect`, which is None when the
    // monitor that held the saved rect is unplugged.
    #[cfg(windows)]
    let defer_maximize = state.maximized;
    #[cfg(not(windows))]
    let defer_maximize = false;
    #[cfg(not(windows))]
    if state.maximized {
        let _ = w.maximize();
    }
    guard.normal = normal_seed(&state, rect);
    guard.maximized = state.maximized;
    guard.defer_maximize = defer_maximize;
}

/// Triggers a deferred maximize from `restore_main` after the main window is
/// visible. Keeps `pending_maximize` intact if the window is still hidden.
pub fn maximize_main_if_pending<R: tauri::Runtime>(app: &AppHandle<R>) {
    let Some(w) = app.get_webview_window("main") else {
        return;
    };
    let visible = w.is_visible().unwrap_or(false);
    let should_maximize = match MAIN_TRACKER.lock() {
        Ok(mut tracker) => tracker.take_pending_maximize(visible, Instant::now()),
        Err(_) => false,
    };
    if should_maximize {
        // Call outside MAIN_TRACKER: maximize can synchronously emit Resized,
        // whose handler re-acquires MAIN_TRACKER.
        let _ = w.maximize();
    }
}

fn main_is_maximized<R: tauri::Runtime>(w: &WebviewWindow<R>) -> bool {
    if w.is_maximized().unwrap_or(false) {
        return true;
    }
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn IsZoomed(hwnd: *mut std::ffi::c_void) -> i32;
        }
        if let Ok(hwnd) = w.hwnd() {
            if unsafe { IsZoomed(hwnd.0) } != 0 {
                return true;
            }
        }
    }
    false
}

/// Records the main window's latest state on every event (even when disk
/// writes are throttled) and persists when due or forced. Minimized or hidden
/// windows are not sampled, but a forced save still flushes newer in-memory
/// state that never reached disk.
pub fn remember_main<R: tauri::Runtime>(app: &AppHandle<R>, force: bool) {
    let Some(w) = app.get_webview_window("main") else {
        return;
    };
    // Safety net if `maximize_main_if_pending` saw `is_visible() == false`
    // right after an async `show()` (e.g. GTK): consume once we see it visible
    // and maximize outside MAIN_TRACKER. Awaiting_maximize keeps the
    // transitional size from overwriting `normal`.
    if w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false) {
        let should_maximize = match MAIN_TRACKER.lock() {
            Ok(mut tracker) => tracker.take_pending_maximize(true, Instant::now()),
            Err(_) => false,
        };
        if should_maximize {
            let _ = w.maximize();
        }
    }
    let minimized = w.is_minimized().unwrap_or(false);
    let visible = w.is_visible().unwrap_or(false);
    let is_maximized = main_is_maximized(&w);
    let rect = if !minimized && visible && !is_maximized {
        match (w.outer_position(), w.inner_size()) {
            (Ok(pos), Ok(size)) if size.width > 0 && size.height > 0 => {
                Some((pos.x, pos.y, size.width, size.height))
            }
            _ => None,
        }
    } else {
        None
    };
    let work_area = if !minimized && visible {
        w.current_monitor()
            .ok()
            .flatten()
            .map(|m| (m.work_area().size.width, m.work_area().size.height))
    } else {
        None
    };
    let now = Instant::now();
    let Ok(mut tracker) = MAIN_TRACKER.lock() else {
        return;
    };
    tracker.observe(
        MainWindowSample {
            minimized,
            visible,
            maximized: is_maximized,
            rect,
            work_area,
        },
        now,
    );
    let Some(state) = tracker.candidate() else {
        return;
    };
    if tracker.should_write(state, force, now) && save_main_state(app, &state).is_ok() {
        tracker.record_written(state, now);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        border_color_ref, fit_geometry, grow_down, is_download_card, normal_seed, page_scale,
        resize_around_middle,
        restored_rect, widen_around_middle, write_main_state, MainWindowSample, MainWindowState, MainWindowTracker,
        MonitorArea, MAX_MAIN_SIZE, MIN_MAIN_HEIGHT, MIN_MAIN_WIDTH,
    };

    fn mon(x: i32, y: i32, w: u32, h: u32, scale: f64) -> MonitorArea {
        MonitorArea { x, y, width: w, height: h, scale }
    }
    use std::time::{Duration, Instant};

    #[test]
    fn download_cards_are_the_dl_and_new_windows() {
        assert!(is_download_card("dl-1"));
        assert!(is_download_card("new-2"));
        assert!(!is_download_card("main"));
        assert!(!is_download_card("update-card"));
    }

    #[test]
    fn page_scale_uses_ratio_only_on_windows_when_valid() {
        for ratio in [0.5, 1.0, 2.0, 16.0] {
            let expected = if cfg!(windows) { ratio } else { 1.5 };
            assert_eq!(page_scale(1.5, ratio), expected, "ratio {ratio}");
        }
        for ratio in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            0.0,
            -1.0,
            0.4,
            16.1,
            400.0,
        ] {
            assert_eq!(page_scale(1.5, ratio), 1.5, "bad ratio {ratio}");
        }
        for bad_scale in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            0.0,
            -1.0,
        ] {
            assert_eq!(page_scale(bad_scale, f64::NAN), 1.0, "scale {bad_scale}");
            assert_eq!(page_scale(bad_scale, 400.0), 1.0, "scale {bad_scale}");
        }
    }

    #[test]
    fn resize_around_middle_keeps_the_middle_when_there_is_room() {
        assert_eq!(resize_around_middle(300, 200, 400, (0, 1000)), 200);
        assert_eq!(resize_around_middle(300, 400, 200, (0, 1000)), 400);
    }

    #[test]
    fn resize_around_middle_moves_away_from_the_edges() {
        assert_eq!(resize_around_middle(20, 200, 400, (0, 1000)), 0);
        assert_eq!(resize_around_middle(780, 200, 400, (0, 1000)), 600);
    }

    #[test]
    fn resize_around_middle_does_not_pull_off_screen_windows_back() {
        assert_eq!(resize_around_middle(-150, 200, 400, (0, 1000)), -250);
        assert_eq!(resize_around_middle(-50, 200, 400, (0, 1000)), -150);
        assert_eq!(resize_around_middle(900, 200, 400, (0, 1000)), 800);
    }

    #[test]
    fn resize_around_middle_does_not_overflow_at_extreme_bounds() {
        let min = i32::MIN;
        let max = i32::MAX;
        assert_eq!(resize_around_middle(min, 0, 0, (min, max)), min);
        assert_eq!(resize_around_middle(max, 0, 0, (min, max)), max);
        assert_eq!(resize_around_middle(min, 100, 200, (min, max)), min);
        assert_eq!(resize_around_middle(min, 200, 100, (min, max)), min + 50);
        assert_eq!(resize_around_middle(max, 100, 200, (min, max)), max - 50);
        let result = resize_around_middle(max - 5, 100, 300, (min, max));
        assert!(result <= max);
        let result = resize_around_middle(min + 5, 100, 300, (min, max));
        assert!(result >= min);
    }

    #[test]
    fn widen_around_middle_keeps_left_for_same_width() {
        assert_eq!(widen_around_middle(123, 500, 500, (0, 1000)), 123);
        assert_eq!(widen_around_middle(300, 400, 600, (0, 1000)), 200);
        assert_eq!(widen_around_middle(20, 400, 600, (0, 1000)), 0);
    }

    #[test]
    fn grow_down_keeps_top_anchored_and_yields_at_the_bottom_edge() {
        let screen = (0, 1040);
        assert_eq!(grow_down(240, 560, 300, screen), 240);
        assert_eq!(grow_down(240, 300, 788, screen), 240);
        // No room below: move up only by what is missing, never past the top.
        assert_eq!(grow_down(500, 300, 640, screen), 400);
        assert_eq!(grow_down(500, 300, 1200, screen), 0);
        // Dragged partly off the screen is not pulled back in.
        assert_eq!(grow_down(-50, 300, 560, screen), -50);
        assert_eq!(grow_down(900, 300, 280, screen), 900);
        assert_eq!(grow_down(900, 300, 560, screen), 640);
        // An unknown screen.
        assert_eq!(grow_down(370, 300, 560, (i32::MIN, i32::MAX)), 370);
    }

    #[test]
    fn grow_down_extreme_values_have_exact_expected_coordinates() {
        let min = i32::MIN;
        let max = i32::MAX;
        let cases = [
            (max, 0, 0, (min, max), max),
            (min, 100, 200, (min, max), min),
            (max, 100, 200, (min, max), max - 100),
            (min, 0, u32::MAX, (min, max), min),
            (max - 10, u32::MAX, 500, (0, 1040), max - 10),
            (min + 10, 0, u32::MAX, (-100, 1040), min + 10),
            (max, u32::MAX, 1, (0, max), max),
            (max - 5, 100, 300, (min, max), max - 205),
        ];
        for (top, old_height, height, limits, expected) in cases {
            assert_eq!(
                grow_down(top, old_height, height, limits),
                expected,
                "top={top}, old_height={old_height}, height={height}, limits={limits:?}"
            );
        }
    }

    #[test]
    fn a_visible_saved_rect_is_restored_as_saved() {
        let state = MainWindowState { x: 100, y: 80, width: 860, height: 560, maximized: false };
        assert_eq!(restored_rect(&state, &[mon(0, 0, 1920, 1040, 1.0)], 1.0), Some((100, 80, 860, 560)));
    }

    #[test]
    fn a_saved_rect_off_every_screen_or_only_a_sliver_is_not_restored() {
        let monitors = [mon(0, 0, 1920, 1040, 1.0)];
        let state = MainWindowState { x: 3000, y: 80, width: 860, height: 560, maximized: false };
        assert_eq!(restored_rect(&state, &monitors, 1.0), None);
        let sliver_w = MainWindowState { x: 1880, y: 80, width: 860, height: 560, maximized: false };
        assert_eq!(restored_rect(&sliver_w, &monitors, 1.0), None);
        let sliver_h = MainWindowState { x: 100, y: 1017, width: 860, height: 560, maximized: false };
        assert_eq!(restored_rect(&sliver_h, &monitors, 1.0), None);
        assert_eq!(restored_rect(&sliver_h, &[], 1.0), Some((100, 1017, 860, 560)));
    }

    #[test]
    fn a_window_with_only_its_bottom_40px_above_the_monitor_is_rejected() {
        let monitors = [mon(0, 0, 1920, 1040, 1.0)];
        let bottom_only = MainWindowState { x: 200, y: -520, width: 860, height: 560, maximized: false };
        assert_eq!(restored_rect(&bottom_only, &monitors, 1.0), None);
        let top_grabbable = MainWindowState { x: 200, y: 1000, width: 860, height: 560, maximized: false };
        assert_eq!(restored_rect(&top_grabbable, &monitors, 1.0), Some((200, 1000, 860, 560)));
        let exact_strip = MainWindowState { x: 200, y: -24, width: 860, height: 560, maximized: false };
        assert_eq!(restored_rect(&exact_strip, &monitors, 1.0), Some((200, -24, 860, 560)));
        let short_strip = MainWindowState { y: -25, ..exact_strip };
        assert_eq!(restored_rect(&short_strip, &monitors, 1.0), None);
    }

    #[test]
    fn a_saved_rect_on_a_secondary_screen_to_the_left_or_straddling_is_restored() {
        let monitors = [mon(0, 0, 1920, 1040, 1.0), mon(-1280, 0, 1280, 1024, 1.0)];
        let state = MainWindowState { x: -1000, y: 100, width: 860, height: 560, maximized: false };
        assert_eq!(restored_rect(&state, &monitors, 1.0), Some((-1000, 100, 860, 560)));
        let straddling = MainWindowState { x: -40, y: 100, width: 860, height: 560, maximized: false };
        assert_eq!(restored_rect(&straddling, &monitors, 1.0), Some((-40, 100, 860, 560)));
    }

    #[test]
    fn a_saved_rect_is_raised_to_the_minimum_size() {
        let state = MainWindowState { x: 100, y: 80, width: 400, height: 300, maximized: false };
        assert_eq!(
            restored_rect(&state, &[mon(0, 0, 1920, 1040, 1.0)], 1.0),
            Some((100, 80, MIN_MAIN_WIDTH, MIN_MAIN_HEIGHT))
        );
        assert_eq!(MIN_MAIN_WIDTH, 820);
        assert_eq!(MIN_MAIN_HEIGHT, 520);
    }

    #[test]
    fn a_saved_rect_scales_minimum_size_and_rejects_absurd_dimensions() {
        let state = MainWindowState { x: 100, y: 80, width: 400, height: 300, maximized: false };
        let hi_dpi = [mon(0, 0, 3840, 2160, 2.0)];
        assert_eq!(restored_rect(&state, &hi_dpi, 1.0), Some((100, 80, 1640, 1040)));
        assert_eq!(restored_rect(&state, &[], 2.0), Some((100, 80, 1640, 1040)));
        // Invalid scales fall back to 1.0.
        for bad_scale in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(restored_rect(&state, &[], bad_scale), Some((100, 80, 820, 520)));
            assert_eq!(
                restored_rect(&state, &[mon(0, 0, 3840, 2160, bad_scale)], 1.0),
                Some((100, 80, 820, 520))
            );
        }
        for bad in [
            MainWindowState { width: u32::MAX, ..state },
            MainWindowState { height: u32::MAX, ..state },
            MainWindowState { width: MAX_MAIN_SIZE + 1, ..state },
            MainWindowState { height: MAX_MAIN_SIZE + 1, ..state },
        ] {
            assert_eq!(restored_rect(&bad, &hi_dpi, 2.0), None);
            assert_eq!(restored_rect(&bad, &[], 1.0), None);
        }
    }

    #[test]
    fn mixed_dpi_uses_the_best_matching_monitors_scale_for_strip_and_minimum_size() {
        // Main monitor 100%, secondary monitor to its right at 200%.
        let monitors = [mon(0, 0, 1920, 1080, 1.0), mon(1920, 0, 3840, 2160, 2.0)];
        // At 200% the 96px strip reaches y=56, so 56px of it overlaps the work
        // area (>= 24*2 = 48px minimum); at 100% only 8px would overlap.
        let state = MainWindowState { x: 2000, y: -40, width: 900, height: 600, maximized: false };
        assert_eq!(restored_rect(&state, &monitors, 1.0), Some((2000, -40, 1640, 1040)));

        // A window wholly on the 100% monitor is never scored with the 200%
        // monitor's minimum size and wrongly pulled onto 200%.
        let on_left = MainWindowState { x: 1000, y: 100, width: 820, height: 520, maximized: false };
        assert_eq!(restored_rect(&on_left, &monitors, 1.0), Some((1000, 100, 820, 520)));

        // When two monitors both qualify, pick the one with larger strip overlap.
        let straddling = MainWindowState { x: 1600, y: 100, width: 1600, height: 900, maximized: false };
        assert_eq!(restored_rect(&straddling, &monitors, 1.0), Some((1600, 100, 1640, 1040)));
    }

    #[test]
    fn a_partly_visible_saved_rect_is_restored() {
        let monitors = [mon(0, 0, 1920, 1040, 1.0)];
        let state = MainWindowState { x: 1600, y: 800, width: 860, height: 560, maximized: false };
        assert_eq!(restored_rect(&state, &monitors, 1.0), Some((1600, 800, 860, 560)));
        let edge = MainWindowState { x: 1840, y: 1000, width: 860, height: 560, maximized: false };
        assert_eq!(restored_rect(&edge, &monitors, 1.0), Some((1840, 1000, 860, 560)));
    }

    #[test]
    fn a_saved_rect_with_no_size_is_not_restored() {
        let monitors = [mon(0, 0, 1920, 1040, 1.0)];
        for state in [
            MainWindowState::default(),
            MainWindowState { x: 100, y: 80, width: 0, height: 560, maximized: false },
            MainWindowState { x: 100, y: 80, width: 860, height: 0, maximized: false },
        ] {
            assert_eq!(restored_rect(&state, &monitors, 1.0), None);
            assert_eq!(restored_rect(&state, &[], 1.0), None);
        }
    }

    #[test]
    fn a_saved_rect_with_no_monitors_to_check_is_trusted() {
        let state = MainWindowState { x: 3000, y: -900, width: 860, height: 560, maximized: false };
        assert_eq!(restored_rect(&state, &[], 1.0), Some((3000, -900, 860, 560)));
    }

    fn normal_sample(x: i32, y: i32, w: u32, h: u32) -> MainWindowSample {
        MainWindowSample {
            minimized: false,
            visible: true,
            maximized: false,
            rect: Some((x, y, w, h)),
            work_area: Some((1920, 1040)),
        }
    }

    fn maximized_sample() -> MainWindowSample {
        MainWindowSample {
            minimized: false,
            visible: true,
            maximized: true,
            rect: None,
            work_area: Some((1920, 1040)),
        }
    }

    #[test]
    fn tracker_updates_memory_immediately_and_throttles_only_disk_writes() {
        let mut tracker = MainWindowTracker::new();
        let t0 = Instant::now();
        tracker.observe(normal_sample(100, 100, 820, 520), t0);
        assert_eq!(tracker.candidate(), None, "saves before restore are ignored");

        tracker.finish_restore(None, false, false, t0);
        tracker.observe(normal_sample(100, 100, 820, 520), t0);
        let first = tracker.candidate().unwrap();
        assert!(tracker.should_write(first, false, t0));
        tracker.record_written(first, t0);

        tracker.observe(normal_sample(140, 120, 820, 520), t0 + Duration::from_millis(100));
        assert_eq!(tracker.normal, Some((140, 120, 820, 520)), "memory is never throttled");
        let dragged = tracker.candidate().unwrap();
        assert!(!tracker.should_write(dragged, false, t0 + Duration::from_millis(399)));
        assert!(tracker.should_write(dragged, false, t0 + Duration::from_millis(400)));
        assert!(tracker.should_write(dragged, true, t0 + Duration::from_millis(101)));
    }

    #[test]
    fn tracker_drag_then_maximize_during_throttle_writes_the_dragged_bounds() {
        let mut tracker = MainWindowTracker::new();
        let t0 = Instant::now();
        tracker.finish_restore(None, false, false, t0);
        tracker.observe(normal_sample(100, 100, 820, 520), t0);
        let initial = tracker.candidate().unwrap();
        tracker.record_written(initial, t0);

        tracker.observe(normal_sample(160, 140, 860, 540), t0 + Duration::from_millis(100));
        assert!(!tracker.should_write(tracker.candidate().unwrap(), false, t0 + Duration::from_millis(100)));

        let at = t0 + Duration::from_millis(200);
        tracker.observe(maximized_sample(), at);
        let candidate = tracker.candidate().unwrap();
        assert_eq!((candidate.x, candidate.y, candidate.width, candidate.height), (160, 140, 860, 540));
        assert!(candidate.maximized);
        assert!(tracker.should_write(candidate, false, at), "maximized flip writes immediately");
        tracker.record_written(candidate, at);
        assert!(!tracker.should_write(candidate, false, at + Duration::from_millis(10)));
    }

    #[test]
    fn tracker_drag_then_minimize_or_hide_and_force_quit_flushes_latest_position() {
        for minimize in [true, false] {
            let mut tracker = MainWindowTracker::new();
            let t0 = Instant::now();
            tracker.finish_restore(None, false, false, t0);
            tracker.observe(normal_sample(100, 100, 820, 520), t0);
            let initial = tracker.candidate().unwrap();
            tracker.record_written(initial, t0);

            tracker.observe(normal_sample(240, 200, 860, 540), t0 + Duration::from_millis(50));
            assert!(!tracker.should_write(tracker.candidate().unwrap(), false, t0 + Duration::from_millis(50)));

            let hidden_sample = MainWindowSample {
                minimized: minimize,
                visible: !minimize,
                maximized: false,
                rect: None,
                work_area: None,
            };
            tracker.observe(hidden_sample, t0 + Duration::from_millis(80));
            let candidate = tracker.candidate().unwrap();
            assert_eq!((candidate.x, candidate.y, candidate.width, candidate.height), (240, 200, 860, 540));
            assert!(tracker.should_write(candidate, true, t0 + Duration::from_millis(90)));
            tracker.record_written(candidate, t0 + Duration::from_millis(90));
            assert!(!tracker.should_write(candidate, true, t0 + Duration::from_millis(200)));
        }
    }

    #[test]
    fn border_color_ref_encodes_theme_colors_and_never_uses_color_none() {
        assert_eq!(border_color_ref(true), u32::from_le_bytes([207, 207, 212, 0]));
        assert_eq!(border_color_ref(false), u32::from_le_bytes([9, 10, 12, 0]));
        assert_ne!(border_color_ref(true), 0xFFFF_FFFE);
        assert_ne!(border_color_ref(false), 0xFFFF_FFFE);
    }

    #[test]
    fn tracker_pending_maximize_ignores_normal_events_before_consumption() {
        let mut tracker = MainWindowTracker::new();
        let t0 = Instant::now();
        let normal = Some((120, 80, 900, 600));
        tracker.finish_restore(normal, true, true, t0);
        assert!(tracker.pending_maximize);
        assert_eq!(tracker.awaiting_maximize, None);

        tracker.observe(normal_sample(30, 40, 1120, 700), t0 + Duration::from_millis(50));
        assert_eq!(tracker.normal, normal);
        assert!(tracker.maximized);
        assert!(!tracker.observed);
        let saved = tracker.candidate().unwrap();
        assert_eq!((saved.x, saved.y, saved.width, saved.height), (120, 80, 900, 600));
        assert!(saved.maximized, "candidate keeps saved maximized state");
        assert!(!tracker.should_write(saved, true, t0 + Duration::from_millis(50)));

        // Off-screen rect rejected (monitor unplugged) still defers maximize.
        let mut off_screen = MainWindowTracker::new();
        off_screen.finish_restore(None, true, true, t0);
        assert!(!off_screen.should_write(MainWindowState::default(), true, t0));
        off_screen.observe(normal_sample(0, 0, 800, 600), t0 + Duration::from_millis(50));
        assert_eq!(off_screen.normal, None);
        assert!(off_screen.maximized && off_screen.pending_maximize);
        assert!(off_screen.candidate().unwrap().maximized);
        assert!(!off_screen.should_write(off_screen.candidate().unwrap(), true, t0));
    }

    #[test]
    fn tracker_pending_maximize_consumes_once_when_visible() {
        let mut tracker = MainWindowTracker::new();
        let t0 = Instant::now();
        tracker.finish_restore(Some((120, 80, 900, 600)), true, true, t0);

        assert!(!tracker.take_pending_maximize(false, t0 + Duration::from_millis(10)));
        assert!(tracker.pending_maximize);
        assert_eq!(tracker.awaiting_maximize, None);

        let shown_at = t0 + Duration::from_millis(500);
        assert!(tracker.take_pending_maximize(true, shown_at));
        assert!(!tracker.pending_maximize);
        assert_eq!(tracker.awaiting_maximize, Some(shown_at));
        assert!(!tracker.take_pending_maximize(true, shown_at + Duration::from_millis(20)));
        assert_eq!(tracker.awaiting_maximize, Some(shown_at));

        // The 2s transitional guard starts at consumption, not restore time.
        tracker.observe(normal_sample(30, 40, 1000, 700), shown_at + Duration::from_millis(1999));
        assert_eq!(tracker.normal, Some((120, 80, 900, 600)));
        assert!(tracker.maximized);
        assert!(!tracker.observed);
        tracker.observe(maximized_sample(), shown_at + Duration::from_millis(2100));
        assert_eq!(tracker.awaiting_maximize, None);
        assert!(tracker.observed);
    }

    #[test]
    fn restore_without_deferred_maximize_enters_awaiting_immediately() {
        let mut tracker = MainWindowTracker::new();
        let t0 = Instant::now();
        tracker.finish_restore(Some((120, 80, 900, 600)), true, false, t0);
        assert!(!tracker.pending_maximize);
        assert_eq!(tracker.awaiting_maximize, Some(t0));
        assert!(tracker.maximized);

        tracker.observe(normal_sample(30, 40, 1120, 700), t0 + Duration::from_millis(50));
        assert_eq!(tracker.normal, Some((120, 80, 900, 600)));
        assert!(!tracker.observed, "dropped transitional events are not observations");
        assert!(!tracker.should_write(tracker.candidate().unwrap(), true, t0 + Duration::from_millis(50)));
        tracker.observe(maximized_sample(), t0 + Duration::from_millis(100));
        assert!(tracker.observed);
        assert_eq!(tracker.awaiting_maximize, None);
        assert_eq!(tracker.normal, Some((120, 80, 900, 600)));
        assert!(tracker.maximized);
        assert!(tracker.should_write(tracker.candidate().unwrap(), true, t0 + Duration::from_millis(100)));
    }

    #[test]
    fn unplugged_monitor_maximized_restore_keeps_historical_normal_bounds() {
        // Historical rect sits on an unplugged 3000px monitor: restored_rect
        // rejects it, but normal_seed retains it for maximized state.
        let state = MainWindowState { x: 3000, y: 80, width: 860, height: 560, maximized: true };
        let rect = restored_rect(&state, &[mon(0, 0, 1920, 1040, 1.0)], 1.0);
        assert_eq!(rect, None);
        let seed = normal_seed(&state, rect);
        assert_eq!(seed, Some((3000, 80, 860, 560)));
        // Invalid sizes never seed normal.
        let zero_size = MainWindowState { width: 0, ..state };
        assert_eq!(normal_seed(&zero_size, None), None);

        let mut tracker = MainWindowTracker::new();
        let t0 = Instant::now();
        tracker.finish_restore(seed, true, true, t0);
        assert!(tracker.take_pending_maximize(true, t0));

        // Transitional normal events are dropped before `observed` flips true.
        tracker.observe(normal_sample(50, 60, 1280, 720), t0 + Duration::from_millis(50));
        assert!(!tracker.observed);
        assert_eq!(tracker.normal, seed);
        assert!(!tracker.should_write(tracker.candidate().unwrap(), true, t0 + Duration::from_millis(50)));

        // Once maximized lands, saved maximized state keeps historical coords.
        tracker.observe(maximized_sample(), t0 + Duration::from_millis(100));
        assert!(tracker.observed);
        let saved = tracker.candidate().unwrap();
        assert_eq!((saved.x, saved.y, saved.width, saved.height), (3000, 80, 860, 560));
        assert!(saved.maximized);
        assert!(tracker.should_write(saved, true, t0 + Duration::from_millis(100)));

        // User unmaximizes on the current monitor: real rect replaces the seed.
        tracker.observe(normal_sample(60, 70, 900, 600), t0 + Duration::from_secs(5));
        let after_unmaximize = tracker.candidate().unwrap();
        assert_eq!((after_unmaximize.x, after_unmaximize.y, after_unmaximize.width, after_unmaximize.height), (60, 70, 900, 600));
        assert!(!after_unmaximize.maximized);
    }

    #[test]
    fn off_screen_maximized_background_quit_without_show_never_overwrites_disk() {
        let mut tracker = MainWindowTracker::new();
        let t0 = Instant::now();
        // restored_rect returned None (monitor unplugged), maximized = true.
        tracker.finish_restore(None, true, true, t0);
        let candidate = tracker.candidate().unwrap();
        assert_eq!((candidate.x, candidate.y, candidate.width, candidate.height), (0, 0, 0, 0));
        assert!(candidate.maximized);
        assert!(!tracker.should_write(candidate, true, t0));

        // Still hidden background events do not count as a window observation.
        tracker.observe(MainWindowSample {
            minimized: false,
            visible: false,
            maximized: false,
            rect: None,
            work_area: None,
        }, t0 + Duration::from_millis(100));
        assert!(!tracker.observed);
        assert!(!tracker.should_write(candidate, true, t0 + Duration::from_millis(100)));
    }

    #[test]
    fn tracker_keeps_normal_while_maximized_and_updates_after_unmaximize() {
        let mut tracker = MainWindowTracker::new();
        let t0 = Instant::now();
        tracker.finish_restore(Some((100, 100, 900, 600)), false, false, t0);

        tracker.observe(maximized_sample(), t0 + Duration::from_millis(10));
        assert_eq!(tracker.normal, Some((100, 100, 900, 600)));
        assert!(tracker.maximized);

        tracker.observe(normal_sample(140, 120, 920, 620), t0 + Duration::from_millis(20));
        assert_eq!(tracker.normal, Some((140, 120, 920, 620)));
        assert!(!tracker.maximized);
    }

    #[test]
    fn tracker_restore_maximized_ignores_transitional_normal_events() {
        let mut tracker = MainWindowTracker::new();
        let t0 = Instant::now();
        tracker.finish_restore(Some((-220, 40, 900, 600)), true, true, t0);
        assert!(tracker.take_pending_maximize(true, t0));
        assert_eq!(tracker.normal, Some((-220, 40, 900, 600)));
        assert!(tracker.maximized);
        assert_eq!(tracker.last_written, None);

        tracker.observe(normal_sample(0, 0, 1120, 700), t0 + Duration::from_millis(50));
        assert_eq!(tracker.normal, Some((-220, 40, 900, 600)));
        assert!(tracker.maximized, "transitional event must not clear maximized");

        tracker.observe(maximized_sample(), t0 + Duration::from_millis(120));
        assert_eq!(tracker.awaiting_maximize, None);
        assert_eq!(tracker.normal, Some((-220, 40, 900, 600)));
    }

    #[test]
    fn maximized_without_restored_normal_restarts_into_awaiting_maximize() {
        // First session: no normal coordinates ever known, maximized quit writes
        // width/height 0 with maximized=true.
        let mut first = MainWindowTracker::new();
        let t0 = Instant::now();
        first.finish_restore(None, true, true, t0);
        assert!(first.take_pending_maximize(true, t0));
        first.observe(maximized_sample(), t0 + Duration::from_millis(20));
        let saved = first.candidate().unwrap();
        assert!(saved.maximized && saved.width == 0 && saved.height == 0);
        assert!(first.should_write(saved, true, t0 + Duration::from_millis(20)));
        first.record_written(saved, t0);
        let on_disk = serde_json::to_string(&saved).unwrap();

        // Next launch: restored_rect rejects width=0, but maximized=true must
        // still enter awaiting_maximize and keep transitional events out.
        let loaded: MainWindowState = serde_json::from_str(&on_disk).unwrap();
        let restored_normal = restored_rect(&loaded, &[], 1.0);
        assert_eq!(restored_normal, None);
        let mut second = MainWindowTracker::new();
        let t1 = t0 + Duration::from_secs(10);
        second.finish_restore(restored_normal, loaded.maximized, true, t1);
        assert!(second.maximized);
        assert!(second.pending_maximize);
        assert_eq!(second.awaiting_maximize, None);
        assert!(second.take_pending_maximize(true, t1));
        assert_eq!(second.awaiting_maximize, Some(t1));

        second.observe(normal_sample(40, 60, 860, 560), t1 + Duration::from_millis(50));
        assert_eq!(second.normal, None, "transitional geometry is not stored as normal");
        assert!(second.maximized);
        assert!(second.candidate().unwrap().maximized);

        second.observe(maximized_sample(), t1 + Duration::from_millis(100));
        assert_eq!(second.awaiting_maximize, None);
        assert!(second.maximized);
    }

    #[test]
    fn tracker_awaiting_maximize_times_out_after_two_seconds() {
        let mut tracker = MainWindowTracker::new();
        let t0 = Instant::now();
        tracker.finish_restore(Some((-220, 40, 900, 600)), true, true, t0);
        assert!(tracker.take_pending_maximize(true, t0));

        tracker.observe(normal_sample(30, 50, 1000, 700), t0 + Duration::from_millis(1999));
        assert_eq!(tracker.normal, Some((-220, 40, 900, 600)));
        assert!(tracker.maximized);

        tracker.observe(normal_sample(30, 50, 1000, 700), t0 + Duration::from_millis(2000));
        assert_eq!(tracker.awaiting_maximize, None);
        assert_eq!(tracker.normal, Some((30, 50, 1000, 700)));
        assert!(!tracker.maximized);
    }

    #[test]
    fn tracker_keeps_real_dragged_position_even_when_maximized_within_10_or_79ms() {
        for delta_ms in [10u64, 50, 79] {
            let mut tracker = MainWindowTracker::new();
            let t0 = Instant::now();
            tracker.finish_restore(Some((100, 100, 860, 560)), false, false, t0);
            tracker.observe(normal_sample(250, 180, 860, 560), t0);
            let at = t0 + Duration::from_millis(delta_ms);
            tracker.observe(maximized_sample(), at);
            assert_eq!(
                tracker.normal,
                Some((250, 180, 860, 560)),
                "real drag {delta_ms}ms before maximize must not be rolled back"
            );
        }
    }

    #[test]
    fn tracker_rolls_back_only_work_area_covering_transition_geometry() {
        let mut tracker = MainWindowTracker::new();
        let t0 = Instant::now();
        tracker.finish_restore(Some((100, 100, 860, 560)), false, false, t0);

        // Transitional size covers the whole work area, unlike prev_normal.
        tracker.observe(normal_sample(0, 0, 1920, 1040), t0 + Duration::from_millis(5));
        tracker.observe(maximized_sample(), t0 + Duration::from_millis(7));
        assert_eq!(tracker.normal, Some((100, 100, 860, 560)));

        // Width alone covering work_area is not enough.
        let mut partial = MainWindowTracker::new();
        partial.finish_restore(Some((100, 100, 860, 560)), false, false, t0);
        partial.observe(normal_sample(0, 0, 1920, 900), t0 + Duration::from_millis(5));
        partial.observe(maximized_sample(), t0 + Duration::from_millis(7));
        assert_eq!(partial.normal, Some((0, 0, 1920, 900)));
    }

    #[test]
    fn write_main_state_creates_parents_replaces_and_reports_errors() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "swiftdl-window-state-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("nested").join("window.json");
        let first = MainWindowState { x: 1, y: 2, width: 860, height: 560, maximized: false };
        let second = MainWindowState { x: 3, y: 4, width: 900, height: 600, maximized: true };
        write_main_state(&path, &first).unwrap();
        write_main_state(&path, &second).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(serde_json::from_str::<MainWindowState>(&raw).unwrap(), second);
        assert!(!path.with_extension("json.tmp").exists());

        // Parent component is a regular file, so create_dir_all must fail.
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        assert!(write_main_state(&blocker.join("window.json"), &first).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_main_window_state_round_trips_and_tolerates_partial_files() {
        let state = MainWindowState { x: -100, y: 80, width: 860, height: 560, maximized: true };
        let json = serde_json::to_string(&state).unwrap();
        assert!(json.contains("\"maximized\":true"));
        assert_eq!(serde_json::from_str::<MainWindowState>(&json).unwrap(), state);
        assert_eq!(
            serde_json::from_str::<MainWindowState>(r#"{"width":860,"height":560}"#).unwrap(),
            MainWindowState { x: 0, y: 0, width: 860, height: 560, maximized: false }
        );
        assert_eq!(serde_json::from_str::<MainWindowState>("{}").unwrap(), MainWindowState::default());
    }

    #[test]
    fn fit_geometry_clamps_the_first_scaled_request_and_stays_inside() {
        let work_area = (0, 0, 1000, 720);
        // Initial top=80, height=560; zoom 2.0 requests physical 960,
        // which must be clamped to the work area (720) before placement.
        let (left, top, width, height) =
            fit_geometry((0, 80), (552, 560), 1104, 960, work_area);
        assert_eq!(width, 1000);
        assert_eq!(height, 720);
        assert_eq!(top, 0);
        assert_eq!(left, 0);
        assert_eq!(top + height as i32, 720);

        // Shrinking to 656 afterwards must remain fully inside [0, 720].
        let (_, top2, _, height2) =
            fit_geometry((left, top), (width, height), width, 656, work_area);
        assert_eq!(height2, 656);
        assert_eq!(top2, top);
        assert!(top2 + height2 as i32 <= 720);

        // Growing from an interior top edge keeps that top edge fixed.
        let (_, anchored_top, _, anchored_h) =
            fit_geometry((100, 120), (552, 400), 552, 500, work_area);
        assert_eq!(anchored_top, 120);
        assert_eq!(anchored_h, 500);
    }
}
