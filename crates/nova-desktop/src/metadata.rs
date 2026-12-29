//! Metadata as rows, for the editor and for the table below a file list.
use crate::filters;
use nova_core::query::{is_date, FieldType, Query, Schema};
use nova_core::semantic::{self, Profile, VOCABULARY};
use nova_core::FileEntry;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// What a table in a form edits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Table {
    /// Fields with a type and a value.
    Values,
    /// Field types of an index, without values.
    Types,
    /// Conditions of a search.
    Filters,
}

const TEXT: usize = 0;
const NUMBER: usize = 1;
pub const YES_NO: usize = 2;
const DATE: usize = 3;
const LIST: usize = 4;
const JSON: usize = 5;
pub const REFERENCE: usize = 6;
/// Options of a yes or no value. A blank one is left out.
pub const ANSWERS: [&str; 3] = ["", "Yes", "No"];
const TYPES: [FieldType; 9] = [
    FieldType::Text,
    FieldType::Keyword,
    FieldType::Integer,
    FieldType::Unsigned,
    FieldType::Number,
    FieldType::Boolean,
    FieldType::Date,
    FieldType::Timestamp,
    FieldType::Reference,
];

impl Table {
    /// The kinds to choose from in a row that has this one.
    pub fn kinds(self, now: usize) -> Vec<(usize, &'static str)> {
        let all: &[&str] = match self {
            Table::Filters => return filters::kinds(now),
            Table::Values => &["Text", "Number", "Yes / No", "Date", "List", "JSON", "Reference"],
            Table::Types => &[
                "Text",
                "Keyword",
                "Integer",
                "Integer, 0 or more",
                "Number",
                "Yes / No",
                "Date",
                "Date and time",
                "Reference",
            ],
        };
        all.iter().copied().enumerate().collect()
    }

    /// The headings of its columns.
    pub fn headings(self) -> [&'static str; 3] {
        match self {
            Table::Filters => ["Field", "Condition", "Value"],
            _ => ["Property", "Type", "Value"],
        }
    }

    pub fn add_label(self) -> &'static str {
        if self == Table::Filters {
            "+ Add filter"
        } else {
            "Add property"
        }
    }

    pub fn name_hint(self) -> &'static str {
        if self == Table::Filters {
            filters::FIELD_HINT
        } else {
            self.headings()[0]
        }
    }

    #[cfg(not(windows))]
    pub fn remove_label(self) -> &'static str {
        if self == Table::Filters {
            "Remove filter"
        } else {
            "Remove"
        }
    }

    pub fn has_values(self) -> bool {
        self != Table::Types
    }

    pub fn has_answers(self, kind: usize) -> bool {
        match self {
            Table::Values => kind == YES_NO,
            Table::Types => false,
            Table::Filters => filters::has_answers(kind),
        }
    }

    /// Shown in an empty value box.
    pub fn example(self, kind: usize) -> &'static str {
        match kind {
            _ if !self.has_values() => "",
            _ if self == Table::Filters => filters::example(kind),
            REFERENCE => "https://… or nova:…",
            NUMBER => "8.5",
            DATE => "2026-01-31",
            LIST => "Separate with commas",
            JSON => r#"{"name": "value"}"#,
            _ => "",
        }
    }
}

