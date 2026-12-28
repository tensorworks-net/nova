//! Previews in WebView2, in a section of the main window.
use super::*;
use crate::layout::Grown;
use crate::preview::{
    Access, Gate, Library, Session, Shows, HOLD, MEMORY, OUT_OF_MEMORY, PATIENCE, REMOVED, SILENT, SPARE,
};
use std::rc::{Rc, Weak};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    take_pwstr, AcceleratorKeyPressedEventHandler, AddScriptToExecuteOnDocumentCreatedCompletedHandler,
    ContainsFullScreenElementChangedEventHandler, CoreWebView2EnvironmentOptions,
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    DownloadStartingEventHandler, ExecuteScriptCompletedHandler, LaunchingExternalUriSchemeEventHandler,
    MoveFocusRequestedEventHandler, NavigationStartingEventHandler, NewWindowRequestedEventHandler,
    PermissionRequestedEventHandler, ProcessFailedEventHandler,
};
use windows::core::{Interface, BOOL as Bool, HSTRING, PCWSTR as Text, PWSTR};
use windows::Win32::Foundation::{HWND as Handle, RECT as Area};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::System::{ProcessStatus::*, Threading::*};

const MISSING: &str =
    "Previews need the WebView2 runtime of Microsoft Edge. Install it from microsoft.com/edge/webview2 and try again.";
const OPTIONS: usize = 1;
const CLOSE: usize = 2;
const PLACE: usize = 3;
const HEAD: i32 = 58;
const BUTTON: i32 = 28;
/// How near to its edge the pointer takes hold of it.
const REACH: i32 = 8;
/// Timers.
const WATCH: usize = 1;
const HELD: usize = 2;
const WARM: usize = 3;
const COOL: usize = 4;
/// A web view failed. It must not go away while it reports that.
const TOLD: u32 = WM_APP + 1;
/// A page has something to show.
const SHOWN: u32 = WM_APP + 2;
/// Wait with the next web view until the last page has loaded, or the list has drawn.
const LATER: u32 = 300;
const RELOAD: usize = 100;
/// Refuse every way to a network. Only the gate is left, which is the proxy as well.
fn arguments(proxy: &str) -> String {
    format!(
        "--proxy-server={proxy} --proxy-bypass-list=<-loopback> \
         --host-resolver-rules=\"MAP * ^NOTFOUND, EXCLUDE 127.0.0.1\" \
         --webrtc-ip-handling-policy=disable_non_proxied_udp --force-webrtc-ip-handling-policy=disable_non_proxied_udp \
         --disable-quic --disable-background-networking --disable-component-update --disable-domain-reliability \
         --disable-sync --no-pings --autoplay-policy=no-user-gesture-required \
         --disable-features=msSmartScreenProtection,msWebOOUI,msPdfOOUI,msOneAuthWAM,OptimizationHints,Translate"
    )
}

/// A web view in a window of its own.
struct Page {
    id: u64,
    host: HWND,
    controller: ICoreWebView2Controller,
    view: ICoreWebView2,
    shows: Shows,
    /// Checks that the page has not answered yet.
    silent: Rc<Cell<u32>>,
    /// The developer tools can hold a page for as long as they like.
    inspected: Cell<bool>,
}

impl Page {
    unsafe fn close(self) {
        let _ = self.controller.Close();
        DestroyWindow(self.host);
    }
}

pub(super) struct Preview {
    parent: HWND,
    panel: HWND,
    options: HWND,
    close: HWND,
    /// The place of the web view, or of a text.
    place: HWND,
    scale: Cell<Scale>,
    fonts: Cell<[HFONT; 3]>,
    gate: OnceCell<Gate>,
    engine: RefCell<Option<ICoreWebView2Environment>>,
    /// Each running Nova has a different proxy, so it needs its own WebView2 browser.
    browser_slot: Cell<u8>,
    /// The page in view, and the one that loads behind it until it has something to show.
    page: RefCell<Option<Page>>,
    next: RefCell<Option<Page>>,
    /// A web view that waits for the next preview. Each shows one page, so that they share nothing.
    spare: RefCell<Option<Page>>,
    /// The web view that is being made. One that arrives too late is dropped.
    making: Cell<Option<u64>>,
    /// What to show in it.
    wanted: RefCell<Option<(Arc<Session>, String)>>,
    /// Counts web views and loads.
    count: Cell<u64>,
    load: Cell<u64>,
    note: RefCell<String>,
    status: RefCell<String>,
    profile: OnceCell<PathBuf>,
    open: Cell<bool>,
    width: Cell<i32>,
    /// Where the pointer holds the edge.
    grab: Cell<Option<i32>>,
    grown: Cell<Option<Grown>>,
    growing: Cell<bool>,
    /// The window of a page that fills the screen.
    screen: Cell<HWND>,
    me: Weak<Preview>,
    // Drop after the engine and controllers have released their files.
    browser_data: OnceCell<tempfile::TempDir>,
}

fn handle(hwnd: HWND) -> Handle {
    Handle(hwnd)
}

