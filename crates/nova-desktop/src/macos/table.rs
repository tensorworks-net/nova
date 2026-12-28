//! Every list in Nova. A list only knows how many rows it has and asks for the contents of those in view.
use super::kit::*;
use crate::detail::Check;
use crate::graph;
use crate::shield;
use crate::view::Tone;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::*;
use std::cell::{Cell as Shared, RefCell};
use std::ops::Range;

pub const ROW: f64 = 22.;
const PAD: f64 = 5.;

/// What a cell has in front of its text.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Lead {
    Gap(f64),
    /// Opens and closes a folder.
    Arrow(bool),
    Check(Check),
    Sign(&'static str, u32),
    Icon(&'static str),
    /// An icon with a padlock.
    Locked(&'static str),
}

impl Lead {
    fn width(&self) -> f64 {
        match self {
            Lead::Gap(width) => *width,
            Lead::Arrow(_) => 18.,
            _ => 22.,
        }
    }

    fn answers(&self) -> bool {
        matches!(self, Lead::Arrow(_) | Lead::Check(_))
    }
}

#[derive(Clone, Default)]
pub struct Cell {
    pub leads: Vec<Lead>,
    pub text: String,
    /// Another color than usual, and small text.
    pub muted: bool,
    pub right: bool,
    pub bar: Option<graph::Bar>,
    /// A shield behind the text.
    pub tail: Option<shield::Picture>,
}

impl Cell {
    pub fn text(text: impl Into<String>) -> Self {
        Self { text: text.into(), ..Default::default() }
    }

    fn lead_at(&self, x: f64) -> Option<Lead> {
        let mut left = 0.;
        self.leads.iter().copied().find(|lead| {
            left += lead.width();
            x < left
        })
    }

    fn spoken(&self) -> String {
        let state = self.leads.iter().find_map(|lead| match lead {
            Lead::Sign("✓", _) => Some("Downloaded"),
            Lead::Sign("↓", _) => Some("Downloading"),
            Lead::Check(Check::On) => Some("Checked"),
            Lead::Check(Check::Off) => Some("Not checked"),
            Lead::Check(Check::Mixed) => Some("Partly checked"),
            Lead::Locked(_) => Some("Needs a key"),
            _ => None,
        });
        let text = self.bar.as_ref().map_or_else(|| self.text.clone(), graph::Bar::label);
        state.map_or(text.clone(), |state| format!("{text}, {state}"))
    }
}

/// A key that a list may answer to itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Key {
    Left,
    Right,
    Space,
    Delete,
    Enter,
    Copy,
}

/// What a list shows and does.
pub struct Hooks {
    /// The contents of a row and column.
    pub cell: Box<dyn Fn(usize, usize) -> Cell>,
    pub tone: Box<dyn Fn(usize) -> Tone>,
    /// Whether a row can be selected.
    pub can_pick: Box<dyn Fn(usize) -> bool>,
    /// The user selected another row.
    pub pick: Box<dyn Fn(Option<usize>)>,
    pub header: Box<dyn Fn(usize)>,
    /// The selected row was pressed again.
    pub again: Box<dyn Fn(usize)>,
    /// A double click, or Enter.
    pub open: Box<dyn Fn(usize)>,
    pub menu: Box<dyn Fn(usize) -> Option<Retained<NSMenu>>>,
    /// The arrow or the box of a row was pressed.
    pub press: Box<dyn Fn(usize, Lead)>,
    /// Whether the key did something.
    pub key: Box<dyn Fn(Key, usize) -> bool>,
    /// Other rows came into view.
    pub seen: Box<dyn Fn(Range<usize>)>,
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            cell: Box::new(|_, _| Cell::default()),
            tone: Box::new(|_| Tone::Plain),
            can_pick: Box::new(|_| true),
            pick: Box::new(|_| ()),
            header: Box::new(|_| ()),
            again: Box::new(|_| ()),
            open: Box::new(|_| ()),
            menu: Box::new(|_| None),
            press: Box::new(|_, _| ()),
            key: Box::new(|_, _| false),
            seen: Box::new(|_| ()),
        }
    }
}

