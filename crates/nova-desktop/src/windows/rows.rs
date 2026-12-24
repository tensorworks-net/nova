//! The table of names, types and values in a form.
use super::*;
use crate::metadata::{decode, encode, Entry, Pick, Picks, Table, ANSWERS};

const NAME: usize = 501;
const KIND: usize = 502;
const VALUE: usize = 503;
const ANSWER: usize = 504;
pub(super) const REMOVE: usize = 505;
pub(super) const ADD: usize = 506;
/// A value to pick from a list or to type.
const PICK: usize = 507;
const REMOVED: u32 = WM_APP + 4;
pub(super) const HEIGHT: i32 = 214;
const PITCH: i32 = 33;
const PAD: i32 = 8;

struct Line {
    name: HWND,
    kind: HWND,
    value: HWND,
    pick: HWND,
    answer: HWND,
    remove: HWND,
    /// What the list of kinds offers.
    kinds: RefCell<Vec<usize>>,
    /// The option whose values can be picked.
    field: Cell<Option<usize>>,
}

struct Rows {
    table: Table,
    picks: Picks,
    font: HFONT,
    scale: Scale,
    /// Without the frame and the scroll bar.
    width: i32,
    add: HWND,
    top: Cell<i32>,
    lines: RefCell<Vec<Line>>,
}

impl Line {
    fn windows(&self) -> [HWND; 6] {
        [self.name, self.kind, self.value, self.answer, self.remove, self.pick]
    }

    unsafe fn picked(&self) -> usize {
        let i = SendMessageW(self.kind, CB_GETCURSEL, 0, 0).max(0) as usize;
        self.kinds.borrow().get(i).copied().unwrap_or_default()
    }

    /// Select a kind, among those that go with it.
    unsafe fn offer(&self, table: Table, kind: usize) {
        let kinds = table.kinds(kind);
        let ids: Vec<_> = kinds.iter().map(|(id, _)| *id).collect();
        let at = ids.iter().position(|id| *id == kind).unwrap_or_default();
        if *self.kinds.borrow() != ids {
            SendMessageW(self.kind, CB_RESETCONTENT, 0, 0);
            for (_, name) in kinds {
                SendMessageW(self.kind, CB_ADDSTRING, 0, wide(name).as_ptr() as isize);
            }
            self.kinds.replace(ids);
        }
        SendMessageW(self.kind, CB_SETCURSEL, at, 0);
    }

    fn field<'a>(&self, picks: &'a Picks) -> Option<&'a Pick> {
        picks.options().get(self.field.get()?)
    }

    fn has_list(&self, picks: &Picks) -> bool {
        self.field(picks).is_some_and(|f| !f.values.is_empty())
    }

    /// Offer the values of a field. One that is typed already stays, unless it was from another list.
    unsafe fn set_field(&self, picks: &Picks, to: Option<usize>, value: Option<&str>) {
        let old = self.field(picks);
        let typed = text(if self.has_list(picks) { self.pick } else { self.value });
        let typed = if old.is_some_and(|f| f.value(&typed) != typed || f.values.iter().any(|(v, _)| *v == typed)) {
            String::new()
        } else {
            typed
        };
        self.field.set(to);
        let new = self.field(picks);
        SendMessageW(self.pick, CB_RESETCONTENT, 0, 0);
        SendMessageW(self.pick, WM_SETREDRAW, 0, 0);
        for (_, label) in new.iter().flat_map(|f| &f.values) {
            SendMessageW(self.pick, CB_ADDSTRING, 0, wide(label).as_ptr() as isize);
        }
        SendMessageW(self.pick, WM_SETREDRAW, 1, 0);
        let value = value.unwrap_or(&typed);
        let value = new.map_or(value, |f| f.value_label(value));
        let input = FindWindowExW(self.pick, null_mut(), w!("Edit"), null());
        for edit in [self.value, input] {
            SetWindowTextW(edit, wide(value).as_ptr());
        }
    }

    unsafe fn show_value(&self, table: Table, picks: &Picks) {
        let kind = self.picked();
        let answers = table.has_answers(kind);
        let listed = !answers && self.has_list(picks);
        SendMessageW(self.value, EM_SETCUEBANNER, 1, wide(table.example(kind)).as_ptr() as isize);
        ShowWindow(self.value, if table.has_values() && !answers && !listed { SW_SHOWNA } else { SW_HIDE });
        ShowWindow(self.pick, if listed { SW_SHOWNA } else { SW_HIDE });
        ShowWindow(self.answer, if answers { SW_SHOWNA } else { SW_HIDE });
    }

    unsafe fn read(&self, table: Table, picks: &Picks) -> Entry {
        let kind = self.picked();
        let value = if table.has_answers(kind) {
            ANSWERS[SendMessageW(self.answer, CB_GETCURSEL, 0, 0).max(0) as usize].into()
        } else if let Some(field) = self.field(picks).filter(|f| !f.values.is_empty()) {
            field.value(&text(self.pick))
        } else {
            text(self.value)
        };
        Entry { name: picks.key(&text(self.name)), kind, value }
    }
}

