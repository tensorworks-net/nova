//! Every step must leave the same pixels as repainting the whole window.
use super::*;
use crate::detail::{Detail, Files, Tab, Tree};
use nova_core::{IndexKeys, Nova, Secret};

struct Bench {
    hwnd: HWND,
    failures: Vec<String>,
}

fn with_ui<T>(run: impl FnOnce(&Win) -> T) -> T {
    APP.with(|app| run(app.get().unwrap()))
}

unsafe fn pump(time: Duration) {
    let end = Instant::now() + time;
    let mut msg = MSG::default();
    loop {
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if Instant::now() >= end {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

unsafe fn press_tab(ui: &Win, tab: usize) {
    let mut r = RECT::default();
    SendMessageW(ui.pane.tabs, TCM_GETITEMRECT, tab, &mut r as *mut _ as isize);
    let point = (((r.top + r.bottom) / 2) << 16) | ((r.left + r.right) / 2);
    SendMessageW(ui.pane.tabs, WM_LBUTTONDOWN, MK_LBUTTON as usize, point as isize);
}

impl Bench {
    unsafe fn new() -> Self {
        Self::with_bus(Bus(Arc::new(|_| {})))
    }

    unsafe fn window(class: PCWSTR, ex: WINDOW_EX_STYLE, width: i32, height: i32) -> Self {
        BufferedPaintInit();
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES | ICC_BAR_CLASSES,
        });
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | ex,
            class,
            w!(""),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            width,
            height,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        assert!(!hwnd.is_null());
        // Windows skips drawing outside the screen, so keep it there but see-through.
        SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
        Self { hwnd, failures: vec![] }
    }

    unsafe fn with_bus(bus: Bus) -> Self {
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            hInstance: GetModuleHandleW(null()),
            lpszClassName: w!("NovaPaintTest"),
            lpfnWndProc: Some(window_proc),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let bench = Self::window(class.lpszClassName, WS_EX_CONTROLPARENT, 1100, 700);
        APP.with(|app| {
            app.get_or_init(|| Win::new(bench.hwnd, bus, null_mut()));
        });
        ShowWindow(bench.hwnd, SW_SHOWNOACTIVATE);
        with_ui(|ui| ui.layout(true));
        bench
    }

    unsafe fn form(width: i32, height: i32) -> Self {
        register_form();
        Self::window(w!("NovaForm"), 0, width, height)
    }

    unsafe fn check_scroll(&mut self, list: HWND, name: &str) {
        self.check(&format!("{name} before scrolling"));
        for dx in [197, -113] {
            let before = GetScrollPos(list, SB_HORZ);
            SendMessageW(list, LVM_SCROLL, dx as usize, 0);
            assert_eq!(GetScrollPos(list, SB_HORZ), before + dx, "{name} did not scroll");
            self.check(&format!("{name} scroll {dx}"));
        }
    }

    /// What is on screen now, children included.
    unsafe fn pixels(&self) -> (i32, i32, Vec<u32>) {
        let mut r = RECT::default();
        GetClientRect(self.hwnd, &mut r);
        let source = GetDCEx(self.hwnd, null_mut(), DCX_CACHE);
        let dc = CreateCompatibleDC(source);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: r.right,
                biHeight: -r.bottom,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let old = SelectObject(dc, bitmap);
        BitBlt(dc, 0, 0, r.right, r.bottom, source, 0, 0, SRCCOPY);
        GdiFlush();
        let data = std::slice::from_raw_parts(bits as *const u32, (r.right * r.bottom) as usize);
        let data = data.iter().map(|p| p & 0xff_ffff).collect();
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(self.hwnd, source);
        (r.right, r.bottom, data)
    }

    unsafe fn check(&mut self, step: &str) {
        // Let button fades finish.
        pump(Duration::from_millis(30));
        let (w, h, mut shown) = self.pixels();
        for _ in 0..20 {
            pump(Duration::from_millis(40));
            let next = self.pixels().2;
            let last = std::mem::replace(&mut shown, next);
            if last == shown {
                break;
            }
        }
        RedrawWindow(
            self.hwnd,
            null(),
            null_mut(),
            RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
        pump(Duration::from_millis(30));
        let (_, _, fresh) = self.pixels();
        assert!(fresh.iter().any(|p| *p != fresh[0]), "{step} drew nothing");
        let mut area: Option<RECT> = None;
        let mut count = 0;
        for (i, (a, b)) in shown.iter().zip(&fresh).enumerate() {
            if a != b {
                let (x, y) = (i as i32 % w, i as i32 / w);
                let r = area.get_or_insert(RECT { left: x, top: y, right: x, bottom: y });
                *r = RECT { left: r.left.min(x), top: r.top.min(y), right: r.right.max(x), bottom: r.bottom.max(y) };
                count += 1;
            }
        }
        if let Some(r) = area {
            self.failures.push(format!("{step}: {count} pixels in {},{} to {},{}", r.left, r.top, r.right, r.bottom));
        }
        if let Some(dir) = std::env::var_os("NOVA_PAINT_DUMP") {
            for (kind, data) in [("shown", &shown), ("fresh", &fresh)] {
                let bytes: Vec<u8> = data.iter().flat_map(|p| p.to_le_bytes()).collect();
                let name = format!("{}-{kind}-{w}x{h}.bgra", step.replace(' ', "_"));
                std::fs::write(PathBuf::from(&dir).join(name), bytes).unwrap();
            }
        }
    }
}

struct Samples {
    _dir: tempfile::TempDir,
    node: Arc<Nova>,
    many: Page,
    few: Page,
}

fn samples() -> Samples {
    let dir = tempfile::tempdir().unwrap();
    let node = Arc::new(Nova::open(dir.path().join("node")).unwrap());
    let folder = dir.path().join("Album");
    for name in ["Disc 1", "Disc 2"] {
        std::fs::create_dir_all(folder.join(name)).unwrap();
        for i in 0..40 {
            std::fs::write(folder.join(name).join(format!("{i:02}.flac")), vec![1; 1000 + i]).unwrap();
        }
    }
    let mut files = vec![folder];
    for i in 0..70 {
        let path = dir.path().join(format!("file {i:02}.txt"));
        std::fs::write(&path, format!("{i}")).unwrap();
        files.push(path);
    }
    let many = node.create_index("Many").unwrap().id;
    let fields = serde_json::json!({"genre": "Ambient", "note": "long ".repeat(60), "rating": 8});
    node.add_files(&many, &files, fields.as_object().unwrap()).unwrap();
    let few = node
        .create_private_index("Few", &IndexKeys { peering: Some(Secret::generate()), encryption: None })
        .unwrap()
        .id;
    node.add_files(&few, &files[..3], &Default::default()).unwrap();
    node.set_downloads_dir(Some(&dir.path().join("out"))).unwrap();
    let hit = node.search(Some(&many), "file", 1, 0).unwrap().hits.remove(0);
    node.download(&hit, &[], None, |_| {}).unwrap();
    Samples { _dir: dir, node, many: Page::Index(many), few: Page::Index(few) }
}

impl Samples {
    fn load(&self, page: &Page) -> Screen {
        Screen::load(&self.node, Location { page: page.clone(), ..Default::default() }, None).unwrap()
    }
    fn detail(&self, screen: &Screen, row: usize) -> Shared {
        let shown = &screen.rows[row];
        let hit = shown.file.clone().or_else(|| shown.entry.clone()).unwrap();
        let files = if hit.file.is_folder() {
            let files = self.node.folder_files(&hit).unwrap();
            let saved = vec![None; files.len()];
            Files::Tree(Box::new(Tree::new(hit.file.name.clone(), files, saved)))
        } else {
            Files::None
        };
        let fields = Detail::entry_fields(&hit, shown.unpublished.as_deref(), screen.catalog.index_id(&hit.index_id));
        let mut detail = Detail::new(row as u64, Some(hit), fields, files);
        detail.follow(shown);
        detail.transfers = screen.location.page == Page::Transfers;
        Shared::new(detail.into())
    }
}

#[test]
fn every_step_paints_what_a_full_repaint_would() {
    let s = samples();
    let mut many = s.load(&s.many);
    let few = s.load(&s.few);
    let folder = many.rows.iter().position(|r| r.file.as_ref().unwrap().file.is_folder()).unwrap();
    let file = usize::from(folder == 0);
    unsafe {
        let mut b = Bench::new();
        b.check("blank");
        let draw = |screen: &Screen| with_ui(|ui| ui.draw(screen));
        let pick = |row: Option<usize>, detail: Option<&Shared>| {
            with_ui(|ui| {
                ui.select(row);
                ui.selection_current(row);
                ui.detail(detail);
            })
        };
        for (name, page) in [
            ("library", &Page::Library),
            ("private index", &s.few),
            ("peers", &Page::Peers),
            ("transfers", &Page::Transfers),
            ("index", &s.many),
        ] {
            draw(&s.load(page));
            b.check(name);
        }

        pick(Some(file), Some(&s.detail(&many, file)));
        b.check("select file");
        let album = s.detail(&many, folder);
        pick(Some(folder), Some(&album));
        b.check("select folder");
        with_ui(|ui| {
            let node = ui.pane.rows.borrow()[2] as usize;
            album.borrow_mut().tree_mut().unwrap().open(node, true);
            ui.show_detail(Some(album.clone()));
            SendMessageW(ui.pane.tree, LVM_SCROLL, 0, 5000);
        });
        b.check("open and scroll tree");
        // Suppress the layered test window's automatic full redraw so a missed
        // child invalidation cannot be hidden by the desktop.
        let flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE | SWP_NOREDRAW;
        for height in [780, 640, 700] {
            SetWindowPos(b.hwnd, null_mut(), 0, 0, 1100, height, flags);
            b.check(&format!("scrolled tree at height {height}"));
        }
        with_ui(|ui| {
            let node = ui.pane.rows.borrow()[2] as usize;
            album.borrow_mut().tree_mut().unwrap().open(node, false);
            SetWindowTextW(ui.pane.filter, w!("Disc 1"));
            ui.filter_tree();
        });
        b.check("filter tree");
        with_ui(|ui| press_tab(ui, Tab::Details as usize));
        assert_eq!(with_ui(|ui| ui.pane.tab()), Some(Tab::Details));
        b.check("details tab");
        with_ui(|ui| press_tab(ui, Tab::Metadata as usize));
        assert!(with_ui(|ui| IsWindowVisible(ui.pane.fields)) != 0);
        b.check("metadata tab");
        with_ui(|ui| select_in(ui.pane.fields, Some(1)));
        b.check("select metadata");
        with_ui(|ui| press_tab(ui, Tab::Peers as usize));
        assert!(with_ui(|ui| IsWindowVisible(ui.pane.peers)) != 0);
        b.check("peers tab without peers");
        let cells = ["192.168.1.20:4100", "Nova", "5f1c5f1c5f1c5f1c…", "3.0 MiB/s", "0 B/s"].map(String::from);
        album.borrow_mut().peers = vec![crate::detail::ActivePeer { cells, copy: "5f1c".into() }];
        with_ui(|ui| ui.refresh_download());
        b.check("a peer in the peers tab");
        with_ui(|ui| select_in(ui.pane.peers, Some(0)));
        b.check("select a peer");
        album.borrow_mut().peers.clear();
        with_ui(|ui| ui.refresh_download());
        b.check("the last peer left");
        with_ui(|ui| press_tab(ui, Tab::Files as usize));
        assert_eq!(with_ui(|ui| ui.pane.tab()), Some(Tab::Files));
        b.check("files tab");
        with_ui(|ui| {
            ui.grab_divider(ui.pane.top.get());
            for i in 1..20 {
                ui.drag_divider(ui.pane.top.get() - i);
            }
            ReleaseCapture();
        });
        b.check("drag divider");
        with_ui(|ui| {
            let edge = ui.scale.get().px(ui.side());
            ui.grab_side(edge);
            for i in 1..20 {
                ui.drag_side(edge + i, 0);
            }
            ReleaseCapture();
            assert!(ui.side_grab.get().is_none(), "a release ends the drag");
        });
        b.check("drag sidebar");

        for (name, w, h) in [("grow", 1500, 950), ("shrink", 1000, 600), ("restore size", 1100, 700)] {
            SetWindowPos(b.hwnd, null_mut(), 0, 0, w, h, SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE);
            b.check(name);
        }

        many.rows[2].cells[0] = "renamed.txt".into();
        many.rows[3].set_download(Some(1), None, "40%");
        draw(&many);
        b.check("refresh");
        with_ui(|ui| SendMessageW(ui.table, LVM_SCROLL, 0, 5000));
        b.check("scroll");
        let rows = many.rows.clone();
        many.rows = rows.iter().take(4).cloned().collect::<Vec<_>>().into();
        draw(&many);
        b.check("fewer rows");
        let top = with_ui(|ui| SendMessageW(ui.table, LVM_GETTOPINDEX, 0, 0));
        if top != 0 {
            b.failures.push(format!("fewer rows: the list stayed scrolled to {top}"));
        }
        many.rows = rows;
        draw(&many);
        b.check("more rows");

        ShowWindow(b.hwnd, SW_HIDE);
        draw(&few);
        ShowWindow(b.hwnd, SW_SHOWNOACTIVATE);
        b.check("drawn while hidden");
        ShowWindow(b.hwnd, SW_SHOWMINNOACTIVE);
        draw(&many);
        ShowWindow(b.hwnd, SW_SHOWNOACTIVATE);
        b.check("drawn while minimized");

        draw(&s.load(&s.few));
        let mut unlocked = s.load(&s.few);
        let catalog = Arc::get_mut(&mut unlocked.catalog).unwrap();
        catalog.locked.clear();
        draw(&unlocked);
        b.check("unlocked");

        let mut transfers = s.load(&Page::Transfers);
        assert!(transfers.rows[0].chart.is_some());
        draw(&transfers);
        let sent = s.detail(&transfers, 0);
        pick(Some(0), Some(&sent));
        assert_eq!(with_ui(|ui| ui.pane.tab()), Some(Tab::Files));
        b.check("transfer files");
        with_ui(|ui| {
            let row = &mut transfers.rows[0];
            row.cells[PROGRESS] = "50%".into();
            let chart = row.chart.as_ref().unwrap();
            row.chart = Some(Arc::new(nova_core::BlockMap::folder(chart.id(), 2 << 20, 1 << 20)));
            ui.transfer(0, row);
            sent.borrow_mut().follow(row);
            ui.download_changed();
            ui.status_part(0, "Working");
        });
        b.check("transfer progress");
        with_ui(|ui| press_tab(ui, Tab::Details as usize));
        b.check("transfer details");
        with_ui(|ui| press_tab(ui, Tab::Files as usize));
        b.check("back to files");
        let mut publish = s.load(&s.many);
        publish.unchanged = true;
        draw(&publish);
        b.check("nothing to publish");
        let mut peers = s.load(&Page::Peers);
        draw(&peers);
        with_ui(|ui| {
            assert_ne!(IsWindowVisible(ui.table), 0);
            assert_eq!(SendMessageW(ui.table, LVM_GETITEMCOUNT, 0, 0), 0);
        });
        b.check("empty peers table");
        let cells = ["5f1c", "192.168.1.20:4100", "3 ms", "2 s ago", "↓ 1.2 MiB/s   ↑ 0 B/s"].map(String::from);
        peers.rows.push(Row { cells, kind: Kind::Peer, ..Default::default() });
        draw(&peers);
        b.check("peer speeds");
        draw(&many);

        for dpi in [144usize, 96] {
            let r = RECT { left: 0, top: 0, right: 1100 * dpi as i32 / 96, bottom: 700 };
            SendMessageW(b.hwnd, WM_DPICHANGED, dpi | dpi << 16, &r as *const _ as isize);
            b.check(&format!("{dpi} dpi"));
        }
        DestroyWindow(b.hwnd);
        assert!(b.failures.is_empty(), "\n{}", b.failures.join("\n"));
    }
}

thread_local! { static SHOWN: RefCell<(Vec<HWND>, Vec<String>)> = const { RefCell::new((vec![], vec![])) }; }

unsafe fn is_cloaked(hwnd: HWND) -> bool {
    use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    let mut on = 0u32;
    assert_eq!(DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED as u32, (&mut on as *mut u32).cast(), 4), 0);
    on != 0
}

/// Notes who paints, and any paint that is on the screen already.
unsafe extern "system" fn on_screen(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, top: usize) -> LRESULT {
    if matches!(msg, WM_PAINT | WM_NCPAINT | WM_ERASEBKGND) && IsIconic(top as HWND) == 0 {
        SHOWN.with(|shown| {
            let mut shown = shown.borrow_mut();
            if msg == WM_PAINT {
                shown.0.push(h);
            }
            if !is_cloaked(top as HWND) {
                shown.1.push(format!("message {msg:#x} of control {}", GetDlgCtrlID(h)));
            }
        });
    }
    DefSubclassProc(h, msg, w, l)
}

#[test]
fn the_window_is_painted_before_it_is_on_the_screen() {
    let s = samples();
    let many = s.load(&s.many);
    let file = many.rows.iter().position(|r| !r.file.as_ref().unwrap().file.is_folder()).unwrap();
    unsafe {
        let b = Bench::new();
        with_ui(|ui| {
            ui.draw(&many);
            ui.select(Some(file));
            ui.selection_current(Some(file));
            ui.detail(Some(&s.detail(&many, file)));
        });
        pump(Duration::from_millis(100));
        let parts = with_ui(|ui| [b.hwnd, ui.nav, ui.table, ui.search, ui.bar, ui.tools[0], ui.pane.tabs]);
        for h in parts {
            assert_ne!(IsWindowVisible(h), 0, "control {} is not on the page", GetDlgCtrlID(h));
            SetWindowSubclass(h, Some(on_screen), 97, b.hwnd as usize);
        }
        for (name, away, back) in [
            ("hidden", SW_HIDE, SW_SHOWNOACTIVATE),
            ("minimized", SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE),
            ("resized while hidden", SW_HIDE, SW_SHOWNA),
        ] {
            ShowWindow(b.hwnd, away);
            if name.starts_with("resized") {
                SetWindowPos(b.hwnd, null_mut(), 0, 0, 1240, 760, SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE);
            }
            pump(Duration::from_millis(60));
            SHOWN.take();
            let started = Instant::now();
            ShowWindow(b.hwnd, back);
            // No message was handled since, so all of this is what the first frame has.
            let took = started.elapsed();
            let first = b.pixels();
            let (painted, seen) = SHOWN.take();
            assert!(!is_cloaked(b.hwnd), "{name}: the window stayed off the screen");
            assert!(seen.is_empty(), "{name}: painted on the screen: {seen:?}");
            for h in parts {
                let id = GetDlgCtrlID(h);
                assert!(painted.contains(&h), "{name}: control {id} was not painted");
                assert_eq!(GetUpdateRect(h, null_mut(), 0), 0, "{name}: control {id} still has to paint");
            }
            pump(Duration::from_millis(300));
            assert!(first == b.pixels(), "{name}: the page changed after it was shown");
            println!("{name}: back in {took:?}");
        }
        for h in parts {
            RemoveWindowSubclass(h, Some(on_screen), 97);
        }
        DestroyWindow(b.hwnd);
    }
}

thread_local! { static SEEN: RefCell<Vec<(usize, bool)>> = const { RefCell::new(Vec::new()) }; }

unsafe extern "system" fn count(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    let result = DefSubclassProc(h, msg, w, l);
    // A control that returns zero from WM_ERASEBKGND or fills it shows an empty frame first.
    if msg == WM_PAINT || msg == WM_ERASEBKGND {
        SEEN.with(|s| s.borrow_mut().push((h as usize, msg == WM_PAINT)));
    }
    result
}

#[test]
fn a_quick_folder_read_keeps_the_last_frame_until_it_ends() {
    let s = samples();
    let many = s.load(&s.many);
    let folder = many.rows.iter().position(|r| r.file.as_ref().unwrap().file.is_folder()).unwrap();
    unsafe {
        let b = Bench::new();
        with_ui(|ui| {
            ui.draw(&many);
            ui.select(Some(folder));
            ui.selection_current(Some(folder));
            ui.detail(Some(&s.detail(&many, folder)));
            ui.flush();
            pump(Duration::from_millis(350));
            let before = b.pixels().2;
            let next = s.detail(&many, folder);
            let files = std::mem::replace(&mut next.borrow_mut().files, Files::Loading(9));
            ui.detail(Some(&next));
            // Hovering or any other paint may come before the read ends.
            InvalidateRect(ui.pane.tree, null(), 0);
            ui.flush();
            assert!(before == b.pixels().2, "the pane changed before the read was slow");
            assert!(!ui.tree_key(VK_SPACE), "keys must not reach the old folder");
            next.borrow_mut().files = files;
            ui.detail(Some(&next));
            ui.flush();
            assert!(before == b.pixels().2, "an equal folder looks different");

            next.borrow_mut().files = Files::Loading(10);
            ui.detail(Some(&next));
            ui.loading_frame();
            ui.flush();
            assert!(before != b.pixels().2, "a slow read should show that it is loading");
        });
        DestroyWindow(b.hwnd);
    }
}

#[test]
fn transfers_repaint_behind_settings_and_forms_without_consuming_progress() {
    struct Settings;
    impl Pages for Settings {
        fn names(&self) -> &'static [&'static str] {
            &["General"]
        }
        fn hint(&self, _: usize) -> &str {
            ""
        }
        fn fields(&self, _: usize) -> Vec<Field<'_>> {
            vec![Field::Text("Name", "test")]
        }
        fn keep(&mut self, _: usize, _: Vec<String>) {}
        fn press(&mut self, _: &dyn Ui, _: usize, _: &str) {}
        fn check(&mut self, _: &dyn Ui) -> Result<(), usize> {
            Ok(())
        }
    }
    fn progress(done: u64) -> Active {
        Active {
            name: "sample".into(),
            via: "Nova".into(),
            status: "Downloading".into(),
            amount: done,
            total: Some(100),
            percent: Some(Percent::of(done, 100)),
            ..Default::default()
        }
    }
    thread_local! {
        static REPORT: Arc<std::sync::Mutex<Option<Active>>> = Arc::new(std::sync::Mutex::new(None));
        static CHECKS: RefCell<Vec<(String, bool)>> = RefCell::default();
    }
    unsafe extern "system" fn inspect(owner: HWND, _: u32, timer: usize, _: u32) {
        let cell = with_ui(|ui| ui.view.borrow().rows.borrow()[0].cell(2).to_owned());
        let painted = SEEN.take().iter().any(|p| p.1);
        let step = CHECKS.with_borrow_mut(|checks| {
            checks.push((cell, painted));
            checks.len()
        });
        if step == 1 {
            // A second worker update replaces the report without another wake message.
            REPORT.with(|r| *r.lock().unwrap() = Some(progress(60)));
        } else {
            KillTimer(owner, timer);
            PostMessageW(GetWindow(owner, GW_ENABLEDPOPUP), WM_CLOSE, 0, 0);
        }
    }
    let samples = samples();
    let mut screen = samples.load(&Page::Transfers);
    screen.rows = vec![progress(0).row(7, true)].into();
    unsafe {
        register_form();
        let mut b = Bench::new();
        with_ui(|ui| {
            let (tx, rx) = mpsc::channel();
            let inbox = ui.inbox.get_or_init(|| Inbox::new(rx));
            ui.draw(&screen);
            ui.flush();
            assert_ne!(SetWindowSubclass(ui.table, Some(count), 99, 0), 0);
            let report = REPORT.with(Arc::clone);
            *report.lock().unwrap() = Some(progress(20));
            tx.send(Event::Tick).unwrap();
            tx.send(Event::Progress(7, report.clone())).unwrap();
            SEEN.take();
            assert_ne!(SetTimer(ui.hwnd, 90, 360, Some(inspect)), 0);
            assert!(!ui.settings(&mut Settings, 0));
            *report.lock().unwrap() = Some(progress(80));
            SEEN.take();
            assert_ne!(SetTimer(ui.hwnd, 90, 360, Some(inspect)), 0);
            ui.form("Test", "Progress", &[], "OK");
            tx.send(Event::Finished(7, Ok(crate::controller::Outcome::Message("Saved".into())))).unwrap();
            assert_ne!(SetTimer(ui.hwnd, 90, 360, Some(inspect)), 0);
            ui.form("Test", "Finishing", &[], "OK");
            assert_eq!(CHECKS.take(), [20, 60, 80, 100].map(|n| (format!("{n} B / 100 B"), true)));
            assert_eq!(ui.view.borrow().rows.borrow()[0].cell(1), "Complete");
            assert!(matches!(inbox.next(), Some(Event::Tick)));
            let Some(Event::Progress(7, latest)) = inbox.next() else { panic!() };
            assert_eq!(latest.lock().unwrap().as_ref().unwrap().amount, 80);
            assert!(matches!(inbox.next(), Some(Event::Finished(7, Ok(_)))));
            b.check("downloaded");
        });
        DestroyWindow(b.hwnd);
        assert!(b.failures.is_empty(), "{:?}", b.failures);
    }
}

