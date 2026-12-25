//! The table of names, types and values in a form.
use super::*;
use crate::filters;
use crate::metadata::{decode, encode, Entry, Pick, Picks, Table, ANSWERS};

const HEIGHT: i32 = 214;
const NAME: i32 = 15;
const KIND: i32 = 126;

struct Line {
    row: Panel,
    name: gtk::Entry,
    picker: gtk::ComboBoxText,
    kind: gtk::ComboBoxText,
    value: gtk::Entry,
    /// A value to pick from a list or to type.
    pick: gtk::ComboBoxText,
    answer: gtk::ComboBoxText,
    /// What the list of kinds offers.
    kinds: RefCell<Vec<usize>>,
    /// The option whose values can be picked.
    field: Cell<Option<usize>>,
}

type Lines = Rc<RefCell<Vec<Line>>>;
/// The first two columns share their widths with the header. Value fills the remaining space.
type Groups = [gtk::SizeGroup; 2];

impl Line {
    fn new(table: Table, entry: &Entry, picks: &Picks) -> Self {
        let search = table == Table::Filters;
        let row = Panel::new(Horizontal, if search { 0 } else { 6 });
        if search {
            row.style_context().add_class("filter-row");
        }
        let picker = gtk::ComboBoxText::with_entry();
        let name = picker.child().unwrap().downcast::<gtk::Entry>().unwrap();
        name.set_width_chars(if search { 19 } else { NAME });
        name.set_placeholder_text(Some(table.name_hint()));
        for option in picks.options() {
            picker.append_text(&option.label);
        }
        name.set_text(picks.label(&entry.name));
        row.pack_start(&picker, !table.has_values(), true, 0);
        let kind = gtk::ComboBoxText::new();
        kind.set_size_request(if table.has_values() { KIND } else { 180 }, -1);
        row.pack_start(&kind, false, false, 0);
        let value = gtk::Entry::new();
        let pick = gtk::ComboBoxText::with_entry();
        pick.style_context().add_class("values");
        if search {
            typed(&pick).set_placeholder_text(Some(filters::VALUE_HINT));
            picker.style_context().add_class("values");
            kind.style_context().add_class("condition");
        }
        // No wider than the box it takes the place of.
        typed(&pick).set_width_chars(8);
        let answer = gtk::ComboBoxText::new();
        ANSWERS.iter().for_each(|a| answer.append_text(a));
        if table.has_values() {
            answer.set_active(ANSWERS.iter().position(|a| *a == entry.value).map(|a| a as u32).or(Some(0)));
            for w in [value.upcast_ref::<gtk::Widget>(), pick.upcast_ref(), answer.upcast_ref()] {
                w.set_no_show_all(true);
                row.pack_start(w, true, true, 0);
            }
        }
        for entry in [&name, &value, &typed(&pick)] {
            entry.set_activates_default(true);
        }
        let (kinds, field) = Default::default();
        let line = Self { row, name, picker, kind, value, pick, answer, kinds, field };
        line.offer(table, entry.kind);
        let field = picks.options().iter().position(|p| p.key == entry.name);
        line.set_field(picks, field, Some(&entry.value));
        line.show_value(table, picks);
        line
    }

    fn picked(&self) -> usize {
        let i = self.kind.active().unwrap_or_default() as usize;
        self.kinds.borrow().get(i).copied().unwrap_or_default()
    }

    /// Select a kind, among those that go with it.
    fn offer(&self, table: Table, kind: usize) {
        let kinds = table.kinds(kind);
        let ids: Vec<_> = kinds.iter().map(|(id, _)| *id).collect();
        let at = ids.iter().position(|id| *id == kind).unwrap_or_default();
        if *self.kinds.borrow() != ids {
            self.kinds.replace(ids);
            self.kind.remove_all();
            kinds.iter().for_each(|(_, name)| self.kind.append_text(name));
        }
        self.kind.set_active(Some(at as u32));
    }

