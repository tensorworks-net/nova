//! The application around the window: its events, the menu bar, the icon in it, and links.
use super::kit::*;
use super::App;
use crate::controller::{Bus, Event, Opened};
use crate::menu::{Command, BAR, TRAY};
use crate::view::Page;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::*;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// What other threads tell the main one.
pub enum Note {
    Event(Event),
    /// Bring the window back.
    Show,
    Opened(Box<Result<Opened, String>>),
}

static NOTES: Mutex<VecDeque<Note>> = Mutex::new(VecDeque::new());
/// Whether the main thread already knows that there is something.
static CALLED: AtomicBool = AtomicBool::new(false);
static PUMP: OnceLock<Retained<Pump>> = OnceLock::new();

define_class!(
    // SAFETY: NSObject has no requirements for subclasses.
    #[unsafe(super(NSObject))]
    #[name = "NovaPump"]
    /// Takes the notes to the main thread. Unlike the main queue, it leaves the system's own work running while a
    /// dialog is open.
    struct Pump;

    impl Pump {
        #[unsafe(method(drain:))]
        fn drain(&self, _nothing: Option<&AnyObject>) {
            CALLED.store(false, Ordering::Release);
            App::with(|app| app.drain());
        }
    }
);

// SAFETY: it has no contents, and `drain:` only runs on the main thread.
unsafe impl Send for Pump {}
// SAFETY: as above.
unsafe impl Sync for Pump {}

pub fn call() {
    if let Some(pump) = PUMP.get().filter(|_| !CALLED.swap(true, Ordering::AcqRel)) {
        // SAFETY: the method takes one object, which can be missing, and the pump is never freed.
        unsafe { pump.performSelectorOnMainThread_withObject_waitUntilDone(sel!(drain:), None, false) };
    }
}

pub fn post(note: Note) {
    NOTES.lock().unwrap().push_back(note);
    call();
}

pub fn next() -> Option<Note> {
    NOTES.lock().unwrap().pop_front()
}

pub fn bus() -> Bus {
    PUMP.get_or_init(|| {
        let this = Pump::alloc().set_ivars(());
        // SAFETY: the signature of `init` is correct.
        unsafe { msg_send![super(this), init] }
    });
    Bus(Arc::new(|event| post(Note::Event(event))))
}

thread_local! {
    /// How the next wait of a dialog ends, if that was known before it began.
    static EARLY: Cell<Option<isize>> = const { Cell::new(None) };
}

/// End the dialog that is open. The event makes sure that it notices.
pub fn finish(code: isize) {
    let app = NSApplication::sharedApplication(main());
    if !is_asking() {
        return EARLY.set(Some(code));
    }
    app.stopModalWithCode(code);
    nudge(&app);
}

pub fn nudge(app: &NSApplication) {
    let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
        NSEventType::ApplicationDefined,
        NSPoint::new(0., 0.),
        NSEventModifierFlags::empty(),
        0.,
        0,
        None,
        0,
        0,
        0,
    );
    if let Some(event) = event {
        app.postEvent_atStart(&event, true);
    }
}

/// Whether a dialog waits for an answer.
pub fn is_asking() -> bool {
    NSApplication::sharedApplication(main()).modalWindow().is_some()
}

define_class!(
    // SAFETY: NSObject has no requirements for subclasses.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "NovaCloser"]
    #[ivars = Box<dyn Fn()>]
    /// Decides what closing a window does.
    pub struct Closer;

    // SAFETY: NSObjectProtocol has no requirements.
    unsafe impl NSObjectProtocol for Closer {}

    // SAFETY: the signature is that of the protocol.
    unsafe impl NSWindowDelegate for Closer {
        #[unsafe(method(windowShouldClose:))]
        fn should_close(&self, _window: &NSWindow) -> bool {
            (self.ivars())();
            false
        }
    }
);

impl Closer {
    /// The window only refers to the result, so keep it.
    pub fn new(window: &NSWindow, act: impl Fn() + 'static) -> Retained<Self> {
        let this = Self::alloc(main()).set_ivars(Box::new(act));
        // SAFETY: the signature of `init` is correct.
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        window.setDelegate(Some(ProtocolObject::from_ref(&*this)));
        this
    }
}

