//! The rows of a list. A long list only holds those around the place it is scrolled to.
use crate::controller::{Bus, Event};
use crate::paging::{self, Held};
use crate::view::{file_rows, past_row, Catalog, Row, RowKey};
use nova_core::{Listing, Nova, Past};
use std::collections::HashSet;
use std::ops::{Index, IndexMut, Range};
use std::sync::Arc;

/// Lists up to this length are held whole.
pub const WHOLE: usize = 1000;
pub type Source = paging::Source<Feed>;

/// Milliseconds that a read takes longer, as from a slow disk.
#[cfg(all(test, windows))]
pub static PACE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Reads rows by their place in the whole list.
pub enum Feed {
    Files { node: Arc<Nova>, catalog: Arc<Catalog>, scope: Option<String>, list: Listing },
    Transfers { node: Arc<Nova>, slots: Vec<Slot>, running: Vec<Arc<Row>> },
}

/// A row in Transfers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Slot {
    /// Work that is not in the history yet, by its place in `running`.
    Running(u32),
    File(i64),
    /// Whether its files follow.
    Folder(i64, bool),
    Member(i64),
}

impl paging::Feed for Feed {
    type Item = Arc<Row>;

    fn len(&self) -> usize {
        match self {
            Feed::Files { list, .. } => list.len(),
            Feed::Transfers { slots, .. } => slots.len(),
        }
    }

    fn load(&self, range: Range<usize>) -> Result<Vec<Arc<Row>>, String> {
        #[cfg(all(test, windows))]
        std::thread::sleep(std::time::Duration::from_millis(PACE.load(std::sync::atomic::Ordering::Relaxed)));
        match self {
            Feed::Files { node, catalog, scope, list } => {
                Ok(file_rows(node, catalog, scope.as_deref(), list.read(range)?))
            }
            Feed::Transfers { node, slots, running } => {
                let slots = &slots[range];
                let past = slots.iter().filter_map(|slot| match *slot {
                    Slot::Running(_) => None,
                    Slot::File(id) | Slot::Member(id) => Some(Past::File(id)),
                    Slot::Folder(id, _) => Some(Past::Folder(id)),
                });
                let mut past = node.history_entries(&past.collect::<Vec<_>>())?.into_iter();
                Ok(slots
                    .iter()
                    .map(|slot| match *slot {
                        Slot::Running(i) => running[i as usize].clone(),
                        slot => {
                            let row = past.next().flatten().map(|t| past_row(t, slot)).unwrap_or_default();
                            Arc::new(row)
                        }
                    })
                    .collect())
            }
        }
    }
}

impl Feed {
    fn position(&self, key: &RowKey) -> Option<usize> {
        match (self, key) {
            (Feed::Files { list, .. }, RowKey::Entry(index, id)) => list.position(index, *id as u64),
            (Feed::Transfers { slots, .. }, RowKey::History(id)) => {
                slots.iter().position(|s| matches!(s, Slot::File(other) | Slot::Member(other) if other == id))
            }
            (Feed::Transfers { slots, running, .. }, RowKey::Folder(id)) => slots.iter().position(|s| match s {
                Slot::Folder(other, _) => other == id,
                Slot::Running(i) => running[*i as usize].group.as_ref().is_some_and(|g| g.id == *id),
                _ => false,
            }),
            (Feed::Transfers { slots, running, .. }, key @ RowKey::Job(..)) => {
                slots.iter().position(|s| matches!(s, Slot::Running(i) if running[*i as usize].key() == *key))
            }
            _ => None,
        }
    }
}

/// A folder stays grouped when none of its remaining files can run.
pub type Running = (Row, Option<(i64, Vec<Row>)>);

