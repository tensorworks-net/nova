use crate::FileEntry;
use chrono::{DateTime, Local, NaiveDate, NaiveTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{cmp::Ordering, collections::BTreeMap};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    Text,
    Keyword,
    Integer,
    Unsigned,
    Number,
    Boolean,
    Date,
    Timestamp,
    Reference,
}
impl FieldType {
    fn describe(&self) -> &'static str {
        match self {
            Self::Text | Self::Keyword => "text",
            Self::Integer => "a whole number",
            Self::Unsigned => "a whole number of 0 or more",
            Self::Number => "a number",
            Self::Boolean => "yes or no",
            Self::Date => "a date such as 2026-01-31",
            Self::Reference => "an absolute resource identifier",
            Self::Timestamp => "a date and time such as 2026-01-31T18:30:00Z",
        }
    }
}
pub type Schema = BTreeMap<String, FieldType>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scalar {
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    Date(String),
    Timestamp(String),
    Text(String),
    Iri(String),
}

fn date(s: &str) -> bool {
    s.len() == 10 && NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok_and(|v| v.to_string() == s)
}
fn timestamp(s: &str) -> Option<String> {
    let dt = DateTime::parse_from_rfc3339(s).ok()?.with_timezone(&Utc);
    let out = dt.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    (out.len() == 30).then_some(out)
}
/// The first or last second of a day on this device, as entries keep the time they were added.
fn day(s: &str, end: bool) -> Option<u64> {
    let day = NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    let next = if end { day.succ_opt()? } else { day }.and_time(NaiveTime::MIN);
    // Midnight can be missing where the clocks change.
    let time = next.and_local_timezone(Local).earliest().map_or_else(|| next.and_utc().timestamp(), |t| t.timestamp());
    u64::try_from(time - i64::from(end)).ok()
}
/// Whether search treats this text as a date or a date with a time.
pub fn is_date(s: &str) -> bool {
    date(s) || timestamp(s).is_some()
}
impl Scalar {
    fn kind(&self) -> u8 {
        match self {
            Self::Bool(_) => 0,
            Self::Int(_) | Self::Uint(_) | Self::Float(_) => 1,
            Self::Date(_) => 2,
            Self::Timestamp(_) => 3,
            Self::Text(_) => 4,
            Self::Iri(_) => 5,
        }
    }
    fn int(&self) -> i128 {
        match self {
            Self::Int(i) => *i as i128,
            Self::Uint(i) => *i as i128,
            _ => unreachable!(),
        }
    }
    fn parse(s: &str, ty: Option<&FieldType>) -> Self {
        if ty == Some(&FieldType::Reference) {
            return Self::Iri(s.into());
        }
        if !matches!(ty, Some(FieldType::Text | FieldType::Keyword)) {
            if date(s) {
                return Self::Date(s.into());
            }
            if let Some(v) = timestamp(s) {
                return Self::Timestamp(v);
            }
        }
        Self::Text(s.to_lowercase())
    }
    /// The key used to compare a single metadata value in search results.
    pub fn value(v: &Value, ty: Option<&FieldType>) -> Option<Self> {
        match v {
            Value::Bool(b) => Some(Self::Bool(*b)),
            Value::String(s) => Some(Self::parse(s, ty)),
            Value::Number(n) => Some(if let Some(i) = n.as_i64() {
                Self::Int(i)
            } else if let Some(u) = n.as_u64() {
                Self::Uint(u)
            } else {
                Self::Float(n.as_f64()?)
            }),
            _ => None,
        }
    }
    pub(crate) fn valid(&self) -> bool {
        match self {
            Self::Float(f) => f.is_finite(),
            Self::Date(s) => date(s),
            Self::Timestamp(s) => timestamp(s).as_ref() == Some(s),
            Self::Text(s) => s.len() <= 4096,
            Self::Iri(s) => !s.is_empty() && s.len() <= 4096,
            _ => true,
        }
    }
}

