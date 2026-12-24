//! A list of any length. GTK gets slow with many rows, so its list only has some, and scrolling gives them other
//! places in the whole one. The cells read what they show by that place.
use super::*;
use std::ops::Range;

/// Rows that GTK has, which must be more than fit on a screen.
const SLOTS: usize = 400;
type Seen = Box<dyn Fn(Range<usize>)>;

/// How close the rows in view get to the end of these before they get other places.
const MARGIN: usize = 80;

pub(super) struct Long {
    pub tree: gtk::TreeView,
    pub frame: gtk::ScrolledWindow,
    store: gtk::ListStore,
    /// The scrollbar covers the whole list, and `part` the rows that GTK has.
    whole: gtk::Adjustment,
    part: gtk::Adjustment,
    total: Cell<usize>,
    start: Cell<usize>,
    picked: Cell<Option<usize>>,
    /// The last selection that was reported.
    told: Cell<Option<usize>>,
    /// Set while the list changes by itself.
    quiet: Cell<bool>,
    /// A place to scroll to once the size of a row is known.
    goal: Cell<Option<Goal>>,
    moving: Cell<bool>,
    seen: RefCell<Option<Seen>>,
}

#[derive(Clone, Copy)]
enum Goal {
    Top(usize),
    Show(usize),
}

impl Long {
    pub fn new() -> Rc<Self> {
        let tree = gtk::TreeView::new();
        tree.set_enable_search(false);
        tree.set_headers_clickable(false);
        let store = gtk::ListStore::new(&[glib::Type::BOOL]);
        tree.set_model(Some(&store));
        let frame = scroll(&tree);
        frame.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        let whole = frame.vadjustment();
        // The frame keeps the first one for its scrollbar, the wheel and the touchpad.
        let part = gtk::Adjustment::new(0., 0., 0., 0., 0., 0.);
        tree.set_vadjustment(Some(&part));
        let list = Rc::new(Self {
            tree,
            frame,
            store,
            whole,
            part,
            total: Cell::default(),
            start: Cell::default(),
            picked: Cell::default(),
            told: Cell::default(),
            quiet: Cell::default(),
            goal: Cell::default(),
            moving: Cell::default(),
            seen: RefCell::default(),
        });
        let weak = Rc::downgrade(&list);
        list.whole.connect_value_changed(move |_| {
            if let Some(list) = weak.upgrade().filter(|l| !l.quiet.get()) {
                list.follow();
            }
        });
        let weak = Rc::downgrade(&list);
        list.part.connect_value_changed(move |_| {
            if let Some(list) = weak.upgrade().filter(|l| !l.quiet.get()) {
                list.lead();
            }
        });
        let weak = Rc::downgrade(&list);
        list.part.connect_changed(move |_| {
            if let Some(list) = weak.upgrade() {
                list.resize();
            }
        });
        let weak = Rc::downgrade(&list);
        list.tree.connect_key_press_event(move |_, event| {
            weak.upgrade().map_or(glib::Propagation::Proceed, |list| list.key(event))
        });
        list
    }

    /// Call this with the rows in view whenever they change.
    pub fn on_seen(&self, seen: impl Fn(Range<usize>) + 'static) {
        self.seen.replace(Some(Box::new(seen)));
    }

    /// Call this when the user selects another row.
    pub fn on_pick(self: &Rc<Self>, picked: impl Fn(Option<usize>) + 'static) {
        let weak = Rc::downgrade(self);
        self.tree.selection().connect_changed(move |selection| {
            let Some(list) = weak.upgrade().filter(|l| !l.quiet.get()) else { return };
            let row = selection.selected().and_then(|(model, iter)| list.place(&model, &iter));
            // GTK gets a picked row that is far down once the list can scroll there.
            let row = row.or(match list.goal.get() {
                Some(Goal::Show(row)) => Some(row),
                _ => None,
            });
            list.picked.set(row);
            if list.told.replace(row) != row {
                picked(row);
            }
        });
    }

    /// The place of a row of GTK in the whole list.
    pub fn place(&self, model: &gtk::TreeModel, iter: &gtk::TreeIter) -> Option<usize> {
        self.at(&model.path(iter)?)
    }

