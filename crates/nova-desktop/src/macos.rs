//! The front end for macOS, made of AppKit's own controls.
mod columns;
mod create;
mod form;
mod history;
mod kit;
mod pane;
mod preview;
mod rows;
mod shell;
mod table;

use crate::controller::{page_form, with_values, Bus, Controller, Event, Field, Opened, Pages, Ui};
use crate::detail::Shared;
use crate::paging::UNREAD;
use crate::rows::{same_at, Rows};
use crate::shield::{Motion, Shields};
use crate::view::*;
use form::{add_fields, dress, Form, Typed};
use kit::*;
use objc2::rc::{Retained, Weak};
use objc2::runtime::ProtocolObject;
use objc2::MainThreadOnly;
use objc2_app_kit::*;
use objc2_foundation::*;
use shell::{post, Dialog, Menus, Note, ASIDE, CANCEL, MOVED, NEWS, OK, PRESSED};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{atomic::Ordering, Arc},
};
use table::{Cell as Shows, Hooks, Key, Lead, Look, Table, LIST, SIDE};

type Sidebar = Vec<(Item, String)>;
type DownloadOptions = Rc<RefCell<Vec<(Action, String)>>>;

const PANE_HEIGHT: f64 = 236.;
const LIST_HEIGHT: f64 = 100.;

fn button(bus: &Bus, action: Action, row: Option<usize>, primary: bool) -> Retained<Push> {
    let bus = bus.clone();
    Push::new(action.label(), primary, move || bus.send(Event::Run(action, row)))
}

/// Offer actions for a row, with the other download folders and your indexes in submenus.
fn row_menu(
    actions: &[Action],
    options: &[(Action, String)],
    add: &[(Action, String)],
    run: impl Fn(Action) + Clone + 'static,
) -> Retained<NSMenu> {
    let all = menu("");
    let append = |parent: &NSMenu, action, label: &str| {
        let run = run.clone();
        // The check mark of the current priority has its own place in a menu.
        let (label, on) = label.strip_prefix('✓').map_or((label, false), |rest| (rest, true));
        let item = item(label.trim_start(), move || run(action));
        item.setState(if on { NSControlStateValueOn } else { NSControlStateValueOff });
        parent.addItem(&item);
    };
    let submenu = |options: &[(Action, String)]| {
        let Some((first, _)) = options.first() else { return };
        let sub = menu("");
        for (target, name) in options {
            append(&sub, *target, name);
        }
        let item = item(first.label(), || ());
        item.setSubmenu(Some(&sub));
        all.addItem(&item);
    };
    let ends = |a: &Action| matches!(a, Action::Remove | Action::DeleteTransfer | Action::Unfollow);
    for &action in actions {
        if ends(&action) {
            submenu(add);
            all.addItem(&NSMenuItem::separatorItem(main()));
        }
        if let Some(options) = action.priorities() {
            submenu(&options);
            continue;
        }
        append(&all, action, action.label());
        if action == Action::Download {
            submenu(options);
        }
    }
    if !actions.iter().any(ends) {
        submenu(add);
    }
    all
}

fn add_button(bus: &Bus, choices: &[Action], primary: bool) -> Retained<Push> {
    let below = Rc::new(RefCell::new(Weak::<Push>::default()));
    let (bus, choices, own) = (bus.clone(), choices.to_vec(), below.clone());
    let button = Push::new(Action::Add.label(), primary, move || {
        let Some(button) = own.borrow().load() else { return };
        let menu = menu("");
        for &action in &choices {
            let bus = bus.clone();
            menu.addItem(&item(action.label(), move || bus.send(Event::Run(action, None))));
        }
        drop_menu(&menu, &button);
    });
    below.replace(Weak::from_retained(&button));
    button
}

/// What the cells of the list show.
#[derive(Default)]
struct Shown {
    columns: RefCell<Vec<crate::columns::Header>>,
    transfers_paused: Cell<bool>,
    rows: RefCell<Rows>,
    catalog: RefCell<Option<Arc<Catalog>>>,
    transfers: Cell<bool>,
    progress: Cell<bool>,
    icons: Cell<bool>,
    /// Whether it lists files, which open instead of downloading.
    files: Cell<bool>,
}

impl Shown {
    /// None if the row is not there, or still being read.
    fn row(&self, i: Option<usize>) -> Option<Arc<Row>> {
        self.rows.borrow().arc(i?).cloned()
    }

    fn cell(&self, i: usize, col: usize) -> Shows {
        let Some(row) = self.row(Some(i)) else {
            // It takes long to read.
            return if col == 0 { Shows::text(UNREAD) } else { Shows::default() };
        };
        let Some(col) = self.columns.borrow().get(col).map(|h| h.slot) else { return Shows::default() };
        if col == PROGRESS && self.progress.get() {
            return Shows { bar: row.progress_bar(), ..Default::default() };
        }
        let mut cell = Shows::text(row.cell(col));
        if col > 0 {
            cell.right = col == 2 && (self.files.get() || self.transfers.get());
            return cell;
        }
        if self.progress.get() {
            cell.leads.push(match row.download_state() {
                Some(DownloadState::InProgress | DownloadState::Moving) => Lead::Sign("↓", GREEN),
                Some(DownloadState::Complete) => Lead::Sign("✓", GREEN),
                None => Lead::Gap(22.),
            });
        }
        // A row without a name is still being read.
        if self.icons.get() && !row.cells[0].is_empty() {
            cell.leads.push(Lead::Icon(match row.kind {
                Kind::Index => "list.bullet",
                Kind::Peer => "person",
                kind => pane::icon(kind == Kind::Folder),
            }));
        }
        cell
    }
}

/// The form of the page on the screen.
struct PageForm {
    page: Page,
    panel: Retained<NSStackView>,
    keys: Option<Rc<create::Keys>>,
    form: Rc<Form>,
}

impl PageForm {
    /// The values are those of the form it replaces.
    fn new(bus: &Bus, page: &Page, catalog: &Catalog, values: &[String]) -> Option<Self> {
        let (fields, ok) = page_form(page)?;
        let panel = column(9.);
        let shown = with_values(&fields, values);
        let creating = *page == Page::Create;
        width(&panel, if creating { 724. } else { 544. });
        let mut data = add_fields(&panel, &shown, || ());
        let keys = creating.then(|| create::Keys::new(&panel, bus, catalog, values));
        if let Some(keys) = keys.clone() {
            data.read.push(Box::new(move || keys.value()));
        }
        let form = Rc::new(data);
        let (bus, own, typed) = (bus.clone(), page.clone(), form.clone());
        let submit = Push::new(ok, true, move || bus.send(Event::Submit(own.clone(), typed.values().into())));
        submit.setKeyEquivalent(&ns("\r"));
        panel.addArrangedSubview(&submit);
        Some(Self { page: page.clone(), panel, keys, form })
    }
}

