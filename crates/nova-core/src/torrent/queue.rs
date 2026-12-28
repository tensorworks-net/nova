//! Charge one download slot per swarm, including the piece client. Multiple
//! files of the same torrent share a slot, and cancellation releases it on drop.
use super::options::cap;
use crate::{DownloadCancel, TorrentSettings};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(super) struct Rate {
    start: Instant,
    baseline: u64,
    slow: bool,
}
impl Default for Rate {
    fn default() -> Self {
        Self { start: Instant::now(), baseline: 0, slow: false }
    }
}
impl Rate {
    pub(super) fn counts(&mut self, total: u64, kib: u32, policy: &TorrentSettings) -> bool {
        if !policy.ignore_slow || kib == 0 {
            return true;
        }
        let elapsed = self.start.elapsed();
        if elapsed.as_secs() >= policy.slow_seconds.into() {
            self.slow = (total.saturating_sub(self.baseline) as f64) < f64::from(kib) * 1024. * elapsed.as_secs_f64();
            self.start = Instant::now();
            self.baseline = total;
        }
        !self.slow
    }
}
#[derive(Default)]
struct Active {
    users: usize,
    bytes: u64,
    rate: Rate,
}
impl Active {
    fn counts(&mut self, p: &TorrentSettings) -> bool {
        self.rate.counts(self.bytes, p.slow_download_kib, p)
    }
}
#[derive(Default, Clone)]
pub(super) struct Queue(Arc<Mutex<BTreeMap<Vec<u8>, Active>>>);
pub(crate) struct Permit {
    queue: Queue,
    hash: Vec<u8>,
}
impl Permit {
    pub(crate) fn received(&self, n: u64) {
        let mut jobs = self.queue.0.lock().unwrap();
        if let Some(active) = jobs.get_mut(&self.hash) {
            active.bytes = active.bytes.saturating_add(n)
        }
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        let mut jobs = self.queue.0.lock().unwrap();
        if let Some(active) = jobs.get_mut(&self.hash) {
            active.users -= 1;
            if active.users == 0 {
                jobs.remove(&self.hash);
            }
        }
    }
}
impl Queue {
    fn take(&self, hash: &[u8], p: &TorrentSettings) -> Option<Permit> {
        let mut jobs = self.0.lock().unwrap();
        if p.queueing && !jobs.contains_key(hash) {
            let limit = cap(p.max_downloads).min(cap(p.max_active));
            if jobs.values_mut().map(|a| usize::from(a.counts(p))).sum::<usize>() >= limit {
                return None;
            }
        }
        jobs.entry(hash.to_vec()).or_default().users += 1;
        Some(Permit { queue: self.clone(), hash: hash.into() })
    }
    pub(super) fn enter(
        &self,
        hash: &[u8],
        p: &TorrentSettings,
        cancel: &DownloadCancel,
        mut waiting: impl FnMut(),
    ) -> Result<Permit, String> {
        if let Some(slot) = self.take(hash, p) {
            return Ok(slot);
        }
        waiting();
        loop {
            crate::transfers::check_cancel(cancel)?;
            std::thread::sleep(Duration::from_millis(100));
            if let Some(slot) = self.take(hash, p) {
                return Ok(slot);
            }
        }
    }
    pub(super) fn count(&self, p: &TorrentSettings, busy: &mut Vec<Vec<u8>>) -> usize {
        let mut jobs = self.0.lock().unwrap();
        let mut slow = 0;
        for (hash, job) in jobs.iter_mut() {
            if !busy.contains(hash) {
                busy.push(hash.clone())
            }
            if !job.counts(p) {
                slow += 1;
            }
        }
        busy.sort();
        busy.len() - slow
    }
}

#[test]
fn slots_are_shared_cancellable_and_skip_slow_torrents() {
    let queue = Queue::default();
    let mut p = TorrentSettings { queueing: true, max_downloads: 1, ..Default::default() };
    let first = queue.take(b"a", &p).unwrap();
    let same = queue.take(b"a", &p).unwrap();
    drop(first);
    assert!(queue.take(b"b", &p).is_none());
    let cancel = DownloadCancel::new();
    assert!(queue.enter(b"b", &p, &cancel, || cancel.cancel()).is_err());
    queue.0.lock().unwrap().get_mut(b"a".as_slice()).unwrap().rate.start -= Duration::from_secs(61);
    p.ignore_slow = true;
    let second = queue.take(b"b", &p).unwrap();
    assert_eq!(queue.count(&p, &mut vec![b"a".to_vec()]), 1);
    drop((same, second));
    assert_eq!(queue.count(&p, &mut vec![]), 0);
}
