//! The pane below a file list. Its tree is a virtual list, so large folders cost nothing to show.
use super::*;
pub(super) use crate::detail::PEER_COLUMNS;
use crate::detail::{ActivePeer, Check, Chosen, Detail, Tab, Tree};
use crate::metadata::{Act, Shown};

pub(super) const COLUMNS: [&str; 4] = ["Name", "Size", "Progress", "Priority"];
pub(super) use crate::metadata::FIELD_COLUMNS;
pub(super) const INDENT: i32 = 18;
const ARROW: i32 = 16;
const CHECK: i32 = 20;
const HEADER: i32 = 31;
pub(super) const GAP: i32 = 9;
pub(super) const TAB_HEIGHT: i32 = 24;

pub(super) struct Pane {
    pub tree: HWND,
    pub fields: HWND,
    pub peers: HWND,
    pub filter: HWND,
    pub tabs: HWND,
    pub chosen: Cell<Chosen>,
    /// The tabs of the selected entry.
    shown: RefCell<Vec<Tab>>,
    listed: RefCell<Vec<Shown>>,
    active: RefCell<Vec<ActivePeer>>,
    /// Tree nodes in view, by row.
    pub rows: RefCell<Vec<u32>>,
    /// Frame around the tree, the details or the note.
    pub body: Cell<RECT>,
    pub top: Cell<i32>,
    detail: RefCell<Option<Shared>>,
    /// The previous tree stays on screen while a quick read replaces it.
    previous: RefCell<Option<(Shared, Vec<u32>)>>,
    theme: Cell<HTHEME>,
    loading_frame: Cell<u32>,
    size: Cell<i32>,
    /// Where the divider was pressed.
    grab: Cell<i32>,
}

unsafe extern "system" fn tabs_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint_buffered(hwnd);
            0
        }
        _ => DefSubclassProc(hwnd, msg, w, l),
    }
}

unsafe extern "system" fn tree_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    let handled = APP.with(|app| {
        let Some(ui) = app.get() else { return false };
        match msg {
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => ui.tree_press(l as i16 as i32, (l >> 16) as i16 as i32),
            WM_KEYDOWN => ui.tree_key(w as u16),
            _ => false,
        }
    });
    if handled {
        return 0;
    }
    table_proc(hwnd, msg, w, l, 0, 0)
}

unsafe fn draw_check(theme: HTHEME, dc: HDC, bounds: RECT, check: Check) {
    let state = match check {
        Check::Off => CBS_UNCHECKEDNORMAL,
        Check::Mixed => CBS_MIXEDNORMAL,
        Check::On => CBS_CHECKEDNORMAL,
    };
    let mut size = SIZE::default();
    GetThemePartSize(theme, dc, BP_CHECKBOX, state, null(), TS_DRAW, &mut size);
    let top = (bounds.top + bounds.bottom - size.cy) / 2;
    let area = RECT { left: bounds.left, top, right: bounds.left + size.cx, bottom: top + size.cy };
    DrawThemeBackground(theme, dc, BP_CHECKBOX, state, &area, null());
}

unsafe fn field_text(dest: *mut u16, capacity: i32, text: &str) {
    let value = wide(text);
    let mut n = (value.len() - 1).min(capacity as usize - 1);
    if n > 0 && (0xd800..=0xdbff).contains(&value[n - 1]) {
        n -= 1;
    }
    std::ptr::copy_nonoverlapping(value.as_ptr(), dest, n);
    *dest.add(n) = 0;
}

/// Answer a list that asks for the text of a cell.
unsafe fn cell_text(item: &mut LVITEMW, cells: impl Fn(usize) -> Option<Vec<String>>) {
    if item.mask & LVIF_TEXT != 0 && !item.pszText.is_null() && item.cchTextMax > 0 {
        let text = cells(item.iItem as usize).and_then(|cells| cells.into_iter().nth(item.iSubItem as usize));
        field_text(item.pszText, item.cchTextMax, text.as_deref().unwrap_or_default());
    }
}

unsafe extern "system" fn fields_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    let handled = msg == WM_KEYDOWN && APP.with(|app| app.get().is_some_and(|ui| ui.field_key(w as u16)));
    if handled {
        return 0;
    }
    table_proc(hwnd, msg, w, l, 0, 0)
}

unsafe extern "system" fn peers_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    let copy = msg == WM_KEYDOWN && w as u16 == VK_C && GetKeyState(VK_CONTROL as i32) < 0;
    if copy && APP.with(|app| app.get().is_some_and(|ui| ui.copy_peer(selected_in(hwnd)))) {
        return 0;
    }
    table_proc(hwnd, msg, w, l, 0, 0)
}

pub(super) type ListProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM, usize, usize) -> LRESULT;