/// Everything in the window.
struct Mac {
    window: Retained<NSWindow>,
    _closer: Retained<shell::Closer>,
    menus: Menus,
    bus: Bus,
    nav: Table,
    pages: Rc<RefCell<Sidebar>>,
    /// Whether each page in the sidebar needs a key.
    marks: Rc<RefCell<Vec<bool>>>,
    motion: Rc<RefCell<Motion>>,
    moving: Timer,
    /// The sidebar and what is right of it.
    root: Retained<NSSplitView>,
    sidebar: Retained<Area>,
    title: Retained<NSTextField>,
    subtitle: Retained<NSTextField>,
    tools: Retained<NSStackView>,
    /// Works on the selected row.
    download: Retained<Push>,
    search: Retained<NSSearchField>,
    _typed: Retained<Typed>,
    /// The search box with its button.
    searching: Retained<NSStackView>,
    /// Text that waits to be searched for.
    typing: Rc<Timer>,
    /// The last query that was sent or shown.
    asked: Rc<RefCell<String>>,
    list: Rc<Table>,
    shown: Rc<Shown>,
    /// The list, or what is shown instead of it, above the pane.
    split: Retained<NSSplitView>,
    body: Retained<Area>,
    pane: Rc<pane::Pane>,
    preview: Rc<preview::Preview>,
    pane_height: Cell<f64>,
    /// Buttons for the selected row, on pages without the pane.
    selection: Retained<NSStackView>,
    foot: Retained<NSStackView>,
    offered: RefCell<(Option<usize>, Vec<Action>)>,
    form: RefCell<Option<PageForm>>,
    empty: Retained<NSStackView>,
    empty_icon: Retained<NSImageView>,
    empty_title: Retained<NSTextField>,
    empty_hint: Retained<NSTextField>,
    empty_actions: Retained<NSStackView>,
    download_options: DownloadOptions,
    range: Retained<NSTextField>,
    peers: Retained<NSButton>,
    status: Retained<NSTextField>,
    previous: RefCell<Option<Location>>,
    ended: Cell<bool>,
}

fn sidebar(
    bus: &Bus,
    shown: &Rc<Shown>,
    pages: &Rc<RefCell<Sidebar>>,
    marks: &Rc<RefCell<Vec<bool>>>,
    motion: &Rc<RefCell<Motion>>,
) -> Table {
    let page = |pages: &Rc<RefCell<Sidebar>>| {
        let pages = pages.clone();
        move |row: usize| pages.borrow().get(row).and_then(|(item, _)| item.page().cloned())
    };
    let (items, marks, motion) = (pages.clone(), marks.clone(), motion.clone());
    let (can_pick, of_menu, again, open) = (page(pages), page(pages), page(pages), page(pages));
    let (menu_bus, again_bus, open_bus, shown) = (bus.clone(), bus.clone(), bus.clone(), shown.clone());
    let hooks = Hooks {
        cell: Box::new(move |row, _| {
            let items = items.borrow();
            let Some((item, name)) = items.get(row) else { return Shows::default() };
            let icon = match item {
                Item::Page(Page::Library) => "folder",
                Item::Page(Page::Transfers) => "arrow.down.circle",
                Item::Page(Page::Peers) => "network",
                Item::Page(Page::Index(_)) => "list.bullet",
                Item::Page(Page::Create) => "plus",
                Item::Page(Page::Follow) => "link",
                Item::Caption => return Shows { muted: true, leads: vec![Lead::Gap(5.)], ..Shows::text(name) },
            };
            let locked = marks.borrow().get(row).copied().unwrap_or_default();
            let shield = match item {
                Item::Page(Page::Index(id)) => motion.borrow().get(id),
                _ => None,
            };
            let icon = if locked { Lead::Locked(icon) } else { Lead::Icon(icon) };
            Shows { leads: vec![Lead::Gap(8.), icon], tail: shield, ..Shows::text(name) }
        }),
        can_pick: Box::new(move |row| can_pick(row).is_some()),
        again: Box::new(move |row| again(row).into_iter().for_each(|p| again_bus.send(Event::Go(p)))),
        open: Box::new(move |row| open(row).into_iter().for_each(|p| open_bus.send(Event::Go(p)))),
        menu: Box::new(move |row| {
            let page = of_menu(row)?;
            let catalog = shown.catalog.borrow().clone()?;
            let actions = catalog.page_actions(&page, shown.transfers_paused.get());
            let (add, bus) = (catalog.add_page_options(&page), menu_bus.clone());
            (!actions.is_empty())
                .then(|| row_menu(actions, &[], &add, move |action| bus.send(Event::OnPage(page.clone(), action))))
        }),
        ..Default::default()
    };
    Table::new(&[("", 180.)], SIDE, hooks)
}

/// Selecting a page shows it. With the arrow keys, the keyboard stays in the sidebar.
fn connect_sidebar(nav: &Table, bus: &Bus, pages: &Rc<RefCell<Sidebar>>) {
    let (view, bus, pages) = (Weak::from_retained(&nav.view), bus.clone(), pages.clone());
    nav.hook(|hooks| {
        hooks.pick = Box::new(move |row| {
            let page = row.and_then(|row| pages.borrow().get(row)?.0.page().cloned());
            let (Some(page), Some(view)) = (page, view.load()) else { return };
            bus.send(if view.is_typing() { Event::Browse(page) } else { Event::Go(page) });
        });
    });
}

