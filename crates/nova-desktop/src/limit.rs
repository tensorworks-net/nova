//! The slider behind a limit. Its last stop is Max, which means no limit.
use nova_core::{query::bytes, MIN_BANDWIDTH};

pub const MAX: &str = "Max";
const GB: u64 = 1_000_000_000;
const STEPS: [u64; 10] = [10, 12, 15, 20, 25, 30, 40, 50, 60, 80];

#[derive(Clone, Debug, PartialEq)]
pub struct Limit {
    pub allocation: Option<std::sync::Arc<crate::graph::Allocation>>,
    stops: Vec<u64>,
    unit: &'static str,
}

impl Limit {
    fn new(low: u64, high: u64, unit: &'static str) -> Self {
        let decades = std::iter::successors(Some(1u64), |n| n.checked_mul(10));
        let round = decades.flat_map(|n| STEPS.iter().map_while(move |s| n.checked_mul(*s)));
        let mut stops = vec![low];
        stops.extend(round.filter(|n| (low + 1..=high).contains(n)));
        Self { stops, unit, allocation: None }
    }

    pub fn speed() -> Self {
        Self::new(MIN_BANDWIDTH, GB, "/s")
    }

    /// Storage on a drive of this size.
    pub fn storage(drive: Option<u64>) -> Self {
        let drive = drive.filter(|n| *n > 0).unwrap_or(10_000 * GB);
        Self::new(if drive < 10 * GB { 1_000_000 } else { GB / 10 }, drive, "")
    }

    /// The position of Max.
    pub fn end(&self) -> usize {
        self.stops.len()
    }

    pub fn text(&self, position: usize) -> String {
        self.stops.get(position).map_or(MAX.into(), |n| self.show(Some(*n)))
    }

    pub fn show(&self, limit: Option<u64>) -> String {
        limit.map_or(MAX.into(), |n| format!("{}{}", amount(n), self.unit))
    }

    /// Blank also means no limit.
    pub fn parse(&self, text: &str) -> Result<Option<u64>, String> {
        let text = text.trim();
        if text.is_empty() || ["max", "full"].iter().any(|word| text.eq_ignore_ascii_case(word)) {
            return Ok(None);
        }
        let number = if self.unit.is_empty() { text } else { text.strip_suffix(self.unit).unwrap_or(text) };
        bytes(number)
            .map(Some)
            .map_err(|_| format!("“{text}” is not a size. Enter one such as {} or {MAX}.", self.text(self.end() / 2)))
    }

    /// The new text after the slider was used, unless the typed amount already is at its stop.
    pub fn settle(&self, text: &str, position: usize) -> Option<String> {
        let fits = match self.parse(text) {
            Ok(Some(n)) => n >= self.stops[0],
            Ok(None) => !text.trim().is_empty(),
            Err(_) => false,
        };
        (!fits || self.position(text) != Some(position)).then(|| self.text(position))
    }

    /// The stop closest to what was typed.
    pub fn position(&self, text: &str) -> Option<usize> {
        let Some(n) = self.parse(text).ok()? else { return Some(self.end()) };
        let far = |stop: u64| (stop.max(1) as f64 / n.max(1) as f64).ln().abs();
        (0..self.end()).min_by(|&a, &b| far(self.stops[a]).total_cmp(&far(self.stops[b])))
    }
}

/// The shortest exact text for a size.
pub fn amount(n: u64) -> String {
    if n != 0 {
        for (base, units) in [(1000u64, ["KB", "MB", "GB", "TB", "PB"]), (1024, ["KiB", "MiB", "GiB", "TiB", "PiB"])] {
            for (i, unit) in units.iter().enumerate().rev() {
                let scale = base.pow(i as u32 + 1);
                if n.is_multiple_of(scale) {
                    return format!("{} {unit}", n / scale);
                }
                if base == 1000 && n > scale && n.is_multiple_of(scale / 10) {
                    return format!("{}.{} {unit}", n / scale, n % scale / (scale / 10));
                }
            }
        }
    }
    format!("{n} B")
}

/// A size in the units of the storage allocation.
pub fn space(n: u64) -> String {
    let mut value = n as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if value < 999.95 {
            return if unit == "B" { format!("{n} B") } else { format!("{value:.1} {unit}") };
        }
        value /= 1000.;
    }
    format!("{value:.1} PB")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_stop_reads_back_as_itself_and_the_last_is_max() {
        for limit in
            [Limit::speed(), Limit::storage(None), Limit::storage(Some(499_963_174_912)), Limit::storage(Some(1))]
        {
            assert!(limit.stops.is_sorted() && limit.end() > 0);
            for i in 0..=limit.end() {
                assert_eq!(limit.position(&limit.text(i)), Some(i), "{}", limit.text(i));
            }
            assert_eq!(limit.text(limit.end()), MAX);
        }
        assert_eq!(Limit::speed().text(0), "64 KB/s");
        assert_eq!(Limit::storage(Some(500 * GB)).text(0), "100 MB");
    }

    #[test]
    fn typed_values_stay_exact_and_move_to_the_closest_stop() {
        let speed = Limit::speed();
        for (text, value, stop) in [
            ("5 MB/s", Some(5_000_000), "5 MB/s"),
            ("5.1mb", Some(5_100_000), "5 MB/s"),
            ("1 B", Some(1), "64 KB/s"),
            ("9 PB", Some(9_000_000_000_000_000), "1 GB/s"),
            (" max ", None, MAX),
            ("Full", None, MAX),
            ("", None, MAX),
        ] {
            assert_eq!(speed.parse(text).unwrap(), value, "{text}");
            assert_eq!(speed.text(speed.position(text).unwrap()), stop, "{text}");
        }
        let end = speed.end();
        assert_eq!(speed.settle("junk", end), Some(MAX.into()));
        assert_eq!(speed.settle("1 KB", 0), Some("64 KB/s".into()));
        assert_eq!(speed.settle("5.1 MB", speed.position("5 MB").unwrap()), None);
        assert_eq!(speed.settle("Max", end), None);
        assert!(speed.parse("fast").is_err() && speed.position("fast").is_none());
        for n in [1, 1500, 1_200_000_000, 12_345_000_000, 2 << 40, 5_100_000] {
            assert_eq!(bytes(&amount(n)).unwrap(), n, "{}", amount(n));
        }
        assert_eq!(amount(1_200_000_000), "1.2 GB");
    }
}
