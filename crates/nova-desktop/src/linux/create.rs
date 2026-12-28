//! The single key table on Create index.
use super::*;
use crate::controller::create::{self, Draft, Key};

pub(super) struct Keys {
    pub options: create::Options,
    draft: RefCell<Draft>,
    tree: gtk::TreeView,
    store: gtk::ListStore,
    empty: gtk::Label,
    add: [gtk::ComboBox; 3],
    remove: gtk::Button,
    editor: Panel,
    name: gtk::Entry,
    apply: gtk::Button,
    permissions: Panel,
    roles: [gtk::CheckButton; 4],
    required: [gtk::ComboBoxText; 4],
    warnings: [gtk::Label; 2],
    syncing: Cell<bool>,
}

impl Keys {
    pub fn new(panel: &Panel, bus: &Bus, catalog: &Catalog, values: &[String]) -> Rc<Self> {
        let options = create::options(catalog);
        let draft = Draft::restore(values);
        let table = Panel::new(Vertical, 0);
        table.set_widget_name("index-keys");
        let store = gtk::ListStore::new(&[String::static_type(); create::HEADINGS.len()]);
        let tree = gtk::TreeView::with_model(&store);
        tree.set_headers_clickable(false);
        tree.set_enable_search(false);
        tree.selection().set_mode(gtk::SelectionMode::Browse);
        for (i, title) in create::HEADINGS.into_iter().enumerate() {
            let col = gtk::TreeViewColumn::new();
            col.set_title(title);
            col.set_sizing(gtk::TreeViewColumnSizing::Fixed);
            col.set_fixed_width([108, 146, 132, 216][i]);
            col.set_expand(i == 1 || i == 3);
            col.set_resizable(true);
            let cell = gtk::CellRendererText::new();
            if i == create::ID_COLUMN {
                col.set_alignment(1.);
                CellRendererExt::set_alignment(&cell, 1., 0.5);
            }
            cell.set_padding(10, 6);
            cell.set_ellipsize(gtk::pango::EllipsizeMode::End);
            TreeViewColumnExt::pack_start(&col, &cell, true);
            TreeViewColumnExt::add_attribute(&col, &cell, "text", i as i32);
            tree.append_column(&col);
        }
        let sc = scroll(&tree);
        sc.set_size_request(-1, 158);
        let overlay = gtk::Overlay::new();
        overlay.add(&sc);
        let empty = label(create::EMPTY, "muted");
        empty.set_halign(gtk::Align::Center);
        empty.set_margin_top(28);
        overlay.add_overlay(&empty);
        overlay.set_overlay_pass_through(&empty, true);
        table.add(&overlay);
        let bar = Panel::new(Horizontal, 8);
        bar.style_context().add_class("key-actions");
        let menus = Panel::new(Horizontal, 8);
        menus.set_homogeneous(true);
        bar.pack_start(&menus, true, true, 0);
        let add = std::array::from_fn(|i| {
            let items = gtk::ListStore::new(&[String::static_type(), String::static_type(), bool::static_type()]);
            items.insert_with_values(None, &[(0, &create::ADD[i])]);
            for (label, _) in &options[i] {
                items.insert_with_values(None, &[(0, &label.name), (1, &label.id), (2, &!label.id.is_empty())]);
            }
            let combo = gtk::ComboBox::with_model(&items);
            let name = gtk::CellRendererText::new();
            name.set_ellipsize(gtk::pango::EllipsizeMode::End);
            name.set_max_width_chars(36);
            CellLayoutExt::pack_start(&combo, &name, true);
            combo.add_attribute(&name, "text", 0);
            let id = gtk::CellRendererText::new();
            CellRendererExt::set_alignment(&id, 1., 0.5);
            id.set_padding(8, 2);
            CellLayoutExt::pack_end(&combo, &id, false);
            combo.add_attribute(&id, "text", 1);
            // The collapsed button and actions need the full width for their labels.
            combo.add_attribute(&id, "visible", 2);
            combo.set_popup_fixed_width(false);
            combo.set_size_request(158, -1);
            combo.set_active(Some(0));
            menus.add(&combo);
            combo
        });
        let remove = gtk::Button::with_label("Remove");
        press_button(&remove);
        bar.pack_end(&remove, false, false, 0);
        table.add(&bar);
        panel.add(&table);

        let editor = Panel::new(Horizontal, 8);
        let name = gtk::Entry::new();
        name.set_text(&draft.text);
        let apply = gtk::Button::new();
        let cancel = gtk::Button::with_label("Cancel");
        press_button(&apply);
        press_button(&cancel);
        editor.pack_start(&name, true, true, 0);
        editor.add(&apply);
        editor.add(&cancel);
        panel.add(&editor);

        let permissions = Panel::new(Horizontal, 8);
        permissions.set_homogeneous(true);
        let roles = create::ROLES_SHORT.map(gtk::CheckButton::with_label);
        let required = std::array::from_fn(|i| {
            let group = Panel::new(Vertical, 4);
            let count = gtk::ComboBoxText::new();
            accessible_name(&count, create::REQUIRED);
            press_button(&roles[i]);
            group.add(&roles[i]);
            group.add(&count);
            permissions.add(&group);
            count
        });
        panel.add(&permissions);
        let warnings = create::WARNINGS.map(|message| {
            let text = label(message, "key-warning");
            text.set_ellipsize(gtk::pango::EllipsizeMode::None);
            text.set_line_wrap(true);
            panel.add(&text);
            text
        });
        panel.show_all();
        for w in [
            empty.upcast_ref::<gtk::Widget>(),
            editor.upcast_ref(),
            permissions.upcast_ref(),
            warnings[0].upcast_ref(),
            warnings[1].upcast_ref(),
        ] {
            w.set_no_show_all(true);
        }
        let keys = Rc::new(Self {
            options,
            draft: RefCell::new(draft),
            tree,
            store,
            empty,
            add,
            remove,
            editor,
            name,
            apply,
            permissions,
            roles,
            required,
            warnings,
            syncing: Cell::new(false),
        });
        for (i, combo) in keys.add.iter().enumerate() {
            let weak = Rc::downgrade(&keys);
            combo.connect_changed(move |combo| {
                let Some(at) = combo.active().and_then(|n| n.checked_sub(1)) else { return };
                combo.set_active(Some(0));
                let Some(keys) = weak.upgrade() else { return };
                keys.draft.borrow_mut().choose(&keys.options[i][at as usize].1);
                keys.refresh();
                if i == 0 && keys.editor.get_visible() {
                    keys.name.grab_focus();
                }
            });
        }
        let weak = Rc::downgrade(&keys);
        keys.remove.connect_clicked(move |_| {
            if let Some(keys) = weak.upgrade() {
                keys.draft.borrow_mut().remove();
                keys.refresh();
            }
        });
        let weak = Rc::downgrade(&keys);
        cancel.connect_clicked(move |_| {
            if let Some(keys) = weak.upgrade() {
                keys.draft.borrow_mut().cancel();
                keys.refresh();
            }
        });
        let (weak, bus) = (Rc::downgrade(&keys), bus.clone());
        keys.apply.connect_clicked(move |_| {
            let Some(keys) = weak.upgrade() else { return };
            let input = keys.draft.borrow().input;
            if let Some(input) = input {
                bus.send(Event::AddSigner(input, keys.name.text().into()));
            }
        });
        let apply = keys.apply.downgrade();
        keys.name.connect_activate(move |_| {
            if let Some(apply) = apply.upgrade() {
                apply.emit_clicked();
            }
        });
        let weak = Rc::downgrade(&keys);
        keys.tree.selection().connect_changed(move |selection| {
            let Some(keys) = weak.upgrade().filter(|k| !k.syncing.get()) else { return };
            keys.draft.borrow_mut().selected =
                selection.selected().and_then(|(m, iter)| m.path(&iter)?.indices().first().map(|&i| i as usize));
            keys.sync_controls();
        });
        for i in 0..4 {
            let weak = Rc::downgrade(&keys);
            keys.roles[i].connect_toggled(move |_| {
                if let Some(keys) = weak.upgrade().filter(|k| !k.syncing.get()) {
                    keys.draft.borrow_mut().toggle(i);
                    keys.refresh();
                }
            });
            let weak = Rc::downgrade(&keys);
            keys.required[i].connect_changed(move |combo| {
                if let Some(keys) = weak.upgrade().filter(|k| !k.syncing.get()) {
                    if let Some(n) = combo.active() {
                        keys.draft.borrow_mut().required[i] = n as usize + 1;
                    }
                }
            });
        }
        keys.refresh();
        keys
    }

