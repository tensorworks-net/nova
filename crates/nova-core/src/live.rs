//! Read-only progress for a separate CLI sharing the desktop profile.
//! A process lock distinguishes a slow transfer from a crashed writer.
use crate::{Hit, Progress};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub via: String,
    pub done: u64,
    pub total: u64,
    pub folder: Option<crate::FolderProgress>,
}

pub struct Reporter {
    _lock: fs::File,
    dir: tempfile::TempDir,
    last: Option<Instant>,
}

impl Reporter {
    pub fn start(profile: &Path, hit: &Hit) -> Option<Self> {
        let base = profile.join("live");
        fs::create_dir_all(&base).ok()?;
        let dir = tempfile::Builder::new().prefix("cli-").tempdir_in(base).ok()?;
        let lock = fs::File::create_new(dir.path().join("lock")).ok()?;
        lock.try_lock().ok()?;
        crate::keystore::replace(&dir.path().join("entry"), &serde_json::to_vec(hit).ok()?, false).ok()?;
        Some(Self { _lock: lock, dir, last: None })
    }

    pub fn report(&mut self, p: &Progress) {
        if p.done != p.total && self.last.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
            return;
        }
        self.last = Some(Instant::now());
        let state = Snapshot { via: p.via.into(), done: p.done, total: p.total, folder: p.folder.clone() };
        // Transient data needs atomic replacement, but no disk flush.
        if let Ok(mut out) = tempfile::NamedTempFile::new_in(self.dir.path()) {
            if serde_json::to_writer(&mut out, &state).is_ok() && out.flush().is_ok() {
                let _ = out.persist(self.dir.path().join("progress"));
            }
        }
    }
}

pub fn downloads(profile: &Path) -> Vec<(Hit, Snapshot)> {
    let mut entries = Vec::new();
    for item in fs::read_dir(profile.join("live")).into_iter().flatten().flatten() {
        if !item.file_name().to_string_lossy().starts_with("cli-") || !item.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let dir = item.path();
        let Ok(lock) = fs::File::open(dir.join("lock")) else { continue };
        if !matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)) {
            continue;
        }
        let read = || {
            Some((
                serde_json::from_slice(&fs::read(dir.join("entry")).ok()?).ok()?,
                serde_json::from_slice(&fs::read(dir.join("progress")).ok()?).ok()?,
            ))
        };
        if let Some(pair) = read() {
            entries.push(pair);
        }
    }
    entries
}
