//! What compression does to a download: lanes that share a line and the processors at both ends of it. Sizes and
//! speeds of the codec are measured ones, and each connection decides with the code that Nova ships.
use crate::{rng::Rng, suites::records, RANGE};
use nova_core::model::{Chooser, Taker, STORED};
use serde::Serialize;
use std::{collections::BTreeMap, sync::OnceLock, time::Duration};

const MIB: f64 = RANGE as f64;
/// Seconds of a 1 MiB range on the measured machine: reading or saving it with its proof, and passing its bytes
/// through the encrypted channel. Loopback downloads of real nodes give the sum.
const DISK: f64 = 0.0015;
const CHANNEL: f64 = 0.0020;

#[derive(Clone, Copy, Debug)]
pub struct Pack {
    /// Compressed size, relative to the range with its proof.
    pub ratio: f64,
    pub pack: f64,
    pub unpack: f64,
}
/// By level, for one kind of file. Speeds are in seconds per MiB.
pub type Kind = BTreeMap<i32, Pack>;

/// The measured kinds of files, by name.
pub fn kinds() -> &'static BTreeMap<String, Kind> {
    static KINDS: OnceLock<BTreeMap<String, Kind>> = OnceLock::new();
    KINDS.get_or_init(|| {
        let mut kinds = BTreeMap::<String, Kind>::new();
        for row in records::<serde_json::Value>("compression/ranges.jsonl") {
            let level = row["codec"].as_str().and_then(|c| c.strip_prefix("zstd")).and_then(|l| l.parse().ok());
            let (Some(level), Some("1 MiB with proofs")) = (level, row["note"].as_str()) else { continue };
            let per_mib = |field: &str| MIB / 1e6 / row[field].as_f64().unwrap();
            let pack = Pack {
                ratio: row["ratio"].as_f64().unwrap(),
                pack: per_mib("pack_mbs"),
                unpack: per_mib("unpack_mbs"),
            };
            kinds.entry(row["case"].as_str().unwrap().into()).or_default().insert(level, pack);
        }
        kinds
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Policy {
    Never,
    Always(i32),
    /// The shipped rule.
    Auto,
    /// The sender preserves the range and has it compressed already.
    Kept,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Link {
    pub mbit: f64,
    pub rtt_ms: f64,
    pub lanes: usize,
    /// How fast a core is at each end, relative to the measured one.
    pub sender: f64,
    pub reader: f64,
    pub cores: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Outcome {
    pub seconds: f64,
    pub bytes: f64,
    pub sender_cpu: f64,
    pub reader_cpu: f64,
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    /// On the way, for so many seconds, and what follows.
    Asking(f64),
    Serving(f64),
    Moving(f64),
    Arriving(f64),
    Reading(f64),
    Done,
}

struct Lane<'a> {
    stage: Stage,
    range: Option<(usize, &'a Kind)>,
    level: Option<i32>,
    since: f64,
    chooser: Chooser,
    taker: Taker,
}

/// Download ranges of these files, which are kinds of data with a number of ranges each.
pub fn download(files: &[(&Kind, usize)], link: Link, policy: Policy) -> Outcome {
    let mut queue = files.iter().enumerate().flat_map(|(i, (kind, n))| std::iter::repeat_n((i, *kind), *n));
    let mut lanes: Vec<_> = (0..link.lanes)
        .map(|_| Lane {
            stage: Stage::Done,
            range: None,
            level: None,
            since: 0.,
            chooser: Chooser::default(),
            taker: Taker::default(),
        })
        .collect();
    let line = link.mbit * 1e6 / 8. / MIB;
    let delay = link.rtt_ms / 2000.;
    let (mut now, mut out) = (0., Outcome::default());
    for lane in &mut lanes {
        lane.range = queue.next();
        lane.stage = if lane.range.is_some() { Stage::Asking(delay) } else { Stage::Done };
    }
    loop {
        let count = |f: fn(&Stage) -> bool| lanes.iter().filter(|l| f(&l.stage)).count().max(1) as f64;
        let share = |busy: f64, speed: f64| speed * (link.cores as f64 / busy).min(1.);
        let serving = share(count(|s| matches!(s, Stage::Serving(_))), link.sender);
        let reading = share(count(|s| matches!(s, Stage::Reading(_))), link.reader);
        let moving = line / count(|s| matches!(s, Stage::Moving(_)));
        let pace = |stage: &Stage| match *stage {
            Stage::Asking(left) | Stage::Arriving(left) => Some((left, 1.)),
            Stage::Serving(left) => Some((left, serving)),
            Stage::Reading(left) => Some((left, reading)),
            Stage::Moving(left) => Some((left, moving)),
            Stage::Done => None,
        };
        let Some(step) = lanes.iter().filter_map(|l| pace(&l.stage)).map(|(n, v)| n / v).min_by(f64::total_cmp) else {
            break;
        };
        now += step;
        for lane in &mut lanes {
            let Some((left, speed)) = pace(&lane.stage) else { continue };
            let left = left - step * speed;
            let ended = left <= 1e-12;
            lane.stage = match lane.stage {
                Stage::Asking(_) if !ended => Stage::Asking(left),
                Stage::Serving(_) if !ended => Stage::Serving(left),
                Stage::Moving(_) if !ended => Stage::Moving(left),
                Stage::Arriving(_) if !ended => Stage::Arriving(left),
                Stage::Reading(_) if !ended => Stage::Reading(left),
                stage => lane.advance(stage, now, delay, policy, &mut out),
            };
            if lane.stage == Stage::Done && lane.range.take().is_some() {
                lane.range = queue.next();
                if lane.range.is_some() {
                    lane.stage = Stage::Asking(delay);
                }
            }
        }
    }
    out.seconds = now;
    out
}

impl Lane<'_> {
    fn sent(&self) -> f64 {
        self.level.map_or(1., |level| self.range.unwrap().1[&level].ratio)
    }

    fn advance(&mut self, ended: Stage, now: f64, delay: f64, policy: Policy, out: &mut Outcome) -> Stage {
        let (file, kind) = self.range.unwrap();
        let took = Duration::from_secs_f64(now - self.since);
        match ended {
            Stage::Asking(_) => {
                self.level = match policy {
                    Policy::Never => None,
                    Policy::Always(level) => Some(level),
                    Policy::Auto => self.chooser.choose(&[file as u8 + 1; 32], RANGE as usize, self.taker.pace()),
                    Policy::Kept => Some(STORED).filter(|level| kind[level].ratio < 0.99),
                };
                let pack = self.level.filter(|_| policy != Policy::Kept).map_or(0., |level| kind[&level].pack);
                self.since = now;
                let work = DISK + pack + CHANNEL * self.sent();
                out.sender_cpu += work;
                Stage::Serving(work)
            }
            Stage::Serving(_) => {
                if let (Policy::Auto, Some(level)) = (policy, self.level) {
                    // The part of the time that went into packing
                    let pack = kind[&level].pack;
                    let part = took.mul_f64(pack / (DISK + pack + CHANNEL * self.sent()));
                    if !self.chooser.packed(level, RANGE as usize, (self.sent() * MIB) as usize, part) {
                        self.level = None;
                    }
                }
                self.since = now;
                out.bytes += self.sent() * MIB;
                Stage::Moving(self.sent())
            }
            Stage::Moving(_) => {
                self.taker.received((self.sent() * MIB) as usize, took);
                Stage::Arriving(delay)
            }
            Stage::Arriving(_) => {
                self.since = now;
                let work = DISK + CHANNEL * self.sent() + self.level.map_or(0., |level| kind[&level].unpack);
                out.reader_cpu += work;
                Stage::Reading(work)
            }
            _ => {
                if let Some(level) = self.level {
                    let unpack = kind[&level].unpack;
                    self.taker.unpacked(RANGE as usize, took.mul_f64(unpack / (DISK + unpack + CHANNEL * self.sent())));
                }
                Stage::Done
            }
        }
    }
}

#[derive(Serialize)]
pub struct Row {
    pub data: String,
    #[serde(flatten)]
    pub link: Link,
    /// Seconds without compression.
    pub plain: f64,
    /// Time and bytes relative to that.
    pub fast: f64,
    pub fixed: f64,
    pub thorough: f64,
    pub auto: f64,
    pub kept: f64,
    pub auto_bytes: f64,
    pub kept_bytes: f64,
    pub plain_sender_cpu: f64,
    pub auto_sender_cpu: f64,
}

pub const RANGES: usize = 96;
pub const LINES: [f64; 6] = [1., 10., 50., 200., 1000., 10_000.];
pub const DISTANCES: [f64; 3] = [1., 30., 150.];

fn round(n: f64) -> f64 {
    (n * 1e4).round() / 1e4
}

pub fn compare(data: &str, files: &[(&Kind, usize)], link: Link) -> Row {
    let run = |policy| download(files, link, policy);
    let (plain, auto, kept) = (run(Policy::Never), run(Policy::Auto), run(Policy::Kept));
    let relative = |other: Outcome| round(other.seconds / plain.seconds);
    Row {
        data: data.into(),
        link,
        plain: round(plain.seconds),
        fast: relative(run(Policy::Always(1))),
        fixed: relative(run(Policy::Always(3))),
        thorough: relative(run(Policy::Always(9))),
        auto: relative(auto),
        kept: relative(kept),
        auto_bytes: round(auto.bytes / plain.bytes),
        kept_bytes: round(kept.bytes / plain.bytes),
        plain_sender_cpu: round(plain.sender_cpu),
        auto_sender_cpu: round(auto.sender_cpu),
    }
}

/// A folder of files of every kind, a few ranges each.
pub fn mixed(rng: &mut Rng) -> Vec<(&'static Kind, usize)> {
    let all: Vec<_> = kinds().values().collect();
    let mut left = RANGES;
    let mut files = vec![];
    while left > 0 {
        let n = (1 + rng.below(12)).min(left);
        files.push((all[rng.below(all.len())], n));
        left -= n;
    }
    files
}

#[derive(Serialize)]
pub struct Spread {
    #[serde(flatten)]
    pub link: Link,
    /// Time relative to no compression, over all kinds of data: the best, the median and the worst.
    pub fast: [f64; 3],
    pub fixed: [f64; 3],
    pub thorough: [f64; 3],
    pub auto: [f64; 3],
    pub kept: [f64; 3],
}

pub fn spread(link: Link, rng: &mut Rng) -> Spread {
    let mut rows: Vec<_> = kinds().iter().map(|(name, kind)| compare(name, &[(kind, RANGES)], link)).collect();
    rows.push(compare("mixed", &mixed(rng), link));
    let over = |f: fn(&Row) -> f64| {
        let mut all: Vec<_> = rows.iter().map(f).collect();
        all.sort_by(f64::total_cmp);
        [all[0], all[all.len() / 2], all[all.len() - 1]]
    };
    Spread {
        link,
        fast: over(|r| r.fast),
        fixed: over(|r| r.fixed),
        thorough: over(|r| r.thorough),
        auto: over(|r| r.auto),
        kept: over(|r| r.kept),
    }
}

#[derive(Serialize)]
pub struct Records {
    pub records: u64,
    pub mbit: f64,
    pub rtt_ms: f64,
    /// Seconds to read them one by one, in batches, and in compressed batches.
    pub single: f64,
    pub batched: f64,
    pub compressed: f64,
}

/// Read many small records. Each request asks for more than the last until 2,048 are on their way at once.
pub fn small(records: u64, mbit: f64, rtt_ms: f64) -> Records {
    let rows = records_of("book-fields");
    let mean = rows.iter().find(|r| r["note"] == "alone" && r["codec"] == "none").unwrap()["mean"].as_f64().unwrap();
    let packed = rows.iter().find(|r| r["note"] == "512 together" && r["codec"] == "zstd+3").unwrap();
    let ratio = packed["ratio"].as_f64().unwrap();
    let (line, rtt) = (mbit * 1e6 / 8., rtt_ms / 1000.);
    let batched = |ratio: f64| {
        let (mut left, mut step, mut seconds) = (records, 256, 0.);
        while left > 0 {
            let n = left.min(step);
            // Hashes go one way while records come the other.
            seconds += rtt + n as f64 * (mean + 4.) * ratio / line;
            left -= n;
            step = (step * 2).min(2048);
        }
        round(seconds)
    };
    // Headers of both messages, their frames and packets
    let single = round(records as f64 * (rtt + (mean + 130.) / line));
    Records { records, mbit, rtt_ms, single, batched: batched(1.), compressed: batched(ratio) }
}

fn records_of(case: &str) -> Vec<serde_json::Value> {
    records::<serde_json::Value>("compression/small.jsonl").into_iter().filter(|r| r["case"] == case).collect()
}

#[derive(Serialize)]
pub struct Capacity {
    pub data: String,
    /// Disk space relative to uncompressed copies, in whole disk blocks.
    pub disk: f64,
    /// How many times as much fits into the same allocation.
    pub times: f64,
    /// The same if 128 neighbors shared a file, for objects that are smaller than a disk block or a few.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub together: Option<f64>,
}

/// What compressed copies save volunteers. Ranges are kept alone, so that each can be placed, checked and sent alone.
pub fn capacity() -> Vec<Capacity> {
    let disk = |row: &serde_json::Value| row["disk"].as_f64().unwrap().min(1.);
    let stored = format!("zstd{STORED:+}");
    let mut rows = vec![];
    for row in records::<serde_json::Value>("compression/ranges.jsonl") {
        if row["note"] == "1 MiB with proofs" && row["codec"] == stored.as_str() {
            let disk = disk(&row);
            rows.push(Capacity {
                data: row["case"].as_str().unwrap().into(),
                disk,
                times: round(1. / disk),
                together: None,
            });
        }
    }
    for case in ["book-fields", "source", "webdocs"] {
        let all = records_of(case);
        let find = |note: &str| disk(all.iter().find(|r| r["note"] == note && r["codec"] == stored.as_str()).unwrap());
        let alone = find("alone");
        let together = Some(find("128 together"));
        rows.push(Capacity { data: format!("small: {case}"), disk: alone, times: round(1. / alone), together });
    }
    rows
}

/// Every line and distance, with fast and slow devices at both ends.
pub fn links() -> Vec<Link> {
    let mut links = vec![];
    for (sender, reader, cores) in [(1., 1., 8), (0.15, 0.15, 4), (0.15, 1., 4), (1., 0.15, 4)] {
        for mbit in LINES {
            for rtt_ms in DISTANCES {
                links.push(Link { mbit, rtt_ms, lanes: 4, sender, reader, cores });
            }
        }
    }
    links
}
