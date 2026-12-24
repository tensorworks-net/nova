//! The controls of a form, in a window or on a page.
use super::kit::*;
use super::table::{Cell, Hooks, Key, Lead, Look, Table, LIST};
use crate::controller::{key_choices, read_height, Field, Grid};
use crate::detail::Check;
use crate::limit::Limit;
use crate::view::Action;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly, Message};
use objc2_app_kit::*;
use objc2_foundation::*;
use std::cell::RefCell;
use std::rc::Rc;

pub type Values = Vec<Box<dyn Fn() -> String>>;

define_class!(
    // SAFETY: NSObject has no requirements for subclasses.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "NovaTyped"]
    #[ivars = Box<dyn Fn(bool)>]
    /// Hears of every change in a text box, and whether it was picked from a list.
    pub struct Typed;

    // SAFETY: NSObjectProtocol has no requirements.
    unsafe impl NSObjectProtocol for Typed {}

    // SAFETY: the signature is that of the protocol.
    unsafe impl NSControlTextEditingDelegate for Typed {
        #[unsafe(method(controlTextDidChange:))]
        fn changed(&self, _note: &NSNotification) {
            (self.ivars())(false);
        }
    }

    // SAFETY: these have no requirements.
    unsafe impl NSTextFieldDelegate for Typed {}

    // SAFETY: as above.
    unsafe impl NSSearchFieldDelegate for Typed {}

    // SAFETY: the signature is that of the protocol.
    unsafe impl NSComboBoxDelegate for Typed {
        #[unsafe(method(comboBoxSelectionDidChange:))]
        fn picked(&self, _note: &NSNotification) {
            (self.ivars())(true);
        }
    }
);

impl Typed {
    /// The text box only refers to the result, so keep it.
    pub fn new(act: impl Fn(bool) + 'static) -> Retained<Self> {
        let this = Self::alloc(main()).set_ivars(Box::new(act));
        // SAFETY: the signature of `init` is correct.
        unsafe { msg_send![super(this), init] }
    }

    /// Report every change in a search box, also when its button clears it.
    pub fn search(field: &NSSearchField, act: impl Fn(String) + 'static) -> Retained<Self> {
        let act = Rc::new(act);
        let (typed, own) = (act.clone(), Weak::from_retained(&field.retain()));
        let text = move || own.load().map(|field| field.stringValue().to_string()).unwrap_or_default();
        let now = text.clone();
        let this = Self::new(move |_| typed(now()));
        field.setSendsWholeSearchString(true);
        on(field, move || act(text()));
        // SAFETY: the box and the delegate are used on the same thread.
        unsafe { NSSearchField::setDelegate(field, Some(ProtocolObject::from_ref(&*this))) };
        this
    }

    pub fn watch(field: &NSTextField, act: impl Fn() + 'static) -> Retained<Self> {
        let this = Self::new(move |_| act());
        // SAFETY: the box and the delegate are used on the same thread.
        unsafe { field.setDelegate(Some(ProtocolObject::from_ref(&*this))) };
        this
    }
}

pub fn text_box(text: &str) -> Retained<NSTextField> {
    let field = NSTextField::textFieldWithString(&ns(text), main());
    dress(&field);
    field
}

/// The look of every text box.
pub fn dress(field: &NSTextField) {
    field.setFont(Some(&font(TEXT)));
    field.setTextColor(Some(&color(INK)));
    if let Some(cell) = field.cell() {
        cell.setScrollable(true);
        cell.setWraps(false);
        cell.setUsesSingleLineMode(true);
    }
    field.setContentHuggingPriority_forOrientation(1., NSLayoutConstraintOrientation::Horizontal);
    field.setContentCompressionResistancePriority_forOrientation(200., NSLayoutConstraintOrientation::Horizontal);
}

/// Text to select and copy.
fn fixed_box(text: &str) -> Retained<NSTextField> {
    let field = text_box(text);
    field.setEditable(false);
    field.setSelectable(true);
    field.setDrawsBackground(true);
    field.setBackgroundColor(Some(&color(PAGE)));
    field.setToolTip(Some(&ns(text)));
    field
}

pub fn popup(choices: impl IntoIterator<Item = String>, selected: usize) -> Retained<NSPopUpButton> {
    let popup = NSPopUpButton::initWithFrame_pullsDown(NSPopUpButton::alloc(main()), rect(0., 0., 100., 25.), false);
    popup.setFont(Some(&font(TEXT)));
    fill_popup(&popup, choices);
    popup.selectItemAtIndex(selected as NSInteger);
    popup.setContentHuggingPriority_forOrientation(1., NSLayoutConstraintOrientation::Horizontal);
    popup.setContentCompressionResistancePriority_forOrientation(200., NSLayoutConstraintOrientation::Horizontal);
    popup
}

