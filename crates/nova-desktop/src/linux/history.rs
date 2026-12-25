//! The versions of an index above the changes of the selected one.
use super::*;
use crate::history::{Mark, Told, View, LINE_COLUMNS, VERSION_COLUMNS};
use crate::paging::UNREAD;

const VERSIONS_HEIGHT: i32 = 150;

pub(super) struct Pane {
    versions: gtk::TreeView,
    lines: Rc<long::Long>,
    tint: Tint,
    summary: gtk::Label,
    copy: gtk::Button,
    details: gtk::Button,
    view: Rc<RefCell<View>>,
    told: Rc<RefCell<Option<Told>>>,
    /// Set while the lists change by themselves.
    quiet: Rc<Cell<bool>>,
}

fn add_columns(tree: &gtk::TreeView, columns: &[&str], widths: &[i32]) {
    for (i, (name, width)) in columns.iter().zip(widths).enumerate() {
        let col = gtk::TreeViewColumn::new();
        col.set_title(name);
        col.set_sizing(gtk::TreeViewColumnSizing::Fixed);
        col.set_fixed_width(*width);
        col.set_resizable(true);
        col.set_expand(i + 1 == columns.len());
        let cell = gtk::CellRendererText::new();
        cell.set_padding(5, 3);
        cell.set_ellipsize(gtk::pango::EllipsizeMode::End);
        cell.set_single_paragraph_mode(true);
        TreeViewColumnExt::pack_start(&col, &cell, true);
        tree.append_column(&col);
    }
}

fn framed(tree: &gtk::TreeView) -> gtk::ScrolledWindow {
    let sc = scroll(tree);
    sc.set_shadow_type(gtk::ShadowType::In);
    sc
}

fn row_of(tree: &gtk::TreeView) -> Option<usize> {
    let (model, iter) = tree.selection().selected()?;
    model.path(&iter)?.indices().first().map(|i| *i as usize)
}

fn select(tree: &gtk::TreeView, row: usize) {
    let path = gtk::TreePath::from_indicesv(&[row as i32]);
    tree.set_cursor(&path, None::<&gtk::TreeViewColumn>, false);
}

impl Pane {
    pub fn new(area: &Panel, view: &View, pressed: impl Fn() + 'static) -> Self {
        let versions = gtk::TreeView::new();
        versions.set_enable_search(false);
        add_columns(&versions, &VERSION_COLUMNS, &[148, 170, 84, 164]);
        for (i, col) in versions.columns().iter().enumerate() {
            TreeViewColumnExt::add_attribute(col, &CellLayoutExt::cells(col)[0], "text", i as i32);
        }
        versions.set_model(Some(&gtk::ListStore::new(&[glib::Type::STRING; VERSION_COLUMNS.len()])));
        let sc = framed(&versions);
        sc.set_size_request(-1, VERSIONS_HEIGHT);
        area.add(&sc);

        let head = Panel::new(Horizontal, 6);
        let summary = label("", "block-heading");
        head.pack_start(&summary, true, true, 0);
        let copy = gtk::Button::with_label("Copy version ID");
        press_button(&copy);
        head.add(&copy);
        let details = gtk::Button::with_label("Details");
        press_button(&details);
        head.add(&details);
        area.add(&head);

        let lines = long::Long::new();
        let shown = Rc::<RefCell<View>>::default();
        let tint = Tint::watch(&lines.tree);
        lines.tree.set_fixed_height_mode(true);
        let (list, view_of) = (Rc::downgrade(&lines), shown.clone());
        cell_tips(&lines.tree, move |model, iter, col| {
            let (i, view) = (list.upgrade()?.place(model, iter)?, view_of.borrow());
            Some(view.cell(view.lines.get(i)?, col).into_owned())
        });
        lines.frame.set_shadow_type(gtk::ShadowType::In);
        area.pack_start(&lines.frame, true, true, 0);

        let pane = Self {
            versions,
            lines,
            tint,
            summary,
            copy,
            details,
            view: shown,
            told: Rc::default(),
            quiet: Rc::default(),
        };
        pane.add_column(LINE_COLUMNS[0], 224);
        pane.add_column(LINE_COLUMNS[1], 124);
        let pressed = Rc::new(pressed);
        let tell = {
            let (told, quiet) = (pane.told.clone(), pane.quiet.clone());
            Rc::new(move |what: Option<Told>| {
                if let Some(what) = what.filter(|_| !quiet.get()) {
                    *told.borrow_mut() = Some(what);
                    pressed();
                }
            })
        };
        let act = tell.clone();
        pane.versions.selection().connect_changed(move |s| {
            act(s.tree_view().as_ref().and_then(row_of).map(Told::Version));
        });
        let (act, versions) = (tell.clone(), pane.versions.clone());
        pane.copy.connect_clicked(move |_| act(row_of(&versions).map(Told::CopyVersion)));
        let (act, view_of, button) = (tell.clone(), pane.view.clone(), pane.details.clone());
        pane.lines.on_pick(move |row| {
            let mark = row.and_then(|i| Some(view_of.borrow().lines.get(i)?.mark));
            button.set_sensitive(mark.is_some_and(|m| m.tone() != Tone::Plain));
            if mark == Some(Mark::Retry) {
                act(row.map(Told::Line));
            }
        });
        let (act, list) = (tell.clone(), Rc::downgrade(&pane.lines));
        let (changes, current) = (Rc::downgrade(&pane.lines), pane.view.clone());
        url_menu(&pane.lines.tree, move |_| {
            let row = changes.upgrade()?.picked()?;
            current.borrow().urls(row)
        });
        pane.lines.tree.connect_row_activated(move |_, path, _| {
            act(list.upgrade().and_then(|l| l.at(path)).map(Told::Line));
        });
        let (list, view_of) = (Rc::downgrade(&pane.lines), pane.view.clone());
        pane.lines.on_seen(move |seen| {
            if view_of.borrow_mut().lines.reach(&seen) {
                if let Some(list) = list.upgrade() {
                    list.tree.queue_draw();
                }
            }
        });
        let list = Rc::downgrade(&pane.lines);
        pane.details.connect_clicked(move |_| tell(list.upgrade().and_then(|l| l.picked()).map(Told::Line)));
        pane.details.set_sensitive(false);
        pane.set(view);
        pane.versions.grab_focus();
        pane
    }

