//! Long lists. They only hold the items around the place they are scrolled to, and others are read in the background.
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Items are read in blocks of this many. Small ones let a list turn to another place at once.
const BLOCK: usize = 64;
/// How many blocks are read ahead on each side of the items in view, and how many stay.
const AHEAD: usize = 4;
const KEPT: usize = 8;
/// How long painting waits for items that just came into view. The list stays as it was for that time, which looks
/// better than rows without content.
const PATIENCE: Duration = Duration::from_millis(200);
/// The same while reading takes longer than that, so that scrolling does not stall.
const HASTE: Duration = Duration::from_millis(10);
/// The pauses after a read that failed, as while the index is being changed.
const PAUSES: [u64; 6] = [30, 60, 120, 250, 500, 2000];
/// What a list shows in place of an item that takes longer.
pub const UNREAD: &str = "…";

/// Reads items by their place in the whole list.
pub trait Feed: Send + Sync + 'static {
    type Item: Clone + Send;
    fn len(&self) -> usize;
    /// Exactly the items of a range, which is inside the list.
    fn load(&self, range: Range<usize>) -> Result<Vec<Self::Item>, String>;
}

type Blocks<T> = BTreeMap<usize, Vec<T>>;

/// The starts of the blocks that a range is in.
fn starts(range: &Range<usize>) -> impl Iterator<Item = usize> {
    (range.start / BLOCK * BLOCK..range.end).step_by(BLOCK)
}

/// Whether all of a range is held.
fn covers<T>(blocks: &Blocks<T>, range: &Range<usize>) -> bool {
    let mut at = range.start;
    while at < range.end {
        match blocks.range(..=at).next_back().map(|(start, items)| start + items.len()) {
            Some(end) if end > at => at = end,
            _ => return false,
        }
    }
    true
}

struct State<T> {
    /// The items that were read, by the place of the first one.
    blocks: Blocks<T>,
    /// The items in view, and whether the list last moved towards its start.
    seen: Range<usize>,
    back: bool,
    reading: bool,
    /// Whether nothing may be read any more.
    ended: bool,
    /// Whether the list was told about items that it did not take yet.
    told: bool,
    /// Whether the last items in view took too long.
    late: bool,
}

impl<T: Clone> State<T> {
    /// Hold these items, and let go of those that are far from the ones in view.
    fn put(&mut self, start: usize, items: Vec<T>) {
        for (i, block) in items.chunks(BLOCK).enumerate() {
            self.blocks.insert(start + i * BLOCK, block.to_vec());
        }
        let far = KEPT * BLOCK;
        let near = (self.seen.start / BLOCK * BLOCK).saturating_sub(far)..self.seen.end + far;
        self.blocks.retain(|start, _| near.contains(start));
    }
}

/// Reads one long list. What it read is shared by everything that shows the list.
pub struct Source<F: Feed> {
    pub feed: F,
    state: Mutex<State<F::Item>>,
    ready: Condvar,
}

impl<F: Feed> Source<F> {
    /// What to read next: the items in view, then those that scrolling reaches first.
    fn next(&self, state: &State<F::Item>) -> Option<Range<usize>> {
        if state.ended {
            return None;
        }
        let total = self.feed.len();
        let missing = |start: &usize| !state.blocks.contains_key(start);
        let mut view = starts(&state.seen).filter(missing);
        if let Some(first) = view.next() {
            return Some(first..(view.last().unwrap_or(first) + BLOCK).min(total));
        }
        let (first, last) = (starts(&state.seen).next()?, starts(&state.seen).last()?);
        (1..=AHEAD).find_map(|i| {
            let before = first.checked_sub(i * BLOCK);
            let after = Some(last + i * BLOCK).filter(|start| *start < total);
            let sides = if state.back { [before, after] } else { [after, before] };
            sides.into_iter().flatten().find(missing).map(|start| start..(start + BLOCK).min(total))
        })
    }