define_class!(
    // SAFETY: NSObject has no requirements for subclasses.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "NovaDelegate"]
    pub struct Delegate;

    // SAFETY: NSObjectProtocol has no requirements.
    unsafe impl NSObjectProtocol for Delegate {}

    // SAFETY: the signatures are those of the protocol.
    unsafe impl NSApplicationDelegate for Delegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn launched(&self, _note: &NSNotification) {
            App::with(|app| app.launch(crate::system::in_background() || at_login()));
        }

        #[unsafe(method(application:openURLs:))]
        fn open_urls(&self, _app: &NSApplication, urls: &NSArray<NSURL>) {
            for url in urls {
                let text = if url.isFileURL() { url.path() } else { url.absoluteString() };
                let link = text.and_then(|text| crate::system::opened(&text.to_string()));
                if let Some(link) = link.filter(|link| !crate::system::is_declined(link)) {
                    post(Note::Show);
                    post(Note::Event(Event::Open(link)));
                }
            }
        }

        /// Its icon in the Dock was clicked, or it was started again.
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn reopen(&self, _app: &NSApplication, _visible: bool) -> bool {
            App::with(|app| app.ui.present());
            false
        }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn stay(&self, _app: &NSApplication) -> bool {
            false
        }

        #[unsafe(method(applicationSupportsSecureRestorableState:))]
        fn secure(&self, _app: &NSApplication) -> bool {
            true
        }

        /// From the Dock, or because the user logs out.
        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
            if is_asking() {
                return NSApplicationTerminateReply::TerminateCancel;
            }
            App::with(|app| app.leaving.set(true));
            post(Note::Event(Event::Quit));
            NSApplicationTerminateReply::TerminateLater
        }
    }
);

impl Delegate {
    pub fn new() -> Retained<Self> {
        let this = Self::alloc(main()).set_ivars(());
        // SAFETY: the signature of `init` is correct.
        unsafe { msg_send![super(this), init] }
    }
}

const fn code(text: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*text)
}

/// Whether the system launched Nova because the user logged in. The event that starts Nova says so.
fn at_login() -> bool {
    let event = NSAppleEventManager::sharedAppleEventManager().currentAppleEvent();
    event.is_some_and(|event| {
        // SAFETY: the signatures are those of the class. Both codes are 32 bits long.
        let (id, reason): (u32, Option<Retained<NSAppleEventDescriptor>>) =
            unsafe { (msg_send![&*event, eventID], msg_send![&*event, paramDescriptorForKeyword: code(b"prdt")]) };
        let reason = reason.map(|r| -> u32 {
            // SAFETY: as above.
            unsafe { msg_send![&*r, enumCodeValue] }
        });
        id == code(b"oapp") && reason == Some(code(b"lgit"))
    })
}

type Checks = Vec<(Page, Retained<NSMenuItem>)>;

/// The menus. The check mark is beside the current page.
pub struct Menus {
    checks: Checks,
    hide: RefCell<Vec<Retained<NSMenuItem>>>,
    status: Retained<NSStatusItem>,
}

fn key(item: &NSMenuItem, key: &str, flags: NSEventModifierFlags) {
    item.setKeyEquivalent(&ns(key));
    item.setKeyEquivalentModifierMask(flags);
}

/// An item that the focused control answers, such as Copy.
fn standard(title: &str, action: Sel, letter: &str) -> Retained<NSMenuItem> {
    // SAFETY: the actions below take a sender, and without a target the system finds who has them.
    unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(main()), &ns(title), Some(action), &ns(letter))
    }
}

fn command(cmd: Command, shortcuts: bool) -> Retained<NSMenuItem> {
    if cmd == Command::Separator {
        return NSMenuItem::separatorItem(main());
    }
    let item = item(&cmd.label().replace('&', ""), move || App::with(|app| app.command(cmd)));
    let letter = match cmd {
        // Function keys usually need another key on a Mac.
        Command::About => None,
        _ => cmd.shortcut().and_then(|s| s.strip_prefix("Ctrl+")),
    };
    if let Some(letter) = letter.filter(|_| shortcuts) {
        key(&item, &letter.to_lowercase(), NSEventModifierFlags::Command);
    }
    item
}