/// A list that draws its own rows.
pub(super) unsafe fn list_view(parent: HWND, id: usize, columns: &[&str], proc: ListProc) -> HWND {
    let list = child(
        parent,
        WC_LISTVIEWW,
        id,
        WS_CLIPCHILDREN | LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS | LVS_OWNERDATA | LVS_NOSORTHEADER,
        0,
    );
    SetWindowTheme(list, w!("Explorer"), null());
    SetWindowSubclass(list, Some(proc), id, 0);
    let style = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
    list_style(list, style);
    for (i, name) in columns.iter().enumerate() {
        let mut caption = wide(name);
        let c = LVCOLUMNW {
            mask: LVCF_WIDTH | LVCF_TEXT | LVCF_SUBITEM | LVCF_FMT,
            fmt: if *name == "Size" { LVCFMT_RIGHT } else { LVCFMT_LEFT },
            pszText: caption.as_mut_ptr(),
            iSubItem: i as i32,
            cx: 100,
            ..Default::default()
        };
        SendMessageW(list, LVM_INSERTCOLUMNW, i, &c as *const _ as isize);
    }
    // History owns its column names. Only the main window paints custom headers.
    if matches!(id, TREE | FIELDS | PEERS) {
        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        SetWindowSubclass(header, Some(header_proc), id, 0);
    }
    list
}

impl Pane {
    pub unsafe fn new(parent: HWND) -> Self {
        let tree = list_view(parent, TREE, &COLUMNS, tree_proc);
        let fields = list_view(parent, FIELDS, &FIELD_COLUMNS, fields_proc);
        let peers = list_view(parent, PEERS, &PEER_COLUMNS, peers_proc);
        let filter = edit_box(parent, FILTER, ES_AUTOHSCROLL as u32);
        SendMessageW(filter, EM_SETCUEBANNER, 1, w!("Filter files") as isize);
        let tabs = child(parent, WC_TABCONTROLW, TABS, WS_CLIPSIBLINGS, 0);
        SetWindowSubclass(tabs, Some(tabs_proc), TABS, 0);
        Self {
            tree,
            fields,
            peers,
            filter,
            tabs,
            chosen: Cell::default(),
            shown: RefCell::default(),
            listed: RefCell::default(),
            active: RefCell::default(),
            rows: RefCell::default(),
            body: Cell::default(),
            top: Cell::new(0),
            detail: RefCell::default(),
            previous: RefCell::default(),
            theme: Cell::new(0),
            loading_frame: Cell::new(0),
            size: Cell::new(236),
            grab: Cell::new(0),
        }
    }

    pub unsafe fn tab_count(&self) -> usize {
        SendMessageW(self.tabs, TCM_GETITEMCOUNT, 0, 0) as usize
    }

    unsafe fn set_tabs(&self, detail: &Detail, tab: Tab) {
        let tabs: Vec<_> = detail.tabs().collect();
        let mut shown = self.shown.borrow_mut();
        // Tabs that stay are not touched.
        for at in (0..shown.len()).rev().filter(|&at| !detail.has(shown[at])) {
            SendMessageW(self.tabs, TCM_DELETEITEM, at, 0);
        }
        shown.retain(|tab| detail.has(*tab));
        for (at, &(tab, name)) in tabs.iter().enumerate() {
            if shown.get(at) != Some(&tab) {
                let mut name = wide(name);
                let item = TCITEMW { mask: TCIF_TEXT, pszText: name.as_mut_ptr(), ..Default::default() };
                SendMessageW(self.tabs, TCM_INSERTITEMW, at, &item as *const _ as isize);
                shown.insert(at, tab);
            }
        }
        let at = shown.iter().position(|t| *t == tab).unwrap_or(0);
        if SendMessageW(self.tabs, TCM_GETCURSEL, 0, 0) as usize != at {
            SendMessageW(self.tabs, TCM_SETCURSEL, at, 0);
        }
    }

    /// The tab that the control has selected.
    pub unsafe fn selected_tab(&self) -> Option<Tab> {
        self.shown.borrow().get(SendMessageW(self.tabs, TCM_GETCURSEL, 0, 0) as usize).copied()
    }

    /// The tab that shows for the selected entry.
    pub fn tab(&self) -> Option<Tab> {
        self.detail.borrow().as_ref().map(|d| d.borrow().tab(self.chosen.get()))
    }

    unsafe fn theme(&self, scale: Scale) -> HTHEME {
        if self.theme.get() == 0 {
            self.theme.set(OpenThemeDataForDpi(self.tree, w!("BUTTON"), scale.0 as u32));
        }
        self.theme.get()
    }
    /// The next check box opens the theme again, for the current style and DPI.
    pub unsafe fn close_theme(&self) {
        let theme = self.theme.replace(0);
        if theme != 0 {
            CloseThemeData(theme);
        }
    }

    /// The tree comes first.
    pub fn windows(&self) -> [HWND; 5] {
        [self.tree, self.fields, self.peers, self.filter, self.tabs]
    }

    /// Keep a few rows of the list in view.
    pub fn height(&self, available: i32) -> i32 {
        self.size.get().min(available - 100).max(130)
    }

    pub fn note(&self) -> String {
        self.detail.borrow().as_ref().map_or("Nothing selected".into(), |d| d.borrow().note(self.chosen.get()).into())
    }

    fn loading(&self) -> bool {
        self.detail.borrow().as_ref().is_some_and(|d| d.borrow().loading())
    }

    fn with_tree<T>(&self, run: impl FnOnce(&mut Tree) -> T) -> Option<T> {
        let detail = self.detail.borrow();
        let mut detail = detail.as_ref()?.borrow_mut();
        detail.tree_mut().map(run)
    }