/// How a list looks.
#[derive(Clone, Copy)]
pub struct Look {
    pub height: f64,
    pub header: bool,
    /// The normal row and the one below the pointer.
    pub back: [u32; 2],
    /// The column that gets the room that is left.
    pub grow: usize,
}

pub const LIST: Look = Look { height: ROW, header: true, back: [0xffffff, 0xebf4ff], grow: 0 };
pub const SIDE: Look = Look { height: 27., header: false, back: [LIGHT, 0xe3eaf4], grow: 0 };

define_class!(
    // SAFETY: NSView has no requirements for these methods.
    #[unsafe(super(NSView))]
    #[name = "NovaCell"]
    #[ivars = RefCell<Cell>]
    struct CellView;

    impl CellView {
        #[unsafe(method(isFlipped))]
        fn flipped(&self) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw(&self, _dirty: NSRect) {
            let (cell, all) = (self.ivars().borrow(), self.bounds());
            let NSSize { width, height } = all.size;
            if let Some(bar) = &cell.bar {
                return draw_bar(bar, rect(6., 0., width - 12., height));
            }
            let mut x = 0.;
            for lead in &cell.leads {
                let place = rect(x, 0., lead.width(), height);
                x += lead.width();
                match *lead {
                    Lead::Gap(_) => (),
                    Lead::Arrow(open) => {
                        draw_symbol(if open { "chevron.down" } else { "chevron.right" }, 9., MUTED, place)
                    }
                    Lead::Check(check) => draw_check(check, place),
                    Lead::Sign(sign, ink) => write(sign, &NSFont::boldSystemFontOfSize(TEXT), ink, Side::Middle, place),
                    Lead::Icon(name) => draw_symbol(name, 13., CELL, place),
                    Lead::Locked(name) => {
                        draw_symbol(name, 13., CELL, rect(x - lead.width(), -1., lead.width() - 4., height - 2.));
                        draw_symbol("lock.fill", 7., CELL, rect(x - 10., height - 12., 9., 9.));
                    }
                }
            }
            let mut end = width - PAD;
            if let Some(picture) = cell.tail {
                draw_shield(picture, width - 4. - shield::SIZE, ((height - shield::SIZE) / 2.).floor());
                end = width - 24.;
            }
            let (size, ink) = if cell.muted { (11., MUTED) } else { (TEXT, CELL) };
            let side = if cell.right { Side::Right } else { Side::Left };
            write(&cell.text, &font(size), ink, side, rect(x + PAD, 0., end - x - PAD, height));
        }

        #[unsafe(method(isAccessibilityElement))]
        fn spoken(&self) -> bool {
            true
        }
    }
);

fn draw_check(check: Check, place: NSRect) {
    let (x, y) = (place.origin.x + 4.5, ((place.size.height - 14.) / 2.).floor() + 0.5);
    let shape = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect(x, y, 13., 13.), 3., 3.);
    let on = check != Check::Off;
    color(if on { BLUE } else { 0xffffff }).setFill();
    shape.fill();
    color(if on { BLUE } else { 0x9aa8bb }).setStroke();
    shape.stroke();
    if on {
        let name = if check == Check::On { "checkmark" } else { "minus" };
        draw_symbol(name, 9., 0xffffff, rect(x, y, 13., 13.));
    }
}

fn draw_shield(picture: shield::Picture, x: f64, y: f64) {
    let trace = |points: Vec<shield::Point>| {
        let path = NSBezierPath::bezierPath();
        let mut points = points.into_iter().map(|(left, top)| NSPoint::new(x + left, y + top));
        points.next().into_iter().for_each(|p| path.moveToPoint(p));
        points.for_each(|p| path.lineToPoint(p));
        path.closePath();
        path
    };
    let outline = trace(shield::outline());
    color(CELL).set();
    NSGraphicsContext::saveGraphicsState_class();
    outline.addClip();
    trace(picture.filling()).fill();
    NSGraphicsContext::restoreGraphicsState_class();
    outline.setLineWidth(shield::LINE);
    outline.setLineJoinStyle(NSLineJoinStyle::Round);
    outline.stroke();
}

