//! The versions of an index above the changes of the selected one.
use super::*;
use crate::history::{Mark, Told, View, LINE_COLUMNS, VERSION_COLUMNS};
use crate::paging::UNREAD;

const VERSIONS: usize = 511;
pub(super) const LINES: usize = 512;
const DETAILS: usize = 513;
const SUMMARY: usize = 514;
const COPY_VERSION: usize = 515;
/// Do what a double click on the selected change does.
pub(super) const ACTIVATE: u32 = WM_APP + 5;
pub(super) const HEIGHT: i32 = 448;
const VERSIONS_HEIGHT: i32 = 150;
const SIGN: i32 = 20;
/// Paints changes that were not there in time.
const LATE: usize = 1;

struct State {
    versions: HWND,
    lines: HWND,
    summary: HWND,
    copy: HWND,
    details: HWND,
    font: HFONT,
    scale: Scale,
    images: isize,
    view: RefCell<View>,
    told: Cell<Option<Told>>,
    /// Set while the lists change by themselves.
    quiet: Cell<bool>,
}

unsafe fn state<'a>(panel: HWND) -> Option<&'a State> {
    (GetWindowLongPtrW(panel, GWLP_USERDATA) as *const State).as_ref()
}

impl State {
    unsafe fn tell(&self, panel: HWND, told: Told) {
        if !self.quiet.get() {
            self.told.set(Some(told));
            SetWindowLongPtrW(GetParent(panel), GWLP_USERDATA, TOLD);
        }
    }

    unsafe fn mark(&self) -> Option<(usize, Mark)> {
        let row = selected_in(self.lines)?;
        Some((row, self.view.borrow().lines.get(row)?.mark))
    }

    unsafe fn activate(&self, panel: HWND) {
        if let Some((row, _)) = self.mark().filter(|(_, mark)| *mark != Mark::Note) {
            self.tell(panel, Told::Line(row));
        }
    }

    unsafe fn selected(&self, panel: HWND, list: HWND) {
        if list == self.versions {
            if let Some(row) = selected_in(list) {
                self.tell(panel, Told::Version(row));
            }
            return;
        }
        let mark = self.mark();
        EnableWindow(self.details, mark.is_some_and(|(_, m)| m.tone() != Tone::Plain).into());
        if let Some((row, Mark::Retry)) = mark {
            self.tell(panel, Told::Line(row));
        }
    }