    /// Note which items are in view, and wait a moment for them if they are missing.
    fn ask(self: &Arc<Self>, seen: &Range<usize>, wait: bool, tell: impl Fn(&Arc<Self>) + Send + 'static) {
        let mut state = self.state.lock().unwrap();
        if seen.start != state.seen.start {
            state.back = seen.start < state.seen.start;
        }
        state.seen = seen.clone();
        if !state.reading && self.next(&state).is_some() {
            state.reading = true;
            let source = self.clone();
            std::thread::spawn(move || source.read(tell));
        }
        let deadline = Instant::now() + if state.late { HASTE } else { PATIENCE };
        while wait && !covers(&state.blocks, seen) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                state.late = true;
                // They are told about even if nobody took the last ones, as when another page was open by then.
                state.told = false;
                break;
            }
            state = self.ready.wait_timeout(state, left).unwrap().0;
        }
    }

    /// Read what is missing. The place in view can change after each block, so nothing waits for an older one.
    fn read(self: Arc<Self>, tell: impl Fn(&Arc<Self>)) {
        let mut failures = 0;
        loop {
            let range = {
                let mut state = self.state.lock().unwrap();
                // The list can be gone by now.
                let next = self.next(&state).filter(|_| Arc::strong_count(&self) > 1);
                state.reading = next.is_some();
                let Some(range) = next else {
                    self.ready.notify_all();
                    return;
                };
                range
            };
            let started = Instant::now();
            let items = match self.feed.load(range.clone()) {
                Ok(items) => items,
                Err(error) => {
                    if failures == 0 {
                        eprintln!("Rows {range:?}: {error}");
                    }
                    std::thread::sleep(Duration::from_millis(PAUSES[failures.min(PAUSES.len() - 1)]));
                    failures += 1;
                    continue;
                }
            };
            debug_assert_eq!(items.len(), range.len());
            failures = 0;
            let mut state = self.state.lock().unwrap();
            state.put(range.start, items);
            if range.start < state.seen.end && state.seen.start < range.end {
                state.late = started.elapsed() > PATIENCE;
            }
            let told = std::mem::replace(&mut state.told, true);
            drop(state);
            self.ready.notify_all();
            if !told {
                tell(&self);
            }
        }
    }
}

impl<F: Feed> Source<F> {
    /// Stop reading, and wait until nothing is.
    pub fn end(&self) {
        let mut state = self.state.lock().unwrap();
        state.ended = true;
        while state.reading {
            state = self.ready.wait(state).unwrap();
        }
    }
}

/// The part of a list that is held. A short list has no source, as all of it is.
pub struct Held<F: Feed> {
    blocks: Blocks<F::Item>,
    source: Option<Arc<Source<F>>>,
}

impl<F: Feed> Default for Held<F> {
    fn default() -> Self {
        Self { blocks: BTreeMap::new(), source: None }
    }
}

impl<F: Feed> Clone for Held<F> {
    fn clone(&self) -> Self {
        Self { blocks: self.blocks.clone(), source: self.source.clone() }
    }
}

impl<F: Feed> Held<F> {
    pub fn whole(items: Vec<F::Item>) -> Self {
        Self { blocks: BTreeMap::from([(0, items)]), source: None }
    }

    /// Read the part around a place.
    pub fn around(feed: F, at: usize) -> Result<Self, String> {
        let total = feed.len();
        let at = at.min(total.saturating_sub(1));
        let start = at.saturating_sub(BLOCK) / BLOCK * BLOCK;
        let end = (at + 2 * BLOCK).next_multiple_of(BLOCK).min(total);
        let seen = at..(at + 1).min(total);
        let mut state = State {
            blocks: BTreeMap::new(),
            seen,
            back: false,
            reading: false,
            ended: false,
            told: false,
            late: false,
        };
        if start < end {
            state.put(start, feed.load(start..end)?);
        }
        let blocks = state.blocks.clone();
        let source = Source { feed, state: Mutex::new(state), ready: Condvar::new() };
        Ok(Self { blocks, source: Some(Arc::new(source)) })
    }

    pub fn source(&self) -> Option<&Arc<Source<F>>> {
        self.source.as_ref()
    }

    /// The middle of the items in view. None for a short list.
    pub fn middle(&self) -> Option<usize> {
        let state = self.source.as_ref()?.state.lock().unwrap();
        Some((state.seen.start + state.seen.end) / 2)
    }

    pub fn has(&self, range: &Range<usize>) -> bool {
        covers(&self.blocks, range)
    }

    /// None for an item that has not been read yet.
    pub fn get(&self, i: usize) -> Option<&F::Item> {
        self.blocks.range(..=i).next_back().and_then(|(start, items)| items.get(i - start))
    }

    pub fn get_mut(&mut self, i: usize) -> Option<&mut F::Item> {
        self.blocks.range_mut(..=i).next_back().and_then(|(start, items)| items.get_mut(i - start))
    }

