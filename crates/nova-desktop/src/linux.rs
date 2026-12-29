mod bar;
mod columns;
mod create;
mod history;
mod long;
mod pane;
mod preview;
mod rows;
mod shell;
mod shields;
use crate::controller::{
    page_form, read_height, with_values, Bus, Controller, Editor, Event, Field, Opened, Pages, Ui,
};
use crate::detail::Shared;
use crate::paging::UNREAD;
use crate::rows::Rows;
use crate::shield::Shields;
use crate::view::*;
use gtk::{
    gdk, glib,
    prelude::*,
    Box as Panel,
    Orientation::{Horizontal, Vertical},
    ResponseType,
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{atomic::Ordering, Arc, Mutex},
};

fn accessible_name(widget: &impl IsA<gtk::Widget>, name: &str) {
    if let Some(object) = widget.accessible() {
        object.set_name(name);
    }
}

fn label(text: &str, class: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_ellipsize(gtk::pango::EllipsizeMode::End);
    l.style_context().add_class(class);
    l
}

fn scroll(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    let sc = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    sc.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    sc.add(child);
    sc
}

fn clear(panel: &impl IsA<gtk::Container>) {
    for w in panel.children() {
        panel.remove(&w);
    }
}

// Consume the press before GTK starts its release gesture.
fn on_press<W: IsA<gtk::Widget>>(widget: &W, activate: impl Fn(&W, &gdk::EventButton) + 'static) {
    widget.connect_button_press_event(move |w, event| {
        if event.button() != 1 {
            return glib::Propagation::Proceed;
        }
        if event.event_type() == gdk::EventType::ButtonPress && w.is_sensitive() {
            activate(w, event);
        }
        glib::Propagation::Stop
    });
}

fn press_button(button: &impl IsA<gtk::Button>) {
    on_press(button.as_ref(), |b, _| {
        if b.gets_focus_on_click() {
            b.grab_focus();
        }
        b.emit_clicked();
    });
}

