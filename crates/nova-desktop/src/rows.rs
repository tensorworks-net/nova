//! The rows of a list. A long list only holds those around the place it is scrolled to.
use crate::controller::{Bus, Event};
use crate::view::{file_rows, past_row, Catalog, Row, RowKey};
use nova_core::{Listing, Nova, Past};
use std::collections::HashSet;
use std::ops::{Index, IndexMut, Range};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Lists up to this length are held whole.
pub const WHOLE: usize = 1000;
/// The rows that a longer list holds, and how close to their end it asks for others.
const SPAN: usize = 600;
const MARGIN: usize = 150;
/// How long painting waits for rows that just came into view. Later ones are blank until they arrive.
pub const PATIENCE: Duration = Duration::from_millis(12);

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

impl Feed {
    fn len(&self) -> usize {
        match self {
            Feed::Files { list, .. } => list.len(),
            Feed::Transfers { slots, .. } => slots.len(),
        }
    }

    fn load(&self, range: Range<usize>) -> Result<Vec<Arc<Row>>, String> {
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

    fn position(&self, key: &RowKey) -> Option<usize> {
        match (self, key) {
            (Feed::Files { list, .. }, RowKey::Entry(index, id)) => list.position(index, *id as u64),
            (Feed::Transfers { slots, .. }, RowKey::Folder(id)) => {
                slots.iter().position(|s| matches!(s, Slot::Folder(other, _) if other == id))
            }
            (Feed::Transfers { slots, running, .. }, key @ RowKey::Job(..)) => {
                slots.iter().position(|s| matches!(s, Slot::Running(i) if running[*i as usize].key() == *key))
            }
            _ => None,
        }
    }
}

/// A folder stays grouped when none of its remaining files can run.
pub type Running = (Row, Option<(i64, Option<Row>)>);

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
    for (mut row, child) in active {
        let Some((id, child)) = child else {
            hold(&mut slots, row);
            continue;
        };
        taken.insert(id);
        row.actions.insert(0, crate::view::Action::Expand);
        row.group = Some(crate::view::Group { id, open: open.contains(&id) });
        hold(&mut slots, row);
        if open.contains(&id) {
            slots.extend(node.history_members(id)?.into_iter().map(Slot::Member));
            if let Some(child) = child {
                hold(&mut slots, child);
            }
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

struct Span {
    start: usize,
    rows: Vec<Arc<Row>>,
}

#[derive(Default)]
struct State {
    running: bool,
    /// Rows in view, which come first.
    urgent: Option<Range<usize>>,
    wide: Option<Range<usize>>,
    /// The last range that was asked for.
    asked: Range<usize>,
    done: Option<Arc<Span>>,
}

/// Reads the rows of one long list in the background.
pub struct Source {
    feed: Feed,
    state: Mutex<State>,
    ready: Condvar,
}

fn covers(outer: &Range<usize>, inner: &Range<usize>) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

/// Rows to hold around those in view.
fn around(seen: &Range<usize>, total: usize) -> Range<usize> {
    let size = SPAN.max(seen.len() * 3).min(total);
    let start = seen.start.saturating_sub((size - seen.len().min(size)) / 2).min(total - size);
    start..start + size
}

impl Source {
    fn ask(self: &Arc<Self>, seen: &Range<usize>, wait: Duration, bus: &Bus) {
        let deadline = Instant::now() + wait;
        let mut state = self.state.lock().unwrap();
        let total = self.feed.len();
        let near = seen.start.saturating_sub(MARGIN)..(seen.end + MARGIN).min(total);
        if !covers(&state.asked, &near) {
            state.asked = around(seen, total);
            state.wide = Some(state.asked.clone());
        }
        let arrived = |state: &State| {
            state.done.as_ref().is_some_and(|span| covers(&(span.start..span.start + span.rows.len()), seen))
        };
        if !wait.is_zero() && !arrived(&state) {
            state.urgent = Some(seen.clone());
        }
        if !state.running {
            state.running = true;
            let (source, bus) = (self.clone(), bus.clone());
            std::thread::spawn(move || source.read(&bus));
        }
        while !arrived(&state) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            state = self.ready.wait_timeout(state, left).unwrap().0;
        }
    }

    fn read(self: Arc<Self>, bus: &Bus) {
        loop {
            let range = {
                let mut state = self.state.lock().unwrap();
                let next = state.urgent.take().or_else(|| state.wide.take());
                state.running = next.is_some();
                let Some(range) = next else { return };
                range
            };
            let rows = self.feed.load(range.clone()).unwrap_or_else(|error| {
                eprintln!("Rows {range:?}: {error}");
                vec![Arc::default(); range.len()]
            });
            let mut state = self.state.lock().unwrap();
            state.done = Some(Arc::new(Span { start: range.start, rows }));
            // The wider read can have brought them.
            state.urgent.take_if(|seen| covers(&range, seen));
            drop(state);
            self.ready.notify_all();
            bus.send(Event::Rows(self.clone()));
        }
    }
}

#[derive(Clone, Default)]
pub struct Rows {
    start: usize,
    total: usize,
    loaded: Vec<Arc<Row>>,
    /// The selected row, which stays when it is scrolled away.
    pinned: Option<(usize, Arc<Row>)>,
    source: Option<Arc<Source>>,
    /// Whether scrolling to the end looks for others.
    pub open: bool,
}

impl From<Vec<Row>> for Rows {
    fn from(rows: Vec<Row>) -> Self {
        rows.into_iter().map(Arc::new).collect::<Vec<_>>().into()
    }
}

impl From<Vec<Arc<Row>>> for Rows {
    fn from(loaded: Vec<Arc<Row>>) -> Self {
        Self { total: loaded.len(), loaded, ..Default::default() }
    }
}

impl Rows {
    /// Read the whole list, or the part around a place in a long one.
    pub fn of(feed: Feed, at: usize) -> Result<Self, String> {
        let total = feed.len();
        if total <= WHOLE {
            return Ok(feed.load(0..total)?.into());
        }
        let range = around(&(at.min(total - 1)..(at + 1).min(total)), total);
        let loaded = feed.load(range.clone())?;
        let state = State { asked: range.clone(), ..Default::default() };
        let source = Some(Arc::new(Source { feed, state: Mutex::new(state), ready: Condvar::new() }));
        Ok(Self { start: range.start, total, loaded, source, ..Default::default() })
    }

    pub fn len(&self) -> usize {
        self.total
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    pub fn is_long(&self) -> bool {
        self.source.is_some()
    }

    /// The place of the first row that is held.
    pub fn first(&self) -> usize {
        self.start
    }

    /// The middle of the rows that are held.
    pub fn middle(&self) -> usize {
        self.start + self.loaded.len() / 2
    }

    fn held(&self) -> Range<usize> {
        self.start..self.start + self.loaded.len()
    }

    pub fn arc(&self, i: usize) -> Option<&Arc<Row>> {
        let pinned = || self.pinned.as_ref().filter(|(at, _)| *at == i).map(|(_, row)| row);
        i.checked_sub(self.start).and_then(|i| self.loaded.get(i)).or_else(pinned)
    }

    /// None for a row that has not been read yet.
    pub fn get(&self, i: usize) -> Option<&Row> {
        self.arc(i).map(|row| &**row)
    }

    pub fn get_mut(&mut self, i: usize) -> Option<&mut Row> {
        self.arcs_mut().find(|(at, _)| *at == i).map(|(_, row)| Arc::make_mut(row))
    }

    /// The rows that are held.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Row> + ExactSizeIterator {
        self.loaded.iter().map(|row| &**row)
    }

    /// The rows that are held, with their places.
    pub fn arcs_mut(&mut self) -> impl Iterator<Item = (usize, &mut Arc<Row>)> {
        let held = self.held();
        let pinned = self.pinned.iter_mut().filter(move |(at, _)| !held.contains(at)).map(|(at, row)| (*at, row));
        let start = self.start;
        self.loaded.iter_mut().enumerate().map(move |(i, row)| (start + i, row)).chain(pinned)
    }

    pub fn position(&self, key: &RowKey) -> Option<usize> {
        let held = self.iter().position(|row| row.key() == *key).map(|i| self.start + i);
        held.or_else(|| self.source.as_ref()?.feed.position(key))
    }

    pub fn is_from(&self, source: &Arc<Source>) -> bool {
        self.source.as_ref().is_some_and(|s| Arc::ptr_eq(s, source))
    }

    /// Keep the selected row while others are scrolled away.
    pub fn pin(&mut self, selected: Option<usize>) {
        self.pinned = selected.and_then(|i| Some((i, self.arc(i)?.clone())));
    }

    /// Take the rows that were read last. False if there are no new ones.
    pub fn adopt(&mut self, selected: Option<usize>) -> bool {
        let Some(span) = self.source.as_ref().and_then(|s| s.state.lock().unwrap().done.clone()) else { return false };
        self.pin(selected);
        self.start = span.start;
        self.loaded.clone_from(&span.rows);
        true
    }

    /// Have the rows in view, waiting a moment for those that are missing, and read ahead.
    /// Returns whether others are held now.
    pub fn reach(&mut self, seen: Range<usize>, selected: Option<usize>, bus: &Bus) -> bool {
        let seen = seen.start.min(self.total)..seen.end.min(self.total);
        if self.open && seen.end + 20 >= self.total {
            self.open = false;
            bus.send(Event::More);
        }
        let Some(source) = self.source.clone().filter(|_| !seen.is_empty()) else { return false };
        let held = self.held();
        if !covers(&held, &seen) {
            source.ask(&seen, PATIENCE, bus);
            return self.adopt(selected);
        }
        let near = seen.start.saturating_sub(MARGIN)..(seen.end + MARGIN).min(self.total);
        if !covers(&held, &near) {
            source.ask(&seen, Duration::ZERO, bus);
        }
        false
    }

    /// Whether both show the same, as far as is known.
    pub fn same(&self, other: &Self) -> bool {
        !self.is_long()
            && !other.is_long()
            && self.total == other.total
            && self.loaded.iter().zip(&other.loaded).all(|(a, b)| Arc::ptr_eq(a, b) || a.same(b))
    }

    #[cfg(test)]
    pub fn push(&mut self, row: Row) {
        self.loaded.push(Arc::new(row));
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

#[cfg(windows)]
/// Whether a place shows the same row in both lists.
pub fn same_at(a: &Rows, b: &Rows, i: usize) -> bool {
    match (a.arc(i), b.arc(i)) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.same(b),
        (None, None) => true,
        _ => false,
    }
}
