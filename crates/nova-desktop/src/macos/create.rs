//! The key table and its inline editor on Create index.
use super::*;
use crate::controller::create::{self, Draft, Key};
use objc2::runtime::AnyObject;
use objc2::AnyThread;

pub(super) struct Keys {
    pub options: create::Options,
    draft: RefCell<Draft>,
    table: Table,
    empty: Retained<NSTextField>,
    add: [Retained<NSPopUpButton>; 3],
    remove: Retained<Push>,
    editor: Retained<NSStackView>,
    name: Retained<NSTextField>,
    apply: Retained<Push>,
    permissions: Retained<NSStackView>,
    roles: [Retained<NSButton>; 4],
    required: [Retained<NSPopUpButton>; 4],
    warnings: [Retained<NSTextField>; 2],
}

/// Native menu items keep their plain titles for keyboard navigation. A shared
/// right tab stop aligns the ID column even with a proportional system font.
fn key_menu(title: &str, options: &[(create::MenuLabel, create::Choice)]) -> Retained<NSPopUpButton> {
    let titles = std::iter::once(title.to_owned()).chain(options.iter().map(|(label, _)| label.title()));
    let menu = form::popup(titles, 0);
    let font = NSFont::menuFontOfSize(0.);
    let mut width = 280_f64;
    let mut rows = Vec::new();
    for (i, (label, _)) in options.iter().enumerate() {
        if label.id.is_empty() {
            continue;
        }
        let mut name: String = label.name.chars().take(64).collect();
        if name != label.name || text_width(&name, &font) > 320. {
            while text_width(&name, &font) > 300. {
                name.pop();
            }
            name.push('…');
        }
        width = width.max(text_width(&name, &font) + 24. + text_width(&label.id, &font));
        rows.push((i + 1, format!("{name}\t{}", label.id)));
    }
    let style = NSMutableParagraphStyle::new();
    // SAFETY: no tab options are needed. These AppKit keys take a font and a paragraph style.
    unsafe {
        let tab = NSTextTab::initWithTextAlignment_location_options(
            NSTextTab::alloc(),
            NSTextAlignment::Right,
            width,
            &NSDictionary::new(),
        );
        style.setTabStops(Some(&NSArray::from_retained_slice(&[tab])));
        let attrs: Retained<NSDictionary<NSAttributedStringKey, AnyObject>> = NSDictionary::from_slices(
            &[NSFontAttributeName, NSParagraphStyleAttributeName],
            &[font.as_ref(), style.as_ref()],
        );
        for (i, text) in rows {
            if let Some(item) = menu.itemAtIndex(i as NSInteger) {
                let title = NSAttributedString::initWithString_attributes(
                    NSAttributedString::alloc(),
                    &ns(&text),
                    Some(&attrs),
                );
                item.setAttributedTitle(Some(&title));
            }
        }
    }
    menu
}

