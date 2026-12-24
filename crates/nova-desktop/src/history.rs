//! Changes between versions of an index, as rows to show.
use crate::metadata::shown;
use crate::view::{short, size, Action, Tone};
use nova_core::{Change, ChangeKind, Changes, FileEntry};
use std::ops::Range;

/// Changes to hold of a long list, and how close to their end others are read.
pub const PAGE: usize = 300;
pub const MARGIN: usize = 80;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mark {
    Added,
    Changed,
    Removed,
    /// A remark without a color.
    Note,
    /// Reads the changes again once it is selected.
    Retry,
}

impl Mark {
    /// The normal, hot and selected background.
    pub fn tone(self) -> Tone {
        match self {
            Mark::Added => Tone::Green,
            Mark::Changed => Tone::Amber,
            Mark::Removed => Tone::Red,
            _ => Tone::Plain,
        }
    }

    pub fn sign(self) -> &'static str {
        match self {
            Mark::Added => "+",
            Mark::Changed => "~",
            Mark::Removed => "−",
            _ => "",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub mark: Mark,
    pub index_id: Option<String>,
    pub entry_id: Option<u64>,
    pub name: String,
    pub text: String,
    pub fields: Vec<(String, String)>,
}

impl Line {
    pub fn new(mark: Mark, name: impl Into<String>, text: impl Into<String>) -> Self {
        Self { mark, index_id: None, entry_id: None, name: name.into(), text: text.into(), fields: Vec::new() }
    }

    pub fn details(&self) -> String {
        let mut details = self.text.clone();
        for (name, value) in &self.fields {
            details.push_str(&format!("\n{name}: {value}"));
        }
        details
    }
}

/// A list of versions with the changes of the selected one below, or only changes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    /// Name, date, item count and signed version ID. Drafts have no ID.
    pub versions: Vec<[String; 4]>,
    pub selected: usize,
    /// Above the changes.
    pub summary: String,
    pub lines: Lines,
    /// Columns found in the pages read for this version, in order of first appearance.
    pub columns: Vec<String>,
}

impl View {
    /// Rows are newest first. A removed record belongs to the immediately preceding
    /// publication, while a new draft entry has never had a signed address.
    pub fn version_url(&self, line: &Line) -> Option<String> {
        let draft = self.versions.get(self.selected)?[3].is_empty();
        if draft && line.mark == Mark::Added {
            return None;
        }
        let previous = draft || line.mark == Mark::Removed;
        let version = &self.versions.get(self.selected + usize::from(previous))?[3];
        Some(nova_core::version_url(version, line.entry_id?))
    }

    pub fn urls(&self, row: usize) -> Option<Vec<(Action, String)>> {
        let line = self.lines.get(row)?;
        let mut urls = vec![];
        if let Some(root) = &line.index_id {
            urls.push((Action::CopyUrl, nova_core::url(root, None)));
        }
        if let Some(url) = self.version_url(line) {
            if line.index_id.is_none() {
                // The complete version list ends with genesis, whose hash is the permanent ID.
                urls.push((Action::CopyUrl, nova_core::url(&self.versions.last()?[3], line.entry_id)));
            }
            urls.push((Action::CopyVersionUrl, url));
        }
        (!urls.is_empty()).then_some(urls)
    }

    pub fn add_columns(&mut self) {
        // An index may have many unrelated fields. Bound the number of native
        // controls created from peer data. Details always includes every field.
        const MAX_FIELDS: usize = 144;
        let mut known: std::collections::HashSet<_> = self.columns.iter().cloned().collect();
        for line in self.lines.held.iter_mut().chain(&mut self.lines.head) {
            let mut more = 0;
            for (name, _) in &line.fields {
                if known.len() < MAX_FIELDS {
                    if known.insert(name.clone()) {
                        self.columns.push(name.clone());
                    }
                } else if !known.contains(name) {
                    more += 1;
                }
            }
            if more > 0 {
                line.text.push_str(&format!(" (+{more} more)"));
            }
        }
    }

    pub fn cell<'a>(&self, line: &'a Line, column: usize) -> &'a str {
        match column {
            0 => &line.name,
            1 => &line.text,
            _ => self
                .columns
                .get(column - 2)
                .and_then(|header| line.fields.iter().find(|(name, _)| name == header))
                .map_or("", |(_, value)| value.as_str()),
        }
    }
}

/// The changes, of which a long list only holds a part.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lines {
    /// Changes to the index itself.
    pub head: Vec<Line>,
    pub count: usize,
    /// Where the held changes start.
    pub start: usize,
    pub held: Vec<Line>,
    pub tail: Option<Line>,
}

