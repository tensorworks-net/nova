//! The table of names, types and values in a form.
use super::form::{chosen, dress, fill_popup, popup, style_box, Typed};
use super::kit::*;
use crate::filters;
use crate::metadata::{decode, encode, Entry, Pick, Picks, Table, ANSWERS};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::MainThreadOnly;
use objc2_app_kit::*;
use objc2_foundation::*;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

const HEIGHT: f64 = 214.;
const NAME: f64 = 160.;
const KIND: f64 = 126.;
const REMOVE: f64 = 28.;
const FILTER_HEIGHT: f64 = 38.;
const EDITOR_HEIGHT: f64 = 24.;

struct Line {
    row: Retained<NSStackView>,
    name: Retained<NSComboBox>,
    kind: Retained<NSPopUpButton>,
    value: Retained<NSTextField>,
    /// A value to pick from a list or to type.
    pick: Retained<NSComboBox>,
    answer: Retained<NSPopUpButton>,
    /// What the list of kinds offers.
    kinds: RefCell<Vec<usize>>,
    /// The option whose values can be picked.
    field: Cell<Option<usize>>,
    /// Hears of a name that is typed or picked.
    typed: RefCell<Option<Retained<Typed>>>,
    /// The box shows a picked name only after it told of it.
    later: Timer,
}

fn combo(choices: impl IntoIterator<Item = String>) -> Retained<NSComboBox> {
    let combo = NSComboBox::initWithFrame(NSComboBox::alloc(main()), rect(0., 0., 100., 25.));
    combo.setCompletes(true);
    combo.setNumberOfVisibleItems(12);
    offer(&combo, choices);
    combo
}

fn offer(combo: &NSComboBox, choices: impl IntoIterator<Item = String>) {
    combo.removeAllItems();
    for choice in choices {
        // SAFETY: a text is a valid item.
        unsafe { combo.addItemWithObjectValue(&ns(&choice)) };
    }
}

fn text(field: &NSTextField) -> String {
    field.stringValue().to_string()
}

impl Line {
    fn new(table: Table, entry: &Entry, picks: &Picks) -> Self {
        let search = table == Table::Filters;
        let row = line(if search { 12. } else { 6. });
        let name = combo(picks.options().iter().map(|p| p.label.clone()));
        name.setPlaceholderString(Some(&ns(table.name_hint())));
        name.setStringValue(&ns(picks.label(&entry.name)));
        row.addArrangedSubview(&name);
        let kind = popup([], 0);
        width(&kind, if table.has_values() { KIND } else { 180. });
        row.addArrangedSubview(&kind);
        let (value, pick) = (NSTextField::textFieldWithString(&ns(""), main()), combo([]));
        let at = ANSWERS.iter().position(|a| *a == entry.value).unwrap_or_default();
        let answer = popup(ANSWERS.map(String::from), at);
        for editor in [&*value, &*name as &NSTextField, &*pick] {
            if search {
                style_box(editor);
                height(editor, EDITOR_HEIGHT);
            } else {
                dress(editor);
            }
        }
        if search {
            height(&kind, EDITOR_HEIGHT);
            height(&answer, EDITOR_HEIGHT);
            pick.setPlaceholderString(Some(&ns(filters::VALUE_HINT)));
            height(&row, FILTER_HEIGHT - 1.);
            row.setEdgeInsets(NSEdgeInsets { top: 0., left: 8., bottom: 0., right: 8. });
        }
        if table.has_values() {
            width(&name, if search { 184. } else { NAME });
            for view in [&**value as &NSView, &pick, &answer] {
                row.addArrangedSubview(view);
            }
        }
        let (kinds, field, typed, later) = Default::default();
        let line = Self { row, name, kind, value, pick, answer, kinds, field, typed, later };
        line.offer(table, entry.kind);
        let field = picks.options().iter().position(|p| p.key == entry.name);
        line.set_field(picks, field, Some(&entry.value));
        line.show_value(table, picks);
        line
    }

    fn picked(&self) -> usize {
        self.kinds.borrow().get(chosen(&self.kind)).copied().unwrap_or_default()
    }