    fn node(&self, row: usize) -> Option<usize> {
        self.rows.borrow().get(row).map(|&n| n as usize)
    }

    pub unsafe fn place(&self, layout: &mut Layout, s: Scale, area: RECT) {
        let shown = area.bottom > area.top;
        let detail = self.detail.borrow();
        let detail = detail.as_ref().filter(|_| shown).map(|d| d.borrow());
        let tab = detail.as_ref().map(|d| d.tab(self.chosen.get()));
        let fields = matches!(tab, Some(Tab::Related | Tab::Details))
            || (tab == Some(Tab::Metadata) && detail.as_ref().is_some_and(|d| !d.metadata.is_empty()));
        let tree = tab == Some(Tab::Files) && detail.as_ref().is_some_and(|d| d.loading() || d.tree().is_some());
        let mut body = RECT { top: area.top + s.px(GAP + HEADER), ..area };
        InflateRect(&mut body, -1, -1);
        let mut filter = None;
        let strip = detail.as_ref().zip(tab).map(|(detail, tab)| {
            self.set_tabs(detail, tab);
            let mut last = RECT::default();
            SendMessageW(self.tabs, TCM_GETITEMRECT, self.tab_count() - 1, &mut last as *mut _ as isize);
            // The selected tab covers the frame's edge, so it opens into the pane.
            let mut first = RECT::default();
            SendMessageW(self.tabs, TCM_GETITEMRECT, 0, &mut first as *mut _ as isize);
            // A strip that was too narrow has scrolled, so measure from the first tab.
            let (top, right) = (body.top - last.bottom, area.left + last.right - first.left + s.px(5));
            let strip = RECT { left: area.left, top, right: right.min(area.right), bottom: body.top };
            if tree && detail.is_folder() {
                let left = area.right - s.px(190);
                let (left, top, right) = if left >= right + s.px(4) {
                    (left, self.top.get(), area.right)
                } else {
                    body.top += s.px(HEADER);
                    (area.left, strip.bottom + s.px(3), area.right)
                };
                filter = Some(RECT { left, top, right, bottom: top + s.px(25) });
            }
            strip
        });
        self.body.set(body);
        layout.place(self.tabs, strip);
        layout.place(self.filter, filter);
        layout.place(self.tree, tree.then_some(body));
        layout.place(self.fields, fields.then_some(body));
        layout.place(self.peers, (tab == Some(Tab::Peers)).then_some(body));
    }

    pub unsafe fn column_widths(&self, s: Scale, area: i32) {
        for (i, width) in [(area - 398).max(150), 100, 178, 96].into_iter().enumerate() {
            set_column_width(self.tree, i, s.px(width));
        }
        for (i, width) in [190, (area - 214).max(128)].into_iter().enumerate() {
            set_column_width(self.fields, i, s.px(width));
        }
        for (i, width) in [(area - 524).max(150), 130, 150, 110, 110].into_iter().enumerate() {
            set_column_width(self.peers, i, s.px(width));
        }
    }

    /// List the rows again after directories opened, closed or were filtered.
    unsafe fn list(&self) {
        let rows = self.with_tree(|tree| tree.visible()).unwrap_or_default();
        let count = rows.len();
        self.rows.replace(rows);
        if SendMessageW(self.tree, LVM_GETITEMCOUNT, 0, 0) as usize != count {
            SendMessageW(self.tree, LVM_SETITEMCOUNT, count, (LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL) as isize);
        }
        InvalidateRect(self.tree, null(), 0);
    }
}

impl Win {
    pub(super) unsafe fn show_tab(&self, tab: Tab) {
        if let Some(detail) = &*self.pane.detail.borrow() {
            self.pane.chosen.set(self.pane.chosen.get().choose(&detail.borrow(), tab));
        }
        self.update_fields();
        self.layout(false);
        self.flush();
    }

    pub(super) unsafe fn show_detail(&self, detail: Option<Shared>) {
        let pane = &self.pane;
        let visible = IsWindowVisible(pane.tree) != 0;
        let was_folder = pane.detail.borrow().as_ref().is_some_and(|d| d.borrow().is_folder());
        let tree = detail
            .as_ref()
            .map(|d| d.borrow())
            .is_some_and(|d| d.tab(pane.chosen.get()) == Tab::Files && (d.loading() || d.tree().is_some()));
        let tabs = |d: &Shared| d.borrow().tabs().map(|(tab, _)| tab).collect::<Vec<_>>();
        let moved = detail.as_ref().map(tabs).unwrap_or_default() != *pane.shown.borrow()
            || was_folder != detail.as_ref().is_some_and(|d| d.borrow().is_folder());
        let same = matches!((&*pane.detail.borrow(), &detail), (Some(a), Some(b)) if std::rc::Rc::ptr_eq(a, b));
        let waiting = pane.loading() && pane.previous.borrow().is_none();
        let last = pane.detail.replace(detail);
        KillTimer(self.hwnd, FILTER_TIMER);
        KillTimer(self.hwnd, LOADING_TIMER);
        if !same && GetWindowTextLengthW(pane.filter) > 0 {
            // EN_CHANGE starts the timer again.
            SetWindowTextW(pane.filter, w!(""));
            KillTimer(self.hwnd, FILTER_TIMER);
        }
        if pane.loading() {
            SetTimer(self.hwnd, LOADING_TIMER, 80, None);
            if visible && tree {
                // A quick local read can replace the old frame directly. Detach the
                // old rows immediately so they cannot be used for the new folder.
                let rows = pane.rows.take();
                if !waiting && pane.previous.borrow().is_none() {
                    pane.loading_frame.set(0);
                    pane.previous.replace(last.map(|d| (d, rows)));
                }
                self.update_fields();
                if moved {
                    self.layout(false);
                }
                return;
            }
            pane.loading_frame.set(0);
        }
        pane.previous.take();
        SendMessageW(pane.tree, WM_SETREDRAW, 0, 0);
        select_in(pane.tree, None);
        if same && GetWindowTextLengthW(pane.filter) > 0 {
            pane.with_tree(|t| t.filter(&text(pane.filter)));
        }
        pane.list();
        if !pane.rows.borrow().is_empty() {
            SendMessageW(pane.tree, LVM_ENSUREVISIBLE, 0, 0);
        }
        if moved || !(visible && tree) {
            self.layout(false);
        }
        SendMessageW(pane.tree, WM_SETREDRAW, 1, 0);
        self.refresh_detail();
    }