fn float_int(f: f64, i: i128) -> Ordering {
    (f as i128).cmp(&i).then_with(|| f.fract().partial_cmp(&0.).unwrap_or(Ordering::Equal))
}
impl Ord for Scalar {
    fn cmp(&self, other: &Self) -> Ordering {
        use Scalar::*;
        match self.kind().cmp(&other.kind()) {
            Ordering::Equal => match (self, other) {
                (Bool(a), Bool(b)) => a.cmp(b),
                (Iri(a), Iri(b)) | (Text(a), Text(b)) | (Timestamp(a), Timestamp(b)) | (Date(a), Date(b)) => a.cmp(b),
                (Float(a), Float(b)) => a.partial_cmp(b).unwrap_or_else(|| a.total_cmp(b)),
                (Float(a), b) => float_int(*a, b.int()),
                (a, Float(b)) => float_int(*b, a.int()).reverse(),
                (a, b) => a.int().cmp(&b.int()),
            },
            order => order,
        }
    }
}
impl PartialOrd for Scalar {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl PartialEq for Scalar {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Scalar {}

fn descend<'a>(v: &'a Value, tail: Option<&str>, out: &mut Vec<&'a Value>) {
    if let Some(a) = v.as_array() {
        for item in a {
            descend(item, tail, out)
        }
    } else if let Some(path) = tail {
        let (first, rest) = path.split_once('.').map_or((path, None), |(a, b)| (a, Some(b)));
        if let Some(val) = v.get(first) {
            descend(val, rest, out)
        }
    } else if !v.is_null() {
        out.push(v)
    }
}
fn metadata<'a>(f: &'a FileEntry, key: &str) -> Vec<&'a Value> {
    metadata_values(f, key.strip_prefix("fields.").unwrap_or(key))
}

/// Values of a local field, using the same dotted paths and array traversal
/// as search. The path is a raw metadata name, even for a name like "size".
pub fn metadata_values<'a>(f: &'a FileEntry, path: &str) -> Vec<&'a Value> {
    let mut out = Vec::new();
    if let Some(v) = f.fields.get(path) {
        descend(v, None, &mut out)
    } else if let Some((a, b)) = path.split_once('.') {
        if let Some(v) = f.fields.get(a) {
            descend(v, Some(b), &mut out)
        }
    }
    out
}
pub(crate) fn validate(schema: &Schema, f: &FileEntry) -> Result<(), String> {
    for (key, t) in schema {
        for v in metadata(f, key) {
            let valid = match t {
                FieldType::Text | FieldType::Keyword => v.is_string(),
                FieldType::Reference => v.as_str().is_some_and(crate::semantic::is_iri),
                FieldType::Integer => v.is_i64(),
                FieldType::Unsigned => v.is_u64(),
                FieldType::Number => v.is_number(),
                FieldType::Boolean => v.is_boolean(),
                FieldType::Date => v.as_str().is_some_and(date),
                FieldType::Timestamp => v.as_str().and_then(timestamp).is_some(),
            };
            if !valid {
                return Err(format!("{key} must be {}.", t.describe()));
            }
        }
    }
    Ok(())
}
pub(crate) fn values(f: &FileEntry, key: &str, schema: &Schema) -> Vec<Scalar> {
    match key {
        "size" => vec![Scalar::Uint(f.size)],
        "added_at" => vec![Scalar::Uint(f.added_at)],
        "id" => vec![Scalar::Uint(f.id)],
        "name" => vec![Scalar::Text(f.name.to_lowercase())],
        _ => metadata(f, key).into_iter().filter_map(|v| Scalar::value(v, schema.get(key))).collect(),
    }
}

