//! Bandwidth limits shared by every transfer of a profile.
use crate::{extensions, Nova};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Slower limits would run into the time peers allow for one range.
pub const MIN_BANDWIDTH: u64 = 64_000;
const PER_RANGE: u64 = 64 * 1024;
const REFRESH: Duration = Duration::from_secs(1);

/// Bytes per second. None is unlimited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bandwidth {
    #[serde(default)]
    pub download: Option<u64>,
    #[serde(default)]
    pub upload: Option<u64>,
}

#[derive(Default)]
struct Lane {
    ready: Option<Instant>,
    wanted: Option<Instant>,
    ranges: u64,
}

/// One direction. Each transfer queues behind the bytes already spent.
#[derive(Default)]
pub(crate) struct Throttle {
    rate: AtomicU64,
    lane: Mutex<Lane>,
}

pub(crate) struct Turn<'a>(Option<&'a Throttle>);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Some(t) = self.0 {
            t.lane.lock().unwrap().ranges -= 1;
        }
    }
}

impl Throttle {
    pub fn rate(&self) -> Option<u64> {
        Some(self.rate.load(Relaxed)).filter(|n| *n > 0)
    }

    /// Bytes to move at once, small enough to share the limit evenly.
    pub fn step(&self) -> usize {
        self.rate().map_or(64 * 1024, |n| (n / 16).clamp(4096, 64 * 1024)) as usize
    }

    fn charge(&self, bytes: usize, wanted: bool) -> Duration {
        let Some(rate) = self.rate() else { return Duration::ZERO };
        let now = Instant::now();
        let mut lane = self.lane.lock().unwrap();
        let ready = lane.ready.map_or(now, |t| t.max(now)) + Duration::from_secs_f64(bytes as f64 / rate as f64);
        lane.ready = Some(ready);
        if wanted {
            lane.wanted = Some(now);
        }
        ready - now
    }

    /// Account for bytes that moved. The caller waits for the returned time.
    pub fn spend(&self, bytes: usize) -> Duration {
        self.charge(bytes, true)
    }

    /// The same, and wait. Without a limit this does not take the millisecond that an empty sleep does.
    pub async fn pay(&self, bytes: usize) {
        let wait = self.spend(bytes);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    /// Account for bytes that must not wait.
    pub fn note(&self, bytes: usize) {
        self.charge(bytes, false);
    }

    /// Request only as many ranges at once as the limit can carry before the sender gives up.
    pub fn turn(&self, cancel: impl Fn() -> bool) -> Turn<'_> {
        while let Some(rate) = self.rate() {
            let mut lane = self.lane.lock().unwrap();
            if lane.ranges < (rate / PER_RANGE).max(1) {
                lane.ranges += 1;
                return Turn(Some(self));
            }
            drop(lane);
            if cancel() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Turn(None)
    }

    /// The BitTorrent session has a limiter of its own. It leaves half to Nova peers while they need it.
    pub fn outside(&self) -> Option<std::num::NonZeroU32> {
        let rate = self.rate()?;
        let busy = self.lane.lock().unwrap().wanted.is_some_and(|t| t.elapsed() < 2 * REFRESH);
        std::num::NonZeroU32::new(u32::try_from(if busy { rate / 2 } else { rate }).unwrap_or(u32::MAX))
    }

    fn set(&self, limit: Option<u64>) {
        let limit = limit.map_or(0, |n| n.max(MIN_BANDWIDTH));
        if self.rate.swap(limit, Relaxed) != limit {
            self.lane.lock().unwrap().ready = None;
        }
    }
}

pub(crate) struct Limits {
    profile: PathBuf,
    checked: Mutex<Option<Instant>>,
    down: Throttle,
    up: Throttle,
    compress: AtomicBool,
    pub traffic: crate::traffic::Traffic,
}

impl Limits {
    /// The limits of the profile that holds this store.
    pub fn of(base: &Path) -> Arc<Self> {
        static ALL: OnceLock<Mutex<HashMap<PathBuf, Arc<Limits>>>> = OnceLock::new();
        let profile = crate::access::profile(base);
        let mut all = ALL.get_or_init(Default::default).lock().unwrap();
        if let Some(found) = all.get(profile) {
            return found.clone();
        }
        let limits = Arc::new(Self {
            profile: profile.to_owned(),
            checked: Default::default(),
            down: Default::default(),
            up: Default::default(),
            compress: true.into(),
            traffic: Default::default(),
        });
        all.insert(profile.to_owned(), limits.clone());
        limits
    }