/// Labels are UI text. The editor returns a local key for an existing mapping,
/// or a predicate for a property that will be bound on save.
#[derive(Clone, Debug)]
pub struct Pick {
    pub label: String,
    pub key: String,
    pub kind: usize,
    pub iri: String,
    /// Values to pick from, each with its label.
    pub values: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub struct Picks(pub(crate) Vec<Pick>);

impl Picks {
    pub fn new(table: Table, rows: &[Entry], profile: Option<&Profile>) -> Self {
        let mut options = Vec::new();
        let mut push = |key: &str, label: String, iri: &str, kind: usize| {
            options.push(Pick { label, key: key.into(), kind, iri: iri.into(), values: vec![] });
        };
        if let Some(profile) = profile {
            for (key, property) in &profile.properties {
                let kind = rows.iter().find(|r| r.name == *key).map_or(TEXT, |r| r.kind);
                push(key, property.display_name(), &property.iri, kind);
            }
        }
        if table.has_values() {
            for (iri, kind) in VOCABULARY {
                if profile.is_none_or(|p| p.alias(iri).is_none()) {
                    let key = rows
                        .iter()
                        .find(|r| semantic::expand(&r.name) == semantic::expand(iri))
                        .map_or(*iri, |r| r.name.as_str());
                    push(key, semantic::property_name(iri), iri, value_kind(kind));
                }
            }
        }
        // Avoid confusing a raw field or a different predicate with the same display name.
        let mut labels = std::collections::HashSet::new();
        let mut repeated = std::collections::HashSet::new();
        for row in rows {
            if !options.iter().any(|p| p.key == row.name) {
                labels.insert(row.name.to_lowercase());
            }
        }
        for p in &options {
            if !labels.insert(p.label.to_lowercase()) {
                repeated.insert(p.label.to_lowercase());
            }
        }
        for p in &mut options {
            if repeated.contains(&p.label.to_lowercase()) {
                let compact = semantic::PREFIXES
                    .iter()
                    .find_map(|(prefix, base)| p.iri.strip_prefix(base).map(|part| format!("{prefix}:{part}")));
                let qualified = format!("{} ({})", p.label, compact.as_deref().unwrap_or(&p.iri));
                p.label = qualified.clone();
                for i in 2.. {
                    if labels.insert(p.label.to_lowercase()) {
                        break;
                    }
                    p.label = format!("{qualified} {i}");
                }
            }
        }
        for row in rows.iter().filter(|r| !r.name.is_empty()) {
            if !options.iter().any(|p| p.key == row.name) {
                options.push(Pick {
                    label: row.name.clone(),
                    key: row.name.clone(),
                    kind: row.kind,
                    iri: String::new(),
                    values: vec![],
                });
            }
        }
        options.sort_by(|a, b| a.label.cmp(&b.label));
        Self(options)
    }

    pub fn options(&self) -> &[Pick] {
        &self.0
    }
    pub fn find(&self, key: &str) -> Option<&Pick> {
        self.0
            .iter()
            .find(|p| p.key == key || (semantic::is_property(key) && semantic::expand(key) == semantic::expand(&p.iri)))
    }
    pub fn label<'a>(&'a self, key: &'a str) -> &'a str {
        self.find(key).map_or(key, |p| &p.label)
    }
    pub fn key(&self, label: &str) -> String {
        self.0.iter().find(|p| p.label == label).map_or_else(|| label.to_owned(), |p| p.key.clone())
    }
}

impl Pick {
    pub fn value_label<'a>(&'a self, value: &'a str) -> &'a str {
        self.values.iter().find(|(v, _)| v == value).map_or(value, |(_, label)| label)
    }
    pub fn value(&self, label: &str) -> String {
        self.values.iter().find(|(_, l)| l == label).map_or(label, |(value, _)| value).to_owned()
    }
}

fn value_kind(kind: &FieldType) -> usize {
    match kind {
        FieldType::Text | FieldType::Keyword => TEXT,
        FieldType::Integer | FieldType::Unsigned | FieldType::Number => NUMBER,
        FieldType::Boolean => YES_NO,
        FieldType::Reference => REFERENCE,
        FieldType::Date | FieldType::Timestamp => DATE,
    }
}

/// A row of the editor, as typed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub kind: usize,
    pub value: String,
}

/// Forms pass values as text, so rows travel as JSON.
pub fn encode(rows: &[Entry]) -> String {
    serde_json::to_string(rows).unwrap()
}

/// There is always a row to type in.
pub fn decode(text: &str) -> Vec<Entry> {
    let rows: Vec<Entry> = serde_json::from_str(text).unwrap_or_default();
    if rows.is_empty() {
        vec![Entry::default()]
    } else {
        rows
    }
}

fn read(kind: usize, text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    match kind {
        REFERENCE if nova_core::semantic::is_iri(trimmed) => Ok(trimmed.into()),
        REFERENCE => Err("enter an absolute resource identifier.".into()),
        NUMBER => match serde_json::from_str(trimmed) {
            Ok(Value::Number(n)) if n.is_f64() && !trimmed.contains(['.', 'e', 'E']) => {
                Err("this number is too large. Use Text to keep every digit.".into())
            }
            Ok(Value::Number(n)) => Ok(Value::Number(n)),
            _ => Err("enter a number such as 8 or 8.5.".into()),
        },
        YES_NO => match trimmed {
            "Yes" => Ok(true.into()),
            "No" => Ok(false.into()),
            _ => Err("choose Yes or No.".into()),
        },
        DATE if is_date(trimmed) => Ok(trimmed.into()),
        DATE => Err("enter a date such as 2026-01-31.".into()),
        LIST => Ok(trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()).collect()),
        JSON => serde_json::from_str(trimmed).map_err(|e| format!("this is not valid JSON. {e}")),
        _ => Ok(text.into()),
    }
}

