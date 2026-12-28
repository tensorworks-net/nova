//! Keep the field catalogue shared and the number of native controls constant.
use super::*;

use filters::FieldNames;

const PAGE: usize = 8;

struct Menu {
    popup: gtk::Popover,
    picks: Rc<Picks>,
    fields: Rc<FieldNames>,
    buttons: Vec<gtk::Button>,
    pages: Panel,
    count: gtk::Label,
    hits: RefCell<Vec<usize>>,
    cursor: Cell<usize>,
    shown: Cell<[Option<usize>; PAGE]>,
    choosing: Cell<bool>,
}

impl Menu {
    fn open(&self, text: &str) {
        let hits = self.fields.matches(text);
        if hits.is_empty() {
            self.popup.hide();
            return;
        }
        self.hits.replace(hits);
        self.select(0);
        if !self.popup.get_visible() {
            self.popup.show();
        }
    }

    fn select(&self, at: usize) {
        let hits = self.hits.borrow();
        let at = at.min(hits.len() - 1);
        self.cursor.set(at);
        let start = at / PAGE * PAGE;
        let page = std::array::from_fn(|i| hits.get(start + i).copied());
        let previous = self.shown.replace(page);
        for (i, button) in self.buttons.iter().enumerate() {
            let Some(id) = page[i] else {
                button.hide();
                continue;
            };
            if previous[i] != Some(id) {
                let field = &self.picks.options()[id];
                let title = button.child().unwrap().downcast::<gtk::Label>().unwrap();
                title.set_text(&field.label);
                accessible_name(button, &field.key);
            }
            if start + i == at {
                button.style_context().add_class("current");
            } else {
                button.style_context().remove_class("current");
            }
            button.show();
        }
        self.pages.set_visible(hits.len() > PAGE);
        self.count.set_text(&format!("{}–{} of {}", start + 1, (start + PAGE).min(hits.len()), hits.len()));
    }

    fn choose(&self, entry: &gtk::Entry, at: usize) {
        let id = self.hits.borrow()[at];
        self.choosing.set(true);
        entry.set_text(&self.picks.options()[id].label);
        self.choosing.set(false);
        entry.set_position(-1);
        self.popup.hide();
    }

    fn key(&self, entry: &gtk::Entry, key: gdk::keys::Key) -> glib::Propagation {
        use gdk::keys::constants as k;
        if !self.popup.get_visible() {
            if key != k::Down {
                return glib::Propagation::Proceed;
            }
            self.open("");
        } else {
            let at = self.cursor.get();
            match key {
                k::Down => self.select(at + 1),
                k::Up => self.select(at.saturating_sub(1)),
                k::Page_Down => self.select(at + PAGE),
                k::Page_Up => self.select(at.saturating_sub(PAGE)),
                k::Return | k::KP_Enter => self.choose(entry, at),
                k::Escape => self.popup.hide(),
                _ => return glib::Propagation::Proceed,
            }
        }
        glib::Propagation::Stop
    }
}

pub(super) fn attach(entry: &gtk::Entry, fields: Rc<FieldNames>, picks: Rc<Picks>) {
    build(entry, fields, picks);
}

fn build(entry: &gtk::Entry, fields: Rc<FieldNames>, picks: Rc<Picks>) -> Rc<Menu> {
    let popup = gtk::Popover::new(Some(entry));
    popup.set_modal(false);
    popup.set_constrain_to(gtk::PopoverConstraint::None);
    popup.set_position(gtk::PositionType::Bottom);
    popup.style_context().add_class("field-choices");
    let list = Panel::new(Vertical, 0);
    let buttons = (0..PAGE)
        .map(|_| {
            let button = gtk::Button::with_label("");
            button.set_can_focus(false);
            let title = button.child().unwrap().downcast::<gtk::Label>().unwrap();
            title.set_xalign(0.);
            title.set_width_chars(26);
            title.set_ellipsize(gtk::pango::EllipsizeMode::End);
            list.add(&button);
            button
        })
        .collect();
    let pages = Panel::new(Horizontal, 4);
    let count = gtk::Label::new(None);
    let prev = gtk::Button::with_label("‹");
    let next = gtk::Button::with_label("›");
    pages.add(&prev);
    pages.pack_start(&count, true, true, 0);
    pages.add(&next);
    list.add(&pages);
    popup.add(&list);
    list.show_all();
    let menu = Rc::new(Menu {
        popup,
        fields,
        picks,
        buttons,
        pages,
        count,
        hits: Default::default(),
        cursor: Cell::new(0),
        shown: Default::default(),
        choosing: Cell::new(false),
    });
    for (i, button) in menu.buttons.iter().enumerate() {
        let (weak, input) = (Rc::downgrade(&menu), entry.downgrade());
        button.connect_clicked(move |_| {
            if let Some((menu, entry)) = weak.upgrade().zip(input.upgrade()) {
                menu.choose(&entry, menu.cursor.get() / PAGE * PAGE + i);
            }
        });
    }
    for (button, forward) in [(prev, false), (next, true)] {
        button.set_can_focus(false);
        let weak = Rc::downgrade(&menu);
        button.connect_clicked(move |_| {
            if let Some(menu) = weak.upgrade() {
                let start = menu.cursor.get() / PAGE * PAGE;
                menu.select(if forward { start + PAGE } else { start.saturating_sub(PAGE) });
            }
        });
    }
    entry.set_icon_from_icon_name(gtk::EntryIconPosition::Secondary, Some("pan-down-symbolic"));
    let choices = menu.clone();
    entry.connect_icon_press(move |entry, _, _| {
        entry.grab_focus();
        if choices.popup.get_visible() {
            choices.popup.hide()
        } else {
            choices.open("")
        }
    });
    let choices = menu.clone();
    entry.connect_changed(move |entry| {
        if entry.has_focus() && !choices.choosing.get() {
            choices.open(&entry.text());
        }
    });
    let choices = menu.clone();
    entry.connect_focus_out_event(move |_, _| {
        choices.popup.hide();
        glib::Propagation::Proceed
    });
    let choices = menu.clone();
    entry.connect_key_press_event(move |entry, event| choices.key(entry, event.keyval()));
    menu
}

