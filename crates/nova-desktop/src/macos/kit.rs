//! Colors, text and controls that the windows are made of.
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::*;
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;

pub const LIGHT: u32 = 0xedf2f8;
pub const PAGE: u32 = 0xf5f7fb;
pub const LINE: u32 = 0xd8e1ed;
pub const BORDER: u32 = 0xbfccde;
pub const INK: u32 = 0x1c283b;
pub const CELL: u32 = 0x253650;
pub const MUTED: u32 = 0x586a82;
pub const BLUE: u32 = 0x285ad4;
pub const GREEN: u32 = 0x087449;
const DISABLED: u32 = 0x858e9d;

pub const TEXT: f64 = 13.;
pub const SMALL: f64 = 12.;
pub const TITLE: f64 = 18.;

/// Everything here is only used on the main thread.
pub fn main() -> MainThreadMarker {
    MainThreadMarker::new().expect("the main thread")
}

pub fn ns(text: &str) -> Retained<NSString> {
    NSString::from_str(text)
}

pub fn color(hex: u32) -> Retained<NSColor> {
    let part = |shift: u32| f64::from(hex >> shift & 0xff) / 255.;
    NSColor::colorWithSRGBRed_green_blue_alpha(part(16), part(8), part(0), 1.)
}

pub fn rgb((r, g, b): crate::graph::Color) -> u32 {
    u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b)
}

pub fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w.max(0.), h.max(0.)))
}

pub fn fill(area: NSRect, hex: u32) {
    color(hex).setFill();
    NSBezierPath::fillRect(area);
}

#[derive(Clone, Copy, PartialEq)]
pub enum Side {
    Left,
    Middle,
    Right,
}

type Style = Retained<NSDictionary<NSAttributedStringKey, AnyObject>>;

fn style(font: &NSFont, ink: u32, side: Side) -> Style {
    let paragraph = NSMutableParagraphStyle::new();
    paragraph.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    paragraph.setAlignment(match side {
        Side::Left => NSTextAlignment::Left,
        Side::Middle => NSTextAlignment::Center,
        Side::Right => NSTextAlignment::Right,
    });
    let ink = color(ink);
    // SAFETY: these are constants of AppKit, and each value has the type that its name asks for.
    unsafe {
        NSDictionary::from_slices(
            &[NSFontAttributeName, NSForegroundColorAttributeName, NSParagraphStyleAttributeName],
            &[font.as_ref(), ink.as_ref(), paragraph.as_ref()],
        )
    }
}

pub fn font(size: f64) -> Retained<NSFont> {
    NSFont::systemFontOfSize(size)
}

pub fn text_width(text: &str, font: &NSFont) -> f64 {
    // SAFETY: the attributes are those made above.
    unsafe { ns(text).sizeWithAttributes(Some(&style(font, INK, Side::Left))) }.width.ceil()
}

/// Draw one line in the middle of this area.
pub fn write(text: &str, font: &NSFont, ink: u32, side: Side, area: NSRect) {
    let height = (font.ascender() - font.descender() + font.leading()).ceil();
    let y = area.origin.y + ((area.size.height - height) / 2.).round();
    let line = rect(area.origin.x, y, area.size.width, height);
    // SAFETY: the attributes are those made above.
    unsafe { ns(text).drawInRect_withAttributes(line, Some(&style(font, ink, side))) };
}

/// A symbol of the system in one color.
pub fn symbol(name: &str, size: f64, ink: u32) -> Option<Retained<NSImage>> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(name), None)?;
    // SAFETY: the weight is a constant of AppKit.
    let look = NSImageSymbolConfiguration::configurationWithPointSize_weight(size, unsafe { NSFontWeightRegular });
    let tint = NSImageSymbolConfiguration::configurationWithHierarchicalColor(&color(ink));
    image.imageWithSymbolConfiguration(&look.configurationByApplyingConfiguration(&tint))
}

