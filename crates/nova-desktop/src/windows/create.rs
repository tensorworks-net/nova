//! Create index uses one list, with permissions for the selected signing key.
use super::*;
use crate::controller::create::{self, Draft, Key};

pub(super) const LIST: usize = 720;
pub(super) const HEIGHT: i32 = 432;
pub(super) const WARNING: i32 = 745;

pub(super) struct Keys {
    pub options: create::Options,
    draft: RefCell<Draft>,
    syncing: Cell<bool>,
    panel: HWND,
    scale: Scale,
    fonts: FormFonts,
    bus: Bus,
    pub list: HWND,
    pub add: [HWND; 3],
    pub remove: HWND,
    name: HWND,
    apply: HWND,
    cancel: HWND,
    pub roles: [HWND; 4],
    pub required: [HWND; 4],
    pub warnings: [HWND; 2],
}

impl Keys {
    pub unsafe fn new(
        panel: HWND,
        bus: &Bus,
        scale: Scale,
        fonts: FormFonts,
        catalog: &Catalog,
        values: &[String],
    ) -> Rc<Self> {
        let options = create::options(catalog);
        let draft = Draft::restore(values);
        let style = LVS_REPORT | LVS_NOSORTHEADER | LVS_SINGLESEL | LVS_SHOWSELALWAYS;
        let list = child(panel, WC_LISTVIEWW, LIST, WS_VISIBLE | WS_CLIPCHILDREN | style, WS_EX_CLIENTEDGE);
        SetWindowTheme(list, w!("Explorer"), null());
        set_font(list, fonts.normal);
        let extended = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
        list_style(list, extended);
        for (i, title) in create::HEADINGS.into_iter().enumerate() {
            let mut caption = wide(title);
            let column = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_FMT,
                fmt: if i == create::ID_COLUMN { LVCFMT_RIGHT } else { LVCFMT_LEFT },
                pszText: caption.as_mut_ptr(),
                ..Default::default()
            };
            SendMessageW(list, LVM_INSERTCOLUMNW, i, &column as *const _ as isize);
        }
        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        SetWindowSubclass(header, Some(header_proc), LIST, 0);
        let combo = |id, style| {
            let c = child(panel, w!("COMBOBOX"), id, WS_VSCROLL | CBS_DROPDOWNLIST as u32 | style, 0);
            set_font(c, fonts.normal);
            c
        };
        let add = std::array::from_fn(|i| {
            let c = combo(721 + i, (CBS_OWNERDRAWFIXED | CBS_HASSTRINGS) as u32);
            SendMessageW(c, CB_SETITEMHEIGHT, 0, scale.px(24) as isize);
            SendMessageW(c, CB_ADDSTRING, 0, wide(create::ADD[i]).as_ptr() as isize);
            for (label, _) in &options[i] {
                SendMessageW(c, CB_ADDSTRING, 0, wide(&label.title()).as_ptr() as isize);
            }
            SendMessageW(c, CB_SETDROPPEDWIDTH, scale.px(310) as usize, 0);
            SendMessageW(c, CB_SETCURSEL, 0, 0);
            c
        });
        let make = |id, title, style| {
            let b = button(panel, id, title, style as u32);
            set_font(b, fonts.normal);
            b
        };
        let remove = make(724, "Remove", BS_PUSHBUTTON);
        let name = edit_box(panel, 725, ES_AUTOHSCROLL as u32);
        set_font(name, fonts.input);
        SetWindowTextW(name, wide(&draft.text).as_ptr());
        let apply = make(726, "", BS_PUSHBUTTON);
        let cancel = make(727, "Cancel", BS_PUSHBUTTON);
        let roles = std::array::from_fn(|i| make(728 + i, create::ROLES_SHORT[i], BS_AUTOCHECKBOX | BS_MULTILINE));
        let required = std::array::from_fn(|i| combo(732 + i, 0));
        let warnings = create::WARNINGS.map(|message| {
            let label = static_text(panel, scale, fonts.normal, message, (0, 0, 1, 1));
            SetWindowLongPtrW(label, GWLP_ID, WARNING as isize);
            label
        });
        let keys = Rc::new(Self {
            options,
            draft: RefCell::new(draft),
            syncing: Cell::new(false),
            panel,
            scale,
            fonts,
            bus: bus.clone(),
            list,
            add,
            remove,
            name,
            apply,
            cancel,
            roles,
            required,
            warnings,
        });
        let data = Rc::into_raw(keys.clone());
        if SetWindowSubclass(panel, Some(events), 1, data as usize) == 0 {
            drop(Rc::from_raw(data));
        }
        keys.refresh();
        keys
    }

    pub unsafe fn value(&self) -> String {
        let mut draft = self.draft.borrow_mut();
        draft.text = text(self.name);
        draft.encode()
    }

    pub unsafe fn add_signer(&self, key: Key) {
        self.draft.borrow_mut().add(key);
        self.refresh();
    }

    pub unsafe fn enter(&self, focus: HWND) -> bool {
        if focus == self.name || focus == self.apply {
            SendMessageW(self.apply, BM_CLICK, 0, 0);
        } else if focus == self.cancel || focus == self.remove || self.roles.contains(&focus) {
            SendMessageW(focus, BM_CLICK, 0, 0);
        } else {
            return false;
        }
        true
    }

    #[cfg(test)]
    pub unsafe fn pick(&self, i: usize, at: usize) {
        SendMessageW(self.add[i], CB_SETCURSEL, at, 0);
        SendMessageW(self.panel, WM_COMMAND, (CBN_SELCHANGE as usize) << 16, self.add[i] as isize);
    }

    unsafe fn command(&self, control: HWND, code: u32) {
        if code == CBN_SELCHANGE {
            let at = SendMessageW(control, CB_GETCURSEL, 0, 0);
            if let Some(i) = self.add.iter().position(|&h| h == control) {
                SendMessageW(control, CB_SETCURSEL, 0, 0);
                if let Some((_, choice)) = self.options[i].get((at - 1) as usize) {
                    self.draft.borrow_mut().choose(choice);
                    self.refresh();
                    if self.draft.borrow().input.is_some() {
                        SetFocus(self.name);
                    } else {
                        SetFocus(self.list);
                    }
                }
            } else if let Some(i) = self.required.iter().position(|&h| h == control) {
                self.draft.borrow_mut().required[i] = (at + 1) as usize;
            }
        } else if code == BN_CLICKED {
            if control == self.apply {
                if let Some(input) = self.draft.borrow().input {
                    self.bus.send(Event::AddSigner(input, text(self.name)));
                }
            } else if control == self.cancel {
                self.draft.borrow_mut().cancel();
                self.refresh();
                SetFocus(self.add[0]);
            } else if control == self.remove {
                self.draft.borrow_mut().remove();
                self.refresh();
                SetFocus(self.list);
            } else if let Some(i) = self.roles.iter().position(|&h| h == control) {
                self.draft.borrow_mut().toggle(i);
                self.refresh();
            }
        }
    }

    unsafe fn refresh(&self) {
        self.syncing.set(true);
        let draft = self.draft.borrow();
        SendMessageW(self.list, LVM_DELETEALLITEMS, 0, 0);
        for (row, key) in draft.rows.iter().enumerate() {
            for (col, value) in key.cells().iter().enumerate() {
                let mut text = wide(value);
                let item = LVITEMW {
                    mask: LVIF_TEXT,
                    iItem: row as i32,
                    iSubItem: col as i32,
                    pszText: text.as_mut_ptr(),
                    ..Default::default()
                };
                let msg = if col == 0 { LVM_INSERTITEMW } else { LVM_SETITEMW };
                SendMessageW(self.list, msg, 0, &item as *const _ as isize);
            }
        }
        select_in(self.list, draft.selected);
        if let Some(i) = draft.selected {
            SendMessageW(self.list, LVM_ENSUREVISIBLE, i, 0);
        }
        for (combo, enabled) in self.add.into_iter().zip(draft.can_add()) {
            EnableWindow(combo, enabled.into());
        }
        if let Some(input) = draft.input {
            let (hint, action) = input.labels();
            SetWindowTextW(self.apply, wide(action).as_ptr());
            SendMessageW(self.name, EM_SETCUEBANNER, 1, wide(hint).as_ptr() as isize);
        } else {
            SetWindowTextW(self.name, w!(""));
        }
        for (i, count) in draft.counts().into_iter().enumerate() {
            let combo = self.required[i];
            SendMessageW(combo, CB_RESETCONTENT, 0, 0);
            if count > 1 {
                SendMessageW(combo, CB_SETDROPPEDWIDTH, self.scale.px(150) as usize, 0);
                for j in 1..=count {
                    let title = wide(&format!("{j} of {count} required"));
                    SendMessageW(combo, CB_ADDSTRING, 0, title.as_ptr() as isize);
                }
                SendMessageW(combo, CB_SETCURSEL, draft.required[i] - 1, 0);
            }
        }
        self.syncing.set(false);
        self.layout();
    }

    unsafe fn draw_option(&self, menu: usize, item: &DRAWITEMSTRUCT) {
        let dc = item.hDC;
        let (bg, fg) = if item.itemState & ODS_DISABLED != 0 {
            (COLOR_BTNFACE, COLOR_GRAYTEXT)
        } else if item.itemState & ODS_SELECTED != 0 {
            (COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT)
        } else {
            (COLOR_WINDOW, COLOR_WINDOWTEXT)
        };
        fill(dc, item.rcItem, GetSysColor(bg));
        let (name, id) = match item.itemID {
            0 => {
                let mut label = create::ADD[menu];
                if item.rcItem.right - item.rcItem.left < self.scale.px(120) {
                    label = label.strip_suffix(" key").unwrap_or(label);
                }
                (label, "")
            }
            n => {
                let Some((label, _)) = self.options[menu].get((n - 1) as usize) else { return };
                (label.name.as_str(), label.id.as_str())
            }
        };
        let mut area = item.rcItem;
        area.left += self.scale.px(6);
        area.right -= self.scale.px(6);
        let font = SendMessageW(item.hwndItem, WM_GETFONT, 0, 0) as HFONT;
        let old = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, GetSysColor(fg));
        let flags = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;
        if !id.is_empty() {
            let id = wide(id);
            let mut size = RECT::default();
            DrawTextW(dc, id.as_ptr(), -1, &mut size, DT_SINGLELINE | DT_CALCRECT);
            DrawTextW(dc, id.as_ptr(), -1, &mut area, flags | DT_RIGHT);
            area.right -= size.right + self.scale.px(16);
        }
        if area.right > area.left {
            DrawTextW(dc, wide(name).as_ptr(), -1, &mut area, flags | DT_END_ELLIPSIS);
        }
        SelectObject(dc, old);
        if item.itemState & (ODS_FOCUS | ODS_NOFOCUSRECT) == ODS_FOCUS {
            DrawFocusRect(dc, &item.rcItem);
        }
    }

    unsafe fn layout(&self) {
        let s = self.scale;
        let mut r = RECT::default();
        GetClientRect(self.panel, &mut r);
        if r.right == 0 {
            return;
        }
        let width = (r.right * 96 + s.0 / 2) / s.0;
        let draft = self.draft.borrow();
        let mut layout = Layout { parent: self.panel, changes: vec![] };
        layout.place(GetDlgItem(self.panel, 10), Some(s.rect(0, 23, width, 31)));
        layout.place(self.list, Some(s.rect(0, 66, width, 136)));
        let flexible = width - 108 - 132 - 24;
        let name = flexible * 42 / 100;
        for (i, w) in [108, name, 132, flexible - name].into_iter().enumerate() {
            SendMessageW(self.list, LVM_SETCOLUMNWIDTH, i, s.px(w) as isize);
        }
        let step = ((width - 96) / 3).min(168);
        for (i, control) in self.add.into_iter().enumerate() {
            layout.place(control, Some(s.rect(i as i32 * step, 212, step - 8, 240)));
        }
        layout.place(self.remove, Some(s.rect(width - 96, 211, 96, 27)));
        EnableWindow(self.remove, draft.selected.is_some().into());
        let mut y = 248;
        let edit = draft.input.is_some();
        layout.place(self.name, edit.then(|| s.rect(0, y, width - 232, 30)));
        layout.place(self.apply, edit.then(|| s.rect(width - 224, y, 130, 30)));
        layout.place(self.cancel, edit.then(|| s.rect(width - 86, y, 86, 30)));
        if edit {
            y += 39;
        }
        let roles = draft.roles().filter(|_| !edit);
        let counts = draft.counts();
        // Leave room for wrapped permissions and the longer access warning
        // when a preview shares the smallest window.
        let role_height = if width < 560 { 40 } else { 26 };
        for (i, count) in counts.into_iter().enumerate() {
            let x = i as i32 * width / 4;
            let w = width / 4 - if width < 500 { 1 } else { 4 };
            layout.place(self.roles[i], roles.map(|_| s.rect(x, y, w, role_height)));
            if let Some(roles) = roles {
                SendMessageW(self.roles[i], BM_SETCHECK, roles[i] as usize, 0);
            }
            layout.place(self.required[i], roles.filter(|_| count > 1).map(|_| s.rect(x, y + role_height + 3, w, 200)));
        }
        if roles.is_some() {
            y += role_height + if counts.iter().any(|&c| c > 1) { 38 } else { 7 };
        }
        for (control, show) in self.warnings.into_iter().zip(draft.access()) {
            let height = if width < 560 && control == self.warnings[1] { 40 } else { 24 };
            layout.place(control, show.then(|| s.rect(0, y, width, height - 1)));
            if show {
                y += height;
            }
        }
        layout.place(GetDlgItem(self.panel, IDOK), Some(s.rect(0, y + 6, 130, 30)));
        layout.apply(false);
        if draft.rows.is_empty() {
            InvalidateRect(self.list, null(), 1);
        }
    }
}

