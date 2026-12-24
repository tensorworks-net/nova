use super::*;
use crate::menu::{Command, BAR, TRAY};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NIN_SELECT, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};

pub(super) const CALLBACK: u32 = WM_APP + 2;
const KEY_SELECT: u32 = NIN_SELECT | 1;

unsafe fn popup(commands: &[Command], shortcuts: bool) -> HMENU {
    let menu = CreatePopupMenu();
    for &cmd in commands {
        if cmd == Command::Separator {
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            continue;
        }
        let mut label = cmd.label().to_owned();
        if let Some(key) = cmd.shortcut().filter(|_| shortcuts) {
            label.push('\t');
            label.push_str(key);
        }
        AppendMenuW(menu, MF_STRING, cmd as usize, wide(&label).as_ptr());
    }
    menu
}

pub(super) unsafe fn menu_bar() -> HMENU {
    let menu = CreateMenu();
    for &(label, commands) in BAR {
        let sub = popup(commands, true);
        if AppendMenuW(menu, MF_POPUP, sub as usize, wide(label).as_ptr()) == 0 {
            DestroyMenu(sub);
        }
    }
    menu
}

pub(super) unsafe fn track(hwnd: HWND, menu: HMENU, point: POINT) -> usize {
    SetForegroundWindow(hwnd);
    let result = TrackPopupMenuEx(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, point.x, point.y, hwnd, null());
    // Foreground ownership enables dismissal on outside clicks.
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    result as usize
}

pub(super) unsafe fn restore(hwnd: HWND) {
    if IsIconic(hwnd) != 0 {
        ShowWindow(hwnd, SW_RESTORE);
    } else if IsWindowVisible(hwnd) == 0 {
        ShowWindow(hwnd, SW_SHOW);
    }
    SetForegroundWindow(GetLastActivePopup(hwnd));
}

/// Marks a message that carries a link.
const LINK: usize = 0x4e6f7661;

/// Have the Nova that is running already open a link. It can still be starting.
pub(super) unsafe fn hand_over(hwnd: HWND, link: &str) {
    let data = COPYDATASTRUCT { dwData: LINK, cbData: link.len() as u32, lpData: link.as_ptr() as *mut _ };
    SendMessageTimeoutW(hwnd, WM_COPYDATA, 0, &data as *const _ as isize, SMTO_NORMAL, 30_000, null_mut());
}

/// The link in such a message.
pub(super) unsafe fn handed_over(data: LPARAM) -> Option<String> {
    let data = (data as *const COPYDATASTRUCT).as_ref()?;
    if data.dwData != LINK || data.lpData.is_null() || data.cbData as usize > crate::system::LONGEST {
        return None;
    }
    let bytes = std::slice::from_raw_parts(data.lpData.cast::<u8>(), data.cbData as usize);
    std::str::from_utf8(bytes).ok().map(str::to_owned)
}

pub(super) struct Tray {
    pub taskbar_created: u32,
    hwnd: HWND,
    icon: HICON,
    peers: Cell<Option<usize>>,
}

impl Tray {
    pub unsafe fn new(hwnd: HWND, icon: HICON) -> Self {
        Self { taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")), hwnd, icon, peers: Cell::new(None) }
    }

    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: self.hwnd, uID: 1, ..Default::default() }
    }

    pub unsafe fn install(&self) -> bool {
        let mut data = self.data();
        data.uCallbackMessage = CALLBACK;
        data.hIcon = self.icon;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        let tip = match self.peers.get() {
            None => "Nova".to_owned(),
            Some(1) => "Nova · 1 peer online".to_owned(),
            Some(n) => format!("Nova · {n} peers online"),
        };
        for (dst, src) in data.szTip.iter_mut().zip(tip.encode_utf16()) {
            *dst = src;
        }
        let mut ready = !self.icon.is_null() && Shell_NotifyIconW(NIM_MODIFY, &data) != 0;
        if !ready && !self.icon.is_null() && Shell_NotifyIconW(NIM_ADD, &data) != 0 {
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &data);
            ready = true;
        }
        EnableMenuItem(GetMenu(self.hwnd), Command::Hide as u32, if ready { MF_ENABLED } else { MF_GRAYED });
        if !ready && IsWindowVisible(self.hwnd) == 0 {
            restore(self.hwnd);
        }
        ready
    }

    pub unsafe fn update(&self, peers: usize) {
        if self.peers.replace(Some(peers)) != Some(peers) {
            self.install();
        }
    }

    pub unsafe fn remove(&self) {
        Shell_NotifyIconW(NIM_DELETE, &self.data());
    }

    pub unsafe fn hide(&self) -> bool {
        if !self.install() {
            return false;
        }
        ShowWindow(self.hwnd, SW_HIDE);
        true
    }
}