/// Show a value in the simplest way that keeps it as it is.
fn entry(name: &str, value: &Value, wanted: Option<&FieldType>) -> Entry {
    let (kind, text) = match value {
        Value::Bool(yes) => (YES_NO, ANSWERS[if *yes { 1 } else { 2 }].to_owned()),
        Value::Number(n) => (NUMBER, n.to_string()),
        Value::String(s) if wanted == Some(&FieldType::Reference) => (REFERENCE, s.clone()),
        Value::String(s) => {
            let text = matches!(wanted, Some(FieldType::Text | FieldType::Keyword)) || !is_date(s);
            (if text { TEXT } else { DATE }, s.clone())
        }
        Value::Array(items) => (LIST, items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")),
        _ => (JSON, String::new()),
    };
    // A box has one line, and a blank one leaves the field out.
    let same = !text.trim().is_empty() && !text.contains(char::is_control) && read(kind, &text).as_ref() == Ok(value);
    let (kind, value) = if same { (kind, text) } else { (JSON, value.to_string()) };
    Entry { name: name.into(), kind, value }
}

/// The fields as rows, followed by the other fields of the schema to fill in.
pub fn rows(fields: &Map<String, Value>, schema: &Schema) -> Vec<Entry> {
    let typed = |name: &str| schema.get(name).or_else(|| schema.get(&format!("fields.{name}")));
    let mut rows: Vec<_> = fields.iter().map(|(name, value)| entry(name, value, typed(name))).collect();
    for (key, kind) in schema {
        let name = key.strip_prefix("fields.").unwrap_or(key);
        let known = |name: &str| fields.contains_key(name);
        // A name with a dot can be a value inside another field.
        if known(name) || name.split_once('.').is_some_and(|(parent, _)| known(parent)) {
            continue;
        }
        let kind = value_kind(kind);
        rows.push(Entry { name: name.into(), kind, value: String::new() });
    }
    rows
}

/// Read typed rows. Rows without a value are left out. `old` has the names that stay as they are.
pub fn fields(rows: &[Entry], old: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut fields = Map::new();
    for row in rows.iter().filter(|r| !r.value.trim().is_empty()) {
        let name = if old.contains_key(&row.name) { &row.name } else { row.name.trim() };
        if name.is_empty() && !old.contains_key(name) {
            return Err(format!("Enter a name for the value “{}”.", row.value.trim()));
        }
        let value = read(row.kind, &row.value).map_err(|e| format!("{name}: {e}"))?;
        if fields.insert(name.to_owned(), value).is_some() {
            return Err(format!("There are two fields named “{name}”. Use a list for several values."));
        }
    }
    Ok(fields)
}

pub fn type_rows(schema: &Schema) -> Vec<Entry> {
    let row = |(name, kind): (&String, &FieldType)| Entry {
        name: name.clone(),
        kind: TYPES.iter().position(|t| t == kind).unwrap_or_default(),
        value: String::new(),
    };
    schema.iter().map(row).collect()
}

pub fn types(rows: &[Entry]) -> Result<Schema, String> {
    let mut schema = Schema::new();
    for row in rows.iter().filter(|r| !r.name.trim().is_empty()) {
        let name = row.name.trim();
        if schema.insert(name.into(), TYPES[row.kind].clone()).is_some() {
            return Err(format!("There are two fields named “{name}”."));
        }
    }
    Ok(schema)
}

pub const FIELD_COLUMNS: [&str; 2] = ["Property", "Value"];

/// The exact RDF statement stays independent of the display label and any version notes.
#[derive(Clone, Debug, PartialEq)]
pub enum Export {
    Full,
    Key(String),
    Link { subject: String, predicate: String, object: String },
}

impl Export {
    pub fn jsonld(&self, node: &nova_core::Nova, hit: &nova_core::Hit) -> Result<String, String> {
        match self {
            Self::Full => node.entry_jsonld(hit, None),
            Self::Key(key) => node.entry_jsonld(hit, Some(key)),
            Self::Link { subject, predicate, object } => {
                let value = serde_json::json!([{"@id":subject,(predicate):[{"@id":object}]}]);
                serde_json::to_string_pretty(&value).map_err(|e| e.to_string())
            }
        }
    }
}

/// A row of the table that shows metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    pub export: Option<Export>,
    pub name: String,
    pub property: String,
    pub value: String,
    /// Finds entries with the same value.
    pub query: Option<String>,
    /// The addresses in the metadata, where the value has the names of what they lead to.
    pub urls: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Act {
    Open,
    Search,
    Copy,
    CopyUrl,
    Relationship(u64),
    FullMetadata(u64),
    Edit,
}

impl Act {
    pub fn label(self) -> &'static str {
        match self {
            Act::Open => "Open Nova link",
            Act::Search => "Search for this value",
            Act::Copy => "Copy value",
            Act::CopyUrl => "Copy URL",
            Act::Relationship(_) => "Copy semantic relationship",
            Act::FullMetadata(_) => "Copy full metadata",
            Act::Edit => "Edit metadata",
        }
    }
}

