//! What the entries of a library can be searched by, for people who do not write queries.
use crate::{
    index, parse_url, parse_version_url,
    protocol::{self, err, Config},
    query::{is_date, FieldType},
    search::Database,
    semantic::{self, compact, property_name},
    Nova, SearchMode,
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Texts that differ in more ways than this are typed, not picked.
const TEXTS: usize = 100;
const REFERENCES: usize = 5000;
/// Longer texts are prose.
const LONGEST: usize = 100;

#[derive(Clone, Debug, PartialEq)]
pub struct SearchField {
    /// As a query names it.
    pub key: String,
    pub label: String,
    /// The property it is mapped to, if any.
    pub iri: String,
    pub kind: FieldType,
    /// Values to pick from with their labels. Empty if they are unknown or too many.
    pub values: Vec<(String, String)>,
}

#[derive(Default)]
struct Found {
    label: String,
    iri: String,
    kind: Option<FieldType>,
    values: BTreeSet<String>,
    /// Another index has more values than can be listed.
    open: bool,
}

/// Whether a query can have this field as it is.
fn nameable(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 120
        && key != "sort"
        && !key.chars().any(|c| c.is_whitespace() || c.is_control() || ":<>=\"".contains(c))
}

fn typed(value: &Value) -> Option<FieldType> {
    Some(match value {
        Value::Bool(_) => FieldType::Boolean,
        Value::Number(_) => FieldType::Number,
        Value::String(s) if !is_date(s) => FieldType::Text,
        Value::String(s) if s.len() == 10 => FieldType::Date,
        Value::String(_) => FieldType::Timestamp,
        Value::Array(all) => typed(all.first()?)?,
        _ => return None,
    })
}

/// The first distinct texts after each other. Each one is a lookup in the index, however often it occurs.
fn distinct(conn: &Connection, next: &str, key: Option<&str>, most: usize) -> Result<Vec<String>, String> {
    let sql = format!(
        "WITH RECURSIVE v(x) AS (SELECT min({next} UNION ALL
         SELECT (SELECT min({next} AND {} > v.x) FROM v WHERE v.x IS NOT NULL)
         SELECT x FROM v WHERE x IS NOT NULL LIMIT ?2",
        if key.is_some() { "value" } else { "key" }
    );
    let mut stmt = conn.prepare(&sql).map_err(err)?;
    let rows = stmt.query_map((key, most as i64), |r| r.get(0)).map_err(err)?;
    rows.collect::<Result<_, _>>().map_err(err)
}

/// Fields that the publisher declared, and others that entries have.
fn declared(config: &Config, conn: Option<&Connection>) -> Result<BTreeMap<String, FieldType>, String> {
    let mut all: BTreeMap<_, _> = config.schema.iter().map(|(k, t)| (k.clone(), t.clone())).collect();
    let Some(conn) = conn else { return Ok(all) };
    let mut sample = conn
        .prepare("SELECT f.fields FROM file_fields a JOIN files f ON f.id=a.file_id WHERE a.key=? LIMIT 1")
        .map_err(err)?;
    for key in distinct(conn, "key) FROM file_fields WHERE 1", None, 500)? {
        let name = if matches!(key.as_str(), "id" | "name" | "size" | "added_at") {
            format!("fields.{key}")
        } else {
            key.clone()
        };
        if all.contains_key(&name) || all.contains_key(&format!("fields.{key}")) {
            continue;
        }
        let fields: Option<String> = sample.query_row([&key], |r| r.get(0)).optional().map_err(err)?;
        let fields: Value = fields.and_then(|f| serde_json::from_str(&f).ok()).unwrap_or_default();
        if let Some(kind) = fields.get(&key).and_then(typed) {
            all.insert(name, kind);
        }
    }
    Ok(all)
}

impl Nova {
    /// Actual field names by index, including untyped fields that cannot be
    /// expressed in a query. Look up each distinct key once, without loading
    /// the entries or their values. Lightweight indexes only have a schema.
    pub fn local_metadata_keys(&self, scope: Option<&str>) -> Result<BTreeMap<String, Vec<String>>, String> {
        let mut names = BTreeMap::new();
        for db in self.databases(scope)? {
            if db.evaluates(SearchMode::Local) {
                continue;
            }
            let keys =
                db.open().and_then(|conn| distinct(&conn, "key) FROM file_fields WHERE 1", None, i64::MAX as usize));
            match keys {
                Ok(keys) => {
                    names.insert(db.id, keys);
                }
                Err(e) if scope.is_some() => return Err(e),
                Err(_) => continue, // Other readable indexes are still useful.
            }
        }
        Ok(names)
    }

    /// The fields of an index, or of all of them. Properties with the same meaning are one field there,
    /// whatever each publisher calls them.
    pub fn search_fields(&self, scope: Option<&str>) -> Result<Vec<SearchField>, String> {
        let mut found = BTreeMap::<String, Found>::new();
        let mut classes = BTreeSet::new();
        for db in self.databases(scope)? {
            // What cannot be read cannot be searched either, and searches say so.
            if let Err(error) = self.add_search_fields(&db, scope.is_none(), &mut found, &mut classes) {
                if scope.is_some() {
                    return Err(error);
                }
            }
        }
        let references = found.values().filter(|f| f.kind == Some(FieldType::Reference)).flat_map(|f| &f.values);
        let labels = self.reference_labels(references.map(String::as_str))?;
        let named = |value: String, kind: &FieldType| {
            let label = labels.get(&value).filter(|_| *kind == FieldType::Reference).unwrap_or(&value).clone();
            (value, label)
        };
        let mut fields: Vec<_> = found
            .into_iter()
            .filter_map(|(key, f)| {
                let kind = f.kind?;
                let mut values: Vec<_> = f.values.into_iter().map(|v| named(v, &kind)).collect();
                // Values with a name come first.
                values.sort_by_cached_key(|(value, label)| (value == label, label.to_lowercase()));
                Some(SearchField {
                    key,
                    label: f.label,
                    iri: f.iri,
                    kind,
                    values: if f.open { vec![] } else { values },
                })
            })
            .collect();
        if !classes.is_empty() {
            let values = classes.into_iter().map(|class: String| (class.clone(), property_name(&class))).collect();
            let kind = FieldType::Reference;
            let iri = "rdf:type".to_owned();
            fields.push(SearchField { key: iri.clone(), label: "Type".into(), iri, kind, values });
        }
        fields.sort_by_cached_key(|f| (f.label.to_lowercase(), f.key.clone()));
        Ok(fields)
    }

    fn add_search_fields(
        &self,
        db: &Database,
        across: bool,
        found: &mut BTreeMap<String, Found>,
        classes: &mut BTreeSet<String>,
    ) -> Result<(), String> {
        let conn = (!db.evaluates(SearchMode::Local)).then(|| db.open()).transpose()?;
        let config = match (&conn, &db.version) {
            (Some(conn), _) => protocol::config(conn)?,
            (None, Some(version)) => protocol::catalog(&db.node.files, version)?.1,
            _ => return Ok(()),
        };
        if across && !config.semantics.class.is_empty() {
            classes.insert(compact(&config.semantics.class));
        }
        for (local, kind) in declared(&config, conn.as_ref())? {
            let property = config.semantics.properties.get(&local);
            let (key, label) = match property {
                Some(p) if across => (compact(&p.iri), p.display_name()),
                Some(p) => (local.clone(), p.display_name()),
                None => (local.clone(), local.strip_prefix("fields.").unwrap_or(&local).to_owned()),
            };
            if !nameable(&local) {
                continue;
            }
            let field = found.entry(key).or_default();
            if field.kind.is_none() {
                (field.label, field.kind) = (label, Some(kind.clone()));
                field.iri = property.map(|p| p.iri.clone()).unwrap_or_default();
            }
            let most = match kind {
                FieldType::Reference => REFERENCES,
                FieldType::Text | FieldType::Keyword => TEXTS,
                _ => continue,
            };
            if let Some(p) = property.filter(|p| !p.allowed.is_empty()) {
                field.values.extend(p.allowed.iter().cloned());
            } else if let (Some(conn), false) = (&conn, field.open) {
                let raw = local.strip_prefix("fields.").unwrap_or(&local);
                let values = distinct(conn, "value) FROM file_fields WHERE key=?1", Some(raw), most + 1)?;
                field.values.extend(values);
            }
            let long = most == TEXTS && field.values.iter().any(|v| v.len() > LONGEST || v.contains(char::is_control));
            if field.values.len() > most || long {
                (field.open, field.values) = (true, BTreeSet::new());
            }
        }
        Ok(())
    }

    /// Names for references to entries and indexes of the library.
    pub fn reference_labels<'a>(
        &self,
        urls: impl Iterator<Item = &'a str>,
    ) -> Result<BTreeMap<String, String>, String> {
        let mut targets = BTreeMap::<String, Vec<(&str, Option<u64>)>>::new();
        for url in urls {
            let target = parse_url(url).or_else(|| {
                let (version, entry) = parse_version_url(url)?;
                Some((self.version_index(&version).ok()??, Some(entry)))
            });
            if let Some((root, entry)) = target {
                targets.entry(root).or_default().push((url, entry));
            }
        }
        let mut labels = BTreeMap::new();
        if targets.is_empty() {
            return Ok(labels);
        }
        for db in self.databases(None)? {
            let own = || index::load_published(&db.node.dir, &db.id).map(|p| p.index_id);
            let root = if db.version.is_some() { Some(db.id.clone()) } else { own() };
            let Some(wanted) = root.and_then(|root| targets.get(&root)) else { continue };
            let conn = if db.evaluates(SearchMode::Local) { None } else { db.open().ok() };
            let config = conn.as_ref().and_then(|c| protocol::config(c).ok());
            for (url, entry) in wanted {
                let name = match (entry, &conn, &config) {
                    (None, Some(conn), _) => index::read_meta(conn).ok().map(|m| m.name),
                    (None, ..) => Some(db.name.clone()),
                    (Some(id), Some(conn), Some(config)) => conn
                        .query_row("SELECT name,fields FROM files WHERE id=?", [*id as i64], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .optional()
                        .map_err(err)?
                        .map(|(name, raw)| {
                            semantic::label(config, &name, &serde_json::from_str(&raw).unwrap_or_default())
                        }),
                    (Some(id), ..) => db.node.local_record(&db.id, *id, None).ok().flatten().map(|(record, config)| {
                        semantic::label(&config, &record.file.name, &Value::Object(record.file.fields))
                    }),
                };
                labels.extend(name.map(|name| ((*url).to_owned(), name)));
            }
        }
        Ok(labels)
    }
}