fn connect_list(list: &Rc<Table>, bus: &Bus, shown: &Rc<Shown>, options: &DownloadOptions) {
    let run = |bus: &Bus| {
        let bus = bus.clone();
        move |action, row| bus.send(Event::Run(action, Some(row)))
    };
    let (weak, options) = (Rc::downgrade(list), options.clone());
    let menu_list = weak.clone();
    let [cells, tones, opens, menus, seen] = [(); 5].map(|_| shown.clone());
    let [open, key] = [(); 2].map(|_| run(bus));
    let [picked, menu_bus, seen_bus, headers] = [(); 4].map(|_| bus.clone());
    list.hook(move |hooks| {
        hooks.cell = Box::new(move |row, col| cells.cell(row, col));
        hooks.tone = Box::new(move |row| tones.row(Some(row)).map_or(Tone::Plain, |r| r.tone()));
        hooks.pick = Box::new(move |row| picked.send(Event::Select(row)));
        hooks.header = Box::new(move |column| headers.send(Event::Sort(column)));
        hooks.open = Box::new(move |i| {
            if let Some(action) = opens.row(Some(i)).and_then(|r| r.activation(opens.files.get())) {
                open(action, i);
            }
        });
        hooks.key = Box::new(move |what, i| {
            if !matches!(what, Key::Delete) {
                return false;
            }
            key(Action::Remove, i);
            true
        });
        hooks.menu = Box::new(move |i| {
            let Some(row) = menus.row(Some(i)) else {
                return menus.files.get().then(|| columns::menu(&menu_bus, menu("")));
            };
            let selected = TransferSelection::native(menu_list.upgrade()?.selection());
            let actions = selected.menu(&menus.rows.borrow(), i, &row.actions);
            let catalog = menus.catalog.borrow().clone();
            let add = row.file.as_ref().zip(catalog).map_or(vec![], |(hit, c)| c.add_options(hit));
            if !menus.files.get() && actions.is_empty() && add.is_empty() {
                return None;
            }
            let (bus, rows, key) = (menu_bus.clone(), menus.clone(), row.key());
            let menu = row_menu(&actions, &options.borrow(), &add, move |action| {
                // A refresh can move or remove the row while the menu is open.
                let at = rows.rows.borrow().position(&key);
                if let Some(at) = at {
                    bus.send(Event::Run(action, Some(at)));
                }
            });
            Some(if menus.files.get() { columns::menu(&menu_bus, menu) } else { menu })
        });
        hooks.seen = Box::new(move |range| {
            let Some(list) = weak.upgrade() else { return };
            let changed = seen.rows.borrow_mut().reach(range, list.picked(), &seen_bus);
            if changed {
                list.refresh();
            }
        });
    });
}

fn split(vertical: bool, parts: [&NSView; 2]) -> Retained<NSSplitView> {
    let split = NSSplitView::new(main());
    split.setVertical(vertical);
    split.setDividerStyle(NSSplitViewDividerStyle::Thin);
    split.setTranslatesAutoresizingMaskIntoConstraints(false);
    for part in parts {
        part.setTranslatesAutoresizingMaskIntoConstraints(false);
        split.addArrangedSubview(part);
    }
    split
}

impl Mac {
    fn new(app: &NSApplication, bus: Bus) -> Self {
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        // SAFETY: a new window, which is not freed when it closes.
        let window = unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(main()),
                rect(0., 0., 1100., 710.),
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window
        };
        window.setTitle(&ns("Nova"));
        let closer = shell::Closer::new(&window, || App::with(|app| app.ui.hide()));
        let menus = Menus::install(app);

        let (shown, pages, marks) = (Rc::<Shown>::default(), Rc::default(), Rc::default());
        let motion = Rc::default();
        let nav = sidebar(&bus, &shown, &pages, &marks, &motion);
        connect_sidebar(&nav, &bus, &pages);
        let side = Area::new(Some(LIGHT), None);
        inside(&side, &nav.frame, [8., 6., 6., 6.]);

        let title = heading("All files");
        let subtitle = label("Opening library…", SMALL, MUTED);
        let tools = line(7.);
        let download = Push::new(Action::Download.label(), false, || {
            App::with(|app| app.bus.send(Event::Run(Action::Download, app.ui.list.picked())))
        });
        download.setEnabled(false);
        download.setHidden(true);
        let header = line(8.);
        for view in [&*title as &NSView, &spring(), &download, &tools] {
            header.addArrangedSubview(view);
        }
        height(&header, 28.);

        let search = NSSearchField::new(main());
        dress(&search);
        search.setPlaceholderString(Some(&ns("Search files   ·   tags:live   rating>=8   sort:rating-desc")));
        let (typing, asked) = (Rc::<Timer>::default(), Rc::<RefCell<String>>::default());
        let (wait, last, channel) = (typing.clone(), asked.clone(), bus.clone());
        let typed = Typed::search(&search, move |query| {
            // The field also reports Enter, after which nothing is new.
            if *last.borrow() == query && !wait.stop() {
                return;
            }
            let (last, channel) = (last.clone(), channel.clone());
            wait.set(0.18, false, move || {
                last.borrow_mut().clone_from(&query);
                channel.send(Event::Search(query.clone()));
            });
        });
        let (entry, wait, last, channel) = (search.clone(), typing.clone(), asked.clone(), bus.clone());
        let advanced = Push::new(Action::AdvancedSearch.label(), false, move || {
            // Whatever was typed last may still wait.
            if wait.stop() {
                let query = entry.stringValue().to_string();
                last.borrow_mut().clone_from(&query);
                channel.send(Event::Search(query));
            }
            channel.send(Event::Run(Action::AdvancedSearch, None));
        });
        let searching = line(6.);
        searching.addArrangedSubview(&search);
        searching.addArrangedSubview(&advanced);

        let list = Rc::new(Table::new(&[], Look { grow: 0, ..LIST }, Hooks::default()));
        let download_options = DownloadOptions::default();
        connect_list(&list, &bus, &shown, &download_options);

        let empty = column(9.);
        empty.setAlignment(NSLayoutAttribute::CenterX);
        let empty_icon = NSImageView::new(main());
        let empty_title = label("", 16., INK);
        let empty_hint = label("", TEXT, MUTED);
        let empty_actions = line(8.);
        for view in [&*empty_icon as &NSView, &empty_title, &empty_hint, &empty_actions] {
            empty.addArrangedSubview(view);
        }
        let body = Area::new(Some(PAGE), None);
        inside(&body, &list.frame, [0.; 4]);
        list.frame.setBorderType(NSBorderType::LineBorder);
        body.addSubview(&empty);
        empty.centerXAnchor().constraintEqualToAnchor(&body.centerXAnchor()).setActive(true);
        empty.centerYAnchor().constraintEqualToAnchor(&body.centerYAnchor()).setActive(true);
        body.heightAnchor().constraintGreaterThanOrEqualToConstant(LIST_HEIGHT).setActive(true);

        let rows = list.clone();
        let pane = pane::Pane::new(pane::Links {
            bus: bus.clone(),
            options: download_options.clone(),
            selected: Box::new(move || rows.picked()),
        });
        let both = split(false, [&body, &pane.panel]);
        // The list takes the room when the window grows.
        both.setHoldingPriority_forSubviewAtIndex(260., 1);

        let (foot, selection) = (line(6.), line(6.));
        foot.addArrangedSubview(&selection);
        foot.addArrangedSubview(&spring());
        height(&foot, 28.);

        let content = column(6.);
        let top = column(1.);
        add_wide(&top, &header);
        add_wide(&top, &subtitle);
        for view in [&*top as &NSView, &searching, &both, &foot] {
            add_wide(&content, view);
        }
        let right = Area::new(Some(PAGE), None);
        inside(&right, &content, [12., 14., 8., 14.]);
        let root = split(true, [&side, &right]);
        root.setHoldingPriority_forSubviewAtIndex(260., 0);
        let [low, high] = [crate::layout::NARROWEST, crate::layout::WIDEST].map(f64::from);
        side.widthAnchor().constraintGreaterThanOrEqualToConstant(low).setActive(true);
        side.widthAnchor().constraintLessThanOrEqualToConstant(high).setActive(true);
        let least = right.widthAnchor().constraintGreaterThanOrEqualToConstant(crate::layout::CONTENT.into());
        least.setActive(true);
        let preview = preview::Preview::new(&root, least);

