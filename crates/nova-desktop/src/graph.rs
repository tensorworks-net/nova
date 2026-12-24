use crate::rows::Rows;
use crate::view::{DownloadState, Row};
use nova_core::{BlockGroup, BlockMap};
use std::sync::Arc;

pub type Chart = Option<Arc<BlockMap>>;
pub type Color = (u8, u8, u8);
const COMPLETE: Color = (15, 151, 126);
const ACTIVE: Color = (43, 103, 231);

pub const TRACK: Color = (222, 230, 241);
pub const BAR_HEIGHT: i32 = 16;

/// The filled width and color of a progress bar.
pub fn bar(percent: u8, state: Option<DownloadState>, width: i32) -> (i32, Color) {
    let color = match state {
        Some(DownloadState::InProgress) => ACTIVE,
        Some(DownloadState::Complete) => COMPLETE,
        None => (104, 120, 143),
    };
    (width * i32::from(percent) / 100, color)
}

#[derive(Clone, Default)]
pub struct Bar {
    pub percent: u8,
    pub state: Option<DownloadState>,
    pub chart: Chart,
    pub held: Option<&'static str>,
}

impl Bar {
    pub fn label(&self) -> String {
        self.held.map(str::to_owned).unwrap_or_else(|| format!("{}%", self.percent))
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
        } else {
            let (fill, color) = bar(self.percent, self.state, width);
            push(fill, color);
            push(width - fill, TRACK);
        }
        parts
    }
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
        if let Some(id) = old.get(i).and_then(map) {
            let same =
                (0..new.len()).skip(new.first()).take(new.iter().len()).find(|n| new.get(*n).and_then(map) == Some(id));
            if let Some(n) = same.or_else(|| new.position(&old.get(i)?.key())) {
                return Some(n);
            }
        } else if i < new.len() && new.get(i).is_none_or(|row| row.chart.is_none()) {
            return Some(i);
        }
    }
    new.iter().position(|row| row.chart.is_some()).map(|i| new.first() + i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_runs_fill_the_available_width() {
        let unit = BlockMap::folder(1, 1, 0).block_bytes();
        let chart = Some(Arc::new(BlockMap::folder(1, 4 * unit, unit)));
        let bar = Bar { percent: 25, chart, ..Default::default() };
        assert_eq!(bar.segments(100), [(0, 25, COMPLETE), (25, 75, TRACK)]);
        assert!(bar.segments(0).is_empty());
        for width in 1..100 {
            assert_eq!(bar.segments(width).iter().map(|p| p.1).sum::<i32>(), width);
        }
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