    fn field<'a>(&self, picks: &'a Picks) -> Option<&'a Pick> {
        picks.options().get(self.field.get()?)
    }

    fn has_list(&self, picks: &Picks) -> bool {
        self.field(picks).is_some_and(|f| !f.values.is_empty())
    }

    /// Offer the values of a field. One that is typed already stays, unless it was from another list.
    fn set_field(&self, picks: &Picks, to: Option<usize>, value: Option<&str>) {
        let old = self.field(picks);
        let input = typed(&self.pick);
        let mut now = if self.has_list(picks) { input.text() } else { self.value.text() };
        if old.is_some_and(|f| f.values.iter().any(|(value, label)| *label == now || *value == now)) {
            now = "".into();
        }
        self.field.set(to);
        let new = self.field(picks);
        self.pick.remove_all();
        for (_, label) in new.iter().flat_map(|f| &f.values) {
            self.pick.append_text(label);
        }
        let value = value.unwrap_or(&now);
        let value = new.map_or(value, |f| f.value_label(value));
        self.value.set_text(value);
        input.set_text(value);
    }

    /// The name of the field was picked or typed.
    fn named(&self, table: Table, picks: &Picks) {
        let i = match self.picker.active() {
            Some(i) => Some(i as usize),
            None if table != Table::Filters => return,
            None => filters::typed_field(picks, &self.name.text()),
        };
        if self.field.get() != i || table != Table::Filters {
            self.offer(table, i.map_or(0, |i| picks.options()[i].kind));
            self.set_field(picks, i, None);
            self.show_value(table, picks);
        }
    }

    fn show_value(&self, table: Table, picks: &Picks) {
        let kind = self.picked();
        let answers = table.has_answers(kind);
        let listed = !answers && self.has_list(picks);
        self.value.set_placeholder_text(Some(table.example(kind)));
        self.value.set_visible(table.has_values() && !answers && !listed);
        WidgetExt::set_visible(&self.pick, listed);
        WidgetExt::set_visible(&self.answer, answers);
    }

    fn read(&self, table: Table, picks: &Picks) -> Entry {
        let kind = self.picked();
        let value = if table.has_answers(kind) {
            self.answer.active_text().unwrap_or_default().into()
        } else if let Some(field) = self.field(picks).filter(|f| !f.values.is_empty()) {
            field.value(&typed(&self.pick).text())
        } else {
            self.value.text().into()
        };
        Entry { name: picks.key(&self.name.text()), kind, value }
    }
}

fn typed(combo: &gtk::ComboBoxText) -> gtk::Entry {
    combo.child().unwrap().downcast().unwrap()
}

fn add_line(
    table: Table,
    picks: &Rc<Picks>,
    entry: &Entry,
    groups: &Groups,
    list: &Panel,
    lines: &Lines,
    add: &gtk::Button,
) {
    let line = Line::new(table, entry, picks);
    groups[0].add_widget(&line.picker);
    groups[1].add_widget(&line.kind);
    let row = line.row.clone();
    let find = {
        let (row, lines) = (row.downgrade(), Rc::downgrade(lines));
        move || {
            let (row, lines) = row.upgrade().zip(lines.upgrade())?;
            let at = lines.borrow().iter().position(|l| l.row == row)?;
            Some((lines, at))
        }
    };
    let (named, options) = (find.clone(), picks.clone());
    line.picker.connect_changed(move |_| {
        let Some((lines, at)) = named() else { return };
        lines.borrow()[at].named(table, &options);
    });
    let (changed, options) = (find.clone(), picks.clone());
    line.kind.connect_changed(move |_| {
        let Some((lines, at)) = changed() else { return };
        let line = &lines.borrow()[at];
        line.show_value(table, &options);
        if table.has_answers(line.picked()) && line.answer.active() == Some(0) {
            line.answer.set_active(Some(1));
        }
    });
    let remove = gtk::Button::with_label("×");
    remove.set_tooltip_text(Some(table.remove_label()));
    remove.style_context().add_class("remove");
    press_button(&remove);
    let (panel, next) = (list.downgrade(), add.downgrade());
    remove.connect_clicked(move |_| {
        let Some((lines, at)) = find() else { return };
        let line = lines.borrow_mut().remove(at);
        if let Some(panel) = panel.upgrade() {
            panel.remove(&line.row);
        }
        // Keep the keyboard in the table.
        let below = lines.borrow().get(at).map(|line| line.name.clone());
        if let Some(name) = below {
            name.grab_focus();
        } else if let Some(add) = next.upgrade() {
            add.grab_focus();
        }
    });
    row.pack_start(&remove, false, false, 0);
    list.add(&row);
    row.show_all();
    lines.borrow_mut().push(line);
}

