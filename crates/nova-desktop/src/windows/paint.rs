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

    unsafe fn with_bus(bus: Bus) -> Self {
        BufferedPaintInit();
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES | ICC_BAR_CLASSES,
        });
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            hInstance: GetModuleHandleW(null()),
            lpszClassName: w!("NovaPaintTest"),
            lpfnWndProc: Some(window_proc),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_CONTROLPARENT,
            class.lpszClassName,
            w!(""),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            1100,
            700,
            null_mut(),
            null_mut(),
            class.hInstance,
            null(),
        );
        assert!(!hwnd.is_null());
        // Windows skips drawing outside the screen, so keep it there but see-through.
        SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
        APP.with(|app| {
            app.get_or_init(|| Win::new(hwnd, bus, null_mut()));
        });
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        with_ui(|ui| ui.layout(true));
        Self { hwnd, failures: vec![] }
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
            let controls = [ui.nav, ui.table, ui.search, ui.bar, ui.refresh]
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
                for h in ui.tools.into_iter().chain([ui.refresh]) {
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
fn a_dragged_slider_leaves_nothing_behind() {
    unsafe {
        let mut b = Bench::new();
        register_form();
        let form = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("NovaForm"),
            w!(""),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            500,
            60,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        SetLayeredWindowAttributes(form, 0, 0, LWA_ALPHA);
        let owner = std::mem::replace(&mut b.hwnd, form);
        let track = slider(form, SLIDER, &Limit::speed());
        MoveWindow(track, 10, 10, 340, 30, 1);
        let edit = child(form, w!("EDIT"), 10, WS_VISIBLE, WS_EX_CLIENTEDGE);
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
        DestroyWindow(owner);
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
            assert_eq!(text(ui.search), "rating=8");
            detail.borrow_mut().own = true;
            assert!(ui.field_key(VK_RETURN));
            assert!(rx.try_iter().any(|e| matches!(e, Event::Run(Action::Fields, Some(1)))));
            let mut value = vec![0u16; 400];
            let mut tip = NMLVGETINFOTIPW { pszText: value.as_mut_ptr(), cchTextMax: 400, ..Default::default() };
            tip.hdr = NMHDR { hwndFrom: ui.pane.fields, idFrom: FIELDS, code: LVN_GETINFOTIPW };
            for (row, long) in [(1, true), (2, false)] {
                tip.iItem = row;
                ui.notify(&tip as *const _ as isize);
                assert_eq!(value[0] != 0, long, "only a value that is cut off has a tip");
            }
            let iri = "https://schema.org/genre";
            detail.borrow_mut().metadata[2].property = iri.into();
            ui.detail_changed();
            tip.iItem = 2;
            ui.notify(&tip as *const _ as isize);
            let end = value.iter().position(|c| *c == 0).unwrap();
            assert_eq!(String::from_utf16_lossy(&value[..end]), iri);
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
            assert_eq!(IsWindowVisible(ui.refresh), 0);
        });
        b.check("create page");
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
            assert!(ui.form.borrow().is_none() && IsWindowVisible(ui.refresh) != 0);
        });
        b.check("library after a form");
        DestroyWindow(b.hwnd);
        assert!(b.failures.is_empty(), "\n{}", b.failures.join("\n"));
    }
}

#[test]
fn buttons_of_an_entry_fit_beside_its_tabs() {
    let s = samples();
    let many = s.load(&s.many);
    let folder = many.rows.iter().position(|r| r.file.as_ref().unwrap().file.is_folder()).unwrap();
    unsafe {
        let mut b = Bench::new();
        let scale = with_ui(|ui| ui.scale.get());
        SetWindowPos(b.hwnd, null_mut(), 0, 0, scale.px(944), scale.px(520), SWP_NOMOVE | SWP_NOZORDER);
        with_ui(|ui| {
            ui.draw(&many);
            ui.select(Some(folder));
            ui.selection_current(Some(folder));
            ui.detail(Some(&s.detail(&many, folder)));
            ui.layout(true);
        });
        b.check("entry buttons");
        with_ui(|ui| {
            let line: Vec<_> = [ui.pane.tabs, ui.pane.filter]
                .into_iter()
                .chain(ui.row.into_iter().filter(|&h| IsWindowVisible(h) != 0))
                .map(|h| ui.child_bounds(h))
                .collect();
            assert!(line.len() >= 3);
            assert!(line.windows(2).all(|w| w[0].right <= w[1].left && w[1].bottom <= ui.pane.body.get().top));
        });
        DestroyWindow(b.hwnd);
        assert!(b.failures.is_empty(), "\n{}", b.failures.join("\n"));
    }
}