    unsafe fn update_peers(&self) {
        let pane = &self.pane;
        let peers = pane.detail.borrow().as_ref().map_or(vec![], |d| d.borrow().peers.clone());
        if *pane.active.borrow() == peers {
            return;
        }
        let count = peers.len();
        let picked = selected_in(pane.peers);
        let old = pane.active.replace(peers);
        let now = picked.and_then(|row| old.get(row)?.find(&pane.active.borrow()));
        if old.len() != count {
            SendMessageW(pane.peers, LVM_SETITEMCOUNT, count, (LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL) as isize);
        }
        if picked != now {
            select_in(pane.peers, now);
        }
        InvalidateRect(pane.peers, null(), 0);
    }

    unsafe fn update_fields(&self) {
        self.update_peers();
        let pane = &self.pane;
        let rows = pane.detail.borrow().as_ref().map_or(vec![], |d| {
            let d = d.borrow();
            d.fields(d.tab(pane.chosen.get()))
        });
        if *pane.listed.borrow() != rows {
            let count = rows.len();
            let same_keys = pane.tab() == Some(Tab::Details)
                && pane.listed.borrow().iter().map(|r| &r.name).eq(rows.iter().map(|r| &r.name));
            pane.listed.replace(rows);
            if !same_keys {
                select_in(pane.fields, None);
                SendMessageW(pane.fields, LVM_SETITEMCOUNT, count, 0);
            }
            InvalidateRect(pane.fields, null(), 0);
        }
    }

    fn field(&self, row: usize) -> Option<(Shown, bool)> {
        let own = self.pane.detail.borrow().as_ref()?.borrow().editable(self.pane.chosen.get());
        Some((self.pane.listed.borrow().get(row)?.clone(), own))
    }

    unsafe fn field_act(&self, shown: &Shown, act: Act) {
        match act {
            Act::Open => self.bus.send(Event::Open(shown.link().unwrap_or_default().into())),
            Act::Copy => self.copy(&shown.value),
            Act::Relationship(id) => self.bus.send(shown.relationship(id)),
            Act::FullMetadata(id) => self.bus.send(Event::CopyMetadata(id, crate::metadata::Export::Full)),
            Act::CopyUrl => self.copy(&shown.urls.join("\r\n")),
            Act::Search => self.bus.send(Event::SearchValue(shown.query.clone().unwrap_or_default())),
            Act::Edit => self.bus.send(Event::Run(Action::Fields, self.selected())),
        }
    }

    unsafe fn activate_field(&self) -> bool {
        let Some((shown, own)) = selected_in(self.pane.fields).and_then(|row| self.field(row)) else { return false };
        self.field_act(&shown, shown.main(own));
        true
    }

    pub(super) unsafe fn field_key(&self, key: u16) -> bool {
        match key {
            VK_RETURN => self.activate_field(),
            VK_C if GetKeyState(VK_CONTROL as i32) < 0 => {
                let Some((shown, _)) = selected_in(self.pane.fields).and_then(|row| self.field(row)) else {
                    return false;
                };
                self.field_act(&shown, Act::Copy);
                true
            }
            _ => false,
        }
    }

    pub(super) unsafe fn field_menu(&self, location: LPARAM) {
        let place = menu_target(self.pane.fields, location, self.scale.get().px(16));
        let Some((row, point)) = place else { return };
        let Some((shown, own)) = self.field(row) else { return };
        let Some(id) = self.pane.detail.borrow().as_ref().map(|d| d.borrow().id) else { return };
        let acts = shown.acts(own, id);
        let menu = CreatePopupMenu();
        for (i, act) in acts.iter().enumerate() {
            AppendMenuW(menu, MF_STRING, i + 1, wide(act.label()).as_ptr());
        }
        if let Some(act) = shell::track(self.hwnd, menu, point).checked_sub(1).and_then(|i| acts.get(i)) {
            // The menu loop may show another entry.
            if self.field(row) == Some((shown.clone(), own)) {
                self.field_act(&shown, *act);
            }
        }
    }