#[test]
fn steady_progress_does_not_hold_back_painting() {
    let s = samples();
    let many = s.load(&s.many);
    unsafe {
        let b = Bench::new();
        let (tx, rx) = mpsc::channel();
        let inbox = Inbox::new(rx);
        with_ui(|ui| {
            ui.draw(&many);
            assert_ne!(SetWindowSubclass(ui.table, Some(count), 99, 0), 0);
            SEEN.take();
            let painted = Cell::new(Instant::now());
            let end = Instant::now() + Duration::from_millis(300);
            let mut msg = MSG::default();
            while Instant::now() < end {
                let _ = tx.send(Event::Progress(1, Default::default()));
                PostMessageW(b.hwnd, WAKE, 0, 0);
                GetMessageW(&mut msg, null_mut(), 0, 0);
                DispatchMessageW(&msg);
                assert!(ui.run_events(&inbox, &painted, |_| {
                    InvalidateRect(ui.table, null(), 0);
                }));
            }
            let paints = SEEN.take().iter().filter(|p| p.1).count();
            // At most one per frame, and never starved.
            assert!((3..=20).contains(&paints), "{paints} paints in 300 ms");
        });
        DestroyWindow(b.hwnd);
    }
}

#[test]
fn a_refresh_only_repaints_what_changed() {
    let s = samples();
    let mut many = s.load(&s.many);
    let folder = many.rows.iter().position(|r| r.file.as_ref().unwrap().file.is_folder()).unwrap();
    unsafe {
        let b = Bench::new();
        with_ui(|ui| {
            ui.draw(&many);
            ui.select(Some(folder));
            ui.selection_current(Some(folder));
            ui.detail(Some(&s.detail(&many, folder)));
            pump(Duration::from_millis(350));
            let controls = [ui.nav, ui.table, ui.search, ui.bar]
                .into_iter()
                .chain(ui.tools)
                .chain(ui.row)
                .chain(ui.pane.windows());
            for h in controls {
                SetWindowSubclass(h, Some(count), 99, 0);
            }
            let painted = || {
                pump(Duration::from_millis(50));
                let mut seen: Vec<_> = SEEN.take().into_iter().map(|p| p.0 as HWND).collect();
                seen.dedup();
                seen
            };
            painted();
            ui.draw(&many);
            assert_eq!(painted(), []);
            many.rows[3].cells[0] = "renamed".into();
            ui.draw(&many);
            assert_eq!(painted(), [ui.table]);
            ui.status_part(0, "Working");
            assert_eq!(painted(), [ui.bar]);
        });
        DestroyWindow(b.hwnd);
    }
}

