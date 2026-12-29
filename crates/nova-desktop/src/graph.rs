use crate::rows::Rows;
use crate::view::{DownloadState, Percent, Row};
use nova_core::{BlockGroup, BlockMap};
use std::sync::Arc;

pub type Chart = Option<Arc<BlockMap>>;
pub type Color = (u8, u8, u8);
const COMPLETE: Color = (15, 151, 126);
const UNAVAILABLE: Color = (173, 99, 12);
const ACTIVE: Color = (43, 103, 231);
const MOVING: Color = (147, 87, 205);

pub const TRACK: Color = (222, 230, 241);
pub const BAR_HEIGHT: i32 = 16;

pub const METER_HEIGHT: i32 = 20;

/// Preservation segments are counts of items, not bytes or rounded percentages.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Meter(pub [(&'static str, Color, u128); 3]);

impl Meter {
    pub fn coverage(chunks: u64, metadata: u64, total: u128) -> Self {
        let held = u128::from(chunks) + u128::from(metadata);
        Self([
            ("Chunks held", COMPLETE, chunks.into()),
            ("Metadata held", ACTIVE, metadata.into()),
            ("Not held locally", (174, 189, 210), total.saturating_sub(held)),
        ])
    }

    pub fn health(observed: u64, below: u64, unreported: u64) -> Self {
        // A missing peer claim is already counted among the items below target.
        let below = below.min(observed);
        let none = unreported.min(below);
        Self([
            ("At target", COMPLETE, (observed - below).into()),
            ("Below target", (229, 158, 43), (below - none).into()),
            ("No other copy reported", (212, 74, 71), none.into()),
        ])
    }

    pub fn total(&self) -> u128 {
        self.0.iter().map(|part| part.2).sum()
    }

    /// Shared, cumulative boundaries avoid seams from independently rounded widths.
    pub fn segments(&self, width: i32) -> [(i32, i32, Color); 3] {
        let total = self.total().max(1);
        let width = width.max(0);
        let mut remaining = self.0.iter().filter(|p| p.2 > 0).count() as i32;
        // As in a download, a rare state should still be visible on a large dataset.
        let minimum = (width / remaining.max(1)).min(2);
        let (mut left, mut sum) = (0, 0);
        self.0.map(|(_, color, count)| {
            if count == 0 {
                return (left, left, color);
            }
            remaining -= 1;
            sum += count;
            let ideal = ((sum * width as u128 + total / 2) / total) as i32;
            let right = ideal.clamp(left + minimum, width - minimum * remaining);
            let segment = (left, right, color);
            left = right;
            segment
        })
    }
}

/// A snapshot of stored bytes. Only the available budget changes while editing.
#[derive(Clone, Debug, PartialEq)]
pub struct Allocation {
    pub parts: Vec<(u64, Color)>,
    pub locations: Option<u64>,
    pub budgets: Option<u64>,
    pub estimated: bool,
}

pub const SHARED: Color = (102, 115, 137);

pub fn index_color(i: usize) -> Color {
    const PALETTE: &[Color] = &[
        ACTIVE,
        COMPLETE,
        MOVING,
        (230, 150, 36),
        (211, 79, 115),
        (30, 160, 192),
        (100, 153, 51),
        (197, 96, 45),
        (87, 77, 180),
        (27, 111, 113),
    ];
    PALETTE[i % PALETTE.len()]
}

impl Allocation {
    fn used(&self) -> u64 {
        self.parts.iter().fold(0u64, |sum, (n, _)| sum.saturating_add(*n))
    }

    fn capacity(&self, limit: Option<u64>) -> Option<u64> {
        limit.into_iter().chain(self.locations).min().or(self.budgets)
    }

    pub fn summary(&self, limit: Option<u64>) -> String {
        let used = self.used();
        let label = if self.estimated { "Estimated usage" } else { "Used" };
        let usage = format!("{label} {}", crate::limit::space(used));
        let Some(cap) = self.capacity(limit) else {
            return format!("{usage}   ·   No allocation limit");
        };
        let source = if limit.is_none() && self.locations.is_none() { "Index budgets" } else { "Allocated" };
        let balance = if used > cap {
            format!("{} over limit", crate::limit::space(used - cap))
        } else {
            format!("{} remaining", crate::limit::space(cap - used))
        };
        format!("{source} {}   ·   {usage}   ·   {balance}", crate::limit::space(cap))
    }