impl Shown {
    pub fn field(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            export: None,
            name: name.into(),
            value: value.into(),
            property: String::new(),
            query: None,
            urls: vec![],
        }
    }

    /// The one Nova address that this value is.
    pub fn link(&self) -> Option<&str> {
        let url = match &self.urls[..] {
            [] => &self.value,
            [url] => url,
            _ => return None,
        };
        (nova_core::parse_url(url).is_some() || nova_core::parse_version_url(url).is_some()).then_some(url)
    }

    pub fn acts(&self, own: bool, selection: u64) -> Vec<Act> {
        let open = self.link().map(|_| Act::Open);
        let url = (!self.urls.is_empty()).then_some(Act::CopyUrl);
        let search = self.query.is_some().then_some(Act::Search);
        let relationship =
            matches!(self.export, Some(Export::Link { .. } | Export::Key(_))).then_some(Act::Relationship(selection));
        let full = self.export.is_some().then_some(Act::FullMetadata(selection));
        open.into_iter()
            .chain(search)
            .chain([Act::Copy])
            .chain(url)
            .chain(relationship)
            .chain(full)
            .chain(own.then_some(Act::Edit))
            .collect()
    }

    pub fn relationship(&self, selection: u64) -> crate::controller::Event {
        crate::controller::Event::CopyMetadata(
            selection,
            self.export.clone().expect("relationship menu requires a property"),
        )
    }

    /// What a double click does.
    pub fn main(&self, own: bool) -> Act {
        match self.query {
            _ if self.link().is_some() => Act::Open,
            _ if own => Act::Edit,
            Some(_) => Act::Search,
            None => Act::Copy,
        }
    }

    /// The value on one line.
    pub fn line(&self) -> String {
        self.value.split(char::is_control).collect::<Vec<_>>().join(" ")
    }
}