/// Put running work on top and the files of open folders below them.
pub fn transfer_slots(
    node: &Nova,
    past: &[Past],
    active: Vec<Running>,
    open: &HashSet<i64>,
) -> Result<(Vec<Slot>, Vec<Arc<Row>>), String> {
    let (mut slots, mut running) = (vec![], vec![]);
    let mut hold = |slots: &mut Vec<Slot>, row: Row| {
        slots.push(Slot::Running(running.len() as u32));
        running.push(Arc::new(row));
    };
    let mut taken = HashSet::new();
    for (mut row, folder) in active {
        let Some((id, files)) = folder else {
            hold(&mut slots, row);
            continue;
        };
        taken.insert(id);
        row.actions.insert(0, crate::view::Action::Expand);
        row.group = Some(crate::view::Group { id, open: open.contains(&id) });
        hold(&mut slots, row);
        if open.contains(&id) {
            slots.extend(node.history_members(id)?.into_iter().map(Slot::Member));
            files.into_iter().for_each(|file| hold(&mut slots, file));
        }
    }
    for entry in past {
        match *entry {
            Past::File(id) => slots.push(Slot::File(id)),
            Past::Folder(id) if taken.contains(&id) => (),
            Past::Folder(id) => {
                slots.push(Slot::Folder(id, open.contains(&id)));
                if open.contains(&id) {
                    slots.extend(node.history_members(id)?.into_iter().map(Slot::Member));
                }
            }
        }
    }
    Ok((slots, running))
}

#[derive(Clone, Default)]
pub struct Rows {
    total: usize,
    held: Held<Feed>,
    /// The selected row, which stays when it is scrolled away.
    pinned: Option<(usize, Arc<Row>)>,
    /// Whether scrolling to the end looks for others.
    pub open: bool,
}

impl From<Vec<Row>> for Rows {
    fn from(rows: Vec<Row>) -> Self {
        rows.into_iter().map(Arc::new).collect::<Vec<_>>().into()
    }
}

impl From<Vec<Arc<Row>>> for Rows {
    fn from(rows: Vec<Arc<Row>>) -> Self {
        Self { total: rows.len(), held: Held::whole(rows), ..Default::default() }
    }
}

impl Rows {
    /// Read the whole list, or the part around a place in a long one.
    pub fn of(feed: Feed, at: usize) -> Result<Self, String> {
        let total = paging::Feed::len(&feed);
        if total <= WHOLE {
            return Ok(paging::Feed::load(&feed, 0..total)?.into());
        }
        Ok(Self { total, held: Held::around(feed, at)?, ..Default::default() })
    }

    pub fn len(&self) -> usize {
        self.total
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    pub fn is_long(&self) -> bool {
        self.held.source().is_some()
    }

    /// Apply live progress to a list already held in full, without repeating a search.
    pub fn order_progress(&mut self, descending: bool) -> bool {
        debug_assert!(!self.is_long());
        let key = |row: &Row| {
            let value = row.progress_bar().map_or(0, |bar| bar.percent.tenths());
            if descending {
                1000 - value
            } else {
                value
            }
        };
        if self.iter().map(key).is_sorted() {
            return false;
        }
        let mut items: Vec<_> = self.held.items().cloned().collect();
        items.sort_by_cached_key(|row| key(row));
        *self = items.into();
        true
    }

    /// The middle of the rows in view, or of a short list.
    pub fn middle(&self) -> usize {
        self.held.middle().unwrap_or(self.total / 2)
    }

    pub fn arc(&self, i: usize) -> Option<&Arc<Row>> {
        self.held.get(i).or_else(|| self.pinned.as_ref().filter(|(at, _)| *at == i).map(|(_, row)| row))
    }

    /// None for a row that has not been read yet.
    pub fn get(&self, i: usize) -> Option<&Row> {
        self.arc(i).map(|row| &**row)
    }

    pub fn get_mut(&mut self, i: usize) -> Option<&mut Row> {
        let pinned = self.pinned.as_mut().filter(|(at, _)| *at == i).map(|(_, row)| row);
        self.held.get_mut(i).or(pinned).map(Arc::make_mut)
    }

    /// The rows that are held.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Row> {
        self.held.items().map(|row| &**row)
    }

    /// The rows that are held, with their places.
    pub fn places(&self) -> impl Iterator<Item = (usize, &Row)> {
        self.held.iter().map(|(i, row)| (i, &**row))
    }

