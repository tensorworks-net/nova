//! Previews in WebKitGTK. It is loaded with the first preview, so that Nova also starts without it.
use super::*;
use crate::layout::Grown;
use crate::preview::{
    Access, Gate, Library, Session, Shows, HOLD, MEMORY, OUT_OF_MEMORY, PATIENCE, REMOVED, SILENT, SPARE,
};
use glib::ffi::{gboolean, GError, GType};
use glib::gobject_ffi::{self, GObject};
use glib::translate::{from_glib_none, FromGlib, ToGlibPtr, ToGlibPtrMut};
use glib::{Object, Type};
use gtk::pango;
use std::cell::OnceCell;
use std::ffi::{c_char, c_double, c_int, c_uint, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const LIBRARY: &str = "libwebkit2gtk-4.1.so.0";
const MISSING: &str = "Previews need WebKitGTK. Install the package libwebkit2gtk-4.1-0 (webkit2gtk4.1 on Fedora, webkit2gtk-4.1 on Arch) and try again.";
/// Wait with the next web view until the last page has loaded, or the list has drawn.
const LATER: Duration = Duration::from_millis(300);
const NO_GAMEPAD: &str = "delete Navigator.prototype.getGamepads";

macro_rules! kit {
    ($($name:ident = $symbol:literal: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        /// The functions of WebKitGTK that are not reached through properties and signals.
        struct Kit {
            $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
            has_gamepads: bool,
            has_sandbox: bool,
        }

        impl Kit {
            fn load() -> Result<Kit, String> {
                // SAFETY: the types below are those of the headers of WebKitGTK 4.1, whose interface is stable.
                // The library stays loaded, because its types are registered for good.
                unsafe {
                    let library = libloading::Library::new(LIBRARY).map_err(|_| MISSING)?;
                    let library: &'static _ = Box::leak(Box::new(library));
                    Ok(Kit {
                        $($name: *library.get(concat!($symbol, "\0").as_bytes()).map_err(|_| MISSING)?,)*
                        // Some builds have no support for gamepads.
                        has_gamepads: std::fs::read_to_string("/proc/self/maps").is_ok_and(|m| m.contains("libmanette")),
                        has_sandbox: has_sandbox(),
                    })
                }
            }
        }
    };
}

kit! {
    view_type = "webkit_web_view_get_type": fn() -> GType;
    context_type = "webkit_web_context_get_type": fn() -> GType;
    manager_type = "webkit_website_data_manager_get_type": fn() -> GType;
    settings_type = "webkit_settings_get_type": fn() -> GType;
    scripts_type = "webkit_user_content_manager_get_type": fn() -> GType;
    policies_type = "webkit_website_policies_get_type": fn() -> GType;
    autoplay_type = "webkit_autoplay_policy_get_type": fn() -> GType;
    memory_type = "webkit_memory_pressure_settings_get_type": fn() -> GType;
    proxy_new = "webkit_network_proxy_settings_new": fn(*const c_char, *const *const c_char) -> *mut c_void;
    proxy_free = "webkit_network_proxy_settings_free": fn(*mut c_void);
    set_proxy = "webkit_website_data_manager_set_network_proxy_settings": fn(*mut GObject, c_int, *mut c_void);
    memory_new = "webkit_memory_pressure_settings_new": fn() -> *mut c_void;
    memory_limit = "webkit_memory_pressure_settings_set_memory_limit": fn(*mut c_void, c_uint);
    memory_kill = "webkit_memory_pressure_settings_set_kill_threshold": fn(*mut c_void, c_double);
    memory_poll = "webkit_memory_pressure_settings_set_poll_interval": fn(*mut c_void, c_double);
    set_sandbox = "webkit_web_context_set_sandbox_enabled": fn(*mut GObject, gboolean);
    script_new = "webkit_user_script_new": fn(*const c_char, c_int, c_int, *const c_void, *const c_void) -> *mut c_void;
    script_free = "webkit_user_script_unref": fn(*mut c_void);
    add_script = "webkit_user_content_manager_add_script": fn(*mut GObject, *mut c_void);
    inspector = "webkit_web_view_get_inspector": fn(*mut GObject) -> *mut GObject;
    load_uri = "webkit_web_view_load_uri": fn(*mut GObject, *const c_char);
    evaluate = "webkit_web_view_evaluate_javascript":
        fn(*mut GObject, *const c_char, isize, *const c_char, *const c_char, *mut c_void, Answered, *mut c_void);
    evaluated = "webkit_web_view_evaluate_javascript_finish": fn(*mut GObject, *mut c_void, *mut *mut GError) -> *mut GObject;
    terminate = "webkit_web_view_terminate_web_process": fn(*mut GObject);
    action_request = "webkit_navigation_action_get_request": fn(*mut c_void) -> *mut GObject;
    request_uri = "webkit_uri_request_get_uri": fn(*mut GObject) -> *const c_char;
    ignore = "webkit_policy_decision_ignore": fn(*mut GObject);
    allow = "webkit_permission_request_allow": fn(*mut GObject);
    deny = "webkit_permission_request_deny": fn(*mut GObject);
    cancel = "webkit_download_cancel": fn(*mut GObject);
}

impl Kit {
    /// Run a script before those of each page.
    fn add_script(&self, scripts: &Object, source: &str) {
        let source = CString::new(source).unwrap();
        let none = std::ptr::null;
        // SAFETY: the object holds the scripts of a web view, and takes a reference of its own.
        unsafe {
            let script = (self.script_new)(source.as_ptr(), 0, 0, none(), none());
            (self.add_script)(scripts.as_ptr(), script);
            (self.script_free)(script);
        }
    }
}

type Answered = unsafe extern "C" fn(*mut GObject, *mut c_void, *mut c_void);

/// WebKit ends the program if it cannot start its sandbox, so try that first.
fn has_sandbox() -> bool {
    let works = std::path::Path::new("/usr/bin/xdg-dbus-proxy").exists()
        && std::process::Command::new("/usr/bin/bwrap")
            .args(["--unshare-all", "--die-with-parent", "--ro-bind", "/", "/", "true"])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
    if !works {
        eprintln!("Previews run without the sandbox of the system, because bubblewrap does not work here.");
    }
    works
}

/// The memory of all pages of this process.
fn memory_of_pages() -> u64 {
    fn add(pid: u32, depth: u32) -> u64 {
        let base = format!("/proc/{pid}");
        let name = std::fs::read_to_string(format!("{base}/comm")).unwrap_or_default();
        let mut sum = 0;
        if name.starts_with("WebKitWebProc") {
            let pages = std::fs::read_to_string(format!("{base}/statm")).ok();
            sum += pages.and_then(|p| p.split(' ').nth(1)?.parse::<u64>().ok()).unwrap_or(0) * 4096;
        }
        let tasks = std::fs::read_dir(format!("{base}/task")).into_iter().flatten().flatten();
        for task in tasks.filter(|_| depth < 5) {
            let children = std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
            sum += children.split_whitespace().filter_map(|c| c.parse().ok()).map(|c| add(c, depth + 1)).sum::<u64>();
        }
        sum
    }
    add(std::process::id(), 0)
}

/// A web view. Each shows one page, so that they share nothing.
struct Page {
    view: gtk::Widget,
    settings: Object,
    scripts: Object,
    shows: Shows,
    /// Checks that the page has not answered yet.
    silent: Rc<Cell<u32>>,
    /// The inspector can hold a page for as long as its user likes.
    inspected: Rc<Cell<bool>>,
}

pub(super) struct Preview {
    split: gtk::Paned,
    content: gtk::Widget,
    pane: Panel,
    head: Panel,
    title: gtk::Label,
    status: gtk::Label,
    options: gtk::Button,
    place: gtk::Overlay,
    kit: OnceCell<Result<Kit, String>>,
    gate: OnceCell<Gate>,
    /// The page in view, the one that loads behind it until it has something to show, and one for the next preview.
    page: RefCell<Option<Page>>,
    next: RefCell<Option<Page>>,
    spare: RefCell<Option<Page>>,
    /// Counts loads.
    count: Cell<u64>,
    profile: OnceCell<PathBuf>,
    width: Cell<i32>,
    grown: Cell<Option<Grown>>,
}

impl Preview {
    /// Put `root` in a window with room for a preview beside it.
    pub fn new(root: &gtk::Paned, content: &impl IsA<gtk::Widget>) -> Rc<Preview> {
        let split = gtk::Paned::new(Horizontal);
        split.set_widget_name("split");
        split.pack1(root, true, false);
        let pane = Panel::new(Vertical, 0);
        pane.set_widget_name("preview");
        pane.set_no_show_all(true);
        pane.set_size_request(crate::layout::PREVIEW_NARROWEST, -1);
        split.pack2(&pane, false, false);
        let head = Panel::new(Horizontal, 4);
        head.set_widget_name("preview-head");
        let names = Panel::new(Vertical, 1);
        let (title, status) = (label("", "title"), label("", "muted"));
        for name in [&title, &status] {
            name.set_ellipsize(pango::EllipsizeMode::End);
            names.add(name);
        }
        head.pack_start(&names, true, true, 0);
        let button = |text: &str, name: &str| {
            let button = gtk::Button::with_label(text);
            press_button(&button);
            button.set_valign(gtk::Align::Start);
            button.set_tooltip_text(Some(name));
            button
        };
        let (options, close) = (button("⋯", "Preview options"), button("×", "Close preview"));
        head.add(&options);
        head.add(&close);
        pane.pack_start(&head, false, false, 0);
        let place = gtk::Overlay::new();
        pane.pack_start(&place, true, true, 0);
        head.show_all();
        place.show();
        let preview = Rc::new(Preview {
            split,
            content: content.clone().upcast(),
            pane,
            head,
            title,
            status,
            options,
            place,
            kit: OnceCell::new(),
            gate: OnceCell::new(),
            page: RefCell::default(),
            next: RefCell::default(),
            spare: RefCell::default(),
            count: Cell::new(0),
            profile: OnceCell::new(),
            width: Cell::new(crate::layout::PREVIEW),
            grown: Cell::new(None),
        });
        let this = Rc::downgrade(&preview);
        close.connect_clicked(move |_| {
            if let Some(this) = this.upgrade() {
                this.close();
            }
        });
        let this = Rc::downgrade(&preview);
        preview.options.connect_clicked(move |_| {
            if let Some(this) = this.upgrade() {
                this.menu();
            }
        });
        preview
    }

    pub fn widget(&self) -> &gtk::Paned {
        &self.split
    }

    /// Keep the width between starts.
    pub fn keep(&self, profile: PathBuf) {
        self.width.set(crate::layout::load_preview(&profile));
        let _ = self.profile.set(profile);
    }

    fn kit(&self) -> Result<&Kit, String> {
        self.kit.get_or_init(Kit::load).as_ref().map_err(Clone::clone)
    }

    /// Show a file. The window makes room once there is something to see.
    pub fn open(self: &Rc<Self>, session: Arc<Session>) -> Result<(), String> {
        self.kit()?;
        self.gate()?;
        self.load(session)
    }

    fn gate(&self) -> Result<&Gate, String> {
        if self.gate.get().is_none() {
            let _ = self.gate.set(Gate::new().map_err(|e| e.to_string())?);
        }
        self.gate.get().ok_or_else(|| "The preview is closed.".into())
    }

    /// A file is selected. If it has a preview, that may be next.
    pub fn expect(self: &Rc<Self>, name: &str) {
        let Some(profile) = self.profile.get() else { return };
        if self.spare.borrow().is_none() && Library::load(profile).find(None, name, false).is_some() {
            self.warm();
        }
    }

    /// Have a web view ready for the next preview, a little later.
    fn warm(self: &Rc<Self>) {
        let (this, count) = (Rc::downgrade(self), self.count.get());
        glib::timeout_add_local_once(LATER, move || {
            let Some(this) = this.upgrade().filter(|this| this.count.get() == count) else { return };
            if this.spare.borrow().is_none() {
                // Without WebKitGTK, the preview says so.
                if let Ok(page) = this.make() {
                    this.spare.replace(Some(page));
                    this.cool();
                }
            }
        });
    }

    /// Give up the web view that waits, if there is no preview for a while.
    fn cool(self: &Rc<Self>) {
        let (this, count) = (Rc::downgrade(self), self.count.get());
        glib::timeout_add_local_once(SPARE, move || {
            let still = this.upgrade().filter(|this| this.count.get() == count);
            if let Some(this) = still.filter(|this| !WidgetExt::is_visible(&this.pane)) {
                this.drop_view(&this.spare);
            }
        });
    }

    fn drop_view(&self, page: &RefCell<Option<Page>>) {
        if let Some(page) = page.take() {
            // SAFETY: the view is alive, and its process ends at once even if a script keeps it busy.
            unsafe { (self.kit().unwrap().terminate)(page.view.as_ptr().cast()) };
            if page.view.parent().is_some() {
                self.place.remove(&page.view);
            }
        }
    }

    /// Show the pane. The window grows by its width if the screen has room, so that the page stays as it is.
    fn make_room(&self) {
        if WidgetExt::is_visible(&self.pane) {
            return;
        }
        let (whole, wanted) = (self.split.allocated_width(), self.width.get());
        self.content.set_size_request(crate::layout::SQUEEZED, -1);
        self.pane.show();
        let window = self.split.toplevel().and_downcast::<gtk::Window>();
        let mut width = whole;
        if let Some(window) = window.filter(|w| {
            w.window().is_some_and(|w| {
                w.state().is_empty()
                    || !w.state().intersects(
                        gdk::WindowState::MAXIMIZED | gdk::WindowState::FULLSCREEN | gdk::WindowState::TILED,
                    )
            })
        }) {
            let (w, h) = window.size();
            let area = window.window().and_then(|w| w.display().monitor_at_window(&w)).map(|m| m.workarea());
            let more = area.map_or(0, |a| a.width() - w).clamp(0, wanted);
            if let Some(area) = area.filter(|_| more > 0) {
                let (x, y) = window.position();
                let left = x.min(area.x() + area.width() - w - more).max(area.x());
                if left != x {
                    window.move_(left, y);
                }
                window.resize(w + more, h);
                self.grown.set(Some(Grown { more, width: w + more, from: x, to: left }));
                width += more;
            }
        }
        self.split.set_position(width - wanted);
    }

    /// The window is out of sight.
    pub fn rest(self: &Rc<Self>) {
        self.close();
        self.count.set(self.count.get() + 1);
        self.drop_view(&self.spare);
    }

    pub fn close(self: &Rc<Self>) {
        let open = WidgetExt::is_visible(&self.pane);
        if !open && self.next.borrow().is_none() {
            return;
        }
        self.unload();
        if let Some(gate) = self.gate.get() {
            gate.close();
        }
        if self.spare.borrow().is_some() {
            self.cool();
        } else {
            self.warm();
        }
        if !open {
            return;
        }
        let width = self.pane.allocated_width();
        if self.width.replace(width) != width {
            if let Some(profile) = self.profile.get() {
                crate::layout::save_preview(profile, width);
            }
        }
        self.pane.hide();
        self.content.set_size_request(crate::layout::CONTENT, -1);
        let window = self.split.toplevel().and_downcast::<gtk::Window>();
        if let (Some(grown), Some(window)) = (self.grown.take(), window) {
            let ((x, y), (w, h)) = (window.position(), window.size());
            if let Some((left, width)) = grown.back(x, w) {
                window.resize(width, h);
                if left != x {
                    window.move_(left, y);
                }
            }
        }
    }

    fn unload(&self) {
        self.count.set(self.count.get() + 1);
        self.drop_view(&self.next);
        if self.page.borrow().is_some() {
            self.drop_view(&self.page);
            self.full_screen(false);
        }
        self.clear();
    }

    /// Take away what is said in place of a page.
    fn clear(&self) {
        for child in self.place.children().iter().filter(|child| child.is::<gtk::Label>()) {
            self.place.remove(child);
        }
    }

    /// Say something in place of the page.
    fn say(&self, text: &str) {
        self.unload();
        let note = label(text, "muted");
        note.set_line_wrap(true);
        note.set_xalign(0.0);
        note.set_margin(16);
        note.set_valign(gtk::Align::Start);
        self.place.add_overlay(&note);
        note.show();
        self.head();
        self.make_room();
    }

    fn head(&self) {
        if let Some(session) = self.gate.get().and_then(Gate::session) {
            self.title.set_text(session.title());
            self.title.set_tooltip_text(Some(session.title()));
            self.status.set_text(&session.status());
        }
    }

    /// Bring the page that has loaded into view, in place of the last one.
    fn reveal(self: &Rc<Self>) {
        let Some(next) = self.next.take() else { return };
        if self.page.borrow().is_some() {
            self.drop_view(&self.page);
            self.full_screen(false);
        }
        self.clear();
        self.head();
        self.make_room();
        let widget = next.view.clone();
        self.page.replace(Some(next));
        if let Some(gate) = self.gate.get() {
            gate.settle();
        }
        self.warm();
        let this = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_secs(1), move || {
            let still = this.upgrade().filter(|this| this.page.borrow().as_ref().is_some_and(|p| p.view == widget));
            match still {
                Some(this) => {
                    this.watch();
                    glib::ControlFlow::Continue
                }
                None => glib::ControlFlow::Break,
            }
        });
    }

    fn full_screen(&self, on: bool) {
        let frame = self.split.parent().and_downcast::<gtk::Container>();
        let around = frame.iter().flat_map(|f| f.children()).filter(|w| w != self.split.upcast_ref::<gtk::Widget>());
        around.chain(self.split.child1()).chain([self.head.clone().upcast()]).for_each(|w| w.set_visible(!on));
        if !on {
            if let Some(window) = self.split.toplevel().and_downcast::<gtk::Window>() {
                window.unfullscreen();
            }
        }
    }

    fn offers(&self, access: Access) -> bool {
        match access {
            Access::Midi => false,
            Access::Gamepad => self.kit().is_ok_and(|kit| kit.has_gamepads),
            _ => true,
        }
    }

    fn menu(self: &Rc<Self>) {
        let Some(session) = self.gate.get().and_then(Gate::session) else { return };
        let menu = gtk::Menu::new();
        for access in Access::ALL.into_iter().filter(|a| self.offers(*a)) {
            let item = gtk::CheckMenuItem::with_label(access.label());
            item.set_active(session.allows(access));
            let (this, session) = (self.clone(), session.clone());
            item.connect_toggled(move |_| {
                session.toggle(access);
                this.reload();
            });
            menu.append(&item);
        }
        menu.append(&gtk::SeparatorMenuItem::new());
        let reload = gtk::MenuItem::with_label("Reload");
        let this = self.clone();
        reload.connect_activate(move |_| this.reload());
        menu.append(&reload);
        menu.show_all();
        menu.popup_at_widget(&self.options, gdk::Gravity::SouthEast, gdk::Gravity::NorthEast, None);
    }

    fn reload(self: &Rc<Self>) {
        if let Some(session) = self.gate.get().and_then(Gate::session) {
            if let Err(error) = self.load(session) {
                self.say(&error);
            }
        }
    }

    /// Load the page behind the last one.
    fn load(self: &Rc<Self>, session: Arc<Session>) -> Result<(), String> {
        let busy = self.page.borrow().as_ref().is_some_and(|page| page.silent.get() > 1);
        if busy {
            self.unload();
        } else if let Some(page) = &*self.page.borrow() {
            page.view.set_property("is-muted", true);
        }
        self.drop_view(&self.next);
        self.count.set(self.count.get() + 1);
        let spare = self.spare.take();
        let page = spare.map_or_else(|| self.make(), Ok)?;
        let shown = Arc::new(AtomicBool::new(false));
        let told = shown.clone();
        let address = self.gate()?.prepare(session.clone(), move || told.store(true, Ordering::Release));
        let kit = self.kit()?;
        let settings = &page.settings;
        settings.set_property("enable-developer-extras", !session.is_built_in());
        settings.set_property("enable-fullscreen", session.allows(Access::FullScreen));
        let listens = session.allows(Access::Microphone) || session.allows(Access::Camera);
        settings.set_property("enable-media-stream", listens);
        if !session.allows(Access::Gamepad) {
            kit.add_script(&page.scripts, NO_GAMEPAD);
        }
        page.shows.replace(Some((session, address.clone())));
        self.place.add_overlay(&page.view);
        self.place.reorder_overlay(&page.view, 0);
        page.view.show();
        let address = CString::new(address).unwrap();
        // SAFETY: the view is alive and the address is a C string.
        unsafe { (kit.load_uri)(page.view.as_ptr().cast(), address.as_ptr()) };
        self.next.replace(Some(page));
        let (this, count, until) = (Rc::downgrade(self), self.count.get(), Instant::now() + HOLD);
        glib::timeout_add_local(Duration::from_millis(8), move || {
            let Some(this) = this.upgrade().filter(|this| this.count.get() == count) else {
                return glib::ControlFlow::Break;
            };
            if !shown.load(Ordering::Acquire) && Instant::now() < until {
                return glib::ControlFlow::Continue;
            }
            this.reveal();
            glib::ControlFlow::Break
        });
        Ok(())
    }

    /// Make a web view and lock it in, before it has a page.
    fn make(self: &Rc<Self>) -> Result<Page, String> {
        let kit = self.kit()?;
        let gate = self.gate()?;
        let text = |s: &str| CString::new(s).unwrap();
        // SAFETY: objects and boxed values are used as the documentation of WebKitGTK 4.1 describes, on the main thread.
        let (view, settings, scripts) = unsafe {
            let made = |ty: GType| Object::builder_with_type(Type::from_glib(ty));
            let manager = made((kit.manager_type)()).property("is-ephemeral", true).build();
            // Whatever a page asks for ends at the gate.
            let proxy = (kit.proxy_new)(text(&gate.proxy()).as_ptr(), std::ptr::null());
            (kit.set_proxy)(manager.as_ptr(), 2, proxy);
            (kit.proxy_free)(proxy);
            let memory = (kit.memory_new)();
            (kit.memory_limit)(memory, (MEMORY / (1024 * 1024)) as c_uint);
            (kit.memory_kill)(memory, 1.0);
            (kit.memory_poll)(memory, 2.0);
            let mut limits = glib::Value::from_type(Type::from_glib((kit.memory_type)()));
            gobject_ffi::g_value_take_boxed(limits.to_glib_none_mut().0, memory);
            let context = made((kit.context_type)())
                .property("website-data-manager", &manager)
                .property("memory-pressure-settings", limits)
                .build();
            if kit.has_sandbox {
                (kit.set_sandbox)(context.as_ptr(), 1);
            }
            let scripts = made((kit.scripts_type)()).build();
            kit.add_script(&scripts, REMOVED);
            let settings = made((kit.settings_type)()).build();
            for (name, on) in [
                ("allow-modal-dialogs", false),
                ("enable-back-forward-navigation-gestures", false),
                ("enable-developer-extras", false),
                ("enable-dns-prefetching", false),
                ("enable-fullscreen", false),
                ("enable-media-stream", false),
                ("enable-page-cache", false),
                ("enable-webrtc", false),
                ("javascript-can-access-clipboard", false),
                ("javascript-can-open-windows-automatically", false),
                ("media-playback-requires-user-gesture", false),
            ] {
                // Which of them exist depends on the version.
                if settings.find_property(name).is_some() {
                    settings.set_property(name, on);
                }
            }
            let autoplay = glib::EnumClass::with_type(Type::from_glib((kit.autoplay_type)()));
            let allow = autoplay.and_then(|class| class.to_value_by_nick("allow")).ok_or("WebKitGTK is too old.")?;
            let policies = made((kit.policies_type)()).property("autoplay", allow).build();
            let view = made((kit.view_type)())
                .property("website-policies", &policies)
                .property("web-context", &context)
                .property("settings", &settings)
                .property("user-content-manager", &scripts)
                .build();
            (view, settings, scripts)
        };
        let context: Object = view.property("web-context");
        let cancel = kit.cancel;
        context.connect_local("download-started", false, move |values| {
            // SAFETY: the signal passes a download.
            unsafe { cancel(values[1].get::<Object>().unwrap().as_ptr()) };
            None
        });
        let shows = Shows::default();
        self.guard(kit, &view, &shows);
        let inspected = Rc::new(Cell::new(false));
        // SAFETY: the view is alive and keeps its inspector.
        let inspector: Object = unsafe { from_glib_none((kit.inspector)(view.as_ptr())) };
        for (signal, open) in [("attach", true), ("open-window", true), ("closed", false)] {
            let inspected = inspected.clone();
            inspector.connect_local(signal, false, move |_| {
                inspected.set(open);
                open.then(|| false.to_value())
            });
        }
        // SAFETY: the view is alive. A page starts its process.
        unsafe { (kit.load_uri)(view.as_ptr(), c"about:blank".as_ptr()) };
        let view: gtk::Widget = view.downcast().map_err(|_| "This is not a web view.")?;
        Ok(Page { view, settings, scripts, shows, silent: Rc::default(), inspected })
    }

    /// Refuse what a preview must not do.
    fn guard(self: &Rc<Self>, kit: &Kit, view: &Object, shows: &Shows) {
        let (request, uri, ignore) = (kit.action_request, kit.request_uri, kit.ignore);
        let own = shows.clone();
        view.connect_local("decide-policy", false, move |values| {
            let decision = values[1].get::<Object>().unwrap();
            let refuse = if decision.find_property("navigation-action").is_some() {
                let action = decision.property_value("navigation-action");
                // SAFETY: the property holds a navigation action, whose request and address live as long as it does.
                let target = unsafe {
                    let request = request(gobject_ffi::g_value_get_boxed(action.to_glib_none().0));
                    CStr::from_ptr(uri(request)).to_string_lossy().into_owned()
                };
                // The other kind asks for a new window.
                decision.type_().name() != "WebKitNavigationPolicyDecision"
                    || glib_flag(&values[2]) == 1
                    || !(target == "about:blank"
                        || own.borrow().as_ref().is_some_and(|(_, address)| target.starts_with(address)))
            } else {
                false
            };
            if refuse {
                // SAFETY: the signal passes a policy decision.
                unsafe { ignore(decision.as_ptr()) };
            }
            Some(refuse.to_value())
        });
        let (allow, deny) = (kit.allow, kit.deny);
        let asked = shows.clone();
        view.connect_local("permission-request", false, move |values| {
            let request = values[1].get::<Object>().unwrap();
            let allows = |access| asked.borrow().as_ref().is_some_and(|(session, _)| session.allows(access));
            let is = |name: &str| request.find_property(name).is_some() && request.property::<bool>(name);
            let fine = match request.type_().name() {
                "WebKitUserMediaPermissionRequest" => {
                    let (sound, sight) = (is("is-for-audio-device"), is("is-for-video-device"));
                    (sound || sight) && (!sound || allows(Access::Microphone)) && (!sight || allows(Access::Camera))
                }
                "WebKitDeviceInfoPermissionRequest" => allows(Access::Microphone) || allows(Access::Camera),
                "WebKitPointerLockPermissionRequest" => allows(Access::Pointer),
                _ => false,
            };
            let answer = if fine { allow } else { deny };
            // SAFETY: the signal passes a permission request.
            unsafe { answer(request.as_ptr()) };
            Some(true.to_value())
        });
        // Dialogs, file choosers, printing and logins. Handlers of the user keep the menu, which has the web inspector.
        for signal in ["script-dialog", "run-file-chooser", "print", "authenticate", "show-notification"] {
            view.connect_local(signal, false, |_| Some(true.to_value()));
        }
        let shown = shows.clone();
        view.connect_local("context-menu", false, move |_| {
            let own = shown.borrow().as_ref().is_some_and(|(session, _)| !session.is_built_in());
            Some((!own).to_value())
        });
        for (signal, on) in [("enter-fullscreen", true), ("leave-fullscreen", false)] {
            let this = Rc::downgrade(self);
            view.connect_local(signal, false, move |_| {
                if let Some(this) = this.upgrade() {
                    this.full_screen(on);
                }
                Some(false.to_value())
            });
        }
        let this = Rc::downgrade(self);
        view.connect_local("web-process-terminated", false, move |values| {
            let reason = glib_flag(&values[1]);
            let view: gtk::Widget = values[0].get().unwrap();
            if let Some(this) = this.upgrade().filter(|_| reason != 2) {
                // The view must not go away while it tells this.
                glib::idle_add_local_once(move || {
                    let is = |page: &RefCell<Option<Page>>| page.borrow().as_ref().is_some_and(|p| p.view == view);
                    if is(&this.spare) {
                        this.drop_view(&this.spare);
                    } else if is(&this.page) || is(&this.next) {
                        this.say(if reason == 1 { OUT_OF_MEMORY } else { SILENT });
                    }
                });
            }
            None
        });
    }

    /// Each second, renew the status and see whether the page still answers.
    fn watch(self: &Rc<Self>) {
        if self.next.borrow().is_some() {
            return;
        }
        unsafe extern "C" fn answered(view: *mut GObject, result: *mut c_void, data: *mut c_void) {
            // SAFETY: the data is what `watch` passed, and the finishing function takes the result once.
            unsafe {
                let (silent, finish) = *Box::from_raw(data.cast::<(Rc<Cell<u32>>, Finish)>());
                let mut error = std::ptr::null_mut();
                let value = finish(view, result, &mut error);
                if !value.is_null() {
                    gobject_ffi::g_object_unref(value);
                }
                if !error.is_null() {
                    glib::ffi::g_error_free(error);
                }
                silent.set(0);
            }
        }
        if let Some(session) = self.gate.get().and_then(Gate::session) {
            let status = session.status();
            if self.status.text() != status {
                self.status.set_text(&status);
            }
        }
        let silent = {
            let page = self.page.borrow();
            let Some(page) = &*page else { return };
            let kit = self.kit().unwrap();
            page.silent.set(page.silent.get() + 1);
            if page.silent.get() == 1 {
                let data = Box::new((page.silent.clone(), kit.evaluated));
                let none = std::ptr::null;
                // SAFETY: the view is alive, and the callback takes the data back.
                unsafe {
                    (kit.evaluate)(
                        page.view.as_ptr().cast(),
                        c"0".as_ptr(),
                        -1,
                        none(),
                        none(),
                        std::ptr::null_mut(),
                        answered,
                        Box::into_raw(data).cast(),
                    );
                }
            }
            if page.inspected.get() {
                page.silent.set(1);
            }
            page.silent.get()
        };
        if silent > PATIENCE {
            self.say(SILENT);
        } else if memory_of_pages() > MEMORY {
            self.say(OUT_OF_MEMORY);
        }
    }
}

type Finish = unsafe extern "C" fn(*mut GObject, *mut c_void, *mut *mut GError) -> *mut GObject;

/// The number of an enumeration value.
fn glib_flag(value: &glib::Value) -> i32 {
    // SAFETY: the signals that use this pass an enumeration here.
    unsafe { gobject_ffi::g_value_get_enum(value.to_glib_none().0) }
}

#[test]
#[ignore = "needs a display and WebKitGTK"]
fn pages_are_locked_in_and_runaways_end() {
    gtk::init().unwrap();
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    let (root, content) = (gtk::Paned::new(Horizontal), Panel::new(Vertical, 0));
    root.pack2(&content, true, false);
    let preview = Preview::new(&root, &content);
    window.add(preview.widget());
    window.set_default_size(1000, 600);
    window.show_all();
    let pump = |time: Duration| {
        let end = std::time::Instant::now() + time;
        while std::time::Instant::now() < end {
            while gtk::events_pending() {
                gtk::main_iteration();
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    crate::preview::tests::pages_are_locked_in(&|session| preview.open(session).unwrap(), &pump);
    let said = || {
        let children = preview.place.children();
        children.iter().find_map(|c| c.downcast_ref::<gtk::Label>()).map(|l| l.text().to_string())
    };
    crate::preview::tests::runaways_end(&|session| preview.open(session).unwrap(), &pump, &said);
    // Another web view waits, for ten minutes or until the window is out of sight.
    crate::preview::tests::pages_replace_each_other(&|session| preview.open(session).unwrap(), &|| {
        pump(Duration::from_secs(2));
        let id = |page: &RefCell<Option<Page>>| page.borrow().as_ref().unwrap().view.as_ptr() as u64;
        (id(&preview.page), id(&preview.spare))
    });
    preview.close();
    assert!(preview.spare.borrow().is_some() && preview.page.borrow().is_none());
    preview.rest();
    pump(Duration::from_millis(500));
    assert_eq!(memory_of_pages(), 0, "a page is still there");
}
