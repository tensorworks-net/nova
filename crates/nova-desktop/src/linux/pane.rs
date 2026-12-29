use super::*;
use crate::detail::{ActivePeer, Check, Chosen, Tab, Tree, PEER_COLUMNS};
use crate::metadata::{Act, Shown, FIELD_COLUMNS};

/// Marks a directory whose rows are added when it opens.
const PENDING: u32 = u32::MAX;
const HEIGHT: i32 = 236;
/// The least height of the list and of the pane.
const WIDTHS: [i32; 4] = [270, 100, 178, 96];
const FIELD_WIDTHS: [i32; 2] = [190, 350];
const PEER_WIDTHS: [i32; 5] = [230, 130, 160, 110, 110];
const UPPER: i32 = 100;
const LOWER: i32 = 130;
const HEAD: i32 = 32;
const GAP: i32 = 4;

pub(super) fn icon(folder: bool) -> &'static str {
    if folder {
        "folder-symbolic"
    } else {
        "text-x-generic-symbolic"
    }
}

pub(super) struct Pane {
    pub split: gtk::Paned,
    panel: Panel,
    tabs: gtk::Notebook,
    filter: gtk::SearchEntry,
    body: gtk::Stack,
    tree: gtk::TreeView,
    fields: gtk::TreeView,
    peers: gtk::TreeView,
    note: gtk::Label,
    spinner: gtk::Spinner,
    detail: RefCell<Option<Shared>>,
    chosen: Cell<Chosen>,
    /// The tabs on screen.
    shown: RefCell<Vec<Tab>>,
    updating: Cell<bool>,
    /// Rows of the current tab.
    listed: RefCell<Vec<Shown>>,
    /// Rows of the Peers tab.
    active: RefCell<Vec<ActivePeer>>,
    /// The selected row of the list above.
    selected: Box<dyn Fn() -> Option<usize>>,
    preview: std::rc::Weak<super::preview::Preview>,
    tint: Tint,
}

fn node(model: &gtk::TreeModel, iter: &gtk::TreeIter) -> usize {
    model.value(iter, 0).get::<u32>().unwrap_or(PENDING) as usize
}

/// A table that only has text. The column `grow` gets the room that is left.
fn text_table(titles: &[&str], widths: &'static [i32], grow: usize) -> gtk::TreeView {
    let view = gtk::TreeView::new();
    view.set_enable_search(false);
    view.set_headers_clickable(false);
    for (i, title) in titles.iter().enumerate() {
        let col = gtk::TreeViewColumn::new();
        col.set_title(title);
        col.set_resizable(true);
        col.set_expand(i == grow);
        col.set_sizing(gtk::TreeViewColumnSizing::Fixed);
        col.set_fixed_width(widths[i]);
        col.set_min_width(76);
        let cell = gtk::CellRendererText::new();
        cell.set_foreground(Some("#253650"));
        cell.set_padding(5, 2);
        cell.set_ellipsize(gtk::pango::EllipsizeMode::End);
        cell.set_single_paragraph_mode(true);
        TreeViewColumnExt::pack_start(&col, &cell, true);
        TreeViewColumnExt::add_attribute(&col, &cell, "text", i as i32);
        view.append_column(&col);
    }
    keep_widths(&view, grow, || widths.to_vec());
    view
}

fn picked(view: &gtk::TreeView) -> Option<usize> {
    let (model, iter) = view.selection().selected()?;
    usize::try_from(model.path(&iter)?.indices().first().copied()?).ok()
}

/// Open the menu of a row, and copy the selected one with Ctrl+C.
fn connect_rows(
    view: &gtk::TreeView,
    menu_for: impl Fn(usize) -> Option<gtk::Menu> + 'static,
    copy: impl Fn(usize) + 'static,
) {
    let menu_for = Rc::new(menu_for);
    let open = menu_for.clone();
    view.connect_popup_menu(move |view| {
        picked(view).and_then(|row| open(row)).is_some_and(|menu| popup_at_row(view, &menu))
    });
    view.connect_button_press_event(move |view, event| {
        if event.button() != 3 || event.window() != view.bin_window() {
            return press_row(view, event, None);
        }
        let (x, y) = event.position();
        let Some(path) = view.path_at_pos(x as i32, y as i32).and_then(|hit| hit.0) else {
            return glib::Propagation::Proceed;
        };
        view.grab_focus();
        gtk::prelude::TreeViewExt::set_cursor(view, &path, None::<&gtk::TreeViewColumn>, false);
        if let Some(menu) = picked(view).and_then(|row| menu_for(row)) {
            menu.popup_at_pointer(Some(event));
        }
        glib::Propagation::Stop
    });
    view.connect_key_press_event(move |view, key| {
        let ctrl = key.state().contains(gdk::ModifierType::CONTROL_MASK);
        if !ctrl || key.keyval().to_lower() != gdk::keys::constants::c {
            return glib::Propagation::Proceed;
        }
        if let Some(row) = picked(view) {
            copy(row);
        }
        glib::Propagation::Stop
    });
}