pub fn bytes(s: &str) -> Result<u64, String> {
    let s = s.trim().to_ascii_uppercase();
    let i = s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len());
    let unit = match s[i..].trim() {
        "B" | "" => 1,
        "KB" => 1000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        "TB" => 1_000_000_000_000,
        "PB" => 1_000_000_000_000_000,
        "KIB" => 1 << 10,
        "MIB" => 1 << 20,
        "GIB" => 1 << 30,
        "TIB" => 1 << 40,
        "PIB" => 1 << 50,
        _ => return Err(format!("Unknown byte unit in {s}")),
    };
    let (whole, fract) = s[..i].split_once('.').unwrap_or((&s[..i], ""));
    if fract.len() > 15 || whole.is_empty() {
        return Err("Invalid size".into());
    }
    let base = whole.parse::<u64>().ok().and_then(|n| n.checked_mul(unit)).ok_or("Invalid size")?;
    let part = if fract.is_empty() {
        0
    } else {
        (fract.parse::<u128>().map_err(|_| "Invalid size")? * unit as u128 / 10u128.pow(fract.len() as u32)) as u64
    };
    base.checked_add(part).ok_or_else(|| "Size overflow".into())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Prefix,
    Contains,
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
    Between(Scalar),
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Filter {
    pub field: String,
    pub op: Op,
    pub value: Scalar,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Query {
    pub words: Vec<String>,
    pub filters: Vec<Filter>,
    pub sort: String,
    pub descending: bool,
}

/// The terms of a query. Spaces between quotation marks belong to their term.
pub fn tokens(s: &str) -> Result<Vec<String>, String> {
    let mut parts = Vec::new();
    let mut token = String::new();
    let mut quote = false;
    for c in s.chars() {
        if c == '"' {
            quote = !quote;
            token.push(c)
        } else if !quote && c.is_whitespace() {
            if !token.is_empty() {
                parts.push(std::mem::take(&mut token))
            }
        } else {
            token.push(c)
        }
    }
    if quote {
        return Err("Unclosed quotation mark".into());
    }
    if !token.is_empty() {
        parts.push(token)
    }
    Ok(parts)
}

impl Query {
    pub fn parse(s: &str, schema: &Schema) -> Result<Self, String> {
        Self::parse_for(s, schema, None)
    }

    // Compile vocabulary terms once per index. Peers still evaluate a bounded query on local keys.
    pub(crate) fn parse_for(
        s: &str,
        schema: &Schema,
        profile: Option<&crate::semantic::Profile>,
    ) -> Result<Self, String> {
        if s.len() > 4096 {
            return Err("Query too long".into());
        }
        let mut q = Self { words: vec![], filters: vec![], sort: "name".into(), descending: false };
        let resolve = |s: &str| -> Option<Option<&str>> {
            let qualified = s.starts_with('<') && s.ends_with('>')
                || s.split_once(':').is_some_and(|(pre, _)| crate::semantic::PREFIXES.iter().any(|(p, _)| pre == *p));
            qualified.then(|| profile.and_then(|p| p.alias(s.trim_start_matches('<').trim_end_matches('>'))))
        };
        for token in tokens(s)? {
            if let Some(sort) = token.strip_prefix("sort:") {
                q.descending = sort.ends_with("-desc");
                q.sort = sort.strip_suffix("-desc").or_else(|| sort.strip_suffix("-asc")).unwrap_or(sort).to_owned();
                if let Some(alias) = resolve(&q.sort) {
                    q.sort = alias.unwrap_or("name").into();
                }
                continue;
            }
            let operator = if token.starts_with('<') {
                token.find('>').map(|i| i + 1).filter(|i| *i < token.len())
            } else {
                // The colon after a prefix is part of the property.
                token
                    .split_once(':')
                    .filter(|(prefix, _)| crate::semantic::PREFIXES.iter().any(|(p, _)| p == prefix))
                    .and_then(|(prefix, rest)| Some(prefix.len() + 1 + rest.find([':', '=', '<', '>'])?))
            };
            let Some(i) = operator.or_else(|| token.find([':', '<', '>', '='])).filter(|_| !token.starts_with('"'))
            else {
                q.words.extend(
                    token.split(|c: char| !c.is_alphanumeric()).filter(|s| !s.is_empty()).map(str::to_lowercase),
                );
                continue;
            };
            let (key, rest) = token.split_at(i);
            let key = if operator.is_some() {
                if !rest.starts_with([':', '=', '<', '>']) {
                    return Err("Expected a comparison after the property".into());
                }
                match resolve(key) {
                    Some(Some(alias)) => alias,
                    Some(None) if profile.is_some() => {
                        // File IDs start at one. An unmapped predicate cannot
                        // match, even if an unrelated local field has that name.
                        let class = profile.map_or("", |p| p.class.as_str());
                        let all = matches!(key, "rdf:type" | "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>")
                            && rest.strip_prefix('=').is_some_and(|v| {
                                !class.is_empty()
                                    && crate::semantic::expand(v.trim_matches('"')) == crate::semantic::expand(class)
                            });
                        if !all {
                            q.filters.push(Filter { field: "id".into(), op: Op::Eq, value: Scalar::Uint(0) });
                        }
                        continue;
                    }
                    _ => key,
                }
            } else {
                key
            };
            let (mark, raw) = rest.split_at(if rest.as_bytes().get(1) == Some(&b'=') { 2 } else { 1 });
            let literal = |s: &str| -> Result<Scalar, String> {
                if s.is_empty() {
                    return Err(format!("Missing value for {key}"));
                }
                let ty = schema.get(key);
                if ty == Some(&FieldType::Reference) {
                    return Ok(Scalar::Iri(s.trim_matches('"').into()));
                }
                if key == "size" {
                    return bytes(s).map(Scalar::Uint);
                }
                if matches!(ty, Some(FieldType::Text | FieldType::Keyword)) || s.starts_with('"') || key == "name" {
                    return Ok(Scalar::Text(s.trim_matches('"').to_lowercase()));
                }
                if let Ok(v) = s.parse::<i64>() {
                    return Ok(Scalar::Int(v));
                }
                if let Ok(v) = s.parse::<u64>() {
                    return Ok(Scalar::Uint(v));
                }
                if let Ok(v) = s.parse::<f64>() {
                    return Ok(Scalar::Float(v));
                }
                if let Ok(v) = s.parse::<bool>() {
                    return Ok(Scalar::Bool(v));
                }
                Ok(Scalar::parse(s, ty))
            };
            // A day compares with times as a whole.
            let times = schema.get(key) == Some(&FieldType::Timestamp);
            let is_day = |s: &str| (times || key == "added_at") && date(s);
            let bound = |s: &str, end: bool| match () {
                _ if !is_day(s) => literal(s),
                _ if times => Ok(Scalar::Timestamp(format!(
                    "{s}T{}Z",
                    if end { "23:59:59.999999999" } else { "00:00:00.000000000" }
                ))),
                _ => day(s, end).map(Scalar::Uint).ok_or_else(|| format!("{s} is not a day that Nova can search for")),
            };
            let (op, value) = match mark {
                ":" if raw.contains("..") && !raw.starts_with(['"', '*']) => {
                    let (a, b) = raw.split_once("..").unwrap();
                    match (a, b) {
                        ("", b) => (Op::Le, bound(b, true)?),
                        (a, "") => (Op::Ge, bound(a, false)?),
                        _ => (Op::Between(bound(b, true)?), bound(a, false)?),
                    }
                }
                ":" if raw.len() > 1 && raw.starts_with('*') => {
                    let text = raw[1..].trim_matches('"');
                    let reference = schema.get(key) == Some(&FieldType::Reference);
                    (Op::Contains, if reference { Scalar::Iri(text.into()) } else { Scalar::Text(text.to_lowercase()) })
                }
                ":" | "=" if is_day(raw) => (Op::Between(bound(raw, true)?), bound(raw, false)?),
                ":" => (Op::Prefix, literal(raw)?),
                "=" => (Op::Eq, literal(raw)?),
                "<" => (Op::Lt, bound(raw, false)?),
                ">" => (Op::Gt, bound(raw, true)?),
                "<=" => (Op::Le, bound(raw, true)?),
                ">=" => (Op::Ge, bound(raw, false)?),
                _ => return Err("Unknown comparison".into()),
            };
            q.filters.push(Filter { field: key.into(), op, value });
        }
        q.validate()?;
        Ok(q)
    }
    pub fn validate(&self) -> Result<(), String> {
        let field = |s: &str| !s.is_empty() && s.len() <= 128;
        if self.filters.len() + self.words.len() > 32
            || !field(&self.sort)
            || self.words.iter().any(|s| !field(s))
            || self.filters.iter().any(|f| {
                !field(&f.field)
                    || !f.value.valid()
                    || matches!(&f.op,Op::Between(v) if !v.valid()||v.kind()!=f.value.kind()||v<&f.value)
            })
        {
            return Err("Invalid field, value or range, or more than 32 search terms".into());
        }
        Ok(())
    }
    pub fn matches(&self, f: &FileEntry, schema: &Schema) -> bool {
        if !self.filters.iter().all(|p| {
            values(f, &p.field, schema).iter().any(|x| {
                let y = &p.value;
                if let (Scalar::Text(v), Scalar::Text(part)) | (Scalar::Iri(v), Scalar::Iri(part)) = (x, y) {
                    match p.op {
                        Op::Prefix => return v.starts_with(part),
                        Op::Contains => return v.contains(part.as_str()),
                        _ => (),
                    }
                }
                x.kind() == y.kind()
                    && match &p.op {
                        Op::Eq | Op::Prefix | Op::Contains => x == y,
                        Op::Lt => x < y,
                        Op::Gt => x > y,
                        Op::Le => x <= y,
                        Op::Ge => x >= y,
                        Op::Between(end) => x >= y && x <= end,
                    }
            })
        }) {
            return false;
        }
        if self.words.is_empty() {
            return true;
        }
        let words = f.files.as_ref().map(|f| f.words.as_str()).unwrap_or_default();
        let fields = serde_json::to_string(&f.fields).unwrap_or_default();
        let data = format!("{} {fields} {words}", f.name).to_lowercase();
        self.words.iter().all(|w| data.split(|c: char| !c.is_alphanumeric()).any(|s| s.starts_with(w)))
    }
    /// The rank of an entry with this sort key.
    pub(crate) fn key(&self, key: Option<Scalar>) -> Rank {
        Rank(key, self.descending)
    }
    pub(crate) fn rank(&self, f: &FileEntry, schema: &Schema) -> Rank {
        let iter = values(f, &self.sort, schema).into_iter();
        Rank(if self.descending { iter.max() } else { iter.min() }, self.descending)
    }
}
#[derive(Debug, Eq, PartialEq, Clone)]
pub(crate) struct Rank(Option<Scalar>, bool);
impl Ord for Rank {
    fn cmp(&self, other: &Self) -> Ordering {
        self.1.cmp(&other.1).then_with(|| match (&self.0, &other.0) {
            (Some(a), Some(b)) => {
                if self.1 {
                    b.cmp(a)
                } else {
                    a.cmp(b)
                }
            }
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            _ => Ordering::Equal,
        })
    }
}
impl PartialOrd for Rank {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub trait SearchEngine {
    fn scan(&self, query: &Query, k: usize, visit: &mut dyn FnMut(FileEntry)) -> Result<(), String>;
    fn search(&self, q: &Query, schema: &Schema, k: usize) -> Result<Vec<FileEntry>, String> {
        q.validate()?;
        let mut best = BTreeMap::new();
        self.scan(q, k, &mut |f| {
            if q.matches(&f, schema) {
                best.insert((q.rank(&f, schema), f.id), f);
                if best.len() > k {
                    best.pop_last();
                }
            }
        })?;
        Ok(best.into_values().collect())
    }
}
impl SearchEngine for [FileEntry] {
    fn scan(&self, _: &Query, _: usize, visit: &mut dyn FnMut(FileEntry)) -> Result<(), String> {
        for f in self {
            visit(f.clone())
        }
        Ok(())
    }
}
