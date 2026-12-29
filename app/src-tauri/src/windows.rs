//! Small per-download windows, like IDM's: "New download" when the browser
//! hands over a file, then live progress, then "Download complete".

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

/// Frameless windows on Windows 11 get a 1px light border from the system,
/// which looks like a white frame in dark mode. Ask for no border and
/// rounded corners; the shadow stays.
pub fn polish(window: &WebviewWindow) {
    #[cfg(windows)]
    {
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
        const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
        const DWMWA_BORDER_COLOR: u32 = 34;
        const DWMWCP_ROUND: u32 = 2;
        const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
        if let Ok(hwnd) = window.hwnd() {
            unsafe {
                DwmSetWindowAttribute(
                    hwnd.0,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    (&DWMWCP_ROUND as *const u32).cast(),
                    4,
                );
                DwmSetWindowAttribute(
                    hwnd.0,
                    DWMWA_BORDER_COLOR,
                    (&DWMWA_COLOR_NONE as *const u32).cast(),
                    4,
                );
            }
        }
    }
    #[cfg(not(windows))]
    let _ = window;
}

/// Card width plus the transparent margin the page uses for its shadow.
const WINDOW_WIDTH: f64 = 520.0 + 2.0 * 16.0;

fn is_download_card(label: &str) -> bool {
    label.starts_with("dl-") || label.starts_with("new-")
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
    let top = resize_around_middle(pos.1, size.1, height, limits);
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
                resize_around_middle(pos.y, size.height, req_height, (i32::MIN, i32::MAX));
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

#[cfg(test)]
mod tests {
    use super::{
        fit_geometry, is_download_card, page_scale, resize_around_middle, widen_around_middle,
    };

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
        assert!(top2 >= 0);
        assert!(top2 + height2 as i32 <= 720);
    }
}