/// Enter accepts a dialog from a closed choice too, where GTK would open its list.
fn enter_accepts(dialog: &gtk::Dialog) {
    dialog.connect_key_press_event(|dialog, event| {
        use gdk::keys::constants as key;
        let choice = dialog.focused_widget().and_then(|w| w.ancestor(gtk::ComboBox::static_type()));
        let closed = choice.and_downcast::<gtk::ComboBox>().is_some_and(|c| !c.is_popup_shown());
        if closed && matches!(event.keyval(), key::Return | key::KP_Enter) {
            dialog.response(ResponseType::Ok);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
}

fn press_response(dialog: &impl IsA<gtk::Dialog>, response: ResponseType) {
    if let Some(button) = dialog.as_ref().widget_for_response(response).and_downcast::<gtk::Button>() {
        press_button(&button);
    }
}

fn button(bus: &Bus, a: Action, row: Option<usize>, primary: bool) -> gtk::Button {
    let b = gtk::Button::with_label(a.label());
    press_button(&b);
    if primary {
        b.style_context().add_class("primary");
    }
    let bus = bus.clone();
    b.connect_clicked(move |_| bus.send(Event::Run(a, row)));
    b
}

/// Offer actions for a row, with the other download folders and your indexes in submenus.
fn row_menu(
    actions: &[Action],
    options: &[(Action, String)],
    add: &[(Action, String)],
    run: impl Fn(Action) + Clone + 'static,
) -> gtk::Menu {
    let menu = gtk::Menu::new();
    let append = |parent: &gtk::Menu, action, label: &str| {
        let item = gtk::MenuItem::with_label(label);
        let run = run.clone();
        item.connect_activate(move |_| run(action));
        parent.append(&item);
    };
    let submenu = |options: &[(Action, String)]| {
        let Some((first, _)) = options.first() else { return };
        let sub = gtk::Menu::new();
        let item = gtk::MenuItem::with_label(first.label());
        for (target, name) in options {
            append(&sub, *target, name);
        }
        item.set_submenu(Some(&sub));
        menu.append(&item);
    };
    for &action in actions {
        if matches!(action, Action::Remove | Action::DeleteTransfer | Action::Unfollow) {
            submenu(add);
            menu.append(&gtk::SeparatorMenuItem::new());
        }
        if let Some(options) = action.priorities() {
            submenu(&options);
            continue;
        }
        append(&menu, action, action.label());
        if action == Action::Download {
            submenu(options);
        }
    }
    if !actions.iter().any(|a| matches!(a, Action::Remove | Action::DeleteTransfer | Action::Unfollow)) {
        submenu(add);
    }
    menu.show_all();
    menu
}

/// Sizes are easier to compare when their ends line up.
fn align(col: &gtk::TreeViewColumn, side: f32) {
    col.set_alignment(side);
    if let Some(cell) = CellLayoutExt::cells(col).last() {
        CellRendererExt::set_alignment(cell, side, 0.5);
    }
}

/// The menu of a page in the sidebar. Its row is highlighted while the menu is open.
fn page_menu(nav: &gtk::ListBox, pages: &Rc<RefCell<Sidebar>>, shown: &Rc<Shown>, bus: &Bus) {
    let (bus, shown, pages) = (bus.clone(), shown.clone(), pages.clone());
    let menu = Rc::new(move |row: &gtk::ListBoxRow| {
        let page = pages.borrow().get(row.index() as usize)?.0.page()?.clone();
        let catalog = shown.catalog.borrow().clone()?;
        let (actions, add) =
            (catalog.page_actions(&page, shown.transfers_paused.get()), catalog.add_page_options(&page));
        if actions.is_empty() {
            return None;
        }
        let bus = bus.clone();
        let menu = row_menu(actions, &[], &add, move |action| bus.send(Event::OnPage(page.clone(), action)));
        row.style_context().add_class("marked");
        let row = row.downgrade();
        menu.connect_hide(move |_| {
            if let Some(row) = row.upgrade() {
                row.style_context().remove_class("marked");
            }
        });
        Some(menu)
    });
    let open = menu.clone();
    nav.connect_popup_menu(move |nav| {
        let Some(row) = nav.selected_row() else { return false };
        let Some(menu) = open(&row) else { return false };
        menu.popup_at_widget(&row, gdk::Gravity::SouthWest, gdk::Gravity::NorthWest, None);
        menu.select_first(false);
        true
    });
    nav.connect_button_press_event(move |nav, event| {
        if event.button() != 3 {
            return glib::Propagation::Proceed;
        }
        if let Some(menu) = nav.row_at_y(event.position().1 as i32).and_then(|row| menu(&row)) {
            menu.popup_at_pointer(Some(event));
        }
        glib::Propagation::Stop
    });
}

/// Open a menu below the selected row, for the keyboard.
fn popup_at_row(tree: &gtk::TreeView, menu: &gtk::Menu) -> bool {
    let place = tree.selection().selected().and_then(|(model, iter)| model.path(&iter)).and_then(|path| {
        tree.scroll_to_cell(Some(&path), None::<&gtk::TreeViewColumn>, false, 0., 0.);
        let area = tree.cell_area(Some(&path), None::<&gtk::TreeViewColumn>);
        Some((tree.bin_window()?, gdk::Rectangle::new(16, area.y(), 1, area.height())))
    });
    let Some((window, area)) = place else { return false };
    menu.popup_at_rect(&window, &area, gdk::Gravity::SouthWest, gdk::Gravity::NorthWest, None);
    menu.select_first(false);
    true
}

/// The tint of a row with a tone. GTK draws it over its own hover color, so it has a hover shade too.
#[derive(Clone, Default)]
struct Tint(Rc<RefCell<Option<gtk::TreePath>>>);

impl Tint {
    fn watch(tree: &gtk::TreeView) -> Self {
        let tint = Self::default();
        let hot = tint.clone();
        tree.connect_motion_notify_event(move |tree, event| {
            let (x, y) = event.position();
            *hot.0.borrow_mut() = tree.path_at_pos(x as i32, y as i32).and_then(|hit| hit.0);
            glib::Propagation::Proceed
        });
        let hot = tint.clone();
        tree.connect_leave_notify_event(move |_, _| {
            hot.0.take();
            glib::Propagation::Proceed
        });
        tint
    }

    fn color(&self, tone: Tone, model: &gtk::TreeModel, iter: &gtk::TreeIter) -> Option<String> {
        let hot = self.0.borrow().is_some() && *self.0.borrow() == model.path(iter);
        (tone != Tone::Plain).then(|| format!("#{:06x}", tone.colors()[usize::from(hot)]))
    }
}

/// Draw a small padlock over the lower right corner of an icon.
fn lock_badge(icon: &gtk::Image) -> gtk::Overlay {
    let overlay = gtk::Overlay::new();
    overlay.add(icon);
    let corner = |w: i32, h: i32| (f64::from(w) - 7., f64::from(h) - 5.);
    icon.connect_draw(move |icon, dc| {
        // Keep the icon clear of the padlock.
        let (w, h) = (icon.allocated_width(), icon.allocated_height());
        let (x, y) = corner(w, h);
        dc.rectangle(0., 0., w.into(), y - 5.);
        dc.rectangle(0., y - 5., x - 2., h.into());
        dc.clip();
        glib::Propagation::Proceed
    });
    let badge = gtk::DrawingArea::new();
    badge.connect_draw(move |area, dc| {
        let (x, y) = corner(area.allocated_width(), area.allocated_height());
        let color = area.style_context().color(area.state_flags());
        dc.set_source_rgba(color.red(), color.green(), color.blue(), color.alpha());
        dc.rectangle(x, y, 7., 5.);
        let _ = dc.fill();
        dc.set_line_width(1.);
        dc.move_to(x + 1.5, y);
        dc.line_to(x + 1.5, y - 1.5);
        dc.arc(x + 3.5, y - 1.5, 2., std::f64::consts::PI, 0.);
        dc.line_to(x + 5.5, y);
        let _ = dc.stroke();
        glib::Propagation::Proceed
    });
    overlay.add_overlay(&badge);
    overlay.set_overlay_pass_through(&badge, true);
    overlay
}

fn add_button(bus: &Bus, choices: &[Action], primary: bool) -> gtk::Button {
    let button = gtk::Button::with_label(Action::Add.label());
    press_button(&button);
    if primary {
        button.style_context().add_class("primary");
    }
    let bus = bus.clone();
    let choices = choices.to_vec();
    button.connect_clicked(move |button| {
        let menu = gtk::Menu::new();
        for &action in &choices {
            let item = gtk::MenuItem::with_label(action.label());
            let bus = bus.clone();
            item.connect_activate(move |_| bus.send(Event::Run(action, None)));
            menu.append(&item);
        }
        menu.show_all();
        menu.set_attach_widget(Some(button));
        menu.popup_at_widget(button, gdk::Gravity::SouthWest, gdk::Gravity::NorthWest, None);
    });
    button
}

/// The checkbox of a row and what a press on it does.
type Check<'a> = (gtk::CellRenderer, &'a dyn Fn(&gtk::TreePath));

/// Match how a list answers to the mouse on Windows: every press moves the cursor to its row, and a press below the
/// rows selects nothing.
fn press_row(tree: &gtk::TreeView, event: &gdk::EventButton, check: Option<Check>) -> glib::Propagation {
    if event.button() != 1 || event.window() != tree.bin_window() {
        return glib::Propagation::Proceed;
    }
    let (x, y) = event.position();
    let Some((Some(path), column, ..)) = tree.path_at_pos(x as i32, y as i32) else {
        tree.selection().unselect_all();
        return glib::Propagation::Proceed;
    };
    let toggle = column.zip(check).and_then(|(col, (check, toggle))| {
        // The cells start behind the arrow, which moves with the depth.
        let start = tree.cell_area(Some(&path), Some(&col)).x();
        let (left, width) = col.cell_get_position(&check)?;
        (left..left + width).contains(&(x as i32 - start)).then_some(toggle)
    });
    if event.event_type() != gdk::EventType::ButtonPress {
        // The two presses already toggled the box twice.
        return if toggle.is_some() { glib::Propagation::Stop } else { glib::Propagation::Proceed };
    }
    tree.grab_focus();
    gtk::prelude::TreeViewExt::set_cursor(tree, &path, None::<&gtk::TreeViewColumn>, false);
    if let Some(toggle) = toggle {
        // GTK would also count this press toward a double click, which opens the folder.
        toggle(&path);
        return glib::Propagation::Stop;
    }
    if event.state().contains(gdk::ModifierType::CONTROL_MASK) {
        return glib::Propagation::Stop;
    }
    glib::Propagation::Proceed
}

/// Give columns these widths and the column `grow` the rest. Dragging a column stops it from growing.
fn set_widths(tree: &gtk::TreeView, widths: &[i32], grow: usize) {
    for (i, (col, width)) in tree.columns().iter().zip(widths).enumerate() {
        col.set_fixed_width(*width);
        col.set_expand(i == grow);
    }
}

/// Dragged columns give their room back when the window changes, so none stays out of view.
fn keep_widths(tree: &gtk::TreeView, grow: usize, widths: impl Fn() -> Vec<i32> + Clone + 'static) {
    let last = Cell::new(0);
    tree.connect_size_allocate(move |tree, area| {
        if last.replace(area.width()) != area.width() {
            let (tree, widths) = (tree.clone(), widths.clone());
            glib::idle_add_local_once(move || set_widths(&tree, &widths(), grow));
        }
    });
}

/// GTK ignores presses beside its trough. Here the slider goes to the pointer from anywhere in the control.
fn drag_slider(slider: &gtk::Scale, moved: impl Fn(&gtk::Scale) + Clone + 'static) {
    // The middle of the knob goes from one end of the track to the other.
    let follow = move |slider: &gtk::Scale, x: f64| {
        let track = slider.range_rect();
        let part = ((x - f64::from(track.x())) / f64::from(track.width())).clamp(0., 1.);
        slider.set_value((part * slider.adjustment().upper()).round());
        moved(slider);
    };
    let go = follow.clone();
    slider.connect_button_press_event(move |slider, event| {
        if event.button() != 1 {
            return glib::Propagation::Proceed;
        }
        slider.grab_focus();
        go(slider, event.position().0);
        glib::Propagation::Stop
    });
    slider.connect_motion_notify_event(move |slider, event| {
        if !event.state().contains(gdk::ModifierType::BUTTON1_MASK) {
            return glib::Propagation::Proceed;
        }
        follow(slider, event.position().0);
        glib::Propagation::Stop
    });
}

/// Tab enters a list at its selected row and leaves it again, instead of visiting every row.
fn tab_leaves(list: &gtk::ListBox) {
    list.connect_focus(|list, way| {
        if list.focus_child().is_some()
            && matches!(way, gtk::DirectionType::TabForward | gtk::DirectionType::TabBackward)
        {
            glib::signal::signal_stop_emission_by_name(list, "focus");
        }
        glib::Propagation::Proceed
    });
}

/// Scroll to a new row once GTK has given it a place.
fn reveal_row(list: &gtk::ListBox, row: &gtk::ListBoxRow) {
    let list = list.downgrade();
    let placed = Cell::new(false);
    row.connect_size_allocate(move |row, area| {
        // A row that is not shown yet has a size of 1.
        if area.height() < 2 || placed.replace(true) {
            return;
        }
        let (list, row) = (list.clone(), row.downgrade());
        glib::idle_add_local_once(move || {
            let Some((row, scroll)) = row.upgrade().zip(list.upgrade().and_then(|l| l.adjustment())) else { return };
            let area = row.allocation();
            scroll.clamp_page(area.y().into(), (area.y() + area.height()).into());
        });
    });
}

type Values = Vec<Box<dyn Fn() -> String>>;

fn url_menu(tree: &gtk::TreeView, selected: impl Fn(&gtk::TreeView) -> Option<Vec<(Action, String)>> + 'static) {
    let menu = Rc::new(move |tree: &gtk::TreeView| {
        let urls = selected(tree)?;
        let actions: Vec<_> = urls.iter().map(|(action, _)| *action).collect();
        Some(row_menu(&actions, &[], &[], move |action| {
            let Some((_, url)) = urls.iter().find(|(a, _)| *a == action) else { return };
            let cb = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
            cb.set_text(url);
            cb.store();
        }))
    });
    let keyboard = menu.clone();
    tree.connect_popup_menu(move |tree| keyboard(tree).is_some_and(|m| popup_at_row(tree, &m)));
    tree.connect_button_press_event(move |tree, event| {
        if event.button() != 3 || event.window() != tree.bin_window() {
            return glib::Propagation::Proceed;
        }
        let (x, y) = event.position();
        if let Some(path) = tree.path_at_pos(x as i32, y as i32).and_then(|hit| hit.0) {
            tree.grab_focus();
            tree.set_cursor(&path, None::<&gtk::TreeViewColumn>, false);
            if let Some(menu) = menu(tree) {
                menu.popup_at_pointer(Some(event));
            }
        }
        glib::Propagation::Stop
    });
}

fn form_table(
    area: &Panel,
    grid: &crate::controller::Grid,
    height: i32,
    selected: Option<usize>,
    checks: Option<&[bool]>,
) -> Box<dyn Fn() -> String> {
    let checked = grid.columns.len() as u32;
    let mut types = vec![String::static_type(); grid.columns.len()];
    if checks.is_some() {
        types.push(bool::static_type());
    }
    let store = gtk::ListStore::new(&types);
    for (i, row) in grid.rows.iter().enumerate() {
        let iter = store.append();
        for (col, value) in row.iter().enumerate() {
            store.set_value(&iter, col as u32, &value.to_value());
        }
        if let Some(flags) = checks {
            store.set_value(&iter, checked, &flags[i].to_value());
        }
    }
    let tree = gtk::TreeView::with_model(&store);
    if !grid.index_ids.is_empty() {
        let ids = grid.index_ids.clone();
        url_menu(&tree, move |tree| {
            let (model, iter) = tree.selection().selected()?;
            let index = *model.path(&iter)?.indices().first()? as usize;
            let root = ids.get(index).filter(|id| !id.is_empty())?;
            Some(vec![(Action::CopyUrl, nova_core::url(root, None))])
        });
    }
    tree.set_headers_visible(true);
    tree.set_headers_clickable(false);
    tree.set_enable_search(false);
    tree.selection().set_mode(gtk::SelectionMode::Browse);
    for (i, &(name, width)) in grid.columns.iter().enumerate() {
        let col = gtk::TreeViewColumn::new();
        col.set_title(name);
        col.set_sizing(gtk::TreeViewColumnSizing::Fixed);
        col.set_fixed_width(if width == 0 { 116 } else { width });
        col.set_expand(width == 0);
        col.set_resizable(true);
        if i == 0 && !grid.colors.is_empty() {
            let swatch = gtk::CellRendererText::new();
            let colors = grid.colors.clone();
            TreeViewColumnExt::pack_start(&col, &swatch, false);
            TreeViewColumnExt::set_cell_data_func(
                &col,
                &swatch,
                Some(Box::new(move |_, cell, model, iter| {
                    let Some(path) = model.path(iter) else { return };
                    let Some(&(r, g, b)) = colors.get(path.indices()[0] as usize) else { return };
                    cell.set_property("markup", format!("<span foreground='#{r:02x}{g:02x}{b:02x}'>■</span>"));
                })),
            );
        }
        if i == 0 && checks.is_some() {
            let check = gtk::CellRendererToggle::new();
            TreeViewColumnExt::pack_start(&col, &check, false);
            TreeViewColumnExt::add_attribute(&col, &check, "active", checked as i32);
            let store = store.clone();
            let flip = move |path: &gtk::TreePath| {
                if let Some(iter) = store.iter(path) {
                    let on = store.value(&iter, checked as i32).get::<bool>().unwrap_or(false);
                    store.set_value(&iter, checked, &(!on).to_value());
                }
            };
            let toggle = flip.clone();
            check.connect_toggled(move |_, path| toggle(&path));
            tree.connect_key_press_event(move |tree, event| {
                if event.keyval() == gdk::keys::constants::space {
                    if let Some((model, iter)) = tree.selection().selected() {
                        if let Some(path) = model.path(&iter) {
                            flip(&path);
                            return glib::Propagation::Stop;
                        }
                    }
                }
                glib::Propagation::Proceed
            });
        }
        let cell = gtk::CellRendererText::new();
        cell.set_padding(5, 4);
        cell.set_single_paragraph_mode(true);
        cell.set_ellipsize(gtk::pango::EllipsizeMode::End);
        TreeViewColumnExt::pack_start(&col, &cell, true);
        TreeViewColumnExt::add_attribute(&col, &cell, "text", i as i32);
        tree.append_column(&col);
    }
    let sc = scroll(&tree);
    sc.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    sc.set_shadow_type(gtk::ShadowType::In);
    sc.set_size_request(-1, height);
    area.add(&sc);
    if let Some(i) = selected.filter(|i| *i < grid.rows.len()) {
        let path = gtk::TreePath::from_indicesv(&[i as i32]);
        tree.set_cursor(&path, None::<&gtk::TreeViewColumn>, false);
        tree.scroll_to_cell(Some(&path), None::<&gtk::TreeViewColumn>, true, 0.5, 0.);
        tree.grab_focus();
    }
    if checks.is_some() {
        Box::new(move || {
            (0..store.iter_n_children(None))
                .filter_map(|i| store.iter_nth_child(None, i))
                .map(|iter| if store.value(&iter, checked as i32).get::<bool>().unwrap_or(false) { '1' } else { '0' })
                .collect()
        })
    } else {
        Box::new(move || {
            tree.selection()
                .selected()
                .and_then(|(model, iter)| model.path(&iter))
                .and_then(|path| path.indices().first().map(ToString::to_string))
                .unwrap_or_default()
        })
    }
}

/// Add controls and return how to read each value. Buttons report a press after storing their name.
fn add_fields(area: &Panel, owner: &gtk::Window, fields: &[Field], pressed: impl Fn() + 'static) -> Values {
    let pressed = Rc::new(pressed);
    let mut read = Vec::<Box<dyn Fn() -> String>>::new();
    for field in fields {
        match field {
            Field::List(name, grid, selected, height) => {
                area.add(&label(name, "field"));
                read.push(form_table(area, grid, *height, Some(*selected), None));
            }
            Field::Checks(name, grid, checks) => {
                area.add(&label(name, "field"));
                read.push(form_table(area, grid, grid.check_height.unwrap_or(200), None, Some(checks)));
            }
            Field::History(_) => unreachable!("only in a window with a side menu"),
            Field::Buttons(names) => {
                let buttons = Panel::new(Horizontal, 6);
                let clicked = Rc::new(RefCell::new(String::new()));
                for &name in *names {
                    let button = gtk::Button::with_label(name);
                    press_button(&button);
                    let activate = clicked.clone();
                    let pressed = pressed.clone();
                    button.connect_clicked(move |button| {
                        *activate.borrow_mut() = button.label().unwrap_or_default().into();
                        pressed();
                    });
                    buttons.add(&button);
                }
                area.add(&buttons);
                read.push(Box::new(move || clicked.borrow().clone()));
            }
            Field::Table(table, rows, picks) => read.push(rows::add_table(area, *table, rows, picks.clone())),
            Field::Check(name, active) | Field::Toggle(name, active) => {
                let check = gtk::CheckButton::with_label(name);
                press_button(&check);
                check.set_active(*active);
                if matches!(field, Field::Toggle(..)) {
                    let pressed = pressed.clone();
                    check.connect_toggled(move |_| pressed());
                }
                area.add(&check);
                read.push(Box::new(move || check.is_active().to_string()));
            }
            Field::Meter(name, value, parts) => {
                let line = Panel::new(Horizontal, 12);
                line.pack_start(&label(name, "meter-name"), false, false, 0);
                line.pack_end(&label(value, "meter-value"), false, false, 0);
                area.add(&line);
                if let Some(&meter) = *parts {
                    let bar = gtk::DrawingArea::new();
                    bar.set_height_request(crate::graph::METER_HEIGHT);
                    bar.connect_draw(move |area, dc| {
                        for (left, right, (r, g, b)) in meter.segments(area.allocated_width()) {
                            dc.set_source_rgb(f64::from(r) / 255., f64::from(g) / 255., f64::from(b) / 255.);
                            dc.rectangle(left.into(), 0., (right - left).into(), area.allocated_height().into());
                            let _ = dc.fill();
                        }
                        glib::Propagation::Proceed
                    });
                    area.add(&bar);
                    let legend = Panel::new(Horizontal, 18);
                    for (name, (r, g, b), count) in meter.0 {
                        let key = label("", "meter-value");
                        key.set_markup(&format!("<span foreground='#{r:02x}{g:02x}{b:02x}'>■</span>  {name}"));
                        accessible_name(&key, &format!("{name}: {count}"));
                        legend.pack_start(&key, false, false, 0);
                    }
                    area.add(&legend);
                }
                read.push(Box::new(String::new));
            }
            Field::Facts(rows) => {
                let facts = Panel::new(Vertical, 0);
                facts.set_margin_top(4);
                facts.set_margin_bottom(4);
                for [name, value] in *rows {
                    let line = Panel::new(Horizontal, 0);
                    line.style_context().add_class("fact");
                    let name = label(name, "fact-name");
                    name.set_size_request(190, -1);
                    line.pack_start(&name, false, false, 0);
                    line.pack_start(&label(value, "fact-value"), true, true, 0);
                    facts.add(&line);
                }
                area.add(&facts);
                read.push(Box::new(String::new));
            }
            Field::Read(text) => {
                let view = gtk::TextView::new();
                view.set_editable(false);
                view.set_monospace(true);
                view.set_wrap_mode(gtk::WrapMode::WordChar);
                view.buffer().unwrap().set_text(text.trim_end());
                let sc = scroll(&view);
                sc.set_size_request(-1, read_height(text, 250));
                area.add(&sc);
                read.push(Box::new(String::new));
            }
            Field::Choice(name, options) => {
                area.add(&label(name, "field"));
                let combo = gtk::ComboBoxText::new();
                for o in options {
                    combo.append_text(o);
                }
                combo.set_active(Some(0));
                area.add(&combo);
                read.push(Box::new(move || combo.active_text().unwrap_or_default().into()));
            }
            Field::Path(name, value) | Field::Copyable(name, value, _) => {
                area.add(&label(name, "field"));
                let entry = gtk::Entry::new();
                entry.set_editable(false);
                entry.set_text(value);
                entry.style_context().add_class("fixed");
                entry.set_activates_default(true);
                if let Field::Copyable(_, _, copied) = field {
                    let row = Panel::new(Horizontal, 6);
                    row.pack_start(&entry, true, true, 0);
                    let button = gtk::Button::with_label(if *copied { "✓" } else { Field::COPY });
                    if !copied {
                        button.set_image(Some(&gtk::Image::from_icon_name(
                            Some("edit-copy-symbolic"),
                            gtk::IconSize::Button,
                        )));
                        button.set_always_show_image(true);
                    }
                    button.set_size_request(96, -1);
                    accessible_name(&button, &format!("Copy {name}"));
                    press_button(&button);
                    let clicked = Rc::new(Cell::new(false));
                    let (flag, pressed) = (clicked.clone(), pressed.clone());
                    button.connect_clicked(move |_| {
                        flag.set(true);
                        pressed();
                    });
                    row.pack_start(&button, false, false, 0);
                    area.add(&row);
                    read.push(Box::new(move || if clicked.get() { Field::COPY.to_owned() } else { String::new() }));
                } else {
                    area.add(&entry);
                    read.push(Box::new(String::new));
                }
            }
            Field::Folder { label: name, value: current, reset, default } => {
                area.add(&label(name, "field"));
                let row = Panel::new(Horizontal, 6);
                let entry = gtk::Entry::new();
                entry.set_text(current);
                entry.set_activates_default(true);
                row.pack_start(&entry, true, true, 0);
                let browse = gtk::Button::with_label("Browse…");
                press_button(&browse);
                let weak = owner.downgrade();
                let path = entry.clone();
                browse.connect_clicked(move |_| {
                    let Some(dialog) = weak.upgrade() else { return };
                    let picker = gtk::FileChooserNative::new(
                        Some("Choose folder"),
                        Some(&dialog),
                        gtk::FileChooserAction::SelectFolder,
                        Some("Select"),
                        Some("Cancel"),
                    );
                    if !path.text().is_empty() {
                        picker.set_current_folder(std::path::Path::new(path.text().as_str()));
                    }
                    if picker.run() == ResponseType::Accept {
                        if let Some(folder) = picker.filename() {
                            path.set_text(&folder.to_string_lossy());
                            path.grab_focus();
                        }
                    }
                });
                row.add(&browse);
                let reset = gtk::Button::with_label(reset);
                press_button(&reset);
                let path = entry.clone();
                let default = default.to_string();
                reset.connect_clicked(move |_| {
                    path.set_text(&default);
                    path.grab_focus();
                });
                row.add(&reset);
                area.add(&row);
                entry.grab_focus();
                read.push(Box::new(move || entry.text().into()));
            }
            Field::Limit(name, value, limit) => {
                area.add(&label(name, "field"));
                let row = Panel::new(Horizontal, 12);
                row.set_margin_bottom(8);
                let slider = gtk::Scale::with_range(Horizontal, 0., limit.end() as f64, 1.);
                slider.set_draw_value(false);
                slider.set_round_digits(0);
                slider.set_increments(1., 5.);
                for at in [0, limit.end()] {
                    slider.add_mark(at as f64, gtk::PositionType::Bottom, Some(&limit.text(at)));
                }
                let entry = gtk::Entry::new();
                entry.set_width_chars(11);
                entry.set_max_width_chars(11);
                entry.set_valign(gtk::Align::Start);
                entry.set_activates_default(true);
                entry.set_text(value);
                slider.set_value(limit.position(value).unwrap_or(limit.end()) as f64);
                let (track, scale) = (slider.clone(), (*limit).clone());
                entry.connect_changed(move |e| {
                    if let Some(at) = scale.position(&e.text()) {
                        track.set_value(at as f64);
                    }
                });
                let (field, scale) = (entry.clone(), (*limit).clone());
                let settle = move |slider: &gtk::Scale| {
                    if let Some(text) = scale.settle(&field.text(), slider.value().round() as usize) {
                        field.set_text(&text);
                    }
                };
                drag_slider(&slider, settle.clone());
                // Keys and the wheel, once they moved the slider.
                slider.connect_change_value(move |slider, _, _| {
                    let (slider, settle) = (slider.clone(), settle.clone());
                    glib::idle_add_local_once(move || settle(&slider));
                    glib::Propagation::Proceed
                });
                row.pack_start(&slider, true, true, 0);
                row.pack_start(&entry, false, false, 0);
                area.add(&row);
                if let Some(data) = &limit.allocation {
                    let summary = label("", "field");
                    let bar = gtk::DrawingArea::new();
                    bar.set_height_request(crate::graph::METER_HEIGHT);
                    area.add(&summary);
                    area.add(&bar);
                    let (scale, data) = ((*limit).clone(), data.clone());
                    let cap = Rc::new(Cell::new(None));
                    let update = {
                        let (bar, cap, data) = (bar.clone(), cap.clone(), data.clone());
                        move |edit: &gtk::Entry| {
                            let current = scale.parse(&edit.text()).ok();
                            cap.set(current);
                            summary.set_text(
                                &current
                                    .map_or_else(|| "Enter a storage limit or Max".to_string(), |n| data.summary(n)),
                            );
                            bar.queue_draw();
                        }
                    };
                    update(&entry);
                    entry.connect_changed(update);
                    bar.connect_draw(move |area, dc| {
                        if let Some(limit) = cap.get() {
                            for (left, right, (r, g, b)) in data.segments(limit, area.allocated_width()) {
                                dc.set_source_rgb(f64::from(r) / 255., f64::from(g) / 255., f64::from(b) / 255.);
                                dc.rectangle(left.into(), 0., (right - left).into(), area.allocated_height().into());
                                let _ = dc.fill();
                            }
                        }
                        glib::Propagation::Proceed
                    });
                }
                if read.is_empty() {
                    entry.grab_focus();
                }
                read.push(Box::new(move || entry.text().into()));
            }
            Field::Heading(name) => {
                area.add(&label(name, "meter-name"));
                read.push(Box::new(String::new));
            }
            Field::Row(name, value, editor) => {
                let row = Panel::new(gtk::Orientation::Horizontal, 12);
                let title = label(name, "field");
                title.set_size_request(295, -1);
                row.pack_start(&title, false, false, 0);
                if let Editor::Choice(items) = editor {
                    let combo = gtk::ComboBoxText::new();
                    for item in items {
                        combo.append_text(item);
                    }
                    combo.set_active(items.iter().position(|s| s == value).map(|i| i as u32));
                    row.pack_start(&combo, true, true, 0);
                    read.push(Box::new(move || combo.active_text().unwrap_or_default().into()));
                } else {
                    let entry = gtk::Entry::new();
                    EntryExt::set_visibility(&entry, !matches!(editor, Editor::Password));
                    entry.set_text(value);
                    entry.set_activates_default(true);
                    row.pack_start(&entry, true, true, 0);
                    read.push(Box::new(move || entry.text().into()));
                }
                area.add(&row);
            }
            Field::Text(name, _) | Field::IndexId(name, _) | Field::Secret(name) => {
                area.add(&label(name, "field"));
                let entry = gtk::Entry::new();
                if let Field::Text(_, initial) | Field::IndexId(_, initial) = field {
                    entry.set_text(initial);
                    if Field::is_search(fields) {
                        entry.set_placeholder_text(Some(crate::filters::KEYWORDS_HINT));
                        entry.set_icon_from_icon_name(gtk::EntryIconPosition::Primary, Some("edit-find-symbolic"));
                    }
                } else {
                    EntryExt::set_visibility(&entry, false);
                }
                entry.set_activates_default(true);
                area.add(&entry);
                if matches!(field, Field::IndexId(..)) {
                    let warning = label(crate::controller::follow_warning(&entry.text()), "key-warning");
                    area.add(&warning);
                    entry.connect_changed(move |entry| {
                        let input = entry.text();
                        let trimmed = input.trim();
                        if trimmed.len() != input.len() {
                            entry.set_text(trimmed);
                            entry.set_position(-1);
                        }
                        warning.set_text(crate::controller::follow_warning(trimmed));
                    });
                }
                if read.is_empty() {
                    entry.grab_focus();
                }
                read.push(Box::new(move || entry.text().into()));
            }
        }
    }
    read
}

/// Tabs that choose the rows of a menu, and follow it.
fn tab_strip(menu: &gtk::ListBox, names: &[&str]) -> Panel {
    let strip = Panel::new(Horizontal, 0);
    strip.set_widget_name("tabs");
    strip.set_homogeneous(true);
    let mut group = None::<gtk::RadioButton>;
    for (i, name) in names.iter().enumerate() {
        let tab = gtk::RadioButton::with_label(name);
        tab.join_group(group.as_ref());
        tab.set_mode(false);
        let list = menu.downgrade();
        tab.connect_toggled(move |tab| {
            if let Some(list) = list.upgrade().filter(|list| tab.is_active() && section_of(list) != i) {
                list.select_row(list.row_at_index(i as i32).as_ref());
            }
        });
        let own = tab.downgrade();
        menu.connect_row_selected(move |_, row| {
            if let Some(tab) = own.upgrade().filter(|_| row.is_some_and(|row| row.index() == i as i32)) {
                tab.set_active(true);
            }
        });
        strip.pack_start(&tab, true, true, 0);
        group = Some(tab);
    }
    // The arrow keys go on to the next tab, as in the side menu.
    let list = menu.downgrade();
    let count = names.len();
    strip.connect_key_press_event(move |strip, event| {
        use gdk::keys::constants as key;
        let Some(list) = list.upgrade() else { return glib::Propagation::Proceed };
        let at = section_of(&list);
        let next = match event.keyval() {
            key::Left | key::KP_Left => at.saturating_sub(1),
            key::Right | key::KP_Right => (at + 1).min(count - 1),
            _ => return glib::Propagation::Proceed,
        };
        if let Some(tab) = strip.children().get(next) {
            tab.grab_focus();
        }
        list.select_row(list.row_at_index(next as i32).as_ref());
        glib::Propagation::Stop
    });
    strip
}

fn section_of(menu: &gtk::ListBox) -> usize {
    menu.selected_row().map_or(0, |row| row.index() as usize)
}

type Sidebar = Vec<(Item, String)>;
type DownloadOptions = Rc<RefCell<Vec<(Action, String)>>>;

/// Gives a cell its part of a row.
type Draw = Rc<dyn Fn(&gtk::CellRenderer, &Row)>;

/// What the cells of the list show.
#[derive(Default)]
struct Shown {
    files: Cell<bool>,
    transfers: Cell<bool>,
    group: RefCell<TransferSelection>,
    transfers_paused: Cell<bool>,
    rows: RefCell<Rows>,
    catalog: RefCell<Option<Arc<Catalog>>>,
}

impl Shown {
    /// None if the row is not there, or still being read.
    fn row(&self, i: Option<usize>) -> Option<Arc<Row>> {
        self.rows.borrow().arc(i?).cloned()
    }
}

/// Stands for a row that takes long to read.
fn unread() -> Arc<Row> {
    let mut row = Row::default();
    row.cells[0] = UNREAD.into();
    row.into()
}

/// The form of the page on the screen.
struct PageForm {
    page: Page,
    panel: Panel,
    submit: gtk::Button,
    keys: Option<Rc<create::Keys>>,
    read: Rc<Values>,
}

impl PageForm {
    /// The values are those of the form it replaces.
    fn new(bus: &Bus, window: &gtk::Window, page: &Page, catalog: &Catalog, values: &[String]) -> Option<Self> {
        let (fields, ok) = page_form(page)?;
        let shown = with_values(&fields, values);
        let panel = Panel::new(Vertical, 9);
        panel.set_size_request(544, -1);
        panel.set_halign(gtk::Align::Start);
        panel.set_valign(gtk::Align::Start);
        panel.set_margin_top(8);
        let mut read = add_fields(&panel, window, &shown, || ());
        let keys = (*page == Page::Create).then(|| {
            panel.set_size_request(656, -1);
            panel.set_halign(gtk::Align::Fill);
            let keys = create::Keys::new(&panel, bus, catalog, values);
            let table = keys.clone();
            read.push(Box::new(move || table.value()));
            keys
        });
        let read = Rc::new(read);
        let submit = gtk::Button::with_label(ok);
        press_button(&submit);
        submit.style_context().add_class("primary");
        submit.set_halign(gtk::Align::Start);
        submit.set_margin_top(6);
        submit.set_can_default(true);
        let (bus, own, typed) = (bus.clone(), page.clone(), read.clone());
        submit.connect_clicked(move |_| {
            let values: Vec<_> = typed.iter().map(|value| value()).collect();
            bus.send(Event::Submit(own.clone(), values.into()));
        });
        panel.add(&submit);
        panel.show_all();
        Some(Self { page: page.clone(), panel, submit, keys, read })
    }
}

struct Linux {
    window: gtk::Window,
    bus: Bus,
    nav: gtk::ListBox,
    pages: Rc<RefCell<Sidebar>>,
    /// Whether each page in the sidebar needs a key.
    marks: RefCell<Vec<bool>>,
    shields: Rc<shields::Areas>,
    title: gtk::Label,
    subtitle: gtk::Label,
    tools: Panel,
    /// Works on the selected row.
    download: gtk::Button,
    /// The sidebar and what is right of it.
    root: gtk::Paned,
    search: gtk::SearchEntry,
    /// The search box with its button.
    searching: Panel,
    /// Text that waits to be searched for.
    typing: Rc<RefCell<Option<glib::SourceId>>>,
    blocked: Rc<Cell<bool>>,
    tray: Option<glib::Object>,
    list: Rc<long::Long>,
    shown: Rc<Shown>,
    /// Buttons for the selected row.
    selection: Panel,
    foot: Panel,
    checks: Rc<shell::Checks>,
    offered: RefCell<(Option<usize>, Vec<Action>)>,
    pane: Rc<pane::Pane>,
    stack: gtk::Stack,
    form: RefCell<Option<PageForm>>,
    empty_title: gtk::Label,
    empty_hint: gtk::Label,
    empty_icon: gtk::Image,
    empty_actions: Panel,
    range: gtk::Label,
    headers: RefCell<Vec<crate::columns::Header>>,
    tint: Tint,
    widths: Rc<RefCell<Vec<i32>>>,
    download_options: DownloadOptions,
    peers: gtk::Label,
    status: gtk::Label,
    previous: RefCell<Option<Location>>,
    /// The settings window while it is open.
    dialog: RefCell<Option<gtk::Window>>,
    preview: Rc<preview::Preview>,
}

impl Linux {
    fn new(bus: Bus) -> Self {
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title("Nova");
        let icon =
            gtk::gdk_pixbuf::Pixbuf::from_read(std::io::Cursor::new(include_bytes!("../icons/nova.png"))).unwrap();
        window.set_icon(Some(&icon));
        window.set_default_size(1100, 710);
        window.set_size_request(960, 565);
        window.set_position(gtk::WindowPosition::Center);
        window.connect_destroy(|_| gtk::main_quit());
        let root = gtk::Paned::new(Horizontal);
        root.set_widget_name("nova");
        let frame = Panel::new(Vertical, 0);
        let (bar, checks, tray) = shell::install(&window, &bus, &icon);
        frame.pack_start(&bar, false, false, 0);
        window.add(&frame);
        let sidebar = Panel::new(Vertical, 0);
        sidebar.set_widget_name("sidebar");
        sidebar.set_size_request(crate::layout::NARROWEST, -1);
        root.pack1(&sidebar, false, false);
        root.set_position(crate::layout::SIDEBAR);
        root.connect_position_notify(|root| root.set_position(root.position().min(crate::layout::WIDEST)));
        let nav = gtk::ListBox::new();
        tab_leaves(&nav);
        on_press(&nav, |list, event| {
            if let Some(row) = list.row_at_y(event.position().1 as i32).filter(|r| r.is_activatable()) {
                row.grab_focus();
                if row.is_selected() {
                    row.emit_activate();
                } else {
                    list.select_row(Some(&row));
                }
            }
        });
        // The arrow keys show pages while the keyboard stays here.
        let browsing = Rc::new(Cell::new(false));
        let browse = browsing.clone();
        nav.connect_key_press_event(move |list, event| {
            use gdk::keys::constants as key;
            let step = match event.keyval() {
                key::Up | key::KP_Up => -1,
                key::Down | key::KP_Down => 1,
                _ => return glib::Propagation::Proceed,
            };
            // Step over the rows that are not pages.
            let mut at = list.selected_row().map_or(-1, |row| row.index()) + step;
            while let Some(row) = list.row_at_index(at).filter(|_| at >= 0) {
                if row.is_selectable() {
                    row.grab_focus();
                    browse.set(true);
                    list.select_row(Some(&row));
                    browse.set(false);
                    break;
                }
                at += step;
            }
            glib::Propagation::Stop
        });
        let pages = Rc::new(RefCell::new(Sidebar::new()));
        let nav_pages = pages.clone();
        let channel = bus.clone();
        nav.connect_row_activated(move |_, row| match nav_pages.borrow().get(row.index() as usize) {
            Some((Item::Page(p), _)) if browsing.get() => channel.send(Event::Browse(p.clone())),
            Some((Item::Page(p), _)) => channel.send(Event::Go(p.clone())),
            _ => (),
        });
        // Drawing a page selects its row too.
        let blocked = Rc::new(Cell::new(false));
        let guard = blocked.clone();
        nav.connect_row_selected(move |_, row| {
            if let Some(row) = row.filter(|_| !guard.get()) {
                row.emit_activate();
            }
        });
        nav.set_widget_name("navigation");
        sidebar.pack_start(&scroll(&nav), true, true, 0);
        let peers = label("Discovering peers…", "network");
        let network = gtk::Button::new();
        press_button(&network);
        network.set_widget_name("network");
        network.add(&peers);
        let channel = bus.clone();
        network.connect_clicked(move |_| channel.send(Event::Go(Page::Peers)));

        let main = Panel::new(Vertical, 6);
        main.set_widget_name("content");
        main.set_size_request(crate::layout::CONTENT, -1);
        root.pack2(&main, true, false);
        let preview = preview::Preview::new(&root, &main);
        frame.pack_start(preview.widget(), true, true, 0);
        // A video must not go on in the tray.
        let shown = Rc::downgrade(&preview);
        window.connect_hide(move |_| {
            if let Some(preview) = shown.upgrade() {
                preview.rest();
            }
        });
        let header = Panel::new(Horizontal, 8);
        let title = label("All files", "title");
        let subtitle = label("Opening library…", "muted");
        header.pack_start(&title, true, true, 0);
        let tools = Panel::new(Horizontal, 7);
        tools.set_valign(gtk::Align::Center);
        header.pack_end(&tools, false, false, 0);
        let download = gtk::Button::with_label(Action::Download.label());
        press_button(&download);
        download.set_valign(gtk::Align::Center);
        download.set_sensitive(false);
        download.set_no_show_all(true);
        header.pack_end(&download, false, false, 0);
        let top = Panel::new(Vertical, 1);
        top.add(&header);
        top.add(&subtitle);
        main.pack_start(&top, false, false, 0);
        let search = gtk::SearchEntry::new();
        let channel = bus.clone();
        let guard = blocked.clone();
        search.set_placeholder_text(Some("Search files   ·   tags:live   rating>=8   sort:rating-desc"));
        // The entry's own delay is skipped when it is empty for a moment, as while a selection is replaced.
        let typing = Rc::new(RefCell::new(None::<glib::SourceId>));
        let wait = typing.clone();
        search.connect_changed(move |s| {
            if let Some(timer) = wait.take() {
                timer.remove();
            }
            if guard.get() {
                return;
            }
            let (channel, entry, done) = (channel.clone(), s.clone(), wait.clone());
            let delay = std::time::Duration::from_millis(180);
            wait.replace(Some(glib::timeout_add_local_once(delay, move || {
                done.take();
                channel.send(Event::Search(entry.text().into()));
            })));
        });
        search.connect_stop_search(|s| s.set_text(""));
        let advanced = gtk::Button::with_label(Action::AdvancedSearch.label());
        press_button(&advanced);
        let (channel, entry, waiting) = (bus.clone(), search.clone(), typing.clone());
        advanced.connect_clicked(move |_| {
            // Whatever was typed last may still wait.
            if let Some(timer) = waiting.take() {
                timer.remove();
                channel.send(Event::Search(entry.text().into()));
            }
            channel.send(Event::Run(Action::AdvancedSearch, None));
        });
        let searching = Panel::new(Horizontal, 6);
        searching.pack_start(&search, true, true, 0);
        searching.pack_start(&advanced, false, false, 0);
        main.pack_start(&searching, false, false, 0);

        let stack = gtk::Stack::new();
        // The list can be lower than the note that is shown instead of it.
        stack.set_vhomogeneous(false);
        let empty = Panel::new(Vertical, 9);
        empty.set_halign(gtk::Align::Center);
        empty.set_valign(gtk::Align::Center);
        let empty_icon = gtk::Image::new();
        empty_icon.set_pixel_size(48);
        empty_icon.style_context().add_class("art");
        empty.add(&empty_icon);
        let empty_title = label("", "empty-title");
        let empty_hint = label("", "muted");
        empty_title.set_xalign(0.5);
        empty_hint.set_xalign(0.5);
        empty.add(&empty_title);
        empty.add(&empty_hint);
        let empty_actions = Panel::new(Horizontal, 8);
        empty_actions.set_halign(gtk::Align::Center);
        empty_actions.set_margin_top(14);
        empty.add(&empty_actions);
        let empty_area = gtk::EventBox::new();
        empty_area.set_visible_window(false);
        empty_area.add(&empty);
        stack.add_named(&empty_area, "empty");

        let list = long::Long::new();
        let tree = list.tree.clone();
        let shown = Rc::new(Shown::default());
        page_menu(&nav, &pages, &shown, &bus);
        let tint = Tint::watch(&tree);
        let (on_empty, channel) = (shown.clone(), bus.clone());
        empty_area.connect_button_press_event(move |_, event| {
            if event.button() == 3 && on_empty.files.get() {
                columns::menu(&channel, gtk::Menu::new()).popup_at_pointer(Some(event));
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        tree.set_fixed_height_mode(true);
        let (rows, channel, place) = (shown.clone(), bus.clone(), Rc::downgrade(&list));
        list.on_seen(move |seen| {
            let picked = place.upgrade().and_then(|l| l.picked());
            if rows.rows.borrow_mut().reach(seen, picked, &channel) {
                if let Some(list) = place.upgrade() {
                    list.tree.queue_draw();
                }
            }
        });
        let widths = Rc::new(RefCell::new(Vec::new()));
        let now = widths.clone();
        keep_widths(&tree, 0, move || now.borrow().clone());
        let table = list.frame.clone();
        table.set_widget_name("results");
        stack.add_named(&table, "table");
        let download_options = DownloadOptions::default();
        let table = list.clone();
        let pane = pane::Pane::new(&bus, &stack, move || table.picked(), download_options.clone(), &preview);
        main.pack_start(&pane.split, true, true, 0);

        let foot = Panel::new(Horizontal, 6);
        foot.set_height_request(28);
        foot.set_no_show_all(true);
        let selection = Panel::new(Horizontal, 6);
        let channel = bus.clone();
        let (rows, beside) = (shown.clone(), Rc::downgrade(&preview));
        list.on_pick(move |row| {
            if !row.is_some_and(|i| rows.group.borrow().contains(i)) {
                rows.group.take();
            }
            channel.send(Event::Select(row));
            let file = rows.row(row).filter(|row| row.actions.contains(&Action::Preview));
            if let (Some(file), Some(preview)) = (file, beside.upgrade()) {
                preview.expect(file.cell(0));
            }
        });
        let channel = bus.clone();
        let (place, rows) = (Rc::downgrade(&list), shown.clone());
        let destinations = download_options.clone();
        let menu_for = Rc::new(move |at: Option<usize>| {
            let Some((at, row)) = at.zip(rows.row(at)) else {
                return rows.files.get().then(|| columns::menu(&channel, gtk::Menu::new()));
            };
            let actions = rows.group.borrow().menu(&rows.rows.borrow(), at, &row.actions);
            let (bus, rows, key) = (channel.clone(), rows.clone(), row.key());
            let catalog = rows.catalog.borrow().clone();
            let add = row.file.as_ref().zip(catalog).map_or(vec![], |(hit, c)| c.add_options(hit));
            if !rows.files.get() && actions.is_empty() && add.is_empty() {
                return None;
            }
            let files = rows.files.get();
            let menu = row_menu(&actions, &destinations.borrow(), &add, move |action| {
                // A refresh can move or remove the row while the menu is open.
                if let Some(row) = rows.rows.borrow().position(&key) {
                    bus.send(Event::Run(action, Some(row)));
                }
            });
            Some(if files { columns::menu(&channel, menu) } else { menu })
        });
        let (open, list_of) = (menu_for.clone(), place.clone());
        tree.connect_popup_menu(move |tree| {
            let Some(list) = list_of.upgrade() else { return false };
            let Some(menu) = open(list.picked()) else { return false };
            if let Some(row) = list.picked() {
                list.pick(row);
                return popup_at_row(tree, &menu);
            }
            menu.popup_at_widget(tree, gdk::Gravity::NorthWest, gdk::Gravity::NorthWest, None);
            menu.select_first(false);
            true
        });
        let rows = shown.clone();
        let list_of = place.clone();
        tree.connect_button_press_event(move |tree, event| {
            let Some(list) = list_of.upgrade() else { return glib::Propagation::Proceed };
            if rows.transfers.get()
                && event.window() == tree.bin_window()
                && event.event_type() == gdk::EventType::ButtonPress
            {
                let (x, y) = event.position();
                let at = tree.path_at_pos(x as i32, y as i32).and_then(|p| list.at(&p.0?));
                let toggle = event.state().contains(gdk::ModifierType::CONTROL_MASK);
                let shift = event.state().contains(gdk::ModifierType::SHIFT_MASK);
                if let Some(at) = at.filter(|_| event.button() == 1 && (toggle || shift)) {
                    tree.grab_focus();
                    let focus = rows.group.borrow_mut().click(list.picked(), at, toggle, shift);
                    if let Some(focus) = focus {
                        list.pick(focus)
                    } else {
                        tree.selection().unselect_all()
                    }
                    tree.queue_draw();
                    return glib::Propagation::Stop;
                }
                if event.button() == 1 || !at.is_some_and(|i| rows.group.borrow().contains(i)) {
                    rows.group.take();
                    tree.queue_draw();
                }
            }
            if event.button() != 3 || event.window() != tree.bin_window() {
                return press_row(tree, event, None);
            }
            let (x, y) = event.position();
            let path = tree.path_at_pos(x as i32, y as i32).and_then(|p| p.0);
            let at = path.as_ref().and_then(|path| list.at(path));
            if let Some(path) = path {
                tree.grab_focus();
                if !at.is_some_and(|i| rows.group.borrow().contains(i)) {
                    gtk::prelude::TreeViewExt::set_cursor(tree, &path, None::<&gtk::TreeViewColumn>, false);
                }
            }
            if let Some(menu) = menu_for(at) {
                menu.popup_at_pointer(Some(event));
            }
            glib::Propagation::Stop
        });
        let (channel, rows) = (bus.clone(), shown.clone());
        tree.connect_row_activated(move |tree, path, _| {
            let row = place.upgrade().and_then(|l| l.at(path));
            let files = tree.style_context().has_class("files");
            if let Some(a) = rows.row(row).and_then(|r| r.activation(files)) {
                channel.send(Event::Run(a, row));
            }
        });
        let range = label("", "muted");
        foot.pack_start(&selection, false, false, 0);
        main.pack_start(&foot, false, false, 0);
        let line = Panel::new(Horizontal, 10);
        line.set_widget_name("status");
        let status = label("Opening library…", "muted");
        line.pack_start(&status, true, true, 0);
        line.pack_end(&network, false, false, 0);
        line.pack_end(&range, false, false, 8);
        frame.pack_end(&line, false, false, 0);

        let channel = bus.clone();
        let entry = search.clone();
        let table = list.clone();
        window.connect_key_press_event(move |_, key| {
            use gdk::keys::constants as key;
            let ctrl = key.state().contains(gdk::ModifierType::CONTROL_MASK);
            let event = match (ctrl, key.keyval().to_lower()) {
                (true, key::l) if WidgetExt::is_visible(&entry) => {
                    entry.grab_focus();
                    entry.select_region(0, -1);
                    return glib::Propagation::Stop;
                }
                (false, key::Delete) if table.tree.has_focus() => Event::Run(Action::Remove, table.picked()),
                _ => return glib::Propagation::Proceed,
            };
            channel.send(event);
            glib::Propagation::Stop
        });
        let (channel, table) = (bus.clone(), list.clone());
        download.connect_clicked(move |_| channel.send(Event::Run(Action::Download, table.picked())));
        Self {
            window,
            bus,
            nav,
            pages,
            marks: RefCell::default(),
            shields: Rc::default(),
            title,
            subtitle,
            tools,
            download,
            root,
            search,
            searching,
            typing,
            blocked,
            tray,
            list,
            shown,
            selection,
            foot,
            checks,
            offered: RefCell::default(),
            pane,
            stack,
            form: RefCell::default(),
            empty_title,
            empty_hint,
            empty_icon,
            empty_actions,
            range,
            tint,
            headers: RefCell::default(),
            widths,
            download_options,
            peers,
            status,
            previous: RefCell::new(None),
            dialog: RefCell::new(None),
            preview,
        }
    }

    fn rebuild_columns(&self, screen: &Screen) {
        let (list, shown, bus, tint) = (&self.list, &self.shown, &self.bus, &self.tint);
        let tree = &list.tree;
        for column in tree.columns() {
            tree.remove_column(&column);
        }
        // Every cell reads its row here and gets the color of it.
        let draw = |col: &gtk::TreeViewColumn, cell: &gtk::CellRenderer, set: Draw| {
            let (list, shown, tint) = (Rc::downgrade(list), shown.clone(), tint.clone());
            let data = move |_: &gtk::TreeViewColumn,
                             cell: &gtk::CellRenderer,
                             model: &gtk::TreeModel,
                             iter: &gtk::TreeIter| {
                let at = list.upgrade().and_then(|l| l.place(model, iter));
                let row = shown.row(at).unwrap_or_else(unread);
                let background = if at.is_some_and(|i| shown.group.borrow().contains(i)) {
                    Some(format!("#{:06x}", SELECTED))
                } else {
                    tint.color(row.tone(), model, iter)
                };
                cell.set_cell_background(background.as_deref());
                set(cell, &row);
            };
            TreeViewColumnExt::set_cell_data_func(col, cell, Some(Box::new(data)));
        };
        for (i, header) in screen.columns.iter().enumerate() {
            let slot = header.slot;
            let w = header.width(&screen.location.page);
            let col = gtk::TreeViewColumn::new();
            col.set_resizable(true);
            col.set_expand(i == 0);
            col.set_sizing(gtk::TreeViewColumnSizing::Fixed);
            col.set_fixed_width(w.max(76));
            col.set_min_width(76);
            col.set_clickable(true);
            tree.append_column(&col);
            if let Some(button) = col.button() {
                if screen.searchable() {
                    if slot == 0 {
                        button.style_context().add_class("file-name");
                    }
                    let channel = bus.clone();
                    button.connect_button_press_event(move |_, event| {
                        if event.button() == 3 {
                            columns::menu(&channel, gtk::Menu::new()).popup_at_pointer(Some(event));
                            return glib::Propagation::Stop;
                        }
                        glib::Propagation::Proceed
                    });
                }
                let channel = bus.clone();
                on_press(&button, move |_, _| channel.send(Event::Sort(i)));
            }
            if slot == PROGRESS && screen.has_progress() {
                let cell = bar::Bar::new();
                TreeViewColumnExt::pack_start(&col, &cell, true);
                let bar = cell.clone();
                draw(&col, cell.upcast_ref(), Rc::new(move |_, row| bar.set(row.progress_bar())));
                continue;
            }
            if slot == 0 && screen.has_icons() {
                let icon = gtk::CellRendererText::new();
                icon.set_visible(screen.has_progress());
                icon.set_fixed_size(22, -1);
                CellRendererExt::set_alignment(&icon, 0.5, 0.5);
                icon.set_foreground(Some("#087449"));
                icon.set_weight(700);
                icon.set_scale(1.15);
                TreeViewColumnExt::pack_start(&col, &icon, false);
                let set = |cell: &gtk::CellRenderer, row: &Row| {
                    let state = match row.download_state() {
                        Some(DownloadState::InProgress | DownloadState::Moving) => "↓",
                        Some(DownloadState::Complete) => "✓",
                        None => "",
                    };
                    cell.set_property("text", state);
                };
                draw(&col, icon.upcast_ref(), Rc::new(set));
                let kind = gtk::CellRendererPixbuf::new();
                kind.set_fixed_size(24, -1);
                TreeViewColumnExt::pack_start(&col, &kind, false);
                let set = |cell: &gtk::CellRenderer, row: &Row| {
                    let icon = match row.kind {
                        // It is still being read, or was removed since.
                        _ if row.cells[0].is_empty() || (row.cells[0] == UNREAD && row.actions.is_empty()) => None,
                        Kind::Index => Some("view-list-symbolic"),
                        Kind::Peer => Some("avatar-default-symbolic"),
                        kind => Some(pane::icon(kind == Kind::Folder)),
                    };
                    cell.set_property("icon-name", icon);
                };
                draw(&col, kind.upcast_ref(), Rc::new(set));
            }
            let cell = gtk::CellRendererText::new();
            cell.set_foreground(Some("#253650"));
            cell.set_padding(5, 2);
            cell.set_ellipsize(gtk::pango::EllipsizeMode::End);
            cell.set_single_paragraph_mode(true);
            gtk::prelude::TreeViewColumnExt::pack_start(&col, &cell, true);
            draw(&col, cell.upcast_ref(), Rc::new(move |cell, row| cell.set_property("text", row.cell(slot))));
            align(&col, if header.right(&screen.location.page) { 1. } else { 0. });
        }
        self.widths.replace(screen.columns.iter().map(|h| h.width(&screen.location.page)).collect());
        self.headers.replace(screen.columns.clone());
    }

    fn owner(&self) -> gtk::Window {
        self.dialog.borrow().clone().unwrap_or_else(|| self.window.clone())
    }

    /// Offer what can be done with the selected row.
    fn offer(&self) {
        let index = self.list.picked();
        let row = self.shown.row(index).unwrap_or_default();
        let style = self.list.tree.style_context();
        for (class, tone) in [("download-selected", Tone::Green), ("unpublished-selected", Tone::Amber)] {
            if row.tone() == tone {
                style.add_class(class);
            } else {
                style.remove_class(class);
            }
        }
        let now = (index, row.actions.clone());
        if self.offered.replace(now.clone()) == now {
            return;
        }
        let ready = row.actions.contains(&Action::Download);
        if !ready && self.download.has_focus() {
            self.list.tree.grab_focus();
        }
        self.download.set_sensitive(ready);
        clear(&self.selection);
        clear(&self.pane.buttons);
        let buttons = if WidgetExt::is_visible(&self.foot) { &self.selection } else { &self.pane.buttons };
        for a in row.bar() {
            buttons.add(&button(&self.bus, a, index, a == Action::FollowRow));
        }
        buttons.show_all();
    }

    /// Show the form of a page. The same page keeps what was typed.
    fn show_form(&self, page: &Page, catalog: &Catalog) {
        let mut values = zeroize::Zeroizing::new(vec![]);
        if let Some(form) = self.form.borrow().as_ref().filter(|form| form.page == *page) {
            if form.keys.as_ref().is_none_or(|keys| keys.options == crate::controller::create::options(catalog)) {
                return;
            }
            *values = form.read.iter().map(|value| value()).collect();
        }
        if let Some(old) = self.form.take() {
            let typing = old.panel.focus_child().is_some();
            self.stack.remove(&old.panel);
            // SAFETY: nothing uses the old form after this.
            unsafe { old.panel.destroy() };
            if let Some(row) = self.nav.selected_row().filter(|_| typing) {
                row.grab_focus();
            }
        }
        if let Some(form) = PageForm::new(&self.bus, &self.window, page, catalog, &values) {
            self.stack.add_named(&form.panel, "form");
            form.submit.grab_default();
            self.form.replace(Some(form));
        }
    }
}

fn is_transfers(location: &Location) -> bool {
    location.page == Page::Transfers
}

impl Ui for Linux {
    fn edit_columns(&self, picker: crate::columns::Picker) -> Option<Vec<crate::columns::Column>> {
        columns::edit(&self.owner(), picker)
    }
    fn transfer_selection(&self) -> Vec<usize> {
        self.shown.group.borrow().indices()
    }
    fn quit(&self) {
        gtk::main_quit();
    }
    fn transfers_paused(&self, paused: bool) {
        self.shown.transfers_paused.set(paused);
    }
    fn shields(&self, shields: &Shields) {
        self.shields.show(shields);
    }
    fn preview(&self, session: Arc<crate::preview::Session>) {
        if let Err(error) = self.preview.open(session) {
            self.alert(Action::Preview.label(), &error);
        }
    }
    fn draw(&self, s: &Screen) {
        let previous = self.previous.replace(Some(s.location.clone()));
        let keep = previous.as_ref().is_some_and(|p| p.same_list(&s.location));
        let transfers = is_transfers(&s.location);
        let old = self.shown.rows.replace(s.rows.clone());
        let selected = self.list.picked().filter(|_| keep);
        let selected = if transfers {
            crate::graph::selection(&old, selected, &s.rows)
        } else {
            find_again(&old, selected, &s.rows)
        };
        self.shown.transfers.set(transfers);
        self.shown.files.set(s.searchable());
        let selected = self.shown.group.borrow_mut().restore(&old, &s.rows, selected, keep && transfers);
        // Keep the first row in view where it is, unless that is the first one of all.
        let top = if previous.as_ref() != Some(&s.location) || old.is_empty() || self.list.at_top() {
            None
        } else {
            find_again(&old, Some(self.list.top()), &s.rows)
        };
        let navigation = s.catalog.navigation();
        let selected_page = navigation.iter().position(|(item, _)| item.page() == Some(&s.location.page));
        let locked = |(item, _): &(Item, _)| item.page().is_some_and(|p| s.catalog.is_locked(p));
        let marks: Vec<_> = navigation.iter().map(locked).collect();
        self.blocked.set(true);
        let rebuild = *self.pages.borrow() != navigation || *self.marks.borrow() != marks;
        let focused = self.nav.focus_child().is_some();
        if rebuild {
            clear(&self.nav);
            self.shields.clear();
            for ((item, name), locked) in navigation.iter().zip(&marks) {
                let row = gtk::ListBoxRow::new();
                row.set_selectable(item.page().is_some());
                let icon = match item {
                    Item::Page(Page::Library) => "folder-symbolic",
                    Item::Page(Page::Transfers) => "folder-download-symbolic",
                    Item::Page(Page::Peers) => "network-workgroup-symbolic",
                    Item::Page(Page::Index(_)) => "view-list-symbolic",
                    Item::Page(Page::Create) => "list-add-symbolic",
                    Item::Page(Page::Follow) => "insert-link-symbolic",
                    Item::Caption => {
                        row.set_activatable(false);
                        row.add(&label(name, "group"));
                        self.nav.add(&row);
                        continue;
                    }
                };
                let icon = gtk::Image::from_icon_name(Some(icon), gtk::IconSize::Button);
                let line = Panel::new(Horizontal, 11);
                if *locked {
                    line.add(&lock_badge(&icon));
                } else {
                    line.add(&icon);
                }
                let l = label(name, "nav");
                l.set_max_width_chars(18);
                line.pack_start(&l, true, true, 0);
                if let Item::Page(Page::Index(id)) = item {
                    line.add(&self.shields.add(id));
                }
                row.add(&line);
                self.nav.add(&row);
            }
            self.nav.show_all();
            self.pages.replace(navigation);
            self.marks.replace(marks);
        }
        let target = selected_page.and_then(|i| self.nav.row_at_index(i as i32));
        if self.nav.selected_row() != target {
            self.nav.select_row(target.as_ref());
        }
        if let Some(row) = target.filter(|_| rebuild) {
            if focused {
                row.grab_focus();
            }
            reveal_row(&self.nav, &row);
        }
        self.blocked.set(false);
        self.checks.show(&s.location.page);
        self.title.set_text(&s.title);
        self.subtitle.set_text(&s.subtitle);
        clear(&self.tools);
        clear(&self.empty_actions);
        let start = s.show_empty_state()
            && s.location.query.is_empty()
            && !matches!(s.location.page, Page::Index(_) | Page::Transfers);
        self.download.set_visible(s.buttons.contains(&Action::Download));
        if s.primary() == Some(Action::Download) {
            self.download.style_context().add_class("primary");
        } else {
            self.download.style_context().remove_class("primary");
        }
        for &a in &s.buttons {
            if a == Action::Download || (a == Action::Clear && s.rows.is_empty()) {
                continue;
            }
            let target = if start { &self.empty_actions } else { &self.tools };
            let primary = s.primary() == Some(a);
            let tool = match a {
                Action::Add => add_button(&self.bus, &s.adding, primary),
                _ => button(&self.bus, a, None, primary),
            };
            tool.set_sensitive(s.is_enabled(a));
            target.add(&tool);
        }
        self.tools.show_all();
        self.empty_actions.show_all();
        WidgetExt::set_visible(&self.searching, s.searchable() && !start);
        self.blocked.set(true);
        if previous.as_ref().is_none_or(|p| {
            let cleared = !p.query.is_empty() && s.location.query.is_empty() && self.typing.borrow().is_none();
            p.page != s.location.page || cleared
        }) {
            self.search.set_text(&s.location.query);
        }
        self.shown.catalog.replace(Some(s.catalog.clone()));
        *self.download_options.borrow_mut() = s.catalog.download_options();
        if *self.headers.borrow() != s.columns {
            self.rebuild_columns(s);
        }
        for (class, on) in [("files", s.searchable()), ("transfers", transfers)] {
            if on {
                self.list.tree.style_context().add_class(class);
            } else {
                self.list.tree.style_context().remove_class(class);
            }
        }
        for (col, header) in self.list.tree.columns().iter().zip(&s.columns) {
            col.set_title(&s.location.heading(header.slot, &header.title));
        }
        self.list.show(s.rows.len(), selected, top);
        self.pane.show(s.pane());
        self.foot.set_visible(!s.pane());
        self.offer();
        self.blocked.set(false);
        self.bus.send(Event::Select(self.list.picked()));
        self.show_form(&s.location.page, &s.catalog);
        let form = self.form.borrow().is_some();
        self.stack.set_visible_child_name(if form {
            "form"
        } else if s.show_empty_state() {
            "empty"
        } else {
            "table"
        });
        self.empty_title.set_text(s.empty.0);
        self.empty_hint.set_text(s.empty.1);
        let icon = match s.location.page {
            Page::Transfers => "folder-download-symbolic",
            Page::Peers => "network-workgroup-symbolic",
            _ if !s.location.query.is_empty() => "edit-find-symbolic",
            _ => "folder-new-symbolic",
        };
        self.empty_icon.set_from_icon_name(Some(icon), gtk::IconSize::Dialog);
        self.range.set_text(&s.range());
    }
    fn add_signer(&self, key: crate::controller::create::Key) {
        if let Some(keys) = self.form.borrow().as_ref().and_then(|form| form.keys.as_ref()) {
            keys.add_signer(key);
        }
    }
    fn focus_form(&self) {
        if let Some(form) = &*self.form.borrow() {
            gtk::prelude::GtkWindowExt::set_focus(&self.window, gtk::Widget::NONE);
            form.panel.child_focus(gtk::DirectionType::TabForward);
        }
    }
    fn rows(&self, rows: &Rows) {
        self.shown.rows.replace(rows.clone());
        self.list.tree.queue_draw();
        if self.list.picked().is_some() {
            self.offer();
        }
    }
    fn searched(&self, query: &str) {
        self.blocked.set(true);
        self.search.set_text(query);
        self.blocked.set(false);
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
        self.list.tree.queue_draw();
        if !self.previous.borrow().as_ref().is_some_and(is_transfers) {
            return;
        }
        if appeared && self.list.picked().is_none() {
            self.list.pick(index);
        }
    }

    fn status(&self, text: &str, network: NetworkStatus) {
        self.status.set_text(text);
        let online = network.online();
        self.peers.set_text(&format!("●   {online}"));
        if let Some(tray) = &self.tray {
            tray.set_property("tooltip-text", network.tooltip());
        }
    }
    fn wait(&self, work: &mut (dyn FnMut() + Send)) {
        let owner = self.owner();
        owner.set_sensitive(false);
        let open = owner.connect_delete_event(|_, _| glib::Propagation::Stop);
        std::thread::scope(|s| {
            let running = s.spawn(work);
            while !running.is_finished() {
                while gtk::events_pending() {
                    gtk::main_iteration_do(false);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        owner.disconnect(open);
        owner.set_sensitive(true);
    }
    fn form(&self, title: &str, hint: &str, fields: &[Field], ok: &str) -> Option<Vec<String>> {
        if !WidgetExt::is_visible(&self.window) {
            self.window.present();
        }
        let dialog = gtk::Dialog::with_buttons(
            Some(title),
            Some(&self.owner()),
            gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
            &[("Cancel", ResponseType::Cancel), (ok, ResponseType::Ok)],
        );
        dialog.set_default_response(ResponseType::Ok);
        press_response(&dialog, ResponseType::Ok);
        press_response(&dialog, ResponseType::Cancel);
        dialog.set_resizable(false);
        enter_accepts(&dialog);
        dialog.set_border_width(12);
        dialog.set_widget_name("form");
        let area = dialog.content_area();
        area.set_spacing(9);
        if Field::is_search(fields) {
            dialog.style_context().add_class("advanced-search");
            if let Some(search) = dialog.widget_for_response(ResponseType::Ok) {
                search.style_context().add_class("primary");
            }
            area.set_size_request(660, -1);
        } else {
            area.set_size_request(570, -1);
        }
        area.set_border_width(12);
        let description = gtk::Label::new(None);
        // Keys are compared here. A hyphen at a line end would look like part of one.
        description.set_markup(&format!("<span insert_hyphens=\"no\">{}</span>", glib::markup_escape_text(hint)));
        description.set_line_wrap(true);
        description.set_line_wrap_mode(gtk::pango::WrapMode::WordChar);
        description.set_xalign(0.0);
        description.set_max_width_chars(68);
        description.set_selectable(true);
        description.set_can_focus(false);
        if !hint.is_empty() {
            area.add(&description);
        }
        let submit = dialog.downgrade();
        let read = add_fields(&area, dialog.upcast_ref(), fields, move || {
            if let Some(d) = submit.upgrade() {
                d.response(ResponseType::Ok);
            }
        });
        dialog.show_all();
        let out = (dialog.run() == ResponseType::Ok).then(|| read.iter().map(|r| r()).collect());
        discard(&dialog);
        out
    }
    fn settings(&self, pages: &mut dyn Pages, mut section: usize) -> bool {
        const NEWS: ResponseType = ResponseType::Other(3);
        const PRESSED: ResponseType = ResponseType::Other(1);
        const MOVED: ResponseType = ResponseType::Other(2);
        const ASIDE: ResponseType = ResponseType::Other(4);
        if !WidgetExt::is_visible(&self.window) {
            self.window.present();
        }
        let dialog = gtk::Dialog::with_buttons(
            Some(pages.title()),
            Some(&self.owner()),
            gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
            &[(if pages.saves() { "Cancel" } else { "Close" }, ResponseType::Cancel)],
        );
        if pages.saves() {
            dialog.add_button(pages.ok(), ResponseType::Ok).style_context().add_class("primary");
        }
        dialog.set_default_response(ResponseType::Ok);
        press_response(&dialog, ResponseType::Ok);
        press_response(&dialog, ResponseType::Cancel);
        dialog.set_resizable(false);
        enter_accepts(&dialog);
        dialog.set_widget_name("settings");
        let parent = self.dialog.replace(Some(dialog.clone().upcast()));
        if let Some(name) = pages.aside() {
            let button = dialog.add_button(name, ASIDE);
            press_response(&dialog, ASIDE);
            if let Some(foot) = button.parent().and_then(|p| p.downcast::<gtk::ButtonBox>().ok()) {
                foot.set_child_secondary(&button, true);
            }
        }
        let body = Panel::new(if pages.tabs() { Vertical } else { Horizontal }, 0);
        let (width, height) = pages.size();
        body.set_size_request(width - 20, height - 52);
        let menu = gtk::ListBox::new();
        tab_leaves(&menu);
        menu.set_widget_name("navigation");
        for name in pages.names() {
            menu.add(&label(name, "nav"));
        }
        let side = Panel::new(Vertical, 0);
        side.set_widget_name("sidebar");
        side.set_size_request(170, -1);
        // Tabs only pass on what is chosen, so the menu works the same without being seen.
        let tabs = pages.tabs().then(|| tab_strip(&menu, pages.names()));
        if let Some(tabs) = &tabs {
            body.pack_start(tabs, false, false, 0);
        } else if pages.names().len() > 1 {
            side.pack_start(&menu, true, true, 0);
            body.pack_start(&side, false, false, 0);
        }
        let is_choosing =
            || menu.focus_child().is_some() || tabs.as_ref().is_some_and(|tabs| tabs.focus_child().is_some());
        let choose_on = || match &tabs {
            Some(tabs) => {
                if let Some(tab) = tabs.children().get(section_of(&menu)) {
                    tab.grab_focus();
                }
            }
            None => {
                if let Some(row) = menu.selected_row() {
                    row.grab_focus();
                }
            }
        };
        let area = Panel::new(Vertical, 9);
        area.set_border_width(pages.margin() as u32);
        body.pack_start(&area, true, true, 0);
        dialog.content_area().pack_start(&body, true, true, 0);
        on_press(&menu, |list, event| {
            if let Some(row) = list.row_at_y(event.position().1 as i32) {
                list.select_row(Some(&row));
                row.grab_focus();
            }
        });
        menu.select_row(menu.row_at_index(section as i32).as_ref());
        let weak = dialog.downgrade();
        menu.connect_row_selected(move |_, _| {
            if let Some(d) = weak.upgrade() {
                d.response(MOVED);
            }
        });
        let news = pages.news();
        let timer = news.clone().map(|news| {
            let weak = dialog.downgrade();
            glib::timeout_add_local(std::time::Duration::from_millis(50), move || {
                // It stays set until the window has taken it, as another one can be in front.
                if let Some(d) = weak.upgrade().filter(|_| news.load(Ordering::Acquire)) {
                    d.response(NEWS);
                }
                glib::ControlFlow::Continue
            })
        });
        let mut pane: Option<history::Pane> = None;
        let run = |pages: &mut dyn Pages, pane: Option<&history::Pane>| loop {
            let response = dialog.run();
            if response != NEWS {
                break response;
            }
            news.as_ref().unwrap().store(false, Ordering::Release);
            pages.update();
            if let (Some(pane), [Field::History(view)]) = (pane, &pages.fields(section_of(&menu))[..]) {
                pane.set(view);
            }
        };
        let saved = loop {
            let choosing = is_choosing();
            if let [Field::History(view)] = &pages.fields(section)[..] {
                if let Some(pane) = &pane {
                    pane.set(view);
                } else {
                    clear(&area);
                    let weak = dialog.downgrade();
                    pane = Some(history::Pane::new(&area, view, move || {
                        if let Some(d) = weak.upgrade() {
                            d.response(PRESSED);
                        }
                    }));
                    dialog.show_all();
                    if let Some(row) = menu.selected_row().filter(|_| choosing) {
                        row.grab_focus();
                    }
                }
            } else {
                pane = None;
            }
            if let Some(shown) = &pane {
                let response = run(pages, Some(shown));
                if response == PRESSED {
                    if let Some(told) = shown.take() {
                        pages.told(self, told);
                    }
                    continue;
                }
                if response == ResponseType::Ok {
                    match pages.check(self) {
                        Ok(()) => break true,
                        Err(other) => menu.select_row(menu.row_at_index(other as i32).as_ref()),
                    }
                } else if response != MOVED {
                    break false;
                }
                section = section_of(&menu);
                continue;
            }
            clear(&area);
            let hint = pages.hint(section);
            let weak = dialog.downgrade();
            let read = add_fields(&area, dialog.upcast_ref(), &pages.fields(section), move || {
                if let Some(d) = weak.upgrade() {
                    d.response(PRESSED);
                }
            });
            if !hint.is_empty() {
                let text = label(hint, "muted");
                text.set_ellipsize(gtk::pango::EllipsizeMode::None);
                text.set_line_wrap(true);
                text.set_max_width_chars(60);
                area.pack_end(&text, false, false, 0);
            }
            dialog.show_all();
            if choosing {
                choose_on();
            }
            let response = run(pages, None);
            if !matches!(response, ResponseType::Ok | PRESSED | MOVED | ASIDE) {
                break false;
            }
            let values: Vec<_> = read.iter().map(|r| r()).collect();
            let pressed = pages.fields(section).iter().zip(&values).find_map(|(field, value)| field.pressed(value));
            let pressed = pressed.or_else(|| pages.aside().filter(|_| response == ASIDE).map(str::to_owned));
            pages.keep(section, values);
            match (response, pressed) {
                (PRESSED | ASIDE, Some(button)) => {
                    pages.press(self, section, &button);
                    if pages.done() {
                        break false;
                    }
                }
                (ResponseType::Ok, _) => match pages.check(self) {
                    Ok(()) => break true,
                    Err(other) => {
                        section = other;
                        menu.select_row(menu.row_at_index(section as i32).as_ref());
                    }
                },
                _ => section = section_of(&menu),
            }
        };
        if let Some(timer) = timer {
            timer.remove();
        }
        self.dialog.replace(parent);
        discard(&dialog);
        saved
    }
    fn alert(&self, title: &str, message: &str) {
        if !WidgetExt::is_visible(&self.window) {
            self.window.present();
        }
        alert(Some(&self.owner()), title, message);
    }
    fn try_copy(&self, value: &str) -> bool {
        let cb = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
        cb.set_text(value);
        cb.store();
        true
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
        let picker = gtk::FileChooserNative::new(
            Some(kind.label()),
            Some(&self.window),
            if folder { gtk::FileChooserAction::SelectFolder } else { gtk::FileChooserAction::Open },
            Some(if kind == Action::SetLocation { "Set location" } else { "Add" }),
            Some("Cancel"),
        );
        picker.set_select_multiple(matches!(kind, Action::AddFiles | Action::Import));
        if kind == Action::Import {
            let filter = gtk::FileFilter::new();
            filter.add_pattern("*.[tT][oO][rR][rR][eE][nN][tT]");
            filter.set_name(Some("Torrent files"));
            picker.add_filter(filter);
        }
        if picker.run() == ResponseType::Accept {
            picker.filenames()
        } else {
            Vec::new()
        }
    }
    fn key_file(&self, title: &str, save: Option<&str>) -> Option<PathBuf> {
        let picker = gtk::FileChooserNative::new(
            Some(title),
            Some(&self.owner()),
            if save.is_some() { gtk::FileChooserAction::Save } else { gtk::FileChooserAction::Open },
            Some(if save.is_some() { "Save" } else { "Open" }),
            Some("Cancel"),
        );
        if let Some(name) = save {
            picker.set_do_overwrite_confirmation(true);
            picker.set_current_name(name);
        }
        let graph = save == Some("nova.jsonld");
        let torrent = save.is_some_and(|n| n.ends_with(".torrent"));
        let filter = if torrent {
            ("Torrent files", "*.torrent")
        } else if graph {
            ("JSON-LD", "*.jsonld")
        } else {
            ("Nova key files", "*.json")
        };
        for (name, pattern) in [filter, ("All files", "*")] {
            let filter = gtk::FileFilter::new();
            filter.add_pattern(pattern);
            filter.set_name(Some(name));
            picker.add_filter(filter);
        }
        loop {
            let path = (picker.run() == ResponseType::Accept).then(|| picker.filename()).flatten()?;
            if save.is_none() || path.extension().is_some() {
                return Some(path);
            }
            let path = path.with_extension(if torrent {
                "torrent"
            } else if graph {
                "jsonld"
            } else {
                "json"
            });
            let question = format!("{} exists already.", path.display());
            if !path.exists() || self.confirm("Replace the file?", &question, "Replace") {
                return Some(path);
            }
        }
    }
}

/// GTK holds back a close while the next dialog has the grab, which left the old one on screen.
fn discard(dialog: &impl IsA<gtk::Dialog>) {
    // SAFETY: the dialog has returned its answer and nothing uses it after this.
    unsafe { dialog.as_ref().destroy() }
}

fn alert(owner: Option<&gtk::Window>, title: &str, message: &str) {
    let (kind, buttons) = (gtk::MessageType::Info, gtk::ButtonsType::Close);
    let d = gtk::MessageDialog::new(owner, gtk::DialogFlags::MODAL, kind, buttons, message);
    d.set_title(title);
    press_response(&d, ResponseType::Close);
    d.run();
    discard(&d);
}

/// The colors are made for a light theme.
fn keep_light() {
    let Some(settings) = gtk::Settings::default() else { return };
    let apply = |settings: &gtk::Settings| {
        if settings.is_gtk_application_prefer_dark_theme() {
            settings.set_gtk_application_prefer_dark_theme(false);
        }
        if settings.gtk_theme_name().is_some_and(|name| name.to_lowercase().contains("dark")) {
            settings.set_gtk_theme_name(Some("Adwaita"));
        }
    };
    apply(&settings);
    settings.connect_gtk_theme_name_notify(apply);
}

/// Keep the width of the sidebar between starts.
fn keep_sidebar(root: &gtk::Paned, profile: PathBuf) {
    let saved = Cell::new(crate::layout::load(&profile));
    root.set_position(saved.get());
    let (saved, profile) = (Rc::new(saved), Rc::new(profile));
    let timer = Rc::new(Cell::new(None::<glib::SourceId>));
    root.connect_position_notify(move |root| {
        if let Some(timer) = timer.take() {
            timer.remove();
        }
        let (root, saved, profile, done) = (root.clone(), saved.clone(), profile.clone(), timer.clone());
        // A drag passes many widths.
        let settled = glib::timeout_add_local_once(std::time::Duration::from_millis(400), move || {
            done.take();
            if saved.replace(root.position()) != root.position() {
                crate::layout::save(&profile, root.position());
            }
        });
        timer.set(Some(settled));
    });
}

pub fn run() {
    glib::set_prgname(Some(nova_core::APP_ID));
    glib::set_application_name("Nova");
    if std::env::var("GTK_THEME").is_ok_and(|name| name.to_lowercase().contains("dark")) {
        std::env::remove_var("GTK_THEME");
    }
    gtk::init().expect("A graphical display is required to run Nova");
    keep_light();
    let profile = nova_core::data_dir();
    let link = crate::system::link();
    let background = crate::system::in_background();
    let message = if background { crate::system::BACKGROUND } else { link.as_deref().unwrap_or_default() };
    let running = profile.as_ref().map(|dir| shell::Running::find(dir, message));
    let first = match running {
        Ok(None) => return,
        Ok(Some(first)) => Some(first),
        Err(_) => None,
    };
    let css = gtk::CssProvider::new();
    css.load_from_data(include_bytes!("linux.css")).expect("GTK stylesheet");
    gtk::StyleContext::add_provider_for_screen(
        &gdk::Screen::default().unwrap(),
        &css,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    #[allow(deprecated)]
    let (tx, rx) = glib::MainContext::channel(glib::Priority::DEFAULT);
    let tx = Mutex::new(tx);
    let bus = Bus(Arc::new(move |e| {
        let _ = tx.lock().unwrap().send(e);
    }));
    let ui = Rc::new(Linux::new(bus.clone()));
    if let Ok(dir) = &profile {
        keep_sidebar(&ui.root, dir.clone());
        ui.preview.keep(dir.clone());
    }
    if let Some(first) = first {
        first.listen(&ui.window, bus.clone());
        crate::system::register();
    }
    if let Some(link) = link {
        bus.send(Event::Open(link));
    }
    let controller = Rc::new(RefCell::new(None::<Controller>));
    let (current, front) = (controller.clone(), ui.clone());
    // Actions need a page to work on, so they wait for the first one.
    let (mut early, mut loaded) = (vec![], false);
    rx.attach(None, move |event| {
        if matches!(event, Event::Select(_)) {
            front.offer();
        }
        match current.borrow_mut().as_mut() {
            Some(controller) if loaded || matches!(event, Event::Loaded(..) | Event::Quit) => {
                loaded = true;
                controller.handle(event, &*front);
                early.drain(..).for_each(|event| controller.handle(event, &*front));
            }
            None if matches!(event, Event::Quit) => gtk::main_quit(),
            _ => early.push(event),
        }
        glib::ControlFlow::Continue
    });
    #[allow(deprecated)]
    let (opened, open) = glib::MainContext::channel(glib::Priority::DEFAULT);
    let updates = bus.clone();
    std::thread::spawn(move || {
        let _ = opened.send(profile.and_then(|dir| Opened::read(&updates, dir)));
    });
    // A locked keystore can keep the profile waiting. Until then the window would only flash up.
    // It is shown once: drawing hides parts of it, and it can be in the tray by then.
    let window = ui.window.clone();
    let shown = Rc::new(Cell::new(false));
    let failed = shown.clone();
    let show = move || {
        if shown.replace(true) {
            return;
        }
        window.child().iter().for_each(WidgetExt::show_all);
        if !background {
            window.show();
        }
    };
    let late = show.clone();
    glib::timeout_add_local_once(std::time::Duration::from_millis(700), late);
    if background {
        // A desktop without a tray has the window in its taskbar.
        let ui = ui.clone();
        glib::timeout_add_local_once(std::time::Duration::from_secs(5), move || {
            let in_tray = ui.tray.as_ref().is_some_and(|tray| tray.property::<bool>("embedded"));
            if !in_tray && !WidgetExt::is_visible(&ui.window) {
                ui.window.iconify();
                ui.window.show();
            }
        });
    }
    open.attach(None, move |result| {
        match result {
            Ok(opened) => {
                controller.replace(Some(Controller::new(bus.clone(), opened)));
                show();
                let bus = bus.clone();
                glib::timeout_add_seconds_local(2, move || {
                    bus.send(Event::Tick);
                    glib::ControlFlow::Continue
                });
            }
            Err(e) => {
                failed.set(true);
                ui.window.hide();
                alert(None, "Could not start Nova", &e);
                gtk::main_quit();
            }
        }
        glib::ControlFlow::Break
    });
    gtk::main();
}

#[test]
fn native_forms_and_transfer_menus_keep_their_values() {
    if gtk::init().is_err() {
        // Headless developers can run this with xvfb-run.
        return;
    }
    rows::check_picker();
    rows::check_filters();
    pane::check_files();
    let owner = gtk::Window::new(gtk::WindowType::Toplevel);
    create::check_keys();
    let follow = Panel::new(Vertical, 0);
    let (fields, _) = page_form(&Page::Follow).unwrap();
    let read = add_fields(&follow, &owner, &fields, || {});
    let input = follow.children()[1].clone().downcast::<gtk::Entry>().unwrap();
    let warning = follow.children()[2].clone().downcast::<gtk::Label>().unwrap();
    assert!(warning.text().is_empty());
    input.set_text("  abc  ");
    assert_eq!(read[0](), "abc");
    assert!(warning.text().contains("64"));
    let id = "a0".repeat(32);
    input.set_text(&format!("  {id}\n"));
    assert_eq!(read[0](), id);
    assert!(warning.text().is_empty());
    let publishing = Panel::new(Vertical, 0);
    let roster = crate::controller::Grid::new(
        &[("Local name", 140), ("Public key", 0)],
        [["Owner".to_string(), "aa".repeat(32)], ["Writer".to_string(), "bb".repeat(32)]],
    );
    let fields = [
        Field::Checks("Allowed keys", &roster, &[true, false]),
        Field::Text("Add a collaborator’s public key (optional)", ""),
        Field::Text("Signatures required", "1"),
    ];
    let values = add_fields(&publishing, &owner, &fields, || {});
    assert_eq!(values[0](), "10");
    let table = publishing.children()[1].clone().downcast::<gtk::ScrolledWindow>().unwrap();
    let tree = table.child().unwrap().downcast::<gtk::TreeView>().unwrap();
    let first = tree.column(0).unwrap();
    let toggle = gtk::prelude::CellLayoutExt::cells(&first)[0].clone();
    toggle.emit_by_name::<()>("toggled", &[&"1"]);
    assert_eq!(values[0](), "11");
    assert_eq!(values[1](), "");
    assert_eq!(values[2](), "1");

    let picked = Rc::new(Cell::new(None));
    let selected = picked.clone();
    let menu = row_menu(&[Action::Pause, Action::Priority(Priority::Normal)], &[], &[], move |action| {
        selected.set(Some(action))
    });
    assert_eq!(menu.children().len(), 2);
    menu.children()[0].clone().downcast::<gtk::MenuItem>().unwrap().emit_activate();
    assert_eq!(picked.get(), Some(Action::Pause));
    let priority = menu.children()[1].clone().downcast::<gtk::MenuItem>().unwrap();
    let choices = priority.submenu().unwrap().downcast::<gtk::Menu>().unwrap();
    choices.children()[0].clone().downcast::<gtk::MenuItem>().unwrap().emit_activate();
    assert_eq!(picked.get(), Some(Action::Priority(Priority::High)));
    let area = Panel::new(Vertical, 0);
    let grid = crate::controller::Grid::new(
        &[("Name", 0), ("Key ID", 140)],
        [["Music · Live".into(), "a".into()], ["Books".into(), "b".into()]],
    );
    let selected = form_table(&area, &grid, 115, Some(1), None);
    let checks = form_table(&area, &grid, 115, None, Some(&[true, false]));
    let list = |i: usize| {
        let sc = area.children()[i].clone().downcast::<gtk::ScrolledWindow>().unwrap();
        sc.child().unwrap().downcast::<gtk::TreeView>().unwrap()
    };
    for tree in [list(0), list(1)] {
        let columns = tree.columns();
        assert_eq!(columns.len(), 2);
        assert_eq!(columns[0].title().as_deref(), Some("Name"));
        assert_eq!(columns[1].title().as_deref(), Some("Key ID"));
        let model = tree.model().unwrap();
        assert_eq!(model.value(&model.iter_first().unwrap(), 0).get::<String>().unwrap(), "Music · Live");
    }
    assert_eq!(selected(), "1");
    list(0).set_cursor(&gtk::TreePath::from_indicesv(&[0]), None::<&gtk::TreeViewColumn>, false);
    assert_eq!(selected(), "0");
    assert_eq!(checks(), "10");
    let check = &CellLayoutExt::cells(&list(1).column(0).unwrap())[0];
    check.emit_by_name::<()>("toggled", &[&"1"]);
    assert_eq!(checks(), "11");
}
