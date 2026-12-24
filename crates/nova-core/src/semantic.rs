//! Offline vocabularies and constraints shared by publishers, search and readers.
//! Local aliases never take part in RDF identity.
mod context;
mod graph;
use crate::{
    protocol::{err, Config},
    query::{FieldType, Schema},
    FileEntry, Nova,
};
pub(crate) use graph::label;
pub use graph::{ReferenceVersion, Relations};
use oxigraph::model::NamedNodeRef;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const PREFIXES: &[(&str, &str)] = &[
    ("dct", "http://purl.org/dc/terms/"),
    ("schema", "https://schema.org/"),
    ("dcat", "http://www.w3.org/ns/dcat#"),
    ("skos", "http://www.w3.org/2004/02/skos/core#"),
    ("rdf", "http://www.w3.org/1999/02/22-rdf-syntax-ns#"),
    ("rdfs", "http://www.w3.org/2000/01/rdf-schema#"),
    ("xsd", "http://www.w3.org/2001/XMLSchema#"),
    ("sh", "http://www.w3.org/ns/shacl#"),
];

pub fn expand(term: &str) -> String {
    if let Some((prefix, name)) = term.split_once(':') {
        if let Some((_, base)) = PREFIXES.iter().find(|(p, _)| *p == prefix) {
            return format!("{base}{name}");
        }
    }
    term.into()
}

/// The shortest way to name a property or class in a query.
pub fn compact(term: &str) -> String {
    let iri = expand(term);
    let short = PREFIXES.iter().find_map(|(prefix, base)| Some((prefix, iri.strip_prefix(base)?)));
    match short.filter(|(_, name)| !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || "_-".contains(c))) {
        Some((prefix, name)) => format!("{prefix}:{name}"),
        None => format!("<{iri}>"),
    }
}

pub fn is_iri(value: &str) -> bool {
    value.len() <= 4096 && !value.chars().any(crate::is_deceptive) && NamedNodeRef::new(value).is_ok()
}

fn term(value: &str) -> Result<String, String> {
    let iri = expand(value);
    if !is_iri(&iri) {
        return Err(format!("Expected an absolute IRI or vocabulary term, got {value:?}"));
    }
    Ok(iri)
}

#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Property {
    pub iri: String,
    /// Optional publisher-provided display name. It never identifies a predicate.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub single: bool,
    /// Closed set of permitted text or reference values.
    #[serde(default)]
    pub allowed: Vec<String>,
}

#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    /// Additional RDF type for entries.
    pub class: String,
    pub properties: BTreeMap<String, Property>,
    /// Assertions about the index itself. Keys are predicates, not entry aliases.
    pub about: Map<String, Value>,
    /// Version from which the publisher explicitly imported a vocabulary.
    pub source: Option<String>,
}

/// The last component of an IRI, including compact terms and URNs.
fn local_part(iri: &str) -> &str {
    let iri = iri.rsplit_once('#').filter(|(_, part)| !part.is_empty()).map_or(iri, |(_, part)| part);
    let without_query = iri.split_once('?').map_or(iri, |(head, _)| head);
    without_query.rsplit(['/', '#', ':']).find(|s| !s.is_empty()).unwrap_or("property")
}

/// A readable fallback for offline use, independent of the local storage key.
pub fn property_name(iri: &str) -> String {
    match expand(iri).as_str() {
        "http://www.w3.org/2004/02/skos/core#prefLabel" => return "Preferred Label".into(),
        "http://www.w3.org/2004/02/skos/core#altLabel" => return "Alternative Label".into(),
        "https://schema.org/isbn" => return "ISBN".into(),
        "https://schema.org/encodingFormat" => return "Media Type".into(),
        _ => (),
    }
    let mut out = String::new();
    let mut chars = local_part(iri).chars().peekable();
    let mut prev = None::<char>;
    while let Some(c) = chars.next() {
        if matches!(c, '-' | '_' | '.') {
            prev = None;
            continue;
        }
        let boundary = prev.is_none()
            || (c.is_uppercase()
                && (prev.is_some_and(|p| p.is_lowercase() || p.is_numeric())
                    || chars.peek().is_some_and(|n| n.is_lowercase())));
        if boundary {
            if !out.is_empty() {
                out.push(' ');
            }
            out.extend(c.to_uppercase());
        } else {
            out.push(c);
        }
        prev = Some(c);
    }
    if out.is_empty() {
        "Property".into()
    } else {
        out
    }
}