    fn peer(&self, row: usize) -> Option<ActivePeer> {
        self.pane.active.borrow().get(row).cloned()
    }

    unsafe fn copy_peer(&self, row: Option<usize>) -> bool {
        row.and_then(|row| self.peer(row)).map(|peer| self.copy(&peer.copy)).is_some()
    }

    pub(super) unsafe fn peer_menu(&self, location: LPARAM) {
        let place = menu_target(self.pane.peers, location, self.scale.get().px(16));
        let Some((peer, point)) = place.and_then(|(row, point)| Some((self.peer(row)?, point))) else { return };
        let menu = CreatePopupMenu();
        AppendMenuW(menu, MF_STRING, 1, wide(Action::Copy.label()).as_ptr());
        // The peers can change while the menu is open.
        if shell::track(self.hwnd, menu, point) == 1 {
            self.copy(&peer.copy);
        }
    }

    pub(super) unsafe fn peers_notify(&self, lparam: LPARAM) -> LRESULT {
        let cells = |row| self.peer(row).map(|peer| peer.cells.to_vec());
        match (*(lparam as *const NMHDR)).code {
            NM_CUSTOMDRAW => return self.cells_draw(self.pane.peers, &*(lparam as *const NMCUSTOMDRAW), cells),
            LVN_GETDISPINFOW => cell_text(&mut (*(lparam as *mut NMLVDISPINFOW)).item, cells),
            _ => (),
        }
        0
    }

    pub(super) unsafe fn fields_notify(&self, lparam: LPARAM) -> LRESULT {
        match (*(lparam as *const NMHDR)).code {
            NM_CUSTOMDRAW => {
                let cells = |row| self.field(row).map(|(s, _)| vec![s.name.clone(), s.line()]);
                return self.cells_draw(self.pane.fields, &*(lparam as *const NMCUSTOMDRAW), cells);
            }
            NM_DBLCLK => _ = self.activate_field(),
            LVN_GETDISPINFOW => {
                let cells = |row| self.field(row).map(|(s, _)| vec![s.name, s.value]);
                cell_text(&mut (*(lparam as *mut NMLVDISPINFOW)).item, cells);
            }
            _ => (),
        }
        0
    }

    /// Draw a row of a table that only has text.
    unsafe fn cells_draw(
        &self,
        list: HWND,
        draw: &NMCUSTOMDRAW,
        cells: impl Fn(usize) -> Option<Vec<String>>,
    ) -> LRESULT {
        if draw.dwDrawStage == CDDS_PREPAINT {
            return CDRF_NOTIFYITEMDRAW as _;
        }
        let row = draw.dwItemSpec;
        let Some(cells) = cells(row).filter(|_| draw.dwDrawStage == CDDS_ITEMPREPAINT) else {
            return CDRF_DODEFAULT as _;
        };
        let dc = draw.hdc;
        let saved = SaveDC(dc);
        let s = self.scale.get();
        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        if clip_row(list, header, draw) {
            let selected = SendMessageW(list, LVM_GETITEMSTATE, row, LVIS_SELECTED as isize) != 0;
            let hot = SendMessageW(list, LVM_GETHOTITEM, 0, 0) as usize == row;
            fill(dc, draw.rc, row_color(Tone::Plain, selected, hot));
            for (i, value) in cells.iter().enumerate() {
                let Some(r) = cell_rect(header, draw.rc, i, s) else { continue };
                if r.right > r.left {
                    draw_text(dc, self.fonts.borrow().normal, INK, r, value, false);
                }
            }
        }
        RestoreDC(dc, saved);
        CDRF_SKIPDEFAULT as _
    }

    pub(super) unsafe fn refresh_detail(&self) {
        let pane = &self.pane;
        self.update_fields();
        let tabs = pane.detail.borrow().as_ref().map(|d| d.borrow().tabs().map(|(tab, _)| tab).collect::<Vec<_>>());
        if tabs.is_some_and(|tabs| tabs != *pane.shown.borrow() || pane.tab() != pane.selected_tab()) {
            self.layout(false);
        }
        InvalidateRect(pane.tree, null(), 0);
        if IsWindowVisible(pane.tree) == 0 {
            InvalidateRect(self.hwnd, &pane.body.get(), 0);
        }
    }

    pub(super) unsafe fn refresh_download(&self) {
        match self.pane.tab() {
            Some(Tab::Details | Tab::Peers) => self.update_fields(),
            Some(Tab::Files) => {
                InvalidateRect(self.pane.tree, null(), 0);
            }
            _ => (),
        }
    }

    pub(super) unsafe fn loading_frame(&self) {
        let pane = &self.pane;
        if !pane.loading() || IsWindowVisible(pane.tree) == 0 {
            return;
        }
        let frame = pane.loading_frame.get();
        pane.loading_frame.set(frame.wrapping_add(1));
        if frame == 0 {
            pane.previous.take();
            pane.list();
        } else {
            let mut rect = self.spinner_bounds();
            InflateRect(&mut rect, 2, 2);
            InvalidateRect(pane.tree, &rect, 0);
        }
    }