impl Rows {
    unsafe fn line(&self, panel: HWND, entry: &Entry) -> Line {
        let s = self.scale;
        let edit = |id, text: &str| {
            let edit = child(panel, w!("EDIT"), id, ES_AUTOHSCROLL as u32, WS_EX_CLIENTEDGE);
            SendMessageW(edit, EM_SETLIMITTEXT, 0, 0);
            SetWindowTextW(edit, wide(text).as_ptr());
            edit
        };
        let combo = |id, items: &[&str], selected: usize| {
            // Values can be typed as well.
            let style = if id == PICK { CBS_DROPDOWN | CBS_AUTOHSCROLL | CBS_HASSTRINGS } else { CBS_DROPDOWNLIST };
            let combo = child(panel, w!("COMBOBOX"), id, WS_VSCROLL | style as u32, 0);
            set_font(combo, self.font);
            SendMessageW(combo, CB_SETITEMHEIGHT, usize::MAX, s.px(19) as isize);
            for item in items {
                SendMessageW(combo, CB_ADDSTRING, 0, wide(item).as_ptr() as isize);
            }
            SendMessageW(combo, CB_SETCURSEL, selected, 0);
            combo
        };
        // Tab follows the order of creation.
        let name = child(
            panel,
            w!("COMBOBOX"),
            NAME,
            WS_VSCROLL | (CBS_DROPDOWN | CBS_AUTOHSCROLL | CBS_HASSTRINGS) as u32,
            0,
        );
        set_font(name, self.font);
        SendMessageW(name, CB_SETITEMHEIGHT, usize::MAX, s.px(19) as isize);
        SendMessageW(name, CB_SETDROPPEDWIDTH, s.px(245) as usize, 0);
        for option in self.picks.options() {
            SendMessageW(name, CB_ADDSTRING, 0, wide(&option.label).as_ptr() as isize);
        }
        // Select by key, never by a case-insensitive prefix match against the visible name.
        if let Some(i) = self.picks.options().iter().position(|p| p.key == entry.name) {
            SendMessageW(name, CB_SETCURSEL, i, 0);
        } else if !entry.name.is_empty() {
            let input = FindWindowExW(name, null_mut(), w!("Edit"), null());
            SetWindowTextW(input, wide(self.picks.label(&entry.name)).as_ptr());
        }
        let line = Line {
            name,
            kind: combo(KIND, &[], 0),
            value: edit(VALUE, &entry.value),
            pick: combo(PICK, &[], 0),
            answer: combo(ANSWER, &ANSWERS, ANSWERS.iter().position(|a| *a == entry.value).unwrap_or_default()),
            remove: button(panel, REMOVE, "×", (BS_PUSHBUTTON | BS_NOTIFY) as u32),
            kinds: RefCell::default(),
            field: Cell::default(),
        };
        line.offer(self.table, entry.kind);
        let field = self.picks.options().iter().position(|p| p.key == entry.name);
        line.set_field(&self.picks, field, Some(&entry.value));
        for h in [line.value, line.remove] {
            set_font(h, self.font);
        }
        SetWindowPos(self.add, line.remove, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        line.show_value(self.table, &self.picks);
        for h in [line.name, line.kind, line.remove] {
            ShowWindow(h, SW_SHOWNA);
        }
        line
    }

    fn columns(&self) -> [(i32, i32); 3] {
        let end = self.width - PAD - 30;
        let (name, kind) = if self.table.has_values() { (172, 96) } else { (end - PAD - 156, 150) };
        let value = PAD + name + kind + 12;
        [(PAD, name), (PAD + name + 6, kind), (value, end - value - 6)]
    }

    unsafe fn place(&self, panel: HWND) {
        let s = self.scale;
        let lines = self.lines.borrow();
        let mut area = RECT::default();
        GetClientRect(panel, &mut area);
        let all = s.px(PAD * 2 + PITCH * lines.len() as i32 + 26);
        self.top.set(self.top.get().min(all - area.bottom).max(0));
        let info = SCROLLINFO {
            cbSize: size_of::<SCROLLINFO>() as u32,
            fMask: SIF_RANGE | SIF_PAGE | SIF_POS | SIF_DISABLENOSCROLL,
            nMax: all - 1,
            nPage: area.bottom as u32,
            nPos: self.top.get(),
            ..Default::default()
        };
        SetScrollInfo(panel, SB_VERT, &info, 1);
        SendMessageW(panel, WM_SETREDRAW, 0, 0);
        let put = |h: HWND, (x, w): (i32, i32), y: i32, height: i32| {
            MoveWindow(h, s.px(x), s.px(y) - self.top.get(), s.px(w), s.px(height), 0);
        };
        let [name, kind, value] = self.columns();
        for (i, line) in lines.iter().enumerate() {
            let y = PAD + PITCH * i as i32;
            put(line.name, name, y, 230);
            // The height of a closed list comes from its items. This is for the open one.
            put(line.kind, kind, y, 230);
            put(line.value, value, y, 25);
            put(line.pick, value, y, 230);
            put(line.answer, value, y, 230);
            put(line.remove, (self.width - PAD - 26, 26), y, 25);
        }
        put(self.add, (PAD, 116), PAD + PITCH * lines.len() as i32, 26);
        SendMessageW(panel, WM_SETREDRAW, 1, 0);
        RedrawWindow(panel, null(), null_mut(), RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN);
    }

    unsafe fn scroll(&self, panel: HWND, top: i32) {
        if self.top.replace(top.max(0)) != top {
            self.place(panel);
        }
    }

    /// Scroll to the control that got the focus.
    unsafe fn reveal(&self, panel: HWND, control: HWND) {
        let (mut r, mut area) = (RECT::default(), RECT::default());
        GetClientRect(panel, &mut area);
        GetWindowRect(control, &mut r);
        MapWindowPoints(null_mut(), panel, (&mut r as *mut RECT).cast(), 2);
        let pad = self.scale.px(PAD);
        let by = (r.bottom + pad - area.bottom).max(0) + (r.top - pad).min(0);
        if by != 0 {
            self.scroll(panel, self.top.get() + by);
        }
    }

    unsafe fn command(&self, panel: HWND, id: usize, code: u32, control: HWND) {
        match (id, code) {
            (ADD, BN_CLICKED) => {
                let line = self.line(panel, &Entry::default());
                let name = line.name;
                self.lines.borrow_mut().push(line);
                self.place(panel);
                SetFocus(name);
                self.reveal(panel, self.add);
            }
            // The button is still handling its press.
            (REMOVE, BN_CLICKED) => _ = PostMessageW(panel, REMOVED, 0, control as isize),
            (NAME, CBN_SELCHANGE) => {
                let lines = self.lines.borrow();
                let Some(line) = lines.iter().find(|l| l.name == control) else { return };
                let i = SendMessageW(control, CB_GETCURSEL, 0, 0) as usize;
                if let Some(option) = self.picks.options().get(i) {
                    line.offer(self.table, option.kind);
                    line.set_field(&self.picks, Some(i), None);
                    line.show_value(self.table, &self.picks);
                }
            }
            // A name that is typed offers the same.
            (NAME, CBN_EDITCHANGE) if self.table == Table::Filters => {
                let lines = self.lines.borrow();
                let Some(line) = lines.iter().find(|l| l.name == control) else { return };
                let typed = text(control);
                let i = self.picks.options().iter().position(|p| p.label.eq_ignore_ascii_case(typed.trim()));
                if i != line.field.get() {
                    line.offer(self.table, i.map_or(0, |i| self.picks.options()[i].kind));
                    line.set_field(&self.picks, i, None);
                    line.show_value(self.table, &self.picks);
                }
            }
            (KIND, CBN_SELCHANGE) => {
                let lines = self.lines.borrow();
                let Some(line) = lines.iter().find(|l| l.kind == control) else { return };
                line.show_value(self.table, &self.picks);
                if self.table.has_answers(line.picked()) && SendMessageW(line.answer, CB_GETCURSEL, 0, 0) < 1 {
                    SendMessageW(line.answer, CB_SETCURSEL, 1, 0);
                }
            }
            (VALUE, EN_SETFOCUS) | (NAME | KIND | PICK | ANSWER, CBN_SETFOCUS) | (REMOVE | ADD, BN_SETFOCUS) => {
                self.reveal(panel, control)
            }
            _ => (),
        }
    }

    unsafe fn remove(&self, panel: HWND, button: HWND) {
        let Some(at) = self.lines.borrow().iter().position(|l| l.remove == button) else { return };
        let line = self.lines.borrow_mut().remove(at);
        // Keep the keyboard in the table.
        let next = self.lines.borrow().get(at).map_or(self.add, |l| l.name);
        SetFocus(next);
        for h in line.windows() {
            DestroyWindow(h);
        }
        self.place(panel);
    }
}

unsafe extern "system" fn rows_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let owned = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Rows;
    let Some(rows) = owned.as_ref() else { return DefWindowProcW(hwnd, msg, w, l) };
    match msg {
        WM_COMMAND => rows.command(hwnd, w & 0xffff, (w >> 16) as u32, l as HWND),
        REMOVED => rows.remove(hwnd, l as HWND),
        WM_SETFOCUS => {
            // A field with a name waits for its value.
            let first = rows.lines.borrow().first().map(|l| {
                if GetWindowTextLengthW(l.name) == 0 || !rows.table.has_values() {
                    l.name
                } else if rows.table.has_answers(l.picked()) {
                    l.answer
                } else if l.has_list(&rows.picks) {
                    l.pick
                } else {
                    l.value
                }
            });
            let target = first.unwrap_or(rows.add);
            SetFocus(target);
        }
        WM_MOUSEWHEEL => {
            let by = rows.scale.px(PITCH) * (w >> 16) as i16 as i32 / 120;
            rows.scroll(hwnd, rows.top.get() - by);
        }
        WM_VSCROLL => {
            let mut info = SCROLLINFO { cbSize: size_of::<SCROLLINFO>() as u32, fMask: SIF_ALL, ..Default::default() };
            GetScrollInfo(hwnd, SB_VERT, &mut info);
            let (at, line, page) = (rows.top.get(), rows.scale.px(PITCH), info.nPage as i32);
            match (w & 0xffff) as i32 {
                SB_LINEUP => rows.scroll(hwnd, at - line),
                SB_LINEDOWN => rows.scroll(hwnd, at + line),
                SB_PAGEUP => rows.scroll(hwnd, at - page),
                SB_PAGEDOWN => rows.scroll(hwnd, at + page),
                SB_THUMBTRACK | SB_THUMBPOSITION => rows.scroll(hwnd, info.nTrackPos),
                _ => (),
            }
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(owned));
            return DefWindowProcW(hwnd, msg, w, l);
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

/// Add the table to a form, with its headings.
pub(super) unsafe fn add_table(
    dlg: HWND,
    s: Scale,
    font: HFONT,
    id: usize,
    (left, y, width): (i32, i32, i32),
    (table, text, picks): (Table, &str, Picks),
    labels: &mut Vec<HWND>,
) -> HWND {
    // Registering it again changes nothing.
    RegisterClassExW(&WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        hInstance: GetModuleHandleW(null()),
        lpszClassName: w!("NovaRows"),
        lpfnWndProc: Some(rows_proc),
        hbrBackground: GetSysColorBrush(COLOR_WINDOW),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..Default::default()
    });
    let style = WS_VISIBLE | WS_VSCROLL | WS_CLIPCHILDREN;
    let panel = child(dlg, w!("NovaRows"), id, style, WS_EX_CLIENTEDGE | WS_EX_CONTROLPARENT);
    s.place(panel, left, y + 23, width, HEIGHT);
    let mut area = RECT::default();
    GetClientRect(panel, &mut area);
    let add = button(panel, ADD, table.add_label(), WS_VISIBLE | (BS_PUSHBUTTON | BS_NOTIFY) as u32);
    set_font(add, font);
    let width = area.right * 96 / s.0;
    let rows = Rows { table, picks, font, scale: s, width, add, top: Cell::new(0), lines: RefCell::default() };
    for ((x, w), name) in rows.columns().into_iter().zip(table.headings()) {
        if name != "Value" || table.has_values() {
            labels.push(static_text(dlg, s, font, name, (left + 2 + x, y, w, 20)));
        }
    }
    for entry in decode(text) {
        let line = rows.line(panel, &entry);
        rows.lines.borrow_mut().push(line);
    }
    rows.place(panel);
    SetWindowLongPtrW(panel, GWLP_USERDATA, Box::into_raw(Box::new(rows)) as isize);
    panel
}

pub(super) unsafe fn read_table(panel: HWND) -> String {
    let rows = &*(GetWindowLongPtrW(panel, GWLP_USERDATA) as *const Rows);
    let read = rows.lines.borrow().iter().map(|l| l.read(rows.table, &rows.picks)).collect::<Vec<_>>();
    encode(&read)
}

#[test]
fn rows_are_added_removed_and_read() {
    unsafe {
        register_form();
        let form = child_free_form();
        let entry = |name: &str, kind, value: &str| Entry { name: name.into(), kind, value: value.into() };
        let shown = [entry("genre", 0, "Ambient & dub"), entry("live", 2, "No"), entry("rating", 1, "8.5")];
        let font = GetStockObject(DEFAULT_GUI_FONT);
        let mut labels = vec![];
        let text = encode(&shown);
        let area = (20, 10, 544);
        let panel = add_table(
            form,
            Scale(96),
            font,
            10,
            area,
            (Table::Values, &text, Picks::new(Table::Values, &shown, None)),
            &mut labels,
        );
        assert_eq!((decode(&read_table(panel)), labels.len()), (shown.to_vec(), 3));
        let rows = &*(GetWindowLongPtrW(panel, GWLP_USERDATA) as *const Rows);
        let line = |i: usize| rows.lines.borrow()[i].windows();
        let shows = |h: HWND| GetWindowLongW(h, GWL_STYLE) as u32 & WS_VISIBLE != 0;
        assert_eq!([0, 1].map(|i| (shows(line(i)[2]), shows(line(i)[3]))), [(true, false), (false, true)]);

        // A text that becomes a yes or no starts at Yes.
        SendMessageW(line(0)[1], CB_SETCURSEL, 2, 0);
        rows.command(panel, KIND, CBN_SELCHANGE, line(0)[1]);
        assert_eq!(decode(&read_table(panel))[0], entry("genre", 2, "Yes"));
        SendMessageW(line(1)[4], BM_CLICK, 0, 0);
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, panel, 0, 0, PM_REMOVE) != 0 {
            DispatchMessageW(&msg);
        }
        assert_eq!(decode(&read_table(panel)).iter().map(|e| e.name.clone()).collect::<Vec<_>>(), ["genre", "rating"]);

        for i in 0..9 {
            SendMessageW(rows.add, BM_CLICK, 0, 0);
            SetWindowTextW(line(2 + i)[0], wide(&format!("n{i}")).as_ptr());
        }
        assert_eq!(decode(&read_table(panel)).len(), 11);
        assert!(rows.top.get() > 0, "a new row is scrolled into view");
        rows.reveal(panel, line(0)[0]);
        assert_eq!(rows.top.get(), 0);
        // Tab goes through a row before the next one, and to the button last.
        let next = |h: HWND| GetNextDlgTabItem(form, h, 0);
        assert_eq!([next(line(1)[0]), next(line(1)[2]), next(line(1)[4])], [line(1)[1], line(1)[4], line(2)[0]]);
        assert_eq!(next(line(10)[4]), rows.add);
        let i = rows.picks.options().iter().position(|p| p.key == "dct:creator").unwrap();
        let name = line(2)[0];
        SendMessageW(name, CB_SETCURSEL, i, 0);
        rows.command(panel, NAME, CBN_SELCHANGE, name);
        assert_eq!(super::text(name), "Creator");
        let saved = decode(&read_table(panel));
        assert_eq!(saved[2].name, "dct:creator");
        assert_eq!(saved[2].kind, crate::metadata::REFERENCE);
        DestroyWindow(form);
    }
}