/// Draw a symbol in the middle of this area.
pub fn draw_symbol(name: &str, size: f64, ink: u32, area: NSRect) {
    let Some(image) = symbol(name, size, ink) else { return };
    let NSSize { width, height } = image.size();
    let x = area.origin.x + ((area.size.width - width) / 2.).round();
    let y = area.origin.y + ((area.size.height - height) / 2.).round();
    let (all, whole) = (rect(x, y, width, height), rect(0., 0., 0., 0.));
    // SAFETY: there are no hints.
    unsafe {
        image.drawInRect_fromRect_operation_fraction_respectFlipped_hints(
            all,
            whole,
            NSCompositingOperation::SourceOver,
            1.,
            true,
            None,
        )
    };
}

define_class!(
    // SAFETY: NSObject has no requirements for subclasses.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "NovaAct"]
    #[ivars = Box<dyn Fn()>]
    /// What a control or a menu item does.
    pub struct Act;

    impl Act {
        #[unsafe(method(run:))]
        fn run(&self, _sender: Option<&AnyObject>) {
            (self.ivars())()
        }
    }
);

impl Act {
    pub fn new(act: impl Fn() + 'static) -> Retained<Self> {
        let this = Self::alloc(main()).set_ivars(Box::new(act));
        // SAFETY: the signature of `init` is correct.
        unsafe { msg_send![super(this), init] }
    }
}

/// Keep the target of a control for as long as the control. AppKit only refers to it.
fn keep(owner: &AnyObject, act: &Act) {
    static KEY: u8 = 0;
    let (owner, act) = (std::ptr::from_ref(owner).cast_mut(), std::ptr::from_ref(act).cast_mut().cast());
    // SAFETY: both are valid objects, and the key is only an address.
    unsafe {
        objc2::ffi::objc_setAssociatedObject(
            owner,
            (&raw const KEY).cast(),
            act,
            objc2::ffi::OBJC_ASSOCIATION_RETAIN_NONATOMIC,
        )
    };
}

/// Run this when the control is used. The control keeps it.
pub fn on(control: &NSControl, act: impl Fn() + 'static) {
    let act = Act::new(act);
    keep(control, &act);
    // SAFETY: `run:` takes any sender, and the target lives as long as the control.
    unsafe {
        control.setTarget(Some(&act));
        control.setAction(Some(sel!(run:)));
    }
}

pub fn item(title: &str, act: impl Fn() + 'static) -> Retained<NSMenuItem> {
    let act = Act::new(act);
    // SAFETY: as in `on`. The item owns the target.
    unsafe {
        let item = NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(main()),
            &ns(title),
            Some(sel!(run:)),
            &ns(""),
        );
        item.setTarget(Some(&act));
        keep(&item, &act);
        item
    }
}

pub fn menu(title: &str) -> Retained<NSMenu> {
    NSMenu::initWithTitle(NSMenu::alloc(main()), &ns(title))
}

/// Open a menu below a view.
pub fn drop_menu(menu: &NSMenu, below: &NSView) {
    let y = if below.isFlipped() { below.bounds().size.height + 4. } else { -4. };
    menu.popUpMenuPositioningItem_atLocation_inView(None, NSPoint::new(0., y), Some(below));
}

pub struct PushState {
    primary: Cell<bool>,
}