    unsafe fn spinner_bounds(&self) -> RECT {
        let list = self.pane.tree;
        let body = list_body(list, SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND);
        let x = (body.left + body.right) / 2;
        let y = (body.top + body.bottom) / 2;
        let r = self.scale.get().px(12);
        RECT { left: x - r, top: y - r, right: x + r, bottom: y + r }
    }

    unsafe fn draw_loading(&self, dc: HDC) {
        let list = self.pane.tree;
        let body = list_body(list, SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND);
        let saved = SaveDC(dc);
        IntersectClipRect(dc, body.left, body.top, body.right, body.bottom);
        fill(dc, body, rgb(255, 255, 255));
        let bounds = self.spinner_bounds();
        let s = self.scale.get();
        let dot = s.px(4);
        let radius = (bounds.right - bounds.left - dot) as f32 / 2.;
        SelectObject(dc, GetStockObject(NULL_PEN));
        SelectObject(dc, GetStockObject(DC_BRUSH));
        for i in 0..8 {
            let a = ((self.pane.loading_frame.get() % 8 + i) as f32) * std::f32::consts::FRAC_PI_4;
            let x = bounds.left + (radius * (1. + a.cos())).round() as i32;
            let y = bounds.top + (radius * (1. + a.sin())).round() as i32;
            SetDCBrushColor(dc, rgb(209 - 25 * i, 225 - 20 * i, 245 - 8 * i));
            Ellipse(dc, x, y, x + dot, y + dot);
        }
        RestoreDC(dc, saved);
    }

    pub(super) unsafe fn filter_tree(&self) {
        let query = text(self.pane.filter);
        self.pane.with_tree(|tree| tree.filter(&query));
        select_in(self.pane.tree, None);
        self.pane.list();
        if !self.pane.rows.borrow().is_empty() {
            SendMessageW(self.pane.tree, LVM_ENSUREVISIBLE, 0, 0);
        }
    }

    /// Handle arrows and check boxes. Other presses select as usual.
    pub(super) unsafe fn tree_press(&self, x: i32, y: i32) -> bool {
        let pane = &self.pane;
        if pane.with_tree(|tree| tree.is_dir(0)) == Some(false) {
            return false;
        }
        let mut hit = LVHITTESTINFO { pt: POINT { x, y }, ..Default::default() };
        let row = SendMessageW(pane.tree, LVM_SUBITEMHITTEST, 0, (&mut hit as *mut LVHITTESTINFO) as isize);
        let Some((row, node)) = usize::try_from(row).ok().and_then(|row| Some((row, pane.node(row)?))) else {
            return false;
        };
        let mut bounds = RECT::default();
        SendMessageW(pane.tree, LVM_GETITEMRECT, row, &mut bounds as *mut _ as isize);
        let s = self.scale.get();
        let width = SendMessageW(pane.tree, LVM_GETCOLUMNWIDTH, 0, 0) as i32;
        let start = bounds.left + s.px(6 + pane.with_tree(|tree| indent(tree, node)).unwrap_or(0));
        if x - bounds.left >= width || x < start || x >= start + s.px(ARROW + CHECK) {
            return false;
        }
        SetFocus(pane.tree);
        select_in(pane.tree, Some(row));
        if x >= start + s.px(ARROW) {
            pane.with_tree(|tree| tree.toggle(node));
            InvalidateRect(pane.tree, null(), 0);
        } else {
            self.open_node(node, None);
        }
        true
    }

    unsafe fn open_node(&self, node: usize, open: Option<bool>) {
        self.pane.with_tree(|tree| {
            let open = open.unwrap_or(!tree.is_open(node));
            tree.open(node, open);
        });
        self.pane.list();
    }

    pub(super) unsafe fn tree_key(&self, key: u16) -> bool {
        let Some(node) = selected_in(self.pane.tree).and_then(|row| self.pane.node(row)) else { return false };
        match key {
            VK_SPACE => {
                self.pane.with_tree(|tree| tree.toggle(node));
                InvalidateRect(self.pane.tree, null(), 0);
            }
            VK_LEFT | VK_RIGHT => self.open_node(node, Some(key == VK_RIGHT)),
            VK_RETURN => self.activate_node(node),
            _ => return false,
        }
        true
    }

    unsafe fn activate_node(&self, node: usize) {
        if self.pane.with_tree(|tree| tree.is_dir(node)) == Some(true) {
            self.open_node(node, None);
        } else {
            self.node_event(node, Action::Reveal);
        }
    }

    fn node_event(&self, node: usize, action: Action) {
        if let Some(id) = self.pane.detail.borrow().as_ref().map(|d| d.borrow().id) {
            self.bus.send(Event::Node(id, node, action));
        }
    }

    pub(super) unsafe fn tree_menu(&self, location: LPARAM) {
        let pane = &self.pane;
        let Some((row, point)) = menu_target(pane.tree, location, self.scale.get().px(16)) else { return };
        let Some(node) = pane.node(row) else { return };
        let Some(actions) = pane.with_tree(|tree| tree.actions(node)) else { return };
        let shown = pane.detail.borrow().clone();
        let add = shown.as_ref().map(|d| d.borrow().add_options(node)).unwrap_or_default();
        let (menu, actions) = row_popup(&actions, &self.view.borrow().download_options, &add, None);
        let id = shell::track(self.hwnd, menu, point);
        // The menu loop may show another entry.
        let same = matches!((&shown, &*pane.detail.borrow()), (Some(a), Some(b)) if std::rc::Rc::ptr_eq(a, b));
        if let Some(&action) = id.checked_sub(1).and_then(|i| actions.get(i)).filter(|_| same) {
            self.node_event(node, action);
        }
    }

