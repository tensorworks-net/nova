//! Native handles and text buffers belong to the UI thread.
mod columns;
mod create;
mod facts;
mod history;
#[cfg(test)]
mod paint;
mod pane;
mod preview;
mod rows;
mod shell;
use crate::columns::Header;
use crate::controller::{page_form, read_height, with_values, Bus, Controller, Editor, Event, Field, Pages, Ui};
use crate::detail::Shared;
use crate::graph;
use crate::limit::Limit;
use crate::paging::UNREAD;
use crate::rows::{same_at, Rows};
use crate::shield::{self, Motion, Shields};
use crate::view::*;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};
use windows_sys::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::{
            Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK},
            Gdi::*,
        },
        System::{DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*, Ole::CF_UNICODETEXT, SystemServices::*},
        UI::{
            Controls::{Dialogs::*, *},
            HiDpi::*,
            Input::KeyboardAndMouse::*,
            Shell::{
                DefSubclassProc, RemoveWindowSubclass, SHDefExtractIconW, SHGetStockIconInfo,
                SetCurrentProcessExplicitAppUserModelID, SetWindowSubclass, SHGSI_ICONLOCATION, SHSTOCKICONINFO,
                SIID_DOCNOASSOC, SIID_FOLDER,
            },
            WindowsAndMessaging::*,
        },
    },
};

const WAKE: u32 = WM_APP + 1;
const FRAME: Duration = Duration::from_millis(16);
const PEER_TIMER: usize = 1;
const SEARCH_TIMER: usize = 2;
const FILTER_TIMER: usize = 3;
const LOADING_TIMER: usize = 4;
const SHIELD_TIMER: usize = 5;
const PREVIEW_TIMER: usize = 6;
const TRANSFER_TIMER: usize = 7;
const OPEN_TIMER: usize = 8;
/// How long the window waits for its first page, so it does not open empty and fill in.
const OPENING: u32 = 200;
const NAV: usize = 100;
const SEARCH: usize = 101;
const TABLE: usize = 102;
const TOOLS: usize = 200;
const ROW: usize = 300;
const ROW_END: usize = 400;
const ADVANCED: usize = 411;
const STATUS: usize = 404;
const TREE: usize = 405;
const FILTER: usize = 406;
const PEERS: usize = 407;
const FIELDS: usize = 408;
const TABS: usize = 410;
const FORM_BUTTON: usize = 1000;
const FOLDER_EDIT: i32 = 900;
const FOLDER_BROWSE: i32 = 901;
const FOLDER_RESET: i32 = 902;
const MENU: usize = 800;
/// The button of a window that is apart from the ones that end it.
const ASIDE: usize = FORM_BUTTON + 500;
const STRIP_HEIGHT: i32 = 34;
/// Answers of a form that stays open.
const TOLD: isize = 790;
const NEWS: isize = 791;
/// Sliders take the number of their field from here.
const SLIDER: usize = 700;
/// Missing from windows-sys.
const TBM_GETPOS: u32 = WM_USER;
const SLIDER_MOVED: u32 = WM_APP + 2;
const SLIDER_TYPED: u32 = WM_APP + 3;
const LIMIT_HEIGHT: i32 = 88;
const ALLOCATION: i32 = 910;
const FORM_HINT: i32 = 911;
const MENU_WIDTH: i32 = 170;
/// Between the sidebar and what is right of it.
const MARGIN: i32 = 12;
/// How far the edge of the sidebar can be grabbed to its left and right.
const EDGE: (i32, i32) = (4, 6);
const GUTTER: i32 = 12;
const ROW_HEIGHT: i32 = 22;
const STATUS_SLOT: i32 = 22;
const ICON_SLOT: i32 = 22;
const NAV_HEIGHT: i32 = 26;
/// Room below a list for the buttons of its rows, and below the pane, which has them beside its tabs.
const FOOT: i32 = 63;
const PANE_FOOT: i32 = 31;
const FORM_WIDTH: i32 = 544;
const FOLLOW_WARNING: i32 = 746;
const CREATE_WIDTH: i32 = 724;
/// Sent to the window by the button of a page's form.
const SUBMIT: usize = 409;
const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}
const LIGHT: u32 = rgb(237, 242, 248);
const PAGE_BG: u32 = rgb(245, 247, 251);
const TABLE_BORDER: u32 = rgb(191, 204, 222);
const INK: u32 = rgb(28, 40, 59);
const MUTED: u32 = rgb(88, 106, 130);
const BLUE: u32 = rgb(32, 81, 189);
/// Text on a selected row of a menu.
const DEEP_BLUE: u32 = rgb(18, 53, 127);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().map(|v| if v == 0 { 0xfffd } else { v }).chain(Some(0)).collect()
}
unsafe fn text(hwnd: HWND) -> String {
    let mut buf = vec![0; GetWindowTextLengthW(hwnd) as usize + 1];
    let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    String::from_utf16_lossy(&buf[..n as usize])
}
unsafe fn child(parent: HWND, class: PCWSTR, id: usize, style: u32, ex: u32) -> HWND {
    CreateWindowExW(
        ex,
        class,
        w!(""),
        WS_CHILD | WS_TABSTOP | style,
        0,
        0,
        0,
        0,
        parent,
        id as HMENU,
        GetModuleHandleW(null()),
        null(),
    )
}
unsafe fn list_style(list: HWND, style: u32) {
    SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, style as isize);
    // Even without LVS_EX_LABELTIP Windows shows clipped first-column labels.
    let tips = SendMessageW(list, LVM_GETTOOLTIPS, 0, 0) as HWND;
    if !tips.is_null() {
        SendMessageW(tips, TTM_ACTIVATE, 0, 0);
    }
}

unsafe fn edit_box(parent: HWND, id: usize, style: u32) -> HWND {
    let edit = child(parent, w!("EDIT"), id, style, WS_EX_CLIENTEDGE);
    buffer_edit(edit);
    edit
}

unsafe fn buffer_edit(edit: HWND) {
    SetWindowSubclass(edit, Some(edit_proc), 0, 0);
    if GetWindowLongW(edit, GWL_STYLE) & ES_MULTILINE == 0 {
        // Editable combo boxes already have their font when we attach.
        let font = SendMessageW(edit, WM_GETFONT, 0, 0) as HFONT;
        SetWindowSubclass(edit, Some(edit_frame), 0, font_height(edit, font) as usize);
    }
}

/// Let EDIT find word boundaries, including in multiline and password controls.
/// Only the current UI thread sees the modifiers, for one synchronous key message.
unsafe fn word_arrow(hwnd: HWND, key: u16, extend: bool) {
    let mut saved = [0u8; 256];
    if GetKeyboardState(saved.as_mut_ptr()) == 0 {
        return;
    }
    let mut keys = saved;
    keys[VK_MENU as usize] = 0;
    keys[VK_CONTROL as usize] = 0x80;
    keys[VK_SHIFT as usize] = if extend { 0x80 } else { 0 };
    if SetKeyboardState(keys.as_ptr()) != 0 {
        DefSubclassProc(hwnd, WM_KEYDOWN, key as usize, 1);
        SetKeyboardState(saved.as_ptr());
    }
}

unsafe fn delete_word(hwnd: HWND, direction: u16) {
    if GetWindowLongW(hwnd, GWL_STYLE) & ES_READONLY != 0 {
        return;
    }
    let (mut start, mut end) = (0u32, 0u32);
    SendMessageW(hwnd, EM_GETSEL, &mut start as *mut _ as usize, &mut end as *mut _ as isize);
    if start == end {
        word_arrow(hwnd, direction, true);
    }
    // Keep this one undoable edit, including when replacing an existing selection.
    SendMessageW(hwnd, EM_REPLACESEL, 1, w!("") as isize);
}

unsafe fn font_height(hwnd: HWND, font: HFONT) -> i32 {
    if font.is_null() {
        return 0;
    }
    let dc = GetDC(hwnd);
    let old = SelectObject(dc, font);
    let mut metrics = TEXTMETRICW::default();
    GetTextMetricsW(dc, &mut metrics);
    SelectObject(dc, old);
    ReleaseDC(hwnd, dc);
    metrics.tmHeight
}

/// Windows draws the themed border, but leaves the extra non-client space
/// untouched. Match the edit's background, including read-only form fields.
unsafe fn paint_edit_padding(hwnd: HWND, dc: HDC) {
    let mut window = RECT::default();
    GetWindowRect(hwnd, &mut window);
    let mut client = RECT::default();
    GetClientRect(hwnd, &mut client);
    MapWindowPoints(hwnd, null_mut(), (&mut client as *mut RECT).cast(), 2);
    OffsetRect(&mut client, -window.left, -window.top);
    let border = client.left;
    let end = window.bottom - window.top - border;
    if client.top <= border && client.bottom >= end {
        return;
    }
    let msg = if GetWindowLongW(hwnd, GWL_STYLE) & ES_READONLY != 0 || IsWindowEnabled(hwnd) == 0 {
        WM_CTLCOLORSTATIC
    } else {
        WM_CTLCOLOREDIT
    };
    let saved = SaveDC(dc);
    let brush = SendMessageW(GetParent(hwnd), msg, dc as usize, hwnd as isize) as HBRUSH;
    FillRect(dc, &RECT { top: border, bottom: client.top, ..client }, brush);
    FillRect(dc, &RECT { top: client.bottom, bottom: end, ..client }, brush);
    RestoreDC(dc, saved);
}

/// A single-line EDIT lays out text at the top of its client area. Center the
/// client itself so the caret, selection and cue banner move with the text.
unsafe extern "system" fn edit_frame(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, height: usize) -> LRESULT {
    // The padding is still part of the field for clicks and text selection.
    if msg == WM_NCHITTEST {
        return HTCLIENT as isize;
    }
    let result = DefSubclassProc(hwnd, msg, w, l);
    match msg {
        WM_SETFONT => {
            let next = font_height(hwnd, w as HFONT) as usize;
            if next != height {
                SetWindowSubclass(hwnd, Some(edit_frame), 0, next);
                let flags = SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER;
                SetWindowPos(hwnd, null_mut(), 0, 0, 0, 0, flags);
            }
        }
        WM_NCCALCSIZE if height > 0 => {
            // With wParam set, the first RECT of NCCALCSIZE_PARAMS is the new client.
            let rect = &mut *(l as *mut RECT);
            let extra = rect.bottom - rect.top - height as i32;
            if extra > 0 {
                rect.top += extra / 2;
                rect.bottom = rect.top + height as i32;
            }
        }
        WM_NCPAINT => {
            let dc = GetWindowDC(hwnd);
            if !dc.is_null() {
                paint_edit_padding(hwnd, dc);
                ReleaseDC(hwnd, dc);
            }
        }
        WM_PRINT if l & PRF_NONCLIENT as isize != 0 => paint_edit_padding(hwnd, w as HDC),
        _ => {}
    }
    result
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    match msg {
        // TranslateMessage turns Ctrl+Backspace into DEL. Plain EDIT inserts it literally.
        WM_CHAR if w == 0x7f => {
            delete_word(hwnd, VK_LEFT);
            return 0;
        }
        WM_KEYDOWN if w == VK_DELETE as usize && GetKeyState(VK_CONTROL as i32) < 0 => {
            delete_word(hwnd, VK_RIGHT);
            return 0;
        }
        WM_SYSKEYDOWN if matches!(w as u16, VK_LEFT | VK_RIGHT) && GetKeyState(VK_MENU as i32) < 0 => {
            word_arrow(hwnd, w as u16, GetKeyState(VK_SHIFT as i32) < 0);
            return 0;
        }
        _ => {}
    }
    // A scrolling read-only EDIT paints just the changed highlight during a drag.
    // Toggling WM_SETREDRAW also hides its scrollbar and forces a full repaint
    // on every mouse move. Let the control handle selection and autoscroll together.
    let readonly_text = ES_READONLY | ES_MULTILINE;
    if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_MOUSEMOVE | WM_TIMER)
        && GetWindowLongW(hwnd, GWL_STYLE) & readonly_text == readonly_text
    {
        return DefSubclassProc(hwnd, msg, w, l);
    }
    let selecting = match msg {
        WM_ERASEBKGND => return 1,
        WM_PAINT if w == 0 => {
            paint_buffered(hwnd);
            return 0;
        }
        EM_SETSEL | WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => true,
        WM_MOUSEMOVE | WM_TIMER => GetCapture() == hwnd,
        WM_KEYDOWN => matches!(w as u16, VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN | VK_HOME | VK_END | VK_PRIOR | VK_NEXT),
        _ => false,
    };
    if !selecting || GetFocus() != hwnd || IsWindowVisible(hwnd) == 0 {
        return DefSubclassProc(hwnd, msg, w, l);
    }

    let dragging = matches!(msg, WM_MOUSEMOVE | WM_TIMER);
    let range = || DefSubclassProc(hwnd, EM_GETSEL, 0, 0) as u32;
    let before = dragging.then(range);
    // EDIT also draws directly while changing a selection, outside WM_PAINT.
    // Let it update the range and caret, then present the new selection in one frame.
    DefSubclassProc(hwnd, WM_SETREDRAW, 0, 0);
    let result = DefSubclassProc(hwnd, msg, w, l);
    DefSubclassProc(hwnd, WM_SETREDRAW, 1, 0);
    // Pointer movement within the same character needs no new frame. Long ranges
    // that cannot fit in EM_GETSEL's packed return value always get one.
    if before.is_some_and(|old| old != u32::MAX && old == range()) {
        return result;
    }
    // Multiline edits defer scrolling to the caret while drawing is disabled.
    if msg != EM_SETSEL && GetWindowLongW(hwnd, GWL_STYLE) & ES_MULTILINE != 0 {
        DefSubclassProc(hwnd, EM_SCROLLCARET, 0, 0);
    }
    RedrawWindow(hwnd, null(), null_mut(), RDW_INVALIDATE | RDW_UPDATENOW);
    result
}

unsafe fn button(parent: HWND, id: usize, caption: &str, style: u32) -> HWND {
    let hwnd = child(parent, w!("BUTTON"), id, style, 0);
    SetWindowSubclass(hwnd, Some(button_proc), id, 0);
    SetWindowTextW(hwnd, wide(caption).as_ptr());
    hwnd
}

unsafe extern "system" fn button_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            if IsWindowEnabled(hwnd) != 0 {
                DefSubclassProc(hwnd, WM_LBUTTONDOWN, w, l);
                DefSubclassProc(hwnd, WM_LBUTTONUP, w & !(MK_LBUTTON as usize), l);
            }
            0
        }
        WM_LBUTTONUP => 0,
        _ => DefSubclassProc(hwnd, msg, w, l),
    }
}

/// Paint a native control in one step instead of erasing it first.
unsafe fn paint_buffered(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let dc = BeginPaint(hwnd, &mut ps);
    buffered(dc, &ps.rcPaint, |dc| {
        fill(dc, ps.rcPaint, PAGE_BG);
        DefSubclassProc(hwnd, WM_ERASEBKGND, dc as usize, 0);
        DefSubclassProc(hwnd, WM_PRINTCLIENT, dc as usize, PRF_CLIENT as isize);
    });
    EndPaint(hwnd, &ps);
}

unsafe extern "system" fn status_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) {
        let mut peers = RECT::default();
        let point = POINT { x: l as i16 as i32, y: (l >> 16) as i16 as i32 };
        if SendMessageW(hwnd, SB_GETRECT, 2, &mut peers as *mut _ as isize) != 0 && PtInRect(&peers, point) != 0 {
            SendMessageW(GetParent(hwnd), WM_COMMAND, crate::menu::Command::Peers as usize, 0);
            return 0;
        }
    }
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint_buffered(hwnd);
            0
        }
        _ => DefSubclassProc(hwnd, msg, w, l),
    }
}

unsafe fn set_font(hwnd: HWND, font: HFONT) {
    SendMessageW(hwnd, WM_SETFONT, font as usize, 1);
}
unsafe fn fill(dc: HDC, rect: RECT, color: u32) {
    SetDCBrushColor(dc, color);
    FillRect(dc, &rect, GetStockObject(DC_BRUSH));
}
unsafe fn buffered(target: HDC, rect: &RECT, draw: impl FnOnce(HDC)) {
    let mut dc = null_mut();
    let buffer = BeginBufferedPaint(target, rect, BPBF_COMPATIBLEBITMAP, null(), &mut dc);
    if buffer == 0 {
        draw(target);
    } else {
        draw(dc);
        EndBufferedPaint(buffer, 1);
    }
}
unsafe fn draw_text(dc: HDC, font: HFONT, color: u32, mut rect: RECT, value: &str, center: bool) {
    let old = SelectObject(dc, font);
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, color);
    let format = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS | if center { DT_CENTER } else { DT_LEFT };
    DrawTextW(dc, wide(value).as_ptr(), -1, &mut rect, format);
    SelectObject(dc, old);
}

#[derive(Copy, Clone)]
struct Scale(i32);
impl Scale {
    fn px(self, n: i32) -> i32 {
        (n * self.0 + 48) / 96
    }
    fn rect(self, x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT { left: self.px(x), top: self.px(y), right: self.px(x + w), bottom: self.px(y + h) }
    }
    unsafe fn place(self, hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
        MoveWindow(hwnd, self.px(x), self.px(y), self.px(w.max(1)), self.px(h.max(1)), 1);
    }
    unsafe fn font(self, size: i32, weight: i32) -> HFONT {
        self.face(size, weight, w!("Segoe UI"))
    }
    unsafe fn icon_font(self, size: i32) -> HFONT {
        self.face(size, 400, w!("Segoe MDL2 Assets"))
    }
    unsafe fn face(self, size: i32, weight: i32, name: PCWSTR) -> HFONT {
        CreateFontW(
            -self.px(size),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            name,
        )
    }
}

#[derive(Clone, Copy)]
struct FormFonts {
    normal: HFONT,
    input: HFONT,
    compact: HFONT,
    header: HFONT,
}

struct Fonts {
    normal: HFONT,
    input: HFONT,
    compact: HFONT,
    title: HFONT,
    header: HFONT,
    small: HFONT,
    icons: HFONT,
    badge: HFONT,
}
impl Fonts {
    fn form(&self) -> FormFonts {
        FormFonts { normal: self.normal, input: self.input, compact: self.compact, header: self.header }
    }

    unsafe fn new(s: Scale) -> Self {
        Self {
            normal: s.font(13, 400),
            input: s.font(16, 400),
            compact: s.font(15, 400),
            title: s.font(18, 600),
            header: s.font(13, 600),
            small: s.font(12, 400),
            icons: s.icon_font(14),
            badge: s.icon_font(9),
        }
    }
}
impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            for h in
                [self.normal, self.input, self.compact, self.title, self.header, self.small, self.icons, self.badge]
            {
                DeleteObject(h);
            }
        }
    }
}

#[derive(Default)]
struct Display {
    location: Location,
    pages: Vec<(Item, String)>,
    locked: Vec<bool>,
    tools: Vec<Action>,
    adding: Vec<Action>,
    rows: RefCell<Rows>,
    catalog: Option<Arc<Catalog>>,
    download_options: Vec<(Action, String)>,
    /// Your indexes that each page in the sidebar can be added to.
    /// Rows have a download state.
    progress: bool,
    /// Rows have an icon.
    icons: bool,
    /// Buttons above the list that do nothing now.
    idle: Vec<Action>,
    pane: bool,
    columns: Vec<Header>,
    title: String,
    subtitle: String,
    range: String,
    empty: (&'static str, &'static str),
    search: bool,
    welcome: bool,
}

impl Display {
    fn is_transfers(&self) -> bool {
        self.location.page == Page::Transfers
    }

    /// Room for the icons in front of a name.
    fn inset(&self) -> i32 {
        let icon = if self.icons { ICON_SLOT } else { 0 };
        let state = if self.progress { STATUS_SLOT } else { 0 };
        icon + state
    }

    fn show_empty_state(&self) -> bool {
        self.location.page.show_empty_state(self.rows.borrow().is_empty())
    }

    /// None if the row is not there, or still being read.
    fn row(&self, i: Option<usize>) -> Option<Arc<Row>> {
        self.rows.borrow().arc(i?).cloned()
    }
}

unsafe fn row_popup(
    actions: &[Action],
    options: &[(Action, String)],
    add: &[(Action, String)],
    default: Option<Action>,
) -> (HMENU, Vec<Action>) {
    let menu = CreatePopupMenu();
    let mut commands = Vec::new();
    let submenu = |commands: &mut Vec<Action>, options: &[(Action, String)]| {
        let Some((first, _)) = options.first() else { return };
        let sub = CreatePopupMenu();
        for (target, name) in options {
            commands.push(*target);
            AppendMenuW(sub, MF_STRING, commands.len(), wide(&name.replace('&', "&&")).as_ptr());
        }
        if AppendMenuW(menu, MF_POPUP, sub as usize, wide(first.label()).as_ptr()) == 0 {
            DestroyMenu(sub);
        }
    };
    for &action in actions {
        if matches!(action, Action::Remove | Action::DeleteTransfer | Action::Unfollow) {
            submenu(&mut commands, add);
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
        }
        if let Some(options) = action.priorities() {
            submenu(&mut commands, &options);
            continue;
        }
        commands.push(action);
        AppendMenuW(menu, MF_STRING, commands.len(), wide(action.label()).as_ptr());
        if action == Action::Download {
            submenu(&mut commands, options);
        }
    }
    if !actions.iter().any(|a| matches!(a, Action::Remove | Action::DeleteTransfer | Action::Unfollow)) {
        submenu(&mut commands, add);
    }
    if let Some(i) = commands.iter().position(|&a| Some(a) == default) {
        SetMenuDefaultItem(menu, i as u32 + 1, 0);
    }
    (menu, commands)
}

const INDEX_ICON: &str = "\u{e8fd}";
const PEER_ICON: &str = "\u{e77b}";
/// Where a shield is in its row of the sidebar.
fn shield_place(s: Scale, row: RECT) -> RECT {
    let (size, right) = (s.px(shield::SIZE as i32), row.right - s.px(6));
    let top = (row.top + row.bottom - size) / 2;
    RECT { left: right - size, top, right, bottom: top + size }
}

unsafe fn draw_shield(dc: HDC, place: RECT, picture: shield::Picture, color: u32, background: u32) {
    let size = place.right - place.left;
    let mix = |cover: u8, shift: u32| {
        let part = |color: u32, share: u32| (color >> shift & 255) * share;
        (part(color, cover.into()) + part(background, 255 - u32::from(cover))) / 255
    };
    // A bitmap has red and blue the other way around.
    let pixels: Vec<u32> =
        picture.mask(size as usize).into_iter().map(|c| mix(c, 0) << 16 | mix(c, 8) << 8 | mix(c, 16)).collect();
    let header = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: size,
        biHeight: -size,
        biPlanes: 1,
        biBitCount: 32,
        ..Default::default()
    };
    let info = BITMAPINFO { bmiHeader: header, ..Default::default() };
    let (width, lines) = (size as u32, size as u32);
    let bits = pixels.as_ptr().cast();
    SetDIBitsToDevice(dc, place.left, place.top, width, lines, 0, 0, 0, lines, bits, &info, DIB_RGB_COLORS);
}

/// The percentage shows in white over the filled part and in ink over the rest.
unsafe fn draw_bar(dc: HDC, s: Scale, font: HFONT, r: RECT, bar: &graph::Bar) {
    let height = s.px(graph::BAR_HEIGHT);
    let top = (r.top + r.bottom - height) / 2;
    let whole = RECT { top, bottom: top + height, ..r };
    let value = bar.label();
    for (offset, width, color) in bar.segments(r.right - r.left) {
        let left = r.left + offset;
        let part = RECT { left, right: left + width, ..whole };
        let ink = if color == graph::TRACK { INK } else { rgb(255, 255, 255) };
        let (red, green, blue) = color;
        let saved = SaveDC(dc);
        IntersectClipRect(dc, part.left, part.top, part.right, part.bottom);
        fill(dc, part, rgb(red.into(), green.into(), blue.into()));
        draw_text(dc, font, ink, whole, &value, true);
        RestoreDC(dc, saved);
    }
}

/// Changing a list column can synchronously lay out and repaint its header.
unsafe fn set_column_width(list: HWND, i: usize, width: i32) {
    if SendMessageW(list, LVM_GETCOLUMNWIDTH, i, 0) != width as isize {
        SendMessageW(list, LVM_SETCOLUMNWIDTH, i, width as isize);
    }
}

struct Layout {
    parent: HWND,
    changes: Vec<(HWND, RECT, SET_WINDOW_POS_FLAGS)>,
}
impl Layout {
    unsafe fn place(&mut self, hwnd: HWND, bounds: Option<RECT>) {
        let visible = GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_VISIBLE != 0;
        let mut flags = SWP_NOACTIVATE | SWP_NOZORDER;
        if let Some(rect) = bounds {
            if visible {
                let mut old = RECT::default();
                GetWindowRect(hwnd, &mut old);
                MapWindowPoints(null_mut(), self.parent, (&mut old as *mut RECT).cast(), 2);
                if EqualRect(&old, &rect) != 0 {
                    return;
                }
            } else {
                flags |= SWP_SHOWWINDOW;
            }
            self.changes.push((hwnd, rect, flags | SWP_NOCOPYBITS));
        } else if visible {
            self.changes.push((hwnd, RECT::default(), flags | SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE));
        }
    }