    /// Have the changes in view. Those that take longer are painted later, also while the scrollbar is held, which
    /// keeps the window from hearing of them.
    unsafe fn seen(&self, list: HWND) {
        let top = SendMessageW(list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
        let seen = top..top + SendMessageW(list, LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize + 1;
        let mut view = self.view.borrow_mut();
        view.lines.reach(&seen);
        if view.lines.lacks(&seen) {
            SetTimer(list, LATE, 30, None);
        }
    }

    fn cell(&self, list: HWND, row: usize, column: usize) -> Option<(Tone, String)> {
        let view = self.view.borrow();
        if list == self.versions {
            return Some((Tone::Plain, view.versions.get(row)?.get(column)?.clone()));
        }
        let Some(line) = view.lines.get(row) else {
            return (row < view.lines.len() && column == 0).then(|| (Tone::Plain, UNREAD.into()));
        };
        // Long lists of tags stay one line of text.
        let text = view.cell(line, column).chars().take(400).collect();
        Some((line.mark.tone(), text))
    }

    unsafe fn draw(&self, draw: &NMCUSTOMDRAW) -> LRESULT {
        if draw.dwDrawStage == CDDS_PREPAINT {
            if draw.hdr.hwndFrom == self.lines {
                self.seen(draw.hdr.hwndFrom);
            }
            return CDRF_NOTIFYITEMDRAW as _;
        }
        let (list, row) = (draw.hdr.hwndFrom, draw.dwItemSpec);
        let Some((tone, _)) = self.cell(list, row, 0).filter(|_| draw.dwDrawStage == CDDS_ITEMPREPAINT) else {
            return CDRF_DODEFAULT as _;
        };
        let (dc, s) = (draw.hdc, self.scale);
        let saved = SaveDC(dc);
        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        if clip_row(list, header, draw) {
            let selected = SendMessageW(list, LVM_GETITEMSTATE, row, LVIS_SELECTED as isize) != 0;
            let hot = SendMessageW(list, LVM_GETHOTITEM, 0, 0) as usize == row;
            fill(dc, draw.rc, row_color(tone, selected, hot));
            let columns = if list == self.versions {
                VERSION_COLUMNS.len()
            } else {
                LINE_COLUMNS.len() + self.view.borrow().columns.len()
            };
            for column in 0..columns {
                let Some((_, text)) = self.cell(list, row, column) else { break };
                let mut r = RECT::default();
                SendMessageW(header, HDM_GETITEMRECT, column, &mut r as *mut RECT as isize);
                MapWindowPoints(header, list, (&mut r as *mut RECT).cast(), 2);
                r = RECT { left: r.left + s.px(6), top: draw.rc.top, right: r.right - s.px(6), bottom: draw.rc.bottom };
                if list == self.lines && column == 0 {
                    let sign = self.view.borrow().lines.get(row).map_or("", |l| l.mark.sign());
                    draw_text(dc, self.font, INK, RECT { right: r.left + s.px(12), ..r }, sign, true);
                    r.left += s.px(SIGN);
                }
                if r.right > r.left {
                    draw_text(dc, self.font, INK, r, &text, false);
                }
            }
        }
        RestoreDC(dc, saved);
        CDRF_SKIPDEFAULT as _
    }

    unsafe fn notify(&self, panel: HWND, l: LPARAM) -> LRESULT {
        let from = &*(l as *const NMHDR);
        if from.hwndFrom != self.versions && from.hwndFrom != self.lines {
            return 0;
        }
        match from.code {
            NM_CUSTOMDRAW => return self.draw(&*(l as *const NMCUSTOMDRAW)),
            NM_DBLCLK if from.hwndFrom == self.lines => self.activate(panel),
            LVN_ITEMCHANGED => self.selected(panel, from.hwndFrom),
            LVN_GETDISPINFOW => {
                // For screen readers, as rows draw themselves.
                let item = &mut (*(l as *mut NMLVDISPINFOW)).item;
                if item.mask & LVIF_TEXT != 0 && !item.pszText.is_null() && item.cchTextMax > 0 {
                    let text = self.cell(from.hwndFrom, item.iItem as usize, item.iSubItem as usize);
                    let text = wide(&text.map(|(_, text)| text).unwrap_or_default());
                    let n = (text.len() - 1).min(item.cchTextMax as usize - 1);
                    std::ptr::copy_nonoverlapping(text.as_ptr(), item.pszText, n);
                    *item.pszText.add(n) = 0;
                }
            }
            _ => (),
        }
        0
    }
}

unsafe extern "system" fn list_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    if msg == WM_CONTEXTMENU && w as HWND == hwnd && GetDlgCtrlID(hwnd) as usize == LINES {
        url_menu(hwnd, l, |row| state(GetParent(hwnd))?.view.borrow().urls(row));
        return 0;
    }
    if msg == WM_TIMER && w == LATE {
        KillTimer(hwnd, LATE);
        InvalidateRect(hwnd, null(), 0);
        return 0;
    }
    if matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN) {
        // As in the main list, select at the press.
        SetFocus(hwnd);
        if let Some(row) = row_at(hwnd, POINT { x: l as i16 as i32, y: (l >> 16) as i16 as i32 }) {
            select_in(hwnd, Some(row));
        }
        return 0;
    }
    DefSubclassProc(hwnd, msg, w, l)
}

