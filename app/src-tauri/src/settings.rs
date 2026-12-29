use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A file type's category: which extensions belong to it and where "Sort by
/// file type" saves it. The names are fixed (the sidebar and icons use them);
/// the folder and extensions are the user's (#30).
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Category {
    pub name: String,
    /// A folder name inside the download folder ("Videos"), or a full path
    /// anywhere ("D:\Media\Video"). Empty saves into the download folder.
    pub folder: String,
    /// Lowercase, without the dot.
    pub extensions: Vec<String>,
}

impl Default for Category {
    fn default() -> Self {
        Self {
            name: String::new(),
            folder: String::new(),
            extensions: vec![],
        }
    }
}

const BUILT_IN: [(&str, &str); 6] = [
    ("Video", "mp4 mkv avi mov webm flv wmv m4v mpg mpeg 3gp ts"),
    ("Music", "mp3 wav flac aac ogg m4a opus wma"),
    (
        "Programs",
        "exe msi dmg pkg deb rpm apk appimage msix bat jar",
    ),
    ("Compressed", "zip rar 7z tar gz tgz xz bz2 zst iso img"),
    (
        "Documents",
        "pdf doc docx xls xlsx ppt pptx odt txt rtf epub csv md",
    ),
    ("Images", "jpg jpeg png gif webp svg bmp heic avif"),
];

pub fn default_categories() -> Vec<Category> {
    BUILT_IN
        .iter()
        .map(|(name, exts)| Category {
            name: name.to_string(),
            folder: name.to_string(),
            extensions: exts.split(' ').map(String::from).collect(),
        })
        .collect()
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// Empty means "the system Downloads folder", filled in at startup.
    pub download_dir: PathBuf,
    /// Connections per download.
    pub connections: usize,
    /// Downloads running at the same time; the rest wait in the queue.
    pub max_concurrent: usize,
    /// Global limit across all downloads, KiB/s. 0 = unlimited.
    pub speed_limit_kib: u64,
    /// Save into Downloads\Video, Downloads\Music... by file type.
    pub sort_into_categories: bool,
    /// The categories' folders and extensions, editable in Settings.
    pub categories: Vec<Category>,
    /// Show the Add dialog for downloads caught from the browser.
    pub ask_before_download: bool,
    pub notify_on_complete: bool,
    /// Ask installed browsers to offer the extension (they prompt once).
    pub offer_extension: bool,
    /// The user closed the "connect your browser" card.
    pub onboarding_dismissed: bool,
    /// Open a small progress window for each download as it starts.
    pub show_progress_window: bool,
    /// Closing the main window keeps SwiftDL running in the tray.
    pub close_to_tray: bool,
    /// "system", "light" or "dark".
    pub theme: String,
    /// Interface language: "en" or "zh-CN". Missing legacy values default to English.
    pub language: String,
    /// After a torrent finishes: "stop", a share ratio such as "1" or "2",
    /// or "forever".
    pub seed_until: String,
    /// Once all downloads are done: "nothing", "close", "sleep" or "shutdown".
    /// Used once, then back to "nothing".
    pub when_done: String,
    /// Hold the queue until this time (ms since epoch). 0 = no schedule.
    pub start_at: u64,
    /// Proxy for downloads, e.g. "http://127.0.0.1:8080". Empty follows the
    /// system's. Downloads use a change after SwiftDL restarts.
    pub proxy: String,
    /// Send downloads out from this local address only (a VPN adapter's, say).
    pub bind_address: String,
    /// When switching to SwiftDL, offer to download a link on the clipboard.
    pub watch_clipboard: bool,
    /// Start with the computer, quietly in the tray, so the browser extension
    /// always has an app to hand downloads to.
    pub run_at_startup: bool,
    /// Unpack finished .zip, .tar.gz and .7z files into a folder beside them.
    pub extract_archives: bool,
    /// Interface size in percent (90-150).
    pub ui_scale: u32,
    /// What a video link does: "ask" (the New download window), or start at once
    /// in "high" (best up to 1080p), "best" or "audio" (sound only).
    pub video_default: String,
    /// Subtitle languages to embed in videos, like "en" or "en, hi". Empty = none.
    pub video_subtitles: String,
    /// SponsorBlock for YouTube: "off", "mark" (chapters) or "remove" (cut out).
    pub video_sponsorblock: String,
    /// Embed the thumbnail as cover art, the title, channel and chapters.
    pub video_embed_info: bool,
    /// A local, aria2-compatible API for tools like AriaNg. Needs a restart.
    pub api_enabled: bool,
    pub api_port: u16,
    /// Every API call must carry this secret. The API stays off while it is empty.
    pub api_secret: String,
    /// Also let other devices on the local network reach the API and the web
    /// remote (a phone). Only used with a secret of 12 or more characters.
    pub api_lan: bool,
    /// Which debrid service the token is for: "realdebrid", "alldebrid" or "premiumize".
    pub debrid_provider: String,
    /// The service's API token. Empty = not used.
    pub debrid_token: String,
    /// Check GitHub for a newer release in the background.
    pub auto_check_updates: bool,
    /// Hours between background update checks: 1, 6, 12 or 24.
    pub update_interval_hours: u32,
    /// A version the user chose to skip in the update banner.
    pub skipped_update_version: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: PathBuf::new(),
            connections: 8,
            max_concurrent: 3,
            speed_limit_kib: 0,
            sort_into_categories: true,
            categories: default_categories(),
            ask_before_download: true,
            notify_on_complete: true,
            offer_extension: true,
            onboarding_dismissed: false,
            show_progress_window: true,
            close_to_tray: true,
            theme: "system".into(),
            language: "en".into(),
            seed_until: "stop".into(),
            when_done: "nothing".into(),
            start_at: 0,
            proxy: String::new(),
            bind_address: String::new(),
            watch_clipboard: false,
            run_at_startup: true,
            extract_archives: false,
            ui_scale: 100,
            video_default: "ask".into(),
            video_subtitles: String::new(),
            video_sponsorblock: "off".into(),
            video_embed_info: true,
            api_enabled: false,
            api_port: 6800,
            api_secret: String::new(),
            api_lan: false,
            debrid_provider: "realdebrid".into(),
            debrid_token: String::new(),
            auto_check_updates: true,
            update_interval_hours: 12,
            skipped_update_version: String::new(),
        }
    }
}

