//! Compression of what peers send each other and of what they preserve.
//!
//! A reader names the codecs it can unpack in every request, and the sender picks one of them or none for each reply.
//! One codec is enough: the levels of zstd span the useful speeds, and they are the sender's own choice.
use crate::files::Hash;
use std::io;
use std::time::Duration;

pub(crate) const NONE: u8 = 0;
pub(crate) const ZSTD: u8 = 1;
/// What this device can unpack. Codec n is bit n − 1.
pub(crate) const ACCEPTED: u8 = 1 << (ZSTD - 1);
/// For copies that are compressed once, kept, and sent as they are.
pub const STORED: i32 = 9;
/// Shorter replies fit into one packet either way.
const LEAST: usize = 1024;

pub(crate) fn accepts(accepted: u8, codec: u8) -> bool {
    codec == NONE || (codec <= 8 && accepted >> (codec - 1) & 1 == 1)
}

pub(crate) fn pack(data: &[u8], level: i32) -> Option<Vec<u8>> {
    zstd::bulk::compress(data, level).ok().filter(|packed| packed.len() < data.len())
}

/// The result cannot exceed `most`, whatever a peer claims. Its contents still have to be verified.
pub(crate) fn unpack(codec: u8, data: Vec<u8>, most: usize) -> io::Result<Vec<u8>> {
    let refused = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
    match codec {
        NONE if data.len() <= most => Ok(data),
        NONE => Err(refused("Oversized payload")),
        ZSTD => {
            // There is room for exactly what the first frame claims, so nothing can follow it.
            let size = zstd::zstd_safe::get_frame_content_size(&data).ok().flatten();
            let size = size.filter(|size| *size <= most as u64).ok_or_else(|| refused("Oversized payload"))?;
            zstd::bulk::decompress(&data, size as usize).map_err(|_| refused("Damaged compressed payload"))
        }
        _ => Err(refused("Unknown codec")),
    }
}

struct Level {
    number: i32,
    /// The time it takes and what it saves, both relative to the first one.
    time: f64,
    saves: f64,
}
/// Higher levels take several times as long and save another percent or two.
const LEVELS: [Level; 2] = [Level { number: 3, time: 1.0, saves: 1.0 }, Level { number: 1, time: 0.65, saves: 0.96 }];
/// Seconds per byte, until the first reply has been measured.
const PACK: f64 = 1. / 120e6;
const UNPACK: f64 = 1. / 500e6;
/// What unknown contents may save.
const HOPE: f64 = 0.5;
/// Look again after this many replies went out as they were.
const RETRY: u32 = 16;
/// Smaller payloads say more about distance than about pace.
const MEASURED: usize = 64 * 1024;

fn learn(known: &mut f64, seen: f64) {
    *known += 0.3 * (seen - *known);
}

/// The reader's side of a connection: how much time a byte less would save it.
pub struct Taker {
    /// Seconds per byte on the wire.
    wire: Option<f64>,
    unpack: f64,
}

impl Default for Taker {
    fn default() -> Self {
        Self { wire: None, unpack: UNPACK }
    }
}

impl Taker {
    pub fn received(&mut self, bytes: usize, took: Duration) {
        if bytes >= MEASURED {
            let seen = took.as_secs_f64() / bytes as f64;
            learn(self.wire.get_or_insert(seen), seen);
        }
    }

    pub fn unpacked(&mut self, len: usize, took: Duration) {
        if len >= MEASURED {
            learn(&mut self.unpack, took.as_secs_f64() / len as f64);
        }
    }

    /// The pace to name in the next request, in eighths of doublings of 1,000 bytes a second. Zero is unknown. Time for
    /// unpacking counts against the line, at contents that shrink to half.
    pub fn pace(&self) -> u8 {
        let Some(wire) = self.wire else { return 0 };
        let worth = (wire - self.unpack / HOPE).max(1e-15);
        (8. * (1e-3 / worth).log2()).round().clamp(1., 255.) as u8
    }
}

/// The sender's side: whether compressing a reply brings it to the reader sooner. It learns how fast this device
/// compresses and how much the file at hand gains.
pub struct Chooser {
    pack: f64,
    saving: f64,
    of: Hash,
    skipped: u32,
}