    /// Select a kind, among those that go with it.
    fn offer(&self, table: Table, kind: usize) {
        let kinds = table.kinds(kind);
        let ids: Vec<_> = kinds.iter().map(|(id, _)| *id).collect();
        let at = ids.iter().position(|id| *id == kind).unwrap_or_default();
        if *self.kinds.borrow() != ids {
            self.kinds.replace(ids);
            fill_popup(&self.kind, kinds.iter().map(|(_, name)| name.to_string()));
        }
        self.kind.selectItemAtIndex(at as NSInteger);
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
        let mut now = if self.has_list(picks) { text(&self.pick) } else { text(&self.value) };
        if old.is_some_and(|f| f.values.iter().any(|(value, label)| *label == now || *value == now)) {
            now.clear();
        }
        self.field.set(to);
        let new = self.field(picks);
        offer(&self.pick, new.iter().flat_map(|f| &f.values).map(|(_, label)| label.clone()));
        let value = value.unwrap_or(&now);
        let value = new.map_or(value, |f| f.value_label(value));
        self.value.setStringValue(&ns(value));
        self.pick.setStringValue(&ns(value));
    }

    /// The name of the field was picked or typed.
    fn named(&self, table: Table, picks: &Picks, from_list: bool) {
        let name = text(&self.name);
        let i = if from_list {
            usize::try_from(self.name.indexOfSelectedItem()).ok()
        } else if table == Table::Filters {
            filters::typed_field(picks, &name)
        } else {
            return;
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
        self.value.setPlaceholderString(Some(&ns(table.example(kind))));
        self.value.setHidden(!table.has_values() || answers || listed);
        self.pick.setHidden(!listed);
        self.answer.setHidden(!answers);
    }

    fn read(&self, table: Table, picks: &Picks) -> Entry {
        let kind = self.picked();
        let value = if table.has_answers(kind) {
            ANSWERS[chosen(&self.answer).min(ANSWERS.len() - 1)].into()
        } else if let Some(field) = self.field(picks).filter(|f| !f.values.is_empty()) {
            field.value(&text(&self.pick))
        } else {
            text(&self.value)
        };
        Entry { name: picks.key(&text(&self.name)), kind, value }
    }
}

struct Lines {
    table: Table,
    picks: Picks,
    list: Retained<NSStackView>,
    viewport: Retained<NSLayoutConstraint>,
    add: RefCell<Option<Retained<Push>>>,
    lines: RefCell<Vec<Rc<Line>>>,
}

impl Lines {
    fn fit(&self) {
        if self.table == Table::Filters {
            self.viewport.setConstant(FILTER_HEIGHT * self.lines.borrow().len().min(5) as f64);
        }
    }

    fn add(self: &Rc<Self>, entry: &Entry) -> Rc<Line> {
        let line = Rc::new(Line::new(self.table, entry, &self.picks));
        let (all, own) = (Rc::downgrade(self), Rc::downgrade(&line));
        let typed = Typed::new(move |from_list| {
            let (all, weak) = (all.clone(), own.clone());
            let Some(line) = own.upgrade() else { return };
            line.later.set(0., false, move || {
                if let Some((all, line)) = all.upgrade().zip(weak.upgrade()) {
                    line.named(all.table, &all.picks, from_list);
                }
            });
        });
        // SAFETY: the box and the delegate are used on the same thread, and the line keeps both.
        unsafe { NSComboBox::setDelegate(&line.name, Some(ProtocolObject::from_ref(&*typed))) };
        line.typed.replace(Some(typed));
        let (all, own) = (Rc::downgrade(self), Rc::downgrade(&line));
        on(&line.kind, move || {
            let Some((all, line)) = all.upgrade().zip(own.upgrade()) else { return };
            line.show_value(all.table, &all.picks);
            if all.table.has_answers(line.picked()) && chosen(&line.answer) == 0 {
                line.answer.selectItemAtIndex(1);
            }
        });
        let (all, own) = (Rc::downgrade(self), Rc::downgrade(&line));
        let remove = Push::new("×", false, move || {
            if let Some((all, line)) = all.upgrade().zip(own.upgrade()) {
                all.remove(&line);
            }
        });
        remove.setToolTip(Some(&ns(self.table.remove_label())));
        remove.setAccessibilityLabel(Some(&ns(self.table.remove_label())));
        width(&remove, REMOVE);
        line.row.addArrangedSubview(&remove);
        if self.table == Table::Filters {
            let cell = column(0.);
            add_wide(&cell, &line.row);
            let rule = Area::new(Some(LINE), None);
            height(&rule, 1.);
            add_wide(&cell, &rule);
            add_wide(&self.list, &cell);
        } else {
            add_wide(&self.list, &line.row);
        }
        self.lines.borrow_mut().push(line.clone());
        self.fit();
        line
    }