fn add_menu(bar: &NSMenu, title: &str, items: &[Retained<NSMenuItem>]) -> Retained<NSMenu> {
    let sub = menu(title);
    items.iter().for_each(|item| sub.addItem(item));
    let heading = item(title, || ());
    heading.setSubmenu(Some(&sub));
    bar.addItem(&heading);
    sub
}

impl Menus {
    pub fn install(app: &NSApplication) -> Self {
        let bar = menu("");
        let line = || NSMenuItem::separatorItem(main());
        let hide = command(Command::Hide, false);
        let others = standard("Hide Others", sel!(hideOtherApplications:), "");
        key(&others, "h", NSEventModifierFlags::Command | NSEventModifierFlags::Option);
        add_menu(
            &bar,
            "Nova",
            &[
                command(Command::About, false),
                line(),
                command(Command::Settings, true),
                line(),
                hide.clone(),
                standard("Hide Nova", sel!(hide:), "h"),
                others,
                standard("Show All", sel!(unhideAllApplications:), ""),
                line(),
                command(Command::Quit, true),
            ],
        );
        add_menu(&bar, "File", &[command(Command::OpenLink, true)]);
        // Text boxes get these keys from the menu.
        let redo = standard("Redo", sel!(redo:), "");
        key(&redo, "z", NSEventModifierFlags::Command | NSEventModifierFlags::Shift);
        let find = item("Search", || App::with(|app| app.ui.focus_search()));
        key(&find, "l", NSEventModifierFlags::Command);
        add_menu(
            &bar,
            "Edit",
            &[
                standard("Undo", sel!(undo:), "z"),
                redo,
                line(),
                standard("Cut", sel!(cut:), "x"),
                standard("Copy", sel!(copy:), "c"),
                standard("Paste", sel!(paste:), "v"),
                standard("Select All", sel!(selectAll:), "a"),
                line(),
                find,
            ],
        );
        let mut checks = Checks::new();
        for (label, commands) in BAR.iter().filter(|(_, items)| items.iter().any(|cmd| cmd.page().is_some())) {
            let items: Vec<_> = commands.iter().map(|&cmd| command(cmd, true)).collect();
            checks.extend(commands.iter().zip(&items).filter_map(|(cmd, item)| Some((cmd.page()?, item.clone()))));
            add_menu(&bar, &label.replace('&', ""), &items);
        }
        let windows = add_menu(
            &bar,
            "Window",
            &[
                standard("Minimize", sel!(performMiniaturize:), "m"),
                standard("Zoom", sel!(performZoom:), ""),
                standard("Close", sel!(performClose:), "w"),
            ],
        );
        app.setMainMenu(Some(&bar));
        app.setWindowsMenu(Some(&windows));

        let status = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = status.button(main()) {
            if let Some(icon) = image(include_bytes!("../../icons/menubar.png")) {
                icon.setSize(NSSize::new(18., 18.));
                icon.setTemplate(true);
                button.setImage(Some(&icon));
            }
            button.setToolTip(Some(&ns("Nova")));
            button.setAccessibilityLabel(Some(&ns("Nova")));
        }
        let tray = menu("Nova");
        TRAY.iter().for_each(|&cmd| tray.addItem(&command(cmd, false)));
        status.setMenu(Some(&tray));
        Self { checks, hide: RefCell::new(vec![hide]), status }
    }

    pub fn check(&self, page: &Page) {
        for (own, item) in &self.checks {
            // SAFETY: the states are constants of AppKit.
            item.setState(if own == page { NSControlStateValueOn } else { NSControlStateValueOff });
        }
    }

    pub fn tip(&self, text: &str) {
        if let Some(button) = self.status.button(main()) {
            button.setToolTip(Some(&ns(text)));
        }
    }

    /// Whether the window can be hidden.
    pub fn allow_hide(&self, shown: bool) {
        self.hide.borrow().iter().for_each(|item| item.setHidden(!shown));
    }
}

/// The first Nova of a profile. Starting it again brings its window back.
pub struct Running(Option<UnixListener>);