/// The percentage has another color on the filled part.
fn draw_bar(bar: &graph::Bar, area: NSRect) {
    let height = f64::from(graph::BAR_HEIGHT);
    let y = ((area.size.height - height) / 2.).floor();
    let (label, font) = (bar.label(), font(11.));
    for (left, width, back) in bar.segments(area.size.width as i32) {
        let part = rect(area.origin.x + f64::from(left), y, width.into(), height);
        NSGraphicsContext::saveGraphicsState_class();
        NSBezierPath::clipRect(part);
        fill(part, rgb(back));
        let ink = if back == graph::TRACK { INK } else { 0xffffff };
        write(&label, &font, ink, Side::Middle, rect(area.origin.x, y, area.size.width, height));
        NSGraphicsContext::restoreGraphicsState_class();
    }
}

impl CellView {
    fn new() -> Retained<Self> {
        let this = Self::alloc(main()).set_ivars(RefCell::default());
        // SAFETY: the signature of the initializer is correct.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: rect(0., 0., 10., 10.)] };
        // SAFETY: the role is a constant of AppKit.
        this.setAccessibilityRole(Some(unsafe { NSAccessibilityStaticTextRole }));
        this
    }

    fn set(&self, cell: Cell) {
        self.setAccessibilityLabel(Some(&ns(&cell.spoken())));
        self.ivars().replace(cell);
        self.setNeedsDisplay(true);
    }
}

struct RowState {
    tone: Shared<Tone>,
    hot: Shared<bool>,
    back: [u32; 2],
    can_pick: Shared<bool>,
}

define_class!(
    // SAFETY: the overridden methods draw what NSTableRowView would.
    #[unsafe(super(NSTableRowView))]
    #[name = "NovaRow"]
    #[ivars = RowState]
    struct RowView;

    impl RowView {
        #[unsafe(method(drawRect:))]
        fn draw(&self, _dirty: NSRect) {
            let row = self.ivars();
            let [_, hot, selected] = row.tone.get().colors();
            let plain = row.tone.get() == Tone::Plain;
            fill(self.bounds(), match (self.isSelected(), row.hot.get() && row.can_pick.get()) {
                (true, _) => selected,
                (_, true) if !plain => hot,
                (_, false) if !plain => row.tone.get().colors()[0],
                (_, hot) => row.back[usize::from(hot)],
            });
        }

        #[unsafe(method(updateTrackingAreas))]
        fn track(&self) {
            for area in self.trackingAreas() {
                self.removeTrackingArea(&area);
            }
            let options = NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveInActiveApp
                | NSTrackingAreaOptions::InVisibleRect;
            // SAFETY: the row answers to the messages of the area, and there is no other information.
            unsafe {
                let area = NSTrackingArea::initWithRect_options_owner_userInfo(
                    <NSTrackingArea as objc2::AnyThread>::alloc(),
                    self.bounds(),
                    options,
                    Some(self),
                    None,
                );
                self.addTrackingArea(&area);
                msg_send![super(self), updateTrackingAreas]
            }
        }

        #[unsafe(method(mouseEntered:))]
        fn entered(&self, _event: &NSEvent) {
            self.ivars().hot.set(true);
            self.setNeedsDisplay(true);
        }

        #[unsafe(method(mouseExited:))]
        fn exited(&self, _event: &NSEvent) {
            self.ivars().hot.set(false);
            self.setNeedsDisplay(true);
        }
    }
);