#[test]
fn a_shield_fills_up_and_only_repaints_itself() {
    let s = samples();
    let few = s.load(&s.few);
    let Page::Index(id) = s.few.clone() else { unreachable!() };
    let shields = |percent, working| Shields::from([(id.clone(), shield::Shield { percent, working })]);
    unsafe {
        let mut b = Bench::new();
        with_ui(|ui| ui.draw(&few));
        let place = with_ui(|ui| {
            let pages = &ui.view.borrow().pages;
            let row = pages.iter().position(|(item, _)| item.page() == Some(&s.few)).unwrap();
            let mut r = RECT::default();
            SendMessageW(ui.nav, LB_GETITEMRECT, row, &mut r as *mut RECT as isize);
            let mut place = shield_place(ui.scale.get(), r);
            MapWindowPoints(ui.nav, b.hwnd, (&mut place as *mut RECT).cast(), 2);
            place
        });
        // How many pixels differ. All have to be where the shield is.
        let changed = |b: &Bench, old: &[u32]| {
            let (w, _, new) = b.pixels();
            let spots = old.iter().zip(&new).enumerate().filter(|(_, (a, b))| a != b).map(|(i, _)| i as i32);
            let spots: Vec<_> = spots.map(|i| POINT { x: i % w, y: i / w }).collect();
            assert!(spots.iter().all(|p| PtInRect(&place, *p) != 0), "outside the shield");
            spots.len()
        };
        b.check("without a shield");
        let bare = b.pixels().2;
        with_ui(|ui| ui.shields(&shields(40, false)));
        b.check("shield at 40");
        let waiting = b.pixels().2;
        assert!(changed(&b, &bare) > 40);
        pump(Duration::from_millis(200));
        assert_eq!(changed(&b, &waiting), 0, "nothing works on it");
        with_ui(|ui| ui.shields(&shields(40, true)));
        if with_ui(|ui| ui.motion.borrow().is_moving()) {
            pump(Duration::from_millis(400));
            assert!(changed(&b, &waiting) > 0);
        }
        with_ui(|ui| ui.shields(&shields(100, false)));
        pump(Duration::from_millis(3000));
        assert_eq!(KillTimer(b.hwnd, SHIELD_TIMER), 0, "a full shield needs no timer");
        b.check("shield at 100");
        assert!(changed(&b, &waiting) > 20);
        with_ui(|ui| ui.shields(&Shields::new()));
        b.check("shield gone");
        assert_eq!(changed(&b, &bare), 0);
        DestroyWindow(b.hwnd);
        assert!(b.failures.is_empty(), "\n{}", b.failures.join("\n"));
    }
}

