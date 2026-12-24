//! Previews in WKWebView. They need macOS 14, where a web view can have a proxy of its own.
use super::kit::*;
use super::split;
use crate::layout::Grown;
use crate::preview::{Access, Gate, Session, MEMORY, OUT_OF_MEMORY, PATIENCE, REMOVED, SILENT};
use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObjectProtocol, ProtocolObject};
use objc2::{class, define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::*;
use objc2_web_kit::*;
use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;

const TOO_OLD: &str = "Previews need macOS 14 or newer.";
const UNSAFE: &str = "Previews are off, because the web view of this macOS version cannot be kept off the network.";
const NO_GAMEPAD: &str = "delete Navigator.prototype.getGamepads";
/// Parts of WebKit that no page needs here. Where the switches are missing, other rules still refuse them.
const FEATURES_OFF: &[&str] = &["DNSPrefetchingEnabled", "LinkPreconnectEnabled", "WebTransportEnabled"];

/// Send everything of a web view to this port. The system functions are looked up, as macOS 13 has none of them.
fn proxy(port: &str) -> Result<Retained<NSObject>, String> {
    type Endpoint = unsafe extern "C" fn(*const c_char, *const c_char) -> *mut NSObject;
    type Connect = unsafe extern "C" fn(*mut NSObject, *mut NSObject) -> *mut NSObject;
    type Failover = unsafe extern "C" fn(*mut NSObject, bool);
    // SAFETY: the types are those of the header of the Network framework. Both objects are new and owned here.
    unsafe {
        let library = libc::dlopen(c"/System/Library/Frameworks/Network.framework/Network".as_ptr(), libc::RTLD_LAZY);
        let find = |name: &CStr| {
            let found = (!library.is_null()).then(|| libc::dlsym(library, name.as_ptr()));
            found.filter(|f| !f.is_null()).ok_or(TOO_OLD)
        };
        let endpoint: Endpoint = std::mem::transmute::<*mut c_void, _>(find(c"nw_endpoint_create_host")?);
        let connect: Connect = std::mem::transmute::<*mut c_void, _>(find(c"nw_proxy_config_create_http_connect")?);
        let failover: Failover = std::mem::transmute::<*mut c_void, _>(find(c"nw_proxy_config_set_failover_allowed")?);
        let port = CString::new(port).map_err(|e| e.to_string())?;
        let end = Retained::from_raw(endpoint(c"127.0.0.1".as_ptr(), port.as_ptr())).ok_or(UNSAFE)?;
        let config = Retained::from_raw(connect(Retained::as_ptr(&end).cast_mut(), std::ptr::null_mut()));
        let config = config.ok_or(UNSAFE)?;
        failover(Retained::as_ptr(&config).cast_mut(), false);
        Ok(config)
    }
}

/// Block every address but those of the gate. This holds even where the system would go around a proxy.
fn rules(port: &str) -> String {
    let rule =
        |filter: String, act: &str| serde_json::json!({"trigger": {"url-filter": filter}, "action": {"type": act}});
    let own = [format!(r"^http://127\.0\.0\.1:{port}/"), "^blob:".into(), "^data:".into()];
    let mut rules = vec![rule(".*".into(), "block")];
    rules.extend(own.into_iter().map(|filter| rule(filter, "ignore-previous-rules")));
    serde_json::Value::from(rules).to_string()
}

/// Settings that only WebKit's private interface has.
fn lock(preferences: &WKPreferences) -> Result<(), String> {
    // SAFETY: each message is only sent if the object answers to it, with the types that WebKit declares.
    unsafe {
        if !preferences.respondsToSelector(sel!(_setPeerConnectionEnabled:)) {
            return Err(UNSAFE.into());
        }
        let _: () = msg_send![preferences, _setPeerConnectionEnabled: false];
        let class: &AnyClass = class!(WKPreferences);
        if class.class_method(sel!(_features)).is_some()
            && preferences.respondsToSelector(sel!(_setEnabled:forFeature:))
        {
            let features: Retained<NSArray<NSObject>> = msg_send![class, _features];
            for feature in features {
                let key: Retained<NSString> = msg_send![&*feature, key];
                if FEATURES_OFF.contains(&key.to_string().as_str()) {
                    let _: () = msg_send![preferences, _setEnabled: false, forFeature: &*feature];
                }
            }
        }
    }
    Ok(())
}

/// The process that runs the page, if WebKit tells.
fn process(view: &WKWebView) -> Option<c_int> {
    // SAFETY: as in `lock`.
    let id: c_int = unsafe {
        if !view.respondsToSelector(sel!(_webProcessIdentifier)) {
            return None;
        }
        msg_send![view, _webProcessIdentifier]
    };
    (id > 0).then_some(id)
}

fn memory(process: c_int) -> u64 {
    // SAFETY: the buffer has the type for this flavor.
    unsafe {
        let mut usage: libc::rusage_info_v0 = std::mem::zeroed();
        let done = libc::proc_pid_rusage(process, libc::RUSAGE_INFO_V0, (&raw mut usage).cast());
        if done == 0 {
            usage.ri_phys_footprint
        } else {
            0
        }
    }
}

struct Rules {
    address: String,
    session: Arc<Session>,
    owner: Weak<Preview>,
}

define_class!(
    // SAFETY: NSObject has no requirements for subclasses.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "NovaPreviewGuard"]
    #[ivars = Rules]
    /// Refuses what a preview must not do. Dialogs, new windows, file choosers and logins need a method here, so there
    /// are none.
    struct Guard;

    // SAFETY: NSObjectProtocol has no requirements.
    unsafe impl NSObjectProtocol for Guard {}

    // SAFETY: the signatures are those of the protocol.
    unsafe impl WKNavigationDelegate for Guard {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide(
            &self,
            _view: &WKWebView,
            action: &WKNavigationAction,
            answer: &DynBlock<dyn Fn(WKNavigationActionPolicy)>,
        ) {
            // SAFETY: these only read.
            let (target, download) = unsafe { (action.request().URL(), action.shouldPerformDownload()) };
            let target = target.and_then(|url| url.absoluteString()).map(|url| url.to_string()).unwrap_or_default();
            let fine = !download && (target.starts_with(&self.ivars().address) || target == "about:blank");
            answer.call((if fine { WKNavigationActionPolicy::Allow } else { WKNavigationActionPolicy::Cancel },));
        }

        #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
        fn decide_response(
            &self,
            _view: &WKWebView,
            response: &WKNavigationResponse,
            answer: &DynBlock<dyn Fn(WKNavigationResponsePolicy)>,
        ) {
            // SAFETY: this only reads. What cannot be shown would become a download.
            let fine = unsafe { response.canShowMIMEType() };
            answer.call((if fine { WKNavigationResponsePolicy::Allow } else { WKNavigationResponsePolicy::Cancel },));
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn ended(&self, _view: &WKWebView) {
            if let Some(owner) = self.ivars().owner.upgrade() {
                owner.say_later(SILENT);
            }
        }
    }

    // SAFETY: the signature is that of the protocol.
    unsafe impl WKUIDelegate for Guard {
        #[unsafe(method(webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:))]
        fn capture(
            &self,
            _view: &WKWebView,
            _origin: &WKSecurityOrigin,
            _frame: &WKFrameInfo,
            kind: WKMediaCaptureType,
            answer: &DynBlock<dyn Fn(WKPermissionDecision)>,
        ) {
            let session = &self.ivars().session;
            let (sound, sight) = (session.allows(Access::Microphone), session.allows(Access::Camera));
            let fine = match kind {
                WKMediaCaptureType::Camera => sight,
                WKMediaCaptureType::Microphone => sound,
                WKMediaCaptureType::CameraAndMicrophone => sound && sight,
                _ => false,
            };
            answer.call((if fine { WKPermissionDecision::Grant } else { WKPermissionDecision::Deny },));
        }
    }

    /// WebKit asks this through its private interface, and refuses without it.
    impl Guard {
        #[unsafe(method(_webViewDidRequestPointerLock:completionHandler:))]
        fn capture_pointer(&self, _view: &WKWebView, answer: &DynBlock<dyn Fn(Bool)>) {
            answer.call((Bool::new(self.ivars().session.allows(Access::Pointer)),));
        }
    }
);

define_class!(
    // SAFETY: the overridden method keeps what WKWebView promises.
    #[unsafe(super(WKWebView))]
    #[name = "NovaPreviewPage"]
    #[ivars = ()]
    struct PageView;

    impl PageView {
        /// WebKit's menu can search the web and share. Handlers of the user keep the web inspector.
        #[unsafe(method(willOpenMenu:withEvent:))]
        fn will_open(&self, menu: &NSMenu, _event: &NSEvent) {
            // SAFETY: this only reads.
            let inspects = unsafe { self.isInspectable() };
            for item in menu.itemArray() {
                let name = item.identifier().map(|name| name.to_string());
                if !(inspects && name.as_deref() == Some("WKMenuItemIdentifierInspectElement")) {
                    menu.removeItem(&item);
                }
            }
        }
    }
);

/// One loaded page. The next load starts from nothing.
struct Page {
    view: Retained<PageView>,
    _guard: Retained<Guard>,
    /// Checks that the page has not answered yet.
    silent: Rc<Cell<u32>>,
}

impl Page {
    /// The inspector can hold a page for as long as its user likes.
    fn is_inspected(&self) -> bool {
        // SAFETY: as in `lock`.
        unsafe { self.view.respondsToSelector(sel!(_isBeingInspected)) && msg_send![&*self.view, _isBeingInspected] }
    }
}

pub struct Preview {
    /// The rest of the window, with the preview at its right.
    pub split: Retained<NSSplitView>,
    /// How narrow the page beside it can get.
    content: Retained<NSLayoutConstraint>,
    panel: Retained<Area>,
    title: Retained<NSTextField>,
    status: Retained<NSTextField>,
    options: OnceCell<Retained<Push>>,
    place: Retained<Area>,
    gate: OnceCell<Gate>,
    /// Compiled from [`rules`] with the first preview, in a folder of its own.
    filter: RefCell<Option<Retained<WKContentRuleList>>>,
    folder: OnceCell<tempfile::TempDir>,
    page: RefCell<Option<Page>>,
    /// Counts loads, so that what arrives too late is dropped.
    load: Cell<u64>,
    watch: Timer,
    later: Timer,
    note: RefCell<Option<String>>,
    profile: OnceCell<PathBuf>,
    width: Cell<i32>,
    grown: Cell<Option<Grown>>,
    me: Weak<Preview>,
}

impl Preview {
    /// Put `root` beside room for a preview. The constraint is the least width of the page in it.
    pub fn new(root: &NSView, content: Retained<NSLayoutConstraint>) -> Rc<Preview> {
        let panel = Area::new(Some(0xffffff), None);
        let head = Area::new(Some(PAGE), None);
        let (title, status) = (label("", TEXT, INK), label("", SMALL, MUTED));
        title.setFont(Some(&NSFont::boldSystemFontOfSize(TEXT)));
        let names = column(1.);
        add_wide(&names, &title);
        add_wide(&names, &status);
        names.setHuggingPriority_forOrientation(1., NSLayoutConstraintOrientation::Horizontal);
        let bar = line(4.);
        bar.setAlignment(NSLayoutAttribute::Top);
        bar.addArrangedSubview(&names);
        inside(&head, &bar, [9., 12., 8., 12.]);
        let rule = Area::new(Some(LINE), None);
        height(&rule, 1.);
        let place = Area::new(Some(0xffffff), None);
        let all = column(0.);
        for view in [&head, &rule, &place] {
            add_wide(&all, view);
        }
        height(&head, 52.);
        inside(&panel, &all, [0.; 4]);
        let least = panel.widthAnchor().constraintGreaterThanOrEqualToConstant(crate::layout::PREVIEW_NARROWEST.into());
        least.setActive(true);
        let split = split(true, [root, &panel]);
        // The page takes the room when the window grows.
        split.setHoldingPriority_forSubviewAtIndex(260., 1);
        panel.setHidden(true);
        let preview = Rc::new_cyclic(|me| Preview {
            split,
            content,
            panel,
            title,
            status,
            options: OnceCell::new(),
            place,
            gate: OnceCell::new(),
            filter: RefCell::default(),
            folder: OnceCell::new(),
            page: RefCell::default(),
            load: Cell::new(0),
            watch: Timer::default(),
            later: Timer::default(),
            note: RefCell::default(),
            profile: OnceCell::new(),
            width: Cell::new(crate::layout::PREVIEW),
            grown: Cell::new(None),
            me: me.clone(),
        });
        let push = |text: &str, name: &str, act: fn(&Preview)| {
            let me = preview.me.clone();
            let button = Push::new(text, false, move || {
                if let Some(this) = me.upgrade() {
                    act(&this);
                }
            });
            button.setToolTip(Some(&ns(name)));
            button.setAccessibilityLabel(Some(&ns(name)));
            bar.addArrangedSubview(&button);
            button
        };
        let _ = preview.options.set(push("⋯", "Preview options", Preview::menu));
        push("×", "Close preview", Preview::close);
        preview
    }

    /// Keep the width between starts.
    pub fn keep(&self, profile: PathBuf) {
        self.width.set(crate::layout::load_preview(&profile));
        let _ = self.profile.set(profile);
    }

    pub fn open(&self, session: Arc<Session>) -> Result<(), String> {
        if self.gate.get().is_none() {
            let gate = Gate::new().map_err(|e| e.to_string())?;
            // Say what is missing before anything moves.
            proxy(&port(&gate))?;
            let _ = self.gate.set(gate);
        }
        set_text(&self.title, session.title());
        self.title.setToolTip(Some(&ns(session.title())));
        self.make_room();
        self.start(session);
        Ok(())
    }

    /// Show the panel. The window grows by its width if the screen has room, so that the page stays as it is.
    fn make_room(&self) {
        if !self.panel.isHidden() {
            return;
        }
        let wanted = self.width.get();
        self.content.setConstant(crate::layout::SQUEEZED.into());
        if let Some(window) = self.split.window() {
            let full = window.styleMask().contains(NSWindowStyleMask::FullScreen);
            if let Some(area) = window.screen().filter(|_| !full).map(|screen| screen.visibleFrame()) {
                let mut frame = window.frame();
                let whole = |n: f64| n.round() as i32;
                let more = whole(area.size.width - frame.size.width).clamp(0, wanted);
                if more > 0 {
                    let from = whole(frame.origin.x);
                    frame.size.width += f64::from(more);
                    let right = area.origin.x + area.size.width - frame.size.width;
                    frame.origin.x = frame.origin.x.min(right).max(area.origin.x);
                    let (width, to) = (whole(frame.size.width), whole(frame.origin.x));
                    self.grown.set(Some(Grown { more, width, from, to }));
                    window.setFrame_display(frame, true);
                }
            }
            self.panel.setHidden(false);
            window.layoutIfNeeded();
        }
        self.panel.setHidden(false);
        let room = self.split.bounds().size.width - self.split.dividerThickness();
        self.split.setPosition_ofDividerAtIndex(room - f64::from(wanted), 0);
    }

    pub fn close(&self) {
        if self.panel.isHidden() {
            return;
        }
        self.unload();
        if let Some(gate) = self.gate.get() {
            gate.close();
        }
        let width = self.panel.frame().size.width.round() as i32;
        if self.width.replace(width) != width {
            if let Some(profile) = self.profile.get() {
                crate::layout::save_preview(profile, width);
            }
        }
        self.panel.setHidden(true);
        let (grown, window) = (self.grown.take(), self.split.window());
        let full = |w: &NSWindow| w.styleMask().contains(NSWindowStyleMask::FullScreen);
        if let Some((grown, window)) = grown.zip(window).filter(|(_, window)| !full(window)) {
            let mut frame = window.frame();
            if let Some((left, width)) = grown.back(frame.origin.x.round() as i32, frame.size.width.round() as i32) {
                (frame.origin.x, frame.size.width) = (left.into(), width.into());
                window.setFrame_display(frame, true);
            }
        }
        self.content.setConstant(crate::layout::CONTENT.into());
    }

    fn unload(&self) {
        self.load.set(self.load.get() + 1);
        self.watch.stop();
        self.later.stop();
        self.note.take();
        if let Some(page) = self.page.take() {
            // SAFETY: the view is alive. Its process ends at once, even if a script keeps it busy.
            unsafe {
                page.view.setNavigationDelegate(None);
                page.view.setUIDelegate(None);
                page.view.stopLoading();
                if let Some(id) = process(&page.view) {
                    libc::kill(id, libc::SIGKILL);
                }
            }
        }
        for view in self.place.subviews() {
            view.removeFromSuperview();
        }
    }

    /// Say something in place of the page.
    fn say(&self, text: &str) {
        self.unload();
        let note = paragraph(text, 240., MUTED);
        self.place.addSubview(&note);
        note.setTranslatesAutoresizingMaskIntoConstraints(false);
        let place = &self.place;
        note.topAnchor().constraintEqualToAnchor_constant(&place.topAnchor(), 16.).setActive(true);
        note.leadingAnchor().constraintEqualToAnchor_constant(&place.leadingAnchor(), 16.).setActive(true);
        note.trailingAnchor().constraintEqualToAnchor_constant(&place.trailingAnchor(), -16.).setActive(true);
        self.note.replace(Some(text.into()));
    }

    /// The same, once the web view is done reporting. It must not go away before.
    fn say_later(&self, text: &'static str) {
        let me = self.me.clone();
        self.later.set(0., false, move || {
            if let Some(this) = me.upgrade() {
                this.say(text);
            }
        });
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.gate.get().and_then(Gate::session)
    }

    fn menu(&self) {
        let (Some(session), Some(button)) = (self.session(), self.options.get()) else { return };
        let menu = menu("");
        // WebKit has no MIDI.
        for access in Access::ALL.into_iter().filter(|access| *access != Access::Midi) {
            let (me, own) = (self.me.clone(), session.clone());
            let item = item(access.label(), move || {
                own.toggle(access);
                if let Some(this) = me.upgrade() {
                    this.reload();
                }
            });
            item.setState(if session.allows(access) { NSControlStateValueOn } else { NSControlStateValueOff });
            menu.addItem(&item);
        }
        menu.addItem(&NSMenuItem::separatorItem(main()));
        let me = self.me.clone();
        menu.addItem(&item("Reload", move || {
            if let Some(this) = me.upgrade() {
                this.reload();
            }
        }));
        drop_menu(&menu, button);
    }

    fn reload(&self) {
        if let Some(session) = self.session() {
            self.start(session);
        }
    }

    /// Load the page in a new web view, which shares nothing with the last.
    fn start(&self, session: Arc<Session>) {
        self.unload();
        let Some(gate) = self.gate.get() else { return };
        let address = gate.open(session.clone());
        set_text(&self.status, &session.status());
        let filter = self.filter.borrow().clone();
        if let Some(filter) = filter {
            return self.show(&session, &address, &filter);
        }
        // SAFETY: a file address is a valid place for the store.
        let store = self.folder().and_then(|folder| unsafe {
            WKContentRuleListStore::storeWithURL(Some(&NSURL::fileURLWithPath(&ns(&folder))), main())
        });
        let Some(store) = store else { return self.say(UNSAFE) };
        let (me, load) = (self.me.clone(), self.load.get());
        let done = RcBlock::new(move |filter: *mut WKContentRuleList, _: *mut NSError| {
            let Some(this) = me.upgrade().filter(|this| this.load.get() == load) else { return };
            // SAFETY: the list is valid for this call, or missing after an error.
            match unsafe { Retained::retain(filter) } {
                Some(filter) => {
                    this.filter.replace(Some(filter.clone()));
                    this.show(&session, &address, &filter);
                }
                // No page without them.
                None => this.say(UNSAFE),
            }
        });
        // SAFETY: WebKit calls the block once, on the main thread.
        unsafe {
            store.compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(
                Some(&ns("nova")),
                Some(&ns(&rules(&port(gate)))),
                Some(&done),
            )
        };
    }

    fn folder(&self) -> Option<String> {
        if self.folder.get().is_none() {
            let _ = self.folder.set(tempfile::tempdir().ok()?);
        }
        Some(self.folder.get()?.path().to_string_lossy().into_owned())
    }

    fn show(&self, session: &Arc<Session>, address: &str, filter: &WKContentRuleList) {
        match self.make(session, address, filter) {
            Ok(page) => {
                inside(&self.place, &page.view, [0.; 4]);
                self.page.replace(Some(page));
                let me = self.me.clone();
                self.watch.set(1., true, move || {
                    if let Some(this) = me.upgrade() {
                        this.look();
                    }
                });
            }
            Err(error) => self.say(&error),
        }
    }

    fn make(&self, session: &Arc<Session>, address: &str, filter: &WKContentRuleList) -> Result<Page, String> {
        let gate = self.gate.get().ok_or("The preview is closed.")?;
        let own = !session.is_built_in();
        // SAFETY: WebKit is used on the main thread, with new objects and valid values.
        unsafe {
            let preferences = WKPreferences::new(main());
            preferences.setJavaScriptCanOpenWindowsAutomatically(false);
            // It would ask Apple or Google about addresses.
            preferences.setFraudulentWebsiteWarningEnabled(false);
            preferences.setElementFullscreenEnabled(session.allows(Access::FullScreen));
            lock(&preferences)?;
            // Nothing is kept, and whatever a page asks for ends at the gate.
            let store = WKWebsiteDataStore::nonPersistentDataStore(main());
            if !store.respondsToSelector(sel!(setProxyConfigurations:)) {
                return Err(TOO_OLD.into());
            }
            let proxies = NSArray::from_retained_slice(&[proxy(&port(gate))?]);
            let _: () = msg_send![&*store, setProxyConfigurations: &*proxies];
            let scripts = WKUserContentController::new(main());
            scripts.addContentRuleList(filter);
            for source in [REMOVED, NO_GAMEPAD].iter().take(if session.allows(Access::Gamepad) { 1 } else { 2 }) {
                scripts.addUserScript(&WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
                    WKUserScript::alloc(main()),
                    &ns(source),
                    WKUserScriptInjectionTime::AtDocumentStart,
                    false,
                ));
            }
            let configuration = WKWebViewConfiguration::new(main());
            configuration.setPreferences(&preferences);
            configuration.setWebsiteDataStore(&store);
            configuration.setUserContentController(&scripts);
            configuration.setMediaTypesRequiringUserActionForPlayback(WKAudiovisualMediaTypes::None);
            configuration.setAllowsAirPlayForMediaPlayback(false);
            configuration.setUpgradeKnownHostsToHTTPS(false);
            let view = PageView::alloc(main()).set_ivars(());
            let view: Retained<PageView> =
                msg_send![super(view), initWithFrame: rect(0., 0., 400., 400.), configuration: &*configuration];
            view.setAllowsBackForwardNavigationGestures(false);
            view.setAllowsLinkPreview(false);
            view.setInspectable(own);
            let rules = Rules { address: address.into(), session: session.clone(), owner: self.me.clone() };
            let guard = Guard::alloc(main()).set_ivars(rules);
            let guard: Retained<Guard> = msg_send![super(guard), init];
            view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*guard)));
            view.setUIDelegate(Some(ProtocolObject::from_ref(&*guard)));
            let url = NSURL::URLWithString(&ns(address)).ok_or("The preview has no address.")?;
            view.loadRequest(&NSURLRequest::requestWithURL(&url));
            Ok(Page { view, _guard: guard, silent: Rc::default() })
        }
    }

    /// Each second, renew the status and see whether the page still answers.
    fn look(&self) {
        if let Some(session) = self.session() {
            set_text(&self.status, &session.status());
        }
        let (silent, used) = {
            let page = self.page.borrow();
            let Some(page) = &*page else { return };
            page.silent.set(page.silent.get() + 1);
            if page.silent.get() == 1 {
                let silent = page.silent.clone();
                let answered = RcBlock::new(move |_: *mut AnyObject, _: *mut NSError| silent.set(0));
                // SAFETY: WebKit calls the block once, on the main thread.
                unsafe { page.view.evaluateJavaScript_completionHandler(&ns("0"), Some(&answered)) };
            }
            if page.is_inspected() {
                page.silent.set(1);
            }
            (page.silent.get(), process(&page.view).map_or(0, memory))
        };
        if silent > PATIENCE {
            self.say(SILENT);
        } else if used > MEMORY {
            self.say(OUT_OF_MEMORY);
        }
    }
}