impl Property {
    pub fn display_name(&self) -> String {
        if self.label.trim().is_empty() {
            property_name(&self.iri)
        } else {
            self.label.trim().to_owned()
        }
    }
}

pub const CLASSES: &[&str] = &[
    "",
    "schema:Book",
    "schema:MusicAlbum",
    "schema:MusicRecording",
    "schema:Movie",
    "schema:Photograph",
    "schema:Dataset",
    "schema:SoftwareApplication",
    "schema:Person",
    "skos:Concept",
];

pub const VOCABULARY: &[(&str, FieldType)] = &[
    ("dct:title", FieldType::Text),
    ("dct:description", FieldType::Text),
    ("dct:creator", FieldType::Reference),
    ("dct:issued", FieldType::Date),
    ("dct:license", FieldType::Reference),
    ("dct:language", FieldType::Keyword),
    ("dct:subject", FieldType::Reference),
    ("dct:relation", FieldType::Reference),
    ("dct:isPartOf", FieldType::Reference),
    ("schema:isbn", FieldType::Keyword),
    ("schema:genre", FieldType::Text),
    ("schema:encodingFormat", FieldType::Keyword),
    ("schema:director", FieldType::Reference),
    ("schema:about", FieldType::Reference),
    ("schema:duration", FieldType::Text),
    ("schema:location", FieldType::Reference),
    ("skos:prefLabel", FieldType::Text),
    ("skos:altLabel", FieldType::Text),
    ("skos:broader", FieldType::Reference),
    ("skos:narrower", FieldType::Reference),
    ("skos:related", FieldType::Reference),
];

pub(crate) fn datatype(kind: &FieldType) -> &'static str {
    match kind {
        FieldType::Text | FieldType::Keyword => "xsd:string",
        FieldType::Integer => "xsd:long",
        FieldType::Unsigned => "xsd:unsignedLong",
        FieldType::Number => "xsd:double",
        FieldType::Date => "xsd:date",
        FieldType::Timestamp => "xsd:dateTime",
        FieldType::Boolean => "xsd:boolean",
        FieldType::Reference => "@id",
    }
}

pub fn property_type(iri: &str) -> Option<FieldType> {
    let iri = expand(iri);
    VOCABULARY.iter().find(|(term, _)| expand(term) == iri).map(|(_, ty)| ty.clone())
}

/// Only explicit property identifiers are mapped. Plain field names keep their meaning.
pub fn is_property(name: &str) -> bool {
    name.split_once(':').is_some_and(|(prefix, _)| {
        matches!(prefix, "http" | "https" | "urn") || PREFIXES.iter().any(|(p, _)| *p == prefix)
    })
}

pub(crate) fn items(value: &Value) -> &[Value] {
    match value {
        Value::Array(a) => a,
        Value::Null => &[],
        _ => std::slice::from_ref(value),
    }
}

fn simple_key(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !matches!(name, "id" | "name" | "size" | "added_at")
        && !name.starts_with('@')
        && !name.contains([':', '.', '<', '>', '=', '"'])
        && !name.chars().any(|c| c.is_whitespace() || crate::is_deceptive(c))
}

impl Profile {
    pub fn alias(&self, iri: &str) -> Option<&str> {
        let iri = expand(iri);
        self.properties.iter().find(|(_, p)| expand(&p.iri) == iri).map(|(k, _)| k.as_str())
    }