    pub fn segments(&self, limit: Option<u64>, width: i32) -> Vec<(i32, i32, Color)> {
        let used = self.used();
        let total = self.capacity(limit).unwrap_or(used).max(used);
        let free = total - used;
        let mut parts = self.parts.clone();
        if free > 0 || total == 0 {
            parts.push((free.max(1), TRACK));
        }
        let mut left = 0;
        let mut sum = 0u128;
        let mut remaining = parts.iter().filter(|p| p.0 > 0).count() as i32;
        let minimum = (width.max(0) / remaining.max(1)).min(2);
        parts
            .into_iter()
            .filter(|p| p.0 > 0)
            .map(|(n, color)| {
                remaining -= 1;
                sum += u128::from(n);
                let ideal = (sum * width.max(0) as u128 / u128::from(total.max(1))) as i32;
                let right = ideal.clamp(left + minimum, width.max(0) - minimum * remaining);
                let start = std::mem::replace(&mut left, right);
                (start, right, color)
            })
            .collect()
    }
}

/// The filled width and color of a progress bar.
pub fn bar(percent: Percent, state: Option<DownloadState>, width: i32) -> (i32, Color) {
    let color = match state {
        Some(DownloadState::InProgress) => ACTIVE,
        Some(DownloadState::Moving) => MOVING,
        Some(DownloadState::Complete) => COMPLETE,
        None => (104, 120, 143),
    };
    let fill = width * i32::from(percent.tenths()) / 1000;
    (if percent.tenths() > 0 && width > 0 { fill.max(1) } else { fill }, color)
}

#[derive(Clone, Default)]
pub struct Bar {
    pub percent: Percent,
    pub state: Option<DownloadState>,
    pub chart: Chart,
    pub held: Option<&'static str>,
}

impl Bar {
    pub fn label(&self) -> String {
        self.held.map(str::to_owned).unwrap_or_else(|| self.percent.to_string())
    }

    /// Draw the blocks in file order. Adjacent runs of the same color share
    /// one clipping region for the percentage label, even on very large files.
    pub fn segments(&self, width: i32) -> Vec<(i32, i32, Color)> {
        let mut parts: Vec<(i32, i32, Color)> = vec![];
        if width <= 0 {
            return parts;
        }
        let mut left = 0;
        let mut push = |pixels: i32, color| {
            if pixels <= 0 {
                return;
            }
            if let Some(last) = parts.last_mut().filter(|last| last.2 == color) {
                last.1 += pixels;
            } else {
                parts.push((left, pixels, color));
            }
            left += pixels;
        };
        if let Some(chart) = self.chart.as_ref().filter(|c| c.total() != 0) {
            let groups = chart.groups((width / 5).max(1) as usize);
            let mut end = 0u64;
            let mut x = 0;
            for group in groups {
                end += group.total;
                let next = (u128::from(end) * width as u128 / u128::from(chart.total())) as i32;
                let (done, active, waiting) = tile_widths(group, next - x);
                push(done, COMPLETE);
                push(active, if self.held.is_some() { TRACK } else { ACTIVE });
                push(waiting, TRACK);
                x = next;
            }
            if !chart.unavailable().is_empty() {
                return mark_gaps(parts, width, chart.total(), chart.unavailable());
            }
        } else {
            let (fill, color) = bar(self.percent, self.state, width);
            push(fill, color);
            push(width - fill, TRACK);
        }
        parts
    }
}

/// Use exact block positions even when the bar groups thousands of blocks per tile.
fn mark_gaps(parts: Vec<(i32, i32, Color)>, width: i32, total: u64, missing: &[u64]) -> Vec<(i32, i32, Color)> {
    let at = |block: u64| (u128::from(block) * width as u128 / u128::from(total)) as i32;
    let mut gaps: Vec<_> = missing
        .iter()
        .map(|&n| {
            let left = at(n);
            (left, at(n + 1).max(left + 1).min(width))
        })
        .collect();
    gaps.sort_unstable();
    let mut gaps = gaps.into_iter().peekable();
    let mut out = vec![];
    for (mut x, len, color) in parts {
        let end = x + len;
        while let Some(&(start, stop)) = gaps.peek() {
            if start >= end {
                break;
            }
            if start > x {
                out.push((x, start - x, color));
                x = start;
            }
            if stop > x {
                out.push((x, stop.min(end) - x, UNAVAILABLE));
                x = stop.min(end);
            }
            if stop > end {
                break;
            }
            gaps.next();
        }
        if x < end {
            out.push((x, end - x, color));
        }
    }
    out
}

fn tile_widths(group: BlockGroup, width: i32) -> (i32, i32, i32) {
    let pixels = |count: u64| (width as u128 * u128::from(count) / u128::from(group.total)) as i32;
    let active = if group.downloading == 0 { 0 } else { pixels(group.downloading).max(3).min(width) };
    let rest = width - active;
    let done = if group.remaining() == 0 {
        rest
    } else if group.downloaded == 0 {
        0
    } else {
        pixels(group.downloaded).max(1).min((rest - 1).max(0))
    };
    (done, active, rest - done)
}