        let status = label("Opening library…", SMALL, MUTED);
        let range = label("", SMALL, MUTED);
        let channel = bus.clone();
        // SAFETY: the target is set right after this.
        let peers = unsafe { NSButton::buttonWithTitle_target_action(&ns("Discovering peers…"), None, None, main()) };
        on(&peers, move || channel.send(Event::Go(Page::Peers)));
        peers.setBordered(false);
        peers.setFont(Some(&font(SMALL)));
        peers.setContentTintColor(Some(&color(GREEN)));
        let foot_line = line(10.);
        foot_line.setEdgeInsets(NSEdgeInsets { top: 0., left: 12., bottom: 0., right: 12. });
        for view in [&*status as &NSView, &spring(), &range, &peers] {
            foot_line.addArrangedSubview(view);
        }
        height(&foot_line, 26.);
        let rule = Area::new(Some(LINE), None);
        height(&rule, 1.);
        let all = column(0.);
        for view in [&*preview.split as &NSView, &rule, &foot_line] {
            add_wide(&all, view);
        }
        let back = Area::new(Some(LIGHT), None);
        inside(&back, &all, [0.; 4]);
        window.setContentView(Some(&back));
        window.setContentMinSize(NSSize::new(960., 565.));
        window.setContentSize(NSSize::new(1100., 710.));
        window.center();
        let mac = Self {
            window,
            _closer: closer,
            menus,
            bus,
            nav,
            pages,
            marks,
            motion,
            moving: Timer::default(),
            root,
            sidebar: side,
            title,
            subtitle,
            tools,
            download,
            search,
            _typed: typed,
            searching,
            typing,
            asked,
            list,
            shown,
            split: both,
            body,
            pane,
            preview,
            pane_height: Cell::new(PANE_HEIGHT),
            selection,
            foot,
            offered: RefCell::default(),
            form: RefCell::default(),
            empty,
            empty_icon,
            empty_title,
            empty_hint,
            empty_actions,
            download_options,
            range,
            peers,
            status,
            previous: RefCell::default(),
            ended: Cell::new(false),
        };
        mac.place_pane();
        mac
    }

    fn set_sidebar(&self, width: i32) {
        self.window.layoutIfNeeded();
        self.root.setPosition_ofDividerAtIndex(width.into(), 0);
    }

    fn sidebar_width(&self) -> i32 {
        self.sidebar.frame().size.width.round() as i32
    }

    /// Give the pane the height it had.
    fn place_pane(&self) {
        self.window.layoutIfNeeded();
        let room = self.split.bounds().size.height - self.split.dividerThickness();
        let most = (room - LIST_HEIGHT).max(pane::LOWER);
        self.split.setPosition_ofDividerAtIndex(room - self.pane_height.get().clamp(pane::LOWER, most), 0);
    }

    fn show_pane(&self, show: bool) {
        let panel = &self.pane.panel;
        if panel.isHidden() != show {
            return;
        }
        if !show {
            self.pane_height.set(panel.frame().size.height);
        }
        panel.setHidden(!show);
        if show {
            self.place_pane();
        }
    }

    fn present(&self) {
        let app = NSApplication::sharedApplication(main());
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        self.window.deminiaturize(None);
        // A dialog stays in front of the window.
        if let Some(dialog) = app.modalWindow() {
            self.window.orderFront(None);
            dialog.makeKeyAndOrderFront(None);
        } else {
            self.window.makeKeyAndOrderFront(None);
        }
        // Newer systems leave it to the program in front to give way, which does not work from the menu bar.
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        self.menus.allow_hide(true);
    }

    /// Keep running with only the icon in the menu bar.
    fn hide(&self) {
        if shell::is_asking() {
            return;
        }
        if self.window.styleMask().contains(NSWindowStyleMask::FullScreen) {
            self.window.toggleFullScreen(None);
            let leave = Rc::new(Timer::default());
            let own = leave.clone();
            leave.set(1., false, move || {
                let _ = &own;
                App::with(|app| app.ui.hide());
            });
            return;
        }
        // A video must not go on out of sight.
        self.preview.close();
        self.window.orderOut(None);
        NSApplication::sharedApplication(main()).setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        self.menus.allow_hide(false);
    }

    fn focus_search(&self) {
        if !self.searching.isHidden() && !shell::is_asking() {
            // SAFETY: the message has no sender.
            unsafe { self.search.selectText(None) };
        }
    }

    fn show_query(&self, query: &str) {
        self.typing.stop();
        self.asked.replace(query.into());
        set_text(&self.search, query);
    }

    /// Offer what can be done with the selected row.
    fn offer(&self) {
        let index = self.list.picked();
        let row = self.shown.row(index).unwrap_or_default();
        let now = (index, row.actions.clone());
        if self.offered.replace(now.clone()) == now {
            return;
        }
        let ready = row.actions.contains(&Action::Download);
        if !ready && has_focus(&self.download) {
            focus(&self.list.view);
        }
        self.download.setEnabled(ready);
        clear(&self.selection);
        clear(&self.pane.buttons);
        let buttons = if self.foot.isHidden() { &self.pane.buttons } else { &self.selection };
        for action in row.bar() {
            buttons.addArrangedSubview(&button(&self.bus, action, index, action == Action::FollowRow));
        }
    }

    /// Show the form of a page. The same page keeps what was typed.
    fn show_form(&self, page: &Page, catalog: &Catalog) {
        let mut values = zeroize::Zeroizing::new(vec![]);
        if let Some(form) = self.form.borrow().as_ref().filter(|form| form.page == *page) {
            if form.keys.as_ref().is_none_or(|keys| keys.options == crate::controller::create::options(catalog)) {
                return;
            }
            *values = form.form.values();
        }
        if let Some(old) = self.form.take() {
            if has_focus(&old.panel) {
                focus(&self.nav.view);
            }
            old.panel.removeFromSuperview();
        }
        if let Some(form) = PageForm::new(&self.bus, page, catalog, &values) {
            self.body.addSubview(&form.panel);
            let (panel, body) = (&form.panel, &self.body);
            panel.topAnchor().constraintEqualToAnchor_constant(&body.topAnchor(), 8.).setActive(true);
            panel.leadingAnchor().constraintEqualToAnchor(&body.leadingAnchor()).setActive(true);
            self.form.replace(Some(form));
        }
    }

    fn move_shields(&self) {
        self.motion.borrow_mut().step();
        self.nav.refresh();
        if !self.motion.borrow().is_moving() {
            self.moving.stop();
        }
    }

    fn draw_sidebar(&self, s: &Screen) {
        let navigation = s.catalog.navigation();
        let page = navigation.iter().position(|(item, _)| item.page() == Some(&s.location.page));
        let marks: Vec<_> =
            navigation.iter().map(|(item, _)| item.page().is_some_and(|p| s.catalog.is_locked(p))).collect();
        let rebuild = *self.pages.borrow() != navigation || *self.marks.borrow() != marks;
        if !rebuild && self.nav.picked() == page {
            return;
        }
        let count = navigation.len();
        self.pages.replace(navigation);
        self.marks.replace(marks);
        self.nav.show(count, page, Some(self.nav.top()));
        if let Some(row) = page.filter(|_| rebuild) {
            self.nav.view.scrollRowToVisible(row as NSInteger);
        }
    }

    fn draw_buttons(&self, s: &Screen, start: bool) {
        clear(&self.tools);
        clear(&self.empty_actions);
        self.download.setHidden(!s.buttons.contains(&Action::Download));
        self.download.set_primary(s.primary() == Some(Action::Download));
        for &action in &s.buttons {
            if action == Action::Download || (action == Action::Clear && s.rows.is_empty()) {
                continue;
            }
            let primary = s.primary() == Some(action);
            let tool = match action {
                Action::Add => add_button(&self.bus, &s.adding, primary),
                _ => button(&self.bus, action, None, primary),
            };
            tool.setEnabled(s.is_enabled(action));
            if start { &self.empty_actions } else { &self.tools }.addArrangedSubview(&tool);
        }
    }
}

