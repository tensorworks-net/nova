//! Columns of the virtual list and its native chooser.
use super::*;
use crate::columns::{Column, Picker, ACTIONS, FILTER, HINT};

pub(super) const FILTER_ID: usize = 912;

/// Subitems are numbered by their current position in the editor. The row
/// itself keeps its original cells, including hidden ones used by actions.
pub(super) unsafe fn sync(table: HWND, old: &[Header], new: &[Header], page: &Page) {
    for i in (new.len()..old.len()).rev() {
        SendMessageW(table, LVM_DELETECOLUMN, i, 0);
    }
    for (i, header) in new.iter().enumerate() {
        if old.get(i) == Some(header) {
            continue;
        }
        let mut caption = wide(&header.title);
        let column = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_SUBITEM | LVCF_FMT,
            fmt: if header.right(page) { LVCFMT_RIGHT } else { LVCFMT_LEFT },
            iSubItem: i as i32,
            cchTextMax: caption.len() as i32,
            pszText: caption.as_mut_ptr(),
            ..Default::default()
        };
        let msg = if i < old.len() { LVM_SETCOLUMNW } else { LVM_INSERTCOLUMNW };
        SendMessageW(table, msg, i, &column as *const _ as isize);
    }
    if !new.is_empty() {
        // A drag on the previous page may have left a native order override.
        let order: Vec<_> = (0..new.len() as i32).collect();
        SendMessageW(table, LVM_SETCOLUMNORDERARRAY, new.len(), order.as_ptr() as isize);
    }
}

pub(super) unsafe fn append(menu: HMENU, commands: &mut Vec<Action>) {
    if !commands.is_empty() {
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
    }
    commands.push(Action::EditColumns);
    AppendMenuW(menu, MF_STRING, commands.len(), wide(Action::EditColumns.label()).as_ptr());
}

impl Win {
    pub(super) unsafe fn columns_menu(&self, point: POINT) {
        if !self.view.borrow().location.page.files() {
            return;
        }
        let (menu, _) = row_popup(&[Action::EditColumns], &[], &[], None);
        if shell::track(self.hwnd, menu, point) == 1 {
            self.bus.send(Event::Run(Action::EditColumns, None));
        }
    }
}

unsafe fn fill(list: HWND, picker: &Picker, selected: Option<usize>) {
    SendMessageW(list, WM_SETREDRAW, 0, 0);
    SendMessageW(list, LVM_DELETEALLITEMS, 0, 0);
    for (row, choice) in picker.rows().enumerate() {
        grid_row(list, row, &choice.cells, None, Some(choice.checked));
    }
    if let Some(row) = selected.filter(|&i| i < picker.rows().len()) {
        select_in(list, Some(row));
        SendMessageW(list, LVM_ENSUREVISIBLE, row, 0);
    }
    SendMessageW(list, WM_SETREDRAW, 1, 0);
    RedrawWindow(list, null(), null_mut(), RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_ERASE);
}