fn port(gate: &Gate) -> String {
    gate.proxy().rsplit(':').next().unwrap_or_default().to_owned()
}

/// AppKit only works on the main thread, which belongs to the test runner. So the test starts this program again, and
/// that copy runs the check before the runner begins.
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const ALONE: &str = "NOVA_CHECK_PREVIEWS";

    #[test]
    #[ignore = "opens a window, and needs macOS 14"]
    fn pages_are_locked_in_and_runaways_end() {
        let own = std::env::current_exe().unwrap();
        assert!(std::process::Command::new(own).env(ALONE, "1").status().unwrap().success());
    }

    #[used]
    #[link_section = "__DATA,__mod_init_func"]
    static START: extern "C" fn() = {
        extern "C" fn start() {
            if std::env::var_os(ALONE).is_some() {
                let result = std::panic::catch_unwind(check);
                std::process::exit(if result.is_ok() { 0 } else { 1 });
            }
        }
        start
    };

    fn check() {
        let app = NSApplication::sharedApplication(main());
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.finishLaunching();
        // SAFETY: a new window, which is not freed when it closes.
        let window = unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(main()),
                rect(0., 0., 1000., 600.),
                NSWindowStyleMask::Titled | NSWindowStyleMask::Resizable,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window
        };
        let root = Area::new(None, None);
        let least = root.widthAnchor().constraintGreaterThanOrEqualToConstant(crate::layout::CONTENT.into());
        least.setActive(true);
        let preview = Preview::new(&root, least);
        let back = Area::new(None, None);
        inside(&back, &preview.split, [0.; 4]);
        window.setContentView(Some(&back));
        window.orderFront(None);
        let wait = |time: Duration| {
            let end = Instant::now() + time;
            while Instant::now() < end {
                pump(|_| true);
            }
        };
        crate::preview::tests::pages_are_locked_in(&|session| preview.open(session).unwrap(), &wait);
        let said = || preview.note.borrow().clone();
        crate::preview::tests::runaways_end(&|session| preview.open(session).unwrap(), &wait, &said);
        let width = window.frame().size.width;
        preview.close();
        assert!(window.frame().size.width < width, "the window keeps the room of the preview");
    }
}