pub(crate) fn plain(value: &Value) -> Option<String> {
    match value {
        Value::Bool(yes) => Some(if *yes { "Yes" } else { "No" }.into()),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// A search for all of these values. None if search could not express them.
fn query(file: &FileEntry, name: &str, values: &[&Value]) -> Option<String> {
    let reserved = matches!(name, "name" | "id" | "size" | "added_at");
    let key = if reserved { format!("fields.{name}") } else { name.to_owned() };
    let finds = |query: &String| {
        let parsed = Query::parse(query, &Schema::new());
        parsed.is_ok_and(|q| {
            q.words.is_empty() && q.filters.len() == 1 && q.filters[0].field == key && q.matches(file, &Schema::new())
        })
    };
    let terms = values.iter().map(|value| {
        let text = value.as_str().map_or_else(|| value.to_string(), String::from);
        [format!("{key}={text}"), format!("{key}=\"{text}\"")].into_iter().find(finds)
    });
    let terms = terms.collect::<Option<Vec<_>>>().filter(|t| !t.is_empty())?.join(" ");
    Query::parse(&terms, &Schema::new()).is_ok().then_some(terms)
}

/// Fields of an entry. Values inside other fields get a name with dots, as in searches.
pub fn shown(file: &FileEntry) -> Vec<Shown> {
    fn add(file: &FileEntry, root: &str, name: String, value: &Value, out: &mut Vec<Shown>) {
        if let Some(map) = value.as_object().filter(|m| !m.is_empty()) {
            for (key, value) in map {
                add(file, root, format!("{name}.{key}"), value, out);
            }
            return;
        }
        let items = value.as_array().map_or_else(|| vec![value], |items| items.iter().collect());
        let texts = items.iter().map(|v| plain(v)).collect::<Option<Vec<_>>>().filter(|t| !t.is_empty());
        let query = texts.as_ref().and_then(|_| query(file, &name, &items));
        out.push(Shown {
            export: Some(Export::Key(root.into())),
            name,
            property: String::new(),
            value: texts.map_or_else(|| value.to_string(), |t| t.join(", ")),
            query,
            urls: vec![],
        });
    }
    let mut out = vec![];
    for (name, value) in &file.fields {
        add(file, name, name.clone(), value, &mut out);
    }
    out
}

fn apply_properties(file: &FileEntry, cfg: &nova_core::protocol::Config, fields: &mut [Shown]) {
    for field in fields {
        if let Some(p) = cfg.semantics.properties.get(&field.name) {
            let iri = nova_core::semantic::expand(&p.iri);
            if let Some(raw) = file.fields.get(&field.name) {
                let values = raw.as_array().map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(raw));
                let mapped = values
                    .iter()
                    .map(|v| {
                        let token = match v.as_str() {
                            Some(text) if text.contains(char::is_whitespace) => {
                                format!("{}{}{}", '"', text, '"')
                            }
                            Some(text) => text.to_owned(),
                            None => v.to_string(),
                        };
                        format!("<{iri}>={token}")
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                field.query = cfg
                    .parse_query(&mapped)
                    .ok()
                    .filter(|q| {
                        !values.is_empty()
                            && q.words.is_empty()
                            && q.filters.len() == values.len()
                            && q.matches(file, &cfg.schema)
                    })
                    .map(|_| mapped);
            }
            field.name = p.display_name();
            field.property = iri;
        }
    }
}

fn texts(value: &Value) -> impl Iterator<Item = &str> {
    value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice).iter().filter_map(Value::as_str)
}

/// Show the names of entries and indexes in place of their addresses.
fn name_references(file: &FileEntry, labels: &BTreeMap<String, String>, fields: &mut [Shown]) {
    for field in fields {
        let Some(raw) = file.fields.get(&field.name) else { continue };
        if texts(raw).any(|url| labels.contains_key(url)) {
            let names = texts(raw).map(|url| labels.get(url).map_or(url, String::as_str));
            field.value = names.collect::<Vec<_>>().join(", ");
            field.urls = texts(raw).map(String::from).collect();
        }
    }
}

fn reference_title(url: &str) -> String {
    if let Some((id, entry)) = nova_core::parse_url(url) {
        let index = format!("Index {}…", &id[..8]);
        return entry.map_or_else(|| index.clone(), |n| format!("Entry {n}  ·  {index}"));
    }
    if let Some((version, n)) = nova_core::parse_version_url(url) {
        return format!("Entry {n}  ·  Version {}…", &version[..8]);
    }
    if let Some(id) =
        url.strip_prefix("nova:version:").filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return format!("Version {}…", &id[..8]);
    }
    url.to_string()
}

fn related_rows(links: semantic::Relations<semantic::Property>, title: &str) -> Vec<Shown> {
    let mut subject = Shown::field("This entry", title);
    subject.urls.push(links.subject.clone());
    subject.export = Some(Export::Full);
    let mut rows = vec![subject];
    for (predicate, target) in links.outgoing {
        let name = links.labels.get(&target).cloned().unwrap_or_else(|| reference_title(&target));
        let note = links
            .snapshots
            .get(&target)
            .map(|s| match s.removed_in {
                Some(n) => format!("  ·  Removed in version {n}  ·  Last seen in version {}", s.seq),
                None => format!("  ·  Version {}", s.seq),
            })
            .unwrap_or_default();
        let mut row = Shown::field(predicate.display_name(), format!("{name}{note}"));
        row.property = predicate.iri.clone();
        row.urls.push(target.clone());
        row.export = Some(Export::Link { subject: links.subject.clone(), predicate: predicate.iri, object: target });
        rows.push(row);
    }
    for (predicate, name, from) in links.incoming {
        let mut row = Shown::field("Referenced by", format!("{name}  ·  {}", predicate.display_name()));
        row.property = predicate.iri.clone();
        row.urls.push(from.clone());
        row.export = Some(Export::Link { subject: from, predicate: predicate.iri, object: links.subject.clone() });
        rows.push(row);
    }
    if rows.len() == 1 {
        rows.push(Shown::field("Links", "No local links found"));
    }
    if links.partial {
        rows.push(Shown::field("Backlinks", "Showing up to 100 backlinks from complete local indexes."));
    }
    rows
}

/// One worker coalesces rapid selection changes. No graph scan runs on the UI thread.
pub fn reader(
    node: std::sync::Arc<nova_core::Nova>,
    bus: crate::controller::Bus,
) -> std::sync::mpsc::Sender<(u64, nova_core::Hit)> {
    use crate::controller::Event;
    let (tx, rx) = std::sync::mpsc::channel::<(u64, nova_core::Hit)>();
    std::thread::spawn(move || {
        while let Ok(first) = rx.recv() {
            let (id, hit) = rx.try_iter().last().unwrap_or(first);
            let config = node.index_config(&hit.index_id).ok();
            let named = |labels: &BTreeMap<String, String>| {
                let mut fields = shown(&hit.file);
                name_references(&hit.file, labels, &mut fields);
                if let Some(config) = &config {
                    apply_properties(&hit.file, config, &mut fields);
                }
                fields
            };
            // The table does not wait for the links to this entry, which take longer to find.
            let mut labels = node.reference_labels(hit.file.fields.values().flat_map(texts)).unwrap_or_default();
            bus.send(Event::Relationships(id, None, named(&labels)));
            let rows = match node.related_named(&hit) {
                Err(e) => vec![Shown::field("Error", e)],
                Ok(mut links) => {
                    labels.extend(links.labels.clone());
                    links.labels = labels.clone();
                    if let Some(index) = hit.file.index() {
                        links
                            .labels
                            .entry(nova_core::url(&index.index_id, None))
                            .or_insert_with(|| hit.file.name.clone());
                    }
                    related_rows(links, &format!("{}  ·  {}", hit.file.name, hit.index_name))
                }
            };
            bus.send(Event::Relationships(id, Some(rows), named(&labels)));
        }
    });
    tx
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }
    fn row(name: &str, kind: usize, value: &str) -> Entry {
        Entry { name: name.into(), kind, value: value.into() }
    }

    #[test]
    fn related_rows_keep_the_direction_version_and_link_target() {
        use nova_core::semantic::{ReferenceVersion, Relations};
        let url = |id| nova_core::url(&"ab".repeat(32), Some(id));
        let mut links = Relations {
            subject: url(1),
            outgoing: vec![],
            incoming: vec![],
            labels: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            partial: false,
        };
        assert_eq!(related_rows(links.clone(), "Song")[1].value, "No local links found");
        let property = |iri: &str| semantic::Property { iri: semantic::expand(iri), ..Default::default() };
        links.outgoing = vec![(property("schema:author"), url(2)), (property("schema:inAlbum"), url(3))];
        links.incoming = vec![(property("schema:track"), "Album".into(), url(4))];
        links.labels.insert(url(2), "Mara".into());
        links.snapshots.insert(url(2), ReferenceVersion { url: url(2), seq: 5, removed_in: Some(6) });
        links.partial = true;
        let rows = related_rows(links, "Song");
        assert_eq!(rows[0].value, "Song");
        assert_eq!(rows[0].link(), Some(url(1).as_str()));
        assert_eq!(rows[1].name, "Author");
        assert_eq!(rows[1].value, "Mara  ·  Removed in version 6  ·  Last seen in version 5");
        assert_eq!(rows[1].link(), Some(url(2).as_str()));
        assert_eq!(
            rows[1].acts(false, 5),
            [Act::Open, Act::Copy, Act::CopyUrl, Act::Relationship(5), Act::FullMetadata(5)]
        );
        assert_eq!(rows[2].name, "In Album");
        assert_eq!(rows[2].value, "Entry 3  ·  Index abababab…");
        assert_eq!(rows[3].name, "Referenced by");
        assert_eq!(rows[3].value, "Album  ·  Track");
        assert_eq!(
            rows[3].export,
            Some(Export::Link { subject: url(4), predicate: "https://schema.org/track".into(), object: url(1) })
        );
        assert_eq!(rows[3].link(), Some(url(4).as_str()));
        assert!(rows[4].value.contains("100 backlinks"));
    }

    #[test]
    fn references_show_names_and_keep_their_addresses() {
        let url = |entry| nova_core::url(&"ab".repeat(32), Some(entry));
        let fields = json!({"by":url(1),"with":[url(1), url(2)],"title":"Night market","unknown":url(3)});
        let file = FileEntry { fields: map(fields), ..Default::default() };
        let labels = [(url(1), "The Oscillators".into()), (url(2), "Mara".into())].into();
        let mut listed = shown(&file);
        name_references(&file, &labels, &mut listed);
        let of = |name: &str| listed.iter().find(|f| f.name == name).unwrap();
        assert_eq!(of("by").value, "The Oscillators");
        assert_eq!((of("by").link(), of("by").main(true)), (Some(url(1).as_str()), Act::Open));
        assert_eq!(
            of("by").acts(false, 5),
            [Act::Open, Act::Search, Act::Copy, Act::CopyUrl, Act::Relationship(5), Act::FullMetadata(5)]
        );
        assert_eq!(of("by").query, Some(format!("by={}", url(1))), "a search still looks for the address");
        assert_eq!((of("with").value.as_str(), of("with").link()), ("The Oscillators, Mara", None));
        assert_eq!(of("with").urls, [url(1), url(2)]);
        assert!(!of("title").acts(false, 5).contains(&Act::CopyUrl));
        assert_eq!((&of("unknown").value, of("unknown").link()), (&url(3), Some(url(3).as_str())));
    }

    #[test]
    fn only_valid_nova_links_open_from_metadata() {
        let hash = "ab".repeat(32);
        let mut field = Shown::field("creator", "");
        for link in [nova_core::version_url(&hash, 5), nova_core::url(&hash, Some(5))] {
            field.value = link;
            assert_eq!(field.main(false), Act::Open);
            assert_eq!(field.acts(true, 5), [Act::Open, Act::Copy, Act::Edit]);
        }
        field.value = "https://example.org/".into();
        assert_eq!(field.acts(true, 5), [Act::Copy, Act::Edit]);
    }

    #[test]
    fn labels_round_trip_independently_of_keys_and_queries() {
        let mut cfg = nova_core::protocol::Config::default();
        cfg.import_context(&json!({"by":{"@id":"dct:creator","@type":"@id"},"g":"schema:genre"})).unwrap();
        let file =
            FileEntry { fields: map(json!({"by":"urn:person:A","g":"Folk","Genre":"local"})), ..Default::default() };
        let rows = rows(&file.fields, &cfg.schema);
        cfg.semantics.properties.get_mut("by").unwrap().label = "Artist".into();
        let picks = Picks::new(Table::Values, &rows, Some(&cfg.semantics));
        assert_eq!(picks.label("by"), "Artist");
        assert_eq!(picks.key("Artist"), "by");
        assert_eq!(picks.key("Title"), "dct:title");
        assert_eq!(picks.key("Genre"), "Genre");
        assert_eq!(picks.key("Genre (schema:genre)"), "g");
        let mut listed = shown(&file);
        apply_properties(&file, &cfg, &mut listed);
        let by = listed.iter().find(|f| f.name == "Artist").unwrap();
        assert_eq!(by.property, "http://purl.org/dc/terms/creator");
        assert_eq!(by.query.as_deref(), Some("<http://purl.org/dc/terms/creator>=urn:person:A"));
        assert_eq!(FIELD_COLUMNS, ["Property", "Value"]);
    }

    #[test]
    fn every_value_survives_the_editor() {
        let old = map(json!({
            "text": "Ambient, live", "digits": "007", "padded": " x ", " odd name ": "a", "blank": "", "space": " ",
            "lines": "a\nb", "number": 8, "part": 8.5, "one": 1.0, "big": u64::MAX, "low": i64::MIN, "tiny": 1e-300,
            "yes": true, "no": false, "word": "Yes", "null": null, "date": "2026-01-31",
            "time": "2026-01-31T18:30:00Z", "bad date": "2026-02-31", "tags": ["live", "jazz"], "one tag": ["a"],
            "comma": ["a, b"], "pad": [" a"], "empty": [], "mixed": ["a", 1], "numbers": [1, 2], "gap": ["a", ""],
            "nested": {"a": {"b": [1, "x"]}}, "tab": ["a\tb"],
        }));
        let shown = rows(&old, &Schema::new());
        assert_eq!(fields(&decode(&encode(&shown)), &old).unwrap(), old);
        let kind = |name: &str| shown.iter().find(|r| r.name == name).unwrap().kind;
        let kinds = ["text", "digits", "part", "yes", "date", "time", "bad date", "tags", "lines", "blank", "nested"];
        assert_eq!(kinds.map(kind), [TEXT, TEXT, NUMBER, YES_NO, DATE, DATE, TEXT, LIST, JSON, JSON, JSON]);
        assert!(!shown.iter().any(|r| r.value.contains(char::is_control)));
    }

    #[test]
    fn typed_rows_become_fields_or_say_what_is_wrong() {
        let none = Map::new();
        let typed = [
            row(" rating ", NUMBER, " 8.5 "),
            row("tags", LIST, "live, , jazz,"),
            row("year", TEXT, "1984"),
            row("", TEXT, " "),
            row("unused", DATE, ""),
        ];
        assert_eq!(
            fields(&typed, &none).unwrap(),
            map(json!({"rating": 8.5, "tags": ["live", "jazz"], "year": "1984"}))
        );
        for (rows, part) in [
            (vec![row("a", NUMBER, "8,5")], "a: enter a number"),
            (vec![row("a", NUMBER, "123456789012345678901234567890")], "too large"),
            (vec![row("a", DATE, "31.1.2026")], "a: enter a date"),
            (vec![row("a", JSON, "{")], "not valid JSON"),
            (vec![row(" ", TEXT, "x")], "Enter a name"),
            (vec![row("a", TEXT, "x"), row("a ", TEXT, "y")], "two fields named “a”"),
        ] {
            let error = fields(&rows, &none).unwrap_err();
            assert!(error.contains(part), "{error}");
        }
    }

    #[test]
    fn the_schema_offers_its_other_fields_with_their_types() {
        let schema: Schema = serde_json::from_value(json!({
            "rating": "number", "released": "date", "seen": "boolean", "fields.size": "text", "cover.artist": "text",
            "code": "keyword",
        }))
        .unwrap();
        let old = map(json!({"rating": 8, "cover": {"width": 2}, "code": "2026-01-31"}));
        let rows = rows(&old, &schema);
        let of = |name: &str| rows.iter().find(|r| r.name == name).map(|r| (r.kind, r.value.as_str()));
        assert_eq!(of("rating"), Some((NUMBER, "8")));
        assert_eq!(of("code"), Some((TEXT, "2026-01-31")), "the schema says this is text");
        assert_eq!([of("released"), of("seen"), of("size")], [Some((DATE, "")), Some((YES_NO, "")), Some((TEXT, ""))]);
        assert_eq!(of("cover.artist"), None);
        assert_eq!(fields(&rows, &old).unwrap(), old, "blank fields are left out");
        assert_eq!(types(&decode(&encode(&type_rows(&schema)))).unwrap(), schema);
        assert!(types(&[row("a", 0, ""), row("a", 1, "")]).is_err());
        assert_eq!(types(&decode("[]")).unwrap(), Schema::new());
        assert_eq!(Table::Types.kinds(0).len(), TYPES.len());
    }

    #[test]
    fn shown_values_can_be_searched_for() {
        let file = FileEntry {
            size: 5,
            fields: map(json!({
                "genre": "Dark ambient", "rating": 8.5, "live": true, "word": "true", "released": "2026-01-31",
                "at": "2026-01-31T18:30:00Z", "tags": ["live", "late night"], "size": "big", "quote": "a \"b\"",
                "cover": {"artist": "Ann", "empty": {}}, "odd name": "x", "mixed": [1, {"a": 1}], "none": null,
                "lines": "a\nb", "range": "a..b",
            })),
            ..Default::default()
        };
        let all = shown(&file);
        let of = |name: &str| all.iter().find(|s| s.name == name).unwrap();
        for (name, value, query) in [
            ("genre", "Dark ambient", Some(r#"genre="Dark ambient""#)),
            ("rating", "8.5", Some("rating=8.5")),
            ("live", "Yes", Some("live=true")),
            ("word", "true", Some(r#"word="true""#)),
            ("released", "2026-01-31", Some("released=2026-01-31")),
            ("at", "2026-01-31T18:30:00Z", Some("at=2026-01-31T18:30:00Z")),
            ("tags", "live, late night", Some(r#"tags=live tags="late night""#)),
            ("size", "big", Some("fields.size=big")),
            ("cover.artist", "Ann", Some("cover.artist=Ann")),
            ("cover.empty", "{}", None),
            ("odd name", "x", None),
            ("mixed", r#"[1,{"a":1}]"#, None),
            ("none", "null", None),
            ("range", "a..b", Some("range=a..b")),
        ] {
            assert_eq!((of(name).value.as_str(), of(name).query.as_deref()), (value, query), "{name}");
        }
        assert_eq!(of("cover.artist").export, Some(Export::Key("cover".into())));
        assert_eq!(of("quote").query, None);
        assert_eq!(of("lines").line(), "a b");
        assert_eq!(of("none").acts(true, 5), [Act::Copy, Act::Relationship(5), Act::FullMetadata(5), Act::Edit]);
        assert_eq!(of("genre").acts(false, 5), [Act::Search, Act::Copy, Act::Relationship(5), Act::FullMetadata(5)]);
    }
}