unsafe extern "system" fn events(panel: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, data: usize) -> LRESULT {
    let ptr = data as *const Keys;
    let keys = &*ptr;
    match msg {
        WM_NCDESTROY => drop(Rc::from_raw(ptr)),
        WM_SIZE => keys.layout(),
        WM_DRAWITEM => {
            let item = &*(l as *const DRAWITEMSTRUCT);
            if let Some(i) = keys.add.iter().position(|&h| h == item.hwndItem) {
                keys.draw_option(i, item);
                return 1;
            }
        }
        WM_COMMAND if !keys.syncing.get() => keys.command(l as HWND, (w >> 16) as u32),
        WM_NOTIFY if (*(l as *const NMHDR)).hwndFrom == keys.list => match (*(l as *const NMHDR)).code {
            LVN_ITEMCHANGED if !keys.syncing.get() => {
                let selected = selected_in(keys.list);
                if selected != keys.draft.borrow().selected {
                    keys.draft.borrow_mut().selected = selected;
                    keys.layout();
                }
            }
            // Explorer extends its column dividers through the empty body.
            // Paint one uninterrupted surface below the actual header.
            NM_CUSTOMDRAW if keys.draft.borrow().rows.is_empty() => {
                let draw = &*(l as *const NMCUSTOMDRAW);
                if draw.dwDrawStage == CDDS_PREPAINT {
                    return CDRF_NOTIFYPOSTPAINT as isize;
                }
                if draw.dwDrawStage == CDDS_POSTPAINT {
                    let header = SendMessageW(keys.list, LVM_GETHEADER, 0, 0) as HWND;
                    let body = list_body(keys.list, header);
                    fill(draw.hdc, body, rgb(255, 255, 255));
                    let mid = (body.top + body.bottom) / 2;
                    let (title, hint) = create::EMPTY.split_once(". ").unwrap_or((create::EMPTY, ""));
                    let top = RECT { top: mid - keys.scale.px(23), bottom: mid, ..body };
                    let bottom = RECT { top: mid, bottom: mid + keys.scale.px(23), ..body };
                    draw_text(draw.hdc, keys.fonts.header, INK, top, title, true);
                    draw_text(draw.hdc, keys.fonts.normal, MUTED, bottom, hint, true);
                }
                return CDRF_DODEFAULT as isize;
            }
            _ => (),
        },
        _ => (),
    }
    DefSubclassProc(panel, msg, w, l)
}