    pub(crate) fn validate(&self, schema: &Schema) -> Result<(), String> {
        if !self.class.is_empty() {
            term(&self.class)?;
        }
        if self.source.as_ref().is_some_and(|s| crate::parse_hash(s).is_none()) {
            return Err("Expected a vocabulary version hash".into());
        }
        let mut seen = BTreeSet::new();
        for (name, p) in &self.properties {
            let kind = schema.get(name).ok_or_else(|| format!("{name} needs a field type"))?;
            if !simple_key(name) {
                return Err(format!("Use a simple field name for {name:?}"));
            }
            if p.label.len() > 256 || p.label.chars().any(|c| c.is_control() || crate::is_deceptive(c)) {
                return Err("Use a one-line display name up to 256 bytes.".into());
            }
            if !seen.insert(term(&p.iri)?) {
                return Err(format!("{} is already mapped to another field", p.iri));
            }
            if !p.allowed.is_empty()
                && (!matches!(kind, FieldType::Text | FieldType::Keyword | FieldType::Reference)
                    || (*kind == FieldType::Reference && p.allowed.iter().any(|s| !is_iri(s))))
            {
                return Err(format!("{name} needs text or valid references for its permitted values"));
            }
        }
        for (predicate, v) in &self.about {
            term(predicate)?;
            for val in items(v) {
                if val.is_string() || val.is_number() || val.is_boolean() {
                    continue;
                }
                if val
                    .as_object()
                    .is_some_and(|m| m.len() == 1 && m.get("@id").and_then(Value::as_str).is_some_and(is_iri))
                {
                    continue;
                }
                return Err(format!("Use a literal or an @id reference for {predicate}"));
            }
        }
        Ok(())
    }

    fn check(&self, f: &FileEntry) -> Result<(), String> {
        for (key, p) in &self.properties {
            let values = items(f.fields.get(key).unwrap_or(&Value::Null));
            if p.required && values.is_empty() {
                return Err(format!("{key} is required."));
            }
            if p.single && values.len() > 1 {
                return Err(format!("{key} accepts one value."));
            }
            for value in values {
                if value.is_null() || value.is_array() || value.is_object() {
                    return Err(format!("{key} must contain simple values."));
                }
                if !p.allowed.is_empty() && !p.allowed.iter().any(|v| value == v) {
                    return Err(format!("{key} must be one of {}.", p.allowed.join(", ")));
                }
            }
        }
        Ok(())
    }
}

impl Config {
    fn fresh_key(
        &self,
        iri: &str,
        fields: &Map<String, Value>,
        db: Option<&rusqlite::Connection>,
    ) -> Result<String, String> {
        let mut base = local_part(iri).chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect::<String>();
        if base.len() > 108 || !base.chars().any(char::is_alphabetic) {
            base = "property".into();
        }
        if matches!(base.as_str(), "id" | "size" | "added_at" | "name") {
            base.insert_str(0, "property_");
        }
        let mut key = base.clone();
        for n in 2.. {
            let declared = self.schema.contains_key(&key) || self.schema.contains_key(&format!("fields.{key}"));
            if !declared && !fields.contains_key(&key) {
                // Untyped fields are valid too. Do not give old data new semantics by accident.
                let used = match db {
                    None => false,
                    Some(c) => c
                        .query_row("SELECT EXISTS(SELECT 1 FROM file_fields WHERE key = ?)", [&key], |r| {
                            r.get::<_, bool>(0)
                        })
                        .map_err(err)?,
                };
                if !used {
                    return Ok(key);
                }
            }
            key = format!("{base}_{n}");
        }
        unreachable!()
    }