/// Titles can repeat here, which `addItemWithTitle` would not allow.
pub fn fill_popup(popup: &NSPopUpButton, choices: impl IntoIterator<Item = String>) {
    popup.removeAllItems();
    if let Some(menu) = popup.menu() {
        for choice in choices {
            // SAFETY: the item has no action.
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(main()), &ns(&choice), None, &ns(""))
            };
            menu.addItem(&item);
        }
    }
}

pub fn chosen(popup: &NSPopUpButton) -> usize {
    usize::try_from(popup.indexOfSelectedItem()).unwrap_or_default()
}

fn is_on(check: &NSButton) -> bool {
    check.state() == NSControlStateValueOn
}

/// Controls that only work while all of these boxes are checked.
#[derive(Default)]
struct Gates(RefCell<Vec<Gate>>);

type Gate = (Retained<NSControl>, Vec<Retained<NSButton>>);

impl Gates {
    fn sync(&self) {
        for (control, boxes) in &*self.0.borrow() {
            control.setEnabled(boxes.iter().all(|check| is_on(check)));
        }
    }
}

fn check_box(name: &str, on: bool, gates: &Rc<Gates>) -> Retained<NSButton> {
    // SAFETY: the target is set below.
    let check = unsafe { NSButton::checkboxWithTitle_target_action(&ns(name), None, None, main()) };
    check.setFont(Some(&font(TEXT)));
    check.setState(if on { NSControlStateValueOn } else { NSControlStateValueOff });
    let gates = Rc::downgrade(gates);
    self::on(&check, move || {
        if let Some(gates) = gates.upgrade() {
            gates.sync();
        }
    });
    check
}

/// The menu that copies the address in a row of indexes.
pub fn url_menu(urls: Vec<(Action, String)>) -> Retained<NSMenu> {
    let menu = menu("");
    for (action, url) in urls {
        menu.addItem(&item(action.label(), move || copy(&url)));
    }
    menu
}

/// Rows to choose one from, or to check.
fn grid_table(
    area: &NSStackView,
    grid: &Grid,
    tall: f64,
    selected: Option<usize>,
    checks: Option<&[bool]>,
) -> (Retained<NSView>, Box<dyn Fn() -> String>) {
    let columns: Vec<_> =
        grid.columns.iter().map(|(name, width)| (*name, if *width == 0 { 150. } else { f64::from(*width) })).collect();
    let grow = grid.columns.iter().position(|(_, width)| *width == 0).unwrap_or(grid.columns.len() - 1);
    let on = checks.map(|checks| Rc::new(RefCell::new(checks.to_vec())));
    let (rows, ids, marks) = (Rc::new(grid.rows.clone()), grid.index_ids.clone(), on.clone());
    let shown = rows.clone();
    let hooks = Hooks {
        cell: Box::new(move |row, col| {
            let mut cell = Cell::text(shown.get(row).and_then(|r| r.get(col)).cloned().unwrap_or_default());
            if let Some(marks) = marks.as_ref().filter(|_| col == 0) {
                let on = marks.borrow().get(row).copied().unwrap_or_default();
                cell.leads.push(Lead::Check(if on { Check::On } else { Check::Off }));
            }
            cell
        }),
        menu: Box::new(move |row| {
            let root = ids.get(row).filter(|id| !id.is_empty())?;
            Some(url_menu(vec![(Action::CopyUrl, nova_core::url(root, None))]))
        }),
        ..Default::default()
    };
    let table = Rc::new(Table::new(&columns, Look { grow, ..LIST }, hooks));
    let view = Weak::from_retained(&table.view);
    let enter = move |key| {
        let accepts = key == Key::Enter;
        if let Some(view) = view.load().filter(|_| accepts) {
            accept(&view);
        }
        accepts
    };
    if let Some(on) = &on {
        let (weak, on) = (Rc::downgrade(&table), on.clone());
        let flip = Rc::new(move |row: usize| {
            if let Some(on) = on.borrow_mut().get_mut(row) {
                *on = !*on;
            }
            if let Some(table) = weak.upgrade() {
                table.refresh();
            }
        });
        let press = flip.clone();
        table.hook(|hooks| {
            hooks.press = Box::new(move |row, _| press(row));
            hooks.key = Box::new(move |key, row| {
                let space = key == Key::Space;
                if space {
                    flip(row);
                }
                space || enter(key)
            });
        });
    } else {
        table.hook(|hooks| hooks.key = Box::new(move |key, _| enter(key)));
    }
    table.frame.setBorderType(NSBorderType::LineBorder);
    height(&table.frame, tall);
    add_wide(area, &table.frame);
    table.show(rows.len(), selected.or_else(|| on.is_some().then_some(0)), None);
    if let Some(row) = table.picked() {
        table.view.scrollRowToVisible(row as NSInteger);
    }
    let view = Retained::into_super(Retained::into_super(table.view.clone()));
    let read: Box<dyn Fn() -> String> = match on {
        Some(on) => Box::new(move || {
            // The list lives as long as the form.
            let _ = &table;
            on.borrow().iter().map(|on| if *on { '1' } else { '0' }).collect()
        }),
        None => Box::new(move || table.picked().map(|row| row.to_string()).unwrap_or_default()),
    };
    (Retained::into_super(view), read)
}