    pub(super) unsafe fn tree_notify(&self, lparam: LPARAM) -> LRESULT {
        match (*(lparam as *const NMHDR)).code {
            NM_CUSTOMDRAW => return self.tree_draw(&*(lparam as *const NMCUSTOMDRAW)),
            NM_DBLCLK => {
                if let Some(node) = selected_in(self.pane.tree).and_then(|row| self.pane.node(row)) {
                    self.activate_node(node);
                }
            }
            LVN_ITEMCHANGED => {
                let change = &*(lparam as *const NMLISTVIEW);
                if change.uNewState & !change.uOldState & LVIS_SELECTED != 0 {
                    let node = self.pane.node(change.iItem as usize);
                    let path = node.and_then(|n| self.pane.with_tree(|t| (!t.is_dir(n)).then(|| t.paths(n).pop())));
                    if let Some(path) = path.flatten().flatten() {
                        self.preview.expect(path.rsplit('/').next().unwrap());
                    }
                }
            }
            LVN_GETDISPINFOW => {
                // Rows draw themselves. ListView reuses its buffer, so clear it.
                let item = &mut (*(lparam as *mut NMLVDISPINFOW)).item;
                if item.mask & LVIF_TEXT != 0 && !item.pszText.is_null() && item.cchTextMax > 0 {
                    *item.pszText = 0;
                }
            }
            _ => (),
        }
        0
    }

    unsafe fn tree_draw(&self, draw: &NMCUSTOMDRAW) -> LRESULT {
        if draw.dwDrawStage == CDDS_PREPAINT {
            if self.pane.loading() && self.pane.previous.borrow().is_none() {
                self.draw_loading(draw.hdc);
                return CDRF_SKIPDEFAULT as _;
            }
            return CDRF_NOTIFYITEMDRAW as _;
        }
        let list = self.pane.tree;
        let row = draw.dwItemSpec;
        let (detail, previous) = (self.pane.detail.borrow(), self.pane.previous.borrow());
        let (detail, node) = match &*previous {
            Some((detail, rows)) => (Some(detail), rows.get(row).map(|&n| n as usize)),
            None => (detail.as_ref(), self.pane.node(row)),
        };
        let Some(detail) = detail.map(|d| d.borrow()) else { return CDRF_DODEFAULT as _ };
        let (Some(node), Some(tree)) = (node, detail.tree()) else { return CDRF_DODEFAULT as _ };
        if draw.dwDrawStage != CDDS_ITEMPREPAINT {
            return CDRF_DODEFAULT as _;
        }
        let selected = SendMessageW(list, LVM_GETITEMSTATE, row, LVIS_SELECTED as isize) != 0;
        let hot = SendMessageW(list, LVM_GETHOTITEM, 0, 0) as usize == row;
        let dc = draw.hdc;
        let saved = SaveDC(dc);
        let fonts = self.fonts.borrow();
        let s = self.scale.get();
        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        if !clip_row(list, header, draw) {
            RestoreDC(dc, saved);
            return CDRF_SKIPDEFAULT as _;
        }
        let tone = if tree.state(node).is_some() { Tone::Green } else { Tone::Plain };
        fill(dc, draw.rc, row_color(tone, selected, hot));
        SetBkMode(dc, TRANSPARENT as i32);
        SelectObject(dc, fonts.normal);
        for i in 0..COLUMNS.len() {
            let Some(mut r) = cell_rect(header, draw.rc, i, s) else { continue };
            let value = match i {
                0 => tree.name(node).to_owned(),
                1 => tree.size(node),
                2 => {
                    if let Some(bar) = tree.bar(node) {
                        draw_bar(dc, s, fonts.small, r, &bar);
                    }
                    continue;
                }
                _ => tree.priority(node).to_owned(),
            };
            if i == 0 {
                let cell = SaveDC(dc);
                IntersectClipRect(dc, r.left, r.top, r.right.max(r.left), r.bottom);
                r.left += s.px(indent(tree, node));
                if tree.is_dir(node) {
                    let arrow = if tree.is_open(node) { "\u{e70d}" } else { "\u{e76c}" };
                    let bounds = RECT { right: r.left + s.px(12), ..r };
                    draw_text(dc, fonts.badge, INK, bounds, arrow, true);
                }
                if tree.is_dir(0) {
                    r.left += s.px(ARROW);
                    draw_check(self.pane.theme(s), dc, r, tree.check(node));
                    r.left += s.px(CHECK);
                }
                self.draw_kind(dc, r, tree.is_dir(node));
                r.left += s.px(ICON_SLOT);
                RestoreDC(dc, cell);
            }
            if r.right > r.left {
                SetTextColor(dc, INK);
                let align = if i == 1 { DT_RIGHT } else { DT_LEFT };
                let format = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS | align;
                DrawTextW(dc, wide(&value).as_ptr(), -1, &mut r, format);
            }
        }
        RestoreDC(dc, saved);
        CDRF_SKIPDEFAULT as _
    }