    pub fn add_signer(&self, key: Key) {
        self.draft.borrow_mut().add(key);
        self.refresh();
    }

    pub fn value(&self) -> String {
        let mut draft = self.draft.borrow_mut();
        draft.text = self.name.text().into();
        draft.encode()
    }

    fn refresh(&self) {
        self.syncing.set(true);
        let draft = self.draft.borrow();
        self.store.clear();
        for row in &draft.rows {
            let iter = self.store.append();
            for (col, text) in row.cells().iter().enumerate() {
                self.store.set_value(&iter, col as u32, &text.to_value());
            }
        }
        if let Some(i) = draft.selected {
            let path = gtk::TreePath::from_indicesv(&[i as i32]);
            self.tree.selection().select_path(&path);
            self.tree.scroll_to_cell(Some(&path), None::<&gtk::TreeViewColumn>, false, 0., 0.);
        }
        self.sync_controls();
    }

    fn sync_controls(&self) {
        self.syncing.set(true);
        let draft = self.draft.borrow();
        self.empty.set_visible(draft.rows.is_empty());
        self.remove.set_sensitive(draft.selected.is_some());
        for (control, enabled) in self.add.iter().zip(draft.can_add()) {
            control.set_sensitive(enabled);
        }
        for (label, warn) in self.warnings.iter().zip(draft.access()) {
            label.set_visible(warn);
        }
        self.editor.set_visible(draft.input.is_some());
        if let Some(input) = draft.input {
            let (name, action) = input.labels();
            self.name.set_placeholder_text(Some(name));
            self.apply.set_label(action);
        } else {
            self.name.set_text("");
        }
        self.permissions.set_visible(draft.roles().is_some() && draft.input.is_none());
        if let Some(roles) = draft.roles() {
            for (i, n) in draft.counts().into_iter().enumerate() {
                self.roles[i].set_active(roles[i]);
                let combo = &self.required[i];
                combo.remove_all();
                WidgetExt::set_visible(combo, n > 1);
                if n > 1 {
                    for j in 1..=n {
                        combo.append_text(&format!("{j} of {n} required"));
                    }
                    combo.set_active(Some(draft.required[i] as u32 - 1));
                }
            }
        }
        self.syncing.set(false);
    }
}