/// Pick a folder, starting at this one.
fn choose_folder(current: &str) -> Option<String> {
    let panel = NSOpenPanel::openPanel(main());
    panel.setCanChooseDirectories(true);
    panel.setCanChooseFiles(false);
    panel.setCanCreateDirectories(true);
    panel.setMessage(Some(&ns("Choose folder")));
    panel.setPrompt(Some(&ns("Select")));
    if !current.is_empty() {
        panel.setDirectoryURL(Some(&NSURL::fileURLWithPath_isDirectory(&ns(current), true)));
    }
    if panel.runModal() != NSModalResponseOK {
        return None;
    }
    panel.URL()?.path().map(|path| path.to_string())
}

fn limit_field(area: &NSStackView, value: &str, limit: &Limit) -> Retained<NSTextField> {
    let (field, end) = (text_box(value), limit.end());
    width(&field, 110.);
    // SAFETY: the target is set below.
    let slider = unsafe { NSSlider::sliderWithTarget_action(None, None, main()) };
    slider.setMinValue(0.);
    slider.setMaxValue(end as f64);
    slider.setContinuous(true);
    slider.setDoubleValue(limit.position(value).unwrap_or(end) as f64);
    let ends = line(0.);
    ends.addArrangedSubview(&label(&limit.text(0), SMALL, MUTED));
    ends.addArrangedSubview(&spring());
    ends.addArrangedSubview(&label(&limit.text(end), SMALL, MUTED));
    let track = column(2.);
    add_wide(&track, &slider);
    add_wide(&track, &ends);
    let row = line(12.);
    row.setAlignment(NSLayoutAttribute::Top);
    row.addArrangedSubview(&track);
    row.addArrangedSubview(&field);
    add_wide(area, &row);

    let (typed, knob, scale) = (field.clone(), slider.clone(), limit.clone());
    let watch = Typed::watch(&field, move || {
        if let Some(at) = scale.position(&typed.stringValue().to_string()) {
            knob.setDoubleValue(at as f64);
        }
    });
    let (text, knob, scale) = (field.clone(), Weak::from_retained(&slider), limit.clone());
    on(&slider, move || {
        let _ = &watch;
        let Some(knob) = knob.load() else { return };
        let at = knob.doubleValue().round();
        knob.setDoubleValue(at);
        if let Some(new) = scale.settle(&text.stringValue().to_string(), at as usize) {
            text.setStringValue(&ns(&new));
        }
    });
    field
}

/// Controls of a form, and how to read them.
pub struct Form {
    pub read: Values,
    /// Where typing starts.
    pub first: Option<Retained<NSView>>,
    _gates: Rc<Gates>,
}

impl Form {
    pub fn values(&self) -> Vec<String> {
        self.read.iter().map(|read| read()).collect()
    }
}

fn view_of(field: &NSTextField) -> Retained<NSView> {
    Retained::into_super(Retained::into_super(field.retain()))
}