    /// The items that are held, with their places.
    pub fn iter(&self) -> impl Iterator<Item = (usize, &F::Item)> {
        self.blocks.iter().flat_map(|(start, items)| items.iter().enumerate().map(move |(i, item)| (start + i, item)))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (usize, &mut F::Item)> {
        let blocks = self.blocks.iter_mut();
        blocks.flat_map(|(start, items)| items.iter_mut().enumerate().map(move |(i, item)| (start + i, item)))
    }

    pub fn items(&self) -> impl DoubleEndedIterator<Item = &F::Item> {
        self.blocks.values().flatten()
    }

    #[cfg(test)]
    pub fn push(&mut self, item: F::Item) {
        self.blocks.entry(0).or_default().push(item);
    }

    /// Take what was read since. Items that are held already stay as they are, as they can have been changed here.
    /// False if there is nothing new.
    pub fn adopt(&mut self) -> bool {
        let Some(source) = &self.source else { return false };
        let mut state = source.state.lock().unwrap();
        state.told = false;
        self.blocks.retain(|start, _| state.blocks.contains_key(start));
        let before = self.blocks.len();
        for (start, items) in &state.blocks {
            self.blocks.entry(*start).or_insert_with(|| items.clone());
        }
        self.blocks.len() > before
    }

    /// Have the items in view, waiting a moment for those that are missing, and read ahead. Call this before they are
    /// painted. `tell` is called on another thread when there is something to adopt.
    /// Returns whether others are held now.
    pub fn reach(&mut self, seen: &Range<usize>, tell: impl Fn(&Arc<Source<F>>) + Send + 'static) -> bool {
        let Some(source) = self.source.clone().filter(|_| !seen.is_empty()) else { return false };
        let missing = !self.has(seen);
        source.ask(seen, missing, tell);
        missing && self.adopt()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::mpsc;

    /// A list of numbers.
    #[derive(Default)]
    struct Numbers {
        total: usize,
        /// Milliseconds for each read.
        pace: AtomicU64,
        broken: AtomicBool,
        /// The most that was read at once, and how often.
        most: AtomicUsize,
        reads: AtomicUsize,
    }

    impl Feed for Numbers {
        type Item = usize;
        fn len(&self) -> usize {
            self.total
        }
        fn load(&self, range: Range<usize>) -> Result<Vec<usize>, String> {
            assert!(range.start < range.end && range.end <= self.total);
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.most.fetch_max(range.len(), Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(self.pace.load(Ordering::Relaxed)));
            if self.broken.load(Ordering::Relaxed) {
                return Err("The disk is busy".into());
            }
            Ok(range.collect())
        }
    }

    fn list(total: usize, at: usize) -> Held<Numbers> {
        Held::around(Numbers { total, ..Default::default() }, at).unwrap()
    }

    fn feed(held: &Held<Numbers>) -> &Numbers {
        &held.source().unwrap().feed
    }

    fn shows(held: &Held<Numbers>, seen: Range<usize>) -> bool {
        seen.into_iter().all(|i| held.get(i) == Some(&i))
    }

    /// Wait until nothing is left to read.
    fn rest(held: &Held<Numbers>) {
        while held.source().unwrap().state.lock().unwrap().reading {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn rows_in_view_are_always_there_while_scrolling() {
        const TOTAL: usize = 100_003;
        let mut held = list(TOTAL, 0);
        feed(&held).pace.store(2, Ordering::Relaxed);
        assert!(shows(&held, 0..60));
        // A scrollbar that is dragged jumps anywhere, and the wheel moves a few rows at a time.
        let jumps = (0..60).map(|i| i * 7919 * 13 % (TOTAL - 40));
        let wheel = (0..200).map(|i| 5000 + i * 3).chain((0..200).map(|i| 5600 - i * 3));
        for top in jumps.chain(wheel).chain([TOTAL - 40, 0]) {
            held.reach(&(top..top + 40), |_| ());
            assert!(shows(&held, top..top + 40), "rows at {top}");
            assert!(held.iter().count() <= (2 * KEPT + 2) * BLOCK, "only a part is held");
        }
        assert!(feed(&held).most.load(Ordering::Relaxed) <= 2 * BLOCK);
    }

    #[test]
    fn what_arrives_never_takes_away_rows_in_view() {
        let mut held = list(50_000, 0);
        feed(&held).pace.store(3, Ordering::Relaxed);
        for top in [20_000, 20_010, 40_000, 100] {
            held.reach(&(top..top + 50), |_| ());
            // Rows around this place and the last one come in meanwhile.
            for _ in 0..12 {
                held.adopt();
                assert!(shows(&held, top..top + 50));
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    #[test]
    fn scrolling_on_finds_the_rows_read_ahead() {
        let mut held = list(10_000, 0);
        held.reach(&(3000..3040), |_| ());
        rest(&held);
        let reads = feed(&held).reads.load(Ordering::Relaxed);
        assert!(shows(&held, 3000..3040));
        held.adopt();
        assert!(shows(&held, 3000 - AHEAD * BLOCK..3040 + AHEAD * BLOCK));
        // Nothing has to be read for these.
        for top in (3000 - 100..3100).step_by(10) {
            assert!(!held.reach(&(top..top + 40), |_| ()));
        }
        assert!(reads > 1);
        // Changed rows stay so while others arrive.
        *held.get_mut(3001).unwrap() = 7;
        held.reach(&(3200..3240), |_| ());
        rest(&held);
        held.adopt();
        assert_eq!((held.get(3001), held.get(3002)), (Some(&7), Some(&3002)));
    }

    #[test]
    fn a_slow_disk_only_holds_up_scrolling_once() {
        let (told, news) = mpsc::channel();
        let mut held = list(10_000, 0);
        let tell = move |_: &Arc<Source<Numbers>>| _ = told.send(());
        // Long enough to tell a list that waits each time from a busy computer that wakes it late.
        let pace = 8 * PATIENCE.as_millis() as u64;
        feed(&held).pace.store(pace, Ordering::Relaxed);
        let start = Instant::now();
        assert!(!held.reach(&(5000..5040), tell.clone()));
        let first = start.elapsed();
        assert!(first >= PATIENCE && first < 3 * PATIENCE, "{first:?}");
        for top in 5001..5006 {
            held.reach(&(top..top + 40), tell.clone());
        }
        let more = start.elapsed() - first;
        assert!(more < 3 * PATIENCE, "{more:?}");
        // They come on their own, which is told once until they are taken.
        news.recv_timeout(Duration::from_secs(20)).unwrap();
        held.adopt();
        assert!(shows(&held, 5000..5040));
        // It waits again once the disk is quick.
        feed(&held).pace.store(0, Ordering::Relaxed);
        rest(&held);
        held.reach(&(9000..9040), tell.clone());
        rest(&held);
        feed(&held).pace.store(3 * HASTE.as_millis() as u64, Ordering::Relaxed);
        assert!(held.reach(&(1000..1040), tell) && shows(&held, 1000..1040));
    }

    #[test]
    fn a_list_that_was_left_while_it_was_read_hears_of_its_rows_again() {
        let (told, news) = mpsc::channel();
        let mut held = list(10_000, 0);
        let tell = move |_: &Arc<Source<Numbers>>| _ = told.send(());
        // Far longer than the list waits, as a busy computer can wake it late.
        let pace = 4 * PATIENCE.as_millis() as u64;
        feed(&held).pace.store(pace, Ordering::Relaxed);
        // Nobody adopts what this reads.
        assert!(!held.reach(&(5000..5040), tell.clone()));
        feed(&held).pace.store(0, Ordering::Relaxed);
        news.recv_timeout(Duration::from_secs(20)).unwrap();
        rest(&held);
        assert!(news.try_recv().is_err(), "told once");
        feed(&held).pace.store(pace, Ordering::Relaxed);
        held.reach(&(9000..9040), tell);
        assert!(!held.has(&(9000..9040)));
        news.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(held.adopt() && shows(&held, 9000..9040));
    }

    #[test]
    fn a_failed_read_is_tried_again_until_it_works() {
        let (told, news) = mpsc::channel();
        let mut held = list(10_000, 0);
        feed(&held).broken.store(true, Ordering::Relaxed);
        assert!(!held.reach(&(5000..5040), move |_| _ = told.send(())));
        assert_eq!(held.get(5000), None);
        feed(&held).broken.store(false, Ordering::Relaxed);
        news.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(held.adopt() && shows(&held, 5000..5040));
        // Nothing goes on trying for a list that is gone.
        feed(&held).broken.store(true, Ordering::Relaxed);
        held.reach(&(9000..9040), |_| ());
        let source = Arc::downgrade(held.source().unwrap());
        drop(held);
        let until = Instant::now() + Duration::from_secs(20);
        while source.strong_count() > 0 {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_ends_of_a_list_and_short_ones_are_whole() {
        for total in [0, 1, BLOCK - 1, BLOCK, BLOCK + 1, 5 * BLOCK, 5 * BLOCK + 1] {
            for at in [0, total / 2, total, total + 9] {
                let mut held = list(total, at);
                let seen = total.saturating_sub(40)..total;
                held.reach(&seen, |_| ());
                assert!(shows(&held, seen) && held.get(total).is_none());
                held.reach(&(0..total), |_| ());
                assert!(shows(&held, 0..total));
            }
        }
        let held = Held::<Numbers>::whole((0..500).collect());
        assert!(shows(&held, 0..500) && held.middle().is_none() && held.has(&(0..500)) && !held.has(&(499..501)));
    }
}