pub(super) unsafe fn edit(owner: HWND, s: Scale, fonts: FormFonts, mut picker: Picker) -> Option<Vec<Column>> {
    let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    GetMonitorInfoW(MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST), &mut monitor);
    let work = monitor.rcWork;
    let width = ((work.right - work.left) * 96 / s.0 - 40).clamp(440, 660);
    let height = ((work.bottom - work.top) * 96 / s.0 - 70).clamp(276, 482);
    let title = Action::EditColumns.label();
    let dlg = open_form(owner, s, title, width, height);
    if dlg.is_null() {
        return None;
    }
    let mut bounds = RECT::default();
    GetWindowRect(dlg, &mut bounds);
    let left = bounds.left.min(work.right - (bounds.right - bounds.left)).max(work.left);
    let top = bounds.top.min(work.bottom - (bounds.bottom - bounds.top)).max(work.top);
    SetWindowPos(dlg, null_mut(), left, top, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER);
    let content = width - 40;
    static_text(dlg, s, fonts.normal, HINT, (20, 16, content, 22));
    let filter = edit_box(dlg, FILTER_ID, WS_VISIBLE | ES_AUTOHSCROLL as u32);
    set_font(filter, fonts.input);
    s.place(filter, 20, 42, content, 30);
    SendMessageW(filter, EM_SETCUEBANNER, 1, wide(FILTER).as_ptr() as isize);

    let style = WS_VISIBLE | LVS_REPORT | LVS_NOSORTHEADER | LVS_SINGLESEL | LVS_SHOWSELALWAYS;
    let list = child(dlg, WC_LISTVIEWW, 10, style, WS_EX_CLIENTEDGE);
    SetWindowTheme(list, w!("Explorer"), null());
    set_font(list, fonts.normal);
    s.place(list, 20, 82, content, height - 190);
    list_style(list, LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_CHECKBOXES);
    let sizes = [(content - 24) * 36 / 100, (content - 24) * 35 / 100, (content - 24) * 29 / 100];
    for (i, title) in picker.headings.iter().enumerate() {
        let mut caption = wide(title);
        let column = LVCOLUMNW {
            mask: LVCF_WIDTH | LVCF_TEXT | LVCF_SUBITEM,
            cx: s.px(sizes[i]),
            pszText: caption.as_mut_ptr(),
            iSubItem: i as i32,
            ..Default::default()
        };
        SendMessageW(list, LVM_INSERTCOLUMNW, i, &column as *const _ as isize);
    }
    let push = |id: usize, title: &str, x, y, w| {
        let style = if id == IDOK as usize { BS_DEFPUSHBUTTON } else { BS_PUSHBUTTON };
        let b = button(dlg, id, title, WS_VISIBLE | style as u32);
        set_font(b, fonts.normal);
        s.place(b, x, y, w, 31);
    };
    push(FORM_BUTTON, ACTIONS[0], 20, height - 98, 110);
    push(FORM_BUTTON + 1, ACTIONS[1], 138, height - 98, 110);
    push(FORM_BUTTON + 2, ACTIONS[2], width - 172, height - 98, 152);
    push(IDCANCEL as usize, "Cancel", width - 254, height - 49, 104);
    push(IDOK as usize, "Apply", width - 142, height - 49, 122);
    fill(list, &picker, Some(0));
    EnableWindow(owner, 0);
    ShowWindow(dlg, SW_SHOW);
    SetFocus(filter);
    let result = loop {
        let command = wait_form(dlg, &[], None) as usize;
        if command == IDCANCEL as usize {
            break None;
        }
        // Capture checks before changing the rows visible in the filter.
        let count = picker.rows().len();
        for row in 0..count {
            let state = SendMessageW(list, LVM_GETITEMSTATE, row, LVIS_STATEIMAGEMASK as isize);
            picker.check(row, state >> 12 == 2);
        }
        match command {
            FILTER_ID => {
                picker.filter(&text(filter));
                fill(list, &picker, Some(0));
            }
            id if id == IDOK as usize => {
                let selected = picker.selected();
                if !selected.is_empty() {
                    break Some(selected);
                }
                alert(dlg, title, "Choose at least one column.", TD_INFORMATION_ICON);
                SetFocus(list);
            }
            id if (FORM_BUTTON..FORM_BUTTON + ACTIONS.len()).contains(&id) => {
                let action = id - FORM_BUTTON;
                let row = picker.action(action, selected_in(list));
                SetWindowTextW(filter, w!(""));
                fill(list, &picker, row);
                SetFocus(list);
            }
            _ => break None,
        }
    };
    EnableWindow(owner, 1);
    DestroyWindow(dlg);
    SetForegroundWindow(owner);
    result
}