#[test]
fn switching_pages_while_buttons_fade_leaves_nothing_behind() {
    let s = samples();
    let pages =
        [Page::Library, s.few.clone(), Page::Create, s.many.clone(), Page::Follow, Page::Transfers].map(|p| s.load(&p));
    unsafe {
        let mut b = Bench::new();
        for round in 0..30 {
            let screen = &pages[round % pages.len()];
            with_ui(|ui| {
                // Start a fade on every visible button, as hovering or enabling one does.
                for h in ui.tools {
                    SendMessageW(h, BM_SETSTATE, 1, 0);
                    UpdateWindow(h);
                    SendMessageW(h, BM_SETSTATE, 0, 0);
                    UpdateWindow(h);
                }
            });
            pump(Duration::from_millis(round as u64 * 7 % 60));
            with_ui(|ui| ui.draw(screen));
            b.check(&format!("round {round} {}", screen.title));
        }
        DestroyWindow(b.hwnd);
        assert!(b.failures.is_empty(), "\n{}", b.failures.join("\n"));
    }
}

#[test]
fn sidebar_right_press_highlights_before_the_menu_and_cancels_cleanly() {
    thread_local! { static MENUS: Cell<usize> = const { Cell::new(0) }; }
    unsafe extern "system" fn menus(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
        if msg == WM_CONTEXTMENU {
            MENUS.set(MENUS.get() + 1);
            return 0;
        }
        DefSubclassProc(h, msg, w, l)
    }

    let s = samples();
    let screen = s.load(&s.many);
    unsafe {
        let b = Bench::new();
        SetWindowSubclass(b.hwnd, Some(menus), 1, 0);
        with_ui(|ui| {
            ui.draw(&screen);
            let at = |page: &Page| {
                let row = ui.view.borrow().pages.iter().position(|(item, _)| item.page() == Some(page)).unwrap();
                let mut r = RECT::default();
                SendMessageW(ui.nav, LB_GETITEMRECT, row, &mut r as *mut _ as isize);
                (((r.top + r.bottom) / 2) << 16 | 12) as isize
            };
            let target = at(&s.few);
            let current = SendMessageW(ui.nav, LB_GETCURSEL, 0, 0);
            let background = || {
                let dc = GetDC(ui.nav);
                let color = GetPixel(dc, ui.scale.get().px(5), (target >> 16) as i32);
                ReleaseDC(ui.nav, dc);
                color
            };
            let down = || SendMessageW(ui.nav, WM_RBUTTONDOWN, MK_RBUTTON as usize, target);
            let up = |point| SendMessageW(ui.nav, WM_RBUTTONUP, 0, point);
            down();
            assert_eq!(ui.marked.borrow().as_ref(), Some(&s.few));
            assert_eq!(background(), hex(SELECTED));
            assert_eq!(MENUS.get(), 0);
            up(target);
            assert_eq!(MENUS.get(), 1);
            assert_eq!(background(), LIGHT);
            down();
            up(at(&s.many));
            assert!(ui.marked.borrow().is_none());
            down();
            ReleaseCapture();
            assert!(ui.marked.borrow().is_none());
            up(target);
            assert_eq!(MENUS.get(), 1);
            assert_eq!(SendMessageW(ui.nav, LB_GETCURSEL, 0, 0), current);
        });
        DestroyWindow(b.hwnd);
    }
}