    fn remove(&self, line: &Rc<Line>) {
        let Some(at) = self.lines.borrow().iter().position(|l| Rc::ptr_eq(l, line)) else { return };
        // The button that was pressed is in the row, so the row goes after this.
        self.lines.borrow_mut().remove(at);
        let row = self.list.arrangedSubviews().objectAtIndex(at);
        self.list.removeArrangedSubview(&row);
        row.removeFromSuperview();
        self.fit();
        // Keep the keyboard in the table.
        if let Some(below) = self.lines.borrow().get(at) {
            focus(&below.name);
        } else if let Some(add) = &*self.add.borrow() {
            focus(add);
        }
    }
}

/// Add the table to a form. The result is where typing starts, and what reads the table.
pub fn add_table(
    area: &NSStackView,
    table: Table,
    text_of: &str,
    picks: Picks,
) -> (Option<Retained<NSView>>, Box<dyn Fn() -> String>) {
    let search = table == Table::Filters;
    let list = column(if search { 0. } else { 6. });
    let body = column(6.);
    add_wide(&body, &list);
    let sheet = Area::new(Some(0xffffff), None);
    inside(&sheet, &body, [if search { 0. } else { 8. }; 4]);
    let frame = scroll(&sheet);
    let viewport = frame.heightAnchor().constraintEqualToConstant(HEIGHT);
    viewport.setActive(true);
    let lines = Rc::new(Lines { table, picks, list, viewport, add: RefCell::default(), lines: RefCell::default() });
    for entry in decode(text_of) {
        lines.add(&entry);
    }
    let head = line(if search { 12. } else { 6. });
    let titles = table.headings().map(|title| label(title, SMALL, if search { INK } else { MUTED }));
    let used = if table.has_values() { 3 } else { 2 };
    for (i, title) in titles.iter().enumerate().take(used) {
        head.addArrangedSubview(title);
        match (i, table.has_values()) {
            (0, true) => width(title, if search { 184. } else { NAME }),
            (1, true) => width(title, KIND),
            (1, false) => width(title, 180. + 6. + REMOVE),
            _ => title.setContentHuggingPriority_forOrientation(1., NSLayoutConstraintOrientation::Horizontal),
        }
    }
    frame.setHasHorizontalScroller(false);
    sheet.setTranslatesAutoresizingMaskIntoConstraints(false);
    let clip = frame.contentView();
    sheet.topAnchor().constraintEqualToAnchor(&clip.topAnchor()).setActive(true);
    sheet.leadingAnchor().constraintEqualToAnchor(&clip.leadingAnchor()).setActive(true);
    sheet.widthAnchor().constraintEqualToAnchor(&clip.widthAnchor()).setActive(true);
    let (weak, view): (Weak<Lines>, _) = (Rc::downgrade(&lines), sheet.clone());
    let add = Push::new(table.add_label(), false, move || {
        let Some(lines) = weak.upgrade() else { return };
        let line = lines.add(&Entry::default());
        // The row gets its place first.
        if let Some(window) = view.window() {
            window.layoutIfNeeded();
        }
        view.scrollRectToVisible(rect(0., view.bounds().size.height - 1., 1., 1.));
        focus(&line.name);
    });
    if search {
        let border = Area::new(None, Some(BORDER));
        let grid = column(0.);
        inside(&border, &grid, [1.; 4]);
        let header = Area::new(Some(0xe8eef7), None);
        inside(&header, &head, [7., 8., 7., 8.]);
        add_wide(&grid, &header);
        add_wide(&grid, &frame);
        let foot = line(12.);
        foot.addArrangedSubview(&add);
        foot.addArrangedSubview(&spring());
        foot.addArrangedSubview(&label(filters::NOTE, SMALL, MUTED));
        let footer = Area::new(Some(PAGE), None);
        inside(&footer, &foot, [7., 8., 7., 8.]);
        add_wide(&grid, &footer);
        add_wide(area, &border);
    } else {
        head.setEdgeInsets(NSEdgeInsets { top: 0., left: 9., bottom: 0., right: 9. });
        add_wide(area, &head);
        frame.setBorderType(NSBorderType::LineBorder);
        body.addArrangedSubview(&add);
        add_wide(area, &frame);
    }
    lines.add.replace(Some(add));

    // Keywords come before the filters.
    let first = lines.lines.borrow().first().filter(|_| table != Table::Filters).map(|line| -> Retained<NSView> {
        // A field with a name waits for its value.
        let view: &NSView = if text(&line.name).is_empty() || !table.has_values() {
            &line.name
        } else if !line.value.isHidden() {
            &line.value
        } else if !line.pick.isHidden() {
            &line.pick
        } else {
            &line.answer
        };
        objc2::Message::retain(view)
    });
    let read = move || {
        let rows = lines.lines.borrow();
        encode(&rows.iter().map(|l| l.read(lines.table, &lines.picks)).collect::<Vec<_>>())
    };
    (first, Box::new(read))
}