    /// Resolve explicit property keys against the current vocabulary. The database
    /// transaction owns any new mapping and the corresponding entry together.
    pub(crate) fn bind_fields(
        &mut self,
        db: Option<&rusqlite::Connection>,
        fields: &Map<String, Value>,
    ) -> Result<Map<String, Value>, String> {
        if !fields.keys().any(|key| is_property(key)) {
            return Ok(fields.clone());
        }
        let mut result = Map::new();
        let mut changed = false;
        for (key, value) in fields {
            let mut value = value.clone();
            let alias = if is_property(key) && !self.schema.contains_key(key) {
                term(key)?;
                let reference = value
                    .as_object()
                    .filter(|obj| obj.len() == 1)
                    .and_then(|obj| obj.get("@id"))
                    .and_then(Value::as_str);
                let inferred = if let Some(id) = reference {
                    value = Value::String(id.to_owned());
                    FieldType::Reference
                } else {
                    match items(&value).first() {
                        Some(Value::Bool(_)) => FieldType::Boolean,
                        Some(Value::Number(_)) => FieldType::Number,
                        _ => FieldType::Text,
                    }
                };
                if let Some(existing) = self.semantics.alias(key) {
                    if inferred == FieldType::Reference && self.schema.get(existing) != Some(&FieldType::Reference) {
                        return Err(format!("{key} is not a reference property."));
                    }
                    existing.to_owned()
                } else {
                    let fresh = self.fresh_key(key, fields, db)?;
                    let kind = property_type(key).unwrap_or_else(|| inferred.clone());
                    if inferred == FieldType::Reference && kind != FieldType::Reference {
                        return Err(format!("{key} is not a reference property."));
                    }
                    self.schema.insert(fresh.clone(), kind);
                    self.semantics
                        .properties
                        .insert(fresh.clone(), Property { iri: key.clone(), ..Default::default() });
                    changed = true;
                    fresh
                }
            } else {
                key.clone()
            };
            if result.insert(alias.clone(), value).is_some() {
                return Err(format!("Two fields map to {alias}. Use one list for multiple values."));
            }
        }
        if changed {
            self.validate()?;
            if let Some(c) = db {
                crate::protocol::set_config(c, self)?;
            }
        }
        Ok(result)
    }

    pub fn parse_query(&self, query: &str) -> Result<crate::query::Query, String> {
        crate::query::Query::parse_for(query, &self.schema, Some(&self.semantics))
    }
    pub(crate) fn check_entry(&self, f: &FileEntry) -> Result<(), String> {
        crate::query::validate(&self.schema, f)?;
        self.semantics.check(f)
    }
    /// The JSON-LD context for compact entry values. No network loader is involved.
    pub fn context(&self) -> Value {
        let mut terms = Map::new();
        for (key, p) in &self.semantics.properties {
            if let Some(kind) = self.schema.get(key) {
                terms.insert(key.clone(), json!({"@id":expand(&p.iri),"@type":expand(datatype(kind))}));
            }
        }
        json!({"@context":terms})
    }

    /// Export the same constraints used by check_entry as a SHACL Core shape.
    pub fn shapes(&self) -> Value {
        let s = &self.semantics;
        let mut properties = vec![];
        for (key, p) in &s.properties {
            let Some(kind) = self.schema.get(key) else { continue };
            let mut shape = json!({"sh:name":p.display_name(),"sh:path":{"@id":expand(&p.iri)}});
            if *kind == FieldType::Reference {
                shape["sh:nodeKind"] = json!({"@id":"sh:IRI"});
            } else {
                shape["sh:datatype"] = json!({"@id":expand(datatype(kind))});
            }
            if p.required {
                shape["sh:minCount"] = json!(1);
            }
            if p.single {
                shape["sh:maxCount"] = json!(1);
            }
            if !p.allowed.is_empty() {
                let values: Vec<_> = p
                    .allowed
                    .iter()
                    .map(|v| if *kind == FieldType::Reference { json!({"@id":v}) } else { json!(v) })
                    .collect();
                shape["sh:in"] = json!({"@list":values});
            }
            properties.push(shape);
        }
        let target = if s.class.is_empty() { "nova:Entry".into() } else { expand(&s.class) };
        json!({"@context":{"sh":expand("sh:")},"@type":"sh:NodeShape","sh:targetClass":{"@id":target},"sh:property":properties})
    }
}