#[test]
fn a_press_selects_before_the_button_is_released() {
    thread_local! { static MENUS: Cell<usize> = const { Cell::new(0) };
        static OPENED: Cell<usize> = const { Cell::new(0) };
    }
    unsafe extern "system" fn menus(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
        if msg == WM_CONTEXTMENU {
            MENUS.set(MENUS.get() + 1);
            return 0;
        }
        if msg == WM_NOTIFY && (*(l as *const NMHDR)).code == NM_DBLCLK {
            OPENED.set(OPENED.get() + 1);
            return 0;
        }
        DefSubclassProc(h, msg, w, l)
    }

    let s = samples();
    let many = s.load(&s.many);
    let (tx, rx) = mpsc::channel();
    unsafe {
        let b = Bench::with_bus(Bus(Arc::new(move |e| {
            let _ = tx.send(e);
        })));
        SetWindowSubclass(b.hwnd, Some(menus), 1, 0);
        with_ui(|ui| {
            ui.draw(&many);
            let at = |row: usize| {
                let mut r = RECT::default();
                SendMessageW(ui.table, LVM_GETITEMRECT, row, &mut r as *mut _ as isize);
                ((((r.top + r.bottom) / 2) << 16) | 300) as isize
            };
            let selected = || {
                let last =
                    rx.try_iter().filter_map(|e| if let Event::Select(row) = e { Some(row) } else { None }).last();
                last.expect("no selection event")
            };
            selected();
            for row in [2, 4] {
                SendMessageW(ui.table, WM_LBUTTONDOWN, MK_LBUTTON as usize, at(row));
                assert_eq!((selected(), ui.selected()), (Some(row), Some(row)));
                SendMessageW(ui.table, WM_LBUTTONUP, 0, at(row));
            }
            SendMessageW(ui.table, WM_RBUTTONDOWN, MK_RBUTTON as usize, at(3));
            assert_eq!((selected(), MENUS.get()), (Some(3), 0));
            SendMessageW(ui.table, WM_RBUTTONUP, 0, at(3));
            assert_eq!(MENUS.get(), 1);
            SendMessageW(ui.table, WM_LBUTTONDOWN, MK_LBUTTON as usize, at(2));
            SendMessageW(ui.table, WM_LBUTTONUP, 0, at(2));
            PostMessageW(ui.table, WM_LBUTTONUP, 0, at(2));
            SendMessageW(ui.table, WM_LBUTTONDBLCLK, MK_LBUTTON as usize, at(2));
            assert_eq!((selected(), OPENED.get()), (Some(2), 1));
        });
        DestroyWindow(b.hwnd);
    }
}

#[test]
fn horizontal_scrolling_paints_history_and_checks_without_hover() {
    use crate::history::{Line, Lines, Mark, View};
    let mut view = View {
        versions: vec![["Version 1".into(), "Today".into(), "20".into(), "a".repeat(64)]],
        lines: Lines::of(
            (0..20)
                .map(|i| Line {
                    fields: (0..8).map(|j| (format!("Field {j}"), format!("Value {i} / {j}"))).collect(),
                    ..Line::new([Mark::Added, Mark::Changed, Mark::Removed][i % 3], format!("Track {i}"), "Change")
                })
                .collect(),
            None,
        ),
        ..Default::default()
    };
    view.add_columns();
    unsafe {
        let mut b = Bench::form(620, history::HEIGHT);
        let s = Scale(96);
        let fonts = Fonts::new(s);
        let panel = history::add(b.hwnd, s, fonts.normal, 10, (0, 0, 620), &view);
        let list = GetDlgItem(panel, history::LINES as i32);
        select_in(list, Some(2));
        ShowWindow(b.hwnd, SW_SHOWNOACTIVATE);
        b.check_scroll(list, "history changes");
        for dir in [SB_PAGERIGHT, SB_PAGELEFT] {
            SendMessageW(list, WM_HSCROLL, dir as usize, 0);
            b.check(&format!("history scrollbar {dir}"));
        }
        DestroyWindow(panel);

        let grid = crate::controller::Grid::new(
            &[("Name", 520), ("Public key", 400)],
            [["Owner".into(), "a".repeat(64)], ["Writer".into(), "b".repeat(64)]],
        );
        let fields = [Field::Checks("Allowed keys", &grid, &[true, false])];
        let list = add_fields(b.hwnd, s, fonts.form(), &fields, (0, 0, 620), &mut vec![])[0];
        b.check_scroll(list, "checks");
        DestroyWindow(b.hwnd);
        assert!(b.failures.is_empty(), "\n{}", b.failures.join("\n"));
    }
}

#[test]
fn horizontal_scrolling_paints_the_main_list_and_panes() {
    let s = samples();
    let many = s.load(&s.many);
    let folder = many.rows.iter().position(|r| r.file.as_ref().unwrap().file.is_folder()).unwrap();
    unsafe {
        let mut b = Bench::new();
        with_ui(|ui| {
            ui.draw(&many);
            ui.select(Some(folder));
            ui.selection_current(Some(folder));
            ui.detail(Some(&s.detail(&many, folder)));
            let detail = s.detail(&many, folder);
            let cells = ["192.168.1.20:4100", "Nova", "5f1c5f1c5f1c5f1c…", "3.0 MiB/s", "0 B/s"].map(String::from);
            detail.borrow_mut().peers = vec![crate::detail::ActivePeer { cells, copy: "5f1c".into() }];
            ui.detail(Some(&detail));
            for (list, name, tab) in [
                (ui.table, "index", Tab::Files),
                (ui.pane.tree, "files", Tab::Files),
                (ui.pane.fields, "metadata", Tab::Metadata),
                (ui.pane.peers, "peers", Tab::Peers),
            ] {
                ui.show_tab(tab);
                let width = SendMessageW(list, LVM_GETCOLUMNWIDTH, 0, 0);
                SendMessageW(list, LVM_SETCOLUMNWIDTH, 0, width + 330);
                b.check_scroll(list, name);
            }
        });
        DestroyWindow(b.hwnd);
        assert!(b.failures.is_empty(), "\n{}", b.failures.join("\n"));
    }
}

