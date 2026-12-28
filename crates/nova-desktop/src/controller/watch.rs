//! Detect changes made by another client without doing profile I/O on the UI thread.
use super::{Bus, Event};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    time::SystemTime,
};

type Stamps = BTreeMap<PathBuf, (SystemTime, u64)>;
fn stamp(files: &mut Stamps, path: PathBuf) {
    if let Ok(m) = fs::metadata(&path) {
        if let Ok(time) = m.modified() {
            files.insert(path, (time, m.len()));
        }
    }
}
fn stamps(profile: &Path) -> (Stamps, Stamps, Stamps) {
    let (mut catalog, mut history, mut live) = (Stamps::new(), Stamps::new(), Stamps::new());
    for name in ["known_indexes.json", "settings.json", "system.json", "keys", "index-keys", "private", "fetched"] {
        stamp(&mut catalog, profile.join(name));
    }
    for index in fs::read_dir(profile.join("indexes")).into_iter().flatten().flatten() {
        if !index.file_name().to_string_lossy().ends_with("-shm") {
            stamp(&mut catalog, index.path());
        }
    }
    for name in ["transfers.sqlite", "transfers.sqlite-wal", "torrents.sqlite", "torrents.sqlite-wal"] {
        stamp(&mut history, profile.join(name));
    }
    for client in fs::read_dir(profile.join("live")).into_iter().flatten().flatten() {
        stamp(&mut live, client.path().join("progress"));
    }
    (catalog, history, live)
}

pub(super) fn start(profile: PathBuf, bus: Bus) -> mpsc::SyncSender<()> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut last = stamps(&profile);
        let mut active = super::external_rows(&profile).len();
        while rx.recv().is_ok() {
            let now = stamps(&profile);
            // Check the process lease even if a writer disappeared without cleaning up.
            let rows = if now.2.is_empty() { vec![] } else { super::external_rows(&profile) };
            let membership_changed = active != rows.len() || !now.2.keys().eq(last.2.keys());
            active = rows.len();
            // SQLite can checkpoint history at the same time. Deliver new byte
            // counts immediately even if a catalog read is pending.
            if !membership_changed && now.2 != last.2 {
                bus.send(Event::External(rows));
            }
            if membership_changed || now.0 != last.0 || now.1 != last.1 {
                bus.send(Event::ProfileChanged { catalog: now.0 != last.0, history: now.1 != last.1 });
            }
            last = now;
        }
    });
    tx
}