impl Lines {
    pub fn len(&self) -> usize {
        self.head.len() + self.count + usize::from(self.tail.is_some())
    }

    /// Whether lines in view, or close to them, still have to be read.
    pub fn lacks(&self, seen: &Range<usize>) -> bool {
        let place = |i: usize| i.saturating_sub(self.head.len()).min(self.count);
        let near = place(seen.start).saturating_sub(MARGIN)..(place(seen.end) + MARGIN).min(self.count);
        near.start < self.start || near.end > self.start + self.held.len()
    }

    /// None for a line that has not been read yet.
    pub fn get(&self, i: usize) -> Option<&Line> {
        let Some(i) = i.checked_sub(self.head.len()) else { return self.head.get(i) };
        if i >= self.count {
            return self.tail.as_ref().filter(|_| i == self.count);
        }
        self.held.get(i.checked_sub(self.start)?)
    }
}

pub const VERSION_COLUMNS: [&str; 4] = ["Version", "Date", "Items", "Version ID"];
pub const LINE_COLUMNS: [&str; 2] = ["Name", "Change"];

/// What the user did in the lists.
#[derive(Debug, PartialEq)]
pub enum Told {
    Version(usize),
    CopyVersion(usize),
    Line(usize),
    /// These lines are in view.
    Seen(Range<usize>),
}

pub fn date(secs: u64) -> String {
    let time = i64::try_from(secs).ok().and_then(|s| chrono::DateTime::from_timestamp(s, 0));
    time.map(|t| t.with_timezone(&chrono::Local).format("%b %-d, %Y  %H:%M").to_string()).unwrap_or_default()
}