#[test]
fn single_line_inputs_center_the_text_and_caret() {
    use crate::metadata::{encode, Table};
    unsafe {
        for dpi in [96, 120, 144, 192] {
            let s = Scale(dpi);
            let fonts = Fonts::new(s);
            let mut b = Bench::form(s.px(690), s.px(440));
            let picks = crate::filters::sample();
            let (_, entries) = crate::filters::read("name:*Sky rating>=8", &picks);
            let table = encode(&entries);
            let fields = [
                Field::Text("Name", "Testing"),
                Field::Secret("Password"),
                Field::Path("Location", "Testing"),
                Field::Table(Table::Filters, &table, picks),
            ];
            let controls = add_fields(b.hwnd, s, fonts.form(), &fields, (10, 8, 636), &mut vec![]);
            SetWindowTextW(controls[1], w!("Testing"));
            let search = edit_box(b.hwnd, SEARCH, WS_VISIBLE | ES_AUTOHSCROLL as u32);
            set_font(search, fonts.compact);
            s.place(search, 10, 390, 300, 25);
            SendMessageW(search, EM_SETCUEBANNER, 1, w!("Search files") as isize);
            let panel = controls[3];
            let combo = FindWindowExW(panel, null_mut(), w!("ComboBox"), null());
            let inner = FindWindowExW(combo, null_mut(), w!("Edit"), null());
            let value = FindWindowExW(panel, null_mut(), w!("Edit"), null());
            ShowWindow(b.hwnd, SW_SHOWNOACTIVATE);
            b.check(&format!("inputs-{dpi}"));
            assert!(b.failures.is_empty(), "{:?}", b.failures);
            for (input, outer) in [
                (controls[0], controls[0]),
                (controls[1], controls[1]),
                (controls[2], controls[2]),
                (search, search),
                (inner, combo),
                (value, value),
            ] {
                assert!(!input.is_null());
                let mut r = RECT::default();
                GetWindowRect(outer, &mut r);
                let mut origin = POINT::default();
                ClientToScreen(input, &mut origin);
                let font = SendMessageW(input, WM_GETFONT, 0, 0) as HFONT;
                let height = font_height(input, font);
                let mut rect = RECT::default();
                SendMessageW(input, EM_GETRECT, 0, &mut rect as *mut _ as isize);
                let top = origin.y + rect.top - r.top;
                let bottom = r.bottom - origin.y - rect.top - height;
                assert!(top >= 0 && (top - bottom).abs() <= 1, "{dpi} dpi: {top}/{bottom}");
                assert!(rect.bottom - rect.top >= height);
                SetFocus(input);
                let mut caret = POINT::default();
                assert_ne!(GetCaretPos(&mut caret), 0);
                assert_eq!(caret.y, rect.top);
                let mut bounds = RECT::default();
                GetWindowRect(input, &mut bounds);
                let point = |y: i32| ((y as u16 as isize) << 16) | (bounds.left + 12) as u16 as isize;
                for y in [bounds.top + 1, bounds.bottom - 2] {
                    assert_eq!(SendMessageW(input, WM_NCHITTEST, 0, point(y)), HTCLIENT as isize);
                }
            }
            DestroyWindow(b.hwnd);
        }
    }
}

#[test]
fn changing_text_selections_paints_one_complete_frame() {
    use crate::metadata::{encode, Entry, Picks, Table};
    thread_local! { static FRAMES: RefCell<Vec<Vec<u32>>> = const { RefCell::new(Vec::new()) }; }
    unsafe extern "system" fn observe(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
        if msg == WM_PAINT {
            let shot = Bench { hwnd: h, failures: vec![] }.pixels().2;
            FRAMES.with(|f| f.borrow_mut().push(shot));
        }
        DefSubclassProc(h, msg, w, l)
    }
    unsafe {
        let form = Bench::form(560, 700);
        let s = Scale(96);
        let fonts = Fonts::new(s);
        let value = "one two three four five six seven eight";
        let lines = format!("{value}\n").repeat(30);
        let rows = [Entry { name: value.into(), ..Default::default() }];
        let table = encode(&rows);
        let fields = [
            Field::Text("Search", value),
            Field::Path("File", value),
            Field::Secret("Password"),
            Field::Read(&lines),
            Field::Table(Table::Values, &table, Picks::new(Table::Values, &rows, None)),
        ];
        let mut edits = add_fields(form.hwnd, s, fonts.form(), &fields, (5, 5, 550), &mut vec![]);
        SetWindowTextW(edits[2], wide(value).as_ptr());
        let combo = FindWindowExW(edits[4], null_mut(), w!("ComboBox"), null());
        edits[4] = FindWindowExW(combo, null_mut(), w!("Edit"), null());
        ShowWindow(form.hwnd, SW_SHOWNOACTIVATE);
        for (i, &edit) in edits.iter().enumerate() {
            let original = text(edit);
            assert!(!original.is_empty());
            SetFocus(edit);
            HideCaret(edit);
            pump(Duration::from_millis(40));
            let field = Bench { hwnd: edit, failures: vec![] };
            assert_ne!(SetWindowSubclass(edit, Some(observe), 99, 0), 0);
            let change = |msg, w, l| {
                let before = field.pixels().2;
                FRAMES.take();
                SendMessageW(edit, msg, w, l);
                let frames = FRAMES.take();
                if i == 3 && msg == WM_MOUSEMOVE {
                    assert!(frames.is_empty(), "dragging through license text repainted the entire field");
                } else {
                    assert_eq!(frames.len(), 1, "field {i}, message {msg:x}");
                    assert!(frames[0] == before, "the previous selection changed before painting");
                }
                let after = field.pixels().2;
                assert!(after != before, "selection did not move");
                RedrawWindow(edit, null(), null_mut(), RDW_INVALIDATE | RDW_ERASE | RDW_UPDATENOW);
                assert!(field.pixels().2 == after, "selection changed on repaint");
            };
            change(EM_SETSEL, 2, 14);
            change(EM_SETSEL, 8, 18);
            change(WM_KEYDOWN, VK_HOME as usize, 1);
            let at = |x: isize| (10 << 16) | x;
            SendMessageW(edit, WM_LBUTTONDOWN, MK_LBUTTON as usize, at(55));
            for x in [130, 97, 21] {
                change(WM_MOUSEMOVE, MK_LBUTTON as usize, at(x));
                FRAMES.take();
                SendMessageW(edit, WM_MOUSEMOVE, MK_LBUTTON as usize, at(x));
                assert!(FRAMES.take().is_empty(), "field {i} repainted a stationary selection at {x}");
            }
            if i == 3 {
                SendMessageW(edit, WM_MOUSEMOVE, MK_LBUTTON as usize, (250 << 16) | 30);
                assert!(SendMessageW(edit, EM_GETFIRSTVISIBLELINE, 0, 0) > 0);
            }
            SendMessageW(edit, WM_LBUTTONUP, 0, at(21));
            assert_eq!(GetFocus(), edit);
            assert_eq!(text(edit), original);
            ShowCaret(edit);
        }
        DestroyWindow(form.hwnd);
    }
}

#[test]
fn a_dragged_slider_leaves_nothing_behind() {
    unsafe {
        let mut b = Bench::form(500, 60);
        let form = b.hwnd;
        let track = slider(form, SLIDER, &Limit::speed());
        MoveWindow(track, 10, 10, 340, 30, 1);
        let edit = edit_box(form, 10, WS_VISIBLE);
        MoveWindow(edit, 370, 10, 112, 31, 1);
        SetWindowTextW(edit, w!("Max"));
        ShowWindow(form, SW_SHOWNOACTIVATE);
        let at = |x: isize| 15 << 16 | x;
        for focus in [false, true] {
            if focus {
                SendMessageW(track, WM_SETFOCUS, 0, 0);
            }
            b.check(&format!("slider at Max {focus}"));
            SendMessageW(track, WM_LBUTTONDOWN, MK_LBUTTON as usize, at(330));
            for x in [300, 296, 250, 120, 124, 131, 10, 200] {
                SendMessageW(track, WM_MOUSEMOVE, MK_LBUTTON as usize, at(x));
                b.check(&format!("slider at {x} {focus}"));
            }
            assert!(SendMessageW(track, TBM_GETPOS, 0, 0) > 0);
            SendMessageW(track, WM_LBUTTONUP, 0, at(200));
            b.check(&format!("slider let go {focus}"));
            SetWindowTextW(edit, w!("64 KB/s"));
            b.check(&format!("slider typed {focus}"));
            SetWindowTextW(edit, w!("Max"));
        }
        assert!(b.failures.is_empty(), "{:#?}", b.failures);
        DestroyWindow(form);
    }
}