#[test]
fn filters_offer_the_conditions_and_values_of_their_field() {
    unsafe {
        register_form();
        let form = child_free_form();
        let picks = crate::filters::sample();
        let creator = picks.options().iter().find(|p| p.label == "Creator").unwrap().kind;
        let shown = [
            Entry::default(),
            Entry { name: "dct:creator".into(), kind: creator, value: "nova:index:aa/entry/2".into() },
        ];
        let font = GetStockObject(DEFAULT_GUI_FONT);
        let table = (Table::Filters, &*encode(&shown), picks);
        let panel = add_table(form, Scale(96), font, 10, (20, 10, 544), table, &mut vec![]);
        assert_eq!(decode(&read_table(panel)), shown);
        let rows = &*(GetWindowLongPtrW(panel, GWLP_USERDATA) as *const Rows);
        let [name, kind, value, answer, _, pick] = rows.lines.borrow()[0].windows();
        let shows = || [value, pick, answer].map(|h| GetWindowLongW(h, GWL_STYLE) as u32 & WS_VISIBLE != 0);
        let conditions = || SendMessageW(kind, CB_GETCOUNT, 0, 0);
        let choose = |label: &str| {
            let i = rows.picks.options().iter().position(|p| p.label == label).unwrap();
            SendMessageW(name, CB_SETCURSEL, i, 0);
            rows.command(panel, NAME, CBN_SELCHANGE, name);
        };
        let read = || decode(&read_table(panel))[0].clone();
        assert_eq!(text(rows.lines.borrow()[1].pick), "The Oscillators");
        assert_eq!((conditions(), shows()), (3, [true, false, false]));
        choose("Creator");
        assert_eq!((conditions(), shows()), (1, [false, true, false]));
        assert_eq!(SendMessageW(pick, CB_GETCOUNT, 0, 0), 2);
        SendMessageW(pick, CB_SETCURSEL, 0, 0);
        let picked = text(pick);
        assert_eq!(read().value, rows.lines.borrow()[0].field(&rows.picks).unwrap().value(&picked));
        assert!(read().value.starts_with("nova:index:aa/entry/"));
        choose("rating");
        assert_eq!((conditions(), shows(), read().value.as_str()), (3, [true, false, false], ""));
        SetWindowTextW(value, w!("8"));
        choose("Size");
        assert_eq!((conditions(), read().value.as_str()), (2, "8"));
        choose("Live");
        assert_eq!(shows(), [false, false, true]);
        DestroyWindow(form);
    }
}

#[cfg(test)]
unsafe fn child_free_form() -> HWND {
    let form = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_CONTROLPARENT,
        w!("NovaForm"),
        w!(""),
        WS_POPUP | WS_CLIPCHILDREN,
        0,
        0,
        588,
        300,
        null_mut(),
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    SetLayeredWindowAttributes(form, 0, 0, LWA_ALPHA);
    ShowWindow(form, SW_SHOWNOACTIVATE);
    form
}
