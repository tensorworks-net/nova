use super::{Bus, Event};
use crate::view::{Catalog, Location, Page, Screen};
use nova_core::Nova;
use std::collections::VecDeque;
use std::sync::{mpsc, Arc};

const RECENT_INDEXES: usize = 6;

type Prepare = (Arc<Catalog>, Location);

pub(super) struct Navigation {
    pub(super) catalog: Option<Arc<Catalog>>,
    pages: VecDeque<Box<Screen>>,
    prepare: mpsc::Sender<Prepare>,
}

impl Navigation {
    pub fn new(node: Arc<Nova>, bus: Bus) -> Self {
        let (prepare, rx) = mpsc::channel::<Prepare>();
        std::thread::spawn(move || {
            while let Ok(mut request) = rx.recv() {
                'next: loop {
                    let (catalog, current) = request;
                    let indexes = catalog
                        .own
                        .iter()
                        .map(|i| &i.id)
                        .chain(catalog.followed.iter().map(|i| &i.index_id))
                        .take(3)
                        .cloned()
                        .map(Page::Index);
                    for page in [Page::Transfers, Page::Library].into_iter().chain(indexes) {
                        if let Some(newer) = rx.try_iter().last() {
                            request = newer;
                            continue 'next;
                        }
                        if current.page == page && current.is_whole() {
                            continue;
                        }
                        let loc = Location { page, ..Default::default() };
                        if let Ok(page) = Screen::load(&node, loc, Some(catalog.clone())) {
                            bus.send(Event::Prepared(Box::new(page)));
                        }
                    }
                    break;
                }
            }
        });
        Self { catalog: None, pages: VecDeque::new(), prepare }
    }

    pub fn invalidate(&mut self) {
        self.pages.clear();
        self.catalog = None;
    }

    // Arc identity invalidates cached pages even when row counts match.
    pub fn accept(&mut self, screen: &mut Screen) {
        if let Some(c) = &self.catalog {
            if Arc::ptr_eq(c, &screen.catalog) || **c == *screen.catalog {
                screen.catalog = c.clone();
                return;
            }
        }
        self.pages.clear();
        self.catalog = Some(screen.catalog.clone());
        let _ = self.prepare.send((screen.catalog.clone(), screen.location.clone()));
    }

    pub fn remember(&mut self, mut screen: Box<Screen>, current: &Location) {
        let loc = &screen.location;
        if !loc.is_whole()
            || loc.sort.is_some()
            || (current.page == loc.page && current.is_whole())
            || !matches!(loc.page, Page::Library | Page::Transfers | Page::Index(_))
            || !self.catalog.as_ref().is_some_and(|c| Arc::ptr_eq(c, &screen.catalog))
            || self.pages.iter().any(|s| s.location.page == loc.page)
        {
            return;
        }
        // Read live progress separately from cached pages.
        if loc.page == Page::Transfers {
            // They are read again with it.
            screen.rows = Default::default();
        }
        // A huge list takes less time to read again than it is worth to keep.
        if screen.rows.len() > 1_000_000 {
            return;
        }
        self.pages.push_front(screen);
        let mut indexes = 0;
        self.pages.retain(|s| {
            if matches!(s.location.page, Page::Index(_)) {
                indexes += 1;
            }
            indexes <= RECENT_INDEXES || !matches!(s.location.page, Page::Index(_))
        });
    }

    pub fn take(&mut self, node: &Arc<Nova>, page: &Page) -> Option<Box<Screen>> {
        match page {
            Page::Peers | Page::Create | Page::Follow => {
                let loc = Location { page: page.clone(), ..Default::default() };
                Screen::load(node, loc, Some(self.catalog.clone()?)).ok().map(Box::new)
            }
            _ => {
                let index = self.pages.iter().position(|s| s.location.page == *page)?;
                self.pages.remove(index)
            }
        }
    }
}
