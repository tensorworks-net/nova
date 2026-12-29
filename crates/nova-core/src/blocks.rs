use crate::files::RANGE_BYTES;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockGroup {
    pub total: u64,
    pub downloaded: u64,
    pub downloading: u64,
}

impl BlockGroup {
    pub fn remaining(self) -> u64 {
        self.total - self.downloaded - self.downloading
    }
}

#[derive(Clone, Debug)]
pub struct BlockMap {
    pub(crate) id: i64,
    pub(crate) size: u64,
    pub(crate) unit: u64,
    pub(crate) total: u64,
    pub(crate) saved: u64,
    pub(crate) torrent: bool,
    active: Vec<u64>,
    ready: Vec<u64>,
    unavailable: Vec<u64>,
    // librqbit reports verified pieces only.
    pieces: Option<Arc<[u32]>>,
    stride: u64,
}

impl BlockMap {
    pub(crate) fn native(size: u64, start: u64) -> Self {
        Self {
            id: 0,
            size,
            unit: RANGE_BYTES,
            total: size.div_ceil(RANGE_BYTES),
            saved: start.div_ceil(RANGE_BYTES),
            torrent: false,
            active: vec![],
            ready: vec![],
            unavailable: vec![],
            pieces: None,
            stride: 1,
        }
    }

    pub(crate) fn torrent(size: u64, unit: u64, total: u64, count: impl Fn(std::ops::Range<usize>) -> u32) -> Self {
        let stride = total.div_ceil(4096).max(1);
        let pieces =
            (0..total).step_by(stride as usize).map(|i| count(i as usize..(i + stride).min(total) as usize)).collect();
        Self { unit, total, pieces: Some(pieces), stride, torrent: true, ..Self::native(size, 0) }
    }

    /// A whole folder download as one map. The ID must not be that of a file's map.
    pub fn folder(id: i64, size: u64, done: u64) -> Self {
        Self { id, ..Self::native(size, done.min(size)) }
    }

    pub fn id(&self) -> i64 {
        self.id
    }
    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn block_bytes(&self) -> u64 {
        self.unit
    }
    pub fn total(&self) -> u64 {
        self.total
    }
    pub fn torrent_pieces(&self) -> bool {
        self.torrent
    }

    /// Zero-based positions still waiting for a verified copy after a failed request.
    pub fn unavailable(&self) -> &[u64] {
        &self.unavailable
    }

    pub(crate) fn waiting(&self) -> bool {
        !self.unavailable.is_empty() && self.active.iter().all(|n| self.unavailable.contains(n))
    }

    pub(crate) fn mark_unavailable(&mut self, block: u64) {
        if block >= self.saved && block < self.total && !self.unavailable.contains(&block) {
            self.unavailable.push(block);
        }
    }

    pub(crate) fn begin(&mut self, offset: u64) {
        self.active.push(offset / RANGE_BYTES);
    }

    pub(crate) fn received(&mut self, offset: u64, success: bool) {
        let block = offset / RANGE_BYTES;
        self.active.retain(|&n| n != block);
        if success {
            self.unavailable.retain(|&n| n != block);
            if block >= self.saved {
                self.ready.push(block);
            }
        } else {
            self.mark_unavailable(block);
        }
    }

    pub(crate) fn commit(&mut self, end: u64) {
        self.saved = end.div_ceil(RANGE_BYTES);
        self.ready.retain(|&n| n >= self.saved);
        self.unavailable.retain(|&n| n >= self.saved);
        self.active.retain(|&n| n >= self.saved);
    }

    pub(crate) fn bytes(&self) -> u64 {
        let mut bytes = (self.saved * RANGE_BYTES).min(self.size);
        for &block in &self.ready {
            bytes += (self.size - block * RANGE_BYTES).min(RANGE_BYTES);
        }
        bytes
    }

    pub fn group_width(&self, limit: usize) -> u64 {
        self.total.div_ceil(limit.clamp(1, 4096) as u64).max(1).next_multiple_of(self.stride)
    }

    pub fn groups(&self, limit: usize) -> Vec<BlockGroup> {
        let width = self.group_width(limit);
        let mut groups = (0..self.total.div_ceil(width))
            .map(|i| {
                let start = i * width;
                let total = width.min(self.total - start);
                BlockGroup { total, downloaded: self.saved.saturating_sub(start).min(total), downloading: 0 }
            })
            .collect::<Vec<_>>();
        for &n in &self.active {
            groups[(n / width) as usize].downloading += 1;
        }
        for &n in &self.ready {
            groups[(n / width) as usize].downloaded += 1;
        }
        if let Some(pieces) = &self.pieces {
            for (i, &count) in pieces.iter().enumerate() {
                groups[(i as u64 * self.stride / width) as usize].downloaded += u64::from(count);
            }
        }
        groups
    }

    pub fn counts(&self) -> BlockGroup {
        self.groups(1).first().copied().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_and_out_of_order_with_short_tail() {
        let mut map = BlockMap::native(4 * RANGE_BYTES + 7, RANGE_BYTES);
        for n in 1..5 {
            map.begin(n * RANGE_BYTES);
        }
        assert_eq!(map.counts(), BlockGroup { total: 5, downloaded: 1, downloading: 4 });
        map.received(4 * RANGE_BYTES, true);
        map.received(2 * RANGE_BYTES, false);
        assert_eq!(map.bytes(), RANGE_BYTES + 7);
        assert_eq!(map.counts(), BlockGroup { total: 5, downloaded: 2, downloading: 2 });
        assert_eq!(map.groups(5)[2].remaining(), 1);
        assert_eq!(map.groups(5)[4].downloaded, 1);
        map.received(RANGE_BYTES, true);
        map.commit(2 * RANGE_BYTES);
        assert_eq!(map.bytes(), 2 * RANGE_BYTES + 7);
        assert_eq!(map.groups(2)[0].downloaded, 2);
        assert_eq!(map.groups(2)[1].downloading, 1);
    }

    #[test]
    fn huge_files_and_sparse_torrent_pieces() {
        let mut map = BlockMap::native(1 << 55, 1 << 54);
        map.begin(1 << 54);
        assert!(map.groups(320).len() <= 320);
        assert_eq!(map.counts().downloaded, 1 << 34);
        assert_eq!(map.counts().downloading, 1);
        assert_eq!(BlockMap::native(0, 0).counts(), BlockGroup::default());
        let t = BlockMap::torrent(5001, 1, 5001, |r| r.filter(|n| n % 2 == 0).count() as u32);
        assert_eq!(t.counts().downloaded, 2501);
        assert_eq!(t.groups(128).iter().map(|g| g.remaining()).sum::<u64>(), 2500);
    }
}
