//! Bars and facts in a form. They are drawn, and are text to a screen reader.
use super::*;

pub const METER: i32 = 88;
pub const ALLOCATION_HEIGHT: i32 = 60;
/// Below a list of facts.
pub const GAP: i32 = 14;
const ROW: i32 = 27;
/// Where the values of facts start.
const VALUES: i32 = 190;
const LINE: u32 = rgb(216, 225, 237);

enum Shown {
    Allocation { edit: HWND, scale: Limit },
    Meter { name: String, value: String, parts: Option<graph::Meter>, bold: HFONT },
    Facts(Vec<[String; 2]>),
}

pub fn height(rows: &[[String; 2]]) -> i32 {
    ROW * rows.len() as i32
}

unsafe fn add(dlg: HWND, s: Scale, font: HFONT, text: &str, (x, y, w, h): (i32, i32, i32, i32), shown: Shown) -> HWND {
    let view = static_text(dlg, s, font, text, (x, y, w, h));
    SetWindowSubclass(view, Some(facts_proc), 0, Box::into_raw(Box::new(shown)) as usize);
    view
}

pub unsafe fn meter(
    dlg: HWND,
    s: Scale,
    font: HFONT,
    (x, y, width): (i32, i32, i32),
    name: &str,
    value: &str,
    parts: Option<graph::Meter>,
) -> HWND {
    let shown = Shown::Meter { name: name.into(), value: value.into(), parts, bold: s.font(17, 600) };
    let mut description = format!("{name} {value}");
    if let Some(meter) = parts {
        for (label, _, n) in meter.0 {
            description.push_str(&format!("\r\n{label}: {n}"));
        }
    }
    add(dlg, s, font, &description, (x, y, width, METER), shown)
}

pub unsafe fn allocation(
    dlg: HWND,
    s: Scale,
    font: HFONT,
    (x, y, width): (i32, i32, i32),
    edit: HWND,
    scale: &Limit,
) -> HWND {
    let shown = Shown::Allocation { edit, scale: scale.clone() };
    let view = add(dlg, s, font, "", (x, y, width, ALLOCATION_HEIGHT), shown);
    SetWindowLongPtrW(view, GWLP_ID, ALLOCATION as isize);
    view
}

pub unsafe fn facts(dlg: HWND, s: Scale, font: HFONT, (x, y, width): (i32, i32, i32), rows: &[[String; 2]]) -> HWND {
    let text = rows.iter().map(|[name, value]| format!("{name}: {value}")).collect::<Vec<_>>().join("\r\n");
    add(dlg, s, font, &text, (x, y, width, height(rows)), Shown::Facts(rows.to_vec()))
}

unsafe fn draw(view: HWND, dc: HDC, shown: &Shown) {
    let s = Scale(GetDpiForWindow(view) as i32);
    let font = SendMessageW(view, WM_GETFONT, 0, 0) as HFONT;
    let mut all = RECT::default();
    GetClientRect(view, &mut all);
    fill(dc, all, rgb(255, 255, 255));
    match shown {
        Shown::Allocation { edit, scale } => {
            let Some(data) = &scale.allocation else { return };
            let Ok(limit) = scale.parse(&text(*edit)) else {
                draw_text(dc, font, MUTED, all, "Enter a storage limit or Max", false);
                return;
            };
            let caption = data.summary(limit);
            draw_text(dc, font, INK, RECT { bottom: s.px(22), ..all }, &caption, false);
            let top = s.px(27);
            for (left, right, (r, g, b)) in data.segments(limit, all.right) {
                fill(
                    dc,
                    RECT { left, right, top, bottom: top + s.px(graph::METER_HEIGHT) },
                    rgb(r.into(), g.into(), b.into()),
                );
            }
        }

        Shown::Meter { name, value, parts, bold } => {
            let line = RECT { bottom: s.px(26), ..all };
            draw_text(dc, *bold, INK, line, name, false);
            let mut size = SIZE::default();
            let old = SelectObject(dc, font);
            GetTextExtentPoint32W(dc, wide(value).as_ptr(), value.encode_utf16().count() as i32, &mut size);
            SelectObject(dc, old);
            draw_text(dc, font, MUTED, RECT { left: line.right - size.cx, ..line }, value, false);
            if let Some(meter) = parts {
                let color = |(r, g, b): graph::Color| rgb(r.into(), g.into(), b.into());
                let bar = RECT { top: s.px(32), bottom: s.px(32 + graph::METER_HEIGHT), ..all };
                for (left, right, ink) in meter.segments(bar.right) {
                    if right > left {
                        fill(dc, RECT { left, right, ..bar }, color(ink));
                    }
                }
                let mut x = 0;
                for (label, ink, _) in meter.0 {
                    fill(dc, RECT { left: x, right: x + s.px(10), top: s.px(63), bottom: s.px(73) }, color(ink));
                    x += s.px(15);
                    let old = SelectObject(dc, font);
                    GetTextExtentPoint32W(dc, wide(label).as_ptr(), label.encode_utf16().count() as i32, &mut size);
                    SelectObject(dc, old);
                    draw_text(dc, font, MUTED, RECT { left: x, top: s.px(56), bottom: s.px(80), ..all }, label, false);
                    x += size.cx + s.px(20);
                }
            }
        }
        Shown::Facts(rows) => {
            for (i, [name, value]) in rows.iter().enumerate() {
                let i = i as i32;
                let row = RECT { top: s.px(ROW * i), bottom: s.px(ROW * (i + 1)), ..all };
                draw_text(dc, font, MUTED, RECT { right: s.px(VALUES - 8), ..row }, name, false);
                draw_text(dc, font, INK, RECT { left: s.px(VALUES), ..row }, value, false);
                fill(dc, RECT { top: row.bottom - 1, ..row }, LINE);
            }
        }
    }
}

unsafe extern "system" fn facts_proc(view: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, data: usize) -> LRESULT {
    let shown = data as *mut Shown;
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(view, &mut ps);
            let mut all = RECT::default();
            GetClientRect(view, &mut all);
            buffered(dc, &all, |dc| draw(view, dc, &*shown));
            EndPaint(view, &ps);
            0
        }
        WM_PRINTCLIENT => {
            draw(view, w as HDC, &*shown);
            0
        }
        WM_NCDESTROY => {
            RemoveWindowSubclass(view, Some(facts_proc), 0);
            if let Shown::Meter { bold, .. } = *Box::from_raw(shown) {
                DeleteObject(bold);
            }
            DefSubclassProc(view, msg, w, l)
        }
        _ => DefSubclassProc(view, msg, w, l),
    }
}