    pub fn at(&self, path: &gtk::TreePath) -> Option<usize> {
        path.indices().first().map(|slot| self.start.get() + *slot as usize)
    }

    pub fn picked(&self) -> Option<usize> {
        self.picked.get()
    }

    /// The height of a row, once GTK knows it.
    fn unit(&self) -> Option<f64> {
        let first = gtk::TreePath::from_indicesv(&[0]);
        let height = self.tree.background_area(Some(&first), None::<&gtk::TreeViewColumn>).height();
        (height > 1 && self.tree.is_realized() && self.part.page_size() > 1.).then(|| height.into())
    }

    /// The rows in view, with those that are partly hidden.
    pub fn in_view(&self) -> Range<usize> {
        let Some(unit) = self.unit() else {
            let first = match self.goal.get() {
                Some(Goal::Top(i) | Goal::Show(i)) => i,
                None => 0,
            };
            return first..(first + 1).min(self.total.get()).max(first);
        };
        let top = self.whole.value();
        let end = ((top + self.part.page_size()) / unit).ceil() as usize;
        (top / unit) as usize..end.min(self.total.get())
    }

    /// The first row in view.
    pub fn top(&self) -> usize {
        self.in_view().start
    }

    pub fn at_top(&self) -> bool {
        self.goal.get().is_none() && self.whole.value() == 0.
    }

    /// Show a list of this length from its start, or from `top`, which keeps how far that row is scrolled out.
    pub fn show(&self, total: usize, picked: Option<usize>, top: Option<usize>) {
        let first = self.top();
        self.quiet.set(true);
        self.total.set(total);
        let slots = total.min(SLOTS);
        for _ in self.store.iter_n_children(None) as usize..slots {
            self.store.append();
        }
        while self.store.iter_n_children(None) as usize > slots {
            let Some(last) = self.store.iter_nth_child(None, slots as i32) else { break };
            self.store.remove(&last);
        }
        self.start.set(self.start.get().min(total - slots));
        self.picked.set(picked.filter(|i| *i < total));
        self.told.set(self.picked.get());
        self.quiet.set(false);
        match top {
            None => {
                self.goal.set(None);
                self.whole.set_value(0.);
            }
            Some(top) if top != first => self.goal.set((total > 0).then_some(Goal::Top(top))),
            Some(_) => (),
        }
        self.resize();
        self.follow();
        self.mark();
        self.tree.queue_draw();
    }

    /// Select a row and bring it into view.
    pub fn pick(&self, row: usize) {
        let row = row.min(self.total.get().saturating_sub(1));
        self.picked.set(Some(row));
        self.scroll(Goal::Show(row));
        self.mark();
        self.tree.selection().emit_by_name::<()>("changed", &[]);
    }

    fn scroll(&self, goal: Goal) {
        let Some(unit) = self.unit() else { return self.goal.set(Some(goal)) };
        self.goal.set(None);
        let (now, page) = (self.whole.value(), self.part.page_size());
        self.whole.set_value(match goal {
            Goal::Top(row) => row as f64 * unit + now % unit,
            Goal::Show(row) => {
                let top = row as f64 * unit;
                now.min(top).max(top + unit - page)
            }
        });
    }

    /// Fit the scrollbar to the whole list.
    fn resize(&self) {
        if self.quiet.get() {
            return;
        }
        let page = self.part.page_size();
        let Some(unit) = self.unit() else {
            if self.total.get() == 0 {
                self.whole.configure(0., 0., 0., 0., 0., 0.);
            }
            return;
        };
        let upper = (self.total.get() as f64 * unit).max(page);
        let now = self.whole.value().min(upper - page);
        if (self.whole.upper(), self.whole.page_size()) != (upper, page) {
            self.whole.configure(now, 0., upper, page * 0.1, page * 0.9, page);
        }
        if let Some(goal) = self.goal.take() {
            self.scroll(goal);
        }
        self.follow();
    }

    /// Show what the scrollbar points at.
    fn follow(&self) {
        let Some(unit) = self.unit() else { return };
        self.shift();
        self.quiet.set(true);
        self.part.set_value(self.whole.value() - self.start.get() as f64 * unit);
        self.quiet.set(false);
        self.tell();
    }