    /// The rows that are held and the selected one, with their places.
    pub fn arcs_mut(&mut self) -> impl Iterator<Item = (usize, &mut Arc<Row>)> {
        let pinned = self.pinned.as_mut().filter(|(at, _)| self.held.get(*at).is_none());
        let pinned = pinned.map(|(at, row)| (*at, row));
        self.held.iter_mut().chain(pinned)
    }

    /// A range can span unloaded pages. Slot IDs let selection follow a sort
    /// without reading all the file metadata or pinning it in the view.
    pub fn transfer_key(&self, i: usize) -> Option<RowKey> {
        if let Some(row) = self.get(i) {
            return Some(row.key());
        }
        let Feed::Transfers { slots, running, .. } = &self.held.source()?.feed else { return None };
        Some(match *slots.get(i)? {
            Slot::File(id) | Slot::Member(id) => RowKey::History(id),
            Slot::Running(i) => running[i as usize].key(),
            Slot::Folder(id, _) => RowKey::Folder(id),
        })
    }

    pub fn selected_rows(&self, indices: &[usize]) -> Result<Vec<Arc<Row>>, String> {
        let mut out = Vec::with_capacity(indices.len());
        let mut i = 0;
        while let Some(&at) = indices.get(i) {
            if let Some(r) = self.arc(at) {
                out.push(r.clone());
                i += 1;
                continue;
            }
            let source = self.held.source().ok_or("Row is no longer available.")?;
            if at >= self.len() {
                return Err("Row is no longer available.".into());
            }
            let mut end = at + 1;
            i += 1;
            while indices.get(i) == Some(&end) && end < self.len() && end - at < 256 {
                i += 1;
                end += 1;
            }
            out.extend(paging::Feed::load(&source.feed, at..end)?);
        }
        Ok(out)
    }

    pub fn position(&self, key: &RowKey) -> Option<usize> {
        let held = self.places().find(|(_, row)| row.key() == *key).map(|(i, _)| i);
        held.or_else(|| self.held.source()?.feed.position(key))
    }

    pub fn is_from(&self, source: &Arc<Source>) -> bool {
        self.held.source().is_some_and(|s| Arc::ptr_eq(s, source))
    }

    /// Keep the selected row while others are scrolled away.
    pub fn pin(&mut self, selected: Option<usize>) {
        self.pinned = selected.and_then(|i| Some((i, self.arc(i)?.clone())));
    }

    /// Take the rows that were read since. False if there are no new ones.
    pub fn adopt(&mut self, selected: Option<usize>) -> bool {
        self.pin(selected);
        self.held.adopt()
    }

    /// Have the rows in view, waiting a moment for those that are missing, and read ahead.
    /// Returns whether others are held now.
    pub fn reach(&mut self, seen: Range<usize>, selected: Option<usize>, bus: &Bus) -> bool {
        let seen = seen.start.min(self.total)..seen.end.min(self.total);
        if self.open && seen.end + 20 >= self.total {
            self.open = false;
            bus.send(Event::More);
        }
        if !self.held.has(&seen) {
            self.pin(selected);
        }
        let bus = bus.clone();
        self.held.reach(&seen, move |source| bus.send(Event::Rows(source.clone())))
    }

    /// Whether both show the same, as far as is known.
    pub fn same(&self, other: &Self) -> bool {
        !self.is_long()
            && !other.is_long()
            && self.total == other.total
            && self.held.items().zip(other.held.items()).all(|(a, b)| Arc::ptr_eq(a, b) || a.same(b))
    }

    #[cfg(test)]
    pub fn push(&mut self, row: Row) {
        self.held.push(Arc::new(row));
        self.total += 1;
    }
}

impl Index<usize> for Rows {
    type Output = Row;
    fn index(&self, i: usize) -> &Row {
        self.get(i).expect("a row that is held")
    }
}

impl IndexMut<usize> for Rows {
    fn index_mut(&mut self, i: usize) -> &mut Row {
        self.get_mut(i).expect("a row that is held")
    }
}

/// Whether a place shows the same row in both lists.
#[cfg(any(windows, target_os = "macos"))]
pub fn same_at(a: &Rows, b: &Rows, i: usize) -> bool {
    match (a.arc(i), b.arc(i)) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.same(b),
        (None, None) => true,
        _ => false,
    }
}