/// Add the table to a form. The result reads it.
pub(super) fn add_table(area: &Panel, table: Table, text: &str, picks: Picks) -> Box<dyn Fn() -> String> {
    let search = table == Table::Filters;
    let picks = Rc::new(picks);
    let lines = Lines::default();
    let groups = [(); 2].map(|_| gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal));
    let gap = if search { 0 } else { 6 };
    let list = Panel::new(Vertical, gap);
    list.set_homogeneous(search);
    let add = gtk::Button::with_label(table.add_label());
    press_button(&add);
    add.set_halign(gtk::Align::Start);
    for entry in decode(text) {
        add_line(table, &picks, &entry, &groups, &list, &lines, &add);
    }
    let body = Panel::new(Vertical, gap);
    body.add(&list);
    let head = Panel::new(Horizontal, gap);
    if search {
        head.style_context().add_class("filter-header");
    } else {
        body.set_border_width(8);
        body.add(&add);
        head.set_margin_start(17);
        head.set_margin_end(if table.has_values() { 0 } else { 56 });
    }
    for (i, (title, group)) in table.headings().into_iter().zip(&groups).enumerate() {
        let title = label(title, "field");
        group.add_widget(&title);
        head.pack_start(&title, i == 0 && !table.has_values(), true, 0);
    }
    if table.has_values() {
        head.pack_start(&label(table.headings()[2], "field"), true, true, 0);
    }
    let sc = scroll(&body);
    let all = Panel::new(Vertical, if search { 0 } else { 4 });
    all.add(&head);
    all.add(&sc);
    if search {
        all.style_context().add_class("filter-table");
        sc.set_max_content_height(5 * 36);
        sc.set_propagate_natural_height(true);
        // With no editors left, keep just the action to add one.
        let (header, viewport) = (head.clone(), sc.downgrade());
        list.connect_remove(move |list, _| {
            if list.children().is_empty() {
                header.hide();
                if let Some(viewport) = viewport.upgrade() {
                    viewport.hide();
                }
            }
        });
        let viewport = sc.clone();
        add.connect_clicked(move |_| {
            head.show();
            viewport.show();
        });
        let foot = Panel::new(Horizontal, 12);
        foot.style_context().add_class("filter-footer");
        foot.add(&add);
        foot.pack_end(&label(filters::NOTE, "muted"), false, false, 0);
        all.add(&foot);
    } else {
        sc.set_shadow_type(gtk::ShadowType::In);
        sc.set_size_request(-1, HEIGHT);
    }
    // Moving through the table with Tab scrolls it.
    body.set_focus_vadjustment(&sc.vadjustment());
    let (rows, panel, scroll) = (lines.clone(), list.clone(), sc.vadjustment());
    let options = picks.clone();
    add.connect_clicked(move |add| {
        add_line(table, &options, &Entry::default(), &groups, &panel, &rows, add);
        let name = rows.borrow().last().unwrap().name.clone();
        let scroll = scroll.clone();
        // The row gets its place first.
        glib::idle_add_local_once(move || {
            name.grab_focus();
            scroll.set_value(scroll.upper());
        });
    });
    area.add(&all);
    // Keywords come before the filters.
    if let Some(line) = lines.borrow().first().filter(|_| table != Table::Filters) {
        // A field with a name waits for its value.
        if line.name.text().is_empty() || !table.has_values() {
            line.name.grab_focus();
        } else if line.value.get_visible() {
            line.value.grab_focus();
        } else if line.pick.get_visible() {
            typed(&line.pick).grab_focus();
        } else {
            line.answer.grab_focus();
        }
    }
    Box::new(move || encode(&lines.borrow().iter().map(|l| l.read(table, &picks)).collect::<Vec<_>>()))
}