impl Pane {
    pub fn new(
        bus: &Bus,
        list: &gtk::Stack,
        selected: impl Fn() -> Option<usize> + 'static,
        options: DownloadOptions,
        preview: &Rc<super::preview::Preview>,
    ) -> Rc<Self> {
        let split = gtk::Paned::new(Vertical);
        list.set_size_request(-1, UPPER);
        split.pack1(list, true, false);
        let panel = Panel::new(Vertical, 0);
        panel.set_widget_name("pane");
        panel.set_size_request(-1, LOWER);
        let head = gtk::Grid::new();
        head.set_widget_name("pane-head");
        head.set_column_spacing(GAP as u32);
        head.set_row_spacing(GAP as u32);
        // The pages are empty because the body below also shows notes.
        let tabs = gtk::Notebook::new();
        tabs.set_widget_name("pane-tabs");
        for (_, name) in Tab::ALL {
            tabs.append_page(&Panel::new(Horizontal, 0), Some(&gtk::Label::new(Some(name))));
        }
        tabs.set_valign(gtk::Align::End);
        let strip = Panel::new(Horizontal, 0);
        strip.set_hexpand(true);
        strip.set_height_request(HEAD);
        strip.pack_start(&tabs, false, false, 0);
        head.attach(&strip, 0, 0, 1, 1);
        let filter = gtk::SearchEntry::new();
        filter.set_placeholder_text(Some("Filter files"));
        filter.set_width_chars(20);
        filter.set_valign(gtk::Align::Center);
        head.attach(&filter, 1, 0, 1, 1);

        let tree = gtk::TreeView::new();
        tree.set_enable_search(false);
        tree.set_headers_clickable(false);
        let tint = Tint::watch(&tree);
        let body = gtk::Stack::new();
        let frame = Panel::new(Vertical, 0);
        frame.set_widget_name("pane-body");
        frame.pack_start(&body, true, true, 0);
        let files = scroll(&tree);
        files.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        body.add_named(&files, "files");
        let fields = text_table(&FIELD_COLUMNS, &FIELD_WIDTHS, 1);
        body.add_named(&scroll(&fields), "metadata");
        let peers = text_table(&PEER_COLUMNS, &PEER_WIDTHS, 0);
        // Without a model GTK shows no headers.
        peers.set_model(Some(&gtk::ListStore::new(&[String::static_type(); PEER_COLUMNS.len()])));
        let list = scroll(&peers);
        list.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        body.add_named(&list, "peers");
        let note = label("", "muted");
        note.set_xalign(0.5);
        let message = Panel::new(Horizontal, 8);
        message.set_halign(gtk::Align::Center);
        message.set_valign(gtk::Align::Center);
        let spinner = gtk::Spinner::new();
        spinner.set_size_request(20, 20);
        message.pack_start(&spinner, false, false, 0);
        message.pack_start(&note, false, false, 0);
        body.add_named(&message, "note");
        // The head is drawn over the frame, so the selected tab covers the frame's edge.
        let stack = gtk::Overlay::new();
        frame.set_margin_top(HEAD - 1);
        stack.add(&frame);
        head.set_valign(gtk::Align::Start);
        stack.add_overlay(&head);
        // Measure the pane itself. The overlay can be wider than the space
        // available to it.
        let (entry, content) = (filter.clone(), body.clone());
        stack.connect_size_allocate(move |stack, area| {
            // The inset on the second row must not change the threshold for moving back.
            let field = entry.preferred_width().1 - entry.margin_start() - entry.margin_end();
            let needed = strip.preferred_width().1 + field + GAP;
            let below = WidgetExt::is_visible(&entry) && needed > area.width();
            let first = strip.preferred_height().1;
            let height = entry.preferred_height().1;
            let (top, extra) = if below { (first, GAP + height) } else { (first.max(height), 0) };
            if frame.margin_top() == top - 1 && content.margin_top() == extra {
                return;
            }
            if below != (head.cell_top_attach(&entry) == 1) {
                // Keep the same entry and parent to preserve focus and the query.
                head.set_cell_top_attach(&entry, i32::from(below));
                head.set_cell_left_attach(&entry, i32::from(!below));
                head.set_cell_width(&entry, if below { 2 } else { 1 });
                let inset = if below { GAP + 1 } else { 0 };
                entry.set_margin_start(inset);
                entry.set_margin_end(inset);
            }
            frame.set_margin_top(top - 1);
            content.set_margin_top(extra);
            // GTK ignores resize requests made during size allocation.
            let stack = stack.clone();
            glib::idle_add_local_once(move || stack.queue_resize());
        });
        panel.pack_start(&stack, true, true, 0);
        split.pack2(&panel, false, false);
        panel.show_all();
        panel.set_no_show_all(true);
        panel.hide();

        // The pane keeps the height it was dragged to. A smaller window only squeezes it for a while.
        let wanted = Rc::new(Cell::new(HEIGHT));
        let placed = Rc::new(Cell::new(0));
        let (height, seen) = (wanted.clone(), placed.clone());
        split.connect_position_notify(move |split| {
            let all = split.allocated_height();
            if all == seen.get() {
                height.set(all - split.position());
            }
        });
        let lower = panel.clone();
        split.connect_size_allocate(move |split, area| {
            let all = area.height();
            if WidgetExt::is_visible(&lower) && all > 300 && placed.get() != all {
                placed.set(0);
                let (split, wanted, placed) = (split.clone(), wanted.clone(), placed.clone());
                glib::idle_add_local_once(move || {
                    split.set_position((all - wanted.get()).clamp(UPPER, all - LOWER - 8));
                    placed.set(all);
                });
            }
        });
        let pane = Rc::new(Self {
            split,
            panel,
            tabs,
            filter,
            body,
            tree,
            fields,
            peers,
            note,
            spinner,
            detail: RefCell::default(),
            chosen: Cell::default(),
            shown: RefCell::default(),
            updating: Cell::new(false),
            listed: RefCell::default(),
            active: RefCell::default(),
            selected: Box::new(selected),
            preview: Rc::downgrade(preview),
            tint,
        });
        pane.columns();
        pane.connect(bus, options);
        pane.connect_fields(bus);
        pane.connect_peers();
        pane.changed();
        pane.layout();
        pane
    }