impl Running {
    /// None when another one runs. The message is a link for it to open, or empty to only show itself.
    pub fn find(profile: &Path, message: &str) -> Option<Self> {
        let mut hash = DefaultHasher::new();
        std::path::absolute(profile).as_deref().unwrap_or(profile).hash(&mut hash);
        // This folder belongs to the user, and is short enough for the name of a socket.
        let path = std::env::temp_dir().join(format!("nova-{:016x}.sock", hash.finish()));
        if let Ok(mut other) = UnixStream::connect(&path) {
            let _ = other.write_all(message.as_bytes());
            return None;
        }
        // Left behind by a Nova that did not exit normally.
        let _ = std::fs::remove_file(&path);
        Some(Self(UnixListener::bind(&path).ok()))
    }

    pub fn listen(self) {
        let Some(listener) = self.0 else { return };
        std::thread::spawn(move || {
            for other in listener.incoming().flatten() {
                let mut message = String::new();
                let _ = other.set_read_timeout(Some(std::time::Duration::from_millis(500)));
                let read = other.take(crate::system::LONGEST as u64).read_to_string(&mut message);
                if message == crate::system::BACKGROUND {
                    continue;
                }
                post(Note::Show);
                if read.is_ok_and(|n| n > 0) {
                    post(Note::Event(Event::Open(message)));
                }
            }
        });
    }
}

/// Keeps the system from slowing Nova down while its window is hidden, as peers wait for its answers. The computer can
/// still go to sleep.
pub fn stay_awake() -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
    NSProcessInfo::processInfo().beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
        &ns("Sharing files with peers"),
    )
}

/// Keeps what a window needs for as long as it is open.
pub struct Dialog {
    pub window: Retained<NSWindow>,
    pub content: Retained<NSStackView>,
    buttons: Retained<NSStackView>,
    _closer: Retained<Closer>,
    placed: Cell<bool>,
}

pub const CANCEL: isize = 0;
pub const OK: isize = 1;
pub const PRESSED: isize = 2;
pub const MOVED: isize = 3;
pub const NEWS: isize = 4;
pub const ASIDE: isize = 5;

impl Dialog {
    /// A window with a column of controls above its buttons. Enter presses `ok`, and Escape the other one.
    pub fn new(title: &str, cancel: &str, ok: Option<&str>, edge: f64) -> Self {
        EARLY.take();
        let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable;
        // SAFETY: a new window, which is not freed when it closes.
        let window = unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(main()),
                rect(0., 0., 400., 200.),
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window
        };
        window.setTitle(&ns(title));
        let back = Area::new(Some(0xffffff), None);
        let all = column(0.);
        inside(&back, &all, [0.; 4]);
        let content = column(9.);
        let holder = Area::new(None, None);
        inside(&holder, &content, [edge; 4]);
        add_wide(&all, &holder);
        let buttons = line(8.);
        buttons.setEdgeInsets(NSEdgeInsets { top: 10., left: 16., bottom: 14., right: 16. });
        buttons.addArrangedSubview(&spring());
        let quit = Push::new(cancel, false, || finish(CANCEL));
        quit.setKeyEquivalent(&ns("\u{1b}"));
        buttons.addArrangedSubview(&quit);
        if let Some(ok) = ok {
            let ok = Push::new(ok, true, || finish(OK));
            ok.setKeyEquivalent(&ns("\r"));
            buttons.addArrangedSubview(&ok);
            window.setDefaultButtonCell(ok.cell().and_then(|c| c.downcast::<NSButtonCell>().ok()).as_deref());
        }
        add_wide(&all, &buttons);
        window.setContentView(Some(&back));
        let closer = Closer::new(&window, || finish(CANCEL));
        Self { window, content, buttons, _closer: closer, placed: Cell::new(false) }
    }

    /// Add a button on the left, apart from the others.
    pub fn add_aside(&self, title: &str) {
        self.buttons.insertArrangedSubview_atIndex(&Push::new(title, false, || finish(ASIDE)), 0);
    }

    /// Wait for an answer. The window stays open until this is dropped.
    pub fn run(&self) -> isize {
        if let Some(code) = EARLY.take() {
            return code;
        }
        let app = NSApplication::sharedApplication(main());
        if !self.placed.replace(true) {
            self.window.layoutIfNeeded();
            self.window.center();
        }
        app.runModalForWindow(&self.window)
    }
}

impl Drop for Dialog {
    fn drop(&mut self) {
        // Text that is still being typed belongs to the shared editor.
        self.window.makeFirstResponder(None);
        self.window.setDelegate(None);
        self.window.orderOut(None);
    }
}