/// Read a text that WebView2 allocated.
fn read(get: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> String {
    let mut text = PWSTR::null();
    if get(&mut text).is_ok() {
        take_pwstr(text)
    } else {
        String::new()
    }
}

fn flag(get: impl FnOnce(*mut Bool) -> windows::core::Result<()>) -> bool {
    let mut value = Bool::default();
    get(&mut value).is_ok() && value.as_bool()
}

impl Preview {
    pub unsafe fn new(parent: HWND) -> Rc<Preview> {
        let instance = GetModuleHandleW(null());
        for (name, procedure) in [(w!("NovaPreview"), panel_proc as _), (w!("NovaPreviewPage"), place_proc as _)] {
            // Registering it again fails, which is fine.
            RegisterClassExW(&WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: name,
                ..Default::default()
            });
        }
        let panel = child(parent, w!("NovaPreview"), 0, WS_CLIPCHILDREN, WS_EX_CONTROLPARENT);
        SetWindowLongPtrW(panel, GWL_STYLE, GetWindowLongPtrW(panel, GWL_STYLE) & !(WS_TABSTOP as isize));
        let place = child(panel, w!("NovaPreviewPage"), PLACE, WS_VISIBLE | WS_CLIPCHILDREN, 0);
        let push = |id, caption: &str| {
            let button = button(panel, id, caption, BS_PUSHBUTTON as u32);
            ShowWindow(button, SW_SHOWNA);
            button
        };
        let preview = Rc::new_cyclic(|me| Preview {
            parent,
            panel,
            options: push(OPTIONS, "⋯"),
            close: push(CLOSE, "×"),
            place,
            scale: Cell::new(Scale(96)),
            fonts: Cell::new([null_mut(); 3]),
            gate: OnceCell::new(),
            engine: RefCell::default(),
            browser_slot: Cell::new(0),
            page: RefCell::default(),
            next: RefCell::default(),
            spare: RefCell::default(),
            making: Cell::new(None),
            wanted: RefCell::default(),
            count: Cell::new(0),
            load: Cell::new(0),
            note: RefCell::default(),
            status: RefCell::default(),
            profile: OnceCell::new(),
            open: Cell::new(false),
            width: Cell::new(crate::layout::PREVIEW),
            grab: Cell::new(None),
            grown: Cell::new(None),
            growing: Cell::new(false),
            screen: Cell::new(null_mut()),
            me: me.clone(),
            browser_data: OnceCell::new(),
        });
        for hwnd in [panel, place] {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Rc::as_ptr(&preview) as isize);
        }
        preview
    }

    /// Keep the width between starts, and the files of the engine.
    pub fn keep(&self, profile: PathBuf) {
        self.width.set(crate::layout::load_preview(&profile));
        let _ = self.profile.set(profile);
    }

    pub unsafe fn set_fonts(&self, scale: Scale, fonts: &Fonts) {
        self.scale.set(scale);
        self.fonts.set([fonts.normal, fonts.title, fonts.small]);
        for button in [self.options, self.close] {
            set_font(button, fonts.normal);
        }
    }

    /// The width in a window of this width.
    pub fn width(&self, window: i32) -> i32 {
        if self.open.get() {
            crate::layout::preview(self.width.get(), window)
        } else {
            0
        }
    }

    /// The main window width in logical units and the exact bottom edge in pixels.
    pub unsafe fn place(&self, window: i32, height: i32) {
        if self.open.get() {
            let mut client = RECT::default();
            GetClientRect(self.parent, &mut client);
            self.arrange(window, height, client.right, 0);
            if self.growing.get() {
                // Before the rest of the window, which takes longer.
                RedrawWindow(self.panel, null(), null_mut(), RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW);
            } else {
                // Keep the heading in step with the toolbar without forcing
                // a recursive redraw of the browser below it.
                UpdateWindow(self.panel);
                UpdateWindow(self.close);
                UpdateWindow(self.options);
            }
        }
    }

    /// `right` is the edge of the window, and `aside` how far to the right of its place the section is.
    unsafe fn arrange(&self, window: i32, height: i32, right: i32, aside: i32) {
        let (s, w) = (self.scale.get(), crate::layout::preview(self.width.get(), window));
        let left = s.px(window - w);
        // Anchor both right edges to the actual pixel boundary, including at fractional DPI.
        let panel = RECT { left: left + aside, top: 0, right: right + aside, bottom: height };
        let place = RECT { left: s.px(1), top: s.px(HEAD), right: right - left, bottom: height };
        let mut previous = RECT::default();
        GetWindowRect(self.panel, &mut previous);
        MapWindowPoints(null_mut(), self.parent, (&mut previous as *mut RECT).cast(), 2);
        let heading_changed = previous.left != panel.left || previous.right != panel.right;
        let mut old = RECT::default();
        GetClientRect(self.place, &mut old);
        let size = (place.right - place.left, place.bottom - place.top);
        let changed = (old.right, old.bottom) != size;
        let fit = || {
            for slot in [&self.page, &self.next] {
                if let Some(page) = &*slot.borrow() {
                    self.fit_to(page, size);
                }
            }
        };
        // Expand the browser behind the old clip before exposing the new strip.
        // When shrinking, clip first so no empty part of the host is ever shown.
        let expanding = size.0 > old.right || size.1 > old.bottom;
        if expanding {
            fit();
        }
        let mut children = Layout { parent: self.panel, changes: Vec::with_capacity(3) };
        children.place(self.close, Some(s.rect(w - GUTTER - BUTTON, 12, BUTTON, 25)));
        children.place(self.options, Some(s.rect(w - GUTTER - 2 * BUTTON - 4, 12, BUTTON, 25)));
        children.place(self.place, Some(place));
        children.apply(true);
        let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOCOPYBITS | SWP_NOREDRAW;
        SetWindowPos(self.panel, null_mut(), panel.left, 0, panel.right - panel.left, panel.bottom, flags);
        if changed && !expanding {
            fit();
        }
        // Only the heading and the divider belong to Nova. WebView2 presents
        // its own frames and needs no recursive invalidation.
        let head = RECT { left: 0, top: 0, right: place.right, bottom: place.top };
        if heading_changed {
            RedrawWindow(self.panel, &head, null_mut(), RDW_INVALIDATE | RDW_ALLCHILDREN);
        }
        let top = if heading_changed { place.top } else { previous.bottom };
        if top < place.bottom {
            InvalidateRect(self.panel, &RECT { top, right: place.left, bottom: place.bottom, ..head }, 0);
        }
        if self.page.borrow().is_none() {
            InvalidateRect(self.place, null(), 0);
        }
    }

    /// Give a web view all of its window.
    unsafe fn fit(&self, page: &Page) {
        let mut r = RECT::default();
        GetClientRect(self.place, &mut r);
        self.fit_to(page, (r.right, r.bottom));
    }

    unsafe fn fit_to(&self, page: &Page, (width, height): (i32, i32)) {
        let screen = self.screen.get();
        let mut r = Area { left: 0, top: 0, right: width, bottom: height };
        if !screen.is_null() && self.is_in_view(page.id) {
            let mut monitor = RECT::default();
            GetClientRect(screen, &mut monitor);
            r.right = monitor.right;
            r.bottom = monitor.bottom;
        }
        let _ = page.controller.SetBounds(r);
        SetWindowPos(
            page.host,
            null_mut(),
            0,
            0,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOREDRAW,
        );
    }

    /// A page or its web view is on its way.
    fn is_loading(&self) -> bool {
        self.next.borrow().is_some() || self.wanted.borrow().is_some()
    }

    fn is_in_view(&self, id: u64) -> bool {
        self.page.try_borrow().is_ok_and(|page| page.as_ref().is_some_and(|page| page.id == id))
    }

    /// The window moved. Menus and lists of the page follow it.
    pub unsafe fn moved(&self) {
        if let Ok(page) = self.page.try_borrow() {
            if let Some(page) = &*page {
                let _ = page.controller.NotifyParentWindowPositionChanged();
            }
        }
    }

    /// Whether the pointer is at the edge, at a place in the window or where it is now.
    pub unsafe fn over_edge(&self, window: i32, x: Option<i32>) -> bool {
        let x = x.unwrap_or_else(|| {
            let mut point = POINT::default();
            GetCursorPos(&mut point);
            ScreenToClient(self.parent, &mut point);
            point.x
        });
        let (s, edge) = (self.scale.get(), window - self.width(window));
        self.open.get() && (s.px(edge - REACH)..s.px(edge + 1)).contains(&x)
    }

    pub unsafe fn grab(&self, window: i32, x: i32) {
        self.grab.set(Some(x - self.scale.get().px(window - self.width(window))));
        SetCapture(self.parent);
    }

    pub fn is_grabbed(&self) -> bool {
        self.grab.get().is_some()
    }

    /// Whether the width changed.
    pub fn drag(&self, window: i32, x: i32) -> bool {
        let Some(grab) = self.grab.get() else { return false };
        let dpi = self.scale.get().0;
        let edge = ((x - grab) * 96 + dpi / 2) / dpi;
        let width = crate::layout::preview(window - edge, window);
        self.width.replace(width) != width
    }

    pub fn drop_edge(&self) {
        if let Some(profile) = self.grab.take().and(self.profile.get()) {
            crate::layout::save_preview(profile, self.width.get());
        }
    }

    /// Show a file. The window makes room once there is something to see.
    pub unsafe fn show(&self, session: Arc<Session>) -> Result<(), String> {
        self.prepare()?;
        if !self.open.get() {
            // Out of sight, but as large as it will be.
            let (s, mut client) = (self.scale.get(), RECT::default());
            GetClientRect(self.parent, &mut client);
            let right = client.right + self.growth().map_or(0, |(_, grown)| grown.more);
            let window = right * 96 / s.0;
            let width = right - s.px(window - crate::layout::preview(self.width.get(), window));
            self.arrange(window, client.bottom - s.px(22), right, client.right + width - right);
            ShowWindow(self.panel, SW_SHOWNA);
        }
        self.start(session);
        Ok(())
    }

    /// Whether there is an engine, and a gate for its pages.
    unsafe fn prepare(&self) -> Result<(), String> {
        let mut version = PWSTR::null();
        GetAvailableCoreWebView2BrowserVersionString(Text::null(), &mut version).map_err(|_| MISSING)?;
        take_pwstr(version);
        if self.gate.get().is_none() {
            let _ = self.gate.set(Gate::new().map_err(|e| e.to_string())?);
        }
        Ok(())
    }

    /// A file is selected. If it has a preview, that may be next.
    pub unsafe fn expect(&self, name: &str) {
        let Some(profile) = self.profile.get() else { return };
        let ready = self.spare.borrow().is_some() || self.making.get().is_some();
        if !ready && Library::load(profile).find(None, name, false).is_some() {
            SetTimer(self.panel, WARM, LATER, None);
        }
    }

    unsafe fn warm(&self) {
        KillTimer(self.panel, WARM);
        if self.spare.borrow().is_none() && self.making.get().is_none() && self.prepare().is_ok() {
            self.make();
        }
    }

    /// Give up the web view that waits.
    unsafe fn cool(&self) {
        KillTimer(self.panel, COOL);
        KillTimer(self.panel, WARM);
        if self.wanted.borrow().is_none() {
            self.making.set(None);
        }
        if let Some(spare) = self.spare.take() {
            spare.close();
        }
    }

    /// The window grows by the width of the preview if the screen has room, so that the page stays as it is.
    /// Returns where it is now, and what it becomes.
    unsafe fn growth(&self) -> Option<(RECT, Grown)> {
        if IsZoomed(self.parent) != 0 || IsIconic(self.parent) != 0 {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(self.parent, &mut r);
        let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(MonitorFromWindow(self.parent, MONITOR_DEFAULTTONEAREST), &mut monitor) == 0 {
            return None;
        }
        let (work, width) = (monitor.rcWork, r.right - r.left);
        let more = self.scale.get().px(self.width.get()).min(work.right - work.left - width).max(0);
        let left = r.left.min((work.right - width - more).max(work.left));
        (more > 0).then_some((r, Grown { more, width: width + more, from: r.left, to: left }))
    }

    /// Bring the section into view, with the page that has loaded if there is one.
    unsafe fn reveal(&self) {
        KillTimer(self.panel, HELD);
        let Some(gate) = self.gate.get() else { return };
        let Some(session) = gate.session() else { return };
        self.full_screen(false);
        let focus = IsChild(self.place, GetFocus()) != 0;
        let next = self.next.take();
        if next.is_some() || self.wanted.borrow().is_some() {
            self.note.take();
        }
        if let Some(next) = &next {
            SetWindowPos(next.host, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            SetTimer(self.panel, WARM, LATER, None);
        }
        let old = self.page.replace(next);
        SetWindowTextW(self.panel, wide(session.title()).as_ptr());
        self.status.replace(session.status());
        InvalidateRect(self.panel, null(), 0);
        InvalidateRect(self.place, null(), 0);
        if self.open.replace(true) {
            UpdateWindow(self.panel);
        } else {
            SetTimer(self.panel, WATCH, 1000, None);
            if let Some((r, grown)) = self.growth() {
                self.grown.set(Some(grown));
                self.growing.set(true);
                // Begin right after the screen has drawn, so that it does not show the new part empty.
                DwmFlush();
                let flags = SWP_NOZORDER | SWP_NOACTIVATE;
                SetWindowPos(self.parent, null_mut(), grown.to, r.top, grown.width, r.bottom - r.top, flags);
                self.growing.set(false);
            } else {
                // Without a new size nothing else arranges the page.
                SendMessageW(self.parent, WM_SIZE, SIZE_RESTORED as usize, 0);
            }
        }
        if let Some(old) = old {
            old.close();
        }
        gate.settle();
        self.moved();
        if focus {
            self.focus_page();
        }
    }

    pub unsafe fn hide(&self) {
        if !self.open.replace(false) && !self.is_loading() {
            return;
        }
        KillTimer(self.panel, WATCH);
        SetTimer(self.panel, COOL, SPARE.as_millis() as u32, None);
        SetTimer(self.panel, WARM, LATER, None);
        self.unload();
        if let Some(gate) = self.gate.get() {
            gate.close();
        }
        if IsChild(self.panel, GetFocus()) != 0 {
            SetFocus(self.parent);
        }
        ShowWindow(self.panel, SW_HIDE);
        let mut r = RECT::default();
        GetWindowRect(self.parent, &mut r);
        let grown = self.grown.take().filter(|_| IsZoomed(self.parent) == 0);
        if let Some((left, width)) = grown.and_then(|g| g.back(r.left, r.right - r.left)) {
            let flags = SWP_NOZORDER | SWP_NOACTIVATE;
            SetWindowPos(self.parent, null_mut(), left, r.top, width, r.bottom - r.top, flags);
        }
        // Without a new size nothing else arranges the page.
        SendMessageW(self.parent, WM_SIZE, SIZE_RESTORED as usize, 0);
    }

    /// The window is out of sight.
    pub unsafe fn rest(&self) {
        self.hide();
        self.cool();
    }

    /// The window goes away. The engine has to go before it.
    pub unsafe fn end(&self) {
        self.open.set(false);
        KillTimer(self.panel, WATCH);
        self.unload();
        self.cool();
        self.engine.take();
    }

    unsafe fn unload(&self) {
        KillTimer(self.panel, HELD);
        self.load.set(self.load.get() + 1);
        self.wanted.take();
        self.full_screen(false);
        if let Some(next) = self.next.take() {
            next.close();
        }
        let Some(page) = self.page.take() else { return };
        let mut renderers = vec![];
        if page.silent.get() > 1 {
            // One that is busy would go on for a while.
            self.cool();
            renderers = self.processes(true);
        }
        page.close();
        for (id, _) in renderers {
            let process = OpenProcess(PROCESS_TERMINATE, 0, id);
            if !process.is_null() {
                TerminateProcess(process, 1);
                CloseHandle(process);
            }
        }
    }

    /// Processes of the engine with the memory that only they use.
    unsafe fn processes(&self, renderers: bool) -> Vec<(u32, u64)> {
        let engine = self.engine.borrow().clone();
        let list = engine.and_then(|e| e.cast::<ICoreWebView2Environment8>().ok()?.GetProcessInfos().ok());
        let Some(list) = list else { return vec![] };
        let mut count = 0;
        let _ = list.Count(&mut count);
        let mut found = vec![];
        for info in (0..count).filter_map(|i| list.GetValueAtIndex(i).ok()) {
            let (mut id, mut kind) = (0, COREWEBVIEW2_PROCESS_KIND::default());
            if info.ProcessId(&mut id).is_err() || info.Kind(&mut kind).is_err() {
                continue;
            }
            if renderers && kind != COREWEBVIEW2_PROCESS_KIND_RENDERER {
                continue;
            }
            let mut memory = PROCESS_MEMORY_COUNTERS_EX::default();
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id as u32);
            if !process.is_null() {
                let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
                K32GetProcessMemoryInfo(process, (&mut memory as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), size);
                CloseHandle(process);
            }
            found.push((id as u32, memory.PrivateUsage as u64));
        }
        found
    }

    /// Say something in place of the page.
    unsafe fn say(&self, text: &str) {
        self.unload();
        self.note.replace(text.to_owned());
        self.reveal();
    }

    /// Load the page behind the last one.
    unsafe fn start(&self, session: Arc<Session>) {
        let busy = self.page.borrow().as_ref().is_some_and(|page| page.silent.get() > 1);
        if busy {
            self.unload();
        } else if let Some(page) = &*self.page.borrow() {
            let _ = page.view.cast::<ICoreWebView2_8>().and_then(|view| view.SetIsMuted(true));
        }
        if let Some(next) = self.next.take() {
            next.close();
        }
        let Some(gate) = self.gate.get() else { return };
        self.load.set(self.load.get() + 1);
        let (panel, load) = (self.panel as isize, self.load.get());
        let address = gate.prepare(session.clone(), move || {
            PostMessageW(panel as HWND, SHOWN, load as usize, 0);
        });
        KillTimer(self.panel, COOL);
        KillTimer(self.panel, WARM);
        let spare = self.spare.take();
        if let Some(spare) = spare {
            return self.load_in(spare, session, address);
        }
        SetTimer(self.panel, HELD, HOLD.as_millis() as u32, None);
        self.wanted.replace(Some((session, address)));
        if self.making.get().is_none() {
            self.make();
        }
    }

    unsafe fn load_in(&self, page: Page, session: Arc<Session>, address: String) {
        let begin = || -> windows::core::Result<()> {
            page.view.Settings()?.SetAreDevToolsEnabled(!session.is_built_in())?;
            page.shows.replace(Some((session.clone(), address.clone())));
            SetWindowPos(page.host, HWND_BOTTOM, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
            self.fit(&page);
            page.controller.SetIsVisible(true)?;
            page.view.Navigate(&HSTRING::from(&address))
        };
        let begun = begin();
        self.next.replace(Some(page));
        match begun {
            Ok(()) => _ = SetTimer(self.panel, HELD, HOLD.as_millis() as u32, None),
            Err(error) => self.say(&format!("WebView2: {}", error.message())),
        }
    }

    /// Make a web view, for the preview that waits for one or for the next.
    unsafe fn make(&self) {
        let Some(gate) = self.gate.get() else { return };
        let id = self.count.get() + 1;
        self.count.set(id);
        self.making.set(Some(id));
        let me = self.me.clone();
        let current = move || me.upgrade().filter(|p| p.making.get() == Some(id));
        let engine = self.engine.borrow().clone();
        if let Some(engine) = engine {
            return self.create(&engine, current, id);
        }
        // The engine needs COM for as long as this thread runs. Asking again does no harm.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let options = CoreWebView2EnvironmentOptions::default();
        let mut arguments = arguments(&gate.proxy());
        if cfg!(test) {
            // Tests must not listen to the room.
            arguments.push_str(" --use-fake-device-for-media-stream");
        }
        options.set_additional_browser_arguments(arguments);
        // Reports about crashes stay on this device.
        options.set_is_custom_crash_reporting_enabled(true);
        let options: ICoreWebView2EnvironmentOptions = options.into();
        // WebView2 also writes browser caches for InPrivate controllers.
        // Keep those temporary files out of the catalog and settings folder.
        if self.browser_data.get().is_none() {
            match tempfile::Builder::new().prefix("nova-webview-").tempdir() {
                Ok(dir) => {
                    let _ = self.browser_data.set(dir);
                }
                Err(error) => {
                    self.making.set(None);
                    if self.wanted.take().is_some() {
                        self.say(&format!("Cannot create the preview folder. {error}"));
                    }
                    return;
                }
            }
        }
        let root = self.browser_data.get().unwrap().path();
        let folder = match self.browser_slot.get() {
            0 => root.join("webview"),
            slot => root.join(format!("webview-{slot}")),
        };
        let made = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, engine| {
            let Some(this) = current() else { return Ok(()) };
            match result.and(engine.ok_or_else(windows::core::Error::empty)) {
                Ok(engine) => {
                    this.engine.replace(Some(engine.clone()));
                    this.create(&engine, current, id);
                }
                Err(error) => this.startup_failed(&error),
            }
            Ok(())
        }));
        let folder = HSTRING::from(folder.as_os_str());
        if let Err(error) = CreateCoreWebView2EnvironmentWithOptions(Text::null(), &folder, &options, &made) {
            self.startup_failed(&error);
        }
    }

    unsafe fn startup_failed(&self, error: &windows::core::Error) {
        // A previous engine may still own the folder. Keep the pending
        // session and retry outside the COM callback.
        let slot = self.browser_slot.get();
        if error.code() == windows::core::HRESULT::from_win32(ERROR_INVALID_STATE)
            && self.page.borrow().is_none()
            && self.next.borrow().is_none()
            && slot < 7
        {
            self.making.set(None);
            self.engine.take();
            self.browser_slot.set(slot + 1);
            if SetTimer(self.panel, WARM, 1, None) != 0 {
                return;
            }
        }
        self.not_made(error);
    }

    unsafe fn not_made(&self, error: &windows::core::Error) {
        self.making.set(None);
        // The next try starts the engine again.
        self.engine.take();
        if self.wanted.take().is_some() {
            self.say(&format!("WebView2: {}", error.message()));
        }
    }

    unsafe fn create(
        &self,
        engine: &ICoreWebView2Environment,
        current: impl Fn() -> Option<Rc<Preview>> + 'static,
        id: u64,
    ) {
        let host = child(self.place, w!("NovaPreviewPage"), 0, WS_CLIPCHILDREN | WS_CLIPSIBLINGS, 0);
        SetWindowLongPtrW(host, GWL_STYLE, GetWindowLongPtrW(host, GWL_STYLE) & !(WS_TABSTOP as isize));
        SetWindowLongPtrW(host, GWLP_USERDATA, self as *const _ as isize);
        let made = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, controller| {
            let made = result.and(controller.ok_or_else(windows::core::Error::empty));
            let Some(this) = current() else {
                if let Ok(controller) = made {
                    let _ = controller.Close();
                }
                DestroyWindow(host);
                return Ok(());
            };
            match made {
                Err(error) => {
                    DestroyWindow(host);
                    this.startup_failed(&error);
                }
                Ok(controller) => {
                    if let Err(error) = this.set_up(controller, host, id, current) {
                        DestroyWindow(host);
                        this.not_made(&error);
                    }
                }
            }
            Ok(())
        }));
        let begin = || -> windows::core::Result<()> {
            let engine = engine.cast::<ICoreWebView2Environment10>()?;
            let options = engine.CreateCoreWebView2ControllerOptions()?;
            // Nothing is kept, and each web view has a profile of its own.
            options.SetIsInPrivateModeEnabled(true)?;
            options.SetProfileName(&HSTRING::from(format!("preview{id}")))?;
            engine.CreateCoreWebView2ControllerWithOptions(handle(host), &options, &made)
        };
        if let Err(error) = begin() {
            DestroyWindow(host);
            self.startup_failed(&error);
        }
    }

    /// Lock a web view in, before it has a page.
    unsafe fn set_up(
        &self,
        controller: ICoreWebView2Controller,
        host: HWND,
        id: u64,
        current: impl Fn() -> Option<Rc<Preview>> + 'static,
    ) -> windows::core::Result<()> {
        let view = controller.CoreWebView2()?;
        controller.SetIsVisible(false)?;
        let shows = Shows::default();
        let page = Page {
            id,
            host,
            controller: controller.clone(),
            view: view.clone(),
            shows: shows.clone(),
            silent: Rc::default(),
            inspected: Cell::new(false),
        };
        let settings = view.Settings()?;
        settings.SetAreHostObjectsAllowed(false)?;
        settings.SetIsWebMessageEnabled(false)?;
        settings.SetAreDefaultScriptDialogsEnabled(false)?;
        settings.SetAreDefaultContextMenusEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;
        settings.SetIsBuiltInErrorPageEnabled(false)?;
        settings.SetAreDevToolsEnabled(false)?;
        let settings = settings.cast::<ICoreWebView2Settings8>()?;
        settings.SetIsReputationCheckingRequired(false)?;
        settings.SetIsPasswordAutosaveEnabled(false)?;
        settings.SetIsGeneralAutofillEnabled(false)?;
        settings.SetIsSwipeNavigationEnabled(false)?;
        let mut token = 0;
        let own = shows.clone();
        let stay = NavigationStartingEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let target = read(|text| args.Uri(text));
            let fine = own.borrow().as_ref().is_some_and(|(_, address)| target.starts_with(address));
            if !fine && target != "about:blank" {
                args.SetCancel(true)?;
            }
            Ok(())
        }));
        view.add_NavigationStarting(&stay, &mut token)?;
        // Frames have nothing to show here.
        let frames =
            NavigationStartingEventHandler::create(Box::new(|_, args| args.map_or(Ok(()), |a| a.SetCancel(true))));
        view.add_FrameNavigationStarting(&frames, &mut token)?;
        let windows =
            NewWindowRequestedEventHandler::create(Box::new(|_, args| args.map_or(Ok(()), |a| a.SetHandled(true))));
        view.add_NewWindowRequested(&windows, &mut token)?;
        let files =
            DownloadStartingEventHandler::create(Box::new(|_, args| args.map_or(Ok(()), |a| a.SetCancel(true))));
        view.cast::<ICoreWebView2_4>()?.add_DownloadStarting(&files, &mut token)?;
        let programs = LaunchingExternalUriSchemeEventHandler::create(Box::new(|_, args| {
            args.map_or(Ok(()), |a| a.SetCancel(true))
        }));
        view.cast::<ICoreWebView2_18>()?.add_LaunchingExternalUriScheme(&programs, &mut token)?;
        let asked = shows.clone();
        let permissions = PermissionRequestedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
            args.PermissionKind(&mut kind)?;
            let access = match kind {
                COREWEBVIEW2_PERMISSION_KIND_MICROPHONE => Some(Access::Microphone),
                COREWEBVIEW2_PERMISSION_KIND_CAMERA => Some(Access::Camera),
                COREWEBVIEW2_PERMISSION_KIND_MIDI_SYSTEM_EXCLUSIVE_MESSAGES => Some(Access::Midi),
                _ => None,
            };
            let allows = |access| asked.borrow().as_ref().is_some_and(|(session, _)| session.allows(access));
            let fine = access.is_some_and(allows);
            args.SetState(if fine { COREWEBVIEW2_PERMISSION_STATE_ALLOW } else { COREWEBVIEW2_PERMISSION_STATE_DENY })
        }));
        view.add_PermissionRequested(&permissions, &mut token)?;
        let me = self.me.clone();
        let screen = ContainsFullScreenElementChangedEventHandler::create(Box::new(move |view, _| {
            if let (Some(this), Some(view)) = (me.upgrade().filter(|this| this.is_in_view(id)), view) {
                this.full_screen(flag(|on| view.ContainsFullScreenElement(on)));
            }
            Ok(())
        }));
        view.add_ContainsFullScreenElementChanged(&screen, &mut token)?;
        let me = self.me.clone();
        let failed = ProcessFailedEventHandler::create(Box::new(move |_, args| {
            let (Some(this), Some(args)) = (me.upgrade(), args) else { return Ok(()) };
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            args.ProcessFailedKind(&mut kind)?;
            if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
                this.engine.take();
            } else if kind != COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED {
                // Other parts start again by themselves, and `watch` knows whether the page answers.
                return Ok(());
            }
            let mut reason = COREWEBVIEW2_PROCESS_FAILED_REASON::default();
            args.cast::<ICoreWebView2ProcessFailedEventArgs2>()?.Reason(&mut reason)?;
            let full = reason == COREWEBVIEW2_PROCESS_FAILED_REASON_OUT_OF_MEMORY;
            PostMessageW(this.panel, TOLD, id as usize, full.into());
            Ok(())
        }));
        view.add_ProcessFailed(&failed, &mut token)?;
        let me = self.me.clone();
        let leave = MoveFocusRequestedEventHandler::create(Box::new(move |_, args| {
            if let (Some(this), Some(args)) = (me.upgrade(), args) {
                SetFocus(this.options);
                args.SetHandled(true)?;
            }
            Ok(())
        }));
        controller.add_MoveFocusRequested(&leave, &mut token)?;
        let me = self.me.clone();
        let keys = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
            let (Some(this), Some(args)) = (me.upgrade(), args) else { return Ok(()) };
            let (mut kind, mut key) = (COREWEBVIEW2_KEY_EVENT_KIND::default(), 0);
            args.KeyEventKind(&mut kind)?;
            args.VirtualKey(&mut key)?;
            if kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN && key == u32::from(VK_F12) {
                args.SetHandled(true)?;
                let own = shows.borrow().as_ref().is_some_and(|(session, _)| !session.is_built_in());
                if let Some(page) = this.page.borrow().as_ref().filter(|_| own) {
                    page.inspected.set(true);
                    page.view.OpenDevToolsWindow()?;
                }
            }
            Ok(())
        }));
        controller.add_AcceleratorKeyPressed(&keys, &mut token)?;
        let ready = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |result, _| {
            match current() {
                Some(this) if result.is_ok() => this.arrived(page),
                Some(this) => {
                    page.close();
                    this.not_made(&result.err().unwrap_or_else(windows::core::Error::empty));
                }
                None => page.close(),
            }
            Ok(())
        }));
        view.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(REMOVED), &ready)
    }

    /// A web view is ready.
    unsafe fn arrived(&self, page: Page) {
        self.making.set(None);
        let wanted = self.wanted.take();
        if let Some((session, address)) = wanted {
            return self.load_in(page, session, address);
        }
        self.spare.replace(Some(page));
        if !self.open.get() {
            SetTimer(self.panel, COOL, SPARE.as_millis() as u32, None);
        }
    }

    /// A web view failed.
    unsafe fn failed(&self, id: u64, text: &str) {
        let is = |page: &RefCell<Option<Page>>| page.borrow().as_ref().is_some_and(|page| page.id == id);
        if is(&self.spare) {
            self.cool();
        } else if is(&self.page) || is(&self.next) {
            self.say(text);
        }
    }

    unsafe fn full_screen(&self, on: bool) {
        let old = self.screen.get();
        if on == !old.is_null() {
            return;
        }
        if !on {
            self.screen.set(null_mut());
            if let Some(page) = &*self.page.borrow() {
                let _ = page.controller.SetParentWindow(handle(page.host));
                self.fit(page);
            }
            DestroyWindow(old);
            return;
        }
        let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(MonitorFromWindow(self.parent, MONITOR_DEFAULTTONEAREST), &mut monitor);
        let r = monitor.rcMonitor;
        let screen = CreateWindowExW(
            0,
            w!("NovaPreviewPage"),
            w!("Nova"),
            WS_POPUP | WS_CLIPCHILDREN,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            self.parent,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        SetWindowLongPtrW(screen, GWLP_USERDATA, self as *const _ as isize);
        self.screen.set(screen);
        if let Some(page) = &*self.page.borrow() {
            let _ = page.controller.SetParentWindow(handle(screen));
            self.fit(page);
        }
        ShowWindow(screen, SW_SHOW);
        self.focus_page();
    }

    unsafe fn focus_page(&self) {
        if let Some(page) = &*self.page.borrow() {
            let _ = page.controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }

    /// Each second, renew the status and see whether the page still answers.
    unsafe fn watch(&self) {
        if self.is_loading() {
            return;
        }
        let session = self.gate.get().and_then(Gate::session);
        if let Some(status) = session.map(|s| s.status()).filter(|status| *status != *self.status.borrow()) {
            self.status.replace(status);
            let s = self.scale.get();
            InvalidateRect(self.panel, &s.rect(1, 30, 4000, 20), 0);
        }
        let mut ended = None;
        if let Some(page) = &*self.page.borrow() {
            page.silent.set(page.silent.get() + 1);
            if page.silent.get() == 1 {
                let silent = page.silent.clone();
                let answered = ExecuteScriptCompletedHandler::create(Box::new(move |_, _| {
                    silent.set(0);
                    Ok(())
                }));
                let _ = page.view.ExecuteScript(&HSTRING::from("0"), &answered);
            }
            if page.silent.get() > PATIENCE && !page.inspected.get() {
                ended = Some(SILENT);
            }
        }
        if ended.is_none() && self.processes(true).iter().map(|(_, memory)| memory).sum::<u64>() > MEMORY {
            ended = Some(OUT_OF_MEMORY);
        }
        if let Some(text) = ended {
            self.say(text);
        }
    }

    unsafe fn menu(&self) {
        let Some(session) = self.gate.get().and_then(Gate::session) else { return };
        let menu = CreatePopupMenu();
        for (i, access) in Access::ALL.into_iter().enumerate() {
            let check = if session.allows(access) { MF_CHECKED } else { MF_UNCHECKED };
            AppendMenuW(menu, MF_STRING | check, i + 1, wide(access.label()).as_ptr());
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, RELOAD, w!("Reload"));
        let mut r = RECT::default();
        GetWindowRect(self.options, &mut r);
        let chosen = shell::track(self.parent, menu, POINT { x: r.left, y: r.bottom });
        match chosen {
            0 => return,
            RELOAD => (),
            n => session.toggle(Access::ALL[n - 1]),
        }
        // The preview can have been closed while the menu was open.
        if self.gate.get().and_then(Gate::session).is_some_and(|now| Arc::ptr_eq(&now, &session)) {
            self.start(session);
        }
    }

    unsafe fn paint(&self) {
        let (s, [_, title, small]) = (self.scale.get(), self.fonts.get());
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(self.panel, &mut ps);
        let mut all = RECT::default();
        GetClientRect(self.panel, &mut all);
        // The tall divider and short header form an L. Buffering their bounding
        // rectangle would allocate a bitmap the size of the entire browser.
        let line = rgb(216, 225, 237);
        fill(dc, RECT { right: s.px(1), top: s.px(HEAD), ..all }, line);
        let head = RECT { bottom: s.px(HEAD), ..all };
        if ps.rcPaint.top >= head.bottom {
            EndPaint(self.panel, &ps);
            return;
        }
        buffered(dc, &head, |dc| {
            fill(dc, head, PAGE_BG);
            fill(dc, RECT { right: s.px(1), ..head }, line);
            fill(dc, RECT { top: s.px(HEAD) - s.px(1), bottom: s.px(HEAD), ..all }, line);
            let right = all.right - s.px(GUTTER + 2 * BUTTON + 12);
            let at = |y, h| RECT { left: s.px(MARGIN), top: s.px(y), right, bottom: s.px(y + h) };
            draw_text(dc, title, INK, at(6, 24), &text(self.panel), false);
            draw_text(dc, small, MUTED, at(30, 20), &self.status.borrow(), false);
        });
        EndPaint(self.panel, &ps);
    }

    unsafe fn paint_place(&self, hwnd: HWND) {
        let s = self.scale.get();
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        let mut all = RECT::default();
        GetClientRect(hwnd, &mut all);
        fill(dc, all, if hwnd == self.screen.get() { 0 } else { rgb(255, 255, 255) });
        let old = SelectObject(dc, self.fonts.get()[0]);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, MUTED);
        InflateRect(&mut all, -s.px(16), -s.px(16));
        DrawTextW(dc, wide(&self.note.borrow()).as_ptr(), -1, &mut all, DT_WORDBREAK | DT_NOPREFIX);
        SelectObject(dc, old);
        EndPaint(hwnd, &ps);
    }
}