impl Ui for Mac {
    fn edit_columns(&self, picker: crate::columns::Picker) -> Option<Vec<crate::columns::Column>> {
        columns::edit(picker)
    }
    fn transfer_selection(&self) -> Vec<usize> {
        self.list.selection()
    }
    fn add_signer(&self, key: crate::controller::create::Key) {
        if let Some(keys) = self.form.borrow().as_ref().and_then(|form| form.keys.clone()) {
            keys.add_signer(key);
        }
    }

    fn quit(&self) {
        self.ended.set(true);
    }

    fn transfers_paused(&self, paused: bool) {
        self.shown.transfers_paused.set(paused);
    }

    fn shields(&self, shields: &Shields) {
        let still = NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion();
        self.motion.borrow_mut().set(shields, still);
        self.nav.refresh();
        if self.motion.borrow().is_moving() {
            self.moving.set(f64::from(crate::shield::FRAME) / 1000., true, || App::with(|app| app.ui.move_shields()));
        }
    }

    fn draw(&self, s: &Screen) {
        let previous = self.previous.replace(Some(s.location.clone()));
        let keep = previous.as_ref().is_some_and(|p| p.same_list(&s.location));
        let transfers = s.location.page == Page::Transfers;
        let old = self.shown.rows.replace(s.rows.clone());
        let selected = self.list.picked().filter(|_| keep);
        let selected = if transfers {
            crate::graph::selection(&old, selected, &s.rows)
        } else {
            find_again(&old, selected, &s.rows)
        };
        let mut group = TransferSelection::native(self.list.selection());
        let selected = group.restore(&old, &s.rows, selected, keep && transfers);
        self.list.view.setAllowsMultipleSelection(transfers);
        // Keep the first row in view where it is, unless that is the first one of all.
        let top = if previous.as_ref() != Some(&s.location) || old.is_empty() || self.list.at_top() {
            None
        } else {
            find_again(&old, Some(self.list.top()), &s.rows)
        };
        self.draw_sidebar(s);
        self.menus.check(&s.location.page);
        set_text(&self.title, &s.title);
        set_text(&self.subtitle, &s.subtitle);
        let start = s.show_empty_state()
            && s.location.query.is_empty()
            && !matches!(s.location.page, Page::Index(_) | Page::Transfers);
        self.draw_buttons(s, start);
        self.searching.setHidden(!s.searchable() || start);
        if previous.as_ref().is_none_or(|p| {
            let typed = *self.asked.borrow() != self.search.stringValue().to_string();
            let cleared = !p.query.is_empty() && s.location.query.is_empty() && !typed;
            p.page != s.location.page || cleared
        }) {
            self.show_query(&s.location.query);
        }
        self.shown.catalog.replace(Some(s.catalog.clone()));
        self.download_options.replace(s.catalog.download_options());
        self.shown.transfers.set(transfers);
        self.shown.progress.set(s.has_progress());
        self.shown.icons.set(s.has_icons());
        if self.shown.files.replace(s.searchable()) != s.searchable() {
            let menu = s.searchable().then(|| columns::menu(&self.bus, menu("")));
            // SAFETY: the views retain the menu and all actions run on the main thread.
            unsafe {
                self.body.setMenu(menu.as_deref());
                self.empty.setMenu(menu.as_deref());
                self.list.view.setMenu(menu.as_deref());
                if let Some(header) = self.list.view.headerView() {
                    header.setMenu(menu.as_deref());
                }
            }
        }
        if *self.shown.columns.borrow() != s.columns {
            let old = self.shown.columns.replace(s.columns.clone());
            let widths: Vec<_> = s.columns.iter().map(|h| f64::from(h.width(&s.location.page))).collect();
            self.list.cut_columns(s.columns.len());
            for (h, &width) in s.columns.iter().zip(&widths).skip(old.len()) {
                self.list.add_column(&h.title, width);
            }
            self.list.set_widths(&widths);
        }
        let headings: Vec<_> = s.columns.iter().map(|h| s.location.heading(h.slot, &h.title)).collect();
        self.list.title_columns(
            headings.iter().zip(&s.columns).map(|(title, h)| (title.as_str(), h.right(&s.location.page))),
        );
        self.list.show(s.rows.len(), selected, top);
        if transfers {
            self.list.restore_selection(&group.indices());
        }
        self.show_pane(s.pane());
        let moved = self.foot.isHidden() != s.pane();
        self.foot.setHidden(s.pane());
        if moved {
            // The buttons go elsewhere.
            self.offered.take();
        }
        self.offer();
        self.bus.send(Event::Select(self.list.picked()));
        self.show_form(&s.location.page, &s.catalog);
        let form = self.form.borrow().is_some();
        self.empty.setHidden(form || !s.show_empty_state());
        self.list.frame.setHidden(form || s.show_empty_state());
        set_text(&self.empty_title, s.empty.0);
        set_text(&self.empty_hint, s.empty.1);
        let icon = match s.location.page {
            Page::Transfers => "arrow.down.circle",
            Page::Peers => "network",
            _ if !s.location.query.is_empty() => "magnifyingglass",
            _ => "folder.badge.plus",
        };
        self.empty_icon.setImage(symbol(icon, 42., MUTED).as_deref());
        set_text(&self.range, &s.range());
    }