unsafe extern "system" fn panel_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some(state) = state(hwnd) else { return DefWindowProcW(hwnd, msg, w, l) };
    match msg {
        WM_NOTIFY => return state.notify(hwnd, l),
        WM_COMMAND if w & 0xffff == DETAILS => state.activate(hwnd),
        WM_COMMAND if w & 0xffff == COPY_VERSION => {
            if let Some(row) = selected_in(state.versions) {
                state.tell(hwnd, Told::CopyVersion(row));
            }
        }
        ACTIVATE => state.activate(hwnd),
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => return form_color(w as HDC, l as HWND),
        WM_SETFOCUS => _ = SetFocus(state.versions),
        WM_NCDESTROY => {
            let owned = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut State;
            ImageList_Destroy((*owned).images);
            drop(Box::from_raw(owned));
            return DefWindowProcW(hwnd, msg, w, l);
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

pub(super) unsafe fn add(
    dlg: HWND,
    s: Scale,
    font: HFONT,
    id: usize,
    (left, y, width): (i32, i32, i32),
    view: &View,
) -> HWND {
    // Registering it again changes nothing.
    RegisterClassExW(&WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        hInstance: GetModuleHandleW(null()),
        lpszClassName: w!("NovaHistory"),
        lpfnWndProc: Some(panel_proc),
        hbrBackground: GetStockObject(WHITE_BRUSH) as HBRUSH,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..Default::default()
    });
    let panel = child(dlg, w!("NovaHistory"), id, WS_VISIBLE | WS_CLIPCHILDREN, WS_EX_CONTROLPARENT);
    s.place(panel, left, y, width, HEIGHT);
    let images = ImageList_Create(1, s.px(ROW_HEIGHT), ILC_COLOR32, 1, 1);
    let list = |id: usize, columns: &[&str], widths: &[i32], y: i32, height: i32| {
        let list = pane::list_view(panel, id, columns, list_proc);
        SetWindowLongW(list, GWL_EXSTYLE, GetWindowLongW(list, GWL_EXSTYLE) | WS_EX_CLIENTEDGE as i32);
        // One image list sets the row height of both.
        SetWindowLongW(list, GWL_STYLE, GetWindowLongW(list, GWL_STYLE) | LVS_SHAREIMAGELISTS as i32);
        SendMessageW(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, images);
        set_font(list, font);
        for (i, w) in widths.iter().enumerate() {
            SendMessageW(list, LVM_SETCOLUMNWIDTH, i, s.px(*w) as isize);
        }
        s.place(list, 0, y, width, height);
        ShowWindow(list, SW_SHOWNA);
        list
    };
    // Tab follows the order of creation.
    let versions = list(VERSIONS, &VERSION_COLUMNS, &[156, 168, 80, width - 428], 0, VERSIONS_HEIGHT);
    let copy = button(panel, COPY_VERSION, "Copy version ID", WS_VISIBLE | WS_DISABLED | BS_PUSHBUTTON as u32);
    set_font(copy, font);
    s.place(copy, width - 228, VERSIONS_HEIGHT + 8, 128, 28);
    let details = button(panel, DETAILS, "Details", WS_VISIBLE | WS_DISABLED | BS_PUSHBUTTON as u32);
    set_font(details, font);
    s.place(details, width - 92, VERSIONS_HEIGHT + 8, 92, 28);
    let top = VERSIONS_HEIGHT + 44;
    let lines = list(LINES, &LINE_COLUMNS, &[224, 124], top, HEIGHT - top);
    let summary = child(panel, w!("STATIC"), SUMMARY, WS_VISIBLE | SS_NOPREFIX | SS_CENTERIMAGE, 0);
    set_font(summary, font);
    s.place(summary, 0, VERSIONS_HEIGHT + 8, width - 236, 28);
    let state = State {
        versions,
        lines,
        summary,
        copy,
        details,
        font,
        scale: s,
        images,
        view: RefCell::default(),
        told: Cell::default(),
        quiet: Cell::new(false),
    };
    SetWindowLongPtrW(panel, GWLP_USERDATA, Box::into_raw(Box::new(state)) as isize);
    set(panel, view);
    panel
}

pub(super) unsafe fn take(panel: HWND) -> Option<Told> {
    state(panel)?.told.take()
}

/// Repaint only what differs, so that the lists keep their place.
pub(super) unsafe fn set(panel: HWND, view: &View) {
    let Some(state) = state(panel) else { return };
    state.quiet.set(true);
    let old = state.view.replace(view.clone());
    let count = |list: HWND, n: usize| {
        SendMessageW(list, LVM_SETITEMCOUNT, n, (LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL) as isize);
    };
    if old.columns != view.columns {
        let same = old.columns.iter().zip(&view.columns).take_while(|(a, b)| a == b).count();
        for i in (same..old.columns.len()).rev() {
            SendMessageW(state.lines, LVM_DELETECOLUMN, LINE_COLUMNS.len() + i, 0);
        }
        for (i, name) in view.columns.iter().enumerate().skip(same) {
            let mut title = wide(name);
            let column = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_WIDTH | LVCF_SUBITEM,
                pszText: title.as_mut_ptr(),
                cx: state.scale.px(if matches!(name.as_str(), "Size" | "Files") { 108 } else { 154 }),
                iSubItem: (LINE_COLUMNS.len() + i) as i32,
                ..Default::default()
            };
            SendMessageW(state.lines, LVM_INSERTCOLUMNW, LINE_COLUMNS.len() + i, &column as *const _ as isize);
        }
    }
    if old.versions != view.versions {
        count(state.versions, view.versions.len());
        InvalidateRect(state.versions, null(), 0);
    }
    if !view.versions.is_empty() && selected_in(state.versions) != Some(view.selected) {
        select_in(state.versions, Some(view.selected));
        SendMessageW(state.versions, LVM_ENSUREVISIBLE, view.selected, 0);
    }
    EnableWindow(state.copy, view.versions.get(view.selected).is_some_and(|v| !v[3].is_empty()).into());
    if old.summary != view.summary {
        SetWindowTextW(state.summary, wide(&view.summary).as_ptr());
    }
    let other = old.selected != view.selected || old.versions != view.versions;
    if other {
        select_in(state.lines, None);
        if old.lines.len().min(view.lines.len()) > 0 {
            SendMessageW(state.lines, LVM_ENSUREVISIBLE, 0, 0);
        }
    }
    if old.lines.len() != view.lines.len() {
        count(state.lines, view.lines.len());
    }
    if other || old.lines.len() > view.lines.len() {
        InvalidateRect(state.lines, null(), 0);
    } else {
        // The others are painted once they are scrolled to.
        let top = SendMessageW(state.lines, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
        let end = top + SendMessageW(state.lines, LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize + 1;
        for i in (top..end.min(view.lines.len())).filter(|i| old.lines.get(*i) != view.lines.get(*i)) {
            SendMessageW(state.lines, LVM_REDRAWITEMS, i, i as isize);
        }
    }
    state.quiet.set(false);
    // Another line may be in the selected place.
    let mark = state.mark();
    EnableWindow(state.details, mark.is_some_and(|(_, m)| m.tone() != Tone::Plain).into());
}
