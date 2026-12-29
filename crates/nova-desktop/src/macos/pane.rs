//! What is below a list: the files, metadata and details of the selected entry.
use super::form::{dress, Typed};
use super::kit::*;
use super::table::{Cell, Hooks, Key, Lead, Look, Table, LIST};
use super::{row_menu, DownloadOptions};
use crate::controller::{Bus, Event};
use crate::detail::{ActivePeer, Chosen, Detail, Shared, Tab, Tree, PEER_COLUMNS};
use crate::metadata::{Act as Field, Shown, FIELD_COLUMNS};
use crate::view::{Action, Tone};
use objc2::rc::Retained;
use objc2::sel;
use objc2_app_kit::*;
use objc2_foundation::*;
use std::cell::{Cell as Value, RefCell};
use std::rc::Rc;

const HEAD: f64 = 34.;
const FILTER_WIDTH: f64 = 180.;
pub const LOWER: f64 = 130.;
const STEP: f64 = 16.;

pub fn icon(folder: bool) -> &'static str {
    if folder {
        "folder"
    } else {
        "doc"
    }
}

/// What the pane needs from the window.
pub struct Links {
    pub bus: Bus,
    pub options: DownloadOptions,
    /// The selected row of the list above.
    pub selected: Box<dyn Fn() -> Option<usize>>,
}

pub struct Pane {
    pub panel: Retained<Area>,
    tabs: Retained<NSSegmentedControl>,
    filter: Retained<NSSearchField>,
    fit_filter: Rc<dyn Fn()>,
    _resize: Retained<Act>,
    watch: RefCell<Option<Retained<Typed>>>,
    files: Table,
    fields: Table,
    peers: Table,
    message: Retained<NSStackView>,
    note: Retained<NSTextField>,
    spinner: Retained<NSProgressIndicator>,
    detail: RefCell<Option<Shared>>,
    chosen: Value<Chosen>,
    /// The tabs on the screen.
    shown: RefCell<Vec<Tab>>,
    /// The nodes of the tree in the list.
    nodes: RefCell<Vec<u32>>,
    /// The metadata in the table.
    listed: RefCell<Vec<Shown>>,
    active: RefCell<Vec<ActivePeer>>,
    links: Links,
}

impl Pane {
    pub fn new(links: Links) -> Rc<Self> {
        let panel = Area::new(None, None);
        let head = line(6.);
        let tabs = NSSegmentedControl::new(main());
        tabs.setFont(Some(&font(SMALL)));
        head.addArrangedSubview(&tabs);
        let room = spring();
        head.addArrangedSubview(&room);
        let filter = NSSearchField::new(main());
        dress(&filter);
        filter.setPlaceholderString(Some(&ns("Filter files")));
        height(&head, HEAD);
        let body = Area::new(Some(0xffffff), Some(BORDER));
        let all = column(0.);
        add_wide(&all, &head);
        add_wide(&all, &body);
        body.setContentHuggingPriority_forOrientation(1., NSLayoutConstraintOrientation::Vertical);
        inside(&panel, &all, [0.; 4]);
        panel.heightAnchor().constraintGreaterThanOrEqualToConstant(LOWER).setActive(true);

        // The spring measures the room beside the tabs. Keep the search field out of that measurement, even
        // while it has focus, and let it fill a second row when needed.
        filter.setTranslatesAutoresizingMaskIntoConstraints(false);
        panel.addSubview(&filter);
        let inline = [
            filter.widthAnchor().constraintEqualToConstant(FILTER_WIDTH),
            filter.trailingAnchor().constraintEqualToAnchor(&room.trailingAnchor()),
        ];
        let below = [
            filter.leadingAnchor().constraintEqualToAnchor(&head.leadingAnchor()),
            filter.trailingAnchor().constraintEqualToAnchor(&head.trailingAnchor()),
        ];
        let center = filter.centerYAnchor().constraintEqualToAnchor(&head.centerYAnchor());
        center.setActive(true);
        let fit_filter: Rc<dyn Fn()> = {
            let (room, filter) = (room.clone(), filter.clone());
            Rc::new(move || {
                let wrap = !filter.isHidden() && room.bounds().size.width < FILTER_WIDTH;
                let (on, off) = if wrap { (&below, &inline) } else { (&inline, &below) };
                if on[0].isActive() {
                    return;
                }
                for constraint in off {
                    constraint.setActive(false);
                }
                let extra = if wrap { HEAD } else { 0. };
                all.setCustomSpacing_afterView(extra, &head);
                center.setConstant(extra);
                for constraint in on {
                    constraint.setActive(true);
                }
            })
        };
        let fit = fit_filter.clone();
        let resize = Act::new(move || fit());
        room.setPostsFrameChangedNotifications(true);
        // SAFETY: Act accepts the notification as the sender of run: and
        // the pane retains the observer for the lifetime of these views.
        unsafe {
            NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                &resize,
                sel!(run:),
                Some(NSViewFrameDidChangeNotification),
                Some(&room),
            );
        }