/// Add controls to a column. Buttons report a press after storing their name.
pub fn add_fields(area: &NSStackView, fields: &[Field], pressed: impl Fn() + 'static) -> Form {
    let pressed = Rc::new(pressed);
    let gates = Rc::<Gates>::default();
    let mut read = Values::new();
    let (mut first, mut list) = (None::<Retained<NSView>>, None);
    // The boxes that the controls from here on depend on, and the last one.
    let (mut open, mut last) = (vec![], None::<Retained<NSButton>>);
    let gate = |control: &NSControl, boxes: &[Retained<NSButton>]| {
        if !boxes.is_empty() {
            gates.0.borrow_mut().push((control.retain(), boxes.to_vec()));
        }
    };
    let name_of = |name: &str| add_wide(area, &label(name, SMALL, MUTED));
    for field in fields {
        match field {
            Field::List(name, grid, selected, height) => {
                name_of(name);
                let (view, value) = grid_table(area, grid, f64::from(*height), Some(*selected), None);
                list.get_or_insert(view);
                read.push(value);
            }
            Field::Checks(name, grid, checks) => {
                name_of(name);
                let (view, value) = grid_table(area, grid, 200., None, Some(checks));
                list.get_or_insert(view);
                read.push(value);
            }
            Field::History(_) => unreachable!("only in a window with a side menu"),
            Field::Buttons(names) => {
                let row = line(6.);
                let clicked = Rc::<RefCell<String>>::default();
                for &name in *names {
                    let (clicked, pressed, own) = (clicked.clone(), pressed.clone(), name.to_owned());
                    row.addArrangedSubview(&Push::new(name, false, move || {
                        clicked.borrow_mut().clone_from(&own);
                        pressed();
                    }));
                }
                area.addArrangedSubview(&row);
                read.push(Box::new(move || clicked.borrow().clone()));
            }
            Field::Table(table, rows, picks) => {
                let (view, value) = super::rows::add_table(area, *table, rows, picks.clone());
                if first.is_none() {
                    first = view;
                }
                read.push(value);
            }
            Field::Check(name, on) => {
                let check = check_box(name, *on, &gates);
                gate(&check, &open);
                area.addArrangedSubview(&check);
                last = Some(check.clone());
                read.push(Box::new(move || is_on(&check).to_string()));
            }
            Field::Key(name, keys, selected) => {
                name_of(name);
                let (labels, at) = key_choices(keys, selected);
                let popup = popup(labels, at);
                let boxes: Vec<_> = open.iter().cloned().chain(last.clone()).collect();
                gate(&popup, &boxes);
                add_wide(area, &popup);
                let ids: Vec<_> = keys.iter().map(|(id, _)| id.clone()).collect();
                read.push(Box::new(move || ids.get(chosen(&popup)).cloned().unwrap_or_default()));
            }
            Field::More(name, on) => {
                let check = check_box(name, *on, &gates);
                area.addArrangedSubview(&check);
                open.push(check.clone());
                read.push(Box::new(move || is_on(&check).to_string()));
            }
            Field::Read(text) => {
                let (_, frame) = reader(text.trim_end(), true);
                frame.setBorderType(NSBorderType::LineBorder);
                height(&frame, read_height(text, 250).into());
                add_wide(area, &frame);
                read.push(Box::new(String::new));
            }
            Field::Choice(name, options) => {
                name_of(name);
                let popup = popup(options.iter().cloned(), 0);
                add_wide(area, &popup);
                let options = options.clone();
                read.push(Box::new(move || options.get(chosen(&popup)).cloned().unwrap_or_default()));
            }
            Field::Path(name, value) => {
                name_of(name);
                add_wide(area, &fixed_box(value));
                read.push(Box::new(String::new));
            }
            Field::Folder { label: name, value: current, reset, default } => {
                name_of(name);
                let (row, field) = (line(6.), text_box(current));
                row.addArrangedSubview(&field);
                let path = field.clone();
                row.addArrangedSubview(&Push::new("Browse…", false, move || {
                    if let Some(folder) = choose_folder(&path.stringValue().to_string()) {
                        path.setStringValue(&ns(&folder));
                        focus(&path);
                    }
                }));
                let (path, default) = (field.clone(), default.to_string());
                row.addArrangedSubview(&Push::new(reset, false, move || {
                    path.setStringValue(&ns(&default));
                    focus(&path);
                }));
                add_wide(area, &row);
                first = Some(view_of(&field));
                read.push(Box::new(move || field.stringValue().to_string()));
            }
            Field::Limit(name, value, limit) => {
                name_of(name);
                let field = limit_field(area, value, limit);
                if read.is_empty() {
                    first = Some(view_of(&field));
                }
                read.push(Box::new(move || field.stringValue().to_string()));
            }
            Field::Text(name, _) | Field::Secret(name) => {
                name_of(name);
                let field = if let Field::Text(_, initial) = field {
                    text_box(initial)
                } else {
                    let secret = NSSecureTextField::new(main());
                    dress(&secret);
                    Retained::into_super(secret)
                };
                field.setAccessibilityLabel(Some(&ns(name)));
                gate(&field, &open);
                add_wide(area, &field);
                if read.is_empty() {
                    first = Some(view_of(&field));
                }
                read.push(Box::new(move || field.stringValue().to_string()));
            }
        }
    }
    gates.sync();
    Form { read, first: first.or(list), _gates: gates }
}