    /// Without a position, test where the pointer is now.
    pub(super) unsafe fn over_divider(&self, y: Option<i32>) -> bool {
        if !self.view.borrow().pane {
            return false;
        }
        let y = y.unwrap_or_else(|| {
            let mut point = POINT::default();
            GetCursorPos(&mut point);
            ScreenToClient(self.hwnd, &mut point);
            if point.x < self.scale.get().px(self.side() + MARGIN) {
                -1
            } else {
                point.y
            }
        });
        let top = self.pane.top.get();
        (top - self.scale.get().px(GAP)..top).contains(&y)
    }

    pub(super) unsafe fn grab_divider(&self, y: i32) {
        self.pane.grab.set(y - self.pane.top.get());
        SetCapture(self.hwnd);
    }

    pub(super) unsafe fn drag_divider(&self, y: i32) {
        let s = self.scale.get();
        let (_, h) = self.client();
        let top = if self.view.borrow().search { 89 } else { 58 };
        let bottom = s.px(h - PANE_FOOT);
        let wanted = (bottom - y + self.pane.grab.get()) * 96 / s.0 + GAP;
        let size = wanted.clamp(130, (h - top - PANE_FOOT - 100).max(130));
        if self.pane.size.replace(size) != size {
            self.layout(false);
            self.flush();
        }
    }
}

/// Deep directories stop indenting before they leave the column.
fn indent(tree: &Tree, node: usize) -> i32 {
    tree.depth(node).min(12) as i32 * INDENT
}

#[test]
fn changing_rows_keeps_the_tree_visible_and_animates_only_pending_reads() {
    use crate::detail::Files;
    use nova_core::{FileEntry, FolderFile, Hit};

    unsafe extern "system" fn forward(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, data: usize) -> LRESULT {
        if msg == WM_NOTIFY {
            return (*(data as *const Win)).notify(l);
        }
        DefSubclassProc(h, msg, w, l)
    }
    let detail = |id, files| {
        let hit =
            Hit { index_id: "library".into(), index_name: "Music".into(), version: None, file: FileEntry::default() };
        Shared::new(Detail::new(id, Some(hit), vec![], files).into())
    };
    let loaded =
        |name: &str| Files::Tree(Box::new(Tree::new(name.into(), vec![FolderFile::new("song", 12)], vec![None])));
    unsafe {
        let mut ui = offscreen_window();
        let (tx, rx) = mpsc::channel();
        ui.bus = Bus(Arc::new(move |e| {
            let _ = tx.send(e);
        }));
        assert_ne!(SetWindowSubclass(ui.hwnd, Some(forward), 1, &ui as *const _ as usize), 0);
        {
            let mut v = ui.view.borrow_mut();
            v.pane = true;
            let cells = ["Album", "", "", "", ""].map(String::from);
            v.rows = crate::rows::Rows::from(vec![Row { cells, ..Default::default() }; 2]).into();
        }
        SendMessageW(ui.table, LVM_SETITEMCOUNT, 2, 0);
        ui.layout(true);
        select_in(ui.table, Some(0));
        ui.detail(Some(&detail(1, loaded("One"))));
        let list = ui.pane.tree;
        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        let shown = || IsWindowVisible(list) != 0 && IsWindowVisible(header) != 0;
        assert!(shown());
        let _ = rx.try_iter().count();
        select_in(ui.table, Some(1));
        let rows = rx
            .try_iter()
            .filter_map(|e| match e {
                Event::Select(row) if ui.selection_current(row) => Some(row),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(rows, [Some(1)], "a temporary deselection cleared the lower pane");

        let pending = detail(2, Files::Loading(2));
        ui.detail(Some(&pending));
        assert!(shown() && ui.pane.rows.borrow().is_empty());
        ui.loading_frame();
        let target = GetDC(list);
        let dc = CreateCompatibleDC(target);
        let mut rect = RECT::default();
        GetClientRect(list, &mut rect);
        let bitmap = CreateCompatibleBitmap(target, rect.right, rect.bottom);
        let old = SelectObject(dc, bitmap);
        let frame = || {
            SendMessageW(list, WM_PRINTCLIENT, dc as usize, PRF_CLIENT as isize);
            let r = ui.spinner_bounds();
            let mut pixels = Vec::new();
            for y in r.top..r.bottom {
                for x in r.left..r.right {
                    pixels.push(GetPixel(dc, x, y));
                }
            }
            pixels
        };
        let first = frame();
        ui.loading_frame();
        assert_ne!(first, frame(), "the waiting list should paint an animated spinner");
        pending.borrow_mut().files = loaded("Two");
        ui.detail(Some(&pending));
        assert!(shown());
        assert_eq!(ui.pane.rows.borrow().len(), 2);
        assert!(frame().iter().all(|&pixel| pixel == rgb(255, 255, 255)));
        ui.detail(Some(&detail(3, loaded("Three"))));
        assert!(shown() && !ui.pane.loading());
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(list, target);
        DestroyWindow(ui.hwnd);
    }
}