    fn add_column(&self, title: &str, width: i32) {
        let tree = &self.lines.tree;
        let i = tree.columns().len();
        if let Some(previous) = tree.columns().last() {
            previous.set_expand(false);
        }
        add_columns(tree, &[title], &[width]);
        let col = tree.column(i as i32).unwrap();
        if i == 0 {
            let sign = gtk::CellRendererText::new();
            sign.set_fixed_size(20, -1);
            CellRendererExt::set_alignment(&sign, 0.5, 0.5);
            TreeViewColumnExt::pack_start(&col, &sign, false);
            CellLayoutExt::reorder(&col, &sign, 0);
        }
        for (n, cell) in CellLayoutExt::cells(&col).iter().enumerate() {
            let (list, shown, tint) = (Rc::downgrade(&self.lines), self.view.clone(), self.tint.clone());
            let data = move |_: &gtk::TreeViewColumn,
                             cell: &gtk::CellRenderer,
                             model: &gtk::TreeModel,
                             iter: &gtk::TreeIter| {
                let view = shown.borrow();
                let place = list.upgrade().and_then(|l| l.place(model, iter));
                let line = place.and_then(|i| view.lines.get(i));
                let tone = line.map_or(Tone::Plain, |l| l.mark.tone());
                cell.set_cell_background(tint.color(tone, model, iter).as_deref());
                let text = match line {
                    Some(line) if i == 0 && n == 0 => line.mark.sign().into(),
                    Some(line) => view.cell(line, i),
                    // It is still being read.
                    None if i == 0 && n == 1 => UNREAD.into(),
                    None => "".into(),
                };
                cell.set_property("text", text.chars().take(400).collect::<String>());
            };
            TreeViewColumnExt::set_cell_data_func(&col, cell, Some(Box::new(data)));
        }
    }

    pub fn take(&self) -> Option<Told> {
        self.told.take()
    }

    /// Change only what differs, so that the lists keep their place.
    pub fn set(&self, view: &View) {
        self.quiet.set(true);
        let old = self.view.replace(view.clone());
        if old.columns != view.columns {
            let same = old.columns.iter().zip(&view.columns).take_while(|(a, b)| a == b).count();
            let tree = &self.lines.tree;
            for col in tree.columns().iter().skip(LINE_COLUMNS.len() + same) {
                tree.remove_column(col);
            }
            for title in view.columns.iter().skip(same) {
                self.add_column(title, if matches!(title.as_str(), "Size" | "Files") { 108 } else { 154 });
            }
            if let Some(last) = tree.columns().last() {
                last.set_expand(true);
            }
        }
        let store = |tree: &gtk::TreeView| tree.model().and_downcast::<gtk::ListStore>().unwrap();
        if old.versions != view.versions {
            let list = store(&self.versions);
            list.clear();
            for [name, date, count, hash] in &view.versions {
                list.set(&list.append(), &[(0, name), (1, date), (2, count), (3, hash)]);
            }
        }
        if !view.versions.is_empty() && row_of(&self.versions) != Some(view.selected) {
            select(&self.versions, view.selected);
        }
        self.copy.set_sensitive(view.versions.get(view.selected).is_some_and(|v| !v[3].is_empty()));
        self.summary.set_text(&view.summary);
        let same = old.selected == view.selected && old.versions == view.versions;
        let picked = self.lines.picked().filter(|_| same);
        self.lines.show(view.lines.len(), picked, same.then(|| self.lines.top()));
        self.quiet.set(false);
        // Another line may be in the selected place.
        let mark = picked.and_then(|i| Some(view.lines.get(i)?.mark));
        self.details.set_sensitive(mark.is_some_and(|m| m.tone() != Tone::Plain));
    }
}