        let columns = [("Name", 270.), ("Size", 100.), ("Progress", 178.), ("Priority", 96.)];
        let files = Table::new(&columns, LIST, Hooks::default());
        files.title_columns(columns.map(|(name, _)| (name, name == "Size")));
        let columns = [(FIELD_COLUMNS[0], 190.), (FIELD_COLUMNS[1], 350.)];
        let fields = Table::new(&columns, Look { grow: 1, ..LIST }, Hooks::default());
        let widths = [230., 130., 160., 110., 110.];
        let columns: Vec<_> = PEER_COLUMNS.into_iter().zip(widths).collect();
        let peers = Table::new(&columns, LIST, Hooks::default());
        for frame in [&files.frame, &fields.frame, &peers.frame] {
            inside(&body, frame, [1.; 4]);
        }
        let message = line(8.);
        let spinner = NSProgressIndicator::new(main());
        spinner.setStyle(NSProgressIndicatorStyle::Spinning);
        spinner.setControlSize(NSControlSize::Small);
        spinner.setDisplayedWhenStopped(false);
        let note = label("", SMALL, MUTED);
        message.addArrangedSubview(&spinner);
        message.addArrangedSubview(&note);
        body.addSubview(&message);
        message.centerXAnchor().constraintEqualToAnchor(&body.centerXAnchor()).setActive(true);
        message.centerYAnchor().constraintEqualToAnchor(&body.centerYAnchor()).setActive(true);