impl Nova {
    /// Local fields that can be explicitly mapped, including ones without a declared type.
    pub fn unmapped_fields(&self, id: &str, config: &Config) -> Result<Vec<String>, String> {
        let node = self.of(id);
        let db = crate::index::open_ro(&crate::local_index(&node.dir, id)?)?;
        let mut names: BTreeSet<_> = config.schema.keys().cloned().collect();
        let mut stmt = db.prepare("SELECT DISTINCT key FROM file_fields").map_err(err)?;
        for key in stmt.query_map([], |r| r.get::<_, String>(0)).map_err(err)? {
            names.insert(key.map_err(err)?);
        }
        Ok(names
            .into_iter()
            .filter(|name| {
                simple_key(name)
                    && !config.semantics.properties.contains_key(name)
                    && !config.schema.contains_key(&format!("fields.{name}"))
            })
            .collect())
    }

    /// Generate a key for an unsaved vocabulary, taking existing untyped fields into account.
    pub fn property_key(&self, id: &str, config: &Config, iri: &str) -> Result<String, String> {
        let node = self.of(id);
        let db = crate::index::open_ro(&crate::local_index(&node.dir, id)?)?;
        config.fresh_key(iri, &Map::new(), Some(&db))
    }

    /// Copy a pinned vocabulary into a draft. The copy can be used offline forever.
    pub fn import_vocabulary(&self, target: &str, source: &str, config: &mut Config) -> Result<(), String> {
        let access = self.index_access(source)?;
        if access.peered || access.encrypted {
            return Err("Import vocabularies only from public indexes.".into());
        }
        let version = if crate::index::is_local_index_id(source) {
            crate::index::load_published(&self.of(source).dir, source).ok_or("Publish the vocabulary first")?.id
        } else {
            crate::index::known_index(&self.of(source).dir, source)?.ok_or("Follow the vocabulary first")?.version
        };
        if source == target {
            return Err("Select another index.".into());
        }
        let (_, other) = crate::protocol::catalog(&self.of(source).files, &version)?;
        config.schema = other.schema;
        let about = std::mem::take(&mut config.semantics.about);
        config.semantics = Profile { source: Some(version), about, ..other.semantics };
        config.validate()
    }
}

impl Config {
    /// Resolve a copied field through its predicate, never merely through a
    /// matching label. Import new mappings in the same transaction as the file.
    pub(crate) fn copy_fields(
        &mut self,
        tx: &rusqlite::Connection,
        source: &Self,
        fields: &Map<String, Value>,
    ) -> Result<Map<String, Value>, String> {
        let mut result = Map::new();
        for (name, v) in fields {
            let mut alias = name.clone();
            if let Some(p) = source.semantics.properties.get(name) {
                let kind = &source.schema[name];
                if let Some(existing) = self.semantics.alias(&p.iri) {
                    alias = existing.into();
                    if self.schema.get(existing) != Some(kind) {
                        return Err(format!("{} has a different type in the destination.", p.iri));
                    }
                } else {
                    let used = |s: &str| -> Result<bool, String> {
                        if self.schema.contains_key(s) || result.contains_key(s) {
                            return Ok(true);
                        }
                        tx.query_row("SELECT EXISTS(SELECT 1 FROM file_fields WHERE key=?)", [s], |r| r.get(0))
                            .map_err(err)
                    };
                    if used(name)? {
                        for i in 1.. {
                            alias = format!("property_{i}");
                            if !fields.contains_key(&alias) && !used(&alias)? {
                                break;
                            }
                        }
                    }
                    self.schema.insert(alias.clone(), kind.clone());
                    self.semantics.properties.insert(
                        alias.clone(),
                        Property { iri: p.iri.clone(), label: p.label.clone(), ..Default::default() },
                    );
                }
            } else if self.semantics.properties.contains_key(name) {
                return Err(format!("Unmapped field {name} would acquire a different meaning in the destination."));
            }
            if result.insert(alias.clone(), v.clone()).is_some() {
                return Err(format!("Two fields map to {alias}."));
            }
        }
        self.validate()?;
        crate::protocol::set_config(tx, self)?;
        Ok(result)
    }
}
