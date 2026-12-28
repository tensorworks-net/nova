//! The table of names, types and values in a form.
use super::*;
use crate::filters;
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
const HEIGHT: i32 = 214;
const PITCH: i32 = 33;
const PAD: i32 = 8;

const HEADER: i32 = 30;
const FILTER: i32 = 32;
const FOOTER: i32 = 44;
const VISIBLE: usize = 5;

fn filter_height(count: usize) -> i32 {
    HEADER + FILTER * count.min(VISIBLE) as i32 + FOOTER
}

pub(super) fn height(table: Table, text: &str) -> i32 {
    if table == Table::Filters {
        filter_height(decode(text).len()) + 11
    } else {
        HEIGHT + 34
    }
}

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
    suggesting: Cell<bool>,
    suggestions: RefCell<Vec<usize>>,
}

struct Rows {
    table: Table,
    picks: Picks,
    names: Option<filters::FieldNames>,
    fonts: FormFonts,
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

unsafe fn combo_list(combo: HWND) -> HWND {
    let mut info = COMBOBOXINFO { cbSize: size_of::<COMBOBOXINFO>() as u32, ..Default::default() };
    GetComboBoxInfo(combo, &mut info);
    info.hwndList
}

// Typing in EDIT can clear the cursor. The popup captures the mouse, so
// Windows no longer sends the normal WM_SETCURSOR when a suggestion is hovered.
unsafe fn suggestion_cursor(list: HWND) {
    if GetCapture() == list && GetCursor().is_null() {
        SetCursor(LoadCursorW(null_mut(), IDC_ARROW));
    }
}

unsafe extern "system" fn suggestions_proc(list: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    if msg == WM_MOUSEMOVE {
        suggestion_cursor(list);
    }
    DefSubclassProc(list, msg, w, l)
}

impl Rows {
    unsafe fn line(&self, panel: HWND, entry: &Entry) -> Line {
        let s = self.scale;
        let search = self.table == Table::Filters;
        let edit = |id, text: &str| {
            let edit = edit_box(panel, id, ES_AUTOHSCROLL as u32);
            SendMessageW(edit, EM_SETLIMITTEXT, 0, 0);
            SetWindowTextW(edit, wide(text).as_ptr());
            edit
        };
        let combo = |id, items: &[&str], selected: usize| {
            // Values can be typed as well.
            let style = if id == PICK {
                CBS_DROPDOWN | CBS_AUTOHSCROLL | CBS_HASSTRINGS
            } else {
                CBS_DROPDOWNLIST | CBS_HASSTRINGS | CBS_OWNERDRAWFIXED
            };
            let combo = child(panel, w!("COMBOBOX"), id, WS_VSCROLL | style as u32, 0);
            set_font(combo, if search || id == PICK { self.fonts.compact } else { self.fonts.normal });
            SendMessageW(combo, CB_SETITEMHEIGHT, usize::MAX, s.px(19) as isize);
            if id != PICK {
                SendMessageW(combo, CB_SETITEMHEIGHT, 0, s.px(23) as isize);
            }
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
        set_font(name, self.fonts.compact);
        SendMessageW(name, CB_SETITEMHEIGHT, usize::MAX, s.px(19) as isize);
        SendMessageW(name, CB_SETDROPPEDWIDTH, s.px(245) as usize, 0);
        // A filter menu is filled on demand, so adding a row never has to
        // copy the entire field catalogue into another native control.
        if search {
            SetWindowSubclass(combo_list(name), Some(suggestions_proc), 0, 0);
        } else {
            for option in self.picks.options() {
                SendMessageW(name, CB_ADDSTRING, 0, wide(&option.label).as_ptr() as isize);
            }
        }
        let field = self.picks.options().iter().position(|p| p.key == entry.name);
        if let Some(i) = field.filter(|_| !search) {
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
            suggesting: Cell::default(),
            suggestions: RefCell::default(),
        };
        for (combo, hint) in [(name, self.table.name_hint()), (line.pick, filters::VALUE_HINT)] {
            let input = FindWindowExW(combo, null_mut(), w!("Edit"), null());
            buffer_edit(input);
            if search {
                SendMessageW(input, EM_SETCUEBANNER, 1, wide(hint).as_ptr() as isize);
            }
        }
        line.offer(self.table, entry.kind);
        line.set_field(&self.picks, field, Some(&entry.value));
        set_font(line.value, self.fonts.compact);
        set_font(line.remove, if search { self.fonts.input } else { self.fonts.normal });
        SetWindowPos(self.add, line.remove, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        line.show_value(self.table, &self.picks);
        for h in [line.name, line.kind, line.remove] {
            ShowWindow(h, SW_SHOWNA);
        }
        line
    }

    fn columns(&self) -> [(i32, i32); 3] {
        let end = self.width - PAD - 30;
        let (name, kind, gap) = match self.table {
            Table::Filters => return [(0, 200), (200, 136), (336, self.width - 336 - 32)],
            Table::Values => (172, 96, 6),
            Table::Types => (end - PAD - 156, 150, 6),
        };
        let value = PAD + name + kind + 2 * gap;
        [(PAD, name), (PAD + name + gap, kind), (value, end - value - gap)]
    }

    /// Keep the header and Add filter in place. Scroll by whole rows so the
    /// native editors can never cover either one, even while dragging the thumb.
    unsafe fn place_filters(&self, panel: HWND, lines: &[Line]) {
        let s = self.scale;
        let height = filter_height(lines.len());
        let mut area = RECT::default();
        GetWindowRect(panel, &mut area);
        let change = s.px(height) - (area.bottom - area.top);
        if change != 0 {
            // Filters are the last field in the search dialog.
            let dlg = GetParent(panel);
            for window in [panel, dlg] {
                GetWindowRect(window, &mut area);
                SetWindowPos(
                    window,
                    null_mut(),
                    0,
                    0,
                    area.right - area.left,
                    area.bottom - area.top + change,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            for id in [IDOK, IDCANCEL] {
                let button = GetDlgItem(dlg, id);
                if !button.is_null() {
                    GetWindowRect(button, &mut area);
                    MapWindowPoints(null_mut(), dlg, (&mut area as *mut RECT).cast(), 2);
                    SetWindowPos(
                        button,
                        null_mut(),
                        area.left,
                        area.top + change,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
        }
        let first = self.top.get().min(lines.len().saturating_sub(VISIBLE) as i32);
        self.top.set(first);
        let info = SCROLLINFO {
            cbSize: size_of::<SCROLLINFO>() as u32,
            fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
            nMax: lines.len().saturating_sub(1) as i32,
            nPage: VISIBLE as u32,
            nPos: first,
            ..Default::default()
        };
        SetScrollInfo(panel, SB_VERT, &info, 1);
        GetClientRect(panel, &mut area);
        let [name, kind, (value, _)] = self.columns();
        let remove = area.right - s.px(32);
        SendMessageW(panel, WM_SETREDRAW, 0, 0);
        for (i, line) in lines.iter().enumerate() {
            let row = i as i32 - first;
            // Offscreen controls remain in the tab order. Focus brings them back.
            let top = if (0..VISIBLE as i32).contains(&row) { HEADER + row * FILTER } else { -FILTER };
            let y = s.px(top);
            let width = remove - s.px(value);
            for (control, x, w) in [
                (line.name, s.px(name.0), s.px(name.1)),
                (line.kind, s.px(kind.0), s.px(kind.1)),
                (line.pick, s.px(value), width),
                (line.answer, s.px(value), width),
            ] {
                // The closed height includes a theme-dependent border. Windows
                // reports it only after the combo has been sized at least once.
                MoveWindow(control, x, y, w, s.px(230), 0);
                let mut bounds = RECT::default();
                GetWindowRect(control, &mut bounds);
                let delta = s.px(top + FILTER) - y - 1 - (bounds.bottom - bounds.top);
                if delta != 0 {
                    let inner = SendMessageW(control, CB_GETITEMHEIGHT, usize::MAX, 0);
                    SendMessageW(control, CB_SETITEMHEIGHT, usize::MAX, inner + delta as isize);
                }
            }
            // A combo sizes its closed portion from its font, theme and DPI.
            let mut closed = RECT::default();
            GetWindowRect(line.name, &mut closed);
            let h = closed.bottom - closed.top;
            MoveWindow(line.value, s.px(value), y, width, h, 0);
            MoveWindow(line.remove, remove, y, area.right - remove, h, 0);
        }
        s.place(self.add, PAD, height - FOOTER + 8, 110, 28);
        SendMessageW(panel, WM_SETREDRAW, 1, 0);
        RedrawWindow(panel, null(), null_mut(), RDW_INVALIDATE | RDW_ALLCHILDREN);
    }

    unsafe fn draw_filters(&self, panel: HWND, dc: HDC) {
        let s = self.scale;
        let mut area = RECT::default();
        GetClientRect(panel, &mut area);
        let header = RECT { bottom: s.px(HEADER), ..area };
        let footer = RECT { top: area.bottom - s.px(FOOTER), ..area };
        fill(dc, area, rgb(255, 255, 255));
        fill(dc, header, rgb(232, 238, 247));
        fill(dc, footer, PAGE_BG);
        for ((x, w), name) in self.columns().into_iter().zip(self.table.headings()) {
            let cell = RECT { left: s.px(x + PAD), right: s.px(x + w), ..header };
            draw_text(dc, self.fonts.header, INK, cell, name, false);
            if x > PAD {
                let left = s.px(x);
                fill(dc, RECT { left, right: left + 1, bottom: footer.top, ..area }, rgb(216, 225, 237));
            }
        }
        for i in 0..=self.lines.borrow().len().min(VISIBLE) {
            let bottom = s.px(HEADER + FILTER * i as i32);
            fill(dc, RECT { top: bottom - 1, bottom, ..area }, TABLE_BORDER);
        }
        draw_text(dc, self.fonts.normal, MUTED, RECT { left: s.px(136), ..footer }, filters::NOTE, false);
        SetDCBrushColor(dc, TABLE_BORDER);
        FrameRect(dc, &area, GetStockObject(DC_BRUSH));
    }

    unsafe fn place(&self, panel: HWND) {
        let s = self.scale;
        let lines = self.lines.borrow();
        if self.table == Table::Filters {
            self.place_filters(panel, &lines);
            return;
        }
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
        if self.table == Table::Filters {
            let at = self.lines.borrow().iter().position(|l| l.windows().contains(&control));
            if let Some(i) = at {
                self.scroll(panel, self.top.get().clamp((i + 1).saturating_sub(VISIBLE) as i32, i as i32));
            }
            return;
        }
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

    /// Update only the list portion. CB_RESETCONTENT would erase the text,
    /// selection and undo history of the edit while the user is typing.
    unsafe fn choices(&self, list: HWND, indices: impl ExactSizeIterator<Item = usize>) {
        let visible = IsWindowVisible(list) != 0;
        if visible {
            SendMessageW(list, WM_SETREDRAW, 0, 0);
        }
        SendMessageW(list, LB_RESETCONTENT, 0, 0);
        SendMessageW(list, LB_INITSTORAGE, indices.len(), (indices.len() * 40) as isize);
        for i in indices {
            let label = wide(&self.picks.options()[i].label);
            let row = SendMessageW(list, LB_ADDSTRING, 0, label.as_ptr() as isize);
            SendMessageW(list, LB_SETITEMDATA, row as usize, i as isize);
        }
        if visible {
            SendMessageW(list, WM_SETREDRAW, 1, 0);
            InvalidateRect(list, null(), 1);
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
            (NAME, CBN_DROPDOWN) if self.table == Table::Filters => {
                let lines = self.lines.borrow();
                let Some(line) = lines.iter().find(|l| l.name == control) else { return };
                if !line.suggesting.get() {
                    line.suggestions.borrow_mut().clear();
                    let list = combo_list(control);
                    self.choices(list, 0..self.picks.options().len());
                    if let Some(i) = line.field.get() {
                        SendMessageW(list, LB_SETCURSEL, i, 0);
                    }
                }
            }
            (NAME, CBN_SELCHANGE) => {
                let lines = self.lines.borrow();
                let Some(line) = lines.iter().find(|l| l.name == control) else { return };
                let row = SendMessageW(control, CB_GETCURSEL, 0, 0) as usize;
                let i = if self.table == Table::Filters {
                    SendMessageW(control, CB_GETITEMDATA, row, 0) as usize
                } else {
                    row
                };
                if self.table == Table::Filters && line.field.get() == Some(i) {
                    return;
                }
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
                let i = filters::typed_field(&self.picks, &typed);
                let mut hits = self
                    .names
                    .as_ref()
                    .filter(|_| !typed.trim().is_empty() && i.is_none())
                    .map(|names| names.matches(&typed))
                    .unwrap_or_default();
                hits.truncate(12);
                let show = !hits.is_empty();
                let list = combo_list(control);
                if show && *line.suggestions.borrow() != hits {
                    self.choices(list, hits.iter().copied());
                    line.suggestions.replace(hits);
                }
                if (SendMessageW(control, CB_GETDROPPEDSTATE, 0, 0) != 0) != show {
                    let selection = SendMessageW(control, CB_GETEDITSEL, 0, 0);
                    line.suggesting.set(show);
                    SendMessageW(control, CB_SHOWDROPDOWN, show as usize, 0);
                    line.suggesting.set(false);
                    SendMessageW(control, CB_SETEDITSEL, 0, selection);
                }
                if show {
                    SendMessageW(list, LB_SETCURSEL, 0, 0);
                    suggestion_cursor(list);
                }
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

/// The fixed-height dropdowns in a table otherwise draw their labels at
/// the top of the cell. Keep Windows' selection colors and focus cue.
unsafe fn draw_choice(item: &DRAWITEMSTRUCT) {
    let (dc, combo) = (item.hDC, item.hwndItem);
    let mut r = item.rcItem;
    let selected = item.itemState & ODS_SELECTED != 0;
    let ink = if selected { COLOR_HIGHLIGHTTEXT } else { COLOR_WINDOWTEXT };
    if selected || item.itemState & ODS_COMBOBOXEDIT == 0 {
        FillRect(dc, &r, GetSysColorBrush(if selected { COLOR_HIGHLIGHT } else { COLOR_WINDOW }));
    }
    let at = item.itemID as usize;
    let len = SendMessageW(combo, CB_GETLBTEXTLEN, at, 0);
    if len > 0 {
        let mut value = vec![0u16; len as usize + 1];
        SendMessageW(combo, CB_GETLBTEXT, at, value.as_mut_ptr() as isize);
        let saved = SaveDC(dc);
        SelectObject(dc, SendMessageW(combo, WM_GETFONT, 0, 0) as HFONT);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, GetSysColor(ink));
        r.left += 2;
        DrawTextW(dc, value.as_ptr(), -1, &mut r, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
        RestoreDC(dc, saved);
    }
    if item.itemState & (ODS_FOCUS | ODS_NOFOCUSRECT) == ODS_FOCUS {
        DrawFocusRect(dc, &item.rcItem);
    }
}

unsafe extern "system" fn rows_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_DRAWITEM && matches!(w, KIND | ANSWER) {
        draw_choice(&*(l as *const DRAWITEMSTRUCT));
        return 1;
    }
    let owned = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Rows;
    let Some(rows) = owned.as_ref() else { return DefWindowProcW(hwnd, msg, w, l) };
    let step = if rows.table == Table::Filters { 1 } else { rows.scale.px(PITCH) };
    match msg {
        WM_ERASEBKGND if rows.table == Table::Filters => return 1,
        WM_PAINT if rows.table == Table::Filters => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            rows.draw_filters(hwnd, dc);
            EndPaint(hwnd, &ps);
        }
        WM_PRINTCLIENT if rows.table == Table::Filters => rows.draw_filters(hwnd, w as HDC),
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
            let by = step * (w >> 16) as i16 as i32 / 120;
            rows.scroll(hwnd, rows.top.get() - by);
        }
        WM_VSCROLL => {
            let mut info = SCROLLINFO { cbSize: size_of::<SCROLLINFO>() as u32, fMask: SIF_ALL, ..Default::default() };
            GetScrollInfo(hwnd, SB_VERT, &mut info);
            let (at, line, page) = (rows.top.get(), step, info.nPage as i32);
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
    fonts: FormFonts,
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
    let search = table == Table::Filters;
    let edge = if search { 0 } else { WS_EX_CLIENTEDGE };
    let panel = child(dlg, w!("NovaRows"), id, style, edge | WS_EX_CONTROLPARENT);
    if search {
        s.place(panel, left, y, width, height(table, text) - 11);
        SetWindowTextW(panel, wide(&format!("{} · {}", table.headings().join(", "), filters::NOTE)).as_ptr());
    } else {
        s.place(panel, left, y + 23, width, HEIGHT);
    }
    let mut area = RECT::default();
    GetClientRect(panel, &mut area);
    let add = button(panel, ADD, table.add_label(), WS_VISIBLE | (BS_PUSHBUTTON | BS_NOTIFY) as u32);
    set_font(add, fonts.normal);
    let width = area.right * 96 / s.0;
    let names = search.then(|| filters::FieldNames::new(&picks));
    let rows = Rows { table, picks, names, fonts, scale: s, width, add, top: Cell::new(0), lines: RefCell::default() };
    for ((x, w), name) in rows.columns().into_iter().zip(table.headings()) {
        if !search && (name != "Value" || table.has_values()) {
            labels.push(static_text(dlg, s, fonts.normal, name, (left + 2 + x, y, w, 20)));
        }
    }
    for entry in decode(text) {
        let line = rows.line(panel, &entry);
        rows.lines.borrow_mut().push(line);
    }
    rows.place(panel);
    if search {
        // Windows selects all text when an editable combo is first sized.
        for line in rows.lines.borrow().iter() {
            for combo in [line.name, line.pick] {
                let edit = FindWindowExW(combo, null_mut(), w!("Edit"), null());
                SendMessageW(edit, EM_SETSEL, 0, 0);
            }
        }
    }
    SetWindowLongPtrW(panel, GWLP_USERDATA, Box::into_raw(Box::new(rows)) as isize);
    panel
}

/// The focus of an editable combo is its child edit. Enter accepts the
/// highlighted suggestion before the dialog can treat it as Search.
pub(super) unsafe fn accept_field(edit: HWND) -> bool {
    let combo = GetParent(edit);
    if GetDlgCtrlID(combo) != NAME as i32 || SendMessageW(combo, CB_GETDROPPEDSTATE, 0, 0) == 0 {
        return false;
    }
    let at = SendMessageW(combo, CB_GETCURSEL, 0, 0);
    if at < 0 {
        return false;
    }
    SendMessageW(combo, CB_SETCURSEL, at as usize, 0);
    SendMessageW(combo, CB_SHOWDROPDOWN, 0, 0);
    SendMessageW(GetParent(combo), WM_COMMAND, NAME | ((CBN_SELCHANGE as usize) << 16), combo as isize);
    true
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
        let fonts = Fonts::new(Scale(96));
        let mut labels = vec![];
        let text = encode(&shown);
        let area = (20, 10, 544);
        let panel = add_table(
            form,
            Scale(96),
            fonts.form(),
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
        let fonts = Fonts::new(Scale(96));
        let table = (Table::Filters, &*encode(&shown), picks);
        let panel = add_table(form, Scale(96), fonts.form(), 10, (20, 10, 544), table, &mut vec![]);
        assert_eq!(decode(&read_table(panel)), shown);
        let rows = &*(GetWindowLongPtrW(panel, GWLP_USERDATA) as *const Rows);
        let [name, kind, value, answer, _, pick] = rows.lines.borrow()[0].windows();
        let shows = || [value, pick, answer].map(|h| GetWindowLongW(h, GWL_STYLE) as u32 & WS_VISIBLE != 0);
        let conditions = || SendMessageW(kind, CB_GETCOUNT, 0, 0);
        let choose = |label: &str| {
            rows.command(panel, NAME, CBN_DROPDOWN, name);
            let i = rows.picks.options().iter().position(|p| p.label == label).unwrap();
            SendMessageW(name, CB_SETCURSEL, i, 0);
            rows.command(panel, NAME, CBN_SELCHANGE, name);
        };
        let read = || decode(&read_table(panel))[0].clone();
        assert_eq!(text(rows.lines.borrow()[1].pick), "The Oscillators");
        assert_eq!((conditions(), shows()), (3, [true, false, false]));
        let edit = FindWindowExW(name, null_mut(), w!("Edit"), null());
        for ch in "dct:cr".encode_utf16() {
            SendMessageW(edit, WM_CHAR, ch as usize, 1);
        }
        assert_eq!(text(edit), "dct:cr");
        let list = combo_list(name);
        assert_eq!(GetCapture(), list);
        assert!(!GetCursor().is_null());
        let old = SetCursor(null_mut());
        SendMessageW(list, WM_MOUSEMOVE, 0, (5 << 16) | 5);
        let pointer = GetCursor();
        SetCursor(old);
        assert_eq!(pointer, LoadCursorW(null_mut(), IDC_ARROW));
        assert_eq!(SendMessageW(name, CB_GETCOUNT, 0, 0), 1);
        assert!(accept_field(edit));
        assert_eq!(text(edit), "Creator");
        assert_eq!((conditions(), shows()), (1, [false, true, false]));
        assert_eq!(SendMessageW(pick, CB_GETCOUNT, 0, 0), 2);
        SendMessageW(pick, CB_SETCURSEL, 0, 0);
        let picked = text(pick);
        choose("Creator");
        assert_eq!(text(pick), picked, "picking the same field keeps its value");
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

#[test]
fn filter_editors_line_up_and_the_header_and_add_button_stay_in_view() {
    unsafe {
        register_form();
        for dpi in [96, 144] {
            let s = Scale(dpi);
            let form = child_free_form();
            let picks = crate::filters::sample();
            let (_, entries) = crate::filters::read("name:*Sky size>=2KB schema:genre=Dub rating>=8 live=true", &picks);
            assert_eq!(entries.len(), VISIBLE);
            let table = (Table::Filters, &*encode(&entries), picks);
            let fonts = Fonts::new(s);
            let panel = add_table(form, s, fonts.form(), 10, (0, 0, 636), table, &mut vec![]);
            let rows = &*(GetWindowLongPtrW(panel, GWLP_USERDATA) as *const Rows);
            let bounds = |h| {
                let mut r = RECT::default();
                GetWindowRect(h, &mut r);
                MapWindowPoints(null_mut(), panel, (&mut r as *mut RECT).cast(), 2);
                r
            };
            for line in rows.lines.borrow().iter() {
                let field = bounds(line.name);
                let condition = bounds(line.kind);
                assert_eq!(field.right, condition.left);
                assert_eq!(condition.right, bounds(line.value).left);
                assert_eq!(bounds(line.value).right, bounds(line.remove).left);
                assert!(
                    (field.bottom - field.top - s.px(FILTER)).abs() <= 2,
                    "cell height {} at {dpi} dpi",
                    field.bottom - field.top
                );
                for edit in line.windows() {
                    let r = bounds(edit);
                    assert_eq!((r.top, r.bottom), (field.top, field.bottom), "at {dpi} dpi");
                }
            }
            let add = bounds(rows.add);
            SendMessageW(rows.add, BM_CLICK, 0, 0);
            assert_eq!(rows.top.get(), 1);
            assert_eq!(bounds(rows.add).top, add.top);
            assert!(bounds(rows.lines.borrow().last().unwrap().name).bottom < add.top);
            SendMessageW(panel, WM_VSCROLL, SB_LINEUP as usize, 0);
            assert_eq!(rows.top.get(), 0);
            assert!(bounds(rows.lines.borrow()[0].name).top >= s.px(HEADER));
            assert_eq!(bounds(rows.add).top, add.top);
            DestroyWindow(form);
        }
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

#[test]
fn editing_words_in_plain_and_combo_inputs() {
    unsafe {
        register_form();
        let form = child_free_form();
        let plain = edit_box(form, 55, ES_AUTOHSCROLL as u32);
        let combo = child(form, w!("COMBOBOX"), 56, (CBS_DROPDOWN | CBS_AUTOHSCROLL) as u32, 0);
        let inner = FindWindowExW(combo, null_mut(), w!("Edit"), null());
        buffer_edit(inner);
        for input in [plain, inner] {
            SetWindowTextW(input, w!("one two"));
            SendMessageW(input, EM_SETSEL, 7, 7);
            SendMessageW(input, WM_CHAR, 0x7f, 1);
            assert_eq!(text(input), "one ");
            SendMessageW(input, EM_UNDO, 0, 0);
            assert_eq!(text(input), "one two");
            let mut saved = [0u8; 256];
            assert_ne!(GetKeyboardState(saved.as_mut_ptr()), 0);
            let mut keys = saved;
            keys[VK_MENU as usize] = 0x80;
            SetKeyboardState(keys.as_ptr());
            SendMessageW(input, EM_SETSEL, 7, 7);
            SendMessageW(input, WM_SYSKEYDOWN, VK_LEFT as usize, 1);
            let moved = SendMessageW(input, EM_GETSEL, 0, 0);
            keys[VK_SHIFT as usize] = 0x80;
            SetKeyboardState(keys.as_ptr());
            SendMessageW(input, WM_SYSKEYDOWN, VK_RIGHT as usize, 1);
            let selected = SendMessageW(input, EM_GETSEL, 0, 0);
            SetKeyboardState(saved.as_ptr());
            assert_eq!(moved, 4 | (4 << 16));
            assert_eq!(selected, 4 | (7 << 16));
            SendMessageW(input, EM_SETSEL, 1, 5);
            SendMessageW(input, WM_CHAR, 0x7f, 1);
            assert_eq!(text(input), "owo");
            SendMessageW(input, EM_SETSEL, 0, 0);
            SendMessageW(input, WM_CHAR, 0x7f, 1);
            assert_eq!(text(input), "owo");
            SendMessageW(input, EM_SETREADONLY, 1, 0);
            SendMessageW(input, EM_SETSEL, 0, 3);
            SendMessageW(input, WM_CHAR, 0x7f, 1);
            assert_eq!(text(input), "owo");
        }
        DestroyWindow(form);
    }
}

#[test]
#[ignore = "native field typeahead benchmark, run with --ignored --nocapture"]
fn benchmark_field_suggestions() {
    unsafe {
        register_form();
        for size in [100, 1_000, 10_000] {
            let source = (0..size)
                .map(|i| nova_core::SearchField {
                    label: format!("Property {i}"),
                    key: format!("schema:field_{i}"),
                    kind: nova_core::query::FieldType::Text,
                    iri: String::new(),
                    values: vec![],
                })
                .collect();
            let form = child_free_form();
            let fonts = Fonts::new(Scale(96));
            let start = Instant::now();
            let table = (Table::Filters, &*encode(&[Entry::default()]), filters::picks(source));
            let panel = add_table(form, Scale(96), fonts.form(), 10, (0, 0, 636), table, &mut vec![]);
            let rows = &*(GetWindowLongPtrW(panel, GWLP_USERDATA) as *const Rows);
            let combo = rows.lines.borrow()[0].name;
            let edit = FindWindowExW(combo, null_mut(), w!("Edit"), null());
            let setup = start.elapsed();
            let mut timings = Vec::new();
            for i in 0..210 {
                let input =
                    ["p", "pr", "prop", "schema:f", "field_9", "y 4", "missing", "property 85", "size", "_123"][i % 10];
                SetWindowTextW(edit, wide(input).as_ptr());
                let start = Instant::now();
                rows.command(panel, NAME, CBN_EDITCHANGE, combo);
                if i >= 10 {
                    timings.push(start.elapsed());
                }
            }
            timings.sort_unstable();
            eprintln!(
                "{size} fields: setup {setup:?}, match + Windows update median {:?}, p95 {:?}",
                timings[100], timings[189]
            );
            DestroyWindow(form);
        }
    }
}