impl Keys {
    pub fn new(panel: &NSStackView, bus: &Bus, catalog: &Catalog, values: &[String]) -> Rc<Self> {
        let options = create::options(catalog);
        let draft = Draft::restore(values);
        let [kind, key, id, permissions] = create::HEADINGS;
        let table = Table::new(
            &[(kind, 108.), (key, 160.), (id, 122.), (permissions, 282.)],
            Look { grow: 3, height: 26., ..LIST },
            Hooks::default(),
        );
        table.view.tableColumns().objectAtIndex(create::ID_COLUMN).headerCell().setAlignment(NSTextAlignment::Right);
        height(&table.frame, 156.);
        table.frame.setBorderType(NSBorderType::LineBorder);
        add_wide(panel, &table.frame);
        let empty = label(create::EMPTY, TEXT, MUTED);
        empty.setTranslatesAutoresizingMaskIntoConstraints(false);
        table.frame.addSubview(&empty);
        empty.centerXAnchor().constraintEqualToAnchor(&table.frame.centerXAnchor()).setActive(true);
        empty.centerYAnchor().constraintEqualToAnchor_constant(&table.frame.centerYAnchor(), 12.).setActive(true);
        let bar = line(8.);
        let add = std::array::from_fn(|i| {
            let menu = key_menu(create::ADD[i], &options[i]);
            width(&menu, 162.);
            bar.addArrangedSubview(&menu);
            menu
        });
        bar.addArrangedSubview(&spring());
        let keys = Rc::new_cyclic(|weak: &std::rc::Weak<Self>| {
            let owner = weak.clone();
            let remove = Push::new("Remove", false, move || {
                if let Some(keys) = owner.upgrade() {
                    keys.draft.borrow_mut().remove();
                    keys.refresh();
                }
            });
            bar.addArrangedSubview(&remove);
            add_wide(panel, &bar);

            let editor = line(8.);
            let name = form::text_box(&draft.text);
            editor.addArrangedSubview(&name);
            let (owner, bus) = (weak.clone(), bus.clone());
            let apply = Push::new("Generate", false, move || {
                let Some(keys) = owner.upgrade() else { return };
                let input = keys.draft.borrow().input;
                if let Some(input) = input {
                    bus.send(Event::AddSigner(input, keys.name.stringValue().to_string()));
                }
            });
            editor.addArrangedSubview(&apply);
            let owner = weak.clone();
            editor.addArrangedSubview(&Push::new("Cancel", false, move || {
                if let Some(keys) = owner.upgrade() {
                    keys.draft.borrow_mut().cancel();
                    keys.refresh();
                    focus(&keys.add[0]);
                }
            }));
            add_wide(panel, &editor);

            let permissions = line(8.);
            permissions.setAlignment(NSLayoutAttribute::Top);
            let roles = create::ROLES_SHORT.map(|title| form::check_box(title, false));
            let required = std::array::from_fn(|i| {
                let group = column(4.);
                width(&group, 173.);
                group.addArrangedSubview(&roles[i]);
                let count = form::popup([], 0);
                count.setAccessibilityLabel(Some(&ns(create::REQUIRED)));
                add_wide(&group, &count);
                permissions.addArrangedSubview(&group);
                count
            });
            panel.addArrangedSubview(&permissions);
            let warnings = create::WARNINGS.map(|message| {
                let warning = label(message, TEXT, 0xb42332);
                add_wide(panel, &warning);
                warning
            });
            Self {
                options,
                draft: RefCell::new(draft),
                table,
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
            }
        });
        keys.table.hook(|hooks| {
            let weak = Rc::downgrade(&keys);
            hooks.cell = Box::new(move |row, col| {
                let Some(keys) = weak.upgrade() else { return Shows::default() };
                let draft = keys.draft.borrow();
                draft
                    .rows
                    .get(row)
                    .map(|r| Shows { right: col == create::ID_COLUMN, ..Shows::text(&r.cells()[col]) })
                    .unwrap_or_default()
            });
            let weak = Rc::downgrade(&keys);
            hooks.pick = Box::new(move |selected| {
                if let Some(keys) = weak.upgrade() {
                    keys.draft.borrow_mut().selected = selected;
                    keys.sync_controls();
                }
            });
        });
        for (i, menu) in keys.add.iter().enumerate() {
            let weak = Rc::downgrade(&keys);
            on(menu, move || {
                let Some(keys) = weak.upgrade() else { return };
                let Some(at) = form::chosen(&keys.add[i]).checked_sub(1) else { return };
                keys.add[i].selectItemAtIndex(0);
                keys.draft.borrow_mut().choose(&keys.options[i][at].1);
                keys.refresh();
                if !keys.editor.isHidden() {
                    focus(&keys.name);
                }
            });
        }
        for i in 0..4 {
            let weak = Rc::downgrade(&keys);
            on(&keys.roles[i], move || {
                if let Some(keys) = weak.upgrade() {
                    keys.draft.borrow_mut().toggle(i);
                    keys.refresh();
                }
            });
            let weak = Rc::downgrade(&keys);
            on(&keys.required[i], move || {
                if let Some(keys) = weak.upgrade() {
                    keys.draft.borrow_mut().required[i] = form::chosen(&keys.required[i]) + 1;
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
        draft.text = self.name.stringValue().to_string();
        draft.encode()
    }

    fn refresh(&self) {
        let draft = self.draft.borrow();
        self.table.show(draft.rows.len(), draft.selected, Some(self.table.top()));
        if let Some(i) = draft.selected {
            self.table.view.scrollRowToVisible(i as NSInteger);
        }
        self.sync_controls();
    }

    fn sync_controls(&self) {
        let draft = self.draft.borrow();
        self.empty.setHidden(!draft.rows.is_empty());
        self.remove.setEnabled(draft.selected.is_some());
        for (control, enabled) in self.add.iter().zip(draft.can_add()) {
            control.setEnabled(enabled);
        }
        for (label, warn) in self.warnings.iter().zip(draft.access()) {
            label.setHidden(!warn);
        }
        self.editor.setHidden(draft.input.is_none());
        if let Some(input) = draft.input {
            let (hint, action) = input.labels();
            self.name.setPlaceholderString(Some(&ns(hint)));
            self.name.setAccessibilityLabel(Some(&ns(hint)));
            self.apply.setTitle(&ns(action));
        } else {
            set_text(&self.name, "");
        }
        let roles = draft.roles().filter(|_| draft.input.is_none());
        self.permissions.setHidden(roles.is_none());
        if let Some(roles) = roles {
            for (i, n) in draft.counts().into_iter().enumerate() {
                self.roles[i].setState(if roles[i] { NSControlStateValueOn } else { NSControlStateValueOff });
                let combo = &self.required[i];
                combo.setHidden(n < 2);
                if n > 1 {
                    form::fill_popup(combo, (1..=n).map(|j| format!("{j} of {n} required")));
                    combo.selectItemAtIndex((draft.required[i] - 1) as NSInteger);
                }
            }
        }
    }
}
