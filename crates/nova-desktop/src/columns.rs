//! File lists keep their own layout. A property is identified by its expanded
//! IRI, even if each index uses a different label and storage key for it.
use crate::view::{Catalog, Page, Sort, PROGRESS};
use crate::{layout, metadata};
use nova_core::protocol::Config;
use nova_core::query::{metadata_values, FieldType, Scalar};
use nova_core::{semantic, Hit, Nova};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// A visible heading and the cell it shows. Moving a column must not change
/// which cell is a progress bar, which is a size, or how a click sorts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub title: String,
    pub slot: usize,
}

impl Header {
    pub fn fixed(names: &[&str]) -> Vec<Self> {
        names.iter().enumerate().map(|(slot, &name)| Self { title: name.into(), slot }).collect()
    }

    pub fn right(&self, page: &Page) -> bool {
        self.slot == 2 && *page != Page::Peers
    }

    /// Normal widths in logical pixels, before giving the first column
    /// the rest of the window.
    pub fn width(&self, page: &Page) -> i32 {
        match page {
            Page::Transfers if cfg!(windows) => [140, 105, 181, 92, 96, 93, 103, 132, 96][self.slot],
            Page::Transfers if cfg!(target_os = "macos") => [172, 120, 196, 106, 102, 92, 110, 132, 96][self.slot],
            Page::Transfers => [172, 120, 202, 106, 102, 92, 110, 146, 106][self.slot],
            Page::Peers if cfg!(windows) => [140, 146, 162, 84, 92, 196][self.slot],
            Page::Peers => [180, 150, 160, 84, 96, 210][self.slot],
            _ if self.slot >= FIRST_FIELD => 160,
            _ if cfg!(windows) => [140, 140, 88, 122, 108][self.slot],
            _ => [200, 164, 98, 148, 112][self.slot],
        }
    }
}

pub const FIRST_FIELD: usize = PROGRESS + 1;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Column {
    Name,
    Index,
    Added,
    Size,
    Source,
    Progress,
    Property(String),
    Field(String),
}

impl Column {
    const INDEX_COLUMNS: [Self; FIRST_FIELD] = [Self::Name, Self::Added, Self::Size, Self::Source, Self::Progress];
    const ALL_COLUMNS: [Self; FIRST_FIELD] = [Self::Name, Self::Index, Self::Size, Self::Source, Self::Progress];

    pub fn defaults(scope: Option<&str>) -> [Self; FIRST_FIELD] {
        if scope.is_some() {
            Self::INDEX_COLUMNS
        } else {
            Self::ALL_COLUMNS
        }
    }

    fn builtin(&self) -> Option<(usize, &'static str)> {
        Some(match self {
            Self::Name => (0, "Name"),
            Self::Index => (1, "Index"),
            Self::Added => (1, "Added"),
            Self::Size => (2, "Size"),
            Self::Source => (3, "Source"),
            Self::Progress => (PROGRESS, "Progress"),
            _ => return None,
        })
    }

    fn qualifier(&self) -> String {
        match self {
            Self::Property(iri) => semantic::compact(iri),
            Self::Field(_) => "Local field".into(),
            _ => "File list".into(),
        }
    }

    fn title(&self, labels: &Labels) -> String {
        match self {
            Self::Property(iri) => match labels.get(iri) {
                Some(names) if names.len() == 1 => names.first().unwrap().clone(),
                _ => semantic::property_name(iri),
            },
            Self::Field(key) => line(key),
            _ => self.builtin().unwrap().1.into(),
        }
    }

    fn bind(&self, config: &Config) -> Option<Binding> {
        let profile = &config.semantics;
        let key = match self {
            Self::Property(iri) => profile.alias(iri)?,
            // A local key in one index may represent an unrelated property in another.
            Self::Field(key) if !profile.properties.contains_key(key) => key,
            _ => return None,
        };
        let kind = config.schema.get(key).or_else(|| config.schema.get(&format!("fields.{key}")));
        Some(Binding { key: key.into(), kind: kind.cloned() })
    }
}

fn line(value: &str) -> String {
    value.replace(char::is_control, " ")
}

type Labels = BTreeMap<String, BTreeSet<String>>;

fn labels<'a>(configs: impl Iterator<Item = &'a Config>) -> Labels {
    let mut names = Labels::new();
    for p in configs.flat_map(|c| c.semantics.properties.values()) {
        names.entry(semantic::expand(&p.iri)).or_default().insert(p.display_name());
    }
    names
}

