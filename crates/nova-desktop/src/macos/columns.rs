//! The file-list menu and its column chooser.
use super::*;
use crate::columns::{Column, Picker, ACTIONS, FILTER, HINT};
use crate::detail::Check;

pub(super) fn menu(bus: &Bus, menu: Retained<NSMenu>) -> Retained<NSMenu> {
    if menu.numberOfItems() > 0 {
        menu.addItem(&NSMenuItem::separatorItem(main()));
    }
    let bus = bus.clone();
    let action = Action::EditColumns;
    menu.addItem(&item(action.label(), move || bus.send(Event::Run(action, None))));
    menu
}

pub(super) fn edit(picker: Picker) -> Option<Vec<Column>> {
    let dialog = Dialog::new(Action::EditColumns.label(), "Cancel", Some("Apply"), 18.);
    let area = &dialog.content;
    width(area, 600.);
    area.addArrangedSubview(&label(HINT, TEXT, INK));
    let search = NSSearchField::new(main());
    dress(&search);
    search.setPlaceholderString(Some(&ns(FILTER)));
    add_wide(area, &search);
    let heads = picker.headings;
    let columns = [(heads[0], 210.), (heads[1], 200.), (heads[2], 170.)];
    let data = Rc::new(RefCell::new(picker));
    let shown = data.clone();
    let table = Rc::new(Table::new(
        &columns,
        LIST,
        Hooks {
            cell: Box::new(move |i, col| {
                let data = shown.borrow();
                let Some(row) = data.rows().nth(i) else { return Shows::default() };
                let mut cell = Shows::text(&row.cells[col]);
                if col == 0 {
                    cell.leads.push(Lead::Check(if row.checked { Check::On } else { Check::Off }));
                }
                cell
            }),
            ..Default::default()
        },
    ));
    let (weak, checks) = (Rc::downgrade(&table), data.clone());
    let flip = Rc::new(move |i| {
        let checked = checks.borrow().rows().nth(i).is_some_and(|c| c.checked);
        checks.borrow_mut().check(i, !checked);
        if let Some(table) = weak.upgrade() {
            table.refresh();
        }
    });
    table.hook(|hooks| {
        let press = flip.clone();
        hooks.press = Box::new(move |i, _| press(i));
        hooks.key = Box::new(move |key, i| match key {
            Key::Space => {
                flip(i);
                true
            }
            Key::Enter => {
                shell::finish(OK);
                true
            }
            _ => false,
        });
    });
    table.frame.setBorderType(NSBorderType::LineBorder);
    height(&table.frame, 286.);
    add_wide(area, &table.frame);
    table.show(data.borrow().rows().len(), Some(0), None);
    let (filtered, entries) = (data.clone(), table.clone());
    let _typed = Typed::search(&search, move |query| {
        filtered.borrow_mut().filter(&query);
        entries.show(filtered.borrow().rows().len(), Some(0), None);
    });
    let buttons = line(8.);
    for (button, title) in ACTIONS.iter().enumerate() {
        if button == 2 {
            buttons.addArrangedSubview(&spring());
        }
        let (data, table, search) = (data.clone(), table.clone(), search.clone());
        buttons.addArrangedSubview(&Push::new(title, false, move || {
            let row = data.borrow_mut().action(button, table.picked());
            search.setStringValue(&ns(""));
            table.show(data.borrow().rows().len(), row, None);
            if let Some(i) = row {
                table.view.scrollRowToVisible(i as NSInteger);
            }
            focus(&table.view);
        }));
    }
    add_wide(area, &buttons);
    dialog.window.setInitialFirstResponder(Some(&search));
    while dialog.run() == OK {
        let selected = data.borrow().selected();
        if !selected.is_empty() {
            return Some(selected);
        }
        alert(Action::EditColumns.label(), "Choose at least one column.");
    }
    None
}