    fn focus_form(&self) {
        let first = self.form.borrow().as_ref().and_then(|form| form.form.first.clone());
        if let Some(first) = first {
            focus(&first);
        }
    }

    fn rows(&self, rows: &Rows) {
        let old = self.shown.rows.replace(rows.clone());
        self.list.refresh_where(|row| !same_at(&old, rows, row));
        if self.list.picked().is_some() {
            self.offer();
        }
    }

    fn searched(&self, query: &str) {
        self.show_query(query);
    }

    fn pick(&self, row: usize) {
        self.list.pick(row);
    }

    fn transfer(&self, index: usize, row: &Row) {
        let mut appeared = false;
        if let Some(shown) = self.shown.rows.borrow_mut().get_mut(index) {
            appeared = shown.chart.is_none() && row.chart.is_some();
            *shown = row.clone();
        }
        self.list.refresh();
        let transfers = self.previous.borrow().as_ref().is_some_and(|p| p.page == Page::Transfers);
        if transfers && appeared && self.list.picked().is_none() {
            self.list.pick(index);
        }
    }

    fn status(&self, text: &str, network: NetworkStatus) {
        set_text(&self.status, text);
        let online = network.online();
        self.peers.setTitle(&ns(&format!("●   {online}")));
        self.menus.tip(&network.tooltip());
    }