#[cfg(test)]
pub(super) fn check_keys() {
    let dir = tempfile::tempdir().unwrap();
    let node = nova_core::Nova::open(dir.path()).unwrap();
    node.generate_key("Owner", None).unwrap();
    node.generate_key("Writer", None).unwrap();
    let catalog = Catalog::read(&node).unwrap();
    let panel = Panel::new(Vertical, 9);
    let keys = Keys::new(&panel, &Bus(Arc::new(|_| {})), &catalog, &[]);
    panel.show_all();
    let warning = || keys.warnings.each_ref().map(|label| label.get_visible());
    let enabled = || keys.add.each_ref().map(|combo| combo.is_sensitive());
    assert_eq!((warning(), enabled()), ([false; 2], [true; 3]));
    keys.add[1].set_active(Some(1));
    assert_eq!((warning(), enabled()), ([true, false], [true, false, true]));
    keys.add[2].set_active(Some(1));
    assert_eq!((warning(), enabled()), ([true; 2], [true, false, false]));
    keys.remove.emit_clicked();
    assert_eq!((warning(), enabled()), ([true, false], [true, false, true]));
    keys.add[0].set_active(Some(3));
    keys.add[0].set_active(Some(4));
    assert_eq!(keys.draft.borrow().rows.len(), 3);
    assert!(keys.permissions.get_visible());
    keys.required[0].set_active(Some(1));
    keys.roles[1].set_active(true);
    let draft = Draft::restore(&[String::new(), keys.value()]);
    assert_eq!(draft.required[0], 2);
    assert_eq!(draft.roles(), Some([true, true, false, false]));
    keys.remove.emit_clicked();
    assert_eq!(keys.draft.borrow().required[0], 1);
    keys.add[0].set_active(Some(1));
    assert!(keys.editor.get_visible());
    keys.add_signer(Key::signer("Added", "abcd"));
    assert!(!keys.editor.get_visible());
}