/// Put the check mark beside the current page.
pub(super) unsafe fn check_page(menu: HMENU, page: &Page) {
    for (cmd, own) in BAR.iter().flat_map(|(_, items)| items.iter()).filter_map(|&c| Some((c, c.page()?))) {
        CheckMenuItem(menu, cmd as u32, if own == *page { MF_CHECKED } else { MF_UNCHECKED });
    }
}

impl Win {
    pub(super) unsafe fn menu_command(&self, id: usize) {
        let Some(cmd) = BAR.iter().flat_map(|(_, items)| items.iter()).chain(TRAY).copied().find(|&c| c as usize == id)
        else {
            return;
        };
        if IsWindowEnabled(self.hwnd) == 0 {
            restore(self.hwnd);
            return;
        }
        match cmd {
            Command::Hide => {
                self.tray.hide();
            }
            Command::Open => restore(self.hwnd),
            _ => {
                if cmd != Command::Quit && (IsWindowVisible(self.hwnd) == 0 || IsIconic(self.hwnd) != 0) {
                    restore(self.hwnd);
                }
                if let Some(event) = cmd.event() {
                    self.bus.send(event);
                }
            }
        }
    }

    pub(super) unsafe fn tray_callback(&self, w: WPARAM, l: LPARAM) {
        let legacy = l as u32 >> 16 == 0;
        match (l as u32) & 0xffff {
            NIN_SELECT | KEY_SELECT | WM_LBUTTONUP | WM_LBUTTONDBLCLK => restore(self.hwnd),
            // Version 4 also emits WM_CONTEXTMENU for this click.
            WM_RBUTTONUP if !legacy => (),
            WM_CONTEXTMENU | WM_RBUTTONUP => {
                if IsWindowEnabled(self.hwnd) == 0 {
                    restore(self.hwnd);
                    return;
                }
                let mut point = POINT { x: w as i16 as i32, y: (w >> 16) as i16 as i32 };
                if legacy || (point.x == -1 && point.y == -1) {
                    GetCursorPos(&mut point);
                }
                let menu = popup(TRAY, false);
                SetMenuDefaultItem(menu, Command::Open as u32, 0);
                let id = track(self.hwnd, menu, point);
                if id != 0 {
                    self.menu_command(id);
                }
            }
            _ => (),
        }
    }
}

#[test]
fn native_menus_dispatch_the_expected_commands() {
    unsafe {
        let bar = menu_bar();
        assert_eq!(GetMenuItemCount(bar), BAR.len() as i32);
        for (i, (_, entries)) in BAR.iter().enumerate() {
            let menu = GetSubMenu(bar, i as i32);
            for (j, &cmd) in entries.iter().enumerate() {
                if cmd != Command::Separator {
                    assert_eq!(GetMenuItemID(menu, j as i32), cmd as u32);
                }
            }
        }
        for page in [Page::Library, Page::Follow, Page::Index("a".into())] {
            check_page(bar, &page);
            for &cmd in BAR.iter().flat_map(|(_, items)| items.iter()).filter(|c| **c != Command::Separator) {
                let checked = GetMenuState(bar, cmd as u32, MF_BYCOMMAND) & MF_CHECKED != 0;
                assert_eq!(checked, cmd.page().as_ref() == Some(&page), "{cmd:?}");
            }
        }
        DestroyMenu(bar);
        let menu = popup(TRAY, false);
        assert_eq!(GetMenuItemID(menu, 0), Command::Open as u32);
        assert_eq!(GetMenuItemID(menu, GetMenuItemCount(menu) - 1), Command::Quit as u32);
        DestroyMenu(menu);
    }
}

// Release shell interfaces before closing the COM apartment.
pub(super) unsafe fn choose_folder(owner: HWND, current: &str) -> ::windows::core::Result<Option<String>> {
    use ::windows::{
        core::{HRESULT, HSTRING},
        Win32::{
            Foundation::{ERROR_CANCELLED, HWND as Window},
            System::Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
                COINIT_APARTMENTTHREADED,
            },
            UI::Shell::{
                FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM,
                FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
            },
        },
    };
    CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    let result = (|| {
        let picker: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        picker.SetOptions(
            picker.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR | FOS_PATHMUSTEXIST,
        )?;
        picker.SetTitle(::windows::core::w!("Choose folder"))?;
        if !current.is_empty() {
            let initial: ::windows::core::Result<IShellItem> =
                SHCreateItemFromParsingName(&HSTRING::from(current), None);
            if let Ok(item) = initial {
                let _ = picker.SetFolder(&item);
            }
        }
        if let Err(error) = picker.Show(Some(Window(owner))) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(error);
        }
        let raw = picker.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let value = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        Ok(Some(value?))
    })();
    CoUninitialize();
    result
}