impl Default for Chooser {
    fn default() -> Self {
        Self { pack: PACK, saving: HOPE, of: [0; 32], skipped: 0 }
    }
}

impl Chooser {
    /// The level to try on a reply with this many bytes of a file, to a reader that named this pace.
    pub fn choose(&mut self, of: &Hash, len: usize, pace: u8) -> Option<i32> {
        if len < LEAST {
            return None;
        }
        if *of != self.of {
            self.of = *of;
            self.saving = self.saving.max(HOPE);
        }
        // Lines are slow until known.
        let wire = if pace == 0 { 1e-6 } else { 1e-3 / (f64::from(pace) / 8.).exp2() };
        let best = |saving: f64| {
            let gains = LEVELS.iter().map(|l| (saving * l.saves * wire - self.pack * l.time, l.number));
            gains.max_by(|a, b| a.0.total_cmp(&b.0)).filter(|(gain, _)| *gain > 0.).map(|(_, number)| number)
        };
        let level = best(self.saving).or_else(|| best(HOPE).filter(|_| self.skipped >= RETRY));
        self.skipped = if level.is_some() { 0 } else { self.skipped + 1 };
        level
    }

    /// Learn from a reply that this level packed. True if it is worth unpacking.
    pub fn packed(&mut self, level: i32, len: usize, packed: usize, took: Duration) -> bool {
        let saving = 1. - packed as f64 / len as f64;
        if let Some(level) = LEVELS.iter().find(|l| l.number == level) {
            if len >= MEASURED {
                learn(&mut self.pack, took.as_secs_f64() / len as f64 / level.time);
            }
            self.saving = (self.saving + saving / level.saves) / 2.;
        }
        saving > 1. / 64.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const MIB: usize = 1 << 20;
    const FILE: Hash = [1; 32];

    #[test]
    fn a_pace_survives_its_byte() {
        for wire in [1e-4, 1e-6, 2e-8, 3e-10] {
            let mut taker = Taker { wire: None, unpack: 0. };
            assert_eq!(taker.pace(), 0);
            taker.received(1000, Duration::from_secs(9));
            assert_eq!(taker.pace(), 0, "too small to tell");
            taker.received(MIB, Duration::from_secs_f64(wire * MIB as f64));
            let named = 1e-3 / (f64::from(taker.pace()) / 8.).exp2();
            assert!((named / wire - 1.).abs() < 0.05 || wire < 1e-9, "{named} for {wire}");
        }
        // Unpacking takes longer than the line does.
        let mut slow = Taker::default();
        slow.received(MIB, Duration::from_millis(9));
        slow.unpacked(MIB, Duration::from_millis(60));
        assert!(slow.pace() > 200);
    }

    #[test]
    fn slow_lines_get_compressed_replies_and_fast_ones_do_not() {
        let mut chooser = Chooser::default();
        assert_eq!(chooser.choose(&FILE, 500, 0), None, "one packet either way");
        assert_eq!(chooser.choose(&FILE, MIB, 0), Some(3));
        let pace = |mb: f64| ((mb * 1000.).log2() * 8.) as u8;
        for (mb, level) in [(0.1, Some(3)), (5., Some(3)), (40., Some(1)), (1000., None)] {
            chooser.packed(3, MIB, MIB / 2, Duration::from_millis(8));
            assert_eq!(chooser.choose(&FILE, MIB, pace(mb)), level, "{mb} MB/s");
        }
    }

    #[test]
    fn files_that_do_not_shrink_are_left_alone_and_looked_at_again() {
        let mut chooser = Chooser::default();
        let mut tried = 0;
        for _ in 0..170 {
            if let Some(level) = chooser.choose(&FILE, MIB, 80) {
                tried += 1;
                assert!(!chooser.packed(level, MIB, MIB - 100, Duration::from_millis(3)));
            }
        }
        assert!((10..25).contains(&tried), "{tried}");
        assert_eq!(chooser.choose(&[2; 32], MIB, 80), Some(3), "another file may be different");
    }
}