/// Use the familiar name unless two columns would look alike. File list
/// headings keep their names even when a publisher uses the same label.
fn titles(keys: &[Column], names: &Labels) -> Vec<String> {
    let mut titles: Vec<_> = keys.iter().map(|key| key.title(names)).collect();
    let mut seen = HashSet::new();
    let mut repeated = HashSet::new();
    for title in &titles {
        if !seen.insert(title.to_lowercase()) {
            repeated.insert(title.to_lowercase());
        }
    }
    for (title, key) in titles.iter_mut().zip(keys) {
        if key.builtin().is_none() && repeated.contains(&title.to_lowercase()) {
            *title = format!("{title} ({})", key.qualifier());
        }
    }
    titles
}

#[derive(PartialEq)]
struct Binding {
    key: String,
    kind: Option<FieldType>,
}

#[derive(PartialEq)]
pub struct FileColumns {
    pub keys: Vec<Column>,
    pub headers: Vec<Header>,
    /// Only the extra cells, in the order of Row::metrics.
    bindings: BTreeMap<String, Vec<Option<Binding>>>,
}

impl FileColumns {
    fn new(keys: Vec<Column>, configs: &BTreeMap<String, Config>, scope: Option<&str>) -> Self {
        let mut bindings = BTreeMap::new();
        let mut names = Labels::new();
        let fields: Vec<_> = keys.iter().filter(|key| key.builtin().is_none()).collect();
        if !fields.is_empty() {
            let relevant = configs.iter().filter(|(id, _)| scope.is_none_or(|s| s == id.as_str()));
            names = labels(relevant.clone().map(|(_, c)| c));
            for (id, cfg) in relevant {
                bindings.insert(id.clone(), fields.iter().map(|field| field.bind(cfg)).collect());
            }
        }
        let mut next = FIRST_FIELD..;
        let headers = titles(&keys, &names)
            .into_iter()
            .zip(&keys)
            .map(|(title, key)| {
                let slot = key.builtin().map_or_else(|| next.next().unwrap(), |(slot, _)| slot);
                Header { slot, title }
            })
            .collect();
        Self { keys, headers, bindings }
    }

    /// Keep a sort on the same field after a move. Hiding it restores the
    /// order of the user's query.
    pub fn remap_sort(&self, sort: Sort, new: &[Column]) -> Option<Sort> {
        let at = self.headers.iter().position(|h| h.slot == sort.column)?;
        let key = &self.keys[at];
        let pos = new.iter().position(|c| c == key)?;
        let column = key.builtin().map_or_else(
            || FIRST_FIELD + new[..pos].iter().filter(|c| c.builtin().is_none()).count(),
            |(slot, _)| slot,
        );
        Some(Sort { column, ..sort })
    }

    /// Resolve references once for a whole page, outside the native cell
    /// callbacks. An unavailable address remains readable as the original URL.
    fn references<'a>(node: &Nova, values: impl Iterator<Item = &'a Value>) -> BTreeMap<String, String> {
        let urls: BTreeSet<_> = values.filter_map(Value::as_str).filter(|v| v.starts_with("nova:")).collect();
        if urls.is_empty() {
            return BTreeMap::new();
        }
        node.reference_labels(urls.into_iter()).unwrap_or_default()
    }

    pub fn cells(&self, node: &Nova, hits: &[Option<Hit>]) -> Vec<Vec<String>> {
        if self.bindings.is_empty() {
            return Vec::new();
        }
        let rows: Vec<Vec<_>> = hits
            .iter()
            .map(|hit| {
                let Some(hit) = hit else { return vec![] };
                let Some(bindings) = self.bindings.get(&hit.index_id) else { return vec![] };
                bindings
                    .iter()
                    .map(|b| b.as_ref().map_or_else(Vec::new, |b| metadata_values(&hit.file, &b.key)))
                    .collect()
            })
            .collect();
        let labels = Self::references(node, rows.iter().flatten().flatten().copied());
        rows.into_iter()
            .map(move |cells| {
                cells
                    .into_iter()
                    .map(|values| {
                        let texts = values.into_iter().map(|value| {
                            if let Some(name) = value.as_str().and_then(|s| labels.get(s)) {
                                return line(name);
                            }
                            line(&metadata::plain(value).unwrap_or_else(|| value.to_string()))
                        });
                        texts.collect::<Vec<_>>().join(", ")
                    })
                    .collect()
            })
            .collect()
    }

    /// One key per match. Use the same typed comparison and choice of min/max
    /// for lists as a Nova query, sorting references by the displayed names.
    pub fn sort_keys(&self, node: &Nova, hits: &[Option<Hit>], sort: Sort) -> Vec<(bool, Option<Scalar>)> {
        let rows: Vec<_> = hits
            .iter()
            .map(|hit| {
                let hit = hit.as_ref()?;
                let b = self.bindings.get(&hit.index_id)?.get(sort.column - FIRST_FIELD)?.as_ref()?;
                Some((metadata_values(&hit.file, &b.key), b.kind.as_ref()))
            })
            .collect();
        let labels = Self::references(node, rows.iter().flatten().flat_map(|(v, _)| v.iter().copied()));
        rows.into_iter()
            .map(|row| {
                let key = row.and_then(|(values, kind)| {
                    let keys = values.into_iter().map(|v| {
                        if let Some(name) = v.as_str().and_then(|s| labels.get(s)) {
                            Scalar::Text(name.to_lowercase())
                        } else {
                            Scalar::value(v, kind).unwrap_or_else(|| Scalar::Text(v.to_string().to_lowercase()))
                        }
                    });
                    if sort.descending {
                        keys.max()
                    } else {
                        keys.min()
                    }
                });
                // Missing values go last in both directions.
                (key.is_none() != sort.descending, key)
            })
            .collect()
    }
}