    // Another process may change the settings during a transfer.
    fn refresh(&self) {
        let mut checked = self.checked.lock().unwrap();
        if checked.is_none_or(|t| t.elapsed() >= REFRESH) {
            *checked = Some(Instant::now());
            if let Ok(settings) = extensions::load(&self.profile) {
                self.apply(settings.bandwidth);
                self.compress.store(settings.compression, Relaxed);
            }
        }
    }

    fn apply(&self, limits: Bandwidth) {
        self.down.set(limits.download);
        self.up.set(limits.upload);
    }

    pub fn down(&self) -> &Throttle {
        self.refresh();
        &self.down
    }

    pub fn up(&self) -> &Throttle {
        self.refresh();
        &self.up
    }

    pub fn compress(&self) -> bool {
        self.refresh();
        self.compress.load(Relaxed)
    }
}

impl Nova {
    pub fn bandwidth(&self) -> Result<Bandwidth, String> {
        Ok(extensions::load(&self.profile)?.bandwidth)
    }

    /// Limit all transfers together. Running transfers follow at once.
    pub fn set_bandwidth(&self, limits: Bandwidth) -> Result<(), String> {
        if [limits.download, limits.upload].into_iter().flatten().any(|n| n < MIN_BANDWIDTH) {
            return Err(format!("Use at least {} KB per second, or no limit.", MIN_BANDWIDTH / 1000));
        }
        let _lock = crate::write_lock(&self.profile)?;
        let mut settings = extensions::load(&self.profile)?;
        settings.bandwidth = limits;
        extensions::save(&self.profile, &settings)?;
        Limits::of(&self.profile).apply(limits);
        Ok(())
    }

    pub fn compression(&self) -> Result<bool, String> {
        Ok(extensions::load(&self.profile)?.compression)
    }

    /// Whether to exchange data compressed where that is faster, and to preserve new copies compressed.
    pub fn set_compression(&self, on: bool) -> Result<(), String> {
        let _lock = crate::write_lock(&self.profile)?;
        let mut settings = extensions::load(&self.profile)?;
        settings.compression = on;
        extensions::save(&self.profile, &settings)?;
        Limits::of(&self.profile).compress.store(on, Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfers_share_one_limit_and_changes_apply_at_once() {
        let t = Throttle::default();
        assert_eq!(t.spend(1 << 30), Duration::ZERO);
        t.set(Some(1_000_000));
        let first = t.spend(100_000).as_millis();
        let second = t.spend(100_000).as_millis();
        assert!((90..=100).contains(&first) && (180..=200).contains(&second), "{first} {second}");
        t.set(Some(2_000_000));
        assert!(t.spend(100_000).as_millis() <= 50, "a new limit drops the old queue");
        assert_eq!(t.outside().unwrap().get(), 1_000_000);
        t.set(None);
        assert_eq!((t.spend(1 << 30), t.outside()), (Duration::ZERO, None));

        t.set(Some(MIN_BANDWIDTH));
        let turn = t.turn(|| false);
        assert!(turn.0.is_some() && t.turn(|| true).0.is_none());
        drop(turn);
        assert!(t.turn(|| true).0.is_some());
    }

    #[test]
    fn limits_are_checked_saved_and_read_from_other_processes() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path()).unwrap();
        assert_eq!(node.bandwidth().unwrap(), Bandwidth::default());
        assert!(node.set_bandwidth(Bandwidth { download: Some(10), upload: None }).is_err());
        let limits = Bandwidth { download: Some(5_000_000), upload: Some(MIN_BANDWIDTH) };
        node.set_bandwidth(limits).unwrap();
        assert_eq!(node.bandwidth().unwrap(), limits);
        let shared = Limits::of(dir.path());
        assert_eq!((shared.down().rate(), shared.up().rate()), (limits.download, limits.upload));
        let mut settings = extensions::load(dir.path()).unwrap();
        settings.bandwidth = Bandwidth::default();
        extensions::save(dir.path(), &settings).unwrap();
        std::thread::sleep(REFRESH);
        assert_eq!(shared.up().rate(), None);
    }
}