/// The transfer to show after the list changed. One that finished keeps its map in another row.
pub fn selection(old: &Rows, selected: Option<usize>, new: &Rows) -> Option<usize> {
    let map = |row: &Row| row.chart.as_ref().map(|c| c.id());
    if let Some(i) = selected {
        if let Some(position) = old.get(i).and_then(|row| new.position(&row.key())) {
            return Some(position);
        }
        if let Some(id) = old.get(i).and_then(map) {
            let same = new.places().find(|(_, row)| map(row) == Some(id)).map(|(n, _)| n);
            if let Some(n) = same {
                return Some(n);
            }
        } else if i < new.len() && new.get(i).is_none_or(|row| row.chart.is_none()) {
            return Some(i);
        }
    }
    new.places().find(|(_, row)| row.chart.is_some()).map(|(n, _)| n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_uses_the_tightest_storage_limit_and_counts_shared_bytes_once() {
        let mut a = Allocation {
            parts: vec![(20, ACTIVE), (30, COMPLETE), (10, SHARED)],
            locations: Some(100),
            budgets: Some(80),
            estimated: false,
        };
        assert_eq!(
            a.segments(Some(200), 100),
            [(0, 20, ACTIVE), (20, 50, COMPLETE), (50, 60, SHARED), (60, 100, TRACK)]
        );
        assert!(a.summary(Some(200)).contains("40 B remaining"));
        assert!(a.summary(Some(50)).contains("10 B over limit"));
        assert_eq!(a.segments(Some(50), 99).last(), Some(&(82, 99, SHARED)));
        a.locations = None;
        assert!(a.summary(None).contains("20 B remaining"));
        a.budgets = None;
        assert!(a.summary(None).contains("No allocation limit"));
        a.parts.clear();
        assert_eq!(a.segments(None, 77), [(0, 77, TRACK)]);
    }

    #[test]
    fn preservation_segments_have_shared_edges_and_keep_rare_states_visible() {
        let meter = Meter::health(100, 30, 10);
        assert_eq!(meter.0.map(|p| p.2), [70, 20, 10]);
        assert_eq!(meter.segments(200).map(|(a, b, _)| (a, b)), [(0, 140), (140, 180), (180, 200)]);
        for meter in [meter, Meter::health(u64::MAX, 2, 1), Meter::coverage(1, 0, 80), Meter::health(10, 10, 10)] {
            for width in 0..=600 {
                let mut edge = 0;
                for ((start, end, _), (_, _, n)) in meter.segments(width).into_iter().zip(meter.0) {
                    assert_eq!(edge, start);
                    assert!(end >= start);
                    if width >= 6 {
                        assert_eq!(end > start, n > 0);
                    }
                    edge = end;
                }
                assert_eq!(edge, width);
            }
        }
    }

    #[test]
    fn block_runs_fill_the_available_width() {
        let unit = BlockMap::folder(1, 1, 0).block_bytes();
        let chart = Some(Arc::new(BlockMap::folder(1, 4 * unit, unit)));
        let bar = Bar { percent: Percent::whole(25), chart, ..Default::default() };
        assert_eq!(bar.segments(100), [(0, 25, COMPLETE), (25, 75, TRACK)]);
        assert!(bar.segments(0).is_empty());
        for width in 1..100 {
            assert_eq!(bar.segments(width).iter().map(|p| p.1).sum::<i32>(), width);
        }
    }

    #[test]
    fn a_move_has_a_color_of_its_own() {
        let colors = [DownloadState::InProgress, DownloadState::Moving, DownloadState::Complete]
            .map(|state| bar(Percent::whole(50), Some(state), 100));
        assert_eq!(colors, [(50, ACTIVE), (50, MOVING), (50, COMPLETE)]);
    }

    #[test]
    fn only_the_missing_block_is_amber_even_in_a_compressed_bar() {
        assert_eq!(
            mark_gaps(vec![(0, 25, COMPLETE), (25, 75, TRACK)], 100, 4, &[1]),
            [(0, 25, COMPLETE), (25, 25, UNAVAILABLE), (50, 50, TRACK)]
        );
        assert_eq!(
            mark_gaps(vec![(0, 10, TRACK)], 10, 1000, &[999, 502, 501]),
            [(0, 5, TRACK), (5, 1, UNAVAILABLE), (6, 3, TRACK), (9, 1, UNAVAILABLE)]
        );
    }

    #[test]
    fn mixed_tiles_keep_rare_states_visible_without_inventing_gaps() {
        let group = BlockGroup { total: 1_000_000, downloaded: 999_998, downloading: 1 };
        assert_eq!(tile_widths(group, 13), (9, 3, 1));
        assert_eq!(tile_widths(BlockGroup { downloaded: 999_999, ..group }, 13), (10, 3, 0));
        assert_eq!(tile_widths(BlockGroup { downloaded: 1, ..group }, 13), (1, 3, 9));
        assert_eq!(tile_widths(BlockGroup { downloaded: 1_000_000, downloading: 0, ..group }, 13), (13, 0, 0));
    }
}