define_class!(
    // SAFETY: the overridden methods keep what NSButton promises.
    #[unsafe(super(NSButton))]
    #[name = "NovaPush"]
    #[ivars = PushState]
    /// A push button in the colors of Nova.
    pub struct Push;

    impl Push {
        #[unsafe(method(drawRect:))]
        fn draw(&self, _dirty: NSRect) {
            let (primary, down, on) = (self.ivars().primary.get(), self.isHighlighted(), self.isEnabled());
            let (back, edge, ink) = match (on, primary, down) {
                (false, ..) => (0xf4f6f9, 0xe2e6ec, DISABLED),
                (_, true, false) => (BLUE, BLUE, 0xffffff),
                (_, true, true) => (0x1e48b0, 0x1e48b0, 0xffffff),
                (_, _, false) => (0xffffff, 0xd6deea, 0x263651),
                (_, _, true) => (0xe3ebfa, 0xaec1df, 0x263651),
            };
            let all = self.bounds();
            let area = rect(0.5, 0.5, all.size.width - 1., all.size.height - 1.);
            let shape = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(area, 5., 5.);
            color(back).setFill();
            shape.fill();
            color(edge).setStroke();
            shape.stroke();
            write(&self.title().to_string(), &font(TEXT), ink, Side::Middle, all);
        }

        #[unsafe(method(intrinsicContentSize))]
        fn size(&self) -> NSSize {
            NSSize::new(text_width(&self.title().to_string(), &font(TEXT)) + 22., 25.)
        }

        #[unsafe(method(drawFocusRingMask))]
        fn ring(&self) {
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(self.bounds(), 5., 5.).fill();
        }

        #[unsafe(method(focusRingMaskBounds))]
        fn ring_bounds(&self) -> NSRect {
            self.bounds()
        }
    }
);

impl Push {
    pub fn new(title: &str, primary: bool, act: impl Fn() + 'static) -> Retained<Self> {
        let this = Self::alloc(main()).set_ivars(PushState { primary: Cell::new(primary) });
        // SAFETY: the signature of the initializer is correct.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: rect(0., 0., 80., 25.)] };
        this.setTitle(&ns(title));
        this.setBordered(false);
        on(&this, act);
        for way in [NSLayoutConstraintOrientation::Horizontal, NSLayoutConstraintOrientation::Vertical] {
            this.setContentHuggingPriority_forOrientation(751., way);
            this.setContentCompressionResistancePriority_forOrientation(999., way);
        }
        this
    }

    pub fn set_primary(&self, primary: bool) {
        if self.ivars().primary.replace(primary) != primary {
            NSView::setNeedsDisplay(self, true);
        }
    }
}

define_class!(
    // SAFETY: NSView has no requirements for these methods.
    #[unsafe(super(NSView))]
    #[name = "NovaBox"]
    #[ivars = (Option<u32>, Option<u32>)]
    /// A plain area with a background and a border. Its coordinates start at the top.
    pub struct Area;

    impl Area {
        #[unsafe(method(isFlipped))]
        fn flipped(&self) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw(&self, _dirty: NSRect) {
            let ((back, edge), all) = (*self.ivars(), self.bounds());
            if let Some(back) = back {
                fill(all, back);
            }
            if let Some(edge) = edge {
                color(edge).setStroke();
                NSBezierPath::strokeRect(rect(0.5, 0.5, all.size.width - 1., all.size.height - 1.));
            }
        }
    }
);

impl Area {
    pub fn new(back: Option<u32>, edge: Option<u32>) -> Retained<Self> {
        let this = Self::alloc(main()).set_ivars((back, edge));
        // SAFETY: the signature of the initializer is correct.
        unsafe { msg_send![super(this), initWithFrame: rect(0., 0., 10., 10.)] }
    }
}

pub fn label(text: &str, size: f64, ink: u32) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&ns(text), main());
    label.setFont(Some(&font(size)));
    label.setTextColor(Some(&color(ink)));
    label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    label.setContentCompressionResistancePriority_forOrientation(200., NSLayoutConstraintOrientation::Horizontal);
    label
}

pub fn heading(text: &str) -> Retained<NSTextField> {
    let label = label(text, TITLE, INK);
    label.setFont(Some(&NSFont::boldSystemFontOfSize(TITLE)));
    label
}

/// Text over as many lines as it needs in this width.
pub fn paragraph(text: &str, width: f64, ink: u32) -> Retained<NSTextField> {
    let label = NSTextField::wrappingLabelWithString(&ns(text), main());
    label.setFont(Some(&font(TEXT)));
    label.setTextColor(Some(&color(ink)));
    label.setPreferredMaxLayoutWidth(width);
    label
}

pub fn set_text(field: &NSTextField, text: &str) {
    if field.stringValue().to_string() != text {
        field.setStringValue(&ns(text));
    }
}

