//! swiftdl-engine: segmented, resumable, multi-connection HTTP downloads.
//!
//! Front ends (the CLI and the desktop app) build a [`Request`], hand it to
//! [`run`] together with a [`Progress`] they can poll, a cancellation token
//! (pause), and a shared [`SpeedLimiter`].

mod download;
mod limiter;
mod pace;
pub mod probe;
mod segment;
mod state;

pub use download::{
    Client, Outcome, Progress, Request, ScopedCookie, build_client, build_client_opts,
    build_client_with, part_path, rebase_saved, resolve_dest, run, run_with_remote,
    run_with_remote_check, saved_match_for_url, saved_remaining,
};
pub use limiter::SpeedLimiter;
pub use probe::{RemoteFile, probe, probe_with_cookies};
pub use reqwest::header;
pub use reqwest::Response;
pub use tokio_util::sync::CancellationToken;