    fn wait(&self, work: &mut (dyn FnMut() + Send)) {
        let input = NSEventMask::LeftMouseDown
            | NSEventMask::RightMouseDown
            | NSEventMask::OtherMouseDown
            | NSEventMask::KeyDown
            | NSEventMask::ScrollWheel;
        std::thread::scope(|s| {
            let running = s.spawn(work);
            while !running.is_finished() {
                // The windows keep painting, but do not answer yet.
                pump(|event| !input.contains(NSEventMask(1 << event.r#type().0)));
            }
        });
    }

    fn preview(&self, session: Arc<crate::preview::Session>) {
        if let Err(error) = self.preview.open(session) {
            self.alert(Action::Preview.label(), &error);
        }
    }

    fn form(&self, title: &str, hint: &str, fields: &[Field], ok: &str) -> Option<Vec<String>> {
        if !self.window.isVisible() {
            self.present();
        }
        let dialog = Dialog::new(title, "Cancel", Some(ok), 18.);
        width(&dialog.content, if Field::is_search(fields) { 636. } else { 546. });
        if !hint.is_empty() {
            let text = paragraph(hint, 546., INK);
            text.setSelectable(true);
            add_wide(&dialog.content, &text);
        }
        let form = add_fields(&dialog.content, fields, || shell::finish(OK));
        if let Some(first) = &form.first {
            dialog.window.setInitialFirstResponder(Some(first));
            focus(first);
        }
        (dialog.run() == OK).then(|| form.values())
    }

    fn settings(&self, pages: &mut dyn Pages, section: usize) -> bool {
        if !self.window.isVisible() {
            self.present();
        }
        self.settings_loop(pages, section)
    }

    fn alert(&self, title: &str, message: &str) {
        if !self.window.isVisible() {
            self.present();
        }
        alert(title, message);
    }

    fn try_copy(&self, value: &str) -> bool {
        kit::try_copy(value)
    }

    fn detail(&self, detail: Option<&Shared>) {
        self.pane.set(detail.cloned());
    }

    fn detail_changed(&self) {
        self.pane.changed();
    }

    fn download_changed(&self) {
        self.pane.download();
    }

    fn files(&self, kind: Action) -> Vec<PathBuf> {
        let folder = matches!(kind, Action::AddFolder | Action::SetLocation);
        let panel = NSOpenPanel::openPanel(main());
        panel.setCanChooseDirectories(folder);
        panel.setCanChooseFiles(!folder);
        panel.setAllowsMultipleSelection(matches!(kind, Action::AddFiles | Action::Import));
        panel.setMessage(Some(&ns(kind.label())));
        panel.setPrompt(Some(&ns(if kind == Action::SetLocation { "Set location" } else { "Add" })));
        if kind == Action::Import {
            allow_types(&panel, "torrent");
        }
        if panel.runModal() != NSModalResponseOK {
            return vec![];
        }
        panel.URLs().iter().filter_map(|url| url.to_file_path()).collect()
    }

    fn key_file(&self, title: &str, save: Option<&str>) -> Option<PathBuf> {
        let panel: Retained<NSSavePanel> = match save {
            Some(name) => {
                let panel = NSSavePanel::savePanel(main());
                panel.setNameFieldStringValue(&ns(name));
                panel.setCanCreateDirectories(true);
                // The system adds this to a name without an ending, and asks before it replaces a file.
                allow_types(
                    &panel,
                    if name.ends_with(".torrent") {
                        "torrent"
                    } else if name == "nova.jsonld" {
                        "jsonld"
                    } else {
                        "json"
                    },
                );
                panel.setAllowsOtherFileTypes(true);
                panel
            }
            None => Retained::into_super(NSOpenPanel::openPanel(main())),
        };
        panel.setMessage(Some(&ns(title)));
        (panel.runModal() == NSModalResponseOK).then(|| panel.URL()?.to_file_path()).flatten()
    }
}

impl Mac {
    fn settings_loop(&self, pages: &mut dyn Pages, mut section: usize) -> bool {
        let (cancel, ok) = if pages.saves() { ("Cancel", Some(pages.ok())) } else { ("Close", None) };
        let dialog = Dialog::new(pages.title(), cancel, ok, 0.);
        if let Some(name) = pages.aside() {
            dialog.add_aside(name);
        }
        let names = pages.names();
        let single = names.len() == 1;
        let hooks = Hooks {
            cell: Box::new(move |row, _| Shows { leads: vec![Lead::Gap(8.)], ..Shows::text(names[row]) }),
            pick: Box::new(|_| shell::finish(MOVED)),
            ..Default::default()
        };
        let menu = Table::new(&[("", 158.)], SIDE, hooks);
        let view = Weak::from_retained(&menu.view);
        menu.hook(|hooks| {
            hooks.key = Box::new(move |key, _| {
                let accepts = key == Key::Enter;
                if let Some(view) = view.load().filter(|_| accepts) {
                    accept(&view);
                }
                accepts
            });
        });
        // Tabs only pass on what is chosen, so the menu works the same without being seen.
        let tabs = pages.tabs().then(|| {
            let tabs = NSSegmentedControl::new(main());
            tabs.setFont(Some(&font(TEXT)));
            tabs.setSegmentCount(names.len() as NSInteger);
            for (i, name) in names.iter().enumerate() {
                tabs.setLabel_forSegment(&ns(name), i as NSInteger);
                tabs.setWidth_forSegment(104., i as NSInteger);
            }
            tabs.setSelectedSegment(section as NSInteger);
            tabs
        });
        let side = Area::new(Some(LIGHT), None);
        if let Some(tabs) = &tabs {
            tabs.setTranslatesAutoresizingMaskIntoConstraints(false);
            side.addSubview(tabs);
            tabs.centerXAnchor().constraintEqualToAnchor(&side.centerXAnchor()).setActive(true);
            tabs.centerYAnchor().constraintEqualToAnchor(&side.centerYAnchor()).setActive(true);
            height(&side, 44.);
        } else {
            inside(&side, &menu.frame, [8., 6., 6., 6.]);
            width(&side, 170.);
        }
        let (area, right) = (column(9.), Area::new(None, None));
        inside(&right, &area, [f64::from(pages.margin()); 4]);
        let (w, h) = pages.size();
        let body = if tabs.is_some() { column(0.) } else { line(0.) };
        width(&body, w.into());
        height(&body, f64::from(h) - 52.);
        for view in [&side, &right].into_iter().skip(usize::from(single)) {
            view.setTranslatesAutoresizingMaskIntoConstraints(false);
            body.addArrangedSubview(view);
            if tabs.is_some() {
                view.widthAnchor().constraintEqualToAnchor(&body.widthAnchor()).setActive(true);
            } else {
                view.heightAnchor().constraintEqualToAnchor(&body.heightAnchor()).setActive(true);
            }
        }
        dialog.content.addArrangedSubview(&body);
        menu.show(names.len(), Some(section), None);
        let menu = Rc::new(menu);
        if let Some(tabs) = &tabs {
            let (own, list) = (Weak::from_retained(tabs), menu.clone());
            on(tabs, move || {
                if let Some(at) = own.load().and_then(|tabs| usize::try_from(tabs.selectedSegment()).ok()) {
                    list.show(names.len(), Some(at), Some(0));
                }
            });
        }
        let front: Retained<NSView> = match &tabs {
            Some(tabs) => Retained::into_super(Retained::into_super(tabs.clone())),
            None => Retained::into_super(Retained::into_super(Retained::into_super(menu.view.clone()))),
        };
        focus(&front);
        let section_of = || menu.picked().unwrap_or_default();
        // Selecting a section ends the dialog's wait, also when this does it.
        let choose = |section| {
            menu.show(names.len(), Some(section), Some(0));
            if let Some(tabs) = &tabs {
                tabs.setSelectedSegment(section as NSInteger);
            }
        };

        let news = pages.news();
        let timer = Timer::default();
        if let Some(news) = news.clone() {
            let window = dialog.window.clone();
            // It stays set until the window has taken it, as another one can be in front.
            timer.set(0.05, true, move || {
                let front = NSApplication::sharedApplication(main()).modalWindow();
                if news.load(Ordering::Acquire) && front.as_ref() == Some(&window) {
                    shell::finish(NEWS);
                }
            });
        }
        let run = |pages: &mut dyn Pages, pane: Option<&history::Pane>| loop {
            let response = dialog.run();
            if response != NEWS {
                break response;
            }
            if let Some(news) = &news {
                news.store(false, Ordering::Release);
            }
            pages.update();
            if let (Some(pane), [Field::History(view)]) = (pane, &pages.fields(section_of())[..]) {
                pane.set(view);
            }
        };
        let mut pane: Option<history::Pane> = None;
        loop {
            let choosing = has_focus(&front);
            let shows_history = if let [Field::History(view)] = &pages.fields(section)[..] {
                if let Some(pane) = &pane {
                    pane.set(view);
                } else {
                    clear(&area);
                    let new = history::Pane::new(&area, view, || shell::finish(PRESSED));
                    focus(if choosing { &front } else { new.first() });
                    pane = Some(new);
                }
                true
            } else {
                false
            };
            if let Some(shown) = pane.as_ref().filter(|_| shows_history) {
                match run(pages, Some(shown)) {
                    PRESSED => {
                        if let Some(told) = shown.take() {
                            pages.told(self, told);
                        }
                        continue;
                    }
                    OK => match pages.check(self) {
                        Ok(()) => return true,
                        Err(other) => choose(other),
                    },
                    MOVED => (),
                    _ => return false,
                }
                section = section_of();
                continue;
            }
            clear(&area);
            pane = None;
            let form = add_fields(&area, &pages.fields(section), || shell::finish(PRESSED));
            area.addArrangedSubview(&gap());
            let hint = pages.hint(section);
            if !hint.is_empty() {
                let sidebar = if single || tabs.is_some() { 0. } else { 170. };
                add_wide(&area, &paragraph(hint, f64::from(w) - sidebar - 32., MUTED));
            }
            focus(form.first.as_deref().filter(|_| !choosing).unwrap_or(&front));
            let response = run(pages, None);
            if response == CANCEL || !matches!(response, OK | PRESSED | MOVED | ASIDE) {
                return false;
            }
            let values = form.values();
            let pressed = pages.fields(section).iter().zip(&values).find_map(|(field, value)| field.pressed(value));
            let pressed = pressed.or_else(|| pages.aside().filter(|_| response == ASIDE).map(str::to_owned));
            pages.keep(section, values);
            match (response, pressed) {
                (PRESSED | ASIDE, Some(button)) => {
                    pages.press(self, section, &button);
                    if pages.done() {
                        return false;
                    }
                }
                (OK, _) => match pages.check(self) {
                    Ok(()) => return true,
                    Err(other) => {
                        section = other;
                        choose(section);
                    }
                },
                _ => section = section_of(),
            }
        }
    }
}

/// Only offer files with this ending.
fn allow_types(panel: &NSSavePanel, ending: &str) {
    // What replaces it needs a type that the system knows, which these are not.
    #[allow(deprecated)]
    panel.setAllowedFileTypes(Some(&NSArray::from_retained_slice(&[ns(ending)])));
}

fn alert(title: &str, message: &str) {
    let alert = NSAlert::new(main());
    alert.setMessageText(&ns(title));
    alert.setInformativeText(&ns(message));
    alert.addButtonWithTitle(&ns("Close"));
    alert.runModal();
}

/// What runs on the main thread.
struct App {
    ui: Mac,
    bus: Bus,
    controller: RefCell<Option<Controller>>,
    /// Actions need a page to work on, so they wait for the first one.
    early: RefCell<Vec<Event>>,
    loaded: Cell<bool>,
    /// Set while a note is handled. The others wait, also while it has a dialog open.
    busy: Cell<bool>,
    /// Whether the system waits for Nova to end.
    leaving: Cell<bool>,
    /// None until it is known whether to show the window.
    background: Cell<Option<bool>>,
    shown: Cell<bool>,
    failed: Cell<bool>,
    late: Timer,
    ticks: Timer,
    profile: Option<PathBuf>,
    saved_sidebar: Cell<i32>,
}

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

impl App {
    fn with(run: impl FnOnce(&App)) {
        if let Some(app) = APP.with_borrow(|app| app.clone()) {
            run(&app);
        }
    }

    fn command(&self, cmd: crate::menu::Command) {
        use crate::menu::Command;
        match cmd {
            Command::Hide => return self.ui.hide(),
            Command::Quit => (),
            _ => self.ui.present(),
        }
        if let Some(event) = cmd.event() {
            self.bus.send(event);
        }
    }

    /// Handle what other threads and the controls sent.
    fn drain(&self) {
        if self.busy.replace(true) {
            return;
        }
        let start = std::time::Instant::now();
        while !self.ui.ended.get() {
            // Many of them at once would hold up the keyboard.
            if start.elapsed().as_millis() > 12 {
                shell::call();
                break;
            }
            let Some(note) = shell::next() else { break };
            self.handle(note);
        }
        self.busy.set(false);
        if self.ui.ended.get() {
            self.end();
        }
    }

    fn handle(&self, note: Note) {
        match note {
            Note::Show => {
                self.shown.set(true);
                self.ui.present();
            }
            Note::Opened(result) => match *result {
                Ok(opened) => {
                    self.controller.replace(Some(Controller::new(self.bus.clone(), opened)));
                    self.show();
                    self.ticks.set(2., true, || {
                        App::with(|app| {
                            app.keep_sidebar();
                            if !app.busy.get() {
                                app.bus.send(Event::Tick);
                            }
                        });
                    });
                }
                Err(error) => {
                    self.failed.set(true);
                    self.ui.window.orderOut(None);
                    let app = NSApplication::sharedApplication(main());
                    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
                    #[allow(deprecated)]
                    app.activateIgnoringOtherApps(true);
                    alert("Could not start Nova", &error);
                    self.ui.quit();
                }
            },
            Note::Event(event) => self.handle_event(event),
        }
    }

    fn handle_event(&self, event: Event) {
        if matches!(event, Event::Select(_)) {
            self.ui.offer();
        }
        let quits = matches!(event, Event::Quit);
        match self.controller.borrow_mut().as_mut() {
            Some(controller) if self.loaded.get() || matches!(event, Event::Loaded(..) | Event::Quit) => {
                if !quits {
                    self.loaded.set(true);
                }
                controller.handle(event, &self.ui);
                if self.loaded.get() {
                    for event in self.early.take() {
                        controller.handle(event, &self.ui);
                    }
                }
            }
            None if quits => self.ui.quit(),
            _ => self.early.borrow_mut().push(event),
        }
        // The user can say no.
        if quits && !self.ui.ended.get() && self.leaving.replace(false) {
            NSApplication::sharedApplication(main()).replyToApplicationShouldTerminate(false);
        }
    }

    fn end(&self) {
        self.ticks.stop();
        self.keep_sidebar();
        self.ui.preview.close();
        let app = NSApplication::sharedApplication(main());
        if self.leaving.get() {
            // The process ends in this call, so the library closes first.
            self.controller.take();
            app.replyToApplicationShouldTerminate(true);
        } else {
            app.stop(None);
            shell::nudge(&app);
        }
    }

    /// The system started Nova, and says why. A locked keystore can keep the profile waiting, and until then the window
    /// would only flash up.
    fn launch(&self, background: bool) {
        self.background.set(Some(background));
        if background && !self.shown.get() {
            NSApplication::sharedApplication(main()).setActivationPolicy(NSApplicationActivationPolicy::Accessory);
            self.ui.menus.allow_hide(false);
        }
        if self.controller.borrow().is_some() {
            self.show();
        } else {
            self.late.set(0.7, false, || {
                App::with(App::show);
            });
        }
    }

    /// Show the window once.
    fn show(&self) {
        let Some(background) = self.background.get() else { return };
        if !self.failed.get() && !self.shown.replace(true) && !background {
            self.ui.present();
        }
    }

    /// Keep the width of the sidebar between starts.
    fn keep_sidebar(&self) {
        let now = self.ui.sidebar_width();
        if let Some(profile) = self.profile.as_ref().filter(|_| self.shown.get() && now > 0) {
            if self.saved_sidebar.replace(now) != now {
                crate::layout::save(profile, now);
            }
        }
    }
}

pub fn run() {
    let profile = nova_core::data_dir();
    let link = crate::system::link();
    let message =
        if crate::system::in_background() { crate::system::BACKGROUND } else { link.as_deref().unwrap_or_default() };
    let first = match profile.as_ref().map(|dir| shell::Running::find(dir, message)) {
        Ok(None) => return,
        Ok(Some(first)) => Some(first),
        Err(_) => None,
    };
    let app = NSApplication::sharedApplication(main());
    // The colors are made for a light theme.
    // SAFETY: the name is a constant of AppKit.
    app.setAppearance(NSAppearance::appearanceNamed(unsafe { NSAppearanceNameAqua }).as_deref());
    if let Some(icon) = image(include_bytes!("../icons/nova.png")).filter(|_| !is_bundled()) {
        // SAFETY: the image is valid.
        unsafe { app.setApplicationIconImage(Some(&icon)) };
    }
    let delegate = shell::Delegate::new();
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    let bus = shell::bus();
    let ui = Mac::new(&app, bus.clone());
    let sidebar = profile.as_ref().map_or(crate::layout::SIDEBAR, |dir| crate::layout::load(dir));
    ui.set_sidebar(sidebar);
    if let Ok(dir) = &profile {
        ui.preview.keep(dir.clone());
    }
    let state = Rc::new(App {
        ui,
        bus: bus.clone(),
        controller: RefCell::default(),
        early: RefCell::default(),
        loaded: Cell::new(false),
        busy: Cell::new(false),
        leaving: Cell::new(false),
        background: Cell::new(None),
        shown: Cell::new(false),
        failed: Cell::new(false),
        late: Timer::default(),
        ticks: Timer::default(),
        profile: profile.as_ref().ok().cloned(),
        saved_sidebar: Cell::new(sidebar),
    });
    APP.set(Some(state));
    if let Some(first) = first {
        first.listen();
        crate::system::register();
    }
    if let Some(link) = link {
        bus.send(Event::Open(link));
    }
    let _awake = shell::stay_awake();
    std::thread::spawn(move || {
        post(Note::Opened(Box::new(profile.and_then(|dir| Opened::read(&bus, dir)))));
    });
    app.run();
    // Close the library before the process ends.
    App::with(|app| drop(app.controller.take()));
}

/// Whether this runs from an application bundle, which has its own icon.
fn is_bundled() -> bool {
    NSBundle::mainBundle().bundleIdentifier().is_some()
}