    unsafe fn apply(mut self, defer_paint: bool) {
        if self.changes.is_empty() {
            return;
        }
        if defer_paint {
            for (_, _, flags) in &mut self.changes {
                *flags |= SWP_NOREDRAW;
            }
        }
        let mut batch = BeginDeferWindowPos(self.changes.len() as i32);
        for &(hwnd, r, flags) in &self.changes {
            if batch.is_null() {
                break;
            }
            batch = DeferWindowPos(batch, hwnd, null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
        }
        if batch.is_null() || EndDeferWindowPos(batch) == 0 {
            // DeferWindowPos discards the batch on allocation failure.
            for (hwnd, r, flags) in self.changes {
                SetWindowPos(hwnd, null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
            }
        }
    }
}

struct Win {
    hwnd: HWND,
    bus: Bus,
    /// Nova starts, and its window is not shown yet.
    opening: Cell<bool>,
    /// The window is hidden or minimized, where Windows drops what was painted.
    away: Cell<bool>,
    /// The window is back but kept off the screen until it is painted.
    cloaked: Cell<bool>,
    scale: Cell<Scale>,
    fonts: RefCell<Fonts>,
    nav: HWND,
    table: HWND,
    search: HWND,
    tools: [HWND; 6],
    /// What the selected row offers, below a list without tabs.
    row: [HWND; 2],
    /// A row was painted before it was read.
    /// Whether rows were painted that had not been read yet.
    blank: Cell<bool>,
    /// Shows rows that arrived. It also works while a scrollbar is held, when Windows runs a loop of its own.
    arrivals: OnceCell<Arrivals>,
    inbox: OnceCell<Inbox>,
    advanced: HWND,
    /// The width of the sidebar that was chosen, and where its edge is held.
    side: Cell<i32>,
    side_grab: Cell<Option<i32>>,
    preview_pending: Cell<Option<i32>>,
    preview_frame: Cell<Option<Instant>>,
    /// Where the width is kept.
    profile: OnceCell<PathBuf>,
    bar: HWND,
    status: RefCell<[String; 3]>,
    tray: shell::Tray,
    view: RefCell<Display>,
    group: RefCell<TransferSelection>,
    pane: pane::Pane,
    kinds: Cell<[HICON; 2]>,
    updating: Cell<bool>,
    /// The page is redrawn as a whole, so controls must not paint while it is arranged.
    switching: Cell<bool>,
    /// The settings window while it is open.
    dialog: Cell<HWND>,
    form: RefCell<Option<PageForm>>,
    /// The context target stays highlighted from right press through menu dismissal.
    nav_pressed: Cell<bool>,
    marked: RefCell<Option<Page>>,
    transfers_paused: Cell<bool>,
    motion: RefCell<Motion>,
    /// The control to return to when the window is active again.
    focus: Cell<HWND>,
    preview: Rc<preview::Preview>,
}

/// The form of the page on the screen.
struct PageForm {
    page: Page,
    panel: HWND,
    height: i32,
    fields: Vec<Field<'static>>,
    controls: Vec<HWND>,
    keys: Option<Rc<create::Keys>>,
}

impl PageForm {
    /// The values are those of the form it replaces.
    unsafe fn new(
        parent: HWND,
        bus: &Bus,
        s: Scale,
        fonts: FormFonts,
        page: &Page,
        catalog: &Catalog,
        values: &[String],
    ) -> Option<Self> {
        let (fields, ok) = page_form(page)?;
        let shown = with_values(&fields, values);
        let panel = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            w!("NovaPage"),
            w!(""),
            WS_CHILD | WS_CLIPCHILDREN,
            0,
            0,
            0,
            0,
            parent,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        let creating = *page == Page::Create;
        let width = if creating { CREATE_WIDTH } else { FORM_WIDTH };
        let controls = add_fields(panel, s, fonts, &shown, (0, 0, width), &mut vec![]);
        let keys = creating.then(|| create::Keys::new(panel, bus, s, fonts, catalog, values));
        let y = if creating { create::HEIGHT - 30 } else { fields.iter().map(field_height).sum::<i32>() + 4 };
        let submit = button(panel, IDOK as usize, ok, WS_VISIBLE | BS_DEFPUSHBUTTON as u32);
        set_font(submit, fonts.normal);
        s.place(submit, 0, y, 130, 30);
        Some(Self { page: page.clone(), panel, height: y + 30, fields, controls, keys })
    }

    unsafe fn values(&self) -> Vec<String> {
        let mut values = read_fields(&self.controls, &self.fields, 0);
        if let Some(keys) = &self.keys {
            values.push(keys.value());
        }
        values
    }
}

// A single-line Windows edit can discard everything after the first newline.
// Strip surrounding whitespace before that happens, without changing the clipboard.
unsafe extern "system" fn follow_edit(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    if msg == WM_PASTE && OpenClipboard(hwnd) != 0 {
        let data = GetClipboardData(CF_UNICODETEXT as u32);
        let mut paste = None;
        if !data.is_null() {
            let ptr = GlobalLock(data) as *const u16;
            if !ptr.is_null() {
                let units = std::slice::from_raw_parts(ptr, GlobalSize(data) / 2);
                if let Some(end) = units.iter().position(|&u| u == 0) {
                    let input = zeroize::Zeroizing::new(String::from_utf16_lossy(&units[..end]));
                    paste = Some(zeroize::Zeroizing::new(wide(input.trim())));
                }
                GlobalUnlock(data);
            }
        }
        CloseClipboard();
        if let Some(paste) = paste {
            SendMessageW(hwnd, EM_REPLACESEL, 1, paste.as_ptr() as isize);
            return 0;
        }
    }
    DefSubclassProc(hwnd, msg, w, l)
}

unsafe extern "system" fn page_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND if w == IDOK as usize => SendMessageW(GetParent(hwnd), WM_COMMAND, SUBMIT, 0),
        WM_COMMAND if w & 0xffff == 10 && w >> 16 == EN_CHANGE as usize => {
            let warning = GetDlgItem(hwnd, FOLLOW_WARNING);
            if !warning.is_null() {
                let input = zeroize::Zeroizing::new(text(l as HWND));
                let message = crate::controller::follow_warning(&input);
                if text(warning) != message {
                    SetWindowTextW(warning, wide(message).as_ptr());
                }
            }
            0
        }
        // The Follow form has two full-width inputs. Create lays out its own
        // controls, including the index name, in its subclass.
        WM_SIZE if !GetDlgItem(hwnd, 11).is_null() => {
            let width = l as u16 as i32;
            for id in [10, 11, FOLLOW_WARNING] {
                let input = GetDlgItem(hwnd, id);
                let mut r = RECT::default();
                GetWindowRect(input, &mut r);
                SetWindowPos(
                    input,
                    null_mut(),
                    0,
                    0,
                    width,
                    r.bottom - r.top,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            0
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let (dc, control) = (w as HDC, l as HWND);
            let color =
                if matches!(GetDlgCtrlID(control), create::WARNING | FOLLOW_WARNING) { rgb(180, 35, 50) } else { INK };
            SetTextColor(dc, color);
            SetBkColor(dc, PAGE_BG);
            SetDCBrushColor(dc, PAGE_BG);
            GetStockObject(DC_BRUSH) as isize
        }
        WM_ERASEBKGND => {
            let mut area = RECT::default();
            GetClientRect(hwnd, &mut area);
            fill(w as HDC, area, PAGE_BG);
            1
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

unsafe fn register_page() {
    RegisterClassExW(&WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        hInstance: GetModuleHandleW(null()),
        lpszClassName: w!("NovaPage"),
        lpfnWndProc: Some(page_proc),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..Default::default()
    });
}

thread_local! {static APP:OnceCell<Win>=const {OnceCell::new()};}

unsafe fn sync_nav(nav: HWND, old: &Display, new: &Display) {
    let changed = old.pages != new.pages;
    if changed {
        SendMessageW(nav, WM_SETREDRAW, 0, 0);
        SendMessageW(nav, LB_RESETCONTENT, 0, 0);
        for (_, name) in &new.pages {
            SendMessageW(nav, LB_ADDSTRING, 0, wide(name).as_ptr() as isize);
        }
    }
    let selected = new.pages.iter().position(|(item, _)| item.page() == Some(&new.location.page)).unwrap_or(usize::MAX);
    if SendMessageW(nav, LB_GETCURSEL, 0, 0) as usize != selected {
        SendMessageW(nav, LB_SETCURSEL, selected, 0);
    }
    if changed {
        SendMessageW(nav, WM_SETREDRAW, 1, 0);
        RedrawWindow(nav, null(), null_mut(), RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_UPDATENOW);
    } else if old.locked != new.locked {
        InvalidateRect(nav, null(), 0);
    }
}

unsafe fn nav_item(row: usize) -> Option<Item> {
    APP.with(|app| Some(app.get()?.view.borrow().pages.get(row)?.0.clone()))
}

unsafe fn nav_target(nav: HWND, point: LPARAM) -> Option<Page> {
    let row = SendMessageW(nav, LB_ITEMFROMPOINT, 0, point) as usize;
    // LB_ITEMFROMPOINT also returns the nearest row in the blank space below it.
    let mut rect = RECT::default();
    let p = POINT { x: point as i16 as i32, y: (point >> 16) as i16 as i32 };
    if row >> 16 != 0
        || SendMessageW(nav, LB_GETITEMRECT, row, &mut rect as *mut _ as isize) == LB_ERR as isize
        || PtInRect(&rect, p) == 0
    {
        return None;
    }
    nav_item(row)?.page().cloned()
}

// LBN_SELCHANGE may arrive only on release.
unsafe extern "system" fn nav_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, id: usize, _: usize) -> LRESULT {
    if matches!(msg, WM_RBUTTONDOWN | WM_RBUTTONDBLCLK | WM_RBUTTONUP | WM_CAPTURECHANGED) {
        return APP.with(|app| {
            let Some(ui) = app.get().filter(|ui| ui.nav == hwnd) else { return DefSubclassProc(hwnd, msg, w, l) };
            match msg {
                WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => {
                    if let Some(page @ (Page::Index(_) | Page::Transfers)) = nav_target(hwnd, l) {
                        SetCapture(hwnd);
                        ui.nav_pressed.set(true);
                        ui.mark(Some(page));
                    }
                }
                WM_RBUTTONUP if ui.nav_pressed.replace(false) => {
                    ReleaseCapture();
                    // Compare pages rather than positions: a refresh can reorder indexes.
                    if nav_target(hwnd, l).as_ref() == ui.marked.borrow().as_ref() {
                        // The native list sends WM_CONTEXTMENU synchronously on release.
                        DefSubclassProc(hwnd, msg, w, l);
                    }
                    ui.mark(None);
                }
                WM_CAPTURECHANGED => {
                    if ui.nav_pressed.replace(false) {
                        ui.mark(None);
                    }
                    return DefSubclassProc(hwnd, msg, w, l);
                }
                _ => {}
            }
            0
        });
    }
    if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) {
        let hit = SendMessageW(hwnd, LB_ITEMFROMPOINT, 0, l) as usize;
        if nav_item(hit).is_some_and(|item| hit >> 16 == 0 && item.page().is_some()) {
            SetFocus(hwnd);
            if SendMessageW(hwnd, LB_GETCURSEL, 0, 0) as usize != hit {
                SendMessageW(hwnd, LB_SETCURSEL, hit, 0);
            }
            // Keys send LBN_SELCHANGE.
            SendMessageW(GetParent(hwnd), WM_COMMAND, id | ((LBN_DBLCLK as usize) << 16), hwnd as isize);
        }
        return 0;
    }
    if msg == WM_KEYDOWN && matches!(w as u16, VK_UP | VK_DOWN) {
        // Step over the rows that are not pages.
        let step = if w as u16 == VK_UP { usize::MAX } else { 1 };
        let mut to = (SendMessageW(hwnd, LB_GETCURSEL, 0, 0) as usize).wrapping_add(step);
        while let Some(item) = nav_item(to) {
            if item.page().is_some() {
                SendMessageW(hwnd, LB_SETCURSEL, to, 0);
                SendMessageW(GetParent(hwnd), WM_COMMAND, id | ((LBN_SELCHANGE as usize) << 16), hwnd as isize);
                break;
            }
            to = to.wrapping_add(step);
        }
        return 0;
    }
    if msg == WM_ERASEBKGND {
        // Items fill their own rows.
        let mut rest = RECT::default();
        GetClientRect(hwnd, &mut rest);
        let last = SendMessageW(hwnd, LB_GETCOUNT, 0, 0) - 1;
        let mut item = RECT::default();
        if last >= 0 && SendMessageW(hwnd, LB_GETITEMRECT, last as usize, &mut item as *mut _ as isize) != -1 {
            rest.top = item.bottom.max(0);
        }
        fill(w as HDC, rest, LIGHT);
        return 1;
    }
    DefSubclassProc(hwnd, msg, w, l)
}

type Arrivals = Box<dyn Fn(&Win)>;

/// What other threads and the controls sent.
struct Inbox {
    events: mpsc::Receiver<Event>,
    /// Events that wait for the end of a loop inside Windows.
    later: RefCell<VecDeque<Event>>,
}

impl Inbox {
    fn new(events: mpsc::Receiver<Event>) -> Self {
        Self { events, later: RefCell::default() }
    }

    fn next(&self) -> Option<Event> {
        let later = self.later.borrow_mut().pop_front();
        later.or_else(|| self.events.try_recv().ok())
    }

    /// A dialog holds the controller. Leave events queued in order, including
    /// the shared progress slot that a worker can update without sending again.
    fn transfers(&self) -> std::collections::HashMap<u64, TransferReport> {
        let mut pending = self.later.borrow_mut();
        pending.extend(self.events.try_iter());
        let mut reports = std::collections::HashMap::<u64, TransferReport>::new();
        for event in pending.iter() {
            match event {
                Event::Progress(id, latest) => {
                    if let Ok(active) = latest.try_lock() {
                        reports.entry(*id).or_default().active = active.clone();
                    }
                }
                Event::Finished(id, result) => {
                    reports.entry(*id).or_default().finished = Some(match result {
                        Ok(_) => "Complete",
                        Err(e) if e == nova_core::DOWNLOAD_CANCELLED => "Cancelled",
                        Err(_) => "Failed",
                    });
                }
                _ => {}
            }
        }
        reports
    }

    /// Only what is about rows that were read. The rest stays in its order.
    fn rows(&self) -> Vec<Event> {
        let (rows, others) = self.events.try_iter().partition(|event| matches!(event, Event::Rows(_)));
        self.later.borrow_mut().extend::<Vec<_>>(others);
        rows
    }
}

#[derive(Default)]
struct TransferReport {
    active: Option<Active>,
    finished: Option<&'static str>,
}

impl TransferReport {
    fn update(&self, id: u64, row: &Row) -> Option<Row> {
        if row.held.is_some() && self.finished.is_none() {
            return None;
        }
        let update = self.active.as_ref().map(|active| active.row(id, true));
        let Some(status) = self.finished else { return update };
        let mut next = update.unwrap_or_else(|| row.clone());
        next.cells[1] = status.into();
        for metric in next.metrics.iter_mut().take(2) {
            metric.clear();
        }
        if status == "Complete" && next.cell(3) != "Preservation" {
            if let Some(total) = next.total {
                next.amount = total;
                next.cells[2] = downloaded(next.cell(3), total, total);
            }
            if next.cells[PROGRESS] != "100.0%" {
                next.cells[PROGRESS] = Percent::FULL.to_string();
                next.chart = None;
            }
        }
        Some(next)
    }
}

unsafe extern "system" fn table_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    if matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN) {
        // ListView waits for the release to rule out a drag, which would hold back the pane.
        let point = POINT { x: l as i16 as i32, y: (l >> 16) as i16 as i32 };
        SetFocus(hwnd);
        let row = row_at(hwnd, point);
        let handled = APP.with(|app| {
            let Some(ui) = app.get().filter(|ui| ui.table == hwnd && ui.view.borrow().location.page == Page::Transfers)
            else {
                return false;
            };
            let toggle = w & MK_CONTROL as usize != 0;
            let shift = w & MK_SHIFT as usize != 0;
            let focus = if let Some(at) = row.filter(|_| msg == WM_LBUTTONDOWN && (toggle || shift)) {
                ui.group.borrow_mut().click(ui.selected(), at, toggle, shift)
            } else {
                if msg == WM_LBUTTONDOWN || !row.is_some_and(|i| ui.group.borrow().contains(i)) {
                    ui.group.take();
                }
                row
            };
            select_in(hwnd, focus);
            InvalidateRect(hwnd, null(), 0);
            msg == WM_RBUTTONDOWN || toggle || shift
        });
        if handled {
            return 0;
        }
        select_in(hwnd, row);
        return 0;
    }
    if msg == WM_KEYDOWN && matches!(w as u16, VK_UP | VK_DOWN | VK_HOME | VK_END | VK_PRIOR | VK_NEXT) {
        APP.with(|app| {
            if let Some(ui) = app.get().filter(|u| u.table == hwnd) {
                ui.group.take();
                InvalidateRect(hwnd, null(), 0);
            }
        });
    }
    let result = DefSubclassProc(hwnd, msg, w, l);
    // Windows only paints once no input is waiting, which would skip places while the scrollbar is dragged.
    if matches!(msg, WM_MOUSEMOVE | WM_MOUSELEAVE | WM_VSCROLL | WM_MOUSEWHEEL) {
        UpdateWindow(hwnd);
    }
    result
}

unsafe extern "system" fn header_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, id: usize, _: usize) -> LRESULT {
    APP.with(|app| {
        let Some(ui) = app.get() else { return DefSubclassProc(hwnd, msg, w, l) };
        match msg {
            WM_RBUTTONUP if id == TABLE && ui.view.borrow().location.page.files() => {
                let mut point = POINT { x: l as i16 as i32, y: (l >> 16) as i16 as i32 };
                ClientToScreen(hwnd, &mut point);
                ui.columns_menu(point);
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK if id == TABLE => {
                let pt = POINT { x: l as i16 as i32, y: (l >> 16) as i16 as i32 };
                let mut hit = HDHITTESTINFO { pt, flags: 0, iItem: -1 };
                let column = SendMessageW(hwnd, HDM_HITTEST, 0, &mut hit as *mut _ as isize);
                if column >= 0 && hit.flags == HHT_ONHEADER {
                    ui.bus.send(Event::Sort(column as usize));
                }
                return DefSubclassProc(hwnd, msg, w, l);
            }
            WM_ERASEBKGND => return 1,
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                buffered(dc, &ps.rcPaint, |dc| ui.draw_header(hwnd, dc));
                EndPaint(hwnd, &ps);
            }
            WM_PRINTCLIENT => ui.draw_header(hwnd, w as HDC),
            _ => return DefSubclassProc(hwnd, msg, w, l),
        }
        0
    })
}

const fn hex(color: u32) -> u32 {
    rgb(color >> 16, color >> 8 & 255, color & 255)
}

fn row_color(tone: Tone, selected: bool, hot: bool) -> u32 {
    hex(tone.colors()[if selected { 2 } else { usize::from(hot) }])
}

/// The header is a child of the list. Custom drawing can receive a row
/// under it, particularly while scrolling a double-buffered list.
unsafe fn list_body(list: HWND, header: HWND) -> RECT {
    let mut body = RECT::default();
    GetClientRect(list, &mut body);
    let mut band = RECT::default();
    GetClientRect(header, &mut band);
    MapWindowPoints(header, list, (&mut band as *mut RECT).cast(), 2);
    body.top = body.top.max(band.bottom);
    body
}

unsafe fn clip_row(list: HWND, header: HWND, draw: &NMCUSTOMDRAW) -> bool {
    let body = list_body(list, header);
    let top = draw.rc.top.max(body.top);
    let bottom = draw.rc.bottom.min(body.bottom);
    top < bottom && IntersectClipRect(draw.hdc, body.left, top, body.right, bottom) > NULLREGION
}

/// Windows paints the exposed strip of a horizontally scrolling list before moving its header.
/// Take column positions within the header, but use the row's current origin for this frame.
unsafe fn cell_rect(header: HWND, row: RECT, column: usize, s: Scale) -> Option<RECT> {
    let mut r = RECT::default();
    if SendMessageW(header, HDM_GETITEMRECT, column, &mut r as *mut RECT as isize) == 0 {
        return None;
    }
    let pad = s.px(6);
    Some(RECT { left: row.left + r.left + pad, right: row.left + r.right - pad, ..row })
}

/// The icons Explorer uses for files and folders, made for this size. Shrinking larger ones loses lines.
unsafe fn kind_icons(scale: Scale) -> [HICON; 2] {
    [SIID_DOCNOASSOC, SIID_FOLDER].map(|id| {
        let mut info = SHSTOCKICONINFO { cbSize: size_of::<SHSTOCKICONINFO>() as u32, ..Default::default() };
        let mut icon = null_mut();
        if SHGetStockIconInfo(id, SHGSI_ICONLOCATION, &mut info) == S_OK {
            SHDefExtractIconW(info.szPath.as_ptr(), info.iIcon, 0, &mut icon, null_mut(), scale.px(16) as u32);
        }
        icon
    })
}