#[test]
fn the_metadata_tab_copies_searches_and_edits() {
    let s = samples();
    let many = s.load(&s.many);
    let (tx, rx) = mpsc::channel();
    unsafe {
        let b = Bench::with_bus(Bus(Arc::new(move |e| {
            let _ = tx.send(e);
        })));
        with_ui(|ui| {
            ui.draw(&many);
            ui.select(Some(1));
            let detail = s.detail(&many, 1);
            ui.detail(Some(&detail));
            ui.show_tab(Tab::Metadata);
            assert_eq!(ui.pane.tab(), Some(Tab::Metadata));
            assert!(IsWindowVisible(ui.pane.fields) != 0);
            assert_eq!(SendMessageW(ui.pane.fields, LVM_GETITEMCOUNT, 0, 0), 3);
            let header = SendMessageW(ui.pane.fields, LVM_GETHEADER, 0, 0) as HWND;
            assert_eq!(SendMessageW(header, HDM_GETITEMCOUNT, 0, 0), 2);
            assert!(!ui.field_key(VK_RETURN), "nothing is selected");
            select_in(ui.pane.fields, Some(2));
            rx.try_iter().for_each(drop);
            assert!(ui.field_key(VK_RETURN));
            // The controller sends the selected query back to the search box.
            let Event::SearchValue(query) = rx.try_recv().unwrap() else { panic!("expected a metadata search") };
            ui.searched(&query);
            assert_eq!(text(ui.search), "rating=8");
            detail.borrow_mut().own = true;
            assert!(ui.field_key(VK_RETURN));
            assert!(rx.try_iter().any(|e| matches!(e, Event::Run(Action::Fields, Some(1)))));
            for tab in [Tab::Related, Tab::Details] {
                ui.show_tab(tab);
                assert_ne!(IsWindowVisible(ui.pane.fields), 0);
                assert_eq!(
                    SendMessageW(ui.pane.fields, LVM_GETITEMCOUNT, 0, 0) as usize,
                    detail.borrow().fields(tab).len()
                );
                assert!(!detail.borrow().editable(crate::detail::Chosen::default().choose(&detail.borrow(), tab)));
            }
            detail.borrow_mut().metadata.clear();
            ui.detail(Some(&detail));
            ui.show_tab(Tab::Metadata);
            assert_eq!((IsWindowVisible(ui.pane.fields), ui.pane.note()), (0, "No metadata".into()));
        });
        DestroyWindow(b.hwnd);
    }
}

#[test]
fn a_form_on_a_page_keeps_what_is_typed_until_it_is_left() {
    let s = samples();
    let pages = [Page::Create, Page::Library, Page::Follow].map(|p| s.load(&p));
    let [create, library, follow] = &pages;
    let (tx, rx) = mpsc::channel();
    unsafe {
        let mut b = Bench::with_bus(Bus(Arc::new(move |e| {
            let _ = tx.send(e);
        })));
        let field = |ui: &Win, at: usize| ui.form.borrow().as_ref().unwrap().controls[at];
        with_ui(|ui| ui.draw(library));
        with_ui(|ui| {
            ui.draw(create);
            ui.focus_form();
            assert_eq!(GetFocus(), field(ui, 0));
            let font = |h| SendMessageW(h, WM_GETFONT, 0, 0) as HFONT;
            let fonts = ui.fonts.borrow();
            assert_eq!(font(field(ui, 0)), fonts.input);
            assert_eq!(font(ui.form.borrow().as_ref().unwrap().keys.as_ref().unwrap().add[0]), fonts.normal);
            assert_eq!(font(ui.search), fonts.compact);
            assert_eq!(font(ui.pane.filter), fonts.compact);
            let mut rect = RECT::default();
            GetWindowRect(field(ui, 0), &mut rect);
            assert_eq!(rect.bottom - rect.top, ui.scale.get().px(31));
        });
        b.check("create page");
        let check_keys = |empty| {
            with_ui(|ui| {
                let list = ui.form.borrow().as_ref().unwrap().keys.as_ref().unwrap().list;
                let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
                let band = GetDC(header);
                let color = GetPixel(band, 2, 2);
                ReleaseDC(header, band);
                assert_eq!(color, rgb(232, 238, 247));
                if empty {
                    let body = list_body(list, header);
                    let dc = GetDC(list);
                    for i in 0..3 {
                        let mut r = RECT::default();
                        SendMessageW(header, HDM_GETITEMRECT, i, &mut r as *mut _ as isize);
                        for x in r.right - 1..=r.right {
                            assert_eq!(GetPixel(dc, x, body.top + 5), rgb(255, 255, 255));
                        }
                    }
                    ReleaseDC(list, dc);
                }
            })
        };
        check_keys(true);
        with_ui(|ui| {
            SetWindowTextW(field(ui, 0), w!("Deals"));
            let keys = ui.form.borrow().as_ref().unwrap().keys.clone().unwrap();
            assert_eq!(SendMessageW(keys.add[1], CB_GETCOUNT, 0, 0), 3);
            keys.pick(1, 2);
            assert_eq!(IsWindowEnabled(keys.add[1]), 0);
            assert_ne!(IsWindowVisible(keys.warnings[0]), 0);
            ui.draw(create);
        });
        b.check("create page with a peering key");
        check_keys(false);
        with_ui(|ui| {
            ui.remake_form(&create.catalog);
            rx.try_iter().for_each(drop);
            let enter =
                MSG { hwnd: field(ui, 0), message: WM_KEYDOWN, wParam: VK_RETURN as usize, ..Default::default() };
            assert!(ui.shortcut(&enter));
            let press = GetDlgItem(ui.form.borrow().as_ref().unwrap().panel, IDOK);
            SendMessageW(press, BM_CLICK, 0, 0);
            let sent: Vec<_> = rx.try_iter().collect();
            assert_eq!(sent.len(), 2);
            for event in sent {
                let Event::Submit(Page::Create, values) = event else { panic!("not the form") };
                assert_eq!(values[0], "Deals");
                let draft = crate::controller::create::Draft::restore(&values);
                let [crate::controller::create::Key::Peering { id, .. }] = draft.rows.as_slice() else { panic!() };
                assert_eq!(id, &create.catalog.secrets[0].id);
            }
            // Back from another program.
            SetFocus(field(ui, 0));
            SendMessageW(ui.hwnd, WM_ACTIVATE, WA_INACTIVE as usize, 0);
            SetFocus(ui.hwnd);
            assert_eq!(GetFocus(), field(ui, 0));
            ui.draw(follow);
            assert_eq!((GetFocus(), text(field(ui, 0))), (ui.nav, String::new()));
        });
        b.check("follow page");
        with_ui(|ui| {
            ui.draw(create);
            assert_eq!(text(field(ui, 0)), "");
            ui.draw(library);
            assert!(ui.form.borrow().is_none());
        });
        b.check("library after a form");
        DestroyWindow(b.hwnd);
        assert!(b.failures.is_empty(), "\n{}", b.failures.join("\n"));
    }
}

#[test]
fn the_filter_is_all_that_is_beside_the_tabs() {
    let s = samples();
    let mut many = s.load(&s.many);
    let folder = many.rows.iter().position(|r| r.file.as_ref().unwrap().file.is_folder()).unwrap();
    // A running download has the most to offer.
    let row = &mut many.rows[folder];
    (row.job, row.actions) = (Some(1), vec![Action::Pause, Action::Cancel]);
    unsafe {
        let mut b = Bench::new();
        let scale = with_ui(|ui| ui.scale.get());
        SetWindowPos(b.hwnd, null_mut(), 0, 0, scale.px(1200), scale.px(520), SWP_NOMOVE | SWP_NOZORDER);
        with_ui(|ui| {
            ui.draw(&many);
            ui.select(Some(folder));
            ui.selection_current(Some(folder));
            ui.detail(Some(&s.detail(&many, folder)));
            ui.layout(true);
        });
        b.check("tabs of an entry");
        with_ui(|ui| {
            assert!(ui.row.into_iter().all(|h| IsWindowVisible(h) == 0));
            let bounds = || (ui.child_bounds(ui.pane.tabs), ui.child_bounds(ui.pane.filter));
            let (tabs, filter) = bounds();
            let body = ui.pane.body.get();
            assert!(tabs.right <= filter.left && filter.bottom <= body.top);
            assert_eq!(filter.right, body.right + 1);
            // Squeeze the pane from the left until both no longer fit on one line.
            let mut layout = Layout { parent: ui.hwnd, changes: vec![] };
            let area = RECT {
                left: filter.left - (tabs.right - tabs.left) + 1,
                top: ui.pane.top.get() - scale.px(pane::GAP),
                right: body.right + 1,
                bottom: body.bottom + 1,
            };
            ui.pane.place(&mut layout, scale, area);
            layout.apply(false);
            let (tabs, below) = bounds();
            assert!(tabs.bottom <= below.top);
            assert_eq!((below.left, below.right), (area.left, area.right));
            assert!(below.bottom <= ui.child_bounds(ui.pane.tree).top);
            ui.layout(true);
            assert_eq!(ui.pane.body.get().top, body.top);
            assert_eq!(ui.child_bounds(ui.pane.filter).top, filter.top);
        });
        DestroyWindow(b.hwnd);
        assert!(b.failures.is_empty(), "\n{}", b.failures.join("\n"));
    }
}