unsafe fn preview_of(hwnd: HWND) -> Option<Rc<Preview>> {
    // SAFETY: the pointer is set to a preview that lives as long as the main window.
    (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Preview).as_ref()?.me.upgrade()
}

unsafe extern "system" fn panel_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some(this) = preview_of(hwnd) else { return DefWindowProcW(hwnd, msg, w, l) };
    match msg {
        WM_PAINT => this.paint(),
        WM_ERASEBKGND => {
            // Themed buttons ask for the background behind their edges.
            let dc = w as HDC;
            if WindowFromDC(dc) != hwnd {
                let mut area = RECT::default();
                GetClipBox(dc, &mut area);
                fill(dc, area, PAGE_BG);
            }
            return 1;
        }
        WM_TIMER => match w {
            WATCH => this.watch(),
            WARM => this.warm(),
            COOL => {
                KillTimer(hwnd, COOL);
                if !this.open.get() {
                    this.cool();
                }
            }
            HELD if this.is_loading() => this.reveal(),
            _ => (),
        },
        SHOWN if w as u64 == this.load.get() && this.next.borrow().is_some() => this.reveal(),
        WM_COMMAND if w & 0xffff == OPTIONS => this.menu(),
        WM_COMMAND if w & 0xffff == CLOSE => this.hide(),
        TOLD => this.failed(w as u64, if l == 0 { SILENT } else { OUT_OF_MEMORY }),
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

unsafe extern "system" fn place_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some(this) = preview_of(hwnd) else { return DefWindowProcW(hwnd, msg, w, l) };
    match msg {
        WM_PAINT => this.paint_place(hwnd),
        WM_ERASEBKGND => return 1,
        WM_SETFOCUS => this.focus_page(),
        // Alt and F4 in full screen.
        WM_CLOSE => {
            if let Some(page) = &*this.page.borrow() {
                let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
                let _ = page.view.ExecuteScript(&HSTRING::from("document.exitFullscreen()"), &done);
            }
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

#[test]
#[ignore = "needs a desktop and WebView2"]
fn pages_are_locked_in_and_runaways_end() {
    exercise_webview(false);
}

#[test]
#[ignore = "needs WebView2 and NOVA_TEST_MKV pointing to a seekable test clip"]
fn mkv_preview_plays_after_seek() {
    exercise_webview(true);
}

#[cfg(test)]
fn exercise_webview(video: bool) {
    unsafe {
        let instance = GetModuleHandleW(null());
        // Outside every screen and out of the taskbar.
        let style = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let parent = CreateWindowExW(
            style,
            w!("STATIC"),
            w!(""),
            WS_POPUP | WS_CLIPCHILDREN,
            -9000,
            0,
            1000,
            700,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        ShowWindow(parent, SW_SHOWNA);
        let dir = tempfile::tempdir().unwrap();
        let preview = Preview::new(parent);
        preview.keep(dir.path().to_owned());
        let pump = |time: Duration| {
            let end = Instant::now() + time;
            let mut msg = MSG::default();
            while Instant::now() < end {
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let show = |session| {
            preview.show(session).unwrap();
            pump(Duration::from_millis(700));
            preview.place(1000, 700);
        };
        if video {
            crate::preview::tests::play_and_seek(
                &|session| {
                    show(session);
                    let until = Instant::now() + Duration::from_secs(10);
                    while preview.page.borrow().is_none() && Instant::now() < until {
                        pump(Duration::from_millis(50));
                    }
                    let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
                    let script = r#"const check = setInterval(() => {
                    const v = document.querySelector("video");
                    if (!v) { clearInterval(check); fetch("report/error"); return; }
                    if (!(v.videoWidth && Number.isFinite(v.duration))) return;
                    clearInterval(check);
                    const start = v.duration * .6;
                    v.muted = true;
                    v.currentTime = start;
                    v.play();
                    v.onseeked = () => v.ontimeupdate = () => {
                        if (v.currentTime > start && v.videoWidth > 0) {
                            v.ontimeupdate = null;
                            fetch("report/played");
                        }
                    };
                }, 100);"#;
                    preview.page.borrow().as_ref().unwrap().view.ExecuteScript(&HSTRING::from(script), &done).unwrap();
                },
                &pump,
            );
        } else {
            let said = || Some(preview.note.borrow().clone()).filter(|note| !note.is_empty());
            let shown = |session| {
                show(session);
                pump(Duration::from_secs(4));
                assert_eq!(said(), None);
            };
            crate::preview::tests::pages_are_locked_in(&shown, &pump);
            crate::preview::tests::runaways_end(&show, &pump, &said);
            // Another web view waits, for ten minutes or until the window is out of sight.
            crate::preview::tests::pages_replace_each_other(&show, &|| {
                pump(Duration::from_secs(1));
                (preview.page.borrow().as_ref().unwrap().id, preview.spare.borrow().as_ref().unwrap().id)
            });
        }
        preview.hide();
        pump(Duration::from_millis(500));
        assert!(preview.page.borrow().is_none());
        if !video {
            // Only the multi-page test waits for a spare controller.
            assert!(preview.spare.borrow().is_some());
        }
        preview.rest();
        pump(Duration::from_secs(1));
        assert!(preview.processes(true).is_empty(), "a page is still there");
        // The engine lets go of its files a little later.
        preview.end();
        pump(Duration::from_secs(3));
        DestroyWindow(parent);
    }
}

#[cfg(test)]
impl Preview {
    pub(super) fn ready_for_drag(&self) -> bool {
        self.open.get() && self.page.borrow().is_some()
    }

    pub(super) unsafe fn browser_pid(&self) -> u32 {
        let mut pid = 0;
        self.page.borrow().as_ref().unwrap().view.BrowserProcessId(&mut pid).unwrap();
        pid
    }

    pub(super) fn test_panel(&self) -> HWND {
        self.panel
    }

    pub(super) fn test_surfaces(&self) -> [HWND; 3] {
        [self.panel, self.place, self.page.borrow().as_ref().unwrap().host]
    }

    pub(super) fn test_grab(&self) {
        self.grab.set(Some(0));
    }

    pub(super) unsafe fn check_edges(&self, bottom: i32) {
        let pages = self.page.borrow();
        let page = pages.as_ref().unwrap();
        let mut parent = RECT::default();
        GetClientRect(self.parent, &mut parent);
        let mut r = RECT::default();
        for child in [self.panel, self.place, page.host] {
            GetWindowRect(child, &mut r);
            MapWindowPoints(null_mut(), self.parent, (&mut r as *mut RECT).cast(), 2);
            assert_eq!((r.right, r.bottom), (parent.right, bottom));
        }
        let mut bounds = Area::default();
        page.controller.Bounds(&mut bounds).unwrap();
        assert_eq!((bounds.right, bounds.bottom), (r.right - r.left, r.bottom - r.top));
    }
}