unsafe fn selected_in(list: HWND) -> Option<usize> {
    let idx = SendMessageW(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
    usize::try_from(idx).ok()
}
unsafe fn select_in(list: HWND, row: Option<usize>) {
    if selected_in(list) == row {
        return;
    }
    let mask = LVIS_SELECTED | LVIS_FOCUSED;
    let off = LVITEMW { stateMask: mask, ..Default::default() };
    SendMessageW(list, LVM_SETITEMSTATE, usize::MAX, &off as *const _ as isize);
    if let Some(row) = row {
        let on = LVITEMW { stateMask: mask, state: mask, ..Default::default() };
        SendMessageW(list, LVM_SETITEMSTATE, row, &on as *const _ as isize);
    }
}
unsafe fn row_at(list: HWND, point: POINT) -> Option<usize> {
    // A subitem hit test can find the first row behind the column headings.
    let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
    if !header.is_null()
        && GetWindowLongW(header, GWL_STYLE) as u32 & WS_VISIBLE != 0
        && point.y < list_body(list, header).top
    {
        return None;
    }
    let mut hit = LVHITTESTINFO { pt: point, ..Default::default() };
    let row = SendMessageW(list, LVM_SUBITEMHITTEST, 0, (&mut hit as *mut LVHITTESTINFO) as isize);
    usize::try_from(row).ok()
}
/// The row a context menu is for, and where to open it.
unsafe fn menu_target(list: HWND, location: LPARAM, inset: i32) -> Option<(usize, POINT)> {
    if location == -1 {
        let idx = selected_in(list)?;
        let mut bounds = RECT::default();
        SendMessageW(list, LVM_ENSUREVISIBLE, idx, 0);
        if SendMessageW(list, LVM_GETITEMRECT, idx, (&mut bounds as *mut RECT) as isize) == 0 {
            return None;
        }
        let mut point = POINT { x: inset, y: bounds.bottom };
        ClientToScreen(list, &mut point);
        return Some((idx, point));
    }
    let point = POINT { x: location as i16 as i32, y: (location >> 16) as i16 as i32 };
    let mut inside = point;
    ScreenToClient(list, &mut inside);
    let idx = row_at(list, inside)?;
    select_in(list, Some(idx));
    Some((idx, point))
}

impl Win {
    unsafe fn new(hwnd: HWND, bus: Bus, icon: HICON) -> Self {
        let scale = Scale(GetDpiForWindow(hwnd) as i32);
        let nav = child(
            hwnd,
            w!("LISTBOX"),
            NAV,
            WS_VISIBLE | WS_VSCROLL | (LBS_NOTIFY | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS | LBS_NOINTEGRALHEIGHT) as u32,
            0,
        );
        SetWindowSubclass(nav, Some(nav_proc), NAV, 0);
        let search = edit_box(hwnd, SEARCH, ES_AUTOHSCROLL as u32);
        let hint = w!("Search files   ·   tags:live   rating>=8   sort:rating-desc");
        SendMessageW(search, EM_SETCUEBANNER, 1, hint as isize);
        let table = child(
            hwnd,
            WC_LISTVIEWW,
            TABLE,
            WS_CLIPCHILDREN | LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS | LVS_OWNERDATA | LVS_NOSORTHEADER,
            0,
        );
        SetWindowTheme(table, w!("Explorer"), null());
        SetWindowSubclass(table, Some(table_proc), TABLE, 0);
        list_style(table, LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_HEADERDRAGDROP);
        let columns = Header::fixed(&["Name", "Index", "Size", "Source", "Progress"]);
        columns::sync(table, &[], &columns, &Page::Library);
        let header = SendMessageW(table, LVM_GETHEADER, 0, 0) as HWND;
        SetWindowSubclass(header, Some(header_proc), TABLE, 0);
        let push = |id, caption: &str| button(hwnd, id, caption, BS_PUSHBUTTON as u32);
        let bar = CreateWindowExW(
            0,
            STATUSCLASSNAMEW,
            null(),
            WS_CHILD | WS_VISIBLE | SBARS_SIZEGRIP,
            0,
            0,
            0,
            0,
            hwnd,
            STATUS as HMENU,
            GetModuleHandleW(null()),
            null(),
        );
        SetWindowSubclass(bar, Some(status_proc), STATUS, 0);
        let win = Self {
            hwnd,
            bus,
            opening: Cell::new(false),
            away: Cell::new(true),
            cloaked: Cell::new(false),
            scale: Cell::new(scale),
            fonts: RefCell::new(Fonts::new(scale)),
            nav,
            table,
            search,
            tools: std::array::from_fn(|i| push(TOOLS + i, "")),
            row: std::array::from_fn(|i| push(ROW + i, "")),
            blank: Cell::new(false),
            arrivals: OnceCell::new(),
            inbox: OnceCell::new(),
            advanced: push(ADVANCED, Action::AdvancedSearch.label()),
            side: Cell::new(crate::layout::SIDEBAR),
            side_grab: Cell::default(),
            preview_pending: Cell::default(),
            preview_frame: Cell::default(),
            profile: OnceCell::new(),
            bar,
            status: RefCell::default(),
            tray: shell::Tray::new(hwnd, icon),
            view: RefCell::new(Display { columns, ..Default::default() }),
            group: Default::default(),
            pane: pane::Pane::new(hwnd),
            kinds: Cell::new(kind_icons(scale)),
            updating: Cell::new(false),
            switching: Cell::new(false),
            dialog: Cell::new(null_mut()),
            form: RefCell::default(),
            nav_pressed: Cell::default(),
            marked: RefCell::default(),
            transfers_paused: Cell::default(),
            motion: RefCell::default(),
            focus: Cell::new(null_mut()),
            preview: preview::Preview::new(hwnd),
        };
        register_page();
        win.apply_fonts();
        win
    }

    unsafe fn apply_fonts(&self) {
        let scale = self.scale.get();
        let fonts = self.fonts.borrow();
        // Tabs take a new padding along with the font.
        SendMessageW(self.pane.tabs, TCM_SETITEMSIZE, 0, (scale.px(pane::TAB_HEIGHT) << 16) as isize);
        SendMessageW(self.pane.tabs, TCM_SETPADDING, 0, (scale.px(3) << 16 | scale.px(12)) as isize);
        for h in [self.nav, self.table, self.advanced, self.bar, self.search]
            .into_iter()
            .chain(self.tools)
            .chain(self.row)
            .chain(self.pane.windows())
        {
            set_font(h, if h == self.search || h == self.pane.filter { fonts.compact } else { fonts.normal });
        }
        self.preview.set_fonts(scale, &fonts);
        SendMessageW(self.nav, LB_SETITEMHEIGHT, 0, scale.px(NAV_HEIGHT) as isize);
        for edit in [self.search, self.pane.filter] {
            SendMessageW(
                edit,
                EM_SETMARGINS,
                (EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize,
                (scale.px(6) * 65537) as isize,
            );
        }
        // An empty image list sets the native row height.
        for list in [self.table, self.pane.tree, self.pane.fields, self.pane.peers] {
            let images = ImageList_Create(1, scale.px(ROW_HEIGHT), ILC_COLOR32, 1, 1);
            let old = SendMessageW(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, images);
            if old != 0 {
                ImageList_Destroy(old);
            }
        }
    }

    unsafe fn selected(&self) -> Option<usize> {
        selected_in(self.table)
    }
    unsafe fn select(&self, row: Option<usize>) {
        select_in(self.table, row);
    }
    /// The window without the section for a preview.
    unsafe fn client(&self) -> (i32, i32) {
        let (w, h) = self.window();
        (w - self.preview.width(w), h)
    }
    unsafe fn window(&self) -> (i32, i32) {
        let mut rect = RECT::default();
        GetClientRect(self.hwnd, &mut rect);
        let scale = self.scale.get().0;
        (rect.right * 96 / scale, rect.bottom * 96 / scale)
    }
    fn width(a: Action) -> i32 {
        match a {
            Action::PauseAll | Action::ResumeAll => 166,
            Action::Import | Action::AdvancedSearch => 114,
            Action::Add | Action::Publish | Action::Info | Action::Copy => 76,
            _ => 104,
        }
    }
    unsafe fn row_actions(&self, layout: &mut Layout) {
        let s = self.scale.get();
        let (_, h) = self.client();
        let v = self.view.borrow();
        let row = v.row(self.selected());
        let ready = row.as_ref().is_some_and(|r| r.actions.contains(&Action::Download));
        for (&hwnd, &a) in self.tools.iter().zip(&v.tools) {
            let on = if a == Action::Download { ready } else { !v.idle.contains(&a) };
            if (IsWindowEnabled(hwnd) != 0) != on {
                if !on && GetFocus() == hwnd {
                    // A disabled button would keep the keyboard to itself.
                    SetFocus(self.table);
                }
                EnableWindow(hwnd, on.into());
            }
        }
        // An entry with tabs has its actions in its menu.
        let mut actions = row.iter().filter(|_| !v.pane).flat_map(|r| r.actions.iter().copied());
        let (mut x, y) = (self.side() + MARGIN, s.px(h - 55));
        for hwnd in &self.row {
            if let Some(a) = actions.next() {
                if text(*hwnd) != a.label() {
                    SetWindowTextW(*hwnd, wide(a.label()).as_ptr());
                }
                let width = Self::width(a);
                let left = s.px(x);
                let bounds = RECT { left, top: y, right: left + s.px(width), bottom: y + s.px(25) };
                layout.place(*hwnd, Some(bounds));
                x += width + 4;
            } else {
                layout.place(*hwnd, None);
            }
        }
    }

    unsafe fn column_widths(&self, area: i32, view: &Display) {
        let preferred = |h: &Header| h.width(&view.location.page);
        let space = area - 22 - view.columns.iter().map(preferred).sum::<i32>();
        for (i, header) in view.columns.iter().enumerate() {
            let width = preferred(header) + if i == 0 { space.max(0) } else { 0 };
            set_column_width(self.table, i, self.scale.get().px(width));
        }
    }

    unsafe fn layout(&self, resized: bool) {
        self.arrange(resized, false);
    }

    unsafe fn arrange(&self, resized: bool, dragging_preview: bool) {
        let s = self.scale.get();
        let (all, h) = self.window();
        let preview = self.preview.width(all);
        let w = all - preview;
        let v = self.view.borrow();
        let side = self.side();
        let left = side + MARGIN;
        let area = w - left - GUTTER;
        let mut layout = Layout { parent: self.hwnd, changes: Vec::new() };
        if resized && !dragging_preview {
            SendMessageW(self.bar, WM_SIZE, 0, 0);
            let parts = [s.px(all - 266), s.px(all - 146), -1];
            SendMessageW(self.bar, SB_SETPARTS, parts.len(), parts.as_ptr() as isize);
        }
        if resized {
            layout.place(self.nav, Some(s.rect(4, 6, side - 8, h - 36)));
        }
        let form = self.form.borrow();
        if let Some(form) = &*form {
            layout.place(
                form.panel,
                Some(s.rect(
                    left,
                    66,
                    area.min(if form.page == Page::Create { 1140 } else { FORM_WIDTH }),
                    form.height,
                )),
            );
        }
        let advanced = Self::width(Action::AdvancedSearch);
        layout.place(self.search, v.search.then(|| s.rect(left, 56, area - advanced - 4, 25)));
        layout.place(self.advanced, v.search.then(|| s.rect(left + area - advanced, 56, advanced, 25)));
        let y = if v.search { 89 } else { 58 };
        let bottom = h - if v.pane { PANE_FOOT } else { FOOT };
        let lower = if v.pane { self.pane.height(bottom - y) } else { 0 };
        let mut table = s.rect(left, y, area, bottom - y - lower);
        InflateRect(&mut table, -1, -1);
        layout.place(self.table, (!v.show_empty_state()).then_some(table));
        let mut bx =
            if v.welcome { left + (area - Self::tools_width(&v)) / 2 } else { w - GUTTER - Self::tools_width(&v) };
        for (i, hwnd) in self.tools.iter().enumerate() {
            if let Some(&a) = v.tools.get(i) {
                let width = Self::width(a);
                layout.place(*hwnd, Some(s.rect(bx, if v.welcome { h / 2 + 20 } else { 12 }, width, 25)));
                bx += width + 4;
            } else {
                layout.place(*hwnd, None);
            }
        }
        self.pane.top.set(s.px(bottom - lower) + s.px(pane::GAP));
        self.row_actions(&mut layout);
        self.pane.place(&mut layout, s, s.rect(left, bottom - lower, area, lower));
        if !resized {
            layout.apply(self.switching.get());
            if !self.updating.get() {
                InvalidateRect(self.hwnd, &s.rect(side + 1, 0, w - side, h - 22), 0);
            }
            return;
        }

        // Keep the list contents on a vertical move. Changing column widths,
        // however, can paint a header synchronously at an intermediate size.
        let lists = [self.table, self.pane.tree, self.pane.fields, self.pane.peers];
        let mut paused = Vec::new();
        let mut moved = Vec::new();
        for (hwnd, bounds, flags) in &mut layout.changes {
            if *flags & (SWP_SHOWWINDOW | SWP_HIDEWINDOW) != 0 {
                continue;
            }
            if lists.contains(hwnd) || *hwnd == self.nav {
                let old = self.child_bounds(*hwnd);
                if old.left == bounds.left && old.right == bounds.right {
                    *flags = (*flags & !SWP_NOCOPYBITS) | SWP_DEFERERASE;
                    continue;
                }
                if *hwnd != self.nav {
                    SendMessageW(*hwnd, WM_SETREDRAW, 0, 0);
                    paused.push(*hwnd);
                    *flags |= SWP_NOREDRAW;
                    continue;
                }
            }
            // Copying a button or tab across another child can leave fragments
            // of its old image. Paint these small controls at their destination.
            *flags |= SWP_NOREDRAW;
            moved.push(*hwnd);
        }
        layout.apply(false);
        self.column_widths(area, &v);
        self.pane.column_widths(s, area);
        let redraw = RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN;
        for list in paused {
            SendMessageW(list, WM_SETREDRAW, 1, 0);
            RedrawWindow(list, null(), null_mut(), redraw);
        }
        let bar = self.child_bounds(self.bar);
        if preview > 0 {
            self.preview.place(all, bar.top);
        }
        if self.updating.get() {
            return;
        }
        // Finish the moving controls together before the more expensive lists.
        let dirty = RECT { left: 0, top: 0, right: if preview > 0 { s.px(w) } else { bar.right }, bottom: bar.top };
        RedrawWindow(self.hwnd, &dirty, null_mut(), RDW_INVALIDATE | RDW_NOCHILDREN | RDW_UPDATENOW);
        for hwnd in moved {
            // The owner-drawn sidebar fills the space below its last item in
            // WM_ERASEBKGND, including the new strip after a DPI change.
            let erase = if hwnd == self.nav { RDW_ERASE } else { 0 };
            RedrawWindow(hwnd, null(), null_mut(), redraw | erase | RDW_UPDATENOW);
        }
        // WM_PAINT alone can starve during sustained pointer input.
        self.flush();
    }

    /// The width of the sidebar in this window.
    unsafe fn side(&self) -> i32 {
        crate::layout::sidebar(self.side.get(), self.client().0)
    }

    /// Without a position, test where the pointer is now.
    unsafe fn over_side(&self, x: Option<i32>) -> bool {
        let x = x.unwrap_or_else(|| {
            let mut point = POINT::default();
            GetCursorPos(&mut point);
            ScreenToClient(self.hwnd, &mut point);
            point.x
        });
        let (s, side) = (self.scale.get(), self.side());
        (s.px(side - EDGE.0)..s.px(side + EDGE.1)).contains(&x)
    }

    unsafe fn grab_side(&self, x: i32) {
        self.side_grab.set(Some(x - self.scale.get().px(self.side())));
        SetCapture(self.hwnd);
    }

    unsafe fn drag_side(&self, x: i32, grab: i32) {
        let wanted = (x - grab) * 96 / self.scale.get().0;
        let side = crate::layout::sidebar(wanted, self.client().0);
        if self.side() != side {
            self.side.set(side);
            self.layout(true);
        }
    }

    unsafe fn drag_preview(&self, x: i32) {
        // A timer catches the last movement when the pointer stops. During
        // sustained input WM_TIMER can starve, so also check the clock here.
        let queued = self.preview_pending.replace(Some(x)).is_some();
        if let Some(wait) = self.preview_frame.get().and_then(|last| FRAME.checked_sub(last.elapsed())) {
            if queued || SetTimer(self.hwnd, PREVIEW_TIMER, wait.as_millis() as u32, None) != 0 {
                return;
            }
        }
        self.resize_preview();
    }

    unsafe fn resize_preview(&self) {
        let Some(x) = self.preview_pending.take() else { return };
        KillTimer(self.hwnd, PREVIEW_TIMER);
        if self.preview.drag(self.window().0, x) {
            self.preview_frame.set(Some(Instant::now()));
            self.arrange(true, true);
        }
    }

    unsafe fn drop_side(&self) {
        self.resize_preview();
        if self.preview_frame.take().is_some() {
            self.preview.moved();
        }
        self.preview.drop_edge();
        if let Some(profile) = self.side_grab.take().and(self.profile.get()) {
            crate::layout::save(profile, self.side.get());
        }
    }

    /// Windows runs its own message loop while the owner is disabled.
    unsafe fn paint_modal_transfers(&self) {
        let Some(inbox) = self.inbox.get() else { return };
        let reports = inbox.transfers();
        if reports.is_empty() {
            return;
        }
        let visible = self.in_view();
        let mut changed = Vec::new();
        {
            let view = self.view.borrow();
            if !view.is_transfers() {
                return;
            }
            let mut rows = view.rows.borrow_mut();
            for i in visible {
                let Some(row) = rows.get(i) else { continue };
                let Some(id) = row.job else { continue };
                let Some(next) = reports.get(&id).and_then(|r| r.update(id, row)) else { continue };
                let chart_changed = row.kind == Kind::File
                    && match (&row.chart, &next.chart) {
                        (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                        (None, None) => false,
                        _ => true,
                    };
                if row.cells != next.cells || row.metrics != next.metrics || chart_changed {
                    // Keep the controller's row identity, commands, selection and group.
                    let shown = rows.get_mut(i).unwrap();
                    (shown.cells, shown.metrics, shown.chart) = (next.cells, next.metrics, next.chart);
                    (shown.amount, shown.total) = (next.amount, next.total);
                    changed.push(i);
                }
            }
        }
        for i in changed {
            SendMessageW(self.table, LVM_REDRAWITEMS, i, i as isize);
        }
    }

    /// Handle queued events, then paint. Returns false once the window is gone.
    unsafe fn run_events(&self, events: &Inbox, painted: &Cell<Instant>, mut handle: impl FnMut(Event)) -> bool {
        let started = Instant::now();
        let mut due = false;
        while let Some(event) = events.next() {
            if matches!(&event, Event::Select(row) if !self.selection_current(*row)) {
                continue;
            }
            due |= !matches!(event, Event::Progress(..)) || painted.get().elapsed() >= FRAME;
            handle(event);
            if IsWindow(self.hwnd) == 0 {
                return false;
            }
            if started.elapsed() >= FRAME {
                // Let input in between busy events.
                PostMessageW(self.hwnd, WAKE, 0, 0);
                break;
            }
        }
        if due {
            self.flush();
            painted.set(Instant::now());
        }
        true
    }
    /// Show the window for the first time.
    unsafe fn open(&self) {
        KillTimer(self.hwnd, OPEN_TIMER);
        if self.opening.take() {
            // A dialog that came first keeps the keyboard.
            ShowWindow(self.hwnd, if IsWindowEnabled(self.hwnd) != 0 { SW_SHOW } else { SW_SHOWNA });
        }
    }

    /// A window that comes back has a new surface, black until it is painted. Every way to show it passes here,
    /// also from the taskbar and another process.
    unsafe fn appearing(&self, to: &WINDOWPOS) {
        let shows = IsWindowVisible(self.hwnd) != 0 || to.flags & SWP_SHOWWINDOW != 0;
        if self.away.get() && shows && IsIconic(self.hwnd) == 0 && !self.cloaked.replace(true) {
            cloak(self.hwnd, true);
        }
    }

    unsafe fn appeared(&self) {
        self.away.set(IsWindowVisible(self.hwnd) == 0 || IsIconic(self.hwnd) != 0);
        if self.cloaked.get() {
            self.flush();
            GdiFlush();
            self.cloaked.set(false);
            cloak(self.hwnd, false);
        }
    }

    /// Paint what is due now. Windows only sends WM_PAINT once no other message is waiting,
    /// so steady events would otherwise hold it back.
    unsafe fn flush(&self) {
        RedrawWindow(self.hwnd, null(), null_mut(), RDW_UPDATENOW | RDW_ALLCHILDREN);
    }
    fn tools_width(v: &Display) -> i32 {
        v.tools.iter().map(|&a| Self::width(a) + 4).sum::<i32>().saturating_sub(4)
    }

    unsafe fn child_bounds(&self, child: HWND) -> RECT {
        let mut rect = RECT::default();
        GetWindowRect(child, &mut rect);
        MapWindowPoints(null_mut(), self.hwnd, (&mut rect as *mut RECT).cast(), 2);
        rect
    }

    unsafe fn paint(&self) {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(self.hwnd, &mut ps);
        buffered(dc, &ps.rcPaint, |dc| self.draw_page(dc, ps.rcPaint));
        EndPaint(self.hwnd, &ps);
    }
    unsafe fn draw_page(&self, dc: HDC, dirty: RECT) {
        let f = self.fonts.borrow();
        let s = self.scale.get();
        let v = self.view.borrow();
        let (w, h) = self.client();
        fill(dc, dirty, PAGE_BG);
        let side = self.side();
        let left = side + MARGIN;
        fill(dc, s.rect(0, 0, side, h + 1), LIGHT);
        fill(dc, s.rect(side, 0, 1, h + 1), rgb(216, 225, 237));
        let area = w - left - GUTTER;
        let avail = area - if v.welcome { 0 } else { Self::tools_width(&v) + 4 };
        draw_text(dc, f.title, INK, s.rect(left, 6, avail, 24), &v.title, false);
        draw_text(dc, f.small, MUTED, s.rect(left, 30, avail, 20), &v.subtitle, false);
        let border = |mut frame: RECT| {
            InflateRect(&mut frame, 1, 1);
            SetDCBrushColor(dc, TABLE_BORDER);
            FrameRect(dc, &frame, GetStockObject(DC_BRUSH));
            fill(dc, RECT { top: frame.bottom, bottom: frame.bottom + s.px(1), ..frame }, rgb(222, 227, 236));
        };
        if v.pane {
            let body = self.pane.body.get();
            fill(dc, body, rgb(255, 255, 255));
            border(body);
            draw_text(dc, f.normal, MUTED, body, &self.pane.note(), true);
        }
        if v.show_empty_state() {
            draw_text(dc, f.title, INK, s.rect(left, h / 2 - 54, area, 30), v.empty.0, true);
            draw_text(dc, f.normal, MUTED, s.rect(left, h / 2 - 24, area, 24), v.empty.1, true);
        } else {
            border(self.child_bounds(self.table));
        }
    }

    /// The rows in view, with one that is partly hidden.
    unsafe fn in_view(&self) -> std::ops::Range<usize> {
        let top = SendMessageW(self.table, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
        top..top + SendMessageW(self.table, LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize + 1
    }

    /// Repaint the rows in view that differ. Others are painted once they are scrolled to.
    unsafe fn redraw_changed(&self, old: &Rows, new: &Rows) {
        for i in self.in_view().filter(|&i| i < new.len() && !same_at(old, new, i)) {
            SendMessageW(self.table, LVM_REDRAWITEMS, i, i as isize);
        }
    }

    unsafe fn status_part(&self, part: usize, value: &str) {
        if self.status.borrow()[part] != value {
            self.status.borrow_mut()[part] = value.to_owned();
            SendMessageW(self.bar, SB_SETTEXTW, part | SBT_NOTABPARSING as usize, wide(value).as_ptr() as isize);
        }
    }

    unsafe fn draw_header(&self, header: HWND, dc: HDC) {
        let mut band = RECT::default();
        GetClientRect(header, &mut band);
        let s = self.scale.get();
        let saved = SaveDC(dc);
        fill(dc, band, rgb(232, 238, 247));
        SelectObject(dc, self.fonts.borrow().header);
        SetTextColor(dc, rgb(40, 62, 91));
        SetBkMode(dc, TRANSPARENT as i32);
        let view = self.view.borrow();
        let list = GetParent(header);
        let keys = GetDlgCtrlID(list) as usize == create::LIST;
        let fixed = if keys {
            Some(&crate::controller::create::HEADINGS[..])
        } else if list == self.pane.tree {
            Some(&pane::COLUMNS[..])
        } else if list == self.pane.fields {
            Some(&pane::FIELD_COLUMNS[..])
        } else if list == self.pane.peers {
            Some(&pane::PEER_COLUMNS[..])
        } else {
            None
        };
        let count = fixed.map_or(view.columns.len(), |columns| columns.len());
        for i in 0..count {
            let (title, inset, right) = if let Some(titles) = fixed {
                let right =
                    matches!(titles[i], "Size" | "Downloaded") || (keys && i == crate::controller::create::ID_COLUMN);
                (titles[i].to_owned(), 0, right)
            } else {
                let h = &view.columns[i];
                let inset = if h.slot == 0 { view.inset() } else { 0 };
                (view.location.heading(h.slot, &h.title), inset, h.right(&view.location.page))
            };
            let mut r = RECT::default();
            if SendMessageW(header, HDM_GETITEMRECT, i, &mut r as *mut RECT as isize) == 0 || r.left >= r.right {
                continue;
            }
            if !keys || i + 1 < count {
                fill(dc, RECT { left: r.right - 1, ..r }, rgb(203, 215, 230));
            }
            r.left += s.px(6 + inset);
            r.right -= s.px(6);
            if r.right > r.left {
                let align = if right { DT_RIGHT } else { DT_LEFT };
                DrawTextW(
                    dc,
                    wide(&title).as_ptr(),
                    -1,
                    &mut r,
                    DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS | align,
                );
            }
        }
        fill(dc, RECT { top: band.bottom - 1, ..band }, TABLE_BORDER);
        RestoreDC(dc, saved);
    }

    unsafe fn draw_kind(&self, dc: HDC, r: RECT, folder: bool) {
        let size = self.scale.get().px(16);
        let icon = self.kinds.get()[usize::from(folder)];
        DrawIconEx(dc, r.left, (r.top + r.bottom - size) / 2, icon, size, size, 0, null_mut(), DI_NORMAL);
    }

    unsafe fn draw_nav(&self, dc: HDC, item: &DRAWITEMSTRUCT) {
        let s = self.scale.get();
        let f = self.fonts.borrow();
        let v = self.view.borrow();
        let mut r = item.rcItem;
        let Some((entry, name)) = v.pages.get(item.itemID as usize) else {
            fill(dc, r, LIGHT);
            return;
        };
        let selected = entry.page().is_some() && item.itemState & ODS_SELECTED != 0;
        let marked = selected || self.marked.borrow().as_ref().is_some_and(|page| entry.page() == Some(page));
        let background = if marked { hex(SELECTED) } else { LIGHT };
        fill(dc, r, background);
        if selected {
            fill(dc, RECT { right: r.left + s.px(3), ..r }, DEEP_BLUE);
        }
        r.left += s.px(8);
        r.right -= s.px(6);
        let color = if selected { DEEP_BLUE } else { INK };
        let icon = match entry {
            Item::Page(Page::Library) => "\u{e838}",
            Item::Page(Page::Transfers) => "\u{e896}",
            Item::Page(Page::Peers) => "\u{e716}",
            Item::Page(Page::Index(_)) => INDEX_ICON,
            Item::Page(Page::Create) => "\u{e710}",
            Item::Page(Page::Follow) => "\u{e71b}",
            Item::Caption => "",
        };
        if *entry != Item::Caption {
            draw_text(dc, f.icons, color, r, icon, false);
            if v.locked.get(item.itemID as usize) == Some(&true) {
                // Keep the icon clear of the padlock.
                let middle = (r.top + r.bottom) / 2;
                let (left, top) = (r.left + s.px(7), middle - s.px(1));
                let corner = RECT { left, top, right: r.left + s.px(17), bottom: middle + s.px(9) };
                fill(dc, corner, background);
                draw_text(dc, f.badge, color, corner, "\u{e72e}", true);
            }
            r.left += s.px(22);
            let picture = match entry {
                Item::Page(Page::Index(id)) => self.motion.borrow().get(id),
                _ => None,
            };
            if let Some(picture) = picture {
                draw_shield(dc, shield_place(s, item.rcItem), picture, color, background);
                r.right -= s.px(20);
            }
            draw_text(dc, f.normal, color, r, name, false);
        } else {
            draw_text(dc, f.small, MUTED, r, name, false);
        }
    }

    /// Move the shields that are filling up.
    unsafe fn shield_frame(&self) {
        let moved = self.motion.borrow_mut().step();
        let s = self.scale.get();
        for (row, (item, _)) in self.view.borrow().pages.iter().enumerate() {
            if !matches!(item, Item::Page(Page::Index(id)) if moved.contains(id)) {
                continue;
            }
            let mut r = RECT::default();
            if SendMessageW(self.nav, LB_GETITEMRECT, row, &mut r as *mut RECT as isize) != LB_ERR as isize {
                InvalidateRect(self.nav, &shield_place(s, r), 0);
            }
        }
        if !self.motion.borrow().is_moving() {
            KillTimer(self.hwnd, SHIELD_TIMER);
        }
    }

    unsafe fn command(&self, id: usize, code: u32) {
        if self.updating.get() {
            return;
        }
        if id >= crate::menu::Command::Open as usize {
            self.menu_command(id);
            return;
        }
        let v = self.view.borrow();
        let row = self.selected();
        let action = match id {
            NAV if matches!(code, LBN_SELCHANGE | LBN_DBLCLK) => {
                let n = SendMessageW(self.nav, LB_GETCURSEL, 0, 0) as usize;
                if let Some(page) = v.pages.get(n).and_then(|(item, _)| item.page()) {
                    let page = page.clone();
                    self.bus.send(if code == LBN_SELCHANGE { Event::Browse(page) } else { Event::Go(page) });
                } else {
                    let shown = v.pages.iter().position(|(item, _)| item.page() == Some(&v.location.page));
                    SendMessageW(self.nav, LB_SETCURSEL, shown.unwrap_or(usize::MAX), 0);
                }
                return;
            }
            SEARCH if code == EN_CHANGE => {
                SetTimer(self.hwnd, SEARCH_TIMER, 180, None);
                return;
            }
            FILTER if code == EN_CHANGE => {
                SetTimer(self.hwnd, FILTER_TIMER, 120, None);
                return;
            }
            ADVANCED => {
                // Whatever was typed last may still wait.
                KillTimer(self.hwnd, SEARCH_TIMER);
                self.bus.send(Event::Search(text(self.search)));
                Some(Action::AdvancedSearch)
            }
            TOOLS..ROW => v.tools.get(id - TOOLS).copied(),
            ROW..ROW_END => v.row(row).and_then(|r| r.actions.get(id - ROW).copied()),
            _ => None,
        };
        if action == Some(Action::Add) {
            let (menu, choices) = row_popup(&v.adding, &[], &[], None);
            // The menu loop may redraw the page.
            drop(v);
            let mut bounds = RECT::default();
            GetWindowRect(self.tools[id - TOOLS], &mut bounds);
            let chosen = shell::track(self.hwnd, menu, POINT { x: bounds.left, y: bounds.bottom });
            if let Some(&action) = chosen.checked_sub(1).and_then(|i| choices.get(i)) {
                self.bus.send(Event::Run(action, None));
            }
        } else if let Some(a) = action {
            let row = if matches!(a, Action::PauseAll | Action::ResumeAll) { None } else { row };
            self.bus.send(Event::Run(a, row));
        }
    }

    unsafe fn row_draw(&self, draw: &NMCUSTOMDRAW) -> LRESULT {
        let view = self.view.borrow();
        if draw.dwDrawStage == CDDS_PREPAINT {
            let (seen, selected) = (self.in_view(), self.selected());
            let others = view.rows.borrow_mut().reach(seen.clone(), selected, &self.bus);
            if others && self.blank.take() {
                // This may only paint a part of the list.
                SendMessageW(self.table, LVM_REDRAWITEMS, seen.start, seen.end as isize);
            }
            return CDRF_NOTIFYITEMDRAW as _;
        }
        let index = draw.dwItemSpec;
        if draw.dwDrawStage != CDDS_ITEMPREPAINT || index >= view.rows.borrow().len() {
            return CDRF_DODEFAULT as _;
        }
        let row = view.row(Some(index));
        let unread = row.is_none();
        self.blank.set(self.blank.get() || unread);
        let row = row.unwrap_or_default();
        let state = row.download_state();
        let selected = self.group.borrow().contains(index)
            || SendMessageW(self.table, LVM_GETITEMSTATE, index, LVIS_SELECTED as isize) != 0;
        let hot = SendMessageW(self.table, LVM_GETHOTITEM, 0, 0) as usize == index;
        let background = row_color(row.tone(), selected, hot);
        let dc = draw.hdc;
        let saved = SaveDC(dc);
        let fonts = self.fonts.borrow();
        let s = self.scale.get();
        let header = SendMessageW(self.table, LVM_GETHEADER, 0, 0) as HWND;
        if !clip_row(self.table, header, draw) {
            RestoreDC(dc, saved);
            return CDRF_SKIPDEFAULT as _;
        }
        fill(dc, draw.rc, background);
        SetBkMode(dc, TRANSPARENT as i32);
        SelectObject(dc, fonts.normal);
        let blank = !unread && row.cells.iter().all(String::is_empty);
        for (i, header_cell) in view.columns.iter().enumerate().filter(|_| !blank) {
            let slot = header_cell.slot;
            let text = row.cell(slot);
            let Some(mut r) = cell_rect(header, draw.rc, i, s) else { continue };
            if unread {
                r.left += s.px(view.inset());
                draw_text(dc, fonts.normal, MUTED, r, UNREAD, false);
                break;
            }
            if slot == 0 && view.icons {
                let cell = SaveDC(dc);
                IntersectClipRect(dc, r.left, r.top, r.right.max(r.left), r.bottom);
                if let Some(state) = state {
                    let icon = match state {
                        DownloadState::InProgress | DownloadState::Moving => "\u{e896}",
                        DownloadState::Complete => "\u{e73e}",
                    };
                    let bounds = RECT { right: r.right.min(r.left + s.px(16)), ..r };
                    draw_text(dc, fonts.icons, rgb(8, 116, 73), bounds, icon, true);
                }
                r.left += s.px(if view.progress { STATUS_SLOT } else { 0 });
                let bounds = RECT { right: r.right.min(r.left + s.px(16)), ..r };
                match row.kind {
                    Kind::Index => draw_text(dc, fonts.icons, INK, bounds, INDEX_ICON, true),
                    Kind::Peer => draw_text(dc, fonts.icons, INK, bounds, PEER_ICON, true),
                    kind => self.draw_kind(dc, r, kind == Kind::Folder),
                }
                r.left += s.px(ICON_SLOT);
                RestoreDC(dc, cell);
            }
            if slot == PROGRESS && view.progress {
                if let Some(bar) = row.progress_bar() {
                    draw_bar(dc, s, fonts.small, r, &bar);
                }
                continue;
            }
            if r.right > r.left {
                SetTextColor(dc, INK);
                let align = if header_cell.right(&view.location.page) { DT_RIGHT } else { DT_LEFT };
                DrawTextW(
                    dc,
                    wide(text).as_ptr(),
                    -1,
                    &mut r,
                    DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS | align,
                );
            }
        }
        RestoreDC(dc, saved);
        CDRF_SKIPDEFAULT as _
    }

    unsafe fn notify(&self, lparam: LPARAM) -> LRESULT {
        let hdr = &*(lparam as *const NMHDR);
        if hdr.code == NM_CUSTOMDRAW
            && hdr.hwndFrom == self.tools[0]
            && self.view.borrow().tools.first() == Some(&Action::Follow)
        {
            let draw = &*(lparam as *const NMCUSTOMDRAW);
            if draw.dwDrawStage == CDDS_PREPAINT {
                let dc = draw.hdc;
                let saved = SaveDC(dc);
                let hot = draw.uItemState & (CDIS_HOT | CDIS_SELECTED) != 0;
                fill(dc, draw.rc, if hot { DEEP_BLUE } else { BLUE });
                let font = SendMessageW(hdr.hwndFrom, WM_GETFONT, 0, 0) as HFONT;
                draw_text(dc, font, rgb(255, 255, 255), draw.rc, Action::Follow.label(), true);
                if draw.uItemState & CDIS_FOCUS != 0 {
                    let mut focus = draw.rc;
                    InflateRect(&mut focus, -3, -3);
                    DrawFocusRect(dc, &focus);
                }
                RestoreDC(dc, saved);
                return CDRF_SKIPDEFAULT as _;
            }
        }
        if hdr.hwndFrom == self.pane.tree {
            return self.tree_notify(lparam);
        }
        if hdr.hwndFrom == self.pane.fields {
            return self.fields_notify(lparam);
        }
        if hdr.hwndFrom == self.pane.peers {
            return self.peers_notify(lparam);
        }
        if hdr.hwndFrom == self.pane.tabs && hdr.code == TCN_SELCHANGE {
            if let Some(tab) = self.pane.selected_tab() {
                self.show_tab(tab);
            }
            return 0;
        }
        if hdr.hwndFrom != self.table {
            return 0;
        }
        match hdr.code {
            NM_CUSTOMDRAW => return self.row_draw(&*(lparam as *const NMCUSTOMDRAW)),
            LVN_GETDISPINFOW => {
                let item = &mut (*(lparam as *mut NMLVDISPINFOW)).item;
                if item.mask & LVIF_TEXT == 0 || item.pszText.is_null() || item.cchTextMax < 1 {
                    return 0;
                }
                // Clear missing cells because ListView reuses its output buffer.
                *item.pszText = 0;
                let v = self.view.borrow();
                if let Some(value) = v.row(Some(item.iItem as usize)) {
                    let Some(header) = v.columns.get(item.iSubItem as usize) else { return 0 };
                    let value = value.cell(header.slot);
                    let value = wide(value);
                    let mut n = (value.len() - 1).min(item.cchTextMax as usize - 1);
                    if n > 0 && (0xd800..=0xdbff).contains(&value[n - 1]) {
                        n -= 1;
                    }
                    std::ptr::copy_nonoverlapping(value.as_ptr(), item.pszText, n);
                    *item.pszText.add(n) = 0;
                }
            }
            LVN_ITEMCHANGED if !self.updating.get() => {
                let change = &*(lparam as *const NMLISTVIEW);
                if (change.uOldState ^ change.uNewState) & LVIS_SELECTED != 0 {
                    self.bus.send(Event::Select(self.selected()));
                    if let Some(row) = self.view.borrow().row(self.selected()) {
                        if row.actions.contains(&Action::Preview) {
                            self.preview.expect(row.cell(0));
                        }
                    }
                }
            }
            NM_DBLCLK | NM_RETURN => self.activate(),
            _ => (),
        }
        0
    }

    /// ListView deselects the old row before selecting its replacement.
    /// Only update the controls for the selection left after dispatch.
    unsafe fn selection_current(&self, row: Option<usize>) -> bool {
        if row != self.selected() {
            return false;
        }
        let mut layout = Layout { parent: self.hwnd, changes: Vec::new() };
        self.row_actions(&mut layout);
        layout.apply(false);
        true
    }
    unsafe fn row_menu(&self, location: LPARAM) {
        let Some((row, point)) = menu_target(self.table, location, self.scale.get().px(16)) else {
            let mut point = POINT { x: location as i16 as i32, y: (location >> 16) as i16 as i32 };
            if location == -1 {
                point = POINT { x: self.scale.get().px(16), y: self.scale.get().px(24) };
                ClientToScreen(self.table, &mut point);
            }
            self.columns_menu(point);
            return;
        };
        let (menu, actions, key) = {
            let view = self.view.borrow();
            let at = row;
            let Some(row) = view.row(Some(row)) else {
                drop(view);
                return self.columns_menu(point);
            };
            let actions = self.group.borrow().menu(&view.rows.borrow(), at, &row.actions);
            let add = row.file.as_ref().zip(view.catalog.as_ref()).map_or(vec![], |(hit, c)| c.add_options(hit));
            if actions.is_empty() && add.is_empty() && !view.location.page.files() {
                return;
            }
            let default = default_action(view.pane, &actions).filter(|_| row.folder_id.is_none());
            let (menu, mut actions) = row_popup(&actions, &view.download_options, &add, default);
            if view.location.page.files() {
                columns::append(menu, &mut actions);
            }
            (menu, actions, row.key())
        };
        let id = shell::track(self.hwnd, menu, point);
        if let Some(&action) = id.checked_sub(1).and_then(|i| actions.get(i)) {
            if action == Action::EditColumns {
                self.bus.send(Event::Run(action, None));
            } else if let Some(row) = self.view.borrow().rows.borrow().position(&key) {
                // A refresh can move or remove the row while the menu is open.
                self.bus.send(Event::Run(action, Some(row)));
            }
        }
    }
    /// The menu of the page under the pointer, or of the current one for the keyboard.
    unsafe fn nav_menu(&self, location: LPARAM) {
        let mut point = POINT { x: location as i16 as i32, y: (location >> 16) as i16 as i32 };
        let row = if location == -1 {
            let row = SendMessageW(self.nav, LB_GETCURSEL, 0, 0) as usize;
            let mut r = RECT::default();
            SendMessageW(self.nav, LB_GETITEMRECT, row, &mut r as *mut _ as isize);
            point = POINT { x: self.scale.get().px(16), y: r.bottom };
            ClientToScreen(self.nav, &mut point);
            row
        } else {
            let mut inside = point;
            ScreenToClient(self.nav, &mut inside);
            let at = (inside.y as u16 as isize) << 16 | inside.x as u16 as isize;
            SendMessageW(self.nav, LB_ITEMFROMPOINT, 0, at) as usize
        };
        let (menu, actions, page) = {
            let view = self.view.borrow();
            let Some(page) = view.pages.get(row).and_then(|(item, _)| item.page()) else { return };
            let Some(catalog) = &view.catalog else { return };
            let actions = catalog.page_actions(page, self.transfers_paused.get());
            if actions.is_empty() {
                return;
            }
            let (menu, actions) = row_popup(actions, &[], &catalog.add_page_options(page), None);
            (menu, actions, page.clone())
        };
        self.mark(Some(page.clone()));
        let id = shell::track(self.hwnd, menu, point);
        self.mark(None);
        if let Some(&action) = id.checked_sub(1).and_then(|i| actions.get(i)) {
            self.bus.send(Event::OnPage(page, action));
        }
    }
    /// Keep the active page selected while highlighting the context target.
    unsafe fn mark(&self, page: Option<Page>) {
        if *self.marked.borrow() == page {
            return;
        }
        self.marked.replace(page);
        RedrawWindow(self.nav, null(), null_mut(), RDW_INVALIDATE | RDW_UPDATENOW);
    }
    unsafe fn activate(&self) {
        let row = self.selected();
        let view = self.view.borrow();
        if let Some(a) = view.row(row).and_then(|r| r.activation(view.pane)) {
            self.bus.send(Event::Run(a, row));
        }
    }
    unsafe fn in_form(&self, control: HWND) -> bool {
        self.form.borrow().as_ref().is_some_and(|form| IsChild(form.panel, control) != 0)
    }

    unsafe fn submit(&self) {
        if let Some(form) = &*self.form.borrow() {
            self.bus.send(Event::Submit(form.page.clone(), form.values().into()));
        }
    }

    /// Show the form of a page. The same page keeps what was typed.
    unsafe fn show_form(&self, page: &Page, catalog: &Catalog) {
        let kept = self.form.borrow().as_ref().filter(|form| form.page == *page).map(|form| {
            form.keys.as_ref().is_none_or(|keys| keys.options == crate::controller::create::options(catalog))
        });
        match kept {
            Some(true) => return,
            Some(false) => return self.remake_form(catalog),
            None => (),
        }
        let old = self.form.take();
        if let Some(old) = old {
            if IsChild(old.panel, GetFocus()) != 0 {
                SetFocus(self.nav);
            }
            DestroyWindow(old.panel);
        }
        let form =
            PageForm::new(self.hwnd, &self.bus, self.scale.get(), self.fonts.borrow().form(), page, catalog, &[]);
        self.form.replace(form);
    }

    /// Make the form again for another scale or other keys.
    unsafe fn remake_form(&self, catalog: &Catalog) {
        let Some(old) = self.form.take() else { return };
        let at = old.controls.iter().position(|&c| c == GetFocus());
        let values = zeroize::Zeroizing::new(old.values());
        let fonts = self.fonts.borrow().form();
        let form = PageForm::new(self.hwnd, &self.bus, self.scale.get(), fonts, &old.page, catalog, &values);
        let focus = form.as_ref().and_then(|form| form.controls.get(at?).copied());
        self.form.replace(form);
        self.layout(false);
        DestroyWindow(old.panel);
        if let Some(control) = focus {
            SetFocus(control);
        }
    }

    unsafe fn shortcut(&self, msg: &MSG) -> bool {
        if msg.message != WM_KEYDOWN {
            return false;
        }
        let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
        let event = match (ctrl, msg.wParam as u16) {
            (true, VK_Q) => Event::Quit,
            (true, VK_O) => Event::OpenLink,
            (true, VK_N) => Event::Go(Page::Create),
            (true, VK_F) => Event::Go(Page::Follow),
            (true, VK_P) => Event::Go(Page::Peers),
            (true, VK_OEM_COMMA) => Event::Run(Action::Settings, None),
            (true, VK_L) if self.view.borrow().search => {
                SetFocus(self.search);
                SendMessageW(self.search, EM_SETSEL, 0, -1);
                return true;
            }
            (true, VK_A) if [self.search, self.pane.filter].contains(&msg.hwnd) || self.in_form(msg.hwnd) => {
                SendMessageW(msg.hwnd, EM_SETSEL, 0, -1);
                return true;
            }
            (false, VK_F1) => Event::Run(Action::About, None),
            (false, VK_DELETE) if msg.hwnd == self.table => Event::Run(Action::Remove, self.selected()),
            (false, VK_RETURN) if self.in_form(msg.hwnd) && SendMessageW(msg.hwnd, CB_GETDROPPEDSTATE, 0, 0) == 0 => {
                let keys = self.form.borrow().as_ref().and_then(|form| form.keys.clone());
                if !keys.is_some_and(|keys| keys.enter(msg.hwnd)) {
                    self.submit();
                }
                return true;
            }
            (false, VK_RETURN) if msg.hwnd == self.nav => {
                self.focus_form();
                return true;
            }
            (false, VK_RETURN) if msg.hwnd == self.table => {
                self.activate();
                return true;
            }
            (false, VK_ESCAPE) if msg.hwnd == self.search || msg.hwnd == self.pane.filter => {
                SetWindowTextW(msg.hwnd, w!(""));
                return true;
            }
            _ => return false,
        };
        self.bus.send(event);
        true
    }
}

impl Ui for Win {
    fn edit_columns(&self, picker: crate::columns::Picker) -> Option<Vec<crate::columns::Column>> {
        unsafe {
            let fonts = self.fonts.borrow().form();
            columns::edit(self.owner(), self.scale.get(), fonts, picker)
        }
    }
    fn transfer_selection(&self) -> Vec<usize> {
        self.group.borrow().indices()
    }
    fn add_signer(&self, key: crate::controller::create::Key) {
        if let Some(keys) = self.form.borrow().as_ref().and_then(|form| form.keys.clone()) {
            unsafe { keys.add_signer(key) };
        }
    }

    fn quit(&self) {
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
    fn transfers_paused(&self, paused: bool) {
        self.transfers_paused.set(paused);
    }
    fn shields(&self, shields: &Shields) {
        unsafe {
            let mut animations = 1i32;
            SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&mut animations as *mut i32).cast(), 0);
            self.motion.borrow_mut().set(shields, animations == 0);
            InvalidateRect(self.nav, null(), 0);
            if self.motion.borrow().is_moving() {
                SetTimer(self.hwnd, SHIELD_TIMER, shield::FRAME, None);
            }
        }
    }
    fn preview(&self, session: Arc<crate::preview::Session>) {
        unsafe {
            if let Err(error) = self.preview.show(session) {
                self.alert(Action::Preview.label(), &error);
            }
        }
    }
    fn draw(&self, s: &Screen) {
        unsafe {
            self.updating.set(true);
            let welcome = s.show_empty_state()
                && s.location.query.is_empty()
                && !matches!(s.location.page, Page::Index(_) | Page::Transfers);
            let tools = s.buttons.iter().copied().filter(|a| *a != Action::Clear || !s.rows.is_empty()).collect();
            let pages = s.catalog.navigation();
            let marks =
                |on: &dyn Fn(&Page) -> bool| pages.iter().map(|(item, _)| item.page().is_some_and(on)).collect();
            let old = self.view.replace(Display {
                location: s.location.clone(),
                locked: marks(&|page| s.catalog.is_locked(page)),
                pages,
                tools,
                adding: s.adding.clone(),
                rows: s.rows.clone().into(),
                catalog: Some(s.catalog.clone()),
                download_options: s.catalog.download_options(),
                progress: s.has_progress(),
                icons: s.has_icons(),
                idle: s.buttons.iter().copied().filter(|a| !s.is_enabled(*a)).collect(),
                pane: s.pane(),
                columns: s.columns.clone(),
                title: s.title.clone(),
                subtitle: s.subtitle.clone(),
                range: s.range(),
                empty: s.empty,
                search: s.searchable() && !welcome,
                welcome,
            });
            let v = self.view.borrow();
            shell::check_page(GetMenu(self.hwnd), &v.location.page);
            let keep = old.location == v.location;
            let mut selected = self.selected().filter(|_| old.location.same_list(&v.location));
            if v.location.page == Page::Transfers {
                selected = graph::selection(&old.rows.borrow(), selected, &s.rows);
            } else {
                selected = find_again(&old.rows.borrow(), selected, &s.rows);
            }
            let selected = self.group.borrow_mut().restore(
                &old.rows.borrow(),
                &s.rows,
                selected,
                old.location.page == Page::Transfers && v.location.page == Page::Transfers,
            );
            let switch = (old.pages.is_empty() || old.location.page != v.location.page)
                && IsWindowVisible(self.hwnd) != 0
                && IsIconic(self.hwnd) == 0;
            self.switching.set(switch);
            // WM_SETREDRAW on the parent also changes visibility for WebView2.
            let (window, _) = self.window();
            let preview = self.preview.width(window);
            let freeze = switch && preview == 0;
            if freeze {
                SendMessageW(self.hwnd, WM_SETREDRAW, 0, 0);
            }
            let visible = GetWindowLongW(self.table, GWL_STYLE) as u32 & WS_VISIBLE != 0;
            // Repaint only the rows that differ when the same list is shown again.
            let refresh = visible
                && !switch
                && keep
                && old.columns == v.columns
                && old.rows.borrow().len() == s.rows.len()
                && (old.progress, old.icons) == (v.progress, v.icons);
            if visible && !refresh {
                SendMessageW(self.table, WM_SETREDRAW, 0, 0);
            }
            if old.location.page != v.location.page || (!old.location.query.is_empty() && v.location.query.is_empty()) {
                KillTimer(self.hwnd, SEARCH_TIMER);
                if text(self.search) != v.location.query {
                    SetWindowTextW(self.search, wide(&v.location.query).as_ptr());
                }
            }
            if old.columns != v.columns {
                columns::sync(self.table, &old.columns, &v.columns, &v.location.page);
            }
            if old.columns != v.columns || old.pages.is_empty() {
                self.column_widths(self.client().0 - self.side() - MARGIN - GUTTER, &v);
            }
            if old.rows.borrow().len() != s.rows.len() {
                SendMessageW(
                    self.table,
                    LVM_SETITEMCOUNT,
                    s.rows.len(),
                    (LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL) as isize,
                );
            }
            self.select(selected.filter(|&i| i < s.rows.len()));
            if refresh {
                self.redraw_changed(&old.rows.borrow(), &s.rows);
            } else if visible {
                SendMessageW(self.table, WM_SETREDRAW, 1, 0);
            }
            for (h, a) in self.tools.iter().zip(&v.tools) {
                if text(*h) != a.label() {
                    SetWindowTextW(*h, wide(a.label()).as_ptr());
                }
                let style = if s.primary() == Some(*a) { BS_DEFPUSHBUTTON } else { BS_PUSHBUTTON };
                if GetWindowLongW(*h, GWL_STYLE) & BS_TYPEMASK != style {
                    SendMessageW(*h, BM_SETSTYLE, style as usize, 1);
                }
            }
            self.show_form(&v.location.page, &s.catalog);
            self.layout(false);
            if (!keep || old.rows.borrow().is_empty()) && !s.rows.is_empty() {
                SendMessageW(self.table, LVM_ENSUREVISIBLE, 0, 0);
            }
            if freeze {
                SendMessageW(self.hwnd, WM_SETREDRAW, 1, 0);
            }
            sync_nav(self.nav, &old, &v);
            let mut content = RECT::default();
            GetClientRect(self.hwnd, &mut content);
            content.left = self.scale.get().px(self.side() + 1);
            if preview > 0 {
                // Match the preview's left edge exactly at fractional DPI.
                content.right = self.scale.get().px(window - preview);
            }
            if switch {
                // Every control paints itself. One drawn with WM_PRINT can stay blank until hovered.
                RedrawWindow(
                    self.hwnd,
                    &content,
                    null_mut(),
                    RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN | RDW_UPDATENOW,
                );
            } else {
                InvalidateRect(self.hwnd, &content, 0);
                if !refresh {
                    RedrawWindow(self.table, null(), null_mut(), RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN);
                }
            }
            self.status_part(1, &v.range);
            self.updating.set(false);
            self.switching.set(false);
            self.flush();
            self.bus.send(Event::Select(self.selected()));
        }
    }
    fn searched(&self, query: &str) {
        unsafe { SetWindowTextW(self.search, wide(query).as_ptr()) };
    }
    fn focus_form(&self) {
        unsafe {
            if let Some(first) = self.form.borrow().as_ref().and_then(|form| form.controls.first().copied()) {
                SetFocus(first);
                SendMessageW(first, EM_SETSEL, 0, -1);
            }
        }
    }
    fn rows(&self, rows: &Rows) {
        unsafe {
            let v = self.view.borrow();
            let old = v.rows.replace(rows.clone());
            if self.blank.take() {
                let seen = self.in_view();
                SendMessageW(self.table, LVM_REDRAWITEMS, seen.start, seen.end as isize);
            } else {
                self.redraw_changed(&old, rows);
            }
            drop(v);
            // The selected row can have come with them.
            self.selection_current(self.selected());
        }
    }
    fn pick(&self, row: usize) {
        unsafe {
            self.select(Some(row));
            SendMessageW(self.table, LVM_ENSUREVISIBLE, row, 0);
        }
    }
    fn transfer(&self, index: usize, row: &Row) {
        unsafe {
            let v = self.view.borrow();
            let transfers = v.is_transfers();
            let (mut appeared, mut differs) = (false, false);
            if let Some(shown) = v.rows.borrow_mut().get_mut(index) {
                differs = !shown.same(row);
                appeared = shown.chart.is_none() && row.chart.is_some();
                *shown = row.clone();
            }
            drop(v);
            if differs {
                SendMessageW(self.table, LVM_REDRAWITEMS, index, index as isize);
            }
            if transfers && appeared && self.selected().is_none() {
                self.select(Some(index));
            }
        }
    }

    fn status(&self, value: &str, network: NetworkStatus) {
        unsafe {
            let peers = network.online();
            self.status_part(0, value);
            self.status_part(2, &peers);
            self.tray.update(network);
        }
    }
    fn alert(&self, title: &str, message: &str) {
        unsafe {
            alert(self.owner(), title, message, TD_INFORMATION_ICON);
        }
    }
    fn try_copy(&self, value: &str) -> bool {
        unsafe {
            let bytes = wide(value);
            if OpenClipboard(self.hwnd) == 0 {
                self.alert("Clipboard", "The clipboard is busy.");
                return false;
            }
            let mem = GlobalAlloc(GMEM_MOVEABLE, bytes.len() * 2);
            let mut ok = false;
            if !mem.is_null() {
                let ptr = GlobalLock(mem) as *mut u16;
                if !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
                    GlobalUnlock(mem);
                    EmptyClipboard();
                    ok = !SetClipboardData(CF_UNICODETEXT as u32, mem).is_null();
                }
                if !ok {
                    GlobalFree(mem);
                }
            }
            CloseClipboard();
            if !ok {
                self.alert("Clipboard", "Could not copy text.");
            }
            ok
        }
    }
    fn detail(&self, detail: Option<&Shared>) {
        unsafe { self.show_detail(detail.cloned()) }
    }
    fn detail_changed(&self) {
        unsafe { self.refresh_detail() }
    }
    fn download_changed(&self) {
        unsafe { self.refresh_download() }
    }
    fn files(&self, kind: Action) -> Vec<PathBuf> {
        let torrents = kind == Action::Import;
        unsafe {
            if matches!(kind, Action::AddFolder | Action::SetLocation) {
                return match shell::choose_folder(self.hwnd, "") {
                    Ok(path) => path.into_iter().map(PathBuf::from).collect(),
                    Err(e) => {
                        self.alert("Folder picker", &e.to_string());
                        vec![]
                    }
                };
            }
            let mut buf = vec![0u16; 1024 * 1024];
            let mut picker = OPENFILENAMEW {
                lStructSize: size_of::<OPENFILENAMEW>() as u32,
                hwndOwner: self.hwnd,
                lpstrFile: buf.as_mut_ptr(),
                nMaxFile: buf.len() as u32,
                lpstrFilter: if torrents { w!("Torrent files\0*.torrent\0\0") } else { w!("All files\0*.*\0\0") },
                lpstrTitle: match kind {
                    Action::Import => w!("Import torrents"),
                    Action::SeedExisting => w!("Choose existing file"),
                    Action::CreateTorrent => w!("Choose file for torrent"),
                    _ => w!("Add files to index"),
                },
                Flags: (if matches!(kind, Action::AddFiles | Action::Import) { OFN_ALLOWMULTISELECT } else { 0 })
                    | OFN_EXPLORER
                    | OFN_FILEMUSTEXIST
                    | OFN_PATHMUSTEXIST
                    | OFN_NOCHANGEDIR,
                ..Default::default()
            };
            if GetOpenFileNameW(&mut picker) == 0 {
                if CommDlgExtendedError() != 0 {
                    self.alert("File picker", "Could not open this selection. Try fewer files.");
                }
                return vec![];
            }
            let mut parts = buf.split(|&u| u == 0).take_while(|p| !p.is_empty()).map(OsString::from_wide);
            let Some(first) = parts.next() else {
                return vec![];
            };
            let base = PathBuf::from(first);
            let paths: Vec<_> = parts.map(|name| base.join(name)).collect();
            if paths.is_empty() {
                vec![base]
            } else {
                paths
            }
        }
    }
    fn key_file(&self, title: &str, save: Option<&str>) -> Option<PathBuf> {
        let mut buf = vec![0u16; 32 * 1024];
        if let Some(name) = save {
            let name = wide(name);
            buf[..name.len()].copy_from_slice(&name);
        }
        let title = wide(title);
        unsafe {
            let mut picker = OPENFILENAMEW {
                lStructSize: size_of::<OPENFILENAMEW>() as u32,
                hwndOwner: self.owner(),
                lpstrFile: buf.as_mut_ptr(),
                nMaxFile: buf.len() as u32,
                lpstrFilter: if save.is_some_and(|n| n.ends_with(".torrent")) {
                    w!("Torrent files\0*.torrent\0All files\0*.*\0\0")
                } else if save == Some("nova.jsonld") {
                    w!("JSON-LD\0*.jsonld\0All files\0*.*\0\0")
                } else {
                    w!("Nova key files\0*.json\0All files\0*.*\0\0")
                },
                lpstrDefExt: if save.is_some_and(|n| n.ends_with(".torrent")) {
                    w!("torrent")
                } else if save == Some("nova.jsonld") {
                    w!("jsonld")
                } else {
                    w!("json")
                },
                lpstrTitle: title.as_ptr(),
                Flags: OFN_EXPLORER | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY,
                ..Default::default()
            };
            let picked = if save.is_some() {
                picker.Flags |= OFN_OVERWRITEPROMPT;
                GetSaveFileNameW(&mut picker)
            } else {
                picker.Flags |= OFN_FILEMUSTEXIST;
                GetOpenFileNameW(&mut picker)
            };
            if picked == 0 {
                if CommDlgExtendedError() != 0 {
                    self.alert("File picker", "Could not open the file picker.");
                }
                return None;
            }
        }
        Some(OsString::from_wide(buf.split(|&u| u == 0).next()?).into())
    }
    fn wait(&self, work: &mut (dyn FnMut() + Send)) {
        unsafe {
            let owner = self.owner();
            EnableWindow(owner, 0);
            std::thread::scope(|s| {
                let running = s.spawn(work);
                let mut msg = MSG::default();
                while !running.is_finished() {
                    while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                        if msg.message == WM_QUIT {
                            PostQuitMessage(msg.wParam as i32);
                            break;
                        }
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            EnableWindow(owner, 1);
            SetForegroundWindow(owner);
        }
    }
    fn settings(&self, pages: &mut dyn Pages, section: usize) -> bool {
        unsafe { self.settings_window(pages, section) }
    }
    fn form(&self, title: &str, hint: &str, fields: &[Field], ok: &str) -> Option<Vec<String>> {
        unsafe {
            let fonts = self.fonts.borrow().form();
            dialog(self.owner(), self.scale.get(), fonts, title, hint, fields, ok)
        }
    }
}

unsafe fn alert(owner: HWND, title: &str, message: &str, icon: PCWSTR) {
    // The default button may be nested below the dialog.
    unsafe extern "system" fn find_ok(child: HWND, _: LPARAM) -> i32 {
        let mut class = [0; 32];
        let len = GetClassNameW(child, class.as_mut_ptr(), class.len() as i32);
        if String::from_utf16_lossy(&class[..len as usize]).eq_ignore_ascii_case("button") {
            SetWindowSubclass(child, Some(button_proc), IDOK as usize, 0);
            return 0;
        }
        1
    }
    unsafe extern "system" fn created(hwnd: HWND, msg: u32, _: WPARAM, _: LPARAM, _: isize) -> i32 {
        if msg == TDN_CREATED as u32 {
            EnumChildWindows(hwnd, Some(find_ok), 0);
        }
        S_OK
    }
    let title = wide(title);
    let message = wide(message);
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: owner,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_POSITION_RELATIVE_TO_WINDOW | TDF_SIZE_TO_CONTENT,
        dwCommonButtons: TDCBF_OK_BUTTON,
        pszWindowTitle: title.as_ptr(),
        pszContent: message.as_ptr(),
        Anonymous1: TASKDIALOGCONFIG_0 { pszMainIcon: icon },
        pfCallback: Some(created),
        ..Default::default()
    };
    if TaskDialogIndirect(&config, null_mut(), null_mut(), null_mut()) < 0 {
        MessageBoxW(owner, message.as_ptr(), title.as_ptr(), MB_OK);
    }
}

unsafe fn is_list(control: HWND) -> bool {
    let mut class = [0u16; 32];
    let length = GetClassNameW(control, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
    String::from_utf16_lossy(&class[..length]).eq_ignore_ascii_case("SysListView32")
}

/// Forms are white. Only text that cannot be edited is on a tint.
unsafe fn form_color(dc: HDC, control: HWND) -> LRESULT {
    let edit = GetDlgCtrlID(control) != FORM_HINT && SendMessageW(control, EM_GETLIMITTEXT, 0, 0) != 0;
    let color = if edit { PAGE_BG } else { rgb(255, 255, 255) };
    SetTextColor(dc, INK);
    SetBkColor(dc, color);
    SetDCBrushColor(dc, color);
    GetStockObject(DC_BRUSH) as isize
}

unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, IDCANCEL as isize);
            0
        }
        WM_COMMAND
            if matches!((w & 0xffff) as i32, IDOK | IDCANCEL)
                || (w >> 16 == 0 && (w >= FORM_BUTTON || matches!(w as i32, FOLDER_BROWSE | FOLDER_RESET))) =>
        {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (w & 0xffff) as isize);
            0
        }
        WM_COMMAND if w == MENU | (LBN_SELCHANGE as usize) << 16 => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, MENU as isize);
            0
        }
        WM_COMMAND if w == columns::FILTER_ID | ((EN_CHANGE as usize) << 16) => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, columns::FILTER_ID as isize);
            0
        }
        WM_COMMAND if w >> 16 == EN_CHANGE as usize => {
            let track = GetDlgItem(hwnd, (w & 0xffff) as i32 - 10 + SLIDER as i32);
            if !track.is_null() {
                SendMessageW(track, SLIDER_TYPED, 0, 0);
                let bar = GetDlgItem(hwnd, ALLOCATION);
                if !bar.is_null() {
                    InvalidateRect(bar, null(), 0);
                }
            }
            0
        }
        WM_HSCROLL if l != 0 => {
            SendMessageW(l as HWND, SLIDER_MOVED, 0, 0);
            0
        }
        WM_NOTIFY if (*(l as *const NMHDR)).code == NM_CUSTOMDRAW && is_list((*(l as *const NMHDR)).hwndFrom) => {
            draw_list(&*(l as *const NMCUSTOMDRAW))
        }
        WM_DRAWITEM if w == MENU => {
            let item = &*(l as *const DRAWITEMSTRUCT);
            buffered(item.hDC, &item.rcItem, |dc| draw_menu_item(dc, item));
            1
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => form_color(w as HDC, l as HWND),
        WM_CTLCOLORLISTBOX if GetDlgCtrlID(l as HWND) == MENU as i32 => {
            SetDCBrushColor(w as HDC, LIGHT);
            GetStockObject(DC_BRUSH) as isize
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

/// Lists in forms draw their rows like the ones on pages.
unsafe fn draw_list(draw: &NMCUSTOMDRAW) -> LRESULT {
    if draw.dwDrawStage == CDDS_PREPAINT {
        return CDRF_NOTIFYITEMDRAW as _;
    }
    let (list, row, dc) = (draw.hdr.hwndFrom, draw.dwItemSpec, draw.hdc);
    if draw.dwDrawStage != CDDS_ITEMPREPAINT || row as isize >= SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) {
        return CDRF_DODEFAULT as _;
    }
    let s = Scale(GetDpiForWindow(list) as i32);
    let font = SendMessageW(list, WM_GETFONT, 0, 0) as HFONT;
    let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
    let saved = SaveDC(dc);
    if clip_row(list, header, draw) {
        let state = SendMessageW(list, LVM_GETITEMSTATE, row, (LVIS_SELECTED | LVIS_STATEIMAGEMASK) as isize) as u32;
        let hot = SendMessageW(list, LVM_GETHOTITEM, 0, 0) as usize == row;
        let whole = RECT { left: 0, ..draw.rc };
        fill(dc, whole, row_color(Tone::Plain, state & LVIS_SELECTED != 0, hot));
        for column in 0..SendMessageW(header, HDM_GETITEMCOUNT, 0, 0) {
            let Some(mut r) = cell_rect(header, draw.rc, column as usize, s) else { continue };
            if column == 0 && draw.lItemlParam > 0 {
                let side = s.px(11);
                let top = (r.top + r.bottom - side) / 2;
                fill(
                    dc,
                    RECT { left: r.left, right: r.left + side, top, bottom: top + side },
                    (draw.lItemlParam - 1) as u32,
                );
                r.left += side + s.px(6);
            }
            let checks = SendMessageW(list, LVM_GETIMAGELIST, LVSIL_STATE as usize, 0);
            let check = (state & LVIS_STATEIMAGEMASK) >> 12;
            if column == 0 && checks != 0 && check > 0 {
                let (mut width, mut height) = (0, 0);
                ImageList_GetIconSize(checks, &mut width, &mut height);
                let mut label = RECT { left: LVIR_LABEL as i32, ..Default::default() };
                SendMessageW(list, LVM_GETITEMRECT, row, &mut label as *mut RECT as isize);
                let (x, y) = ((label.left - width).max(draw.rc.left), (r.top + r.bottom - height) / 2);
                ImageList_Draw(checks, check as i32 - 1, dc, x, y, ILD_TRANSPARENT);
                r.left = label.left + s.px(4);
            }
            let mut value = [0u16; 512];
            let item = LVITEMW {
                iSubItem: column as i32,
                pszText: value.as_mut_ptr(),
                cchTextMax: value.len() as i32,
                ..Default::default()
            };
            let length = SendMessageW(list, LVM_GETITEMTEXTW, row, &item as *const _ as isize).max(0) as usize;
            if r.right > r.left {
                draw_text(dc, font, INK, r, &String::from_utf16_lossy(&value[..length.min(value.len())]), false);
            }
        }
    }
    RestoreDC(dc, saved);
    CDRF_SKIPDEFAULT as _
}

/// The settings menu looks like the sidebar.
unsafe fn draw_menu_item(dc: HDC, item: &DRAWITEMSTRUCT) {
    let s = Scale(GetDpiForWindow(item.hwndItem) as i32);
    let selected = item.itemState & ODS_SELECTED != 0;
    let mut r = item.rcItem;
    fill(dc, r, if selected { hex(SELECTED) } else { LIGHT });
    let mut name = [0u16; 64];
    if item.itemID == u32::MAX || SendMessageW(item.hwndItem, LB_GETTEXTLEN, item.itemID as usize, 0) >= 64 {
        return;
    }
    SendMessageW(item.hwndItem, LB_GETTEXT, item.itemID as usize, name.as_mut_ptr() as isize);
    let tabs = GetWindowLongW(item.hwndItem, GWL_STYLE) & LBS_MULTICOLUMN != 0;
    if selected {
        let mark = s.px(3);
        let mark = if tabs { RECT { top: r.bottom - mark, ..r } } else { RECT { right: r.left + mark, ..r } };
        fill(dc, mark, DEEP_BLUE);
    }
    r.left += if tabs { 0 } else { s.px(12) };
    let font = SendMessageW(item.hwndItem, WM_GETFONT, 0, 0) as HFONT;
    let end = name.iter().position(|c| *c == 0).unwrap_or(name.len());
    draw_text(dc, font, if selected { DEEP_BLUE } else { INK }, r, &String::from_utf16_lossy(&name[..end]), tabs);
}

// LBN_SELCHANGE may arrive only on release.
unsafe extern "system" fn menu_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) {
        let hit = SendMessageW(hwnd, LB_ITEMFROMPOINT, 0, l) as usize;
        SetFocus(hwnd);
        if hit >> 16 == 0 && SendMessageW(hwnd, LB_GETCURSEL, 0, 0) as usize != hit {
            SendMessageW(hwnd, LB_SETCURSEL, hit, 0);
            SendMessageW(GetParent(hwnd), WM_COMMAND, MENU | (LBN_SELCHANGE as usize) << 16, hwnd as isize);
        }
        return 0;
    }
    DefSubclassProc(hwnd, msg, w, l)
}