fn stack(way: NSUserInterfaceLayoutOrientation, align: NSLayoutAttribute, gap: f64) -> Retained<NSStackView> {
    let stack = NSStackView::new(main());
    stack.setOrientation(way);
    stack.setAlignment(align);
    stack.setSpacing(gap);
    stack.setDistribution(NSStackViewDistribution::Fill);
    stack.setTranslatesAutoresizingMaskIntoConstraints(false);
    stack
}

pub fn column(gap: f64) -> Retained<NSStackView> {
    let stack = stack(NSUserInterfaceLayoutOrientation::Vertical, NSLayoutAttribute::Leading, gap);
    stack.setHuggingPriority_forOrientation(750., NSLayoutConstraintOrientation::Vertical);
    stack
}

pub fn line(gap: f64) -> Retained<NSStackView> {
    let stack = stack(NSUserInterfaceLayoutOrientation::Horizontal, NSLayoutAttribute::CenterY, gap);
    stack.setHuggingPriority_forOrientation(750., NSLayoutConstraintOrientation::Vertical);
    stack
}

/// A view that takes the room that is left in a line.
pub fn spring() -> Retained<Area> {
    let area = Area::new(None, None);
    area.setTranslatesAutoresizingMaskIntoConstraints(false);
    for way in [NSLayoutConstraintOrientation::Horizontal, NSLayoutConstraintOrientation::Vertical] {
        area.setContentHuggingPriority_forOrientation(1., way);
    }
    let small = area.widthAnchor().constraintGreaterThanOrEqualToConstant(0.);
    small.setActive(true);
    let wide = area.widthAnchor().constraintEqualToConstant(4000.);
    wide.setPriority(2.);
    wide.setActive(true);
    height(&area, 1.);
    area
}

/// A view that takes the room that is left in a column.
pub fn gap() -> Retained<Area> {
    let area = Area::new(None, None);
    area.setTranslatesAutoresizingMaskIntoConstraints(false);
    let tall = area.heightAnchor().constraintEqualToConstant(4000.);
    tall.setPriority(2.);
    tall.setActive(true);
    area
}

/// Add a view to a column, as wide as the column.
pub fn add_wide(column: &NSStackView, view: &NSView) {
    view.setTranslatesAutoresizingMaskIntoConstraints(false);
    column.addArrangedSubview(view);
    view.widthAnchor().constraintEqualToAnchor(&column.widthAnchor()).setActive(true);
}

pub fn width(view: &NSView, width: f64) {
    view.setTranslatesAutoresizingMaskIntoConstraints(false);
    view.widthAnchor().constraintEqualToConstant(width).setActive(true);
}

pub fn height(view: &NSView, height: f64) {
    view.setTranslatesAutoresizingMaskIntoConstraints(false);
    view.heightAnchor().constraintEqualToConstant(height).setActive(true);
}

/// Put a view inside another one, with this much room at the top, left, bottom and right.
pub fn inside(outer: &NSView, view: &NSView, [top, left, bottom, right]: [f64; 4]) {
    view.setTranslatesAutoresizingMaskIntoConstraints(false);
    outer.addSubview(view);
    view.topAnchor().constraintEqualToAnchor_constant(&outer.topAnchor(), top).setActive(true);
    view.leadingAnchor().constraintEqualToAnchor_constant(&outer.leadingAnchor(), left).setActive(true);
    view.bottomAnchor().constraintEqualToAnchor_constant(&outer.bottomAnchor(), -bottom).setActive(true);
    view.trailingAnchor().constraintEqualToAnchor_constant(&outer.trailingAnchor(), -right).setActive(true);
}

pub fn clear(stack: &NSStackView) {
    for view in stack.arrangedSubviews() {
        stack.removeArrangedSubview(&view);
        view.removeFromSuperview();
    }
}