pub fn number(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn count(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", number(n), if n == 1 { one } else { many })
}

/// The size or file count of an entry.
fn amount(f: &FileEntry) -> String {
    match (&f.files, f.index()) {
        (_, Some(_)) => "Index".into(),
        (Some(list), _) => format!("{}  ·  {}", count(list.count, "file", "files"), size(f.size)),
        _ => size(f.size),
    }
}

/// Keep metadata keys distinct from the built-in columns.
fn field_label(name: &str) -> String {
    if matches!(name, "Name" | "Change" | "Files" | "Size" | "Contents" | "Renamed" | "Source" | "Version" | "Metadata")
        || name.starts_with("Field: ")
    {
        format!("Field: {name}")
    } else {
        name.to_owned()
    }
}

/// What differs, with the old and the new value. A side is missing if the field is.
fn differences(a: &FileEntry, b: &FileEntry) -> Vec<(String, Option<String>, Option<String>)> {
    let mut out = vec![];
    if a.name != b.name {
        out.push(("Renamed".into(), Some(a.name.clone()), Some(b.name.clone())));
    }
    let contents = |f: &FileEntry| (f.root.clone(), f.files.as_ref().map(|l| l.root.clone()));
    if let (Some(x), Some(y)) = (a.index(), b.index()) {
        if x.version != y.version {
            let version = |v: &str| Some(short(v).to_owned());
            out.push(("Version".into(), version(&x.version), version(&y.version)));
        }
    } else if contents(a) != contents(b) || a.size != b.size {
        let files = |f: &FileEntry| f.files.as_ref().map(|l| number(l.count));
        if files(a) != files(b) {
            out.push(("Files".into(), files(a), files(b)));
        }
        if a.size != b.size {
            out.push(("Size".into(), Some(size(a.size)), Some(size(b.size))));
        } else {
            out.push(("Contents".into(), None, Some("Changed".into())));
        }
    } else if a.source != b.source {
        let kind = |f: &FileEntry| Some(f.source.as_ref()?.get("kind")?.as_str()?.to_owned());
        out.push(("Source".into(), kind(a), kind(b)));
    }
    let (old, new) = (shown(a), shown(b));
    let find =
        |list: &[crate::metadata::Shown], name: &str| list.iter().find(|s| s.name == name).map(|s| s.value.clone());
    for field in &old {
        let after = find(&new, &field.name);
        if after.as_ref() != Some(&field.value) {
            out.push((field_label(&field.name), Some(field.value.clone()), after));
        }
    }
    for field in new.iter().filter(|f| find(&old, &f.name).is_none()) {
        out.push((field_label(&field.name), None, Some(field.value.clone())));
    }
    if out.is_empty() && a.fields != b.fields {
        out.push(("Metadata".into(), Some("Types".into()), Some("Changed".into())));
    }
    out
}

fn step((name, old, new): (String, Option<String>, Option<String>)) -> (String, String) {
    let value = match (old, new) {
        (Some(old), Some(new)) => format!("{old} → {new}"),
        (None, Some(new)) if name == "Contents" => new,
        (None, Some(new)) => format!("+ {new}"),
        (Some(old), None) => format!("− {old}"),
        _ => "Removed".into(),
    };
    (name, value)
}

const UNAVAILABLE: &str = "No peer that is online has this record";

pub fn line(change: &Change) -> Line {
    let (mark, action) = match change.kind {
        ChangeKind::Added => (Mark::Added, "Added"),
        ChangeKind::Changed => (Mark::Changed, "Changed"),
        ChangeKind::Removed => (Mark::Removed, "Removed"),
    };
    let entry = change.after.as_ref().or(change.before.as_ref());
    let name = entry.map_or_else(|| format!("Entry {}", change.id), |f| f.name.clone());
    let mut row = Line::new(mark, name, action);
    row.entry_id = Some(change.id);
    row.index_id = entry.and_then(|file| file.index()).map(|index| index.index_id);
    if let (Some(a), Some(b)) = (&change.before, &change.after) {
        row.fields = differences(a, b).into_iter().map(step).collect();
    } else if let Some(file) = entry.filter(|_| mark != Mark::Changed) {
        if let Some(index) = file.index() {
            row.fields.push(("Version".into(), short(&index.version).into()));
        } else {
            row.fields.push(("Size".into(), size(file.size)));
            if let Some(list) = &file.files {
                row.fields.push(("Files".into(), number(list.count)));
            }
        }
        row.fields.extend(shown(file).into_iter().map(|s| (field_label(&s.name), s.value)));
    } else {
        row.text = UNAVAILABLE.into();
    }
    row
}

/// What adding an entry to another index copies.
pub fn entry(f: &FileEntry, from: &str) -> String {
    let mut text = format!("{}\n{}\nFrom “{from}”\n", f.name, amount(f));
    for field in shown(f) {
        text.push_str(&format!("\n{}:  {}", field.name, field.value));
    }
    text
}

/// Everything about one change.
pub fn details(change: &Change) -> String {
    if let (Some(a), Some(b)) = (&change.before, &change.after) {
        let none = || "None".to_owned();
        let parts = differences(a, b).into_iter().map(|(name, old, new)| {
            format!("{name}\nBefore:  {}\nAfter:  {}", old.unwrap_or_else(none), new.unwrap_or_else(none))
        });
        return parts.collect::<Vec<_>>().join("\n\n");
    }
    let Some(f) = change.after.as_ref().or(change.before.as_ref()) else { return format!("{UNAVAILABLE}\n") };
    let mut text = format!("{}\nAdded to the index {}\n", amount(f), date(f.added_at));
    for field in shown(f) {
        text.push_str(&format!("\n{}\n{}\n", field.name, field.value));
    }
    if let Some(root) = &f.root {
        text.push_str(&format!("\nBLAKE3\n{root}\n"));
    }
    text
}

/// Changes to the index itself.
pub fn settings(changes: &Changes) -> Vec<Line> {
    let mut lines = vec![];
    if let Some((old, new)) = &changes.renamed {
        lines.push(Line::new(Mark::Changed, "Index name", format!("{old} → {new}")));
    }
    if let Some(pair) = &changes.semantics {
        let (old, new) = pair.as_ref();
        let describe = |v: &nova_core::semantic::Profile| serde_json::to_string(v).unwrap_or_default();
        lines.push(Line::new(
            Mark::Changed,
            "Vocabulary and index metadata",
            format!("{} → {}", describe(old), describe(new)),
        ));
    }
    if let Some((old, new)) = &changes.schema {
        let kind = |t: Option<&nova_core::query::FieldType>| {
            let text = t.and_then(|t| serde_json::to_value(t).ok());
            text.and_then(|t| t.as_str().map(|t| t.replace('_', " ")))
        };
        let names: std::collections::BTreeSet<_> = old.keys().chain(new.keys()).collect();
        let steps = names.into_iter().filter(|n| old.get(*n) != new.get(*n));
        let mut line = Line::new(Mark::Changed, "Metadata schema", "Changed");
        line.fields = steps.map(|n| step((field_label(n), kind(old.get(n)), kind(new.get(n))))).collect();
        lines.push(line);
    }
    lines
}

pub fn summary(changes: &Changes) -> String {
    let parts = [(changes.added, "added"), (changes.changed, "changed"), (changes.removed, "removed")];
    let mut parts: Vec<_> =
        parts.iter().filter(|(n, _)| *n > 0).map(|(n, what)| format!("{} {what}", number(*n))).collect();
    if changes.renamed.is_some() {
        parts.push("renamed".into());
    }
    if changes.semantics.is_some() {
        parts.push("semantic metadata changed".into());
    }
    if changes.schema.is_some() {
        parts.push("schema changed".into());
    }
    if parts.is_empty() {
        "No changes".into()
    } else {
        parts.join("  ·  ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(name: &str, size: u64, fields: serde_json::Value) -> FileEntry {
        FileEntry {
            name: name.into(),
            size,
            root: Some(size.to_string()),
            fields: fields.as_object().unwrap().clone(),
            ..Default::default()
        }
    }

    #[test]
    fn a_removal_links_to_the_preceding_version() {
        let versions = ["", "new", "previous", "first"]
            .map(|id| [String::new(), String::new(), String::new(), id.to_owned()])
            .to_vec();
        let mut view = View { versions, selected: 1, ..Default::default() };
        let removed = Change { id: 5, before: None, after: None, kind: ChangeKind::Removed };
        view.lines.held.push(line(&removed));
        view.lines.count = 1;
        assert_eq!(
            view.urls(0).unwrap(),
            [
                (Action::CopyUrl, nova_core::url("first", Some(5))),
                (Action::CopyVersionUrl, nova_core::version_url("previous", 5)),
            ]
        );
        view.lines.held[0].mark = Mark::Added;
        assert_eq!(view.urls(0).unwrap()[1].1, nova_core::version_url("new", 5));
        view.selected = 0;
        assert_eq!(view.urls(0), None);
    }

    #[test]
    fn a_change_says_what_differs() {
        let old = entry("a.txt", 2, json!({"genre": "Rock", "year": 1984, "live": true}));
        let new = entry("a.txt", 5, json!({"genre": "Jazz", "live": true, "tags": ["late", "night"]}));
        let change = |before: Option<&FileEntry>, after: Option<&FileEntry>, kind| Change {
            kind,
            id: 7,
            before: before.cloned(),
            after: after.cloned(),
        };
        let shown = line(&change(Some(&old), Some(&new), ChangeKind::Changed));
        assert_eq!(shown.mark, Mark::Changed);
        assert_eq!(
            shown.fields,
            [
                ("Size".into(), "2 B → 5 B".into()),
                ("genre".into(), "Rock → Jazz".into()),
                ("year".into(), "− 1984".into()),
                ("tags".into(), "+ late, night".into()),
            ]
        );
        assert!(
            details(&change(Some(&old), Some(&new), ChangeKind::Changed)).contains("year\nBefore:  1984\nAfter:  None")
        );
        let shown = line(&change(None, Some(&old), ChangeKind::Added));
        assert_eq!(
            shown.fields,
            [
                ("Size".into(), "2 B".into()),
                ("genre".into(), "Rock".into()),
                ("live".into(), "Yes".into()),
                ("year".into(), "1984".into()),
            ]
        );
        assert_eq!(line(&change(None, None, ChangeKind::Removed)).name, "Entry 7");
        let types = [entry("a", 1, json!({"n": 1})), entry("a", 1, json!({"n": "1"}))];
        assert!(!line(&change(Some(&types[0]), Some(&types[1]), ChangeKind::Changed)).text.is_empty());
    }

    #[test]
    fn additional_pages_append_columns_without_shifting_earlier_values() {
        let mut view = View::default();
        let added = |fields| {
            line(&Change {
                kind: ChangeKind::Added,
                id: 1,
                before: None,
                after: Some(entry("Music · Live", 2, fields)),
            })
        };
        view.lines.held = vec![added(json!({"genre": "Rock · Jazz"}))];
        view.add_columns();
        assert_eq!(view.cell(&view.lines.held[0], 3), "Rock · Jazz");
        view.lines.held = vec![added(json!({"artist": "A"}))];
        view.add_columns();
        assert_eq!(view.columns, ["Size", "genre", "artist"]);
        assert_eq!(view.cell(&view.lines.held[0], 3), "");
        assert_eq!(view.cell(&view.lines.held[0], 4), "A");
    }

    #[test]
    fn totals_and_settings_are_summed_up() {
        let schema = |text: &str| serde_json::from_str(text).unwrap();
        let changes = Changes {
            added: 1204,
            removed: 1,
            renamed: Some(("A".into(), "B".into())),
            schema: Some((schema(r#"{"year":"number"}"#), schema(r#"{"rating":"number"}"#))),
            ..Default::default()
        };
        assert_eq!(summary(&changes), "1,204 added  ·  1 removed  ·  renamed  ·  schema changed");
        assert_eq!(summary(&Changes::default()), "No changes");
        assert_eq!(
            settings(&changes)[1].fields,
            [("rating".into(), "+ number".into()), ("year".into(), "− number".into())]
        );
        assert_eq!([0, 999, 1000, 1234567].map(number), ["0", "999", "1,000", "1,234,567"]);
    }
}
