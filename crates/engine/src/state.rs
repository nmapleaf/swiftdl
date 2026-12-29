//! The resume file (`<name>.swiftdl`) that sits next to the `.part` file.
//! It records which byte ranges are still missing, so a crash, Ctrl+C or
//! dropped network never costs more than the last second of progress.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

pub(crate) fn reject_symlink(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to follow symbolic link {}", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
fn nofollow_flag() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k"
        )
    ))]
    {
        0o100000
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv32",
            target_arch = "riscv64",
            target_arch = "s390x",
            target_arch = "mips",
            target_arch = "mips64"
        )
    ))]
    {
        0o400000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        all(
            target_os = "linux",
            any(
                target_arch = "arm",
                target_arch = "aarch64",
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "m68k",
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv32",
                target_arch = "riscv64",
                target_arch = "s390x",
                target_arch = "mips",
                target_arch = "mips64"
            )
        )
    )))]
    {
        0
    }
}

pub(crate) fn open_nofollow(
    path: &Path,
    options: &mut OpenOptions,
) -> std::io::Result<File> {
    reject_symlink(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nofollow_flag());
    }
    options.open(path)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedState {
    pub url: String,
    pub size: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// The resource URL after redirects. Older records have no proof of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_url: Option<String>,
    /// Remaining `[pos, end)` ranges. Everything outside them is on disk.
    pub segments: Vec<(u64, u64)>,
}

impl SavedState {
    pub fn load(path: &Path) -> Option<Self> {
        reject_symlink(path).ok()?;
        let mut options = OpenOptions::new();
        options.read(true);
        let mut file = open_nofollow(path, &mut options).ok()?;
        let mut text = String::new();
        file.read_to_string(&mut text).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Writes to a temp file first, then renames, so the state file is never
    /// left half-written.
    pub fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("swiftdl.tmp");
        reject_symlink(path)?;
        reject_symlink(&tmp)?;
        let mut options = OpenOptions::new();
        options.create(true).write(true).truncate(true);
        {
            let mut file = open_nofollow(&tmp, &mut options)?;
            file.write_all(&serde_json::to_vec(self)?)?;
        }
        reject_symlink(&tmp)?;
        reject_symlink(path)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// True when this state describes the same remote file version.
    pub fn matches(&self, url: &str, size: u64, etag: &Option<String>, last_modified: &Option<String>) -> bool {
        self.url == url
            && self.size == size
            && (self.etag.is_none() || etag.is_none() || &self.etag == etag)
            && (self.last_modified.is_none() || last_modified.is_none() || &self.last_modified == last_modified)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn state_load_and_save_refuse_symlinks() {
        let dir =
            std::env::temp_dir().join(format!("swiftdl-state-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("protected.txt");
        std::fs::write(&target, b"protected").unwrap();

        let path = dir.join("file.swiftdl");
        symlink(&target, &path).unwrap();
        assert!(SavedState::load(&path).is_none());
        let state = SavedState {
            url: "https://example.test/file".into(),
            size: 10,
            etag: None,
            last_modified: None,
            final_url: None,
            segments: vec![(0, 10)],
        };
        assert!(state.save(&path).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"protected");

        let path2 = dir.join("other.swiftdl");
        let tmp = path2.with_extension("swiftdl.tmp");
        symlink(&target, &tmp).unwrap();
        assert!(state.save(&path2).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"protected");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