pub fn scroll(view: &NSView) -> Retained<NSScrollView> {
    let frame = NSScrollView::new(main());
    frame.setTranslatesAutoresizingMaskIntoConstraints(false);
    frame.setHasVerticalScroller(true);
    frame.setHasHorizontalScroller(true);
    frame.setAutohidesScrollers(true);
    frame.setBorderType(NSBorderType::NoBorder);
    frame.setDocumentView(Some(view));
    frame
}

/// Text to read and copy, and the view that scrolls it.
pub fn reader(text: &str, fixed: bool) -> (Retained<NSTextView>, Retained<NSScrollView>) {
    let frame = NSTextView::scrollableTextView(main());
    let view = frame.documentView().and_then(|v| v.downcast::<NSTextView>().ok()).expect("a text view");
    view.setEditable(false);
    view.setRichText(false);
    // SAFETY: the weight is a constant of AppKit.
    let look = if fixed {
        NSFont::monospacedSystemFontOfSize_weight(SMALL, unsafe { NSFontWeightRegular })
    } else {
        font(TEXT)
    };
    view.setFont(Some(&look));
    view.setTextColor(Some(&color(CELL)));
    view.setBackgroundColor(&color(0xffffff));
    view.setTextContainerInset(NSSize::new(6., 8.));
    view.setString(&ns(text));
    frame.setTranslatesAutoresizingMaskIntoConstraints(false);
    frame.setAutohidesScrollers(true);
    frame.setBorderType(NSBorderType::NoBorder);
    (view, frame)
}

/// Whether the keyboard is in this view. Text boxes hand it to a shared editor below them.
pub fn has_focus(view: &NSView) -> bool {
    let first = view.window().and_then(|w| w.firstResponder()).and_then(|r| r.downcast::<NSView>().ok());
    first.is_some_and(|first| first.isDescendantOf(view))
}

pub fn focus(view: &NSView) {
    if let Some(window) = view.window() {
        window.makeFirstResponder(Some(view));
    }
}

/// Press the button that Enter stands for.
pub fn accept(view: &NSView) {
    if let Some(button) = view.window().and_then(|window| window.defaultButtonCell()) {
        // SAFETY: the click has no sender.
        unsafe { button.performClick(None) };
    }
}

pub fn copy(text: &str) {
    try_copy(text);
}

pub fn try_copy(text: &str) -> bool {
    let board = NSPasteboard::generalPasteboard();
    board.clearContents();
    // SAFETY: the type is a constant of AppKit.
    board.setString_forType(&ns(text), unsafe { NSPasteboardTypeString })
}

/// Something to do later, or again and again. Setting it again replaces what waits.
#[derive(Default)]
pub struct Timer(RefCell<Option<Retained<NSTimer>>>);

impl Timer {
    pub fn set(&self, seconds: f64, repeats: bool, act: impl Fn() + 'static) {
        self.stop();
        let act = RcBlock::new(move |_: NonNull<NSTimer>| act());
        // SAFETY: the timer runs on this thread, which the block needs. The mode is a constant of Foundation, and also
        // covers open menus and dialogs.
        unsafe {
            let timer = NSTimer::timerWithTimeInterval_repeats_block(seconds, repeats, &act);
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
            self.0.replace(Some(timer));
        }
    }

    /// Whether something waited.
    pub fn stop(&self) -> bool {
        self.0.take().is_some_and(|timer| {
            let waits = timer.isValid();
            timer.invalidate();
            waits
        })
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Handle the next event, if one comes soon and `take` wants it. Timers and calls to the main thread go on too.
pub fn pump(take: impl Fn(&NSEvent) -> bool) {
    let app = NSApplication::sharedApplication(main());
    let soon = NSDate::dateWithTimeIntervalSinceNow(0.01);
    // SAFETY: the mode is a constant of Foundation.
    let event = unsafe {
        app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&soon), NSDefaultRunLoopMode, true)
    };
    if let Some(event) = event.filter(|event| take(event)) {
        app.sendEvent(&event);
    }
}

pub fn image(bytes: &[u8]) -> Option<Retained<NSImage>> {
    NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(bytes))
}