    /// Read cells from the shared tree, so changes only need a repaint.
    fn columns(self: &Rc<Self>) {
        for (i, title) in ["Name", "Size", "Progress", "Priority"].into_iter().enumerate() {
            let col = gtk::TreeViewColumn::new();
            col.set_title(title);
            col.set_resizable(true);
            col.set_expand(i == 0);
            col.set_sizing(gtk::TreeViewColumnSizing::Fixed);
            col.set_fixed_width(WIDTHS[i]);
            col.set_min_width(76);
            if i == 0 {
                let check = gtk::CellRendererToggle::new();
                check.set_padding(3, 0);
                self.cell(&col, &check, false, |cell, tree, n| {
                    cell.set_visible(tree.is_dir(0));
                    let state = tree.check(n);
                    cell.set_active(state == Check::On);
                    cell.set_inconsistent(state == Check::Mixed);
                });
                let kind = gtk::CellRendererPixbuf::new();
                kind.set_fixed_size(22, -1);
                self.cell(&col, &kind, false, |cell, tree, n| cell.set_icon_name(Some(icon(tree.is_dir(n)))));
            }
            if i == 2 {
                let progress = bar::Bar::new();
                self.cell(&col, &progress, true, |cell, tree, n| cell.set(tree.bar(n)));
                self.tree.append_column(&col);
                continue;
            }
            let cell = gtk::CellRendererText::new();
            cell.set_foreground(Some("#253650"));
            cell.set_padding(5, 2);
            cell.set_ellipsize(gtk::pango::EllipsizeMode::End);
            cell.set_single_paragraph_mode(true);
            self.cell(&col, &cell, true, move |cell, tree, n| match i {
                0 => cell.set_text(Some(tree.name(n))),
                1 => cell.set_text(Some(&tree.size(n))),
                _ => cell.set_text(Some(tree.priority(n))),
            });
            align(&col, if i == 1 { 1. } else { 0. });
            self.tree.append_column(&col);
        }
        keep_widths(&self.tree, 0, || WIDTHS.to_vec());
    }

    fn cell<C: IsA<gtk::CellRenderer> + Clone>(
        self: &Rc<Self>,
        col: &gtk::TreeViewColumn,
        cell: &C,
        expand: bool,
        fill: impl Fn(&C, &Tree, usize) + 'static,
    ) {
        TreeViewColumnExt::pack_start(col, cell, expand);
        let weak = Rc::downgrade(self);
        let own = cell.clone();
        TreeViewColumnExt::set_cell_data_func(
            col,
            cell,
            Some(Box::new(move |_, _, model, iter| {
                let Some(pane) = weak.upgrade() else { return };
                let detail = pane.detail.borrow();
                let Some(detail) = detail.as_ref().map(|d| d.borrow()) else { return };
                let n = node(model, iter);
                if let Some(tree) = detail.tree().filter(|_| n != PENDING as usize) {
                    own.set_cell_background({
                        let tone = if tree.state(n).is_some() { Tone::Green } else { Tone::Plain };
                        pane.tint.color(tone, model, iter).as_deref()
                    });
                    fill(&own, tree, n);
                }
            })),
        );
    }