#[test]
fn native_filter_checks_and_moves_a_field_without_losing_hidden_checks() {
    unsafe extern "system" fn step(owner: HWND, _: u32, timer: usize, _: u32) {
        KillTimer(owner, timer);
        let dlg = GetWindow(owner, GW_ENABLEDPOPUP);
        let list = GetDlgItem(dlg, 10);
        let search = GetDlgItem(dlg, FILTER_ID as i32);
        match timer {
            80 => {
                SetWindowTextW(search, w!("tag"));
            }
            81 if SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) == 1 => {
                SendMessageW(list, WM_KEYDOWN, VK_SPACE as usize, 0);
                SetWindowTextW(search, w!(""));
            }
            82 if SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) == 6 => {
                select_in(list, Some(5));
                SendMessageW(GetDlgItem(dlg, FORM_BUTTON as i32), BM_CLICK, 0, 0);
            }
            83 => {
                SendMessageW(GetDlgItem(dlg, IDOK), BM_CLICK, 0, 0);
                return;
            }
            _ => {
                PostMessageW(dlg, WM_CLOSE, 0, 0);
                return;
            }
        }
        SetTimer(owner, timer + 1, 30, Some(step));
    }
    let dir = tempfile::tempdir().unwrap();
    let node = nova_core::Nova::open(dir.path()).unwrap();
    let id = node.create_index("Files").unwrap().id;
    let mut config = nova_core::protocol::Config::default();
    config.schema.insert("tag".into(), nova_core::query::FieldType::Text);
    node.configure(&id, &config).unwrap();
    let picker = Picker::read(&node, &Catalog::read(&node).unwrap(), &Page::Library).unwrap();
    unsafe {
        let ui = offscreen_window();
        register_form();
        assert_ne!(SetTimer(ui.hwnd, 80, 50, Some(step)), 0);
        let chosen = ui.edit_columns(picker);
        DestroyWindow(ui.hwnd);
        let mut expected = Column::defaults(None).to_vec();
        expected.insert(4, Column::Field("tag".into()));
        assert_eq!(chosen, Some(expected));
    }
}

#[test]
fn virtual_list_updates_headings_and_subitems_after_changing_layouts() {
    let dir = tempfile::tempdir().unwrap();
    let node = Arc::new(nova_core::Nova::open(dir.path()).unwrap());
    let id = node.create_index("Records").unwrap().id;
    let file = dir.path().join("Record");
    std::fs::write(&file, "A").unwrap();
    let fields = serde_json::json!({"artist": "Ada", "year": 2026});
    node.add_files(&id, &[file], fields.as_object().unwrap()).unwrap();
    let two = vec![Column::Field("year".into()), Column::Field("artist".into())];
    crate::layout::save_columns(dir.path(), None, two).unwrap();
    let mut many = vec![Column::Field("artist".into()), Column::Name];
    many.extend((0..10).map(|i| Column::Field(format!("extra{i}"))));
    crate::layout::save_columns(dir.path(), Some(&id), many).unwrap();
    unsafe {
        let ui = offscreen_window();
        let show = |page, count| {
            let s = Screen::load(&node, Location { page, ..Default::default() }, None).unwrap();
            ui.draw(&s);
            let header = SendMessageW(ui.table, LVM_GETHEADER, 0, 0) as HWND;
            assert_eq!(SendMessageW(header, HDM_GETITEMCOUNT, 0, 0), count);
            for (i, h) in s.columns.iter().enumerate() {
                let mut title = [0u16; 64];
                let mut item = LVCOLUMNW {
                    mask: LVCF_TEXT | LVCF_WIDTH,
                    pszText: title.as_mut_ptr(),
                    cchTextMax: title.len() as i32,
                    ..Default::default()
                };
                assert_ne!(SendMessageW(ui.table, LVM_GETCOLUMNW, i, &mut item as *mut _ as isize), 0);
                assert!(item.cx > 0);
                assert!(title.starts_with(&wide(&h.title)));
            }
        };
        let read = |column| {
            let mut text = [0u16; 32];
            let mut info = NMLVDISPINFOW {
                hdr: NMHDR { hwndFrom: ui.table, code: LVN_GETDISPINFOW, ..Default::default() },
                item: LVITEMW {
                    mask: LVIF_TEXT,
                    iSubItem: column,
                    pszText: text.as_mut_ptr(),
                    cchTextMax: text.len() as i32,
                    ..Default::default()
                },
            };
            ui.notify(&mut info as *mut _ as isize);
            String::from_utf16_lossy(&text[..text.iter().position(|&c| c == 0).unwrap()])
        };
        show(Page::Library, 2);
        assert_eq!([read(0), read(1)], ["2026", "Ada"]);
        show(Page::Index(id), 12);
        assert_eq!([read(0), read(1), read(11)], ["Ada", "Record", ""]);
        show(Page::Peers, 6);
        show(Page::Library, 2);
        assert_eq!([read(0), read(1), read(2)], ["2026", "Ada", ""]);
        DestroyWindow(ui.hwnd);
    }
}