    /// GTK scrolled its rows, such as for the keyboard.
    fn lead(self: &Rc<Self>) {
        let Some(unit) = self.unit() else { return };
        self.quiet.set(true);
        self.whole.set_value(self.start.get() as f64 * unit + self.part.value());
        self.quiet.set(false);
        self.tell();
        if self.wanted().is_none() || self.moving.replace(true) {
            return;
        }
        // It is still working with the rows as they are. This comes before the next key or frame.
        let weak = Rc::downgrade(self);
        glib::idle_add_local_full(glib::Priority::HIGH, move || {
            if let Some(list) = weak.upgrade() {
                list.moving.set(false);
                list.follow();
            }
            glib::ControlFlow::Break
        });
    }

    fn tell(&self) {
        if let Some(seen) = self.seen.borrow().as_ref() {
            seen(self.in_view());
        }
    }

    /// Where the rows of GTK should start, if that is elsewhere.
    fn wanted(&self) -> Option<usize> {
        let (total, start, seen) = (self.total.get(), self.start.get(), self.in_view());
        let slots = total.min(SLOTS);
        let near = seen.start.saturating_sub(MARGIN)..(seen.end + MARGIN).min(total);
        if near.start >= start && near.end <= start + slots {
            return None;
        }
        let middle = (seen.start + seen.end) / 2;
        Some(middle.saturating_sub(slots / 2).min(total - slots)).filter(|new| *new != start)
    }

    fn shift(&self) {
        let Some(start) = self.wanted() else { return };
        self.start.set(start);
        self.mark();
        self.tree.queue_draw();
    }

    /// Select the picked row in GTK's list without scrolling to it.
    fn mark(&self) {
        let slots = self.total.get().min(SLOTS);
        if slots == 0 {
            return;
        }
        let was = (self.quiet.replace(true), self.part.value());
        let slot = self.picked.get().and_then(|i| i.checked_sub(self.start.get())).filter(|slot| *slot < slots);
        let selection = self.tree.selection();
        let now = selection.selected().and_then(|(model, iter)| model.path(&iter)).map(|p| p.indices()[0] as usize);
        // Without a cursor GTK goes back to the first row once the list gets the focus.
        let lost = self.whole.value() > 0. && TreeViewExt::cursor(&self.tree).0.is_none();
        if now != slot || lost {
            // The cursor of a row out of view waits at the far end.
            let other = match self.picked.get() {
                Some(i) if i >= self.start.get() => slots - 1,
                Some(_) => 0,
                // The first row can be partly hidden, and GTK would scroll to it.
                None => (self.top() + 1).saturating_sub(self.start.get()).min(slots - 1),
            };
            let path = gtk::TreePath::from_indicesv(&[slot.unwrap_or(other) as i32]);
            TreeViewExt::set_cursor(&self.tree, &path, None::<&gtk::TreeViewColumn>, false);
            if slot.is_none() {
                selection.unselect_all();
            }
            self.part.set_value(was.1);
        }
        self.quiet.set(was.0);
    }

    fn key(&self, event: &gdk::EventKey) -> glib::Propagation {
        use gdk::keys::constants as key;
        let total = self.total.get();
        let end = match event.keyval() {
            key::Home | key::KP_Home => 0,
            key::End | key::KP_End => total.saturating_sub(1),
            key::Up
            | key::KP_Up
            | key::Down
            | key::KP_Down
            | key::Page_Up
            | key::KP_Page_Up
            | key::Page_Down
            | key::KP_Page_Down => {
                // GTK moves from the selected row, so it needs that one and those around it.
                if let Some(row) = self.picked.get().filter(|_| total > SLOTS) {
                    let slot = row.checked_sub(self.start.get());
                    let edge = |slot: usize| slot >= SLOTS - MARGIN && row + MARGIN < total;
                    if slot.is_none_or(|s| edge(s) || (s < MARGIN && row >= MARGIN)) {
                        self.scroll(Goal::Show(row));
                        self.start.set(row.saturating_sub(SLOTS / 2).min(total - SLOTS));
                        self.mark();
                        self.follow();
                    }
                }
                return glib::Propagation::Proceed;
            }
            _ => return glib::Propagation::Proceed,
        };
        if total > 0 {
            self.pick(end);
        }
        glib::Propagation::Stop
    }
}