#[cfg(test)]
pub(super) fn check_picker() {
    let table = Table::Values;
    let picks = Picks::new(table, &[], None);
    let line = Line::new(table, &Entry::default(), &picks);
    let i = picks.options().iter().position(|p| p.key == "dct:creator").unwrap();
    line.picker.set_active(Some(i as u32));
    line.named(table, &picks);
    assert_eq!(line.name.text(), "Creator");
    let saved = line.read(table, &picks);
    assert_eq!(saved.name, "dct:creator");
    assert_eq!(saved.kind, crate::metadata::REFERENCE);
    line.name.set_text("my_field");
    assert_eq!(line.read(table, &picks).name, "my_field");
}

/// Conditions and values go with the field of a filter.
#[cfg(test)]
pub(super) fn check_filters() {
    let picks = Rc::new(filters::sample());
    let table = Table::Filters;
    let lines = Lines::default();
    let groups = [(); 2].map(|_| gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal));
    let (list, add) = (Panel::new(Vertical, 6), gtk::Button::new());
    add_line(table, &picks, &Entry::default(), &groups, &list, &lines, &add);
    let conditions = || lines.borrow()[0].kinds.borrow().iter().map(|k| table.kinds(*k).len()).collect::<Vec<_>>();
    let shown = || {
        let line = &lines.borrow()[0];
        [line.value.get_visible(), line.pick.get_visible(), line.answer.get_visible()]
    };
    let name = lines.borrow()[0].name.clone();
    let read = || lines.borrow()[0].read(table, &picks);
    assert_eq!((conditions(), shown()), (vec![3; 3], [true, false, false]));
    name.set_text("dct:creator");
    assert_eq!((conditions(), shown()), (vec![1], [false, true, false]));
    let pick = typed(&lines.borrow()[0].pick);
    pick.set_text("The Oscillators");
    assert_eq!((read().name, read().value), ("dct:creator".into(), "nova:index:aa/entry/2".into()));
    let creator = filters::typed_field(&picks, "Creator").unwrap();
    lines.borrow()[0].picker.set_active(Some(creator as u32));
    assert_eq!(read().value, "nova:index:aa/entry/2", "reselecting the field keeps the chosen value");
    name.set_text("rating");
    assert_eq!((conditions(), shown()), (vec![3; 3], [true, false, false]));
    assert_eq!(read().value, "", "a value from the list of another field goes");
    lines.borrow()[0].value.set_text("8");
    name.set_text("Size");
    assert_eq!((conditions(), read().value.as_str()), (vec![2; 2], "8"));
    name.set_text("Live");
    assert_eq!(shown(), [false, false, true]);
    let again = [Entry {
        name: "dct:creator".into(),
        kind: read_kind(&picks, "Creator"),
        value: "nova:index:aa/entry/2".into(),
    }];
    let line = Line::new(table, &again[0], &picks);
    assert_eq!((line.name.text().as_str(), typed(&line.pick).text().as_str()), ("Creator", "The Oscillators"));
    assert_eq!(line.read(table, &picks), again[0]);
}

#[cfg(test)]
fn read_kind(picks: &Picks, label: &str) -> usize {
    picks.options().iter().find(|p| p.label == label).unwrap().kind
}