#[test]
#[ignore = "needs a desktop and WebView2; run alone with --ignored --nocapture"]
fn preview_splitter_drag() {
    let s = samples();
    let screen = s.load(&s.many);
    let hit = screen.rows.iter().filter_map(|r| r.file.clone()).find(|f| !f.file.is_folder()).unwrap();
    let library = crate::preview::Library::load(s.node.directory());
    let session = crate::preview::Session::open(s.node.clone(), &library, hit, None).unwrap();
    unsafe {
        let mut b = Bench::new();
        with_ui(|ui| {
            ui.draw(&screen);
            let folder = screen.rows.iter().position(|r| r.file.as_ref().unwrap().file.is_folder()).unwrap();
            ui.select(Some(folder));
            ui.selection_current(Some(folder));
            ui.detail(Some(&s.detail(&screen, folder)));
            ui.preview.keep(s._dir.path().to_owned());
            ui.preview.show(session).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(12);
        while !with_ui(|ui| ui.preview.ready_for_drag()) {
            assert!(Instant::now() < deadline, "WebView2 did not load the preview");
            pump(Duration::from_millis(25));
        }
        pump(Duration::from_millis(350));
        with_ui(|ui| {
            let scale = ui.scale.get();
            let window = ui.window().0;
            let mut timings = Vec::new();
            let mut changes = 0;
            let mut previous = ui.preview.width(window);
            ui.preview.test_grab();
            let start = Instant::now();
            for n in 0..120i32 {
                let width = 280 + 5 * (30 - (n % 60 - 30).abs());
                let before = Instant::now();
                ui.drag_preview(scale.px(window - width));
                pump(Duration::ZERO);
                timings.push(before.elapsed());
                let actual = ui.preview.width(window);
                changes += usize::from(actual != previous);
                previous = actual;
                std::thread::sleep(Duration::from_millis(3));
            }
            ui.drop_side();
            timings.sort_unstable();
            eprintln!(
                "120 pointer moves: {changes} layouts in {:?}, median {:?}, p95 {:?}, total UI time {:?}",
                start.elapsed(),
                timings[60],
                timings[113],
                timings.iter().sum::<Duration>()
            );
            assert_eq!(ui.preview.width(window), 285);
            ui.preview.check_edges(ui.child_bounds(ui.bar).top);
        });
        b.check("preview shrink");
        with_ui(|ui| {
            // A burst can end before the timer runs. Capture loss must still
            // apply the last point and leave no delayed resize behind.
            let window = ui.window().0;
            ui.preview.test_grab();
            ui.preview_frame.set(Some(Instant::now()));
            for width in 290..=320 {
                ui.drag_preview(ui.scale.get().px(window - width));
            }
            ui.drop_side();
            assert_eq!(ui.preview.width(window), 320);
            assert!(ui.preview_pending.get().is_none());
            ui.preview.check_edges(ui.child_bounds(ui.bar).top);
        });
        b.check("preview expand");
        with_ui(|ui| {
            let tracked = [ui.pane.tabs, ui.pane.tree, ui.preview.test_panel()];
            for hwnd in tracked {
                assert_ne!(IsWindowVisible(hwnd), 0);
                SetWindowSubclass(hwnd, Some(count), 98, 0);
            }
            let hwnd = b.hwnd;
            // Isolate Nova’s paints from the layered test window’s full redraw.
            let resize = |w, h| {
                SetWindowPos(hwnd, null_mut(), 0, 0, w, h, SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE | SWP_NOREDRAW);
            };
            for axis in ["height", "width", "splitter"] {
                resize(1350, 780);
                ui.flush();
                SEEN.with(|s| s.borrow_mut().clear());
                let mut timings = vec![];
                let mut pending = 0;
                ui.preview.test_grab();
                for n in 0..60 {
                    let offset = 4 * (15 - (n % 30 - 15i32).abs());
                    let start = Instant::now();
                    match axis {
                        "height" => resize(1350, 780 + offset),
                        "width" => resize(1350 + offset, 780),
                        _ => {
                            ui.preview_pending.set(Some(ui.scale.get().px(ui.window().0 - 320 - offset)));
                            ui.resize_preview();
                        }
                    }
                    pending += usize::from(tracked.iter().any(|&h| GetUpdateRect(h, null_mut(), 0) != 0));
                    ui.flush();
                    timings.push(start.elapsed());
                    ui.preview.check_edges(ui.child_bounds(ui.bar).top);
                }
                ui.drop_side();
                timings.sort_unstable();
                let paints = tracked.map(|h| {
                    SEEN.with(|s| s.borrow().iter().filter(|&&(id, paint)| id == h as usize && paint).count())
                });
                eprintln!(
                    "{axis}: median {:?}, p95 {:?}, paints [tabs, tree, preview] {paints:?}, pending {pending}",
                    timings[30], timings[56]
                );
                assert_eq!(pending, 0, "unfinished controls during {axis} resize");
                b.check(axis);
            }
            for height in [880, 660, 780] {
                resize(1350, height);
                b.check(&format!("preview at height {height}"));
            }
            for hwnd in tracked {
                RemoveWindowSubclass(hwnd, Some(count), 98);
            }
        });

        for (width, height) in [(1350, 780), (1100, 650)] {
            SetWindowPos(b.hwnd, null_mut(), 0, 0, width, height, SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE);
            with_ui(|ui| ui.preview.check_edges(ui.child_bounds(ui.bar).top));
            b.check("resize with preview");
        }
        with_ui(|ui| {
            let surfaces = ui.preview.test_surfaces();
            let edge = ui.child_bounds(surfaces[0]).left;
            for h in surfaces {
                SetWindowSubclass(h, Some(count), 99, 0);
            }
            for page in [Page::Transfers, Page::Create, Page::Follow, Page::Peers, Page::Library, s.many.clone()] {
                let next = s.load(&page);
                SEEN.with(|s| s.borrow_mut().clear());
                ui.draw(&next);
                let paints = SEEN.with(|s| s.borrow().len());
                if paints > 0 {
                    b.failures.push(format!("{page:?} repainted the preview {paints} times"));
                }
                if let Some(form) = &*ui.form.borrow() {
                    let right = ui.child_bounds(form.panel).right;
                    if right > edge {
                        b.failures.push(format!("{page:?} extends to {right} over preview at {edge}"));
                    }
                }
                // Debug output for an index contains quotes, illegal in Windows capture filenames.
                if matches!(page, Page::Index(_)) {
                    b.check("switch to index");
                } else {
                    b.check(&format!("switch to {page:?}"));
                }
            }
            for h in surfaces {
                RemoveWindowSubclass(h, Some(count), 99);
            }
        });
        assert!(b.failures.is_empty(), "{:?}", b.failures);
        with_ui(|ui| ui.preview.end());
        pump(Duration::from_millis(500));
        DestroyWindow(b.hwnd);
    }
}

#[test]
#[ignore = "needs a desktop and WebView2"]
fn concurrent_previews_keep_separate_browser_processes() {
    let s = samples();
    let screen = s.load(&s.many);
    let hit = screen.rows.iter().filter_map(|r| r.file.clone()).find(|f| !f.file.is_folder()).unwrap();
    let library = crate::preview::Library::load(s.node.directory());
    unsafe {
        let b = Bench::new();
        let mut previews = Vec::new();
        for _ in 0..2 {
            let preview = preview::Preview::new(b.hwnd);
            preview.keep(s._dir.path().to_owned());
            let session = crate::preview::Session::open(s.node.clone(), &library, hit.clone(), None).unwrap();
            preview.show(session).unwrap();
            let deadline = Instant::now() + Duration::from_secs(12);
            while !preview.ready_for_drag() {
                assert!(Instant::now() < deadline, "preview {} did not load", previews.len() + 1);
                pump(Duration::from_millis(25));
            }
            previews.push(preview);
        }
        assert_ne!(previews[0].browser_pid(), previews[1].browser_pid());
        for preview in &previews {
            assert!(preview.ready_for_drag());
            preview.end();
        }
        pump(Duration::from_millis(500));
        DestroyWindow(b.hwnd);
    }
}