impl RowView {
    fn new(back: [u32; 2]) -> Retained<Self> {
        let state = RowState { tone: Shared::default(), hot: Shared::new(false), back, can_pick: Shared::new(true) };
        let this = Self::alloc(main()).set_ivars(state);
        // SAFETY: the signature of the initializer is correct.
        unsafe { msg_send![super(this), initWithFrame: rect(0., 0., 10., 10.)] }
    }

    fn set(&self, tone: Tone, can_pick: bool) {
        self.ivars().can_pick.set(can_pick);
        self.ivars().tone.set(tone);
        self.setNeedsDisplay(true);
    }
}

pub struct State {
    hooks: RefCell<Hooks>,
    count: Shared<usize>,
    look: Look,
    /// Set while the list changes by itself.
    quiet: Shared<bool>,
    /// The last selection that was reported.
    told: Shared<Option<usize>>,
    /// Whether the keyboard selects.
    typing: Shared<bool>,
}

define_class!(
    // SAFETY: the overridden methods keep what NSTableView promises.
    #[unsafe(super(NSTableView))]
    #[name = "NovaTable"]
    #[ivars = State]
    pub struct TableView;

    // SAFETY: NSObjectProtocol has no requirements.
    unsafe impl NSObjectProtocol for TableView {}

    // SAFETY: the signatures are those of the protocol.
    unsafe impl NSTableViewDataSource for TableView {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn rows(&self, _table: &NSTableView) -> NSInteger {
            self.ivars().count.get() as NSInteger
        }
    }

    // SAFETY: NSControlTextEditingDelegate has no requirements.
    unsafe impl NSControlTextEditingDelegate for TableView {}

    // SAFETY: the signatures are those of the protocol.
    unsafe impl NSTableViewDelegate for TableView {
        #[unsafe(method(tableView:mouseDownInHeaderOfTableColumn:))]
        fn press_header(&self, _table: &NSTableView, column: &NSTableColumn) {
            if let Some(index) = self.place(column) {
                (self.ivars().hooks.borrow().header)(index);
            }
        }

        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        fn view_for(
            &self,
            _table: &NSTableView,
            column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<NSView>> {
            column.and_then(|column| self.cell_view(column, row as usize))
        }

        #[unsafe(method_id(tableView:rowViewForRow:))]
        fn row_for(&self, _table: &NSTableView, row: NSInteger) -> Option<Retained<NSTableRowView>> {
            let view = RowView::new(self.ivars().look.back);
            let hooks = self.ivars().hooks.borrow();
            view.set((hooks.tone)(row as usize), (hooks.can_pick)(row as usize));
            Some(Retained::into_super(view))
        }

        #[unsafe(method(tableView:shouldSelectRow:))]
        fn should_select(&self, _table: &NSTableView, row: NSInteger) -> bool {
            (self.ivars().hooks.borrow().can_pick)(row as usize)
        }

        #[unsafe(method(tableViewSelectionDidChange:))]
        fn changed(&self, _note: &NSNotification) {
            self.tell();
        }

        /// This one comes while the button is still down.
        #[unsafe(method(tableViewSelectionIsChanging:))]
        fn changing(&self, _note: &NSNotification) {
            self.tell();
        }
    }

    impl TableView {
        #[unsafe(method(scrolled:))]
        fn scrolled(&self, _note: &NSNotification) {
            if !self.ivars().quiet.get() {
                (self.ivars().hooks.borrow().seen)(self.in_view());
            }
        }

        #[unsafe(method(opened:))]
        fn opened(&self, _sender: Option<&AnyObject>) {
            if let Ok(row) = usize::try_from(self.clickedRow()) {
                (self.ivars().hooks.borrow().open)(row);
            }
        }

        #[unsafe(method(copy:))]
        fn copy(&self, _sender: Option<&AnyObject>) {
            self.press_key(Key::Copy);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            let (row, column) = (self.rowAtPoint(point), self.columnAtPoint(point));
            let picked = self.picked();
            if self.toggle_control(event) {return}
            if let (Ok(at), Ok(col)) = (usize::try_from(row), usize::try_from(column)) {
                let columns = self.tableColumns();
                let place = (col < columns.len()).then(|| self.place(&columns.objectAtIndex(col))).flatten();
                let cell = place.map(|place| (self.ivars().hooks.borrow().cell)(at, place));
                let x = point.x - self.frameOfCellAtColumn_row(column, row).origin.x;
                if let Some(lead) = cell.and_then(|cell| cell.lead_at(x)).filter(Lead::answers) {
                    focus(self);
                    self.select(Some(at), false);
                    self.tell();
                    (self.ivars().hooks.borrow().press)(at, lead);
                    return;
                }
            }
            // SAFETY: the signature is correct.
            let _: () = unsafe { msg_send![super(self), mouseDown: event] };
            if picked.is_some() && picked == usize::try_from(row).ok() && event.clickCount() == 1 {
                (self.ivars().hooks.borrow().again)(row as usize);
            }
        }

        #[unsafe(method_id(menuForEvent:))]
        fn menu_for(&self, event: &NSEvent) -> Option<Retained<NSMenu>> {
            if self.toggle_control(event) {None} else {self.row_menu(event)}
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            self.ivars().typing.set(true);
            let last = self.ivars().count.get().checked_sub(1);
            let done = match event.keyCode() {
                123 => self.press_key(Key::Left),
                124 => self.press_key(Key::Right),
                49 => self.press_key(Key::Space),
                51 | 117 => self.press_key(Key::Delete),
                36 | 76 => self.press_key(Key::Enter) || self.picked().is_some_and(|row| {
                    (self.ivars().hooks.borrow().open)(row);
                    true
                }),
                115 => last.is_some_and(|_| self.jump(0)),
                119 => last.is_some_and(|last| self.jump(last)),
                _ => false,
            };
            if !done {
                // SAFETY: the signature is correct.
                let _: () = unsafe { msg_send![super(self), keyDown: event] };
            }
            self.ivars().typing.set(false);
        }
    }
);

impl TableView {
    fn cell_view(&self, column: &NSTableColumn, row: usize) -> Option<Retained<NSView>> {
        let place = self.place(column)?;
        let id = ns("cell");
        // SAFETY: nothing is loaded from a file, so there is no owner.
        let old = unsafe { self.makeViewWithIdentifier_owner(&id, None) };
        let view = old.and_then(|view| view.downcast::<CellView>().ok()).unwrap_or_else(|| {
            let view = CellView::new();
            view.setIdentifier(Some(&id));
            view
        });
        view.set((self.ivars().hooks.borrow().cell)(row, place));
        Some(Retained::into_super(view))
    }

    // AppKit can send Control-click straight to menuForEvent instead of mouseDown.
    fn toggle_control(&self, event: &NSEvent) -> bool {
        if !self.allowsMultipleSelection()
            || event.r#type() != NSEventType::LeftMouseDown
            || !event.modifierFlags().contains(NSEventModifierFlags::Control)
        {
            return false;
        }
        let row = self.rowAtPoint(self.convertPoint_fromView(event.locationInWindow(), None));
        let Ok(i) = usize::try_from(row) else { return false };
        focus(self);
        if self.isRowSelected(row) {
            self.deselectRow(row)
        } else {
            self.selectRowIndexes_byExtendingSelection(&NSIndexSet::indexSetWithIndex(i), true)
        }
        self.tell();
        true
    }

    fn row_menu(&self, event: &NSEvent) -> Option<Retained<NSMenu>> {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        let row = usize::try_from(self.rowAtPoint(point)).ok()?;
        let open = |row| (self.ivars().hooks.borrow().menu)(row);
        if self.ivars().look.header {
            focus(self);
            if !self.isRowSelected(row as NSInteger) {
                self.select(Some(row), false);
            }
            self.tell();
            return open(row);
        }
        // The sidebar opens menus of pages without going there. The row is highlighted meanwhile.
        let (menu, view) = (open(row)?, self.rowViewAtRow_makeIfNecessary(row as NSInteger, false));
        let view = view.and_then(|view| view.downcast::<RowView>().ok());
        let mark = |on| {
            if let Some(view) = &view {
                view.ivars().hot.set(on);
                view.setNeedsDisplay(true);
            }
        };
        mark(true);
        NSMenu::popUpContextMenu_withEvent_forView(&menu, event, self);
        mark(false);
        None
    }

    /// The number of a column, which stays the same while others are hidden.
    fn place(&self, column: &NSTableColumn) -> Option<usize> {
        column.identifier().to_string().parse().ok()
    }

    fn tell(&self) {
        let (state, row) = (self.ivars(), self.picked());
        if !state.quiet.get() && state.told.replace(row) != row {
            (state.hooks.borrow().pick)(row);
        }
    }

    fn press_key(&self, key: Key) -> bool {
        self.picked().is_some_and(|row| (self.ivars().hooks.borrow().key)(key, row))
    }

    fn jump(&self, row: usize) -> bool {
        self.select(Some(row), true);
        self.tell();
        true
    }

    fn picked(&self) -> Option<usize> {
        usize::try_from(self.selectedRow()).ok()
    }

    /// Whether the user selects with the keyboard right now.
    pub fn is_typing(&self) -> bool {
        self.ivars().typing.get()
    }

    fn select(&self, row: Option<usize>, reveal: bool) {
        let rows = row.map_or_else(NSIndexSet::new, NSIndexSet::indexSetWithIndex);
        self.selectRowIndexes_byExtendingSelection(&rows, false);
        if let Some(row) = row.filter(|_| reveal) {
            self.scrollRowToVisible(row as NSInteger);
        }
    }

    /// The rows in view, with those that are partly hidden.
    fn in_view(&self) -> Range<usize> {
        let (count, height) = (self.ivars().count.get(), self.ivars().look.height);
        let Some(clip) = self.enclosingScrollView().map(|frame| frame.contentView()) else { return 0..0 };
        let area = clip.bounds();
        // The header lies over the start of the area.
        let top = (area.origin.y + self.inset()).max(0.);
        let end = (area.origin.y + area.size.height).max(0.);
        let first = ((top / height) as usize).min(count);
        first..((end / height).ceil() as usize).min(count).max(first)
    }

    /// The height of the header, below which the rows scroll.
    fn inset(&self) -> f64 {
        self.enclosingScrollView().map_or(0., |frame| frame.contentView().contentInsets().top)
    }
}

/// A list with the frame that scrolls it.
pub struct Table {
    pub view: Retained<TableView>,
    pub frame: Retained<NSScrollView>,
}

impl Table {
    pub fn new(columns: &[(&str, f64)], look: Look, hooks: Hooks) -> Self {
        let state = State {
            hooks: RefCell::new(hooks),
            count: Shared::new(0),
            look,
            quiet: Shared::new(false),
            told: Shared::new(None),
            typing: Shared::new(false),
        };
        let view = TableView::alloc(main()).set_ivars(state);
        // SAFETY: the signature of the initializer is correct.
        let view: Retained<TableView> = unsafe { msg_send![super(view), initWithFrame: rect(0., 0., 300., 100.)] };
        view.setStyle(NSTableViewStyle::Plain);
        view.setRowHeight(look.height);
        view.setIntercellSpacing(NSSize::new(0., 0.));
        view.setAllowsColumnReordering(false);
        view.setAllowsMultipleSelection(false);
        view.setAllowsEmptySelection(true);
        view.setAllowsTypeSelect(false);
        view.setFocusRingType(NSFocusRingType::None);
        view.setColumnAutoresizingStyle(NSTableViewColumnAutoresizingStyle::UniformColumnAutoresizingStyle);
        view.setBackgroundColor(&color(look.back[0]));
        if !look.header {
            view.setHeaderView(None);
        }
        let frame = scroll(&view);
        frame.setDrawsBackground(true);
        frame.setBackgroundColor(&color(look.back[0]));
        let table = Self { view, frame };
        for (name, width) in columns {
            table.add_column(name, *width);
        }
        let view = &table.view;
        let clip = table.frame.contentView();
        clip.setPostsBoundsChangedNotifications(true);
        clip.setPostsFrameChangedNotifications(true);
        // SAFETY: the list refers to itself, so these live as long as it does, and it has the methods. The names are
        // constants of AppKit.
        unsafe {
            view.setDataSource(Some(ProtocolObject::from_ref(&**view)));
            view.setDelegate(Some(ProtocolObject::from_ref(&**view)));
            view.setTarget(Some(view));
            view.setDoubleAction(Some(sel!(opened:)));
            let center = NSNotificationCenter::defaultCenter();
            for name in [NSViewBoundsDidChangeNotification, NSViewFrameDidChangeNotification] {
                center.addObserver_selector_name_object(view, sel!(scrolled:), Some(name), Some(&clip));
            }
        }
        table
    }

    /// Hooks that refer to the list itself can only be set once it is there.
    pub fn hook(&self, set: impl FnOnce(&mut Hooks)) {
        set(&mut self.view.ivars().hooks.borrow_mut());
    }

    pub fn add_column(&self, title: &str, width: f64) {
        let columns = self.view.tableColumns();
        let place = columns.len();
        let column = NSTableColumn::initWithIdentifier(NSTableColumn::alloc(main()), &ns(&place.to_string()));
        column.setTitle(&ns(title));
        column.setMinWidth(if self.view.ivars().look.header { 40. } else { 20. });
        column.setWidth(width.max(40.));
        column.setMaxWidth(10_000.);
        self.view.addTableColumn(&column);
        self.stretch(self.view.ivars().look.grow);
    }

    /// Give one column the room that is left.
    fn stretch(&self, grow: usize) {
        for (i, column) in self.view.tableColumns().iter().enumerate() {
            let auto = if i == grow {
                NSTableColumnResizingOptions::AutoresizingMask
            } else {
                NSTableColumnResizingOptions::empty()
            };
            column.setResizingMask(NSTableColumnResizingOptions::UserResizingMask | auto);
        }
    }

    pub fn cut_columns(&self, keep: usize) {
        for column in self.view.tableColumns().iter().skip(keep) {
            self.view.removeTableColumn(&column);
        }
    }

    /// Name the columns. Those without a name are hidden.
    pub fn title_columns<'a>(&self, titles: impl IntoIterator<Item = &'a str>) {
        for (column, title) in self.view.tableColumns().iter().zip(titles) {
            if column.title().to_string() != title {
                column.setTitle(&ns(title));
            }
            if column.isHidden() != title.is_empty() {
                column.setHidden(title.is_empty());
            }
            let side = if title.split_whitespace().next() == Some("Size") {
                NSTextAlignment::Right
            } else {
                NSTextAlignment::Left
            };
            column.headerCell().setAlignment(side);
        }
    }

    pub fn set_widths(&self, widths: &[f64]) {
        for (column, width) in self.view.tableColumns().iter().zip(widths) {
            column.setWidth(*width);
        }
        self.view.sizeToFit();
    }

    pub fn len(&self) -> usize {
        self.view.ivars().count.get()
    }

    pub fn selection(&self) -> Vec<usize> {
        let selected = self.view.selectedRowIndexes();
        let mut at = selected.firstIndex();
        let mut rows = vec![];
        while at < self.len() {
            rows.push(at);
            at = selected.indexGreaterThanIndex(at);
        }
        rows
    }

    pub fn restore_selection(&self, selected: &[usize]) {
        if selected.len() < 2 {
            if self.view.numberOfSelectedRows() > 1 {
                self.view.select(self.picked(), false);
            }
            return;
        }
        let indices = NSMutableIndexSet::new();
        for &i in selected {
            indices.addIndex(i);
        }
        self.view.selectRowIndexes_byExtendingSelection(&indices, false);
    }

    pub fn picked(&self) -> Option<usize> {
        self.view.picked()
    }

    /// Select a row and bring it into view, as if the user had.
    pub fn pick(&self, row: usize) {
        if self.len() > 0 {
            self.view.jump(row.min(self.len() - 1));
        }
    }

    pub fn in_view(&self) -> Range<usize> {
        self.view.in_view()
    }

    /// The first row in view.
    pub fn top(&self) -> usize {
        self.in_view().start
    }

    fn offset(&self) -> f64 {
        self.frame.contentView().bounds().origin.y + self.view.inset()
    }

    pub fn at_top(&self) -> bool {
        self.offset() <= 0.
    }

    /// Show a list of this length from its start, or from `top`, which keeps how far that row is scrolled out.
    pub fn show(&self, count: usize, picked: Option<usize>, top: Option<usize>) {
        let state = self.view.ivars();
        let was = state.quiet.replace(true);
        let part = self.offset().max(0.) % state.look.height;
        if state.count.replace(count) != count {
            self.view.noteNumberOfRowsChanged();
            // It has its new height before it scrolls.
            self.view.tile();
        }
        let picked = picked.filter(|row| *row < count);
        if self.picked() != picked {
            self.view.select(picked, false);
        }
        state.told.set(picked);
        let y = top.map_or(0., |top| top as f64 * state.look.height + part);
        let clip = self.frame.contentView();
        let most = (count as f64 * state.look.height + self.view.inset() - clip.bounds().size.height).max(0.);
        clip.scrollToPoint(NSPoint::new(clip.bounds().origin.x, y.min(most) - self.view.inset()));
        self.frame.reflectScrolledClipView(&clip);
        state.quiet.set(was);
        (state.hooks.borrow().seen)(self.in_view());
        self.refresh();
    }

    /// The rows that have contents. The system prepares some that are out of view, so that scrolling is smooth.
    fn prepared(&self) -> Range<usize> {
        let (seen, more) = (self.in_view(), self.view.rowsInRect(self.view.preparedContentRect()));
        let end = seen.end.max(more.location.saturating_add(more.length));
        let start = if more.length > 0 { seen.start.min(more.location) } else { seen.start };
        start..end.min(self.len())
    }

    /// Show the contents of the rows again.
    pub fn refresh(&self) {
        self.refresh_where(|_| true);
    }

    /// Show the contents of some rows again.
    pub fn refresh_where(&self, differs: impl Fn(usize) -> bool) {
        let (view, hooks) = (&self.view, self.view.ivars().hooks.borrow());
        let columns = view.tableColumns();
        for row in self.prepared().filter(|row| differs(*row)) {
            let Some(shown) = view.rowViewAtRow_makeIfNecessary(row as NSInteger, false) else { continue };
            if let Ok(shown) = shown.downcast::<RowView>() {
                shown.set((hooks.tone)(row), (hooks.can_pick)(row));
            }
            for (i, column) in columns.iter().enumerate().filter(|(_, column)| !column.isHidden()) {
                let cell = view.viewAtColumn_row_makeIfNecessary(i as NSInteger, row as NSInteger, false);
                let cell = cell.and_then(|cell| cell.downcast::<CellView>().ok());
                if let Some((cell, place)) = cell.zip(view.place(&column)) {
                    cell.set((hooks.cell)(row, place));
                }
            }
        }
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        // The hooks can refer to what has the list.
        // SAFETY: the list observed with this method.
        unsafe { NSNotificationCenter::defaultCenter().removeObserver(&self.view) };
        if let Ok(mut hooks) = self.view.ivars().hooks.try_borrow_mut() {
            *hooks = Hooks::default();
        }
    }
}