unsafe fn open_form(owner: HWND, s: Scale, title: &str, width: i32, h: i32) -> HWND {
    let mut bounds = RECT::default();
    GetWindowRect(owner, &mut bounds);
    let style = WS_CAPTION | WS_SYSMENU | WS_POPUP | WS_CLIPCHILDREN;
    let mut rect = s.rect(0, 0, width, h);
    AdjustWindowRectExForDpi(&mut rect, style, 0, WS_EX_DLGMODALFRAME, s.0 as u32);
    let (dw, dh) = (rect.right - rect.left, rect.bottom - rect.top);
    CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("NovaForm"),
        wide(title).as_ptr(),
        style,
        (bounds.left + bounds.right - dw) / 2,
        (bounds.top + bounds.bottom - dh) / 2,
        dw,
        dh,
        owner,
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    )
}

unsafe fn static_text(dlg: HWND, s: Scale, font: HFONT, caption: &str, r: (i32, i32, i32, i32)) -> HWND {
    let l = CreateWindowExW(
        0,
        w!("STATIC"),
        wide(caption).as_ptr(),
        WS_VISIBLE | WS_CHILD | SS_NOPREFIX,
        s.px(r.0),
        s.px(r.1),
        s.px(r.2),
        s.px(r.3),
        dlg,
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    set_font(l, font);
    l
}

/// Measure the same control that displays the message. A multiline edit wraps
/// even an unbroken path, preserves blank lines and lets the user copy text.
unsafe fn form_hint(dlg: HWND, s: Scale, font: HFONT, hint: &str, width: i32, available: i32) -> (HWND, i32) {
    let style = WS_CHILD | WS_VISIBLE | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32;
    let view = CreateWindowExW(
        0,
        w!("EDIT"),
        w!(""),
        style,
        0,
        0,
        s.px(width),
        s.px(40),
        dlg,
        FORM_HINT as HMENU,
        GetModuleHandleW(null()),
        null(),
    );
    buffer_edit(view);
    set_font(view, font);
    SendMessageW(view, EM_SETMARGINS, (EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize, 0);
    let message = hint.replace("\r\n", "\n").replace('\n', "\r\n");
    SetWindowTextW(view, wide(&message).as_ptr());
    let lines = SendMessageW(view, EM_GETLINECOUNT, 0, 0) as i32;
    let needed = (lines * font_height(view, font) * 96 + s.0 - 1) / s.0 + 2;
    if needed > available {
        SetWindowLongW(view, GWL_STYLE, (style | WS_TABSTOP) as i32);
        ShowScrollBar(view, SB_VERT, 1);
    }
    (view, needed.min(available))
}

/// Grow a message dialog before showing it. Keep the buttons on the monitor
/// even for a long file list or a window near the bottom of the desktop.
unsafe fn dialog_hint(dlg: HWND, s: Scale, font: HFONT, hint: &str, width: i32) -> i32 {
    if hint.is_empty() {
        return 0;
    }
    let mut frame = RECT::default();
    GetWindowRect(dlg, &mut frame);
    let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    GetMonitorInfoW(MonitorFromWindow(dlg, MONITOR_DEFAULTTONEAREST), &mut monitor);
    let work = monitor.rcWork;
    let height = frame.bottom - frame.top;
    let available = ((work.bottom - work.top - height) * 96 / s.0 - 32).max(40);
    let (view, message) = form_hint(dlg, s, font, hint, width, available);
    let extra = message + 14;
    let full = height + s.px(extra);
    let mut top = frame.top - s.px(extra) / 2;
    if frame.bottom > work.top && frame.top < work.bottom {
        top = top.min(work.bottom - full).max(work.top);
    }
    SetWindowPos(dlg, null_mut(), frame.left, top, frame.right - frame.left, full, SWP_NOACTIVATE | SWP_NOZORDER);
    s.place(view, 22, 20, width, message);
    extra
}

fn field_height(field: &Field) -> i32 {
    match field {
        Field::List(_, _, _, height) => height + 34,
        Field::Checks(_, grid, _) => grid.check_height.unwrap_or(190) + 34,
        Field::Buttons(_) => 44,
        Field::History(_) => history::HEIGHT + 12,
        Field::Table(table, text, _) => rows::height(*table, text),
        Field::Limit(_, _, scale) => {
            LIMIT_HEIGHT + if scale.allocation.is_some() { facts::ALLOCATION_HEIGHT } else { 0 }
        }
        Field::Row(..) => 37,
        Field::Heading(_) => 29,
        Field::Check(..) | Field::Toggle(..) => 32,
        Field::IndexId(..) => 92,
        Field::Meter(..) => facts::METER,
        Field::Facts(rows) => facts::height(rows) + facts::GAP,
        Field::Read(t) if t.len() == 64 && t.bytes().all(|c| c.is_ascii_hexdigit()) => 44,
        Field::Read(t) => read_height(t, 202) + 13,
        _ => 72,
    }
}

unsafe fn dialog(
    owner: HWND,
    s: Scale,
    fonts: FormFonts,
    title: &str,
    hint: &str,
    fields: &[Field],
    ok: &str,
) -> Option<Vec<String>> {
    let font = fonts.normal;
    let width = if Field::is_search(fields) { 680 } else { 588 };
    let mut h = 88 + fields.iter().map(field_height).sum::<i32>();
    let dlg = open_form(owner, s, title, width, h);
    if dlg.is_null() {
        return None;
    }
    let hint_h = dialog_hint(dlg, s, font, hint, width - 44);
    h += hint_h;
    let mut labels = vec![];
    let controls = add_fields(dlg, s, fonts, fields, (22, 20 + hint_h, width - 44), &mut labels);
    let mut accept = null_mut();
    for (id, caption, x, width) in [(IDCANCEL, "Cancel", width - 294, 105), (IDOK, ok, width - 180, 158)] {
        let b = button(dlg, id as usize, caption, WS_VISIBLE | if id == IDOK { BS_DEFPUSHBUTTON as u32 } else { 0 });
        set_font(b, font);
        s.place(b, x, h - 49, width, 32);
        if id == IDOK {
            accept = b;
        }
    }
    EnableWindow(owner, 0);
    ShowWindow(dlg, SW_SHOW);
    SetFocus(controls.first().copied().unwrap_or(accept));
    let chosen = wait_form(dlg, fields, None);
    let result =
        (chosen == IDOK as isize || chosen >= FORM_BUTTON as isize).then(|| read_fields(&controls, fields, chosen));
    EnableWindow(owner, 1);
    DestroyWindow(dlg);
    SetForegroundWindow(owner);
    result
}

/// A slider that keeps the edit box of the same field in step.
unsafe fn slider(dlg: HWND, id: usize, limit: &Limit) -> HWND {
    let track = child(dlg, TRACKBAR_CLASSW, id, WS_VISIBLE | TBS_HORZ | TBS_BOTH | TBS_NOTICKS | TBS_FIXEDLENGTH, 0);
    SendMessageW(track, TBM_SETTHUMBLENGTH, Scale(GetDpiForWindow(dlg) as i32).px(22) as usize, 0);
    SendMessageW(track, TBM_SETRANGEMAX, 0, limit.end() as isize);
    SendMessageW(track, TBM_SETPAGESIZE, 0, 5);
    SetWindowSubclass(track, Some(slider_proc), 0, Box::into_raw(Box::new(limit.clone())) as usize);
    track
}

unsafe extern "system" fn slider_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, limit: usize) -> LRESULT {
    let owned = limit as *mut Limit;
    let edit = || GetDlgItem(GetParent(hwnd), GetDlgCtrlID(hwnd) - SLIDER as i32 + 10);
    match msg {
        SLIDER_MOVED => {
            // Typed amounts between two stops stay as typed.
            let at = SendMessageW(hwnd, TBM_GETPOS, 0, 0) as usize;
            if let Some(text) = (*owned).settle(&text(edit()), at) {
                SetWindowTextW(edit(), wide(&text).as_ptr());
            }
            0
        }
        SLIDER_TYPED => {
            // While the slider is dragged it is there already.
            let now = SendMessageW(hwnd, TBM_GETPOS, 0, 0);
            if let Some(at) = (*owned).position(&text(edit())).filter(|at| *at as isize != now) {
                SendMessageW(hwnd, TBM_SETPOS, 1, at as isize);
            }
            0
        }
        // Windows repaints only its own narrow thumb, which leaves parts of the round one behind.
        WM_PAINT => {
            InvalidateRect(hwnd, null(), 0);
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut all = RECT::default();
            GetClientRect(hwnd, &mut all);
            buffered(dc, &all, |dc| draw_slider(hwnd, dc));
            EndPaint(hwnd, &ps);
            0
        }
        WM_PRINTCLIENT => {
            draw_slider(hwnd, w as HDC);
            0
        }
        WM_ERASEBKGND => 1,
        // Go to the pressed place at once, then drag from there.
        WM_LBUTTONDOWN => {
            let (mut channel, mut thumb) = (RECT::default(), RECT::default());
            SendMessageW(hwnd, TBM_GETCHANNELRECT, 0, &mut channel as *mut _ as isize);
            SendMessageW(hwnd, TBM_GETTHUMBRECT, 0, &mut thumb as *mut _ as isize);
            let x = l as i16 as i32;
            if !(thumb.left..thumb.right).contains(&x) {
                let half = (thumb.right - thumb.left) / 2;
                let (start, long) = (channel.left + half, (channel.right - channel.left - 2 * half).max(1));
                let end = (*owned).end() as i32;
                let at = ((x - start).clamp(0, long) * end + long / 2) / long;
                SendMessageW(hwnd, TBM_SETPOS, 1, at as isize);
                SendMessageW(hwnd, SLIDER_MOVED, 0, 0);
                UpdateWindow(hwnd);
            }
            DefSubclassProc(hwnd, msg, w, l)
        }
        WM_NCDESTROY => {
            RemoveWindowSubclass(hwnd, Some(slider_proc), 0);
            drop(Box::from_raw(owned));
            DefSubclassProc(hwnd, msg, w, l)
        }
        _ => DefSubclassProc(hwnd, msg, w, l),
    }
}

/// Fill the slider up to a round thumb, as on Linux.
unsafe fn draw_slider(track: HWND, dc: HDC) {
    let s = Scale(GetDpiForWindow(track) as i32);
    let (mut all, mut channel, mut thumb) = (RECT::default(), RECT::default(), RECT::default());
    GetClientRect(track, &mut all);
    SendMessageW(track, TBM_GETCHANNELRECT, 0, &mut channel as *mut _ as isize);
    SendMessageW(track, TBM_GETTHUMBRECT, 0, &mut thumb as *mut _ as isize);
    FillRect(dc, &all, SendMessageW(GetParent(track), WM_CTLCOLORSTATIC, dc as usize, track as isize) as HBRUSH);
    let (x, y) = ((thumb.left + thumb.right) / 2, (thumb.top + thumb.bottom) / 2);
    let whole = RECT { top: y - s.px(2), bottom: y + s.px(2), ..channel };
    let (red, green, blue) = graph::TRACK;
    fill(dc, whole, rgb(red.into(), green.into(), blue.into()));
    fill(dc, RECT { right: x, ..whole }, BLUE);
    if GetFocus() == track {
        disc(dc, (x, y), s.px(20), rgb(197, 214, 251));
    }
    disc(dc, (x, y), s.px(16), BLUE);
    disc(dc, (x, y), s.px(6), rgb(255, 255, 255));
}

/// A filled circle with smooth edges, which GDI cannot draw.
unsafe fn disc(dc: HDC, (x, y): (i32, i32), size: i32, color: u32) {
    let radius = f64::from(size) / 2.;
    let half = size / 2 + 1;
    for (dx, dy) in (-half..half).flat_map(|dx| (-half..half).map(move |dy| (dx, dy))) {
        let cover = (radius + 0.5 - (f64::from(dx) + 0.5).hypot(f64::from(dy) + 0.5)).clamp(0., 1.);
        if cover > 0. {
            let under = GetPixel(dc, x + dx, y + dy);
            let mix = |shift: u32| {
                let part = |c: u32| f64::from(c >> shift & 255);
                ((part(under) * (1. - cover) + part(color) * cover).round() as u32) << shift
            };
            SetPixelV(dc, x + dx, y + dy, mix(0) | mix(8) | mix(16));
        }
    }
}

/// Keep the full IDs on the list, separate from the short text in its cells.
unsafe fn url_menu(list: HWND, location: LPARAM, lookup: impl FnOnce(usize) -> Option<Vec<(Action, String)>>) {
    let Some((row, point)) = menu_target(list, location, 16) else { return };
    let Some(urls) = lookup(row) else { return };
    let actions: Vec<_> = urls.iter().map(|(action, _)| *action).collect();
    let (menu, _) = row_popup(&actions, &[], &[], None);
    let id = shell::track(GetParent(list), menu, point);
    if let Some((_, url)) = id.checked_sub(1).and_then(|i| urls.get(i)) {
        APP.with(|app| {
            if let Some(ui) = app.get() {
                ui.copy(url);
            }
        });
    }
}

unsafe extern "system" fn index_picker_proc(
    list: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    let ids = data as *mut Vec<String>;
    if msg == WM_NCDESTROY {
        drop(Box::from_raw(ids));
    } else if msg == WM_CONTEXTMENU && w as HWND == list {
        url_menu(list, l, |row| {
            let root = (&*ids).get(row).filter(|id| !id.is_empty())?;
            Some(vec![(Action::CopyUrl, nova_core::url(root, None))])
        });
        return 0;
    }
    DefSubclassProc(list, msg, w, l)
}

unsafe fn grid_row(list: HWND, row: usize, cells: &[String], color: Option<&graph::Color>, checked: Option<bool>) {
    for (col, value) in cells.iter().enumerate() {
        let mut text = wide(value);
        let swatch = color.filter(|_| col == 0);
        let item = LVITEMW {
            mask: LVIF_TEXT | if swatch.is_some() { LVIF_PARAM } else { 0 },
            lParam: swatch.map_or(0, |&(r, g, b)| rgb(r.into(), g.into(), b.into()) as isize + 1),
            iItem: row as i32,
            iSubItem: col as i32,
            pszText: text.as_mut_ptr(),
            ..Default::default()
        };
        let msg = if col == 0 { LVM_INSERTITEMW } else { LVM_SETITEMW };
        SendMessageW(list, msg, 0, &item as *const _ as isize);
    }
    if let Some(on) = checked {
        // State image 1 is a clear box, 2 a checked one.
        let state = LVITEMW { state: (1 + u32::from(on)) << 12, stateMask: LVIS_STATEIMAGEMASK, ..Default::default() };
        SendMessageW(list, LVM_SETITEMSTATE, row, &state as *const _ as isize);
    }
}

/// Add controls from `y` down. Labels are returned apart, for removal.
unsafe fn add_fields(
    dlg: HWND,
    s: Scale,
    fonts: FormFonts,
    fields: &[Field],
    (left, mut y, width): (i32, i32, i32),
    labels: &mut Vec<HWND>,
) -> Vec<HWND> {
    let font = fonts.normal;
    let text = |labels: &mut Vec<HWND>, caption: &str, x: i32, y: i32, w: i32| {
        labels.push(static_text(dlg, s, font, caption, (x, y, w, 22)))
    };
    let label = |labels: &mut Vec<HWND>, caption: &str, y: i32| text(labels, caption, left, y, width);
    let mut controls = Vec::new();
    let mut next_button = FORM_BUTTON;
    for (i, field) in fields.iter().enumerate() {
        let id = 10 + i;
        let control = match field {
            Field::List(name, ..) | Field::Checks(name, ..) => {
                label(labels, name, y);
                let (id, grid, height, checks, selected) = match field {
                    Field::List(_, grid, n, height) => (id, *grid, *height, None, Some(*n)),
                    Field::Checks(_, grid, on) => (id, *grid, grid.check_height.unwrap_or(190), Some(*on), None),
                    _ => unreachable!(),
                };
                let style = LVS_REPORT | LVS_NOSORTHEADER | LVS_SINGLESEL | LVS_SHOWSELALWAYS;
                let list = child(dlg, WC_LISTVIEWW, id, WS_VISIBLE | style, WS_EX_CLIENTEDGE);
                SetWindowTheme(list, w!("Explorer"), null());
                s.place(list, left, y + 23, width, height);
                set_font(list, font);
                let mut extended = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
                if checks.is_some() {
                    extended |= LVS_EX_CHECKBOXES;
                }
                list_style(list, extended);
                let fixed: i32 = grid.columns.iter().map(|(_, w)| w).sum();
                for (i, &(title, w)) in grid.columns.iter().enumerate() {
                    let mut caption = wide(title);
                    let column = LVCOLUMNW {
                        mask: LVCF_WIDTH | LVCF_TEXT | LVCF_SUBITEM,
                        cx: s.px(if w == 0 { (width - fixed - 24).max(116) } else { w }),
                        pszText: caption.as_mut_ptr(),
                        iSubItem: i as i32,
                        ..Default::default()
                    };
                    SendMessageW(list, LVM_INSERTCOLUMNW, i, &column as *const _ as isize);
                }
                for (row, cells) in grid.rows.iter().enumerate() {
                    grid_row(list, row, cells, grid.colors.get(row), checks.map(|on| on[row]));
                }
                if !grid.index_ids.is_empty() {
                    let ids = Box::into_raw(Box::new(grid.index_ids.clone()));
                    if SetWindowSubclass(list, Some(index_picker_proc), id, ids as usize) == 0 {
                        drop(Box::from_raw(ids));
                    }
                }
                if let Some(i) = selected.filter(|i| *i < grid.rows.len()) {
                    select_in(list, Some(i));
                    SendMessageW(list, LVM_ENSUREVISIBLE, i, 0);
                }
                y += height + 34;
                list
            }
            Field::Buttons(names) => {
                let mut first = null_mut();
                let step = ((width + 6) / names.len() as i32).min(186);
                for (n, name) in names.iter().enumerate() {
                    let b = button(dlg, next_button, name, WS_VISIBLE | BS_PUSHBUTTON as u32);
                    next_button += 1;
                    set_font(b, font);
                    s.place(b, left + step * n as i32, y, step - 6, 30);
                    if n == 0 {
                        first = b;
                    }
                }
                y += 44;
                first
            }
            Field::History(view) => {
                let panel = history::add(dlg, s, font, id, (left, y, width), view);
                y += history::HEIGHT + 12;
                panel
            }
            Field::Table(table, rows, picks) => {
                let panel = rows::add_table(dlg, s, fonts, id, (left, y, width), (*table, rows, picks.clone()), labels);
                y += field_height(field);
                panel
            }
            Field::Check(name, active) | Field::Toggle(name, active) => {
                let id = if matches!(field, Field::Toggle(..)) {
                    next_button += 1;
                    next_button - 1
                } else {
                    id
                };
                let b = button(dlg, id, name, WS_VISIBLE | BS_AUTOCHECKBOX as u32);
                SendMessageW(b, BM_SETCHECK, usize::from(*active), 0);
                s.place(b, left, y, width, 26);
                y += 32;
                b
            }
            Field::Meter(name, value, parts) => {
                let meter = facts::meter(dlg, s, font, (left, y, width), name, value, parts.copied());
                y += facts::METER;
                meter
            }
            Field::Facts(rows) => {
                let facts = facts::facts(dlg, s, font, (left, y, width), rows);
                y += facts::height(rows) + facts::GAP;
                facts
            }
            Field::Read(value) if value.len() == 64 && value.bytes().all(|c| c.is_ascii_hexdigit()) => {
                let edit = edit_box(dlg, id, WS_VISIBLE | (ES_READONLY | ES_AUTOHSCROLL) as u32);
                s.place(edit, left, y, width, 30);
                SetWindowTextW(edit, wide(value).as_ptr());
                y += 44;
                edit
            }
            Field::Read(value) => {
                let edit =
                    edit_box(dlg, id, WS_VISIBLE | WS_VSCROLL | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32);
                let height = read_height(value, 202);
                s.place(edit, left, y, width, height);
                SetWindowTextW(edit, wide(&value.trim_end().replace('\n', "\r\n")).as_ptr());
                y += height + 13;
                edit
            }
            Field::Choice(name, items) => {
                label(labels, name, y);
                let combo = child(dlg, w!("COMBOBOX"), id, WS_VISIBLE | WS_VSCROLL | CBS_DROPDOWNLIST as u32, 0);
                s.place(combo, left, y + 23, width, 230);
                for item in items {
                    SendMessageW(combo, CB_ADDSTRING, 0, wide(item).as_ptr() as isize);
                }
                SendMessageW(combo, CB_SETCURSEL, 0, 0);
                y += 72;
                combo
            }
            Field::Path(name, value) | Field::Copyable(name, value, _) => {
                label(labels, name, y);
                let edit = edit_box(dlg, id, WS_VISIBLE | (ES_AUTOHSCROLL | ES_READONLY) as u32);
                SetWindowTextW(edit, wide(value).as_ptr());
                let top = y + 23;
                y += 72;
                if let Field::Copyable(_, _, copied) = field {
                    set_font(edit, font);
                    labels.push(edit);
                    s.place(edit, left, top, width - 98, 31);
                    let copy =
                        button(dlg, next_button, Field::copy_caption(*copied), WS_VISIBLE | BS_PUSHBUTTON as u32);
                    next_button += 1;
                    s.place(copy, left + width - 92, top, 92, 31);
                    copy
                } else {
                    s.place(edit, left, top, width, 31);
                    edit
                }
            }
            Field::Folder { label: name, value: current, reset, .. } => {
                label(labels, name, y);
                let edit = edit_box(dlg, FOLDER_EDIT as usize, WS_VISIBLE | ES_AUTOHSCROLL as u32);
                SetWindowTextW(edit, wide(current).as_ptr());
                s.place(edit, left, y + 23, width - 205, 31);
                for (id, name, x, w) in [
                    (FOLDER_BROWSE, "Browse…", left + width - 197, 88),
                    (FOLDER_RESET, *reset, left + width - 101, 101),
                ] {
                    let b = button(dlg, id as usize, name, WS_VISIBLE | BS_PUSHBUTTON as u32);
                    set_font(b, font);
                    s.place(b, x, y + 23, w, 31);
                }
                y += 72;
                edit
            }
            Field::Limit(name, value, limit) => {
                label(labels, name, y);
                let track = slider(dlg, SLIDER + i, limit);
                let long = width - 128;
                s.place(track, left - 6, y + 22, long + 12, 30);
                labels.push(track);
                text(labels, &limit.text(0), left, y + 52, long / 2);
                let end = static_text(dlg, s, font, crate::limit::MAX, (left + long / 2, y + 52, long / 2, 22));
                SetWindowLongW(end, GWL_STYLE, GetWindowLongW(end, GWL_STYLE) | SS_RIGHT as i32);
                labels.push(end);
                let edit = edit_box(dlg, id, WS_VISIBLE | ES_AUTOHSCROLL as u32);
                s.place(edit, left + width - 112, y + 22, 112, 31);
                SetWindowTextW(edit, wide(value).as_ptr());
                y += LIMIT_HEIGHT;
                if limit.allocation.is_some() {
                    labels.push(facts::allocation(dlg, s, font, (left, y, width), edit, limit));
                    y += facts::ALLOCATION_HEIGHT;
                }
                edit
            }
            Field::Heading(name) => {
                let header = static_text(dlg, s, fonts.header, name, (left, y, width, 23));
                y += 29;
                controls.push(header);
                continue;
            }
            Field::Row(name, value, editor) => {
                let offset = 310;
                text(labels, name, left, y + 4, offset - 4);
                let x = left + offset;
                let w = width - offset;
                let control = if let Editor::Choice(items) = editor {
                    let combo = child(dlg, w!("COMBOBOX"), id, WS_VISIBLE | WS_VSCROLL | CBS_DROPDOWNLIST as u32, 0);
                    s.place(combo, x, y, w, 230);
                    for item in items {
                        SendMessageW(combo, CB_ADDSTRING, 0, wide(item).as_ptr() as isize);
                    }
                    let index = items.iter().position(|s| s == value).unwrap_or_default();
                    SendMessageW(combo, CB_SETCURSEL, index, 0);
                    combo
                } else {
                    let style = ES_AUTOHSCROLL | if matches!(editor, Editor::Password) { ES_PASSWORD } else { 0 };
                    let edit = edit_box(dlg, id, WS_VISIBLE | style as u32);
                    s.place(edit, x, y, w, 29);
                    SetWindowTextW(edit, wide(value).as_ptr());
                    edit
                };
                y += 37;
                control
            }
            Field::Text(name, _) | Field::IndexId(name, _) | Field::Secret(name) => {
                if Field::is_search(fields) {
                    labels.push(static_text(dlg, s, fonts.header, name, (left, y, width, 22)));
                } else {
                    label(labels, name, y);
                }
                let style = ES_AUTOHSCROLL | if matches!(field, Field::Secret(_)) { ES_PASSWORD } else { 0 };
                let edit = edit_box(dlg, id, WS_VISIBLE | style as u32);
                if let Field::Text(_, value) | Field::IndexId(_, value) = field {
                    SetWindowTextW(edit, wide(value).as_ptr());
                    if Field::is_search(fields) {
                        SendMessageW(edit, EM_SETCUEBANNER, 1, wide(crate::filters::KEYWORDS_HINT).as_ptr() as isize);
                    }
                }
                s.place(edit, left, y + 23, width, 31);
                if let Field::IndexId(_, value) = field {
                    let hint = crate::controller::follow_warning(value);
                    let warning = static_text(dlg, s, fonts.compact, hint, (left, y + 57, width, 32));
                    SetWindowLongPtrW(warning, GWLP_ID, FOLLOW_WARNING as isize);
                    SetWindowSubclass(edit, Some(follow_edit), 0, 0);
                }
                y += field_height(field);
                edit
            }
        };
        let editable = matches!(
            field,
            Field::Text(..) | Field::IndexId(..) | Field::Secret(_) | Field::Folder { .. } | Field::Limit(..)
        );
        set_font(control, if editable { fonts.input } else { font });
        controls.push(control);
    }
    controls
}

/// Run the form until a button is pressed.
unsafe fn wait_form(dlg: HWND, fields: &[Field], news: Option<&AtomicBool>) -> isize {
    SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
    let mut msg = MSG::default();
    while GetWindowLongPtrW(dlg, GWLP_USERDATA) == 0 {
        // A timer of the window keeps this loop going.
        if news.is_some_and(|n| n.swap(false, Ordering::AcqRel)) {
            return NEWS;
        }
        if GetMessageW(&mut msg, null_mut(), 0, 0) <= 0 {
            PostQuitMessage(0);
            return IDCANCEL as isize;
        }
        if msg.message == WM_KEYDOWN && msg.wParam == VK_RETURN as usize && rows::accept_field(msg.hwnd) {
            continue;
        }
        if msg.message == WM_KEYDOWN
            && msg.wParam == VK_RETURN as usize
            && SendMessageW(msg.hwnd, CB_GETDROPPEDSTATE, 0, 0) == 0
            && SendMessageW(GetParent(msg.hwnd), CB_GETDROPPEDSTATE, 0, 0) == 0
        {
            let focused = GetDlgCtrlID(msg.hwnd);
            if matches!(focused, FOLDER_BROWSE | FOLDER_RESET) || matches!(focused as usize, rows::ADD | rows::REMOVE) {
                SendMessageW(msg.hwnd, BM_CLICK, 0, 0);
            } else if GetParent(msg.hwnd) != dlg && !GetDlgItem(GetParent(msg.hwnd), history::LINES as i32).is_null() {
                if focused as usize == history::LINES
                    || SendMessageW(msg.hwnd, WM_GETDLGCODE, 0, 0) & DLGC_BUTTON as isize != 0
                {
                    SendMessageW(GetParent(msg.hwnd), history::ACTIVATE, 0, 0);
                }
            } else {
                let id = if focused == IDCANCEL || focused >= FORM_BUTTON as i32 { focused } else { IDOK };
                SetWindowLongPtrW(dlg, GWLP_USERDATA, id as isize);
            }
        } else if msg.message == WM_KEYDOWN && msg.wParam == VK_A as usize && GetKeyState(VK_CONTROL as i32) < 0 {
            SendMessageW(msg.hwnd, EM_SETSEL, 0, -1);
        } else if IsDialogMessageW(dlg, &msg) == 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let command = GetWindowLongPtrW(dlg, GWLP_USERDATA) as i32;
        if matches!(command, FOLDER_BROWSE | FOLDER_RESET) {
            SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
            let edit = GetDlgItem(dlg, FOLDER_EDIT);
            let replacement = if command == FOLDER_RESET {
                fields.iter().find_map(|field| match field {
                    Field::Folder { default, .. } => Some(default.to_string()),
                    _ => None,
                })
            } else {
                match shell::choose_folder(dlg, &text(edit)) {
                    Ok(path) => path,
                    Err(error) => {
                        alert(dlg, "Choose folder", &error.to_string(), TD_ERROR_ICON);
                        None
                    }
                }
            };
            if let Some(path) = replacement {
                SetWindowTextW(edit, wide(&path).as_ptr());
                SetFocus(edit);
                SendMessageW(edit, EM_SETSEL, 0, -1);
            }
        }
    }
    GetWindowLongPtrW(dlg, GWLP_USERDATA)
}

unsafe fn read_fields(controls: &[HWND], fields: &[Field], chosen: isize) -> Vec<String> {
    controls
        .iter()
        .zip(fields)
        .map(|(&hwnd, field)| match field {
            Field::Copyable(..) => {
                if chosen == GetDlgCtrlID(hwnd) as isize {
                    Field::COPY.to_owned()
                } else {
                    String::new()
                }
            }
            Field::Buttons(names) => chosen
                .checked_sub(GetDlgCtrlID(hwnd) as isize)
                .and_then(|i| names.get(usize::try_from(i).ok()?))
                .copied()
                .unwrap_or_default()
                .to_owned(),
            Field::List(..) => selected_in(hwnd).map(|i| i.to_string()).unwrap_or_default(),
            Field::Checks(_, _, checks) => (0..checks.len())
                .map(|row| SendMessageW(hwnd, LVM_GETITEMSTATE, row, LVIS_STATEIMAGEMASK as isize) >> 12 == 2)
                .map(|checked| if checked { '1' } else { '0' })
                .collect(),
            Field::Table(..) => rows::read_table(hwnd),
            Field::Heading(_)
            | Field::Read(_)
            | Field::Path(..)
            | Field::History(_)
            | Field::Meter(..)
            | Field::Facts(_) => String::new(),
            Field::Check(..) | Field::Toggle(..) => (SendMessageW(hwnd, BM_GETCHECK, 0, 0) == 1).to_string(),
            Field::Row(_, _, Editor::Choice(options)) | Field::Choice(_, options) => {
                options.get(SendMessageW(hwnd, CB_GETCURSEL, 0, 0) as usize).cloned().unwrap_or_default()
            }
            _ => text(hwnd),
        })
        .collect()
}

impl Win {
    /// The window that a dialog belongs to.
    unsafe fn owner(&self) -> HWND {
        if self.dialog.get().is_null() {
            shell::restore(self.hwnd);
            self.hwnd
        } else {
            self.dialog.get()
        }
    }

    unsafe fn settings_window(&self, pages: &mut dyn Pages, mut section: usize) -> bool {
        let (s, fonts) = (self.scale.get(), self.fonts.borrow().form());
        let font = fonts.normal;
        let ((width, height), foot) = (pages.size(), 58);
        let owner = self.owner();
        let dlg = open_form(owner, s, pages.title(), width, height);
        if dlg.is_null() {
            return false;
        }
        let parent = self.dialog.replace(dlg);
        let single = pages.names().len() == 1;
        let tabs = pages.tabs();
        let mut style = LBS_NOTIFY | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS | LBS_NOINTEGRALHEIGHT;
        if tabs {
            style |= LBS_MULTICOLUMN;
        }
        let menu = child(dlg, w!("LISTBOX"), MENU, style as u32 | if single { 0 } else { WS_VISIBLE }, 0);
        SetWindowSubclass(menu, Some(menu_proc), MENU, 0);
        set_font(menu, font);
        SendMessageW(menu, LB_SETITEMHEIGHT, 0, s.px(if tabs { STRIP_HEIGHT } else { NAV_HEIGHT }) as isize);
        for name in pages.names() {
            SendMessageW(menu, LB_ADDSTRING, 0, wide(name).as_ptr() as isize);
        }
        SendMessageW(menu, LB_SETCURSEL, section, 0);
        if tabs {
            // Whole columns, so that the list has no reason to scroll.
            let each = s.px(width) / pages.names().len() as i32;
            SendMessageW(menu, LB_SETCOLUMNWIDTH, each as usize, 0);
            s.place(menu, 0, 0, width, STRIP_HEIGHT);
        } else {
            s.place(menu, 0, 0, MENU_WIDTH, height - foot);
        }
        let buttons: &[_] = if pages.saves() {
            &[(IDCANCEL, "Cancel", width - 236), (IDOK, pages.ok(), width - 125)]
        } else {
            &[(IDCANCEL, "Close", width - 125)]
        };
        for &(id, caption, x) in buttons {
            let b =
                button(dlg, id as usize, caption, WS_VISIBLE | if id == IDOK { BS_DEFPUSHBUTTON as u32 } else { 0 });
            set_font(b, font);
            s.place(b, x, height - 45, 105, 32);
        }
        if let Some(name) = pages.aside() {
            let b = button(dlg, ASIDE, name, WS_VISIBLE);
            set_font(b, font);
            s.place(b, 20, height - 45, 140, 32);
        }
        let news = pages.news();
        if news.is_some() {
            SetTimer(dlg, NEWS as usize, 50, None);
        }
        EnableWindow(owner, 0);
        let margin = pages.margin();
        let (left, top) = if single {
            (margin, margin)
        } else if tabs {
            (20, STRIP_HEIGHT + 18)
        } else {
            (MENU_WIDTH + margin, margin)
        };
        let inner = width - left - if tabs { 20 } else { margin };
        let mut shown = false;
        let saved = loop {
            let mut labels = vec![];
            let fields = pages.fields(section);
            if shown {
                SendMessageW(dlg, WM_SETREDRAW, 0, 0);
            }
            let controls = add_fields(dlg, s, fonts, &fields, (left, top, inner), &mut labels);
            let hint = pages.hint(section);
            if !hint.is_empty() {
                let bottom = height - foot - 2;
                let used = top + fields.iter().map(field_height).sum::<i32>();
                let available = (bottom - used).max(22);
                let (view, message) = form_hint(dlg, s, font, hint, inner, available);
                s.place(view, left, bottom - message.max(38.min(available)), inner, message);
                labels.push(view);
            }
            if shown {
                SendMessageW(dlg, WM_SETREDRAW, 1, 0);
                let flags = RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW;
                RedrawWindow(dlg, null(), null_mut(), flags);
            } else {
                ShowWindow(dlg, SW_SHOW);
            }
            if GetFocus() != menu {
                let first = controls.iter().find(|&&c| GetWindowLongW(c, GWL_STYLE) as u32 & WS_TABSTOP != 0);
                SetFocus(first.copied().unwrap_or(menu));
            }
            shown = true;
            drop(fields);
            let chosen = loop {
                match wait_form(dlg, &pages.fields(section), news.as_deref()) {
                    NEWS => pages.update(),
                    TOLD => {
                        let focus = GetFocus();
                        if let Some(told) = history::take(controls[0]) {
                            pages.told(self, told);
                        }
                        SetFocus(focus);
                    }
                    chosen => break chosen,
                }
                if let [Field::History(view)] = &pages.fields(section)[..] {
                    history::set(controls[0], view);
                }
            };
            if chosen == IDCANCEL as isize {
                break false;
            }
            let fields = pages.fields(section);
            let values = read_fields(&controls, &fields, chosen);
            let button = fields.iter().zip(&values).find_map(|(field, value)| field.pressed(value));
            let aside = pages.aside().filter(|_| chosen == ASIDE as isize).map(str::to_owned);
            let button = button.or(aside);
            drop(fields);
            pages.keep(section, values);
            if let Some(button) = button {
                pages.press(self, section, &button);
                if pages.done() {
                    break false;
                }
            } else if chosen == IDOK as isize {
                match pages.check(self) {
                    Ok(()) => break true,
                    Err(other) => section = other,
                }
                SendMessageW(menu, LB_SETCURSEL, section, 0);
            } else {
                section = SendMessageW(menu, LB_GETCURSEL, 0, 0).max(0) as usize;
            }
            // The new controls replace these in one repaint.
            SendMessageW(dlg, WM_SETREDRAW, 0, 0);
            let old = [&controls[..], &labels[..]].concat();
            let mut next = FORM_BUTTON as i32;
            loop {
                let extra = GetDlgItem(dlg, next);
                if extra.is_null() {
                    break;
                }
                DestroyWindow(extra);
                next += 1;
            }
            old.into_iter().filter(|h| IsWindow(*h) != 0).for_each(|h| {
                DestroyWindow(h);
            });
            SendMessageW(dlg, WM_SETREDRAW, 1, 0);
        };
        self.dialog.set(parent);
        EnableWindow(owner, 1);
        DestroyWindow(dlg);
        SetForegroundWindow(owner);
        saved
    }
}

/// Keep a window off the screen while it paints as usual.
unsafe fn cloak(hwnd: HWND, on: bool) {
    let on = i32::from(on);
    DwmSetWindowAttribute(hwnd, DWMWA_CLOAK as u32, (&on as *const i32).cast(), size_of::<i32>() as u32);
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        APP.with(|app| {
            if let Some(ui) = app.get() {
                ui.tray.remove();
                ui.preview.end();
            }
        });
        PostQuitMessage(0);
        return 0;
    }
    if msg == WM_GETMINMAXINFO {
        let scale = Scale(GetDpiForWindow(hwnd) as i32);
        (*(l as *mut MINMAXINFO)).ptMinTrackSize = POINT { x: scale.px(960), y: scale.px(565) };
        return 0;
    }
    APP.with(|app| {
        let Some(ui) = app.get() else {
            return DefWindowProcW(hwnd, msg, w, l);
        };
        match msg {
            WM_CLOSE => {
                if IsWindowEnabled(hwnd) != 0 && !ui.tray.hide() {
                    ui.bus.send(Event::Quit);
                }
            }
            // A video must not go on in the tray.
            WM_SHOWWINDOW if w == 0 && l == 0 => {
                ui.preview.rest();
                return DefWindowProcW(hwnd, msg, w, l);
            }
            WM_ENDSESSION if w != 0 => ui.tray.remove(),
            shell::CALLBACK => ui.tray_callback(w, l),
            WM_COPYDATA => {
                let Some(link) = shell::handed_over(l) else { return 0 };
                ui.bus.send(Event::Open(link));
                return 1;
            }
            m if m != 0 && m == ui.tray.taskbar_created => {
                ui.tray.install();
            }
            WM_CONTEXTMENU if w as HWND == ui.table => ui.row_menu(l),
            WM_CONTEXTMENU if w as HWND == hwnd && ui.view.borrow().show_empty_state() => {
                let point = POINT { x: l as i16 as i32, y: (l >> 16) as i16 as i32 };
                let mut pos = point;
                ScreenToClient(hwnd, &mut pos);
                let (width, height) = ui.client();
                let s = ui.scale.get();
                let left = ui.side() + MARGIN;
                let top = if ui.view.borrow().search { 89 } else { 58 };
                let area = s.rect(left, top, width - left - GUTTER, height - top - FOOT);
                if PtInRect(&area, pos) != 0 {
                    ui.columns_menu(point);
                }
            }
            WM_CONTEXTMENU if w as HWND == ui.nav => ui.nav_menu(l),
            WM_CONTEXTMENU if w as HWND == ui.pane.tree => ui.tree_menu(l),
            WM_CONTEXTMENU if w as HWND == ui.pane.fields => ui.field_menu(l),
            WM_CONTEXTMENU if w as HWND == ui.pane.peers => ui.peer_menu(l),
            WM_SETCURSOR
                if (l & 0xffff) as u32 == HTCLIENT
                    && w as HWND == hwnd
                    && (ui.over_side(None) || ui.preview.over_edge(ui.window().0, None)) =>
            {
                SetCursor(LoadCursorW(null_mut(), IDC_SIZEWE));
                return 1;
            }
            WM_LBUTTONDOWN if ui.over_side(Some(l as i16 as i32)) => ui.grab_side(l as i16 as i32),
            WM_MOUSEMOVE if GetCapture() == hwnd && ui.side_grab.get().is_some() => {
                ui.drag_side(l as i16 as i32, ui.side_grab.get().unwrap());
            }
            WM_LBUTTONDOWN if ui.preview.over_edge(ui.window().0, Some(l as i16 as i32)) => {
                ui.preview.grab(ui.window().0, l as i16 as i32);
            }
            WM_MOUSEMOVE if GetCapture() == hwnd && ui.preview.is_grabbed() => ui.drag_preview(l as i16 as i32),
            WM_MOVE => ui.preview.moved(),
            // Also when something else takes the pointer.
            WM_CAPTURECHANGED => ui.drop_side(),
            WM_SETCURSOR if (l & 0xffff) as u32 == HTCLIENT && w as HWND == hwnd && ui.over_divider(None) => {
                SetCursor(LoadCursorW(null_mut(), IDC_SIZENS));
                return 1;
            }
            WM_LBUTTONDOWN if ui.over_divider(Some((l >> 16) as i16 as i32)) => {
                ui.grab_divider((l >> 16) as i16 as i32);
            }
            WM_MOUSEMOVE if GetCapture() == hwnd => ui.drag_divider((l >> 16) as i16 as i32),
            WM_LBUTTONUP if GetCapture() == hwnd => {
                if ui.preview.is_grabbed() {
                    ui.drag_preview(l as i16 as i32);
                }
                ReleaseCapture();
            }
            WM_SIZE if w != SIZE_MINIMIZED as usize => ui.layout(true),
            WM_WINDOWPOSCHANGING => {
                ui.appearing(&*(l as *const WINDOWPOS));
                return DefWindowProcW(hwnd, msg, w, l);
            }
            WM_WINDOWPOSCHANGED => {
                // This sends WM_SIZE, which arranges the page.
                let result = DefWindowProcW(hwnd, msg, w, l);
                ui.appeared();
                return result;
            }
            WM_DPICHANGED => {
                let s = Scale((w & 0xffff) as i32);
                ui.scale.set(s);
                let old = ui.fonts.replace(Fonts::new(s));
                ui.apply_fonts();
                drop(old);
                let catalog = ui.view.borrow().catalog.clone();
                if let Some(catalog) = catalog {
                    ui.remake_form(&catalog);
                }
                for icon in ui.kinds.replace(kind_icons(s)) {
                    DestroyIcon(icon);
                }
                ui.pane.close_theme();
                let r = *(l as *const RECT);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            WM_PAINT => ui.paint(),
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
            WM_THEMECHANGED => ui.pane.close_theme(),
            WM_DRAWITEM if w == NAV => {
                let item = &*(l as *const DRAWITEMSTRUCT);
                buffered(item.hDC, &item.rcItem, |dc| ui.draw_nav(dc, item));
                return 1;
            }
            WM_CTLCOLORLISTBOX if l as HWND == ui.nav => {
                SetDCBrushColor(w as HDC, LIGHT);
                return GetStockObject(DC_BRUSH) as isize;
            }
            WM_ENABLE => {
                if w == 0 && ui.view.borrow().is_transfers() {
                    SetTimer(hwnd, TRANSFER_TIMER, 150, None);
                } else {
                    KillTimer(hwnd, TRANSFER_TIMER);
                }
                return DefWindowProcW(hwnd, msg, w, l);
            }
            WM_TIMER if w == TRANSFER_TIMER && IsWindowEnabled(hwnd) == 0 => ui.paint_modal_transfers(),
            WM_TIMER if w == PREVIEW_TIMER => ui.resize_preview(),
            WM_TIMER if w == PEER_TIMER => ui.bus.send(Event::Tick),
            WM_TIMER if w == LOADING_TIMER => ui.loading_frame(),
            WM_TIMER if w == OPEN_TIMER => ui.open(),
            WM_TIMER if w == SHIELD_TIMER => ui.shield_frame(),
            WM_TIMER if w == SEARCH_TIMER => {
                KillTimer(hwnd, SEARCH_TIMER);
                ui.bus.send(Event::Search(text(ui.search)));
            }
            WM_TIMER if w == FILTER_TIMER => {
                KillTimer(hwnd, FILTER_TIMER);
                ui.filter_tree();
            }
            WM_ACTIVATE if w & 0xffff == WA_INACTIVE as usize => {
                ui.focus.set(GetFocus());
                return DefWindowProcW(hwnd, msg, w, l);
            }
            WM_SETFOCUS => {
                // Return to the control that had the keyboard.
                let last = ui.focus.get();
                if IsChild(hwnd, last) != 0 && IsWindowVisible(last) != 0 && IsWindowEnabled(last) != 0 {
                    SetFocus(last);
                }
            }
            WM_COMMAND if w == SUBMIT => ui.submit(),
            WM_COMMAND => ui.command(w & 0xffff, (w >> 16) as u32),
            WM_NOTIFY => return ui.notify(l),
            WAKE => {
                if let Some(show) = ui.arrivals.get() {
                    show(ui);
                }
            }
            _ => return DefWindowProcW(hwnd, msg, w, l),
        }
        0
    })
}

pub fn run() {
    unsafe {
        SetCurrentProcessExplicitAppUserModelID(wide(nova_core::APP_ID).as_ptr());
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_TAB_CLASSES | ICC_STANDARD_CLASSES | ICC_BAR_CLASSES,
        });
        let instance = GetModuleHandleW(null());
        use std::hash::{DefaultHasher, Hash, Hasher};
        let dir = match nova_core::data_dir() {
            Ok(dir) => dir,
            Err(e) => {
                alert(null_mut(), "Could not start Nova", &e, TD_ERROR_ICON);
                return;
            }
        };
        let mut profile = DefaultHasher::new();
        std::path::absolute(&dir).as_ref().unwrap_or(&dir).to_string_lossy().to_lowercase().hash(&mut profile);
        let class_name = wide(&format!("NovaDesktop-{:016x}", profile.finish()));
        let link = crate::system::link();
        let background = crate::system::in_background();
        let existing = FindWindowW(class_name.as_ptr(), null());
        if !existing.is_null() {
            if !background {
                shell::restore(existing);
            }
            if let Some(link) = link {
                shell::hand_over(existing, &link);
            }
            return;
        }
        let mut large = null_mut();
        let mut small = null_mut();
        LoadIconMetric(instance, 1 as PCWSTR, LIM_LARGE, &mut large);
        LoadIconMetric(instance, 1 as PCWSTR, LIM_SMALL, &mut small);
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            hIcon: large,
            hIconSm: small,
            hInstance: instance,
            lpszClassName: class_name.as_ptr(),
            lpfnWndProc: Some(window_proc),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..Default::default()
        };
        let form = WNDCLASSEXW {
            lpszClassName: w!("NovaForm"),
            lpfnWndProc: Some(dialog_proc),
            hbrBackground: GetStockObject(WHITE_BRUSH) as HBRUSH,
            ..class
        };
        RegisterClassExW(&class);
        RegisterClassExW(&form);
        let s = Scale(GetDpiForSystem() as i32);
        let hwnd = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            class.lpszClassName,
            w!("Nova"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            s.px(1140),
            s.px(740),
            null_mut(),
            shell::menu_bar(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            alert(null_mut(), "Nova", "Could not create the main window.", TD_ERROR_ICON);
            return;
        }
        let (tx, rx) = mpsc::channel();
        let handle = hwnd as usize;
        let bus = Bus(Arc::new(move |event| {
            if tx.send(event).is_ok() {
                PostMessageW(handle as HWND, WAKE, 0, 0);
            }
        }));
        let paint_ready = BufferedPaintInit() >= 0;
        APP.with(|app| {
            let ui = app.get_or_init(|| Win::new(hwnd, bus.clone(), small));
            ui.side.set(crate::layout::load(&dir));
            ui.preview.keep(dir.clone());
            let _ = ui.profile.set(dir.clone());
            let opens_link = link.is_some();
            if let Some(link) = link {
                bus.send(Event::Open(link));
            }
            let controller = match Controller::start(bus, dir) {
                Ok(c) => Rc::new(RefCell::new(c)),
                Err(e) => {
                    ui.alert("Could not start Nova", &e);
                    return;
                }
            };
            let inbox = ui.inbox.get_or_init(|| Inbox::new(rx));
            let weak = Rc::downgrade(&controller);
            _ = ui.arrivals.set(Box::new(move |ui| {
                let Some(controller) = weak.upgrade() else { return };
                // It is busy while a dialog is open.
                let Ok(mut controller) = controller.try_borrow_mut() else { return };
                let rows = ui.inbox.get().unwrap().rows();
                if !rows.is_empty() {
                    rows.into_iter().for_each(|event| controller.handle(event, ui));
                    ui.flush();
                }
            }));
            SetTimer(hwnd, PEER_TIMER, 2000, None);
            ui.layout(true);
            if !background {
                ui.opening.set(true);
                // A link can open a dialog, which needs its window.
                if opens_link || SetTimer(hwnd, OPEN_TIMER, OPENING, None) == 0 {
                    ui.open();
                }
            }
            // This brings up the window if there is no tray.
            ui.tray.install();
            crate::system::register();
            let painted = Cell::new(Instant::now());
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                if !ui.shortcut(&msg)
                    && !(msg.message == WM_KEYDOWN
                        && msg.wParam == VK_TAB as usize
                        && IsDialogMessageW(hwnd, &msg) != 0)
                {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                // Only rows that arrived are handled in window_proc. Modal dialogs can reenter it.
                if !ui.run_events(inbox, &painted, |event| controller.borrow_mut().handle(event, ui)) {
                    return;
                }
                if ui.opening.get() && ui.view.borrow().catalog.is_some() {
                    ui.open();
                }
            }
        });
        if paint_ready {
            BufferedPaintUnInit();
        }
        UnregisterClassW(form.lpszClassName, instance);
        UnregisterClassW(class.lpszClassName, instance);
        DestroyIcon(small);
        DestroyIcon(large);
    }
}