        let pane = Rc::new(Self {
            panel,
            tabs,
            filter,
            fit_filter,
            _resize: resize,
            watch: RefCell::default(),
            files,
            fields,
            peers,
            message,
            note,
            spinner,
            detail: RefCell::default(),
            chosen: Value::default(),
            shown: RefCell::default(),
            nodes: RefCell::default(),
            listed: RefCell::default(),
            active: RefCell::default(),
            links,
        });
        pane.connect();
        pane.connect_files();
        pane.connect_fields();
        pane.connect_peers();
        pane.changed();
        pane.layout();
        pane
    }

    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        on(&self.tabs, move || {
            let Some(pane) = weak.upgrade() else { return };
            let at = usize::try_from(pane.tabs.selectedSegment()).unwrap_or_default();
            let tab = pane.shown.borrow().get(at).copied();
            let detail = pane.detail.borrow().clone();
            if let Some((tab, detail)) = tab.zip(detail) {
                pane.chosen.set(pane.chosen.get().choose(&detail.borrow(), tab));
            }
            pane.layout();
        });
        let weak = Rc::downgrade(self);
        let watch = Typed::search(&self.filter, move |query| {
            let Some(pane) = weak.upgrade() else { return };
            pane.with_tree(|tree| tree.filter(&query));
            pane.fill(true);
        });
        self.watch.replace(Some(watch));
    }

    fn node(&self, row: usize) -> Option<usize> {
        self.nodes.borrow().get(row).map(|n| *n as usize)
    }

    fn id(&self) -> Option<u64> {
        self.detail.borrow().as_ref().map(|d| d.borrow().id)
    }

    fn connect_files(self: &Rc<Self>) {
        let own = || Rc::downgrade(self);
        self.files.hook(|hooks| {
            let weak = own();
            hooks.cell = Box::new(move |row, col| {
                let cell = weak.upgrade().and_then(|pane| {
                    let n = pane.node(row)?;
                    pane.with_tree(|tree| file_cell(tree, n, col))
                });
                cell.unwrap_or_default()
            });
            let weak = own();
            hooks.tone = Box::new(move |row| {
                let saved = weak.upgrade().and_then(|pane| {
                    let n = pane.node(row)?;
                    pane.with_tree(|tree| tree.state(n).is_some())
                });
                if saved == Some(true) {
                    Tone::Green
                } else {
                    Tone::Plain
                }
            });
            let weak = own();
            hooks.press = Box::new(move |row, lead| {
                let Some((pane, n)) = weak.upgrade().and_then(|pane| Some((pane.clone(), pane.node(row)?))) else {
                    return;
                };
                match lead {
                    Lead::Arrow(open) => pane.open(n, !open),
                    _ => pane.toggle(n),
                }
            });
            let weak = own();
            hooks.open = Box::new(move |row| {
                let Some((pane, n)) = weak.upgrade().and_then(|pane| Some((pane.clone(), pane.node(row)?))) else {
                    return;
                };
                match pane.with_tree(|tree| (tree.is_dir(n), tree.is_open(n))) {
                    Some((true, open)) => pane.open(n, !open),
                    Some(_) => pane.run(n, Action::Reveal),
                    None => (),
                }
            });
            let weak = own();
            hooks.key = Box::new(move |key, row| {
                let Some((pane, n)) = weak.upgrade().and_then(|pane| Some((pane.clone(), pane.node(row)?))) else {
                    return false;
                };
                match key {
                    Key::Space => pane.toggle(n),
                    Key::Left => pane.open(n, false),
                    Key::Right => pane.open(n, true),
                    Key::Copy => copy(&pane.with_tree(|tree| tree.name(n).to_owned()).unwrap_or_default()),
                    _ => return false,
                }
                true
            });
            let weak = own();
            hooks.menu = Box::new(move |row| {
                let pane = weak.upgrade()?;
                let (n, id) = (pane.node(row)?, pane.id());
                let actions = pane.with_tree(|tree| tree.actions(n))?;
                let add = pane.detail.borrow().as_ref().map(|d| d.borrow().add_options(n)).unwrap_or_default();
                let weak = weak.clone();
                let run = move |action| {
                    // Another entry may be shown by now.
                    if let Some(pane) = weak.upgrade().filter(|pane| pane.id() == id) {
                        pane.run(n, action);
                    }
                };
                let menu = row_menu(&actions, &pane.links.options.borrow(), &add, run);
                Some(menu)
            });
        });
    }

    fn run(&self, n: usize, action: Action) {
        if let Some(id) = self.id() {
            self.links.bus.send(Event::Node(id, n, action));
        }
    }

    /// The table of the metadata tab.
    fn connect_fields(self: &Rc<Self>) {
        let own = || Rc::downgrade(self);
        self.fields.hook(|hooks| {
            let weak = own();
            hooks.cell = Box::new(move |row, col| {
                let Some((shown, _)) = weak.upgrade().and_then(|pane| pane.field(row)) else {
                    return Cell::default();
                };
                if col == 0 {
                    Cell::text(shown.name)
                } else {
                    Cell::text(shown.line())
                }
            });
            let weak = own();
            hooks.open = Box::new(move |row| {
                let Some(pane) = weak.upgrade() else { return };
                if let Some((shown, own)) = pane.field(row) {
                    pane.act(&shown, shown.main(own));
                }
            });
            let weak = own();
            hooks.key = Box::new(move |key, row| {
                let field = weak.upgrade().and_then(|pane| pane.field(row)).filter(|_| key == Key::Copy);
                field.map(|(shown, _)| copy(&shown.value)).is_some()
            });
            let weak = own();
            hooks.menu = Box::new(move |row| {
                let pane = weak.upgrade()?;
                let (shown, own) = pane.field(row)?;
                let id = pane.detail.borrow().as_ref()?.borrow().id;
                let menu = menu("");
                for act in shown.acts(own, id) {
                    let (weak, shown) = (weak.clone(), shown.clone());
                    menu.addItem(&item(act.label(), move || {
                        if let Some(pane) = weak.upgrade() {
                            pane.act(&shown, act);
                        }
                    }));
                }
                Some(menu)
            });
        });
    }

    fn connect_peers(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let peer = move |row: usize| weak.upgrade()?.active.borrow().get(row).cloned();
        self.peers.hook(|hooks| {
            let own = peer.clone();
            hooks.cell = Box::new(move |row, col| {
                let text = own(row).and_then(|peer| peer.cells.into_iter().nth(col));
                text.map(Cell::text).unwrap_or_default()
            });
            let own = peer.clone();
            hooks.key =
                Box::new(move |key, row| own(row).filter(|_| key == Key::Copy).map(|peer| copy(&peer.copy)).is_some());
            hooks.menu = Box::new(move |row| {
                let peer = peer(row)?;
                let menu = menu("");
                menu.addItem(&item(Action::Copy.label(), move || copy(&peer.copy)));
                Some(menu)
            });
        });
    }

    fn act(&self, shown: &Shown, act: Field) {
        match act {
            Field::Open => self.links.bus.send(Event::Open(shown.link().unwrap_or_default().into())),
            Field::Copy => copy(&shown.value),
            Field::Relationship(id) => self.links.bus.send(shown.relationship(id)),
            Field::FullMetadata(id) => self.links.bus.send(Event::CopyMetadata(id, crate::metadata::Export::Full)),
            Field::CopyUrl => copy(&shown.urls.join("\n")),
            Field::Search => self.links.bus.send(Event::SearchValue(shown.query.clone().unwrap_or_default())),
            Field::Edit => self.links.bus.send(Event::Run(Action::Fields, (self.links.selected)())),
        }
    }

    /// A row of the active tab, and whether it can be edited.
    fn field(&self, row: usize) -> Option<(Shown, bool)> {
        let detail = self.detail.borrow();
        let detail = detail.as_ref()?.borrow();
        Some((self.listed.borrow().get(row)?.clone(), detail.editable(self.chosen.get())))
    }

    fn with_tree<T>(&self, run: impl FnOnce(&mut Tree) -> T) -> Option<T> {
        let detail = self.detail.borrow();
        let mut detail = detail.as_ref()?.borrow_mut();
        detail.tree_mut().map(run)
    }

    fn toggle(&self, n: usize) {
        self.with_tree(|tree| tree.toggle(n));
        self.files.refresh();
    }

    fn open(&self, n: usize, open: bool) {
        if self.with_tree(|tree| tree.is_dir(n) && tree.is_open(n) != open) == Some(true) {
            self.with_tree(|tree| tree.open(n, open));
            self.fill(false);
        }
    }

    /// List the tree again. The selected node stays selected.
    fn fill(&self, from_start: bool) {
        let picked = self.files.picked().and_then(|row| self.node(row));
        let nodes = self.with_tree(|tree| tree.visible()).unwrap_or_default();
        let picked = picked.filter(|_| !from_start).and_then(|n| nodes.iter().position(|m| *m as usize == n));
        let (count, top) = (nodes.len(), (!from_start).then(|| self.files.top()));
        self.nodes.replace(nodes);
        self.files.show(count, picked, top);
    }

    pub fn set(&self, detail: Option<Shared>) {
        self.detail.replace(detail);
        self.filter.setStringValue(&ns(""));
        self.fill(true);
        self.changed();
        self.layout();
    }

    fn update_peers(&self) {
        let peers = self.detail.borrow().as_ref().map_or(vec![], |d| d.borrow().peers.clone());
        if *self.active.borrow() == peers {
            return;
        }
        let picked = self.peers.picked();
        let old = self.active.replace(peers);
        let (count, now) = {
            let peers = self.active.borrow();
            (peers.len(), picked.and_then(|row| old.get(row)?.find(&peers)))
        };
        if (old.len(), picked) == (count, now) {
            self.peers.refresh();
        } else {
            self.peers.show(count, now, Some(self.peers.top()));
        }
    }

    fn update_fields(&self) {
        self.update_peers();
        let rows = self.detail.borrow().as_ref().map_or(vec![], |d| {
            let d = d.borrow();
            d.fields(d.tab(self.chosen.get()))
        });
        if *self.listed.borrow() != rows {
            let count = rows.len();
            let same_keys = self.listed.borrow().iter().map(|r| &r.name).eq(rows.iter().map(|r| &r.name));
            self.listed.replace(rows);
            if same_keys {
                self.fields.refresh();
            } else {
                self.fields.show(count, None, None);
            }
        }
    }

    pub fn changed(&self) {
        self.update_fields();
        let moved = {
            let shared = self.detail.borrow();
            let detail = shared.as_ref().map(|d| d.borrow());
            set_text(&self.note, detail.as_ref().map_or("Nothing selected", |d| d.note(self.chosen.get())));
            let tabs = detail.as_ref().map(|d| d.tabs().map(|(tab, _)| tab).collect::<Vec<_>>());
            tabs.is_some_and(|tabs| tabs != *self.shown.borrow())
        };
        // The files can have arrived.
        if self.with_tree(|tree| tree.visible()).unwrap_or_default() != *self.nodes.borrow() {
            self.fill(false);
        }
        self.files.refresh();
        if moved {
            self.layout();
        }
    }

    pub fn download(&self) {
        self.files.refresh();
        if self
            .detail
            .borrow()
            .as_ref()
            .is_some_and(|d| matches!(d.borrow().tab(self.chosen.get()), Tab::Details | Tab::Peers))
        {
            self.update_fields();
        }
    }

    fn layout(&self) {
        self.update_fields();
        // Showing a tab can move the focus and with it the selection, which reads the detail again.
        let (tab, tabs, fields, tree, loading, folder) = {
            let detail = self.detail.borrow();
            let detail = detail.as_ref().map(|d| d.borrow());
            let is = |test: fn(&Detail) -> bool| detail.as_ref().is_some_and(|d| test(d));
            if let Some(d) = &detail {
                set_text(&self.note, d.note(self.chosen.get()));
            }
            (
                detail.as_ref().map(|d| d.tab(self.chosen.get())),
                detail.as_ref().map_or(vec![], |d| d.tabs().collect()),
                is(|d| !d.metadata.is_empty()),
                is(|d| d.tree().is_some()),
                is(|d| d.loading()),
                is(|d| d.is_folder()),
            )
        };
        let files = tab == Some(Tab::Files);
        let (tree, loading) = (files && tree, files && loading);
        // SAFETY: the animation has no sender.
        unsafe {
            if loading {
                self.spinner.startAnimation(None);
            } else {
                self.spinner.stopAnimation(None);
            }
        }
        self.spinner.setHidden(!loading);
        let ids: Vec<Tab> = tabs.iter().map(|(tab, _)| *tab).collect();
        if *self.shown.borrow() != ids {
            self.tabs.setSegmentCount(tabs.len() as NSInteger);
            for (i, (_, name)) in tabs.iter().enumerate() {
                self.tabs.setLabel_forSegment(&ns(name), i as NSInteger);
            }
            self.shown.replace(ids);
        }
        if let Some(at) = tabs.iter().position(|(own, _)| Some(*own) == tab) {
            self.tabs.setSelectedSegment(at as NSInteger);
        }
        self.tabs.setHidden(tab.is_none());
        self.filter.setHidden(!(tree && folder));
        (self.fit_filter)();
        let fields = matches!(tab, Some(Tab::Details | Tab::Related)) || (tab == Some(Tab::Metadata) && fields);
        self.files.frame.setHidden(!tree);
        self.fields.frame.setHidden(!fields);
        let peers = tab == Some(Tab::Peers);
        self.peers.frame.setHidden(!peers);
        self.message.setHidden(tree || fields || peers);
        if tree {
            self.files.refresh();
        }
    }
}

fn file_cell(tree: &Tree, n: usize, col: usize) -> Cell {
    match col {
        0 => {
            let mut leads = vec![];
            if tree.is_dir(0) {
                leads.push(Lead::Gap(f64::from(tree.depth(n).min(24)) * STEP));
                leads.push(if tree.is_dir(n) { Lead::Arrow(tree.is_open(n)) } else { Lead::Gap(18.) });
                leads.push(Lead::Check(tree.check(n)));
            }
            leads.push(Lead::Icon(icon(tree.is_dir(n))));
            Cell { leads, ..Cell::text(tree.name(n)) }
        }
        1 => Cell { right: true, ..Cell::text(tree.size(n)) },
        2 => Cell { bar: tree.bar(n), ..Default::default() },
        _ => Cell::text(tree.priority(n)),
    }
}
