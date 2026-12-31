# Changelog

All notable changes to SwiftDL are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
uses [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- **Show window** reopens a closed download progress window (or brings an existing one forward) from the inspector footer or right-click menu for unfinished downloads, even when per-download windows are disabled in Settings (#116).

### Fixed
- Un-maximizing the main window after a restart on Windows now returns to the saved normal position instead of the default centered rect, preserves off-screen monitor bounds across background exits, and avoids overwriting normal bounds with maximized coordinates (#108).
- On Windows 11, the main window draws a theme-matched 1px DWM border—faint grey in light mode and matching the dark outer background in dark mode—keeping native rounded corners instead of clipping them with `DWMWA_COLOR_NONE` (#112).
- The close button on download windows turns red on hover like the main window's, queued downloads show Pause instead of an ineffective Resume in the download window, and reopened download windows refresh their taskbar progress and close cleanly if the item is removed while opening (#116).
- Age-restricted, private, and member-only YouTube videos can use the browser's sign-in on machines without Node.js by downloading Deno on demand into the tools folder with cancellation support, safe archive verification, and automatic PATH fallback (#115).

## [0.7.0] - 2026-12-29

### Added
- Finished downloads can be renamed from their right-click menu or with `F2`, updating the file or folder on disk and its category (#100).
- The main window's size, position and maximized state are remembered across restarts in `window.json`, guarded against off-screen monitors and minimum-size violations (#106).
- The tray keeps checking for SwiftDL updates in the background; Settings adds an automatic check toggle and check interval, and switches the update button to install and restart (or get it) when a release is available.
- Plain HTTP downloads, direct media downloads and streams share the same global `SpeedLimiter` token bucket; BitTorrent sessions are limited independently through `librqbit` (minimum 16 KiB/s), and `yt-dlp` processes follow the configured limit independently (a running `yt-dlp` picks up a changed limit on its next start) (#93).
- Video sites other than YouTube download direct video and audio streams with SwiftDL's multi-connection engine; a direct video track uses the format's own `http_chunk_size`, with YouTube falling back to 16 connections and other sites to 8 connections when it is absent, while a separate audio track uses 2 connections (#93).

### Changed
- Download cards keep their top edge fixed and grow or shrink downwards instead of around their middle (#104).
- On Linux, the tray uses the StatusNotifierItem (`linux-ksni`, Tauri 2.13) protocol so left-clicking the tray icon opens the main window and right-clicking shows the menu (#107).
- yt-dlp splits the configured speed limit across concurrent fragments only for the actually selected segmented format (including when reusing a cached YouTube lookup); a plain single-file download (including `https+https` combined protocols) uses the full limit, and when format information is unavailable it falls back to one connection at the full limit (#93).
- The HTTP download engine replaces slow connections, races slow tail segments, backs off on HTTP 429/503 with `Retry-After`, uses fewer connections for small files, reuses probe connections and validates `Content-Range` responses (#91).
- Stream downloads back off on HTTP 429/503 with `Retry-After`, hedge slow pieces with a second request, and draw from the shared speed limiter (#93).

### Fixed
- A download card that changes size while minimized resizes to its current content once the window regains focus (#103).
- A progress window updates its filename and category icon in place when the server reports a name or category change, without rebuilding the card (#104).
- Button focus outlines now appear only after keyboard navigation, not when the app focuses a button on its own (#104).
- Opening the New download dialog no longer reads the clipboard and probes a link automatically (#75).
- Windows downloads mark new `.part` files as sparse and check free disk space before preallocating, avoiding long stalls and double zero-filling; a failed save keeps paused downloads and their original error (#57).
- The HTTP file download engine only sends the original site's `Cookie`, `Authorization`, `Proxy-Authorization` and `Referer` headers to URLs with the same scheme, host and port; third-party mirrors, cross-origin redirects and manually changed cross-origin links receive none (#92A).
- Sleep and shutdown after all downloads finish now wait for a 60-second countdown you can cancel in SwiftDL, with a banner showing the armed action; restarting clears a leftover sleep or shutdown choice (#69).
- The download window is no longer clipped at the bottom when Windows' accessibility "Text size" is above 100% (#95).

## [0.6.8] - 2026-12-27

### Added
- **Select** button: tick several downloads and pause, resume or delete them together.
- Pasting several links, or a `[01-50]` pattern, shows them for review before downloading. FTP and magnet links work here too.
- Close button in Settings.

### Changed
- Drag the video download button out of the way when it covers a site control (#31).
- Update downloads show progress and are checked against the release's SHA-256 digest before the installer runs; a mismatched download is deleted, never started.
- Progress windows no longer pop up for every download when a batch or queue is running.

### Fixed
- Sending a download from the browser extension no longer fails with "Argument list too long" on Linux when the site's cookies are large (e.g. YouTube in Firefox): the extension's message is handed to the app through a file instead of the command line (#42).
- The New download dialog now fits its content and scrolls safely when the available window height is smaller (#45).
- Videos with very long titles keep their file extension, so they no longer download to 100% and then fail to join with "Error opening output files: Invalid argument" (#44).
- The list title no longer slides under the header buttons in smaller windows; header buttons shrink to icons instead.
- Servers that reject the initial Range request are retried with a plain GET, keeping their files downloadable.
- A yt-dlp download that fails with HTTP 403 updates the tool, clears its cache and retries once.

## [0.6.2] - 2026-12-02

### Fixed
- **Chromium takes downloads before its Save As dialog**, instead of showing
  the browser's save box alongside SwiftDL's download.
- **Firefox takes a file when its response arrives**, before its download
  prompt. Its extension now has the `webRequestBlocking` permission needed
  for this response-stage interception.

## [0.6.0] - 2026-12-01

### Added
- **Connect an AI assistant** (Settings → Speed): SwiftDL is an MCP server,
  so Claude and other assistants can add downloads ("download this video as
  audio") and check, pause and resume them. Settings shows the line to paste
  into Claude Code and the config for Claude Desktop. Videos added this way
  start at once at the quality asked for, without a window.
- **Connect your phone** (Settings → Speed): one button turns on the
  connection and shows a QR code. Scan it on the same Wi-Fi and the phone
  opens SwiftDL's remote page already signed in: send links to the PC, and
  follow, pause and resume downloads.
- **Video extras** (Settings → General): subtitles in the languages you list,
  embedded in the video; SponsorBlock, to mark sponsor reads as chapters or
  cut them out; and the title, channel, chapters and thumbnail saved into the
  file (on by default). They're added after the video is downloaded, so a
  problem with one never fails the download.
- **Expired links continue automatically.** When a paused or failed download's
  link has expired, clicking the download on the website again continues it
  from where it stopped, with the new link and the browser's fresh cookies,
  instead of starting a new download. It only does this when the new link is
  the same file: the same resource address apart from its query token, name,
  size and a matching strong ETag. If the server doesn't provide one, the
  refreshed link starts a separate download with its own partial files rather
  than mixing bytes from two versions. A download that fails because its link
  expired now says so, and says what to do.
- **Edit the categories** (#30): Settings → General → Categories sets each
  category's folder (a name inside the download folder, a full path anywhere,
  or empty for the download folder itself) and its file types. Typing a file
  type into one category takes it out of the others.
- **More complete English and Simplified Chinese interface support.** All main
  window areas, download windows and secondary pages follow the saved language.
  The tray menu and system notifications do too. The extension follows the
  browser's language, and the Windows installer offers English and Simplified
  Chinese.

### Fixed
- **Updates now come from the nmapleaf/swiftdl repository.** Only release
  assets belonging to that repository are offered or installed; other sources
  remain refused. Project download links and release tooling use the same
  repository.
- **The update banner's buttons didn't respond when the download list was
  empty** (#20). The empty-list message covered them.
- **Taskbar progress showed only on the main window** (#28). Each download's
  own window now shows that download's progress on its taskbar button too, so
  it's there when the main window is closed to the tray.

## [0.5.2] - 2026-11-29

### Added
- **English and Simplified Chinese interface support.** Choose a language in
  Settings > General > Languages. The preview is immediate; Save keeps it and
  Cancel restores the saved language. The main navigation, download states and
  General settings are translated.

## [0.5.1] - 2026-11-26

### Added
- **Download progress on the taskbar button** (#28): a bar for the running
  downloads, or a pulse while their sizes aren't known yet.

### Fixed
- **Downloads from the browser didn't arrive when SwiftDL ran as
  administrator** (#16). With Remote control on, the browser helper now hands
  downloads over through SwiftDL's port first, and the extension tries a port
  set in its popup before the helper.
- **Interface size above 100% cut off the bottom of the window** when it was
  enlarged or maximized (#29). The whole page is now zoomed by the app.

## [0.5.0] - 2026-11-24

### Added
- **Start with the computer.** SwiftDL opens quietly in the tray at sign-in, so
  the browser extension always has an app to hand downloads to. It is on by
  default; Settings > General > Start with the computer turns it off.
- **The extension can connect through a port.** Where the browser can't use
  SwiftDL's helper (a portable copy, for example), switch on Remote control in
  SwiftDL, then enter its port and secret in the extension's popup (#16).

### Fixed
- **Linux: the save folder was named `Downloads\Video`** (a backslash) when
  sorting by file type (#26).

## [0.4.3] - 2026-11-23

### Added
- **Mirrors field** in the New download window: paste other links to the same
  file and the parts are shared between all of them (#23).

### Fixed
- **The browser's own download box showed next to SwiftDL's window.** The
  extension now drops the browser's download at once; if SwiftDL can't be
  reached, the browser downloads the file itself.
- **"8 connections" while the server let only one through.** Connections are
  counted only while data is arriving, and the New download window says "up
  to 8".
- **Linux: the New download window opened behind other windows** (#24). It now
  stays on top and asks the desktop to point at it.
- **macOS: "Python.framework is damaged"** (#21). yt-dlp now runs from an
  unpacked copy whose quarantine mark is cleared. Untested on a Mac.

## [0.4.2] - 2026-11-18

### Added
- **Select several downloads** (Ctrl/Cmd+click, Shift+click, Ctrl+A) and remove,
  pause or resume them together (#12).
- **Skip the video window.** Settings > General > Video links: start straight
  away at up to 1080p, the best available, or audio only (#17).
- **YouTube playlists.** Paste a playlist link to choose which videos to take,
  as video (up to 1080p or the best available) or as audio only (#17).
  Spotify links say plainly that its music is copy-protected.
- **HDR as its own quality choice** ("2160p HDR" next to "2160p") (#15). A plain
  "2160p" used to pick the HDR stream on videos that have one.

### Fixed
- **In-app update on Windows x64 installed the ARM64 installer**, which Windows
  refuses to run ("This app can't run on your PC"). The updater now picks the
  installer for the PC's own CPU, and the ARM64 installer is named
  `..._arm64_installer.exe` so older versions can't pick it by mistake.
- The New download window was cut off at the bottom since 0.4.0 added the
  SHA-256 row (#14). It starts taller and resizes more reliably.
- Firefox-based browsers (Zen, LibreWolf, Waterfox, Floorp, Mullvad) are
  recognised as Firefox, so SwiftDL shows them as connected (#18).
- macOS: yt-dlp's Python.framework was reported "damaged" on YouTube pages
  (#21). SwiftDL now clears macOS's quarantine mark from its tools folder.
  Not tested on a Mac.
- The extension popup says why it can't reach SwiftDL, for example when only
  the .exe was copied and not installed (#16).

## [0.4.1] - 2026-11-14

### Changed
- The video button on web pages is calmer: a flat button, and after sending it
  says "Sent" with a tick in the button itself instead of opening a box with
  one line of green text. Short messages and problems appear in a note sized
  to its words.

## [0.4.0] - 2026-11-10

### Added
- **More kinds of downloads.** `ftp://` links with resume; Metalink files
  (`.meta4`, `.metalink`) that download one file from several mirrors at once
  (the engine checks each mirror's size and falls over to another if one
  fails); a SHA-256 field that checks the finished file; and unpacking of
  finished `.zip`, `.tar.gz`, `.tar` and `.7z` archives (optional).
- **File-hosting links through a debrid service.** Real-Debrid, AllDebrid or
  Premiumize, with your own API token.
- **Find files on a page.** New download > Find files on a page lists the
  files a page links to, with category filters, and downloads the ones you pick.
- **Paste many links at once**, including patterns like `file[01-50].zip`.
- **Automation.** Quit, sleep or shut down when all downloads finish (once),
  and hold the queue until a chosen time.
- **Queue.** Waiting downloads show their place ("Queued #2"), "Download next"
  moves one to the front, "Clear" removes finished downloads from the list,
  and the tray has "Ignore speed limit".
- **Network.** SOCKS5 proxies, a network address to send downloads out from
  (a dropped VPN stops downloads instead of leaking), and an optional
  clipboard watcher.
- **Local API and web remote** (off by default). An aria2-compatible API for
  tools like AriaNg and scripts, and SwiftDL's own web page to watch and
  control downloads from a browser or phone. Needs a secret on every call, is
  local-only unless you allow your network, and refuses non-local hosts.
- **Interface size** setting (90 to 150%).
- **Replace a dead link.** Right-click a failed or paused download > Replace
  link from clipboard keeps the parts already downloaded.
- **Packaging.** An experimental Windows ARM64 build, and a script that writes
  winget and Homebrew files for a release.

### Changed
- Downloads now follow the system's proxy settings (they had been ignoring
  them).
- The extension asks the site before taking a download over from the browser.
  If the site refuses (403, a sign-in page), the browser keeps the download.
- A failed download has a "Download in browser" button.
- Plainer messages for sign-in-only videos and expired stream links.

### Fixed
- Google Drive share links now download the file instead of a warning page,
  and a link that answers with a web page instead of a file fails clearly.
- A tab left open for hours offered a stale stream; it now offers the newest.
- Possible fix for Bilibili failing with `[Errno 22]` on some Windows PCs
  (yt-dlp's output is read as raw bytes through plain pipes). Not reproduced
  here, so not confirmed.

## [0.3.5] - 2026-11-07

### Fixed
- YouTube downloads for signed-in browsers. The browser's YouTube cookies
  made the quick lookup find no formats, so the download fell back to a slow,
  single-connection yt-dlp run after 10-15 seconds. Quick lookups now go
  without cookies; the lookup with a JavaScript runtime keeps them.
- YouTube is looked up with the JavaScript runtime first, which solves its
  speed checks; without that, its servers send the file at a crawl.

### Changed
- The video quality menu is one short row per quality with its size, and
  fits without a scrollbar.
- On YouTube, the lookup starts once the pointer rests on a video for a
  second (not on every video watched), so the download usually starts the
  moment a quality is picked.

## [0.3.3] - 2026-11-07

### Added
- **Instant quality menu on any site.** The extension reads the qualities of
  the stream the page is already playing (HLS or DASH) and, on YouTube, from
  the player itself, so 1080p, 4K and the rest show at once.
- **SwiftDL downloads streams itself.** HLS and DASH pieces are fetched many
  at a time with the browser's cookies and joined into one MP4, with no wait
  for yt-dlp. Handles AES-128 streams, separate audio, and pause/resume.
- **Faster YouTube.** The video is looked up while you pick a quality, then
  downloaded directly over 16 connections (yt-dlp stays as the fallback).

### Changed
- The new logo everywhere: app, tray, installer, extension.
- A styled Windows installer (sidebar and header art, SwiftDL icons).
- The quality and category menus match the app instead of the system list.
- The app notices the extension within seconds of it being added.
- Tools (ffmpeg, yt-dlp) download over 8 connections; ffmpeg takes about a
  minute instead of up to twenty.
- The New download window says what it is actually waiting for, and gives
  up after 90 seconds instead of spinning forever.

## [0.3.2] - 2026-11-07

### Added
- **HLS and DASH streams** (`.m3u8` and `.mpd`). Videos that stream in
  pieces now download: the extension's video button and popup offer the
  stream, the New download window lists its qualities, and the pieces are
  joined into one MP4. Pasting a stream link into New download works too.
  The page's cookies, referrer and user agent go along, since stream
  servers often check them.
- **Update notifications.** SwiftDL checks GitHub for a new release a few
  seconds after it starts and twice a day. A banner shows the new version
  with "What's new" and an install button: on Windows it downloads the
  installer, closes SwiftDL, updates and reopens it; on macOS it downloads
  the .dmg, and on Linux it opens the release page. A skipped version stays
  quiet until the next one.
- **SwiftDL Integration is on Firefox Add-ons**
  (https://addons.mozilla.org/firefox/addon/swiftdl-integration/). Add to
  Firefox in Settings → Browser now opens the listing instead of the
  temporary-add-on steps.

### Changed
- **The interface is TypeScript.** `app/ui` is built by Vite in strict
  TypeScript, and every call to the backend is checked against the Rust
  types, so a mismatch is a build error. The look is unchanged.

### Added
- **Debug log.** SwiftDL writes what it does and any errors (failed
  downloads, yt-dlp errors, crashes) to `swiftdl.log` in its data folder.
  Settings → About → Open log, to attach to a bug report. (#4)

### Fixed
- **"Couldn't reach SwiftDL" from the video button** when the app was
  closed. The browser starts SwiftDL for each download, and a start that
  failed once is now retried. The message also says what really went wrong:
  after the extension is updated, pages that were already open must be
  reloaded, and the button now says so instead of blaming the app.
- **Pasting a YouTube or magnet link froze the app** on Windows: the New
  download window was created on the main thread, which deadlocks WebView2.
  Windows are now created on their own thread. (#4)
- Double-clicking a running download did nothing: the row's details are
  redrawn every half second, which swallowed the second click.
- The extension guide showed the folder path without its backslashes when
  SwiftDL couldn't look it up.
- Reading a video page gives up after 20 seconds without an answer instead
  of waiting forever.
- **Chromium forks can connect** (Helium, Thorium, ungoogled-chromium, Opera
  and others): on macOS and Linux SwiftDL now registers its native messaging
  host in any Chromium-style profile folder, not only five known browsers. (#2)
- **YouTube on systems without a bundled JavaScript runtime**: yt-dlp is told
  to use Deno, Node, Bun or QuickJS when one is installed, videos that only
  offer separate video and audio streams still download, and a missing
  runtime gets a clear message instead of "Requested format is not
  available". (#3)
- **Add the extension did nothing**: the banner was rebuilt every 15 seconds,
  which could swallow the click. (#1)

### Changed
- **One way to add the extension.** The banner, the empty state, the command
  palette and Settings → Browser all open the same guide. Each installed
  browser has an *Add to …* button that opens that browser's extensions page
  and copies the folder path, and the guide closes by itself as soon as the
  extension connects. (#1)
- Settings → Browser explains how to stop the browser's own Save As prompt
  showing as well as SwiftDL's. (#4)
- Settings → Browser shows the browsers' real logos, with status as text, and
  hides Save and Cancel when there's nothing to save.

## [0.3.1] - 2026-11-04

### Fixed
- **Magnet links and .torrent files did nothing** when you clicked Start
  download or Download later: adding a download only accepted web links, and
  the window didn't show the error. Magnet links and .torrent files on your
  computer are now accepted, pasting a magnet link into New download works,
  and any error adding a download is shown in the window.

### Added
- **Firefox add-on.** The extension now runs in Firefox 140 and later, built
  from the same code with Firefox's manifest and shipped with the app and as
  `swiftdl-firefox.xpi`. SwiftDL registers its native messaging host for
  Firefox, and Settings → Browser lists Firefox.

## [0.3.0] - 2026-11-01

### Added
- **Torrents and magnet links.** SwiftDL downloads torrents with its own
  BitTorrent engine (librqbit): the New download window lists the files to
  pick from, and progress shows peers and seeds.
- **Opens magnet links and .torrent files.** SwiftDL registers as the
  computer's handler for both on Windows, macOS and Linux, and the browser
  extension sends magnet links and .torrent downloads to it.
- **Seeding choice.** Settings → General → After a torrent finishes: stop
  sharing, share until a ratio of 1 or 2, or keep sharing. The download is
  ready either way.

## [0.2.3] - 2026-10-31

### Changed
- The download window's progress bar is a solid, easy-to-read bar instead of a
  thin line, and the status no longer starts with a coloured dot.

## [0.2.2] - 2026-10-31

### Added
- **Theme setting.** Settings → General → Theme: System (follow the computer's
  light or dark mode), Light or Dark. Picking one previews it at once, and open
  download windows follow it.

### Fixed
- The extension's "Download video" button no longer breaks onto two lines on
  large videos.

## [0.2.1] - 2026-10-30

### Added
- **YouTube and other video sites.** The video button, the popup and the New
  download window offer each quality, from 4K down to audio only. These sites
  go through yt-dlp, with ffmpeg joining video and audio; both are fetched on
  first use (ffmpeg comes from the system on macOS and Linux) and yt-dlp is
  checked for updates daily. The download window shows yt-dlp's progress and
  steps such as merging.

### Changed
- **Adding the extension is a guided step.** Until the extension is on the
  Chrome Web Store, *Add the extension* opens a four-step guide that points at
  the copy SwiftDL installs, with a button to open that folder, instead of
  store buttons that led nowhere. The automatic-offer switch is hidden until
  the listing exists.
- **Simpler extension popup.** A compact menu in the app's style: the status
  under the name, single-line settings, and the video list only when the page
  has something to download.
- The New download window comes to the front instead of flashing in the
  taskbar.
- The README now points at the installed extension folder rather than the zip.

### Fixed
- Settings → Browser showed every browser as needing the extension even when
  it was connected. SwiftDL now records which browser the extension talked to
  from, and marks that browser as connected.
- Contacts that didn't come from a browser (such as a test) no longer count
  as the extension being connected.
- The extension popup no longer shows "SwiftDL isn't installed" while it is
  connected.
- The download window's shadow no longer shows as a faint box around it.

## [0.2.0] - 2026-10-30

### Added
- **A window for every download.** A file caught from the browser opens a
  small *New download* window (address, category, save location, size) instead
  of the main window. Starting it turns the same window into live progress, with
  each connection's start position and progress, and then a *Download complete*
  summary with Open and Show in folder.
- **Download video button.** The extension detects video and audio files a page
  loads and shows a button over video players that lists them. The popup lists
  them too, and the toolbar icon shows how many were found.
- **Automatic extension offer.** SwiftDL registers its extension with installed
  Chrome, Edge and Brave, which show a one-time *New extension added* prompt
  (requires the Chrome Web Store listing). A *Connect your browser* bar and a
  Browser settings page show which browsers were found and whether the
  extension has connected.
- **Alt+click bypass**, a per-site switch and a small-file threshold in the
  extension.
- **System tray.** Closing the main window keeps downloads and browser
  integration running; the tray menu opens or quits SwiftDL.
- The engine reports each connection's start, position and end.
- The uninstaller removes SwiftDL's browser registrations.
- Test pages for the extension in `tools/throttle_server.py`.

### Changed
- Calmer visual design: neutral buttons, one system-blue accent for progress
  and focus, no gradients, label/value details instead of boxed stat cards.
- New graphite logo.
- Redesigned extension popup in the app's style.
- Connections are shown as one rounded slot per connection, in both the main
  window and the download window.
- Softer file-type tiles throughout the app.

### Fixed
- Frameless windows no longer show the light Windows 11 border, and download
  windows no longer show white edges around their frame.

## [0.1.0] - 2026-10-30

### Added
- Segmented, resumable download engine: multiple connections per file, dynamic
  segmentation (idle connections take half of the largest remaining part),
  pre-allocated output written in place, resume file saved every second,
  retries with backoff, and a global speed limiter.
- `swiftdl` command-line tool.
- Desktop app (Tauri 2) with a queue, categories, settings, notifications,
  command palette, inspector with speed chart, and light and dark themes.
- Chromium extension (Manifest V3) that hands browser downloads to the app with
  cookies, referrer and user agent, plus a *Download with SwiftDL* context menu.
- The app doubles as the native messaging host and registers itself per user.
- GitHub Actions for CI and tagged releases (Windows, macOS, Linux and the
  extension zip).

[Unreleased]: https://github.com/nmapleaf/swiftdl/compare/v0.6.0...HEAD
[0.6.0]: https://github.com/nmapleaf/swiftdl/compare/v0.5.2...v0.6.0
[0.5.2]: https://github.com/nmapleaf/swiftdl/compare/39ff744799d8aaa9a218595fb256101936c2f1c4...v0.5.2
[0.4.2]: https://github.com/harshsinghsv/swiftdl/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/harshsinghsv/swiftdl/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/harshsinghsv/swiftdl/compare/v0.3.5...v0.4.0
[0.3.5]: https://github.com/harshsinghsv/swiftdl/compare/v0.3.3...v0.3.5
[0.3.3]: https://github.com/harshsinghsv/swiftdl/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/harshsinghsv/swiftdl/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/harshsinghsv/swiftdl/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/harshsinghsv/swiftdl/compare/v0.2.3...v0.3.0
[0.2.3]: https://github.com/harshsinghsv/swiftdl/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/harshsinghsv/swiftdl/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/harshsinghsv/swiftdl/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/harshsinghsv/swiftdl/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/harshsinghsv/swiftdl/releases/tag/v0.1.0