/// Built alongside the catalog so cached pages, searches and later batches
/// all see the same vocabulary and column order.
#[derive(PartialEq)]
pub struct FileLists {
    library: FileColumns,
    index: FileColumns,
    custom: BTreeMap<String, FileColumns>,
}

impl FileLists {
    pub fn read<'a>(node: &Nova, ids: impl Iterator<Item = &'a str>, unreadable: &HashSet<String>) -> Self {
        let mut saved = layout::columns(node.directory());
        let ids: BTreeSet<_> = ids.collect();
        saved.retain(|id, keys| {
            let library = id == "library";
            let mut seen = HashSet::new();
            keys.retain(|key| {
                let valid = match key {
                    Column::Index => library,
                    Column::Added => !library,
                    Column::Property(iri) => semantic::is_iri(iri),
                    Column::Field(name) => !name.trim().is_empty(),
                    _ => true,
                };
                valid && seen.insert(key.clone())
            });
            (library || ids.contains(id.as_str())) && !keys.is_empty()
        });
        let needs_config = |id: &str| saved.get(id).is_some_and(|keys| keys.iter().any(|c| c.builtin().is_none()));
        let all = needs_config("library");
        let configs: BTreeMap<_, _> = ids
            .into_iter()
            .filter(|id| !unreadable.contains(*id) && (all || needs_config(id)))
            .filter_map(|id| Some((id.to_owned(), node.index_config(id).ok()?)))
            .collect();
        let library = saved.remove("library").unwrap_or_else(|| Column::ALL_COLUMNS.into());
        let custom = saved
            .into_iter()
            .map(|(id, keys)| {
                let columns = FileColumns::new(keys, &configs, Some(&id));
                (id, columns)
            })
            .collect();
        Self {
            library: FileColumns::new(library, &configs, None),
            index: FileColumns::new(Column::INDEX_COLUMNS.into(), &configs, None),
            custom,
        }
    }

    pub fn get(&self, scope: Option<&str>) -> &FileColumns {
        match scope {
            None => &self.library,
            Some(id) => self.custom.get(id).unwrap_or(&self.index),
        }
    }
}

pub const ACTIONS: [&str; 3] = ["Move up", "Move down", "Restore defaults"];
pub const FILTER: &str = "Find a column, property or index";
pub const HINT: &str = "Check the columns to show, in left-to-right order.";

pub struct Choice {
    key: Column,
    pub cells: [String; 3],
    pub checked: bool,
    search: String,
}

