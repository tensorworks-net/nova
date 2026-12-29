//! How the window is arranged. It is kept between starts.
use crate::columns::Column;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const SIDEBAR: i32 = 188;
pub const NARROWEST: i32 = 140;
pub const WIDEST: i32 = 480;
/// What a page needs. The smallest window has this beside the usual sidebar.
pub const CONTENT: i32 = 756;
/// The section for a preview, and how narrow it and the page beside it can get.
pub const PREVIEW: i32 = 460;
pub const PREVIEW_NARROWEST: i32 = 280;
pub const SQUEEZED: i32 = 580;
const FILE: &str = "layout.json";

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Layout {
    sidebar: Option<i32>,
    preview: Option<i32>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    columns: BTreeMap<String, Vec<Column>>,
}

/// The width of the sidebar in a window of this width. A small window only squeezes it for a while.
#[cfg(any(windows, test))]
pub fn sidebar(wanted: i32, window: i32) -> i32 {
    wanted.clamp(NARROWEST, (window - CONTENT).clamp(SIDEBAR, WIDEST))
}

/// The width of a preview in a window of this width.
#[cfg(any(windows, test))]
pub fn preview(wanted: i32, window: i32) -> i32 {
    wanted.clamp(PREVIEW_NARROWEST, (window - SIDEBAR - SQUEEZED).max(PREVIEW_NARROWEST))
}

fn read(profile: &Path) -> Layout {
    let bytes = std::fs::read(profile.join(FILE)).ok();
    bytes.and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

fn write(profile: &Path, layout: &Layout) -> std::io::Result<()> {
    let file = tempfile::NamedTempFile::new_in(profile)?;
    serde_json::to_writer(&file, layout)?;
    file.persist(profile.join(FILE))?;
    Ok(())
}

pub fn columns(profile: &Path) -> BTreeMap<String, Vec<Column>> {
    read(profile).columns
}

pub fn save_columns(profile: &Path, scope: Option<&str>, columns: Vec<Column>) -> Result<(), String> {
    let mut layout = read(profile);
    let key = scope.unwrap_or("library");
    if columns == Column::defaults(scope) {
        layout.columns.remove(key);
    } else {
        layout.columns.insert(key.to_owned(), columns);
    }
    write(profile, &layout).map_err(|e| format!("Could not save the column layout. {e}"))
}

pub fn load(profile: &Path) -> i32 {
    read(profile).sidebar.unwrap_or(SIDEBAR).clamp(NARROWEST, WIDEST)
}

pub fn save(profile: &Path, sidebar: i32) {
    if let Err(error) = write(profile, &Layout { sidebar: Some(sidebar), ..read(profile) }) {
        eprintln!("Window layout: {error}");
    }
}

/// What a window did to make room for a preview: how much wider it became, its width then, and its left edge
/// before and after.
#[derive(Clone, Copy)]
pub struct Grown {
    pub more: i32,
    pub width: i32,
    pub from: i32,
    pub to: i32,
}

impl Grown {
    /// The left edge and the width to go back to, unless the user changed the size since. Window managers can place
    /// a window a little off, for its frame.
    pub fn back(self, left: i32, width: i32) -> Option<(i32, i32)> {
        (width == self.width).then(|| (if (left - self.to).abs() < 16 { self.from } else { left }, width - self.more))
    }
}

pub fn load_preview(profile: &Path) -> i32 {
    read(profile).preview.unwrap_or(PREVIEW).max(PREVIEW_NARROWEST)
}

pub fn save_preview(profile: &Path, preview: i32) {
    if let Err(error) = write(profile, &Layout { preview: Some(preview), ..read(profile) }) {
        eprintln!("Window layout: {error}");
    }
}

#[test]
fn a_window_goes_back_to_where_it_was() {
    let grown = Grown { more: 460, width: 1600, from: 700, to: 320 };
    assert_eq!(grown.back(318, 1600), Some((700, 1140)));
    // The user moved it, or changed its size.
    assert_eq!(grown.back(50, 1600), Some((50, 1140)));
    assert_eq!(grown.back(320, 1500), None);
}

#[test]
fn the_sidebar_keeps_its_width_and_leaves_room_for_the_page() {
    assert_eq!([0, 200, 900].map(|w| sidebar(w, 1140)), [NARROWEST, 200, 1140 - CONTENT]);
    assert_eq!([sidebar(400, 800), sidebar(400, 4000), sidebar(900, 4000)], [SIDEBAR, 400, WIDEST]);
    assert_eq!([0, 300, 900].map(|w| preview(w, 1140)), [PREVIEW_NARROWEST, 300, 1140 - SIDEBAR - SQUEEZED]);
    let dir = tempfile::tempdir().unwrap();
    assert_eq!((load(dir.path()), load_preview(dir.path())), (SIDEBAR, PREVIEW));
    save(dir.path(), 260);
    save_preview(dir.path(), 700);
    assert_eq!((load(dir.path()), load_preview(dir.path())), (260, 700));
    save(dir.path(), 270);
    assert_eq!((load(dir.path()), load_preview(dir.path())), (270, 700));
    std::fs::write(dir.path().join(FILE), "{\"sidebar\":100000}").unwrap();
    assert_eq!((load(dir.path()), load_preview(dir.path())), (WIDEST, PREVIEW));
    std::fs::write(dir.path().join(FILE), "not json").unwrap();
    assert_eq!(load(dir.path()), SIDEBAR);
}