/// Tests share one process, so this may find the class registered already.
#[cfg(test)]
unsafe fn register_form() {
    RegisterClassExW(&WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        hInstance: GetModuleHandleW(null()),
        lpszClassName: w!("NovaForm"),
        lpfnWndProc: Some(dialog_proc),
        hbrBackground: GetStockObject(WHITE_BRUSH) as HBRUSH,
        ..Default::default()
    });
}

#[cfg(test)]
fn sample(count: usize) -> Rows {
    let cells = ["Name", "Index", "12 B", "Nova", "40%"].map(String::from);
    vec![Row { cells, ..Default::default() }; count].into()
}

#[cfg(test)]
unsafe fn offscreen_window() -> Win {
    InitCommonControlsEx(&INITCOMMONCONTROLSEX {
        dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_LISTVIEW_CLASSES | ICC_TAB_CLASSES | ICC_STANDARD_CLASSES | ICC_BAR_CLASSES,
    });
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        w!("STATIC"),
        w!(""),
        WS_POPUP | WS_CLIPCHILDREN,
        -20000,
        -20000,
        1100,
        700,
        null_mut(),
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    assert!(!hwnd.is_null());
    let ui = Win::new(hwnd, Bus(Arc::new(|_| {})), null_mut());
    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    ui
}