    fn connect(self: &Rc<Self>, bus: &Bus, options: DownloadOptions) {
        let weak = Rc::downgrade(self);
        self.tabs.connect_switch_page(move |_, _, page| {
            if let Some(pane) = weak.upgrade().filter(|p| !p.updating.get()) {
                if let Some(detail) = &*pane.detail.borrow() {
                    pane.chosen.set(pane.chosen.get().choose(&detail.borrow(), Tab::ALL[page as usize].0));
                }
                pane.layout();
            }
        });
        self.filter.connect_stop_search(|entry| entry.set_text(""));
        let weak = Rc::downgrade(self);
        self.filter.connect_search_changed(move |entry| {
            let Some(pane) = weak.upgrade().filter(|p| !p.updating.get()) else { return };
            pane.with_tree(|tree| tree.filter(&entry.text()));
            pane.fill();
        });
        let weak = Rc::downgrade(self);
        self.tree.connect_test_expand_row(move |_, iter, _| {
            if let Some(pane) = weak.upgrade() {
                pane.open(iter);
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(self);
        self.tree.connect_row_expanded(move |view, iter, _| {
            let (Some(pane), Some(model)) = (weak.upgrade(), view.model()) else { return };
            // Open directories below this one again.
            let mut row = model.iter_children(Some(iter));
            while let Some(child) = row {
                let n = node(&model, &child);
                let open = pane.with_tree(|tree| n != PENDING as usize && tree.is_open(n) && tree.depth(n) < 64);
                if open == Some(true) {
                    if let Some(path) = model.path(&child) {
                        view.expand_row(&path, false);
                    }
                }
                row = model.iter_next(&child).then_some(child);
            }
        });
        let weak = Rc::downgrade(self);
        self.tree.connect_row_collapsed(move |view, iter, _| {
            let (Some(pane), Some(model)) = (weak.upgrade(), view.model()) else { return };
            let n = node(&model, iter);
            pane.with_tree(|tree| tree.open(n, false));
        });
        let run = {
            let weak = Rc::downgrade(self);
            let bus = bus.clone();
            move |n: usize, action: Action| {
                let id = weak.upgrade().and_then(|p| p.detail.borrow().as_ref().map(|d| d.borrow().id));
                if let Some(id) = id {
                    bus.send(Event::Node(id, n, action));
                }
            }
        };
        let weak = Rc::downgrade(self);
        let reveal = run.clone();
        self.tree.connect_row_activated(move |view, path, _| {
            let (Some(pane), Some(model)) = (weak.upgrade(), view.model()) else { return };
            let Some(n) = model.iter(path).map(|iter| node(&model, &iter)) else { return };
            if pane.with_tree(|tree| tree.is_dir(n)) == Some(true) {
                if view.row_expanded(path) {
                    view.collapse_row(path);
                } else {
                    view.expand_row(path, false);
                }
            } else {
                reveal(n, Action::Reveal);
            }
        });
        let weak = Rc::downgrade(self);
        self.tree.selection().connect_changed(move |selection| {
            let Some(pane) = weak.upgrade() else { return };
            pane.mark();
            let n = selection.selected().map(|(model, iter)| node(&model, &iter)).filter(|n| *n != PENDING as usize);
            let path = n.and_then(|n| pane.with_tree(|t| (!t.is_dir(n)).then(|| t.paths(n).pop())));
            if let (Some(path), Some(preview)) = (path.flatten().flatten(), pane.preview.upgrade()) {
                preview.expect(path.rsplit('/').next().unwrap());
            }
        });
        let weak = Rc::downgrade(self);
        let menu_for = Rc::new(move |n: usize| {
            let pane = weak.upgrade()?;
            let actions = pane.with_tree(|tree| tree.actions(n)).unwrap_or_default();
            let id = pane.detail.borrow().as_ref().map(|d| d.borrow().id);
            let (weak, run) = (weak.clone(), run.clone());
            let add = pane.detail.borrow().as_ref().map(|d| d.borrow().add_options(n)).unwrap_or_default();
            Some(row_menu(&actions, &options.borrow(), &add, move |action| {
                // Another entry may be shown by now.
                let shown = weak.upgrade().and_then(|p| p.detail.borrow().as_ref().map(|d| d.borrow().id));
                if shown == id {
                    run(n, action);
                }
            }))
        });
        let open = menu_for.clone();
        self.tree.connect_popup_menu(move |view| {
            let n = view.selection().selected().map(|(model, iter)| node(&model, &iter));
            n.and_then(|n| open(n)).is_some_and(|menu| popup_at_row(view, &menu))
        });
        let weak = Rc::downgrade(self);
        self.tree.connect_button_press_event(move |view, event| {
            if event.button() != 3 || event.window() != view.bin_window() {
                let check = view.columns().first().and_then(|col| CellLayoutExt::cells(col).into_iter().next());
                let toggle = |path: &gtk::TreePath| {
                    let Some((pane, model)) = weak.upgrade().zip(view.model()) else { return };
                    if let Some(iter) = model.iter(path) {
                        pane.toggle(node(&model, &iter));
                    }
                };
                return press_row(view, event, check.map(|check| (check, &toggle as _)));
            }
            let (x, y) = event.position();
            let row = view.path_at_pos(x as i32, y as i32).and_then(|hit| hit.0);
            let (Some(path), Some(model)) = (row, view.model()) else { return glib::Propagation::Proceed };
            view.grab_focus();
            gtk::prelude::TreeViewExt::set_cursor(view, &path, None::<&gtk::TreeViewColumn>, false);
            if let Some(menu) = model.iter(&path).and_then(|iter| menu_for(node(&model, &iter))) {
                menu.popup_at_pointer(Some(event));
            }
            glib::Propagation::Stop
        });
        let weak = Rc::downgrade(self);
        self.tree.connect_key_press_event(move |view, key| {
            use gdk::keys::constants as key;
            let (Some(pane), Some((model, iter))) = (weak.upgrade(), view.selection().selected()) else {
                return glib::Propagation::Proceed;
            };
            let Some(path) = model.path(&iter) else { return glib::Propagation::Proceed };
            match key.keyval() {
                key::space => pane.toggle(node(&model, &iter)),
                key::Right => _ = view.expand_row(&path, false),
                key::Left => _ = view.collapse_row(&path),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
    }

    /// The table of the metadata tab.
    fn connect_fields(self: &Rc<Self>, bus: &Bus) {
        let run = {
            let (weak, bus) = (Rc::downgrade(self), bus.clone());
            move |shown: &Shown, act: Act| match act {
                Act::Open => bus.send(Event::Open(shown.link().unwrap_or_default().into())),
                Act::Copy => gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).set_text(&shown.value),
                Act::Relationship(id) => bus.send(shown.relationship(id)),
                Act::FullMetadata(id) => bus.send(Event::CopyMetadata(id, crate::metadata::Export::Full)),
                Act::CopyUrl => gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).set_text(&shown.urls.join("\n")),
                Act::Search => bus.send(Event::SearchValue(shown.query.clone().unwrap_or_default())),
                Act::Edit => {
                    if let Some(pane) = weak.upgrade() {
                        bus.send(Event::Run(Action::Fields, (pane.selected)()));
                    }
                }
            }
        };
        let (weak, start) = (Rc::downgrade(self), run.clone());
        self.fields.connect_row_activated(move |_, path, _| {
            let row = path.indices().first().and_then(|i| usize::try_from(*i).ok());
            let Some((shown, own)) = weak.upgrade().zip(row).and_then(|(pane, row)| pane.field(row)) else { return };
            start(&shown, shown.main(own));
        });
        let menu_for = {
            let (weak, run) = (Rc::downgrade(self), run.clone());
            move |row: usize| {
                let pane = weak.upgrade()?;
                let (shown, own) = pane.field(row)?;
                let id = pane.detail.borrow().as_ref()?.borrow().id;
                let menu = gtk::Menu::new();
                for act in shown.acts(own, id) {
                    let item = gtk::MenuItem::with_label(act.label());
                    let (run, shown) = (run.clone(), shown.clone());
                    item.connect_activate(move |_| run(&shown, act));
                    menu.append(&item);
                }
                menu.show_all();
                Some(menu)
            }
        };
        let weak = Rc::downgrade(self);
        connect_rows(&self.fields, menu_for, move |row| {
            if let Some((shown, _)) = weak.upgrade().and_then(|pane| pane.field(row)) {
                run(&shown, Act::Copy);
            }
        });
    }

    fn connect_peers(self: &Rc<Self>) {
        let peer = {
            let weak = Rc::downgrade(self);
            move |row: usize| weak.upgrade()?.active.borrow().get(row).cloned()
        };
        let copy = |peer: &ActivePeer| gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).set_text(&peer.copy);
        let picked = peer.clone();
        let menu_for = move |row| {
            let peer = picked(row)?;
            let menu = gtk::Menu::new();
            let item = gtk::MenuItem::with_label(Action::Copy.label());
            item.connect_activate(move |_| copy(&peer));
            menu.append(&item);
            menu.show_all();
            Some(menu)
        };
        connect_rows(&self.peers, menu_for, move |row| _ = peer(row).as_ref().map(copy));
    }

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

    /// A selected row that is downloaded is green, as in the list.
    fn mark(&self) {
        let n = self.tree.selection().selected().map(|(model, iter)| node(&model, &iter));
        let saved = n
            .filter(|n| *n != PENDING as usize)
            .and_then(|n| self.with_tree(|tree| tree.state(n).is_some()))
            .unwrap_or_default();
        let style = self.tree.style_context();
        if saved {
            style.add_class("download-selected");
        } else {
            style.remove_class("download-selected");
        }
    }

    fn toggle(&self, n: usize) {
        self.with_tree(|tree| tree.toggle(n));
        self.tree.queue_draw();
    }

    fn store(&self) -> Option<gtk::TreeStore> {
        self.tree.model()?.downcast().ok()
    }

    /// Add the rows of a directory the first time it opens.
    fn open(&self, iter: &gtk::TreeIter) {
        let Some(store) = self.store() else { return };
        let n = node(store.upcast_ref(), iter);
        let children = self.with_tree(|tree| {
            tree.open(n, true);
            tree.children(n).map(|c| (c, tree.is_dir(c))).collect::<Vec<_>>()
        });
        let Some(pending) = store.iter_children(Some(iter)) else { return };
        if node(store.upcast_ref(), &pending) != PENDING as usize {
            return;
        }
        // GTK walks past all rows before a new one, so they are added from the last to the first.
        for (child, dir) in children.unwrap_or_default().into_iter().rev() {
            let row = store.insert_with_values(Some(iter), Some(0), &[(0, &(child as u32))]);
            if dir {
                store.insert_with_values(Some(&row), None, &[(0, &PENDING)]);
            }
        }
        store.remove(&pending);
    }

    fn fill(&self) {
        let store = gtk::TreeStore::new(&[u32::static_type()]);
        let some = self.with_tree(|tree| tree.children(0).next().is_some());
        if let Some(some) = some {
            let root = store.insert_with_values(None, None, &[(0, &0u32)]);
            if some {
                store.insert_with_values(Some(&root), None, &[(0, &PENDING)]);
            }
        }
        self.tree.set_model(Some(&store));
        if self.with_tree(|tree| tree.is_open(0)) == Some(true) {
            self.tree.expand_row(&gtk::TreePath::from_indicesv(&[0]), false);
        }
        if some.is_some() {
            let first = gtk::TreePath::from_indicesv(&[0]);
            self.tree.scroll_to_cell(Some(&first), None::<&gtk::TreeViewColumn>, true, 0., 0.);
        }
    }

    pub fn show(&self, visible: bool) {
        self.panel.set_visible(visible);
    }

    pub fn set(&self, detail: Option<Shared>) {
        self.detail.replace(detail);
        self.updating.set(true);
        self.filter.set_text("");
        self.updating.set(false);
        self.fill();
        self.changed();
        self.layout();
    }

    fn update_peers(&self) {
        let peers = self.detail.borrow().as_ref().map_or(vec![], |d| d.borrow().peers.clone());
        if *self.active.borrow() == peers {
            return;
        }
        let picked = picked(&self.peers);
        let old = self.active.replace(peers);
        let peers = self.active.borrow();
        let now = picked.and_then(|row| old.get(row)?.find(&peers));
        let store = self.peers.model().and_then(|m| m.downcast::<gtk::ListStore>().ok());
        let store = store.filter(|_| old.len() == peers.len()).unwrap_or_else(|| {
            let store = gtk::ListStore::new(&[String::static_type(); PEER_COLUMNS.len()]);
            peers.iter().for_each(|_| _ = store.append());
            self.peers.set_model(Some(&store));
            store
        });
        for (i, peer) in peers.iter().enumerate() {
            let Some(iter) = store.iter_nth_child(None, i as i32) else { continue };
            for (col, cell) in peer.cells.iter().enumerate() {
                store.set_value(&iter, col as u32, &cell.to_value());
            }
        }
        let selection = self.peers.selection();
        match now {
            Some(row) => selection.select_path(&gtk::TreePath::from_indicesv(&[row as i32])),
            None => selection.unselect_all(),
        }
    }

    fn update_fields(&self) {
        self.update_peers();
        let rows = self.detail.borrow().as_ref().map_or(vec![], |d| {
            let d = d.borrow();
            d.fields(d.tab(self.chosen.get()))
        });
        if *self.listed.borrow() != rows {
            // Update transfer values in place so progress changes keep the user's selection.
            if let Some(store) = self.fields.model().and_then(|m| m.downcast::<gtk::ListStore>().ok()) {
                let old = self.listed.borrow();
                if old.iter().map(|r| &r.name).eq(rows.iter().map(|r| &r.name)) {
                    for (i, row) in rows.iter().enumerate().filter(|(i, r)| old[*i] != **r) {
                        if let Some(iter) = store.iter_nth_child(None, i as i32) {
                            store.set(&iter, &[(1, &row.line())]);
                        }
                    }
                    drop(old);
                    self.listed.replace(rows);
                    return;
                }
            }
            let store = gtk::ListStore::new(&[String::static_type(); FIELD_COLUMNS.len()]);
            for row in &rows {
                store.insert_with_values(None, &[(0, &row.name), (1, &row.line())]);
            }
            self.fields.set_model(Some(&store));
            self.listed.replace(rows);
        }
    }

    pub fn changed(&self) {
        self.update_fields();
        let shared = self.detail.borrow();
        let detail = shared.as_ref().map(|d| d.borrow());
        self.note.set_text(detail.as_ref().map_or("Nothing selected", |d| d.note(self.chosen.get())));
        let moved =
            detail.as_ref().is_some_and(|d| d.tabs().map(|(tab, _)| tab).ne(self.shown.borrow().iter().copied()));
        drop(detail);
        drop(shared);
        self.mark();
        self.tree.queue_draw();
        if moved {
            self.layout();
        }
    }

    pub fn download(&self) {
        self.tree.queue_draw();
        if let Some(detail) = self.detail.borrow().as_ref() {
            let d = detail.borrow();
            if matches!(d.tab(self.chosen.get()), Tab::Details | Tab::Peers) {
                self.update_fields();
            }
        }
    }

    fn layout(&self) {
        self.update_fields();
        // Showing a page can move the focus and with it the selection, which reads the detail again.
        let (tab, tabs, fields, tree, loading, folder) = {
            let detail = self.detail.borrow();
            let detail = detail.as_ref().map(|d| d.borrow());
            let is = |test: fn(&crate::detail::Detail) -> bool| detail.as_ref().is_some_and(|d| test(d));
            if let Some(d) = &detail {
                self.note.set_text(d.note(self.chosen.get()));
            }
            (
                detail.as_ref().map(|d| d.tab(self.chosen.get())),
                detail.as_ref().map_or(vec![], |d| d.tabs().map(|(tab, _)| tab).collect()),
                is(|d| !d.metadata.is_empty()),
                is(|d| d.tree().is_some()),
                is(|d| d.loading()),
                is(|d| d.is_folder()),
            )
        };
        let files = tab == Some(Tab::Files);
        let (tree, loading) = (files && tree, files && loading);
        self.spinner.set_active(loading);
        self.spinner.set_visible(loading);
        self.updating.set(true);
        // A hidden page cannot become current, and hiding the current one switches to another.
        let pages = || {
            Tab::ALL.iter().enumerate().filter_map(|(i, (tab, _))| Some((*tab, self.tabs.nth_page(Some(i as u32))?)))
        };
        pages().filter(|(tab, _)| tabs.contains(tab)).for_each(|(_, page)| page.show());
        self.tabs.set_current_page(Some(tab.unwrap_or_default() as u32));
        pages().filter(|(tab, _)| !tabs.contains(tab)).for_each(|(_, page)| page.hide());
        let style = self.tabs.style_context();
        if tabs.contains(&Tab::Files) {
            style.remove_class("single");
        } else {
            style.add_class("single");
        }
        self.shown.replace(tabs);
        self.updating.set(false);
        WidgetExt::set_visible(&self.tabs, tab.is_some());
        WidgetExt::set_visible(&self.filter, tree && folder);
        self.body.set_visible_child_name(match tab {
            Some(Tab::Details | Tab::Related) => "metadata",
            Some(Tab::Peers) => "peers",
            Some(Tab::Metadata) if fields => "metadata",
            Some(Tab::Files) if tree => "files",
            _ => "note",
        });
    }
}

/// Run on the same GTK thread as the other native widget checks.
#[cfg(test)]
pub(super) fn check_files() {
    use crate::detail::{Detail, Files};
    use nova_core::{FileEntry, Hit};
    // Apply the app theme before GTK measures the tabs for the first time.
    let css = gtk::CssProvider::new();
    css.load_from_data(include_bytes!("../linux.css")).unwrap();
    let screen = gdk::Screen::default().unwrap();
    gtk::StyleContext::add_provider_for_screen(&screen, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    let bus = Bus(Arc::new(|_| {}));
    let preview = super::preview::Preview::new(&gtk::Paned::new(Horizontal), &Panel::new(Vertical, 0));
    let pane = Pane::new(&bus, &gtk::Stack::new(), || None, Default::default(), &preview);
    pane.split.set_widget_name("nova");
    let window = gtk::OffscreenWindow::new();
    window.set_default_size(800, 440);
    window.add(&pane.split);
    window.show_all();
    pane.show(true);
    let hit = Hit {
        file: FileEntry { name: "one.bin".into(), size: 4 << 20, ..Default::default() },
        index_id: "one".into(),
        index_name: "Test".into(),
        version: None,
    };
    let fields = Detail::entry_fields(&hit, None, None);
    let mut detail = Detail::new(1, Some(hit), fields, Files::None);
    let mut row = Row {
        job: Some(1),
        actions: vec![Action::Pause, Action::Priority(Priority::Normal)],
        chart: Some(Arc::new(nova_core::BlockMap::folder(1, 4 << 20, 1 << 20))),
        ..Default::default()
    };
    row.cells[PROGRESS] = "25%".into();
    detail.follow(&row);
    detail.own = true;
    let selected = Shared::new(detail.into());
    pane.set(Some(selected.clone()));
    while gtk::events_pending() {
        gtk::main_iteration_do(false);
    }
    assert_eq!(pane.body.visible_child_name().as_deref(), Some("files"));
    assert!(!WidgetExt::is_visible(&pane.filter));
    assert_eq!(pane.tree.columns().len(), 4);
    assert_eq!(pane.with_tree(|tree| tree.bar(0).map(|b| b.percent)), Some(Some(Percent::whole(25))));
    pane.tabs.set_current_page(Some(Tab::Related as u32));
    assert_eq!(pane.body.visible_child_name().as_deref(), Some("metadata"));
    assert_eq!(pane.field(0).unwrap().0.name, "Links");
    selected.borrow_mut().related = vec![Shown::field("→ author", "Mara")];
    pane.changed();
    assert_eq!(pane.field(0), Some((Shown::field("→ author", "Mara"), false)));
    pane.tabs.set_current_page(Some(Tab::Details as u32));
    assert_eq!(pane.fields.columns().len(), 2);
    assert_eq!(pane.field(0), Some((Shown::field("Name", "one.bin"), false)));
    row.facts = vec![["Status".into(), "Downloading".into()]];
    selected.borrow_mut().follow(&row);
    pane.download();
    pane.fields.selection().select_path(&gtk::TreePath::from_indicesv(&[0]));
    row.facts[0][1] = "Complete".into();
    selected.borrow_mut().follow(&row);
    pane.download();
    assert!(pane.fields.selection().selected().is_some());
    assert_eq!(pane.field(0).unwrap().0.value, "Complete");
    pane.tabs.set_current_page(Some(Tab::Peers as u32));
    assert_eq!(pane.body.visible_child_name().as_deref(), Some("peers"));
    let titles: Vec<_> = pane.peers.columns().iter().map(|c| c.title().unwrap().to_string()).collect();
    assert_eq!(titles, PEER_COLUMNS);
    let count = || pane.peers.model().unwrap().iter_n_children(None);
    assert_eq!(count(), 0, "a model without rows keeps the headers");
    let peer = |id: &str, speed: &str| ActivePeer {
        cells: ["10.0.0.2:41000", "Nova", id, speed, "0 B/s"].map(String::from),
        copy: id.into(),
    };
    selected.borrow_mut().peers = vec![peer("b", "3.0 MiB/s")];
    pane.download();
    assert_eq!(count(), 1);
    pane.peers.selection().select_path(&gtk::TreePath::from_indicesv(&[0]));
    // The selection stays with its peer when others come, and goes when it leaves.
    selected.borrow_mut().peers = vec![peer("a", "1.0 MiB/s"), peer("b", "2.0 MiB/s")];
    pane.download();
    assert_eq!((count(), picked(&pane.peers)), (2, Some(1)));
    let speed = |row| {
        let model = pane.peers.model().unwrap();
        model.value(&model.iter_nth_child(None, row).unwrap(), 3).get::<String>().unwrap()
    };
    assert_eq!([speed(0), speed(1)], ["1.0 MiB/s", "2.0 MiB/s"]);
    selected.borrow_mut().peers.pop();
    pane.download();
    assert_eq!((count(), picked(&pane.peers)), (1, None));
    selected.borrow_mut().peers.clear();
    pane.download();
    assert_eq!(count(), 0);
    pane.tabs.set_current_page(Some(Tab::Files as u32));
    assert_eq!(pane.body.visible_child_name().as_deref(), Some("files"));
    assert!(window.pixbuf().is_some());
    check_filter_layout(&pane, &window, &selected);
    window.hide();
    gtk::StyleContext::remove_provider_for_screen(&screen, &css);
}

#[cfg(test)]
fn check_filter_layout(pane: &Pane, window: &gtk::OffscreenWindow, selected: &Shared) {
    use crate::detail::Files;
    {
        let mut detail = selected.borrow_mut();
        detail.hit.as_mut().unwrap().file.files =
            Some(nova_core::Folder { count: 1, size: 0, root: String::new(), plain: None, words: String::new() });
        detail.files = Files::Tree(Box::new(Tree::new(
            "Album".into(),
            vec![nova_core::FolderFile::new("Track", 100)],
            vec![None],
        )));
    }
    pane.set(Some(selected.clone()));
    pane.filter.set_text("Track");
    pane.filter.grab_focus();
    let resize = |width| {
        window.set_default_size(width, 440);
        for _ in 0..3 {
            window.check_resize();
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
        }
    };
    resize(960);
    let threshold = || {
        let field = pane.filter.preferred_width().1;
        pane.tabs.preferred_width().1 + field + GAP
    };
    let needed = threshold();
    let check = |width, wrapped| {
        resize(width);
        let (x, y) = pane.filter.translate_coordinates(&pane.panel, 0, 0).unwrap();
        let (tx, ty) = pane.tabs.translate_coordinates(&pane.panel, 0, 0).unwrap();
        let (_, list) = pane.body.translate_coordinates(&pane.panel, 0, 0).unwrap();
        assert_eq!(pane.panel.allocated_width(), width);
        if wrapped {
            assert!(y >= ty + pane.tabs.allocated_height());
        } else {
            assert!(x >= tx + pane.tabs.allocated_width());
            assert_eq!(x + pane.filter.allocated_width(), width, "nothing is beside it");
        }
        assert!(y + pane.filter.allocated_height() <= list);
        assert_eq!(pane.filter.text().as_str(), "Track");
        assert!(pane.filter.is_focus());
    };
    check(needed, false);
    check(needed - 1, true);
    pane.tabs.set_current_page(Some(Tab::Details as u32));
    resize(needed - 1);
    assert!(!WidgetExt::is_visible(&pane.filter));
    assert_eq!(pane.body.margin_top(), 0);
    pane.tabs.set_current_page(Some(Tab::Files as u32));
    pane.filter.grab_focus();
    // GTK can change the notebook's preferred width when switching tabs.
    resize(960);
    let needed = threshold();
    check(needed - 1, true);
    check(needed, false);
    check(needed + 100, false);
}