/// The dialog edits a draft. Filtering never clears a check or changes the
/// saved order. All three native lists use the same visible row numbers.
pub struct Picker {
    pub headings: [&'static str; 3],
    choices: Vec<Choice>,
    shown: Vec<usize>,
    defaults: [Column; FIRST_FIELD],
}

impl Picker {
    pub fn read(node: &Nova, catalog: &Catalog, page: &Page) -> Result<Self, String> {
        let scope = page.scope();
        let mut actual = if scope.is_some_and(|id| catalog.unreadable.contains(id)) {
            BTreeMap::new()
        } else {
            node.local_metadata_keys(scope)?
        };
        let mut names = Labels::new();
        let mut aliases = Labels::new();
        let mut sources = BTreeMap::<Column, BTreeSet<String>>::new();
        let own = catalog.own.iter().map(|i| (&i.id, &i.name));
        let followed = catalog.followed.iter().map(|i| (&i.index_id, &i.name));
        for (id, name) in own.chain(followed).filter(|(id, _)| scope.is_none_or(|s| s == *id)) {
            if catalog.unreadable.contains(id) {
                continue;
            }
            let cfg = match node.index_config(id) {
                Ok(cfg) => cfg,
                Err(e) if scope.is_some() => return Err(e),
                Err(_) => continue,
            };
            let declared = cfg.schema.keys().map(|k| k.strip_prefix("fields.").unwrap_or(k).to_owned());
            let keys = actual.remove(id).into_iter().flatten().chain(declared);
            for local in keys {
                if local.trim().is_empty() {
                    continue;
                }
                let key = if let Some(p) = cfg.semantics.properties.get(&local) {
                    let iri = semantic::expand(&p.iri);
                    names.entry(iri.clone()).or_default().insert(p.display_name());
                    if scope.is_none() {
                        aliases.entry(iri.clone()).or_default().insert(local.clone());
                    }
                    Column::Property(iri)
                } else {
                    Column::Field(local.clone())
                };
                let source = if scope.is_some() { &local } else { name };
                sources.entry(key).or_default().insert(line(source));
            }
        }
        let defaults = Column::defaults(scope);
        let current = &catalog.columns.get(scope).keys;
        // A previously chosen field may be temporarily unavailable. It
        // remains possible to hide it or keep its place for a later update.
        let mut keys = current.clone();
        let mut seen: BTreeSet<_> = current.iter().cloned().collect();
        keys.extend(defaults.iter().filter(|c| seen.insert((*c).clone())).cloned());
        let mut others: Vec<_> = sources.keys().filter(|c| !seen.contains(c)).cloned().collect();
        others.sort_by_cached_key(|c| c.title(&names).to_lowercase());
        keys.extend(others);

        let choices = titles(&keys, &names)
            .into_iter()
            .zip(keys)
            .enumerate()
            .map(|(i, (title, key))| {
                let mut detail = key.qualifier();
                if let Column::Property(iri) = &key {
                    if let Some(labels) = names.get(iri).filter(|names| names.len() > 1) {
                        detail.push_str(&format!(" · {}", labels.iter().cloned().collect::<Vec<_>>().join(", ")));
                    }
                }
                let source = match sources.remove(&key) {
                    Some(list) => list.into_iter().collect::<Vec<_>>().join(", "),
                    None if key.builtin().is_none() => "Unavailable".into(),
                    _ => String::new(),
                };
                let cells = [title, detail, source];
                let mut search = cells.join(" ").to_lowercase();
                if let Column::Property(iri) = &key {
                    for term in std::iter::once(iri).chain(aliases.get(iri).into_iter().flatten()) {
                        search.push(' ');
                        search.push_str(&term.to_lowercase());
                    }
                }
                Choice { key, cells, checked: i < current.len(), search }
            })
            .collect::<Vec<_>>();
        let headings = ["Column", "Property", if scope.is_some() { "Local field" } else { "Indexes" }];
        Ok(Self { headings, shown: (0..choices.len()).collect(), choices, defaults })
    }

    pub fn rows(&self) -> impl ExactSizeIterator<Item = &Choice> {
        self.shown.iter().map(|&i| &self.choices[i])
    }

    pub fn filter(&mut self, text: &str) {
        let text = text.trim().to_lowercase();
        self.shown = self
            .choices
            .iter()
            .enumerate()
            .filter_map(|(i, choice)| choice.search.contains(&text).then_some(i))
            .collect();
    }

    pub fn check(&mut self, row: usize, checked: bool) {
        if let Some(&i) = self.shown.get(row) {
            self.choices[i].checked = checked;
        }
    }

    /// Show the full list so a filtered match can be moved relative to all
    /// the checked columns. Return the selection in the unfiltered list.
    pub fn action(&mut self, button: usize, row: Option<usize>) -> Option<usize> {
        let selected = row.and_then(|i| self.shown.get(i).copied());
        self.shown = (0..self.choices.len()).collect();
        if button == 2 {
            self.choices.sort_by_cached_key(|c| {
                (self.defaults.iter().position(|k| k == &c.key).unwrap_or(usize::MAX), c.cells[0].to_lowercase())
            });
            for c in &mut self.choices {
                c.checked = c.key.builtin().is_some();
            }
            return Some(0);
        }
        let i = selected?;
        if !self.choices[i].checked {
            return Some(i);
        }
        let checked = |&r: &usize| self.choices[r].checked;
        let other = if button == 0 { (0..i).rev().find(checked) } else { (i + 1..self.choices.len()).find(checked) }
            .unwrap_or(i);
        let choice = self.choices.remove(i);
        self.choices.insert(other, choice);
        Some(other)
    }

    pub fn selected(&self) -> Vec<Column> {
        self.choices.iter().filter(|c| c.checked).map(|c| c.key.clone()).collect()
    }
}

#[cfg(test)]
mod tests;