#[test]
fn table_frame_follows_the_visible_list_and_clears_on_empty_pages() {
    unsafe {
        let ui = offscreen_window();
        let target = GetDC(ui.hwnd);
        let dc = CreateCompatibleDC(target);
        let mut page = RECT::default();
        GetClientRect(ui.hwnd, &mut page);
        let bitmap = CreateCompatibleBitmap(target, page.right, page.bottom);
        let old = SelectObject(dc, bitmap);
        for (search, count) in [(true, 1), (false, 100)] {
            {
                let mut v = ui.view.borrow_mut();
                v.search = search;
                v.rows = sample(count).into();
            }
            SendMessageW(ui.table, LVM_SETITEMCOUNT, count, 0);
            ui.layout(true);
            ui.draw_page(dc, page);
            let r = ui.child_bounds(ui.table);
            let x = (r.left + r.right) / 2;
            let y = (r.top + r.bottom) / 2;
            for (px, py) in [(r.left - 1, y), (r.right, y), (x, r.top - 1), (x, r.bottom)] {
                assert_eq!(GetPixel(dc, px, py), TABLE_BORDER);
            }
            assert_eq!(GetPixel(dc, r.left - 2, y), PAGE_BG);
            assert_ne!(GetPixel(dc, x, r.bottom + 1), PAGE_BG);

            ui.view.borrow_mut().rows.take();
            ui.layout(false);
            ui.draw_page(dc, page);
            assert_eq!(GetPixel(dc, x, r.bottom), PAGE_BG);
            assert_eq!(GetPixel(dc, x, r.bottom + 1), PAGE_BG);
        }
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(ui.hwnd, target);
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn a_long_list_shows_the_rows_that_it_is_scrolled_to() {
    unsafe extern "system" fn forward(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, data: usize) -> LRESULT {
        if msg == WM_NOTIFY {
            return (*(data as *const Win)).notify(l);
        }
        DefSubclassProc(h, msg, w, l)
    }
    const COUNT: usize = 5000;
    let dir = tempfile::tempdir().unwrap();
    let node = Arc::new(nova_core::Nova::open(dir.path()).unwrap());
    let id = node.create_index("Files").unwrap().id;
    let file = dir.path().join("sample.txt");
    std::fs::write(&file, "sample").unwrap();
    node.add_files(&id, &vec![file; COUNT], &Default::default()).unwrap();
    let location = Location { page: Page::Index(id), ..Default::default() };
    let mut screen = Screen::load(&node, location.clone(), None).unwrap();
    unsafe {
        let mut ui = offscreen_window();
        let (tx, events) = std::sync::mpsc::channel();
        ui.bus = Bus(Arc::new(move |event| _ = tx.send(event)));
        assert_ne!(SetWindowSubclass(ui.hwnd, Some(forward), 1, &ui as *const _ as usize), 0);
        ui.layout(true);
        ui.draw(&screen);
        UpdateWindow(ui.table);
        let count = || SendMessageW(ui.table, LVM_GETITEMCOUNT, 0, 0) as usize;
        assert_eq!(count(), 200);
        select_in(ui.table, Some(7));

        // The rest arrives without moving anything.
        screen.rows = Screen::list(&node, &location, &screen.catalog, 0, &|| false, &ProgressOrder::default())
            .unwrap()
            .unwrap()
            .rows;
        screen.more = false;
        ui.draw(&screen);
        assert_eq!((count(), ui.selected(), ui.in_view().start), (COUNT, Some(7), 0));
        let shown = |i: usize| ui.view.borrow().row(Some(i)).map(|row| row.file.as_ref().unwrap().file.id);
        // Hand over what was read, as the controller does.
        let settle = |screen: &mut Screen| {
            while let Ok(event) = events.recv_timeout(Duration::from_millis(100)) {
                if let Event::Rows(_) = event {
                    screen.rows.adopt(ui.selected());
                    ui.rows(&screen.rows);
                }
            }
            UpdateWindow(ui.table);
        };
        let first = shown(0).unwrap();
        for at in [COUNT - 1, 2500, 40, 4000, 0] {
            SendMessageW(ui.table, LVM_ENSUREVISIBLE, at, 0);
            UpdateWindow(ui.table);
            settle(&mut screen);
            let seen = ui.in_view();
            assert!(seen.contains(&at));
            let ids: Vec<_> =
                seen.clone().take_while(|i| *i < COUNT).map(|i| shown(i).expect("a row in view")).collect();
            assert!(ids.windows(2).all(|w| w[0] != w[1]) && !ui.blank.get());
            assert_eq!(ui.selected(), Some(7));
        }
        assert_eq!(shown(0), Some(first));
        // The keyboard reaches the end, and the row there can be used.
        SendMessageW(ui.table, WM_KEYDOWN, VK_END as usize, 0);
        UpdateWindow(ui.table);
        settle(&mut screen);
        assert_eq!(ui.selected(), Some(COUNT - 1));
        // Download is in the header once a row is selected.
        assert_eq!(ui.view.borrow().tools.first(), Some(&Action::Download));
        assert!(IsWindowEnabled(ui.tools[0]) != 0);
        ui.select(None);
        assert!(ui.selection_current(None));
        assert!(IsWindowEnabled(ui.tools[0]) == 0 && IsWindowEnabled(ui.tools[1]) != 0);
        DestroyWindow(ui.hwnd);
    }
}

/// Windows runs a loop of its own while the button is down.
#[test]
fn a_scrollbar_shows_the_rows_that_it_is_dragged_to() {
    use std::sync::atomic::Ordering;
    const COUNT: usize = 2500;
    unsafe extern "system" fn forward(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, data: usize) -> LRESULT {
        let ui = &*(data as *const Win);
        match msg {
            WM_NOTIFY => return ui.notify(l),
            WAKE => ui.arrivals.get().unwrap()(ui),
            _ => (),
        }
        DefSubclassProc(h, msg, w, l)
    }
    #[derive(Default)]
    struct Drag {
        ui: Cell<*const Win>,
        /// Whether this test took the timer message, and not the loop of Windows.
        ours: Cell<bool>,
        ticks: Cell<usize>,
        /// How often the button was down.
        held: Cell<usize>,
        /// The stops that the mouse was moved to. Once each, as moving paints too.
        asked: Cell<usize>,
        /// Places where all rows were there with the button down, and how often some of them came late.
        seen: RefCell<Vec<usize>>,
        late: Cell<usize>,
        done: Cell<bool>,
    }
    thread_local! { static DRAG: Drag = Drag::default(); }
    /// Whether the rows in view are there.
    unsafe fn whole(ui: &Win) -> bool {
        ui.in_view().all(|i| i >= COUNT || ui.view.borrow().row(Some(i)).is_some())
    }
    /// Press the button on the thumb of the scrollbar.
    unsafe fn press(table: HWND) {
        let mut bar = SCROLLBARINFO { cbSize: size_of::<SCROLLBARINFO>() as u32, ..Default::default() };
        assert_ne!(GetScrollBarInfo(table, OBJID_VSCROLL, &mut bar), 0);
        let (x, y) = (bar.rcScrollBar.left + 5, bar.rcScrollBar.top + (bar.xyThumbTop + bar.xyThumbBottom) / 2);
        // Windows looks whether the button is still down, as far as this thread knows.
        let mut keys = [0; 256];
        keys[VK_LBUTTON as usize] = 0x80;
        SetKeyboardState(keys.as_ptr());
        PostMessageW(table, WM_NCLBUTTONDOWN, HTVSCROLL as usize, (y << 16 | x & 0xffff) as isize);
    }
    const STOPS: [i32; 4] = [70, 210, 20, 140];
    unsafe extern "system" fn step(hwnd: HWND, _: u32, timer: usize, _: u32) {
        DRAG.with(|drag| {
            let ui = &*drag.ui.get();
            let ticks = drag.ticks.replace(drag.ticks.get() + 1);
            let stop = drag.seen.borrow().len();
            if stop == STOPS.len() || ticks > 700 {
                KillTimer(hwnd, timer);
                PostMessageW(ui.table, WM_LBUTTONUP, 0, 0);
                return drag.done.set(true);
            }
            if drag.ours.get() {
                if ticks % 20 == 0 {
                    press(ui.table);
                }
                return;
            }
            drag.held.set(drag.held.get() + 1);
            let top = ui.in_view().start;
            let moved = drag.seen.borrow().last().map_or(top > 200, |last| top.abs_diff(*last) > 200);
            if !moved && drag.asked.replace(stop + 1) <= stop {
                let mut bar = SCROLLBARINFO { cbSize: size_of::<SCROLLBARINFO>() as u32, ..Default::default() };
                GetScrollBarInfo(ui.table, OBJID_VSCROLL, &mut bar);
                let mut at = POINT { x: bar.rcScrollBar.left + 5, y: bar.rcScrollBar.top + 20 + STOPS[stop] };
                ScreenToClient(ui.table, &mut at);
                PostMessageW(ui.table, WM_MOUSEMOVE, 1, (at.y << 16 | at.x & 0xffff) as isize);
            } else if moved && !ui.blank.get() && whole(ui) {
                drag.seen.borrow_mut().push(top);
            }
        });
    }
    let dir = tempfile::tempdir().unwrap();
    let node = Arc::new(nova_core::Nova::open(dir.path()).unwrap());
    let id = node.create_index("Files").unwrap().id;
    let file = dir.path().join("sample.txt");
    std::fs::write(&file, "sample").unwrap();
    node.add_files(&id, &vec![file; COUNT], &Default::default()).unwrap();
    let location = Location { page: Page::Index(id), ..Default::default() };
    let mut screen = Screen::load(&node, location.clone(), None).unwrap();
    screen.rows =
        Screen::list(&node, &location, &screen.catalog, 0, &|| false, &ProgressOrder::default()).unwrap().unwrap().rows;
    screen.more = false;
    unsafe {
        let mut ui = offscreen_window();
        let (tx, events) = mpsc::channel();
        let hwnd = ui.hwnd as usize;
        ui.bus = Bus(Arc::new(move |event| {
            _ = tx.send(event);
            PostMessageW(hwnd as HWND, WAKE, 0, 0);
        }));
        let (inbox, rows) = (Inbox::new(events), RefCell::new(screen.rows.clone()));
        _ = ui.arrivals.set(Box::new(move |ui| {
            for _ in inbox.rows() {
                DRAG.with(|drag| drag.late.set(drag.late.get() + usize::from(!whole(ui))));
                rows.borrow_mut().adopt(ui.selected());
                ui.rows(&rows.borrow());
            }
        }));
        assert_ne!(SetWindowSubclass(ui.hwnd, Some(forward), 1, &ui as *const _ as usize), 0);
        ui.layout(true);
        ui.draw(&screen);
        UpdateWindow(ui.table);
        // Slower than painting waits for.
        crate::rows::PACE.store(300, Ordering::Relaxed);
        DRAG.with(|drag| drag.ui.set(&ui));
        assert_ne!(SetTimer(ui.hwnd, 81, 15, Some(step)), 0);
        let mut msg = MSG::default();
        while !DRAG.with(|drag| drag.done.get()) {
            GetMessageW(&mut msg, null_mut(), 0, 0);
            DRAG.with(|drag| drag.ours.set(msg.message == WM_TIMER));
            DispatchMessageW(&msg);
        }
        crate::rows::PACE.store(0, Ordering::Relaxed);
        SetKeyboardState([0; 256].as_ptr());
        DRAG.with(|drag| {
            assert!(drag.held.get() > 0, "the drag did not begin");
            assert_eq!(drag.seen.borrow().len(), STOPS.len(), "{:?} of {} ticks", drag.seen.borrow(), drag.held.get());
            assert!(drag.late.get() > 0, "the disk was not slow");
        });
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn hover_paints_before_the_next_mouse_message() {
    thread_local! { static PAINT: Cell<Option<isize>> = const { Cell::new(None) }; }
    unsafe extern "system" fn observe(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
        if msg == WM_PAINT {
            PAINT.set(Some(SendMessageW(h, LVM_GETHOTITEM, 0, 0)));
        }
        DefSubclassProc(h, msg, w, l)
    }

    unsafe {
        let ui = offscreen_window();
        let table = ui.table;
        ui.view.borrow_mut().rows = sample(100).into();
        SendMessageW(table, LVM_SETITEMCOUNT, 100, 0);
        ui.layout(true);
        let state = LVITEMW { state: LVIS_SELECTED, stateMask: LVIS_SELECTED, ..Default::default() };
        SendMessageW(table, LVM_SETITEMSTATE, 1, &state as *const _ as isize);
        UpdateWindow(table);
        assert_ne!(SetWindowSubclass(table, Some(observe), 1, 0), 0);
        let sweep = |index: usize| {
            let mut r = RECT::default();
            assert_ne!(SendMessageW(table, LVM_GETITEMRECT, index, &mut r as *mut _ as isize), 0);
            let point = (((r.top + r.bottom) / 2) << 16) as LPARAM | 30;
            SendMessageW(table, WM_MOUSEMOVE, 0, point);
            assert_eq!(PAINT.take(), Some(index as isize));
            SendMessageW(table, WM_MOUSEMOVE, 0, point + 1);
            assert_eq!(PAINT.take(), None);
        };
        for row in [0, 1, 2, 5, 3, 0] {
            sweep(row);
        }
        SendMessageW(table, WM_MOUSELEAVE, 0, 0);
        assert_eq!(PAINT.take(), Some(-1));
        SendMessageW(table, LVM_ENSUREVISIBLE, 99, 0);
        let top = SendMessageW(table, LVM_GETTOPINDEX, 0, 0);
        assert!(top > 0);
        sweep(top as usize + 1);
        assert_eq!(ui.selected(), Some(1));
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn file_list_paints_on_open_and_navigation_without_mouse_input() {
    thread_local! { static PAINTED: Cell<Option<(RECT, RECT)>> = const { Cell::new(None) }; }
    unsafe extern "system" fn observe(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
        if matches!(msg, WM_PRINT | WM_PRINTCLIENT) {
            return 0;
        }
        if msg == WM_PAINT {
            let mut dirty = RECT::default();
            let mut client = RECT::default();
            GetClientRect(h, &mut client);
            if GetUpdateRect(h, &mut dirty, 0) != 0 {
                PAINTED.set(Some((dirty, client)));
            }
        }
        DefSubclassProc(h, msg, w, l)
    }

    let dir = tempfile::tempdir().unwrap();
    let node = Arc::new(nova_core::Nova::open(dir.path()).unwrap());
    let id = node.create_index("Samples").unwrap().id;
    let file = dir.path().join("sample.txt");
    std::fs::write(&file, "test").unwrap();
    node.add_files(&id, &[file], &Default::default()).unwrap();
    let load = |page| Screen::load(&node, Location { page, ..Default::default() }, None).unwrap();
    let mut files = load(Page::Library);
    let index = load(Page::Index(id));
    let empty = load(Page::Transfers);
    unsafe {
        let ui = offscreen_window();
        ui.layout(true);
        UpdateWindow(ui.hwnd);
        assert_ne!(SetWindowSubclass(ui.table, Some(observe), 1, 0), 0);
        let check = |screen: &Screen| {
            PAINTED.set(None);
            ui.draw(screen);
            PAINTED.get().unwrap_or_else(|| panic!("missing list paint on {}", screen.title))
        };
        let full = |screen: &Screen| {
            let (dirty, client) = check(screen);
            assert_ne!(EqualRect(&dirty, &client), 0, "partial list paint on {}", screen.title);
        };
        full(&files);
        full(&index);
        ui.draw(&empty);
        assert_eq!(IsWindowVisible(ui.table), 0);
        full(&files);
        files.rows[0].cells[0] = "updated.txt".into();
        let (dirty, _) = check(&files);
        let mut row = RECT::default();
        SendMessageW(ui.table, LVM_GETITEMRECT, 0, &mut row as *mut _ as isize);
        assert_eq!((dirty.top, dirty.bottom), (row.top, row.bottom), "only the changed row should repaint");
        PAINTED.set(None);
        ui.draw(&files);
        assert!(PAINTED.get().is_none(), "an unchanged list repainted");
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn first_frame_paints_populated_sidebar_without_a_resize() {
    thread_local! { static PAINTED: Cell<isize> = const { Cell::new(0) }; }
    unsafe extern "system" fn observe(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
        if msg == WM_PAINT {
            PAINTED.set(SendMessageW(h, LB_GETCOUNT, 0, 0));
        }
        DefSubclassProc(h, msg, w, l)
    }

    let dir = tempfile::tempdir().unwrap();
    let node = Arc::new(nova_core::Nova::open(dir.path()).unwrap());
    let screen = Screen::load(&node, Location::default(), None).unwrap();
    unsafe {
        let ui = offscreen_window();
        ui.layout(true);
        UpdateWindow(ui.hwnd);
        assert_ne!(SetWindowSubclass(ui.nav, Some(observe), 1, 0), 0);
        ui.draw(&screen);
        DestroyWindow(ui.hwnd);
        assert_eq!(PAINTED.get(), screen.catalog.navigation().len() as isize);
    }
}

#[test]
fn switching_pages_preserves_native_sidebar_items() {
    unsafe {
        let nav = child(HWND_MESSAGE, w!("LISTBOX"), NAV, LBS_HASSTRINGS as u32, 0);
        assert!(!nav.is_null());
        let library = Display {
            pages: vec![(Item::Page(Page::Library), "All files".into()), (Item::Page(Page::Peers), "Peers".into())],
            ..Default::default()
        };
        let mut peers = Display {
            location: Location { page: Page::Peers, ..Default::default() },
            pages: library.pages.clone(),
            ..Default::default()
        };
        sync_nav(nav, &Display::default(), &library);
        // LB_RESETCONTENT would discard this marker.
        SendMessageW(nav, LB_SETITEMDATA, 0, 42);
        SendMessageW(nav, LB_SETCURSEL, 1, 0);
        sync_nav(nav, &library, &peers);
        assert_eq!(SendMessageW(nav, LB_GETCURSEL, 0, 0), 1);
        assert_eq!(SendMessageW(nav, LB_GETITEMDATA, 0, 0), 42);

        sync_nav(nav, &peers, &library);
        assert_eq!(SendMessageW(nav, LB_GETCURSEL, 0, 0), 0);
        assert_eq!(SendMessageW(nav, LB_GETITEMDATA, 0, 0), 42);

        let unlisted = Display {
            location: Location { page: Page::Index("unlisted".into()), ..Default::default() },
            pages: library.pages.clone(),
            ..Default::default()
        };
        sync_nav(nav, &library, &unlisted);
        assert_eq!(SendMessageW(nav, LB_GETCURSEL, 0, 0), -1);
        assert_eq!(SendMessageW(nav, LB_GETITEMDATA, 0, 0), 42);

        peers.pages.insert(1, (Item::Page(Page::Transfers), "Transfers".into()));
        sync_nav(nav, &unlisted, &peers);
        assert_eq!(SendMessageW(nav, LB_GETCOUNT, 0, 0), 3);
        assert_eq!(SendMessageW(nav, LB_GETCURSEL, 0, 0), 2);
        DestroyWindow(nav);
    }
}

#[test]
fn primary_press_activates_native_buttons_once_before_release() {
    unsafe extern "system" fn count_clicks(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
        if msg == WM_COMMAND && (w >> 16) == BN_CLICKED as usize {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, GetWindowLongPtrW(hwnd, GWLP_USERDATA) + 1);
            return 0;
        }
        DefSubclassProc(hwnd, msg, w, l)
    }

    unsafe {
        let parent = child(HWND_MESSAGE, w!("STATIC"), 0, 0, 0);
        assert_ne!(SetWindowSubclass(parent, Some(count_clicks), 1, 0), 0);
        let clicks = || GetWindowLongPtrW(parent, GWLP_USERDATA);
        let mut total = 0;
        for style in [BS_PUSHBUTTON, BS_DEFPUSHBUTTON, BS_AUTOCHECKBOX] {
            let b = button(parent, 10, "Test", WS_VISIBLE | style as u32);
            MoveWindow(b, 0, 0, 96, 28, 0);
            let down = |message| SendMessageW(b, message, MK_LBUTTON as usize, 0x00080008);
            EnableWindow(b, 0);
            down(WM_LBUTTONDOWN);
            EnableWindow(b, 1);
            SendMessageW(b, WM_LBUTTONUP, 0, 0x00080008);
            SendMessageW(b, WM_RBUTTONDOWN, MK_RBUTTON as usize, 0x00080008);
            assert_eq!(clicks(), total);
            for message in [WM_LBUTTONDOWN, WM_LBUTTONDBLCLK] {
                down(message);
                total += 1;
                assert_eq!(clicks(), total);
                if style == BS_AUTOCHECKBOX {
                    assert_eq!(SendMessageW(b, BM_GETCHECK, 0, 0), isize::from(message == WM_LBUTTONDOWN));
                }
                SendMessageW(b, WM_LBUTTONUP, 0, 0x00080008);
                assert_eq!(clicks(), total);
            }
            SendMessageW(b, BM_CLICK, 0, 0);
            total += 1;
            assert_eq!(clicks(), total);
            SendMessageW(b, WM_KEYDOWN, VK_SPACE as usize, 0);
            SendMessageW(b, WM_KEYUP, VK_SPACE as usize, 0);
            total += 1;
            assert_eq!(clicks(), total);
            DestroyWindow(b);
        }
        DestroyWindow(parent);
    }
}

#[test]
fn resize_paints_the_list_at_its_final_size() {
    thread_local! { static PAINTS: RefCell<Vec<(i32, i32)>> = const { RefCell::new(Vec::new()) }; }
    unsafe extern "system" fn observe(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
        if msg == WM_PAINT {
            let mut r = RECT::default();
            GetClientRect(h, &mut r);
            PAINTS.with(|paints| paints.borrow_mut().push((r.right, r.bottom)));
        }
        DefSubclassProc(h, msg, w, l)
    }

    unsafe {
        let ui = offscreen_window();
        ui.view.borrow_mut().rows = sample(100).into();
        SendMessageW(ui.table, LVM_SETITEMCOUNT, 100, 0);
        ui.layout(true);
        UpdateWindow(ui.table);
        assert_ne!(SetWindowSubclass(ui.table, Some(observe), 1, 0), 0);
        for (w, h) in [(1920, 997), (1100, 700)] {
            SetWindowPos(ui.hwnd, null_mut(), 0, 0, w, h, SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE | SWP_NOREDRAW);
            ui.layout(true);
            let mut r = RECT::default();
            GetClientRect(ui.table, &mut r);
            let paints = PAINTS.take();
            assert_eq!(paints, [(r.right, r.bottom)]);
            assert_eq!(GetUpdateRect(ui.table, null_mut(), 0), 0);
        }
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn download_submenu_is_only_offered_for_available_file_actions() {
    use Action::*;
    let options = [(DownloadTo(0), "Maps & photos".into()), (DownloadTo(1), "D:\\Media".into())];
    unsafe {
        let (menu, commands) = row_popup(&[Info, Download, Fields], &options, &[], None);
        let sub = GetSubMenu(menu, 2);
        assert_eq!(GetMenuItemCount(sub), 2);
        for (i, (action, name)) in options.iter().enumerate() {
            assert_eq!(commands[GetMenuItemID(sub, i as i32) as usize - 1], *action);
            let mut text = [0u16; 128];
            let len = GetMenuStringW(sub, i as u32, text.as_mut_ptr(), text.len() as i32, MF_BYPOSITION);
            assert_eq!(String::from_utf16_lossy(&text[..len as usize]), name.replace('&', "&&"));
        }
        assert_eq!(commands[GetMenuItemID(menu, 3) as usize - 1], Fields);
        DestroyMenu(menu);
        let (menu, _) = row_popup(&[Info, Download], &[], &[], None);
        assert_eq!(GetMenuItemCount(menu), 2);
        DestroyMenu(menu);
        let (menu, _) = row_popup(&[Info, Reveal, Cancel], &options, &[], None);
        assert_eq!(GetMenuItemCount(menu), 3);
        DestroyMenu(menu);
        let add = [(AddTo(7), "Mine".into())];
        for (actions, at, count) in [(&[Fields, Remove][..], 1, 4), (&[Download], 1, 2), (&[], 0, 1)] {
            let (menu, commands) = row_popup(actions, &[], &add, None);
            assert_eq!(GetMenuItemCount(menu), count);
            assert_eq!(commands[GetMenuItemID(GetSubMenu(menu, at), 0) as usize - 1], AddTo(7));
            DestroyMenu(menu);
        }
    }
}

#[test]
fn file_icons_stay_below_the_header_and_inside_the_name_column() {
    unsafe {
        let ui = offscreen_window();
        {
            let mut view = ui.view.borrow_mut();
            view.rows = Rows::from(vec![Row { kind: Kind::Folder, ..Default::default() }]).into();
            view.progress = true;
        }
        SendMessageW(ui.table, LVM_SETITEMCOUNT, 1, 0);
        ui.layout(true);
        let target = GetDC(ui.table);
        let dc = CreateCompatibleDC(target);
        let bitmap = CreateCompatibleBitmap(target, 200, 140);
        let old = SelectObject(dc, bitmap);
        let header = SendMessageW(ui.table, LVM_GETHEADER, 0, 0) as HWND;
        let mut band = RECT::default();
        GetClientRect(header, &mut band);
        assert!(band.bottom > 0);
        assert_eq!(row_at(ui.table, POINT { x: 20, y: band.bottom / 2 }), None);
        let marker = rgb(210, 120, 75);
        fill(dc, RECT { right: 200, bottom: 140, ..Default::default() }, marker);
        // A scrolled row can be partly hidden beneath the header.
        let mut draw = NMCUSTOMDRAW {
            dwDrawStage: CDDS_ITEMPREPAINT,
            hdc: dc,
            rc: RECT { top: band.bottom - 12, bottom: band.bottom + 10, left: 0, right: 200 },
            ..Default::default()
        };
        ui.row_draw(&draw);
        let unchanged = |rect: RECT, color| {
            (rect.top..rect.bottom).all(|y| (rect.left..rect.right).all(|x| GetPixel(dc, x, y) == color))
        };
        assert!(unchanged(RECT { right: 120, ..band }, marker), "a row overwrote the header");
        SendMessageW(ui.table, LVM_SETCOLUMNWIDTH, 0, 22);
        draw.rc.top = band.bottom + 12;
        draw.rc.bottom = draw.rc.top + 28;
        ui.row_draw(&draw);
        assert!(
            unchanged(RECT { left: 22, right: 110, ..draw.rc }, rgb(255, 255, 255)),
            "icon leaked into next column"
        );
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(ui.table, target);
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn native_list_paints_both_download_icons_and_reserves_the_blank_slot() {
    unsafe extern "system" fn forward(h: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, data: usize) -> LRESULT {
        if msg == WM_NOTIFY {
            return (*(data as *const Win)).notify(l);
        }
        DefSubclassProc(h, msg, w, l)
    }
    let dir = tempfile::tempdir().unwrap();
    let node = Arc::new(nova_core::Nova::open(dir.path()).unwrap());
    let id = node.create_index("Files").unwrap().id;
    let file = dir.path().join("sample.txt");
    std::fs::write(&file, "sample").unwrap();
    node.add_files(&id, &[file.clone(), file.clone(), file.clone()], &Default::default()).unwrap();
    let mut screen = Screen::load(&node, Location::default(), None).unwrap();
    screen.rows[0].set_download(Some(1), None, "40%");
    screen.rows[1].set_download(None, Some(file), "100%");
    unsafe {
        let ui = offscreen_window();
        assert_ne!(SetWindowSubclass(ui.hwnd, Some(forward), 1, &ui as *const _ as usize), 0);
        ui.layout(true);
        ui.draw(&screen);
        let target = GetDC(ui.table);
        let dc = CreateCompatibleDC(target);
        let mut rect = RECT::default();
        GetClientRect(ui.table, &mut rect);
        let bitmap = CreateCompatibleBitmap(target, rect.right, rect.bottom);
        let old = SelectObject(dc, bitmap);
        SendMessageW(ui.table, WM_PRINTCLIENT, dc as usize, PRF_CLIENT as isize);
        let mut icons = vec![];
        for i in 0..3 {
            let mut r = RECT::default();
            assert_ne!(SendMessageW(ui.table, LVM_GETITEMRECT, i, &mut r as *mut _ as isize), 0);
            let bg = if i == 2 { rgb(255, 255, 255) } else { rgb(221, 246, 232) };
            assert_eq!(GetPixel(dc, rect.right / 2, r.top + 1), bg);
            let mut pixels = Vec::new();
            for x in 0..ui.scale.get().px(26) {
                for y in r.top..r.bottom {
                    if GetPixel(dc, x, y) != bg {
                        pixels.push((x, y - r.top));
                    }
                }
            }
            assert_eq!(pixels.is_empty(), i == 2);
            icons.push(pixels);
        }
        assert_ne!(icons[0], icons[1]);
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(ui.table, target);
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn virtual_list_never_returns_stale_or_incomplete_utf16() {
    unsafe {
        let ui = offscreen_window();
        let cells = ["A🦀", "Index", "12 B", "Nova", ""].map(String::from);
        ui.view.borrow_mut().rows = Rows::from(vec![Row { cells, ..Default::default() }]).into();
        let read = |row, column, capacity| {
            let mut text = [0x5555u16; 8];
            let mut info = NMLVDISPINFOW {
                hdr: NMHDR { hwndFrom: ui.table, code: LVN_GETDISPINFOW, ..Default::default() },
                item: LVITEMW {
                    mask: LVIF_TEXT,
                    iItem: row,
                    iSubItem: column,
                    pszText: text.as_mut_ptr(),
                    cchTextMax: capacity,
                    ..Default::default()
                },
            };
            ui.notify(&mut info as *mut _ as isize);
            text
        };
        assert_eq!(read(1, 0, 8)[0], 0);
        assert_eq!(read(0, -1, 8)[0], 0);
        assert_eq!(read(0, 0, 1)[0], 0);
        assert_eq!(&read(0, 0, 3)[..2], wide("A"));
        assert_eq!(&read(0, 0, 4)[..4], wide("A🦀"));
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn location_dialog_routes_the_second_edit_button_to_preservation() {
    unsafe extern "system" fn click(owner: HWND, _: u32, timer: usize, _: u32) {
        KillTimer(owner, timer);
        let dlg = GetWindow(owner, GW_ENABLEDPOPUP);
        let button = GetDlgItem(dlg, (FORM_BUTTON + 3) as i32);
        if button.is_null() {
            PostMessageW(dlg, WM_CLOSE, 0, 0);
        } else {
            SendMessageW(button, BM_CLICK, 0, 0);
        }
    }
    unsafe {
        let ui = offscreen_window();
        register_form();
        assert_ne!(SetTimer(ui.hwnd, 77, 50, Some(click)), 0);
        let result = ui.form(
            "Locations",
            "Choose a folder",
            &[
                Field::List("Downloads", &crate::controller::Grid::new(&[("Path", 0)], [["Files".into()]]), 0, 96),
                Field::Buttons(&["Add", "Edit"]),
                Field::List(
                    "Preservation",
                    &crate::controller::Grid::new(&[("Path", 0)], [["Disk 1".into()], ["Disk 2".into()]]),
                    1,
                    96,
                ),
                Field::Buttons(&["Add", "Edit"]),
                Field::Path("Config folder", "Profile"),
                Field::Buttons(&["Open config folder"]),
            ],
            "Save",
        );
        DestroyWindow(ui.hwnd);
        assert_eq!(result.unwrap(), ["0", "", "1", "Edit", "", ""]);
    }
}

#[test]
fn a_selected_folder_shows_a_tree_that_follows_the_mouse_and_keyboard() {
    let dir = tempfile::tempdir().unwrap();
    let node = Arc::new(nova_core::Nova::open(dir.path().join("node")).unwrap());
    let id = node.create_index("Files").unwrap().id;
    let album = dir.path().join("Album");
    std::fs::create_dir_all(album.join("Disc 1")).unwrap();
    for name in ["Disc 1/a.txt", "Disc 1/b.txt", "c.txt"] {
        std::fs::write(album.join(name), name).unwrap();
    }
    node.add_files(&id, &[album.join("c.txt"), album], &Default::default()).unwrap();
    let screen = Screen::load(&node, Location { page: Page::Index(id), ..Default::default() }, None).unwrap();
    let detail = |i: usize, tree: bool| {
        let hit = screen.rows[i].file.clone().unwrap();
        let files = if tree {
            let files = node.folder_files(&hit).unwrap();
            let saved = vec![None; files.len()];
            crate::detail::Files::Tree(Box::new(crate::detail::Tree::new("Album".into(), files, saved)))
        } else {
            crate::detail::Files::None
        };
        let mut d = crate::detail::Detail::new(1, tree.then_some(hit), vec![], files);
        d.download = Some(crate::detail::Transfer { chart: None, facts: vec![["Status".into(), "Complete".into()]] });
        Shared::new(d.into())
    };
    let folder = screen.rows.iter().position(|r| r.file.as_ref().unwrap().file.is_folder()).unwrap();
    unsafe {
        let ui = offscreen_window();
        let shows = |h: HWND| IsWindowVisible(h) != 0;
        ui.layout(true);
        ui.draw(&screen);
        assert_eq!((ui.view.borrow().pane, ui.pane.note()), (true, "Nothing selected".into()));
        assert!(!ui.pane.windows().into_iter().any(shows));

        ui.detail(Some(&detail(1 - folder, false)));
        let tabs = SendMessageW(ui.pane.tabs, TCM_GETITEMCOUNT, 0, 0);
        assert_eq!((shows(ui.pane.fields), shows(ui.pane.tree), tabs), (true, false, 1));
        assert_eq!(SendMessageW(ui.pane.fields, LVM_GETITEMCOUNT, 0, 0), 1);

        let album = detail(folder, true);
        ui.detail(Some(&album));
        assert!(shows(ui.pane.tree) && shows(ui.pane.filter) && !shows(ui.pane.fields));
        let names = || {
            let d = album.borrow();
            let tree = d.tree().unwrap();
            ui.pane.rows.borrow().iter().map(|&n| tree.name(n as usize).to_owned()).collect::<Vec<_>>()
        };
        assert_eq!(names(), ["Album", "Disc 1", "c.txt"]);
        let press = |row: usize, x: i32| {
            let mut r = RECT::default();
            assert_ne!(SendMessageW(ui.pane.tree, LVM_GETITEMRECT, row, &mut r as *mut _ as isize), 0);
            ui.tree_press(ui.scale.get().px(x), (r.top + r.bottom) / 2)
        };
        assert!(press(1, 6 + pane::INDENT + 5));
        assert_eq!(names(), ["Album", "Disc 1", "a.txt", "b.txt", "c.txt"]);
        assert_eq!(SendMessageW(ui.pane.tree, LVM_GETITEMCOUNT, 0, 0), 5);
        assert!(press(2, 6 + 2 * pane::INDENT + 22));
        assert!(!press(2, 300), "a press on the name only selects");
        assert_eq!(album.borrow().tree().unwrap().chosen().unwrap(), ["Disc 1/b.txt", "c.txt"]);
        select_in(ui.pane.tree, Some(1));
        assert!(ui.tree_key(VK_SPACE) && ui.tree_key(VK_LEFT));
        assert_eq!(album.borrow().tree().unwrap().chosen(), Some(vec![]));
        assert_eq!(names().len(), 3);

        SetWindowTextW(ui.pane.filter, wide("b.t").as_ptr());
        ui.filter_tree();
        assert_eq!(names(), ["Album", "Disc 1", "b.txt"]);
        ui.show_tab(crate::detail::Tab::Details);
        assert!(shows(ui.pane.fields) && !shows(ui.pane.tree) && !shows(ui.pane.filter));
        ui.show_tab(crate::detail::Tab::Peers);
        let count = || SendMessageW(ui.pane.peers, LVM_GETITEMCOUNT, 0, 0);
        assert!(shows(ui.pane.peers) && !shows(ui.pane.fields) && !shows(ui.pane.tree) && !shows(ui.pane.filter));
        assert_eq!((count(), ui.pane.note()), (0, String::new()));
        let header = SendMessageW(ui.pane.peers, LVM_GETHEADER, 0, 0) as HWND;
        assert_eq!(SendMessageW(header, HDM_GETITEMCOUNT, 0, 0), pane::PEER_COLUMNS.len() as isize);
        let peer = |id: &str| crate::detail::ActivePeer {
            cells: ["10.0.0.2:41000", "Nova", id, "3.0 MiB/s", "0 B/s"].map(String::from),
            copy: id.into(),
        };
        album.borrow_mut().peers = vec![peer("b")];
        ui.refresh_download();
        select_in(ui.pane.peers, Some(0));
        // The selection stays with its peer when others come, and goes when it leaves.
        album.borrow_mut().peers = vec![peer("a"), peer("b")];
        ui.refresh_download();
        assert_eq!((count(), selected_in(ui.pane.peers)), (2, Some(1)));
        album.borrow_mut().peers.pop();
        ui.refresh_download();
        assert_eq!((count(), selected_in(ui.pane.peers)), (1, None));
        album.borrow_mut().peers.clear();
        ui.refresh_download();
        assert_eq!(count(), 0);
        ui.show_tab(crate::detail::Tab::Files);
        assert!(shows(ui.pane.tree) && !shows(ui.pane.peers));

        let before = ui.child_bounds(ui.table);
        let divider = ui.pane.top.get() - 2;
        assert!(ui.over_divider(Some(divider)));
        ui.grab_divider(divider);
        ReleaseCapture();
        ui.drag_divider(divider - ui.scale.get().px(40));
        let after = ui.child_bounds(ui.table);
        assert_eq!((before.top, before.bottom - after.bottom), (after.top, ui.scale.get().px(40)));
        ui.drag_divider(-5000);
        assert!(ui.child_bounds(ui.table).bottom - before.top >= ui.scale.get().px(80));

        // The edge of the sidebar moves the page and both lists.
        let s = ui.scale.get();
        let edge = s.px(ui.side());
        assert!(ui.over_side(Some(edge)) && !ui.over_side(Some(edge + s.px(MARGIN))));
        let (nav, table) = (ui.child_bounds(ui.nav), ui.child_bounds(ui.table));
        ui.drag_side(edge + s.px(22), s.px(2));
        assert_eq!(ui.side(), crate::layout::SIDEBAR + 20);
        assert_eq!(ui.child_bounds(ui.nav).right - nav.right, s.px(20));
        let moved = ui.child_bounds(ui.table);
        assert_eq!((moved.left - table.left, moved.right), (s.px(20), table.right));
        ui.drag_side(-5000, 0);
        assert_eq!(ui.side(), crate::layout::sidebar(0, ui.client().0));
        ui.drag_side(5000, 0);
        assert!(ui.client().0 - ui.side() >= 700);

        ui.detail(None);
        assert!(!ui.pane.windows().into_iter().any(shows));
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn a_bar_fills_to_its_percentage_with_text_on_both_sides() {
    unsafe {
        let target = GetDC(null_mut());
        let dc = CreateCompatibleDC(target);
        let bitmap = CreateCompatibleBitmap(target, 100, ROW_HEIGHT);
        let old = SelectObject(dc, bitmap);
        SetBkMode(dc, TRANSPARENT as i32);
        let s = Scale(96);
        let font = s.font(12, 400);
        let bar = RECT { left: 0, top: 0, right: 100, bottom: ROW_HEIGHT };
        let at = |x| GetPixel(dc, x, ROW_HEIGHT / 2);
        let color = |(r, g, b): (u8, u8, u8)| rgb(r.into(), g.into(), b.into());
        let track = color(graph::TRACK);
        for (percent, state) in [
            (0, None),
            (40, Some(DownloadState::InProgress)),
            (40, Some(DownloadState::Moving)),
            (100, Some(DownloadState::Complete)),
        ] {
            fill(dc, bar, rgb(255, 255, 255));
            draw_bar(dc, s, font, bar, &graph::Bar { percent: Percent::whole(percent), state, ..Default::default() });
            let done = color(graph::bar(Percent::whole(percent), state, 100).1);
            for x in [2, 97] {
                assert_eq!(at(x), if x < i32::from(percent) { done } else { track }, "{percent}% at {x}");
            }
            let inked = (30..70).any(|x| (4..18).any(|y| ![done, track].contains(&GetPixel(dc, x, y))));
            assert!(inked, "{percent}% has no text");
        }
        DeleteObject(font);
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(null_mut(), target);
    }
}

#[test]
fn settings_keep_each_section_and_stay_open_until_valid() {
    #[derive(Default)]
    struct Sample {
        values: [String; 2],
        log: Vec<String>,
    }
    impl Pages for Sample {
        fn names(&self) -> &'static [&'static str] {
            &["First", "Second"]
        }
        fn hint(&self, _: usize) -> &str {
            ""
        }
        fn fields(&self, section: usize) -> Vec<Field<'_>> {
            vec![Field::Text("Value", &self.values[section]), Field::Buttons(&["Add", "Edit"])]
        }
        fn keep(&mut self, section: usize, mut values: Vec<String>) {
            self.values[section] = values.remove(0);
        }
        fn press(&mut self, _: &dyn Ui, section: usize, button: &str) {
            self.log.push(format!("{section} {button}"));
        }
        fn check(&mut self, _: &dyn Ui) -> Result<(), usize> {
            self.log.push(format!("check {:?}", self.values));
            if self.values[0] == "good" {
                Ok(())
            } else {
                Err(0)
            }
        }
    }
    thread_local! { static STEP: Cell<usize> = const { Cell::new(0) }; }
    unsafe extern "system" fn act(owner: HWND, _: u32, timer: usize, _: u32) {
        let dlg = GetWindow(owner, GW_ENABLEDPOPUP);
        let step = STEP.replace(STEP.get() + 1);
        let edit = GetDlgItem(dlg, 10);
        let menu = GetDlgItem(dlg, MENU as i32);
        let press = |id: i32| SendMessageW(GetDlgItem(dlg, id), BM_CLICK, 0, 0);
        match step {
            0 => {
                SetWindowTextW(edit, w!("bad"));
                let y = SendMessageW(menu, LB_GETITEMHEIGHT, 0, 0) * 3 / 2;
                SendMessageW(menu, WM_LBUTTONDOWN, 1, y << 16 | 20);
            }
            1 => {
                SetWindowTextW(edit, w!("two"));
                press(FORM_BUTTON as i32 + 1);
            }
            2 => {
                press(IDOK);
            }
            3 => {
                assert_eq!(SendMessageW(menu, LB_GETCURSEL, 0, 0), 0);
                assert_eq!(text(edit), "bad");
                SetWindowTextW(edit, w!("good"));
                press(IDOK);
            }
            _ => {
                KillTimer(owner, timer);
                PostMessageW(dlg, WM_CLOSE, 0, 0);
            }
        }
    }
    unsafe {
        let ui = offscreen_window();
        register_form();
        assert_ne!(SetTimer(ui.hwnd, 78, 60, Some(act)), 0);
        let mut pages = Sample::default();
        assert!(ui.settings(&mut pages, 0));
        KillTimer(ui.hwnd, 78);
        assert!(ui.dialog.get().is_null());
        assert_eq!(pages.values, ["good", "two"]);
        assert_eq!(pages.log, ["1 Edit", r#"check ["bad", "two"]"#, r#"check ["good", "two"]"#]);
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn tabs_show_each_section_and_a_button_apart_from_them() {
    struct Sample<P>(P, Vec<String>);
    impl<P: Pages> Pages for Sample<P> {
        fn size(&self) -> (i32, i32) {
            self.0.size()
        }
        fn title(&self) -> &str {
            self.0.title()
        }
        fn ok(&self) -> &str {
            self.0.ok()
        }
        fn tabs(&self) -> bool {
            self.0.tabs()
        }
        fn aside(&self) -> Option<&str> {
            self.0.aside()
        }
        fn done(&self) -> bool {
            !self.1.is_empty()
        }
        fn names(&self) -> &'static [&'static str] {
            self.0.names()
        }
        fn hint(&self, section: usize) -> &str {
            self.0.hint(section)
        }
        fn fields(&self, section: usize) -> Vec<Field<'_>> {
            self.0.fields(section)
        }
        fn keep(&mut self, section: usize, values: Vec<String>) {
            self.0.keep(section, values)
        }
        fn press(&mut self, _: &dyn Ui, section: usize, button: &str) {
            self.1.push(format!("{section} {button}"));
        }
        fn check(&mut self, ui: &dyn Ui) -> Result<(), usize> {
            self.0.check(ui)
        }
    }
    thread_local! { static STEP: Cell<usize> = const { Cell::new(0) }; }
    unsafe extern "system" fn act(owner: HWND, _: u32, _: usize, _: u32) {
        let dlg = GetWindow(owner, GW_ENABLEDPOPUP);
        let menu = GetDlgItem(dlg, MENU as i32);
        let step = STEP.replace(STEP.get() + 1);
        assert_eq!(SendMessageW(menu, LB_GETCURSEL, 0, 0), step as isize);
        assert_eq!(SendMessageW(menu, LB_GETTOPINDEX, 0, 0), 0, "all tabs fit");
        // Nothing runs into the hint or the buttons.
        let mut floor = RECT::default();
        GetWindowRect(GetDlgItem(dlg, IDCANCEL), &mut floor);
        let mut at = GetWindow(dlg, GW_CHILD);
        while !at.is_null() {
            let mut r = RECT::default();
            GetWindowRect(at, &mut r);
            let foot = [IDOK, IDCANCEL, ASIDE as i32].contains(&GetDlgCtrlID(at));
            assert!(foot || r.bottom <= floor.top, "{}", text(at));
            at = GetWindow(at, GW_HWNDNEXT);
        }
        dump(dlg, &format!("preservation-{step}"));
        if step == 3 {
            SendMessageW(GetDlgItem(dlg, ASIDE as i32), BM_CLICK, 0, 0);
            return;
        }
        let mut r = RECT::default();
        SendMessageW(menu, LB_GETITEMRECT, step + 1, &mut r as *mut _ as isize);
        let point = (r.top + r.bottom) / 2 << 16 | (r.left + r.right) / 2;
        SendMessageW(menu, WM_LBUTTONDOWN, 1, point as isize);
    }
    unsafe {
        let ui = offscreen_window();
        register_form();
        assert_ne!(SetTimer(ui.hwnd, 80, 120, Some(act)), 0);
        let mut pages = Sample(crate::controller::preservation::sample(true), vec![]);
        assert!(!ui.settings(&mut pages, 0));
        KillTimer(ui.hwnd, 80);
        assert_eq!(pages.1, ["3 Stop preserving"]);
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn follow_form_checks_the_id_as_it_changes() {
    unsafe {
        let ui = offscreen_window();
        register_page();
        let dir = tempfile::tempdir().unwrap();
        let node = nova_core::Nova::open(dir.path()).unwrap();
        let catalog = Catalog::read(&node).unwrap();
        let form =
            PageForm::new(ui.hwnd, &ui.bus, ui.scale.get(), ui.fonts.borrow().form(), &Page::Follow, &catalog, &[])
                .unwrap();
        let warning = GetDlgItem(form.panel, FOLLOW_WARNING);
        assert!(!warning.is_null() && text(warning).is_empty());
        SetWindowTextW(form.controls[0], w!("xyz"));
        assert!(text(warning).contains("64"));
        SetWindowTextW(form.controls[0], wide(&"a0".repeat(32)).as_ptr());
        assert!(text(warning).is_empty());
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn create_index_page_adds_keys_without_leaving_the_form() {
    unsafe {
        let ui = offscreen_window();
        register_page();
        let dir = tempfile::tempdir().unwrap();
        let node = nova_core::Nova::open(dir.path()).unwrap();
        node.generate_key("Alice", None).unwrap();
        node.generate_key("Bob", None).unwrap();
        let catalog = Catalog::read(&node).unwrap();
        let scale = ui.scale.get();
        let form =
            PageForm::new(ui.hwnd, &ui.bus, scale, ui.fonts.borrow().form(), &Page::Create, &catalog, &[]).unwrap();
        scale.place(form.panel, 0, 0, CREATE_WIDTH, form.height);
        ShowWindow(form.panel, SW_SHOWNA);
        SetWindowTextW(form.controls[0], w!("Archive"));
        let keys = form.keys.as_ref().unwrap();
        keys.pick(0, 3);
        keys.pick(0, 4);
        keys.pick(1, 1);
        keys.pick(2, 1);
        assert_eq!(keys.add.each_ref().map(|&c| IsWindowEnabled(c) != 0), [true, false, false]);
        assert!(keys.warnings.iter().all(|&c| IsWindowVisible(c) != 0));
        select_in(keys.list, Some(0));
        SendMessageW(keys.roles[1], BM_CLICK, 0, 0);
        SendMessageW(keys.required[0], CB_SETCURSEL, 1, 0);
        SendMessageW(form.panel, WM_COMMAND, (CBN_SELCHANGE as usize) << 16, keys.required[0] as isize);
        dump(form.panel, "create-index");
        scale.place(form.panel, 0, 0, 452, form.height);
        dump(form.panel, "create-narrow");
        let mut right = 0;
        for control in keys.add.into_iter().chain([keys.remove]) {
            let r = ui.child_bounds(control);
            assert!(r.left >= right && r.right <= ui.child_bounds(form.panel).right);
            right = r.right;
        }
        assert!(ui.child_bounds(GetDlgItem(form.panel, IDOK)).bottom <= ui.child_bounds(form.panel).bottom);
        scale.place(form.panel, 0, 0, 900, form.height);
        dump(form.panel, "create-wide");
        let v = form.values();
        assert_eq!(v[0], "Archive");
        let draft = crate::controller::create::Draft::restore(&v);
        assert_eq!(draft.rows.len(), 4);
        assert_eq!(draft.required[0], 2);
        assert_eq!(draft.roles(), Some([true, true, false, true]));
        select_in(keys.list, Some(2));
        SendMessageW(keys.remove, BM_CLICK, 0, 0);
        assert_ne!(IsWindowEnabled(keys.add[1]), 0);
        assert_eq!(IsWindowVisible(keys.warnings[0]), 0);
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn storage_allocation_shows_each_index_and_tracks_limit_changes() {
    unsafe {
        let ui = offscreen_window();
        register_form();
        let scale = ui.scale.get();
        let dlg = open_form(ui.hwnd, scale, "Preservation", 688, 500);
        let mut limit = Limit::storage(None);
        let parts =
            vec![(3000000000, graph::index_color(0)), (1000000000, graph::index_color(1)), (500000000, graph::SHARED)];
        let mut table = crate::controller::Grid::new(
            &[("Index", 0), ("Index ID", 142), ("Used", 110)],
            [["Archive", "abc", "3.0 GB"], ["Books", "def", "1.0 GB"], ["Shared or other storage", "", "500.0 MB"]]
                .map(|row| row.map(String::from)),
        );
        table.colors = parts.iter().map(|p| p.1).collect();
        limit.allocation =
            Some(std::sync::Arc::new(graph::Allocation { parts, locations: None, budgets: None, estimated: false }));
        let locations = crate::controller::Grid::new(&[("Path", 0)], [["Disk".into()]]);
        let fields = [
            Field::List("Preservation locations", &locations, 0, 92),
            Field::Buttons(&["Add", "Edit"]),
            Field::Limit("Limit for all locations", "10 GB", &limit),
            Field::List("Storage by index", &table, usize::MAX, 112),
        ];
        let controls = add_fields(dlg, scale, ui.fonts.borrow().form(), &fields, (10, 10, 660), &mut vec![]);
        assert!(!GetDlgItem(dlg, ALLOCATION).is_null());
        dump(dlg, "allocation");
        SetWindowTextW(controls[2], w!("2 GB"));
        assert_eq!(read_fields(&controls, &fields, 0)[2], "2 GB");
        dump(dlg, "allocation-over");
        DestroyWindow(dlg);
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn inline_copy_keeps_its_size_and_routes_only_its_own_click() {
    unsafe {
        let ui = offscreen_window();
        register_form();
        let scale = ui.scale.get();
        let id = "abcd".repeat(16);
        let bounds = [false, true].map(|copied| {
            let dlg = open_form(ui.hwnd, scale, "Index details", 800, 300);
            let fields = [Field::Copyable("Index ID", &id, copied), Field::Buttons(&["Copy invite"])];
            let controls = add_fields(dlg, scale, ui.fonts.borrow().form(), &fields, (10, 10, 700), &mut vec![]);
            let edit = GetDlgItem(dlg, 10);
            assert_eq!(text(edit), id);
            assert_eq!(text(controls[0]), Field::copy_caption(copied));
            let mut value = RECT::default();
            let mut button = RECT::default();
            GetWindowRect(edit, &mut value);
            GetWindowRect(controls[0], &mut button);
            assert!(value.right < button.left && value.top == button.top);
            assert_eq!(read_fields(&controls, &fields, FORM_BUTTON as isize), ["Copy", ""]);
            assert_eq!(read_fields(&controls, &fields, FORM_BUTTON as isize + 1), ["", "Copy invite"]);
            DestroyWindow(dlg);
            (button.left - value.left, button.right - button.left, button.bottom - button.top)
        });
        assert_eq!(bounds[0], bounds[1]);
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn checked_rows_start_as_given_and_toggle_from_the_keyboard() {
    unsafe extern "system" fn act(owner: HWND, _: u32, timer: usize, _: u32) {
        KillTimer(owner, timer);
        let dlg = GetWindow(owner, GW_ENABLEDPOPUP);
        let list = GetDlgItem(dlg, 10);
        if list.is_null() {
            PostMessageW(dlg, WM_CLOSE, 0, 0);
            return;
        }
        let focused = LVITEMW { state: LVIS_FOCUSED, stateMask: LVIS_FOCUSED, ..Default::default() };
        SendMessageW(list, LVM_SETITEMSTATE, 2, &focused as *const _ as isize);
        SendMessageW(list, WM_KEYDOWN, VK_SPACE as usize, 0);
        SetWindowTextW(GetDlgItem(dlg, 11), w!("pass"));
        dump(dlg, "checks");
        SendMessageW(GetDlgItem(dlg, IDOK), BM_CLICK, 0, 0);
    }
    unsafe {
        let ui = offscreen_window();
        register_form();
        assert_ne!(SetTimer(ui.hwnd, 79, 50, Some(act)), 0);
        let rows = crate::controller::Grid::new(
            &[("Type", 130), ("Name", 0)],
            [["Signing", "main"], ["Peering", "Deals"], ["Encryption", "Deals"]].map(|r| r.map(String::from)),
        );
        let result = ui.form(
            "Export keys",
            "Anyone with this file and its passphrase can use the keys in it.",
            &[
                Field::Checks("Keys to export", &rows, &[true, false, true]),
                Field::Secret("Passphrase"),
                Field::Secret("Confirm passphrase"),
            ],
            "Export…",
        );
        assert_eq!(result.unwrap(), ["100", "pass", ""]);
        // Work off the window's thread finishes and leaves the window usable.
        let mut done = false;
        ui.wait(&mut || done = true);
        assert!(done && IsWindowEnabled(ui.hwnd) != 0);
        DestroyWindow(ui.hwnd);
    }
}

/// Save the dialog's pixels to look at.
#[cfg(test)]
unsafe fn dump(dlg: HWND, name: &str) {
    let Some(dir) = std::env::var_os("NOVA_PAINT_DUMP") else { return };
    let mut r = RECT::default();
    // WM_PRINT offsets child controls by the non-client frame.
    GetWindowRect(dlg, &mut r);
    r.right -= r.left;
    r.bottom -= r.top;
    let screen = GetDC(null_mut());
    let dc = CreateCompatibleDC(screen);
    let mut info = BITMAPINFO::default();
    info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    (info.bmiHeader.biWidth, info.bmiHeader.biHeight) = (r.right, -r.bottom);
    (info.bmiHeader.biPlanes, info.bmiHeader.biBitCount) = (1, 32);
    let mut bits = null_mut();
    let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    let old = SelectObject(dc, bitmap);
    SendMessageW(dlg, WM_PRINT, dc as usize, (PRF_NONCLIENT | PRF_CLIENT | PRF_CHILDREN | PRF_ERASEBKGND) as isize);
    GdiFlush();
    let bytes = std::slice::from_raw_parts(bits as *const u8, (r.right * r.bottom * 4) as usize);
    std::fs::write(PathBuf::from(dir).join(format!("{name}-{}x{}.bgra", r.right, r.bottom)), bytes).unwrap();
    SelectObject(dc, old);
    DeleteObject(bitmap);
    DeleteDC(dc);
    ReleaseDC(null_mut(), screen);
}

#[test]
fn a_slider_and_its_text_follow_each_other() {
    thread_local! { static STEP: Cell<usize> = const { Cell::new(0) }; }
    unsafe extern "system" fn act(owner: HWND, _: u32, timer: usize, _: u32) {
        let dlg = GetWindow(owner, GW_ENABLEDPOPUP);
        let at = |i: i32| (GetDlgItem(dlg, SLIDER as i32 + i), GetDlgItem(dlg, 10 + i));
        let pos = |h| SendMessageW(h, TBM_GETPOS, 0, 0);
        let ((first, one), (second, two)) = (at(0), at(1));
        let end = SendMessageW(first, TBM_GETRANGEMAX, 0, 0);
        KillTimer(owner, timer);
        assert_eq!(STEP.replace(1), 0);
        assert_eq!((pos(first), text(one).as_str()), (end, "Max"));
        assert_eq!(text(two), "5.1 MB/s");
        // Press in the middle, then at the far right.
        let mut r = RECT::default();
        GetClientRect(second, &mut r);
        for (x, name) in [(r.right / 2, "middle"), (r.right - 1, "max")] {
            let point = (r.bottom / 2) as isize * 65536 + x as isize;
            PostMessageW(second, WM_LBUTTONUP, 0, point);
            SendMessageW(second, WM_LBUTTONDOWN, 1, point);
            SendMessageW(second, WM_LBUTTONUP, 0, point);
            assert_eq!(pos(second) == end, name == "max", "{}", text(two));
            SetFocus(if name == "max" { second } else { two });
            dump(dlg, &format!("sliders-{name}"));
        }
        assert_eq!(text(two), "Max");
        SendMessageW(second, WM_KEYDOWN, VK_HOME as usize, 0);
        assert_eq!(text(two), "64 KB/s");
        SetWindowTextW(one, w!("2.6 MB/s"));
        assert!(pos(first) > 0 && pos(first) < end);
        SetWindowTextW(two, w!("nonsense"));
        assert_eq!(pos(second), 0);
        SendMessageW(GetDlgItem(dlg, IDOK), BM_CLICK, 0, 0);
    }
    unsafe {
        let ui = offscreen_window();
        register_form();
        assert_ne!(SetTimer(ui.hwnd, 80, 50, Some(act)), 0);
        let speed = Limit::speed();
        let fields = [Field::Limit("Download speed", "Max", &speed), Field::Limit("Upload speed", "5.1 MB/s", &speed)];
        let result = ui.form("Bandwidth", "All transfers share these limits.", &fields, "Save");
        assert_eq!(result.unwrap(), ["2.6 MB/s", "nonsense"]);
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn history_updates_in_place_and_opens_changes() {
    use crate::history::{Line, Lines, Mark, Told, View};
    struct Sample {
        view: View,
        news: Arc<AtomicBool>,
        log: Vec<Told>,
    }
    impl Pages for Sample {
        fn title(&self) -> &str {
            "Songs"
        }
        fn size(&self) -> (i32, i32) {
            (860, 540)
        }
        fn saves(&self) -> bool {
            false
        }
        fn news(&self) -> Option<Arc<AtomicBool>> {
            Some(self.news.clone())
        }
        fn update(&mut self) {
            self.view.versions = ["Not published yet", "Version 1", "Version 0"]
                .map(|v| {
                    [
                        v.into(),
                        "Dec 22, 2026  10:30".into(),
                        "4 items".into(),
                        if v == "Not published yet" { String::new() } else { "a".repeat(64) },
                    ]
                })
                .to_vec();
            self.view.summary = "1 added  ·  1 changed  ·  1 removed".into();
            self.view.lines = Lines::of(
                vec![
                    Line {
                        fields: vec![("Size".into(), "4.1 MiB".into()), ("genre".into(), "Ambient".into())],
                        ..Line::new(Mark::Added, "new.flac", "Added")
                    },
                    Line {
                        fields: vec![("genre".into(), "Rock → Jazz".into())],
                        ..Line::new(Mark::Changed, "old.flac", "Changed")
                    },
                    Line {
                        fields: vec![("Size".into(), "2.0 MiB".into())],
                        ..Line::new(Mark::Removed, "gone.flac", "Removed")
                    },
                ],
                Some(Line::new(Mark::Retry, "Try again", "The disk is full")),
            );
            self.view.add_columns();
        }
        fn told(&mut self, _: &dyn Ui, told: Told) {
            if let Told::Version(row) = told {
                self.view.selected = row;
            }
            self.log.push(told);
        }
        fn names(&self) -> &'static [&'static str] {
            &["Overview", "History"]
        }
        fn hint(&self, _: usize) -> &str {
            ""
        }
        fn fields(&self, section: usize) -> Vec<Field<'_>> {
            if section == 1 {
                vec![Field::History(&self.view)]
            } else {
                vec![
                    Field::Path("Name", "Songs"),
                    Field::Copyable("Index ID", "6b1f", false),
                    Field::Path("Version", "90ab"),
                    Field::Path("Signed by", "main"),
                    Field::Buttons(&["Copy invite", "Copy storage invite", "Copy keys"]),
                    Field::Toggle("Lightweight follow", true),
                    Field::Buttons(&["Unfollow…"]),
                ]
            }
        }
        fn keep(&mut self, _: usize, _: Vec<String>) {}
        fn press(&mut self, _: &dyn Ui, _: usize, _: &str) {}
        fn check(&mut self, _: &dyn Ui) -> Result<(), usize> {
            Ok(())
        }
    }
    thread_local! { static STEP: Cell<usize> = const { Cell::new(0) }; }
    unsafe extern "system" fn act(owner: HWND, _: u32, timer: usize, _: u32) {
        let dlg = GetWindow(owner, GW_ENABLEDPOPUP);
        let step = STEP.replace(STEP.get() + 1);
        let panel = GetDlgItem(dlg, 10);
        let (versions, lines) = (GetDlgItem(panel, 511), GetDlgItem(panel, 512));
        let count = |list: HWND| SendMessageW(list, LVM_GETITEMCOUNT, 0, 0);
        match step {
            0 => assert_eq!((count(versions), count(lines)), (3, 4), "the news arrived"),
            1 => {
                select_in(lines, Some(1));
                SetFocus(lines);
                assert_ne!(IsWindowEnabled(GetDlgItem(panel, 513)), 0);
                dump(dlg, "history");
                PostMessageW(lines, WM_KEYDOWN, VK_RETURN as usize, 0);
            }
            2 => {
                assert_eq!(GetFocus(), lines, "the list keeps the focus");
                assert_eq!(selected_in(lines), Some(1));
                select_in(lines, Some(3));
            }
            3 => {
                assert_eq!(IsWindowEnabled(GetDlgItem(panel, 513)), 0);
                select_in(versions, Some(2));
            }
            4 => {
                assert_eq!((selected_in(versions), selected_in(lines)), (Some(2), None));
                let menu = GetDlgItem(dlg, MENU as i32);
                SendMessageW(menu, WM_LBUTTONDOWN, 1, 5 << 16 | 20);
            }
            5 => {
                assert!(lines.is_null());
                dump(dlg, "overview");
            }
            _ => {
                KillTimer(owner, timer);
                SendMessageW(GetDlgItem(dlg, IDCANCEL), BM_CLICK, 0, 0);
            }
        }
    }
    unsafe {
        let ui = offscreen_window();
        register_form();
        let news = Arc::new(AtomicBool::new(true));
        let mut pages = Sample { view: View { summary: "Loading…".into(), ..Default::default() }, news, log: vec![] };
        assert_ne!(SetTimer(ui.hwnd, 80, 200, Some(act)), 0);
        assert!(!ui.settings(&mut pages, 1));
        KillTimer(ui.hwnd, 80);
        assert_eq!(pages.log, [Told::Line(1), Told::Line(3), Told::Version(2)]);
        DestroyWindow(ui.hwnd);
    }
}

#[test]
fn wrapped_dialog_messages_fit_above_the_delete_checkbox() {
    thread_local! { static FITS: Cell<bool> = const { Cell::new(false) }; }
    unsafe extern "system" fn inspect(owner: HWND, _: u32, timer: usize, _: u32) {
        KillTimer(owner, timer);
        let dlg = GetWindow(owner, GW_ENABLEDPOPUP);
        let view = GetDlgItem(dlg, FORM_HINT);
        let mut message = RECT::default();
        let mut check = RECT::default();
        let mut button = RECT::default();
        let mut client = RECT::default();
        GetClientRect(dlg, &mut client);
        MapWindowPoints(dlg, null_mut(), &mut client as *mut RECT as *mut POINT, 2);
        GetWindowRect(view, &mut message);
        GetWindowRect(GetDlgItem(dlg, 10), &mut check);
        GetWindowRect(GetDlgItem(dlg, IDOK), &mut button);
        let y = |i: isize| (SendMessageW(view, EM_POSFROMCHAR, i as usize, 0) >> 16) as i16 as i32;
        let line = y(SendMessageW(view, EM_LINEINDEX, 1, 0)) - y(0);
        let end = GetWindowTextLengthW(view) as isize - 1;
        let last = y(end);
        let height = message.bottom - message.top;
        let first = SendMessageW(view, EM_GETFIRSTVISIBLELINE, 0, 0);
        // At high DPI a short monitor can require the scrollable layout.
        // Exercise it and check that the last line is fully readable.
        let scroll = GetWindowLongW(view, GWL_STYLE) as u32 & WS_VSCROLL != 0;
        if scroll {
            SendMessageW(view, EM_LINESCROLL, 0, SendMessageW(view, EM_GETLINECOUNT, 0, 0));
        }
        let bottom = y(end);
        FITS.set(
            line > 0
                && last >= 5 * line
                && first == 0
                && bottom >= 0
                && bottom + line <= height
                && message.bottom <= check.top
                && check.bottom <= button.top
                && button.bottom <= client.bottom,
        );
        if !FITS.get() {
            eprintln!(
                "first={first} line={line} last={last} height={height} scroll={scroll} bottom={bottom} gaps={:?}",
                [check.top - message.bottom, button.top - check.bottom, client.bottom - button.bottom]
            );
        }
        dump(dlg, "delete-transfer");
        PostMessageW(dlg, WM_CLOSE, 0, 0);
    }
    unsafe {
        let ui = offscreen_window();
        register_form();
        let fields = [Field::Check("Also permanently delete all files downloaded by this transfer", false)];
        for dpi in [96, 120, 144, 192] {
            let s = Scale(dpi);
            let fonts = Fonts::new(s);
            for name in ["Example".to_string(), "W".repeat(160)] {
                let hint = format!("Remove “Example” from Transfers?\n\nG:\\Downloads\\{name}\r\n\r\nNova also stops BitTorrent seeding for files saved by these transfers and frees any unneeded seed copies.");
                assert_ne!(SetTimer(ui.hwnd, 82, 40, Some(inspect)), 0);
                assert!(dialog(ui.hwnd, s, fonts.form(), "Delete transfer", &hint, &fields, "Delete").is_none());
                assert!(FITS.replace(false), "dpi={dpi}, name={name}");
            }
        }
    }
}

#[test]
fn wrapped_dialog_messages_scroll_in_limited_space() {
    unsafe {
        let ui = offscreen_window();
        register_form();
        let s = Scale(96);
        let fonts = Fonts::new(s);
        let dlg = open_form(ui.hwnd, s, "Details", 588, 140);
        let (view, height) = form_hint(dlg, s, fonts.form().normal, &"Details\n".repeat(100), 544, 38);
        s.place(view, 22, 20, 544, height);
        assert_eq!(height, 38);
        assert_ne!(GetWindowLongW(view, GWL_STYLE) as u32 & WS_VSCROLL, 0);
        SendMessageW(view, EM_LINESCROLL, 0, 100);
        assert!(SendMessageW(view, EM_GETFIRSTVISIBLELINE, 0, 0) >= 98);
        DestroyWindow(dlg);
    }
}