/// Only the offered update intervals are valid; anything else falls back to 12 hours.
pub fn normalize_update_interval(hours: u32) -> u32 {
    match hours {
        1 | 6 | 12 | 24 => hours,
        _ => 12,
    }
}

impl Settings {
    /// What to add to finished videos.
    pub fn video_extras(&self) -> crate::media::Extras {
        crate::media::Extras {
            subtitles: self.video_subtitles.clone(),
            sponsorblock: self.video_sponsorblock.clone(),
            embed_info: self.video_embed_info,
        }
    }

    /// Sleep and shutdown are one-shot actions. A restart must not power off
    /// the computer because a previous run left one behind.
    pub fn forget_power_action(&mut self) -> bool {
        if crate::power::Action::from_setting(&self.when_done).is_some() {
            self.when_done = "nothing".into();
            true
        } else {
            false
        }
    }

    /// The category of a file name, by its extension ("Other" if none fits).
    pub fn category_of(&self, filename: &str) -> String {
        let ext = Path::new(filename)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        self.categories
            .iter()
            .find(|c| !ext.is_empty() && c.extensions.iter().any(|e| *e == ext))
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "Other".into())
    }

    /// Where a file of this category goes by default.
    pub fn category_dir(&self, category: &str) -> PathBuf {
        let folder = self
            .categories
            .iter()
            .find(|c| c.name == category)
            .map(|c| c.folder.trim())
            .unwrap_or("");
        if !self.sort_into_categories || folder.is_empty() {
            self.download_dir.clone()
        } else if Path::new(folder).is_absolute() {
            PathBuf::from(folder)
        } else {
            self.download_dir.join(folder)
        }
    }

    /// Cleans up the categories as saved: every built-in one is there once,
    /// in the usual order, extensions are lowercase without dots, and an
    /// extension belongs to one category only (the first that lists it).
    pub fn tidy_categories(&mut self) {
        let mut seen = std::collections::HashSet::new();
        let saved = std::mem::take(&mut self.categories);
        self.categories = default_categories()
            .into_iter()
            .map(|d| {
                let mut c = saved
                    .iter()
                    .find(|c| c.name == d.name)
                    .cloned()
                    .unwrap_or(d);
                let folder = c.folder.trim();
                let trimmed = folder.trim_end_matches(['/', '\\']);
                // `/` and a Windows drive root are locations, not empty
                // folder names. Other trailing separators are cosmetic.
                let windows_drive_root = folder.len() == 3
                    && folder.as_bytes()[1] == b':'
                    && folder.ends_with(['/', '\\']);
                c.folder = if trimmed.is_empty() || windows_drive_root {
                    folder.to_string()
                } else {
                    trimmed.to_string()
                };
                if c.folder.is_empty() && !saved.iter().any(|s| s.name == c.name) {
                    c.folder = c.name.clone();
                }
                c.extensions = c
                    .extensions
                    .iter()
                    .flat_map(|e| e.split([',', ' ', ';']))
                    .map(|e| {
                        e.trim()
                            .trim_start_matches("*.")
                            .trim_start_matches('.')
                            .to_lowercase()
                    })
                    .filter(|e| !e.is_empty() && seen.insert(e.clone()))
                    .collect();
                c
            })
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_defaults_to_english_and_survives_a_round_trip() {
        let settings: Settings = serde_json::from_str("{}").expect("legacy settings still load");
        assert_eq!(settings.language, "en");

        let chinese: Settings =
            serde_json::from_str(r#"{"language":"zh-CN"}"#).expect("Chinese setting loads");
        assert_eq!(chinese.language, "zh-CN");
        let json = serde_json::to_string(&chinese).expect("settings serialize");
        assert!(json.contains(r#""language":"zh-CN""#));
        let restored: Settings = serde_json::from_str(&json).expect("saved language loads");
        assert_eq!(restored.language, "zh-CN");
    }

    fn with(cats: Vec<Category>) -> Settings {
        let mut s = Settings {
            download_dir: PathBuf::from("/home/me/Downloads"),
            categories: cats,
            ..Default::default()
        };
        s.tidy_categories();
        s
    }

    #[test]
    fn sorts_by_the_users_folders_and_extensions() {
        let mut cats = default_categories();
        cats[0].folder = "Videos".into(); // Video
        cats[0].extensions.push(".MKA".into());
        cats[1].folder = "/mnt/music/".into(); // Music
        cats[4].folder = String::new(); // Documents: into the download folder
        let s = with(cats);
        assert_eq!(s.category_of("Film.MKV"), "Video");
        assert_eq!(s.category_of("track.mka"), "Video");
        assert_eq!(s.category_of("noext"), "Other");
        assert_eq!(
            s.category_dir("Video"),
            PathBuf::from("/home/me/Downloads/Videos")
        );
        #[cfg(unix)]
        assert_eq!(s.category_dir("Music"), PathBuf::from("/mnt/music"));
        assert_eq!(
            s.category_dir("Documents"),
            PathBuf::from("/home/me/Downloads")
        );
        assert_eq!(s.category_dir("Other"), PathBuf::from("/home/me/Downloads"));
    }

    #[test]
    fn an_extension_belongs_to_one_category_and_missing_ones_come_back() {
        let mut cats = default_categories();
        cats.retain(|c| c.name != "Images");
        cats[1].extensions.push("mp4".into()); // Music also claims mp4
        let s = with(cats);
        assert_eq!(s.categories.len(), 6);
        assert_eq!(s.category_of("a.mp4"), "Video");
        assert!(!s.categories[1].extensions.contains(&"mp4".to_string()));
        assert_eq!(
            s.category_dir("Images"),
            PathBuf::from("/home/me/Downloads/Images")
        );
    }

    #[test]
    fn category_roots_survive_trimming() {
        let mut cats = default_categories();
        cats[0].folder = "/".into();
        cats[1].folder = r"D:\".into();
        cats[2].folder = "/mnt/video///".into();
        let s = with(cats);
        assert_eq!(s.categories[0].folder, "/");
        assert_eq!(s.categories[1].folder, r"D:\");
        assert_eq!(s.categories[2].folder, "/mnt/video");
        #[cfg(unix)]
        assert_eq!(s.category_dir("Video"), PathBuf::from("/"));
    }

    #[test]
    fn older_settings_get_the_default_categories() {
        let s: Settings = serde_json::from_str(r#"{"sortIntoCategories":true}"#).unwrap();
        assert_eq!(s.categories, default_categories());
    }

    #[test]
    fn a_restart_forgets_sleep_and_shutdown() {
        for value in ["sleep", "shutdown"] {
            let mut s = Settings {
                when_done: value.into(),
                ..Default::default()
            };
            assert!(s.forget_power_action(), "changed {value}");
            assert_eq!(s.when_done, "nothing", "forgot {value}");
        }
        for value in ["close", "nothing"] {
            let mut s = Settings {
                when_done: value.into(),
                ..Default::default()
            };
            assert!(!s.forget_power_action(), "kept {value} as is");
            assert_eq!(s.when_done, value, "kept {value}");
        }
    }

    #[test]
    fn update_settings_default_and_round_trip() {
        let legacy: Settings = serde_json::from_str("{}").expect("legacy settings still load");
        assert!(legacy.auto_check_updates);
        assert_eq!(legacy.update_interval_hours, 12);
        assert_eq!(legacy.skipped_update_version, "");

        let settings = Settings {
            auto_check_updates: false,
            update_interval_hours: 6,
            skipped_update_version: "0.6.9".into(),
            ..Default::default()
        };
        let json = serde_json::to_string(&settings).expect("settings serialize");
        assert!(json.contains(r#""autoCheckUpdates":false"#));
        assert!(json.contains(r#""updateIntervalHours":6"#));
        assert!(json.contains(r#""skippedUpdateVersion":"0.6.9""#));
        let restored: Settings = serde_json::from_str(&json).expect("saved settings load");
        assert!(!restored.auto_check_updates);
        assert_eq!(restored.update_interval_hours, 6);
        assert_eq!(restored.skipped_update_version, "0.6.9");
    }

    #[test]
    fn update_interval_accepts_only_offered_values() {
        for hours in [1, 6, 12, 24] {
            assert_eq!(normalize_update_interval(hours), hours);
        }
        for hours in [0, 2, 5, 7, 13, 23, 48, u32::MAX] {
            assert_eq!(normalize_update_interval(hours), 12, "hours: {hours}");
        }
    }
}