#[cfg(test)]
pub(super) fn check() {
    use gdk::{keys::constants as key, ModifierType as Mod};
    let picks = Rc::new(filters::sample());
    let fields = Rc::new(FieldNames::new(&picks));
    assert_eq!(fields.matches(" DCT:CR "), [3]);
    assert_eq!(fields.matches("ator"), [3]);
    assert_eq!(fields.matches("Size"), [1, 9]);
    assert!(fields.matches("custom").is_empty());
    let entry = gtk::Entry::new();
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    let css = gtk::CssProvider::new();
    css.load_from_data(include_bytes!("../../linux.css")).unwrap();
    entry.style_context().add_provider(&css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    window.add(&entry);
    let menu = build(&entry, fields, picks);
    window.show_all();
    menu.open("dct:");
    menu.key(&entry, key::Down);
    menu.key(&entry, key::Return);
    assert_eq!(entry.text(), "Title");
    assert!(!menu.popup.get_visible());
    menu.open("");
    menu.key(&entry, key::Page_Down);
    menu.buttons[1].emit_clicked();
    assert_eq!(entry.text(), "Size (size_on_disk)");
    menu.open("name");
    menu.key(&entry, key::Escape);
    assert!(!menu.popup.get_visible());
    entry.set_text("hello world");
    entry.set_position(-1);
    assert!(gtk::bindings_activate(&entry, *key::Left, Mod::MOD1_MASK));
    assert_eq!(entry.position(), 6);
    assert!(gtk::bindings_activate(&entry, *key::Right, Mod::MOD1_MASK | Mod::SHIFT_MASK));
    assert_eq!(entry.selection_bounds(), Some((6, 11)));
    entry.set_position(-1);
    assert!(gtk::bindings_activate(&entry, *key::BackSpace, Mod::CONTROL_MASK));
    assert_eq!(entry.text(), "hello ");
    window.close();
}

#[test]
#[ignore = "run alone under xvfb-run with --ignored --nocapture"]
fn benchmark_field_suggestions() {
    use std::time::Instant;
    gtk::init().unwrap();
    for size in [100, 1000, 10_000] {
        let source = (0..size)
            .map(|i| nova_core::SearchField {
                label: format!("Property {i}"),
                key: format!("schema:field_{i}"),
                kind: nova_core::query::FieldType::Text,
                iri: String::new(),
                values: vec![],
            })
            .collect();
        let start = Instant::now();
        let picks = Rc::new(filters::picks(source));
        let fields = Rc::new(FieldNames::new(&picks));
        let setup = start.elapsed();
        let entry = gtk::Entry::new();
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.add(&entry);
        let menu = build(&entry, fields, picks.clone());
        window.show_all();
        let mut timings = Vec::new();
        for i in 0..510 {
            let input =
                ["p", "pr", "prop", "schema:f", "field_9", "y 4", "missing", "property 85", "size", "_123"][i % 10];
            let start = Instant::now();
            std::hint::black_box(filters::typed_field(&picks, input));
            menu.open(input);
            if i >= 10 {
                timings.push(start.elapsed());
            }
        }
        timings.sort_unstable();
        eprintln!(
            "{size} fields: setup {setup:?}, match + GTK update median {:?}, p95 {:?}",
            timings[250], timings[474]
        );
        window.close();
    }
}
