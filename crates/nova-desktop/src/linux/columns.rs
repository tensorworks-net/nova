//! The file-list menu and its column chooser.
use super::*;
use crate::columns::{Column, Picker, ACTIONS, FILTER, HINT};

pub(super) fn menu(bus: &Bus, menu: gtk::Menu) -> gtk::Menu {
    if !menu.children().is_empty() {
        menu.append(&gtk::SeparatorMenuItem::new());
    }
    let item = gtk::MenuItem::with_label(Action::EditColumns.label());
    let bus = bus.clone();
    item.connect_activate(move |_| bus.send(Event::Run(Action::EditColumns, None)));
    menu.append(&item);
    menu.show_all();
    menu
}

fn fill(tree: &gtk::TreeView, store: &gtk::ListStore, picker: &Picker, selected: Option<usize>) {
    store.clear();
    for row in picker.rows() {
        let [title, prop, source] = &row.cells;
        store.insert_with_values(None, &[(0, title), (1, prop), (2, source), (3, &row.checked)]);
    }
    if let Some(i) = selected.filter(|&i| i < picker.rows().len()) {
        let path = gtk::TreePath::from_indicesv(&[i as i32]);
        tree.set_cursor(&path, None::<&gtk::TreeViewColumn>, false);
        tree.scroll_to_cell(Some(&path), None::<&gtk::TreeViewColumn>, false, 0., 0.);
    }
}

pub(super) fn edit(parent: &gtk::Window, picker: Picker) -> Option<Vec<Column>> {
    let dialog = gtk::Dialog::with_buttons(
        Some(Action::EditColumns.label()),
        Some(parent),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[("Cancel", ResponseType::Cancel), ("Apply", ResponseType::Ok)],
    );
    dialog.set_default_response(ResponseType::Ok);
    press_response(&dialog, ResponseType::Ok);
    press_response(&dialog, ResponseType::Cancel);
    dialog.set_widget_name("form");
    dialog.set_border_width(12);
    let area = dialog.content_area();
    area.set_border_width(10);
    area.set_spacing(10);
    area.add(&label(HINT, "field"));
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some(FILTER));
    search.set_activates_default(true);
    area.add(&search);
    let store = gtk::ListStore::new(&[
        String::static_type(),
        String::static_type(),
        String::static_type(),
        bool::static_type(),
    ]);
    let tree = gtk::TreeView::with_model(&store);
    tree.set_enable_search(false);
    tree.selection().set_mode(gtk::SelectionMode::Browse);
    let check = gtk::CellRendererToggle::new();
    for (i, name) in picker.headings.iter().enumerate() {
        let col = gtk::TreeViewColumn::new();
        col.set_title(name);
        col.set_resizable(true);
        col.set_sizing(gtk::TreeViewColumnSizing::Fixed);
        col.set_fixed_width([208, 200, 165][i]);
        col.set_expand(i == 0);
        if i == 0 {
            TreeViewColumnExt::pack_start(&col, &check, false);
            TreeViewColumnExt::add_attribute(&col, &check, "active", 3);
        }
        let cell = gtk::CellRendererText::new();
        cell.set_padding(5, 4);
        cell.set_ellipsize(gtk::pango::EllipsizeMode::End);
        TreeViewColumnExt::pack_start(&col, &cell, true);
        TreeViewColumnExt::add_attribute(&col, &cell, "text", i as i32);
        tree.append_column(&col);
    }
    fill(&tree, &store, &picker, Some(0));
    let picker = Rc::new(RefCell::new(picker));
    let (data, list, owner) = (picker.clone(), tree.downgrade(), dialog.downgrade());
    let model = store.clone();
    check.connect_toggled(move |_, path| {
        let Some(iter) = model.iter(&path) else { return };
        let checked = !model.value(&iter, 3).get::<bool>().unwrap_or_default();
        data.borrow_mut().check(path.indices()[0] as usize, checked);
        model.set(&iter, &[(3, &checked)]);
        if let Some(tree) = list.upgrade() {
            tree.set_cursor(&path, None::<&gtk::TreeViewColumn>, false);
        }
        if let Some(dialog) = owner.upgrade() {
            dialog.set_response_sensitive(ResponseType::Ok, !data.borrow().selected().is_empty());
        }
    });
    let table = scroll(&tree);
    table.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    table.set_shadow_type(gtk::ShadowType::In);
    table.set_size_request(604, 290);
    area.pack_start(&table, true, true, 0);
    let (data, list, model) = (picker.clone(), tree.clone(), store.clone());
    search.connect_changed(move |input| {
        data.borrow_mut().filter(&input.text());
        fill(&list, &model, &data.borrow(), Some(0));
    });
    let buttons = Panel::new(Horizontal, 6);
    for (button, title) in ACTIONS.iter().enumerate() {
        let b = gtk::Button::with_label(title);
        press_button(&b);
        let (picker, tree, store, search) = (picker.clone(), tree.clone(), store.clone(), search.clone());
        let owner = dialog.downgrade();
        b.connect_clicked(move |_| {
            let at = tree
                .selection()
                .selected()
                .and_then(|(model, iter)| Some(*model.path(&iter)?.indices().first()? as usize));
            let next = picker.borrow_mut().action(button, at);
            search.set_text("");
            if button == 2 {
                if let Some(dialog) = owner.upgrade() {
                    dialog.set_response_sensitive(ResponseType::Ok, true);
                }
            }
            fill(&tree, &store, &picker.borrow(), next);
            tree.grab_focus();
        });
        if button == 2 {
            buttons.pack_end(&b, false, false, 0);
        } else {
            buttons.add(&b);
        }
    }
    area.add(&buttons);
    dialog.show_all();
    search.grab_focus();
    let columns = (dialog.run() == ResponseType::Ok).then(|| picker.borrow().selected());
    discard(&dialog);
    columns
}
