//! Advanced search. Rows of fields, conditions and values become a query, and a query becomes rows again.
use crate::metadata::{Entry, Pick, Picks, ANSWERS};
use nova_core::query::{bytes, is_date, tokens, FieldType, Query, Schema};
use nova_core::semantic::{expand, is_iri, PREFIXES};
use nova_core::SearchField;
use std::collections::HashSet;

pub const KEYWORDS_HINT: &str = "Enter keywords or a query (optional)";
pub const FIELD_HINT: &str = "Choose or type a field";
pub const VALUE_HINT: &str = "Choose or type a value";
pub const NOTE: &str = "All filters must match. Blank values are ignored.";

/// Fold the catalogue once per dialog, keeping original indices for selection.
#[cfg(any(windows, target_os = "linux"))]
pub struct FieldNames {
    names: Vec<(String, String)>,
}

#[cfg(any(windows, target_os = "linux"))]
impl FieldNames {
    pub fn new(picks: &Picks) -> Self {
        Self { names: picks.options().iter().map(|p| (p.label.to_lowercase(), p.key.to_lowercase())).collect() }
    }

    pub fn matches(&self, text: &str) -> Vec<usize> {
        let query = text.trim().to_lowercase();
        if query.is_empty() {
            return (0..self.names.len()).collect();
        }
        let mut hits = Vec::new();
        let mut prefixes = Vec::new();
        let mut others = Vec::new();
        for (i, (label, key)) in self.names.iter().enumerate() {
            if *label == query || *key == query {
                hits.push(i);
            } else if label.starts_with(&query) || key.starts_with(&query) {
                prefixes.push(i);
            } else if label.contains(&query) || key.contains(&query) {
                others.push(i);
            }
        }
        hits.append(&mut prefixes);
        hits.append(&mut others);
        hits
    }
}

/// Typing a field's query key offers the same choices as picking its display name.
pub fn typed_field(picks: &Picks, text: &str) -> Option<usize> {
    let name = text.trim();
    picks.options().iter().position(|p| p.label.eq_ignore_ascii_case(name) || p.key == name)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Takes {
    Text,
    Reference,
    Number,
    Size,
    Date,
    Answer,
}

/// What a condition takes, its name, and how a query writes it.
const CONDITIONS: [(Takes, &str, &str); 13] = [
    (Takes::Text, "contains", ":*"),
    (Takes::Text, "is", "="),
    (Takes::Text, "starts with", ":"),
    (Takes::Reference, "is", "="),
    (Takes::Number, "at least", ">="),
    (Takes::Number, "at most", "<="),
    (Takes::Number, "is", "="),
    (Takes::Size, "at least", ">="),
    (Takes::Size, "at most", "<="),
    (Takes::Date, "from", ">="),
    (Takes::Date, "until", "<="),
    (Takes::Date, "on", "="),
    (Takes::Answer, "is", "="),
];

/// A text that is exactly this.
const IS: usize = 1;

fn first(takes: Takes) -> usize {
    CONDITIONS.iter().position(|c| c.0 == takes).unwrap()
}

/// The conditions for the same type of field.
pub fn kinds(now: usize) -> Vec<(usize, &'static str)> {
    let takes = CONDITIONS[now].0;
    CONDITIONS.iter().enumerate().filter(|(_, c)| c.0 == takes).map(|(i, c)| (i, c.1)).collect()
}

pub fn has_answers(kind: usize) -> bool {
    CONDITIONS[kind].0 == Takes::Answer
}

pub fn example(kind: usize) -> &'static str {
    match CONDITIONS[kind].0 {
        Takes::Number => "8",
        Takes::Size => "700 MB",
        Takes::Date => "2026-01-31",
        Takes::Reference => "https://… or nova:…",
        Takes::Text => "Enter a value",
        Takes::Answer => "",
    }
}

/// The fields of a search, beginning with those that every file has.
pub fn picks(fields: Vec<SearchField>) -> Picks {
    let of = |label: &str, key: &str, takes| Pick {
        label: label.into(),
        key: key.into(),
        kind: first(takes),
        iri: String::new(),
        values: vec![],
    };
    let mut all =
        vec![of("Name", "name", Takes::Text), of("Size", "size", Takes::Size), of("Added", "added_at", Takes::Date)];
    let mut labels: HashSet<_> = all.iter().map(|p| p.label.to_lowercase()).collect();
    for field in fields {
        let takes = match field.kind {
            FieldType::Text | FieldType::Keyword => Takes::Text,
            FieldType::Reference => Takes::Reference,
            FieldType::Integer | FieldType::Unsigned | FieldType::Number => Takes::Number,
            FieldType::Date | FieldType::Timestamp => Takes::Date,
            FieldType::Boolean => Takes::Answer,
        };
        // What is picked is known by its label.
        let mut label = field.label;
        if !labels.insert(label.to_lowercase()) {
            label = format!("{} ({})", label, field.key);
            labels.insert(label.to_lowercase());
        }
        let mut values = Vec::with_capacity(field.values.len());
        let mut seen = HashSet::new();
        for (value, mut label) in field.values {
            if value != label && seen.contains(&label) {
                label = format!("{label} ({value})");
            }
            seen.insert(label.clone());
            values.push((value, label));
        }
        // A value from the list is a whole one.
        let kind = if takes == Takes::Text && !values.is_empty() { IS } else { first(takes) };
        all.push(Pick { label, key: field.key, kind, iri: field.iri, values });
    }
    Picks(all)
}

/// A text as a query takes it, in quotation marks where it would mean something else without them.
fn quoted(text: &str) -> Result<String, String> {
    if text.contains(['"', '\n', '\r']) {
        return Err("leave out the quotation marks.".into());
    }
    let plain = text.starts_with(char::is_alphanumeric)
        && text.chars().all(|c| c.is_alphanumeric() || "-_".contains(c))
        && text.parse::<f64>().is_err()
        && text.parse::<bool>().is_err()
        && !is_date(text);
    Ok(if plain { text.into() } else { format!("\"{text}\"") })
}

/// A reference by its address or by the name it was listed with.
fn reference(text: &str, values: &[(String, String)]) -> Result<String, String> {
    if values.iter().any(|(value, _)| value == text) || is_iri(text) || PREFIXES.iter().any(|(p, _)| prefixed(text, p))
    {
        return Ok(text.into());
    }
    let wanted = text.to_lowercase();
    let mut like = values.iter().filter(|(_, label)| label.to_lowercase().contains(&wanted));
    match (values.iter().find(|(_, label)| label.to_lowercase() == wanted), like.next(), like.next()) {
        (Some((value, _)), ..) | (None, Some((value, _)), None) => Ok(value.clone()),
        (None, Some(_), Some(_)) => Err(format!("several values contain “{text}”. Choose one from the list.")),
        _ if values.is_empty() => Err("enter the address of an entry. Copy URL in its menu gives it.".into()),
        _ => Err(format!("there is no “{text}”. Choose a value from the list.")),
    }
}

fn prefixed(text: &str, prefix: &str) -> bool {
    text.strip_prefix(prefix).is_some_and(|rest| rest.starts_with(':'))
}

fn term(row: &Entry, picks: &Picks) -> Result<String, String> {
    let value = row.value.trim();
    let name = row.name.trim();
    let pick = picks.find(name).or_else(|| picks.options().iter().find(|p| p.label.eq_ignore_ascii_case(name)));
    let key = pick.map_or(name, |p| p.key.as_str());
    let (mut takes, label, mut mark) = CONDITIONS[row.kind];
    if let Some(pick) = pick.filter(|p| CONDITIONS[p.kind].0 != takes) {
        // The name was typed, and the condition is still that of another field.
        let same = kinds(pick.kind).into_iter().find(|(_, l)| *l == label).map_or(pick.kind, |(i, _)| i);
        (takes, _, mark) = CONDITIONS[same];
    }
    if pick.is_none() && (key.contains(|c: char| c.is_whitespace() || ":<>=\"".contains(c)) || key == "sort") {
        return Err("choose a field from the list.".into());
    }
    let value = match takes {
        Takes::Text => quoted(value)?,
        Takes::Reference => reference(value, pick.map_or(&[], |p| &p.values))?,
        Takes::Number if value.parse::<f64>().is_ok_and(f64::is_finite) => value.into(),
        Takes::Number => return Err("enter a number such as 8 or 8.5.".into()),
        Takes::Size => {
            let size: String = value.split_whitespace().collect();
            bytes(&size).map_err(|_| "enter a size such as 700 MB.")?;
            size
        }
        Takes::Date if is_date(value) => value.into(),
        Takes::Date => return Err("enter a date such as 2026-01-31.".into()),
        Takes::Answer => (value == ANSWERS[1]).to_string(),
    };
    Ok(format!("{key}{mark}{value}"))
}

/// The query that finds what was filled in. Rows without a value are left out.
pub fn query(words: &str, rows: &[Entry], picks: &Picks) -> Result<String, String> {
    let mut terms: Vec<String> = Some(words.trim().to_owned()).filter(|w| !w.is_empty()).into_iter().collect();
    for row in rows.iter().filter(|r| !r.value.trim().is_empty()) {
        if row.name.trim().is_empty() {
            return Err(format!("Choose a field for “{}”.", row.value.trim()));
        }
        terms.push(term(row, picks).map_err(|e| format!("{}: {e}", picks.label(row.name.trim())))?);
    }
    let query = terms.join(" ");
    Query::parse(&query, &Schema::new())?;
    Ok(query)
}

/// Where the name of a field ends in a term.
fn name_end(term: &str) -> Option<usize> {
    let skip = if term.starts_with('<') {
        return term.find('>').map(|i| i + 1);
    } else {
        PREFIXES.iter().find(|(p, _)| prefixed(term, p)).map_or(0, |(p, _)| p.len() + 1)
    };
    let end = |skip: usize| term[skip..].find([':', '<', '>', '=']).map(|i| i + skip);
    end(skip).or_else(|| end(0))
}

fn field<'a>(name: &str, picks: &'a Picks) -> Option<&'a Pick> {
    let iri = expand(name.trim_start_matches('<').trim_end_matches('>'));
    let same = |p: &&Pick| p.key == name || (!p.iri.is_empty() && expand(&p.iri) == iri);
    picks.options().iter().find(same)
}

fn row(token: &str, picks: &Picks) -> Option<Entry> {
    let (name, rest) = token.split_at(name_end(token)?);
    let pick = field(name, picks)?;
    let takes = CONDITIONS[pick.kind].0;
    let fits = |c: &(Takes, &str, &str)| c.0 == takes && rest.starts_with(c.2);
    let kind = CONDITIONS.iter().position(fits)?;
    let text = rest[CONDITIONS[kind].2.len()..].trim_matches('"');
    let value = match (takes, text) {
        (Takes::Answer, "true") => ANSWERS[1],
        (Takes::Answer, "false") => ANSWERS[2],
        (_, text) => text,
    };
    let row = Entry { name: pick.key.clone(), kind, value: value.into() };
    // Only what means the same once it is written again.
    let meaning =
        |rest: &str| Query::parse(&format!("x{rest}"), &Schema::new()).ok().map(|q| format!("{:?}", q.filters));
    let again = term(&row, picks).ok()?;
    (meaning(&again[pick.key.len()..]) == meaning(rest)).then_some(row)
}

/// The words and the rows that a form starts with. Whatever rows cannot show stays with the words.
pub fn read(query: &str, picks: &Picks) -> (String, Vec<Entry>) {
    let mut words = vec![];
    let mut rows = vec![];
    match tokens(query) {
        Ok(tokens) => {
            for token in tokens {
                match row(&token, picks) {
                    Some(row) => rows.push(row),
                    None => words.push(token),
                }
            }
        }
        Err(_) => words.push(query.into()),
    }
    if rows.is_empty() {
        rows.push(Entry::default());
    }
    (words.join(" "), rows)
}

#[cfg(test)]
pub(crate) fn sample() -> Picks {
    let field = |key: &str, label: &str, kind, values: &[(&str, &str)]| SearchField {
        key: key.into(),
        label: label.into(),
        iri: if key.contains(':') { key.into() } else { String::new() },
        kind,
        values: values.iter().map(|(v, l)| (v.to_string(), l.to_string())).collect(),
    };
    picks(vec![
        field(
            "dct:creator",
            "Creator",
            FieldType::Reference,
            &[("nova:index:aa/entry/2", "The Oscillators"), ("nova:index:aa/entry/3", "The Night Owls")],
        ),
        field("dct:title", "Title", FieldType::Text, &[]),
        field("schema:genre", "Genre", FieldType::Text, &[("Dub", "Dub"), ("Folk", "Folk")]),
        field("dct:issued", "Issued", FieldType::Date, &[]),
        field("live", "Live", FieldType::Boolean, &[]),
        field("rating", "rating", FieldType::Number, &[]),
        field("size_on_disk", "Size", FieldType::Text, &[]),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(picks: &Picks, label: &str, condition: &str, value: &str) -> Entry {
        let pick = picks.options().iter().find(|p| p.label == label).unwrap();
        let kind = kinds(pick.kind).into_iter().find(|(_, name)| *name == condition).unwrap().0;
        Entry { name: pick.key.clone(), kind, value: value.into() }
    }

    #[test]
    fn rows_become_a_query_and_come_back() {
        let picks = sample();
        let of = |label, condition, value| row(&picks, label, condition, value);
        for (row, term) in [
            (of("Title", "contains", "night"), "dct:title:*night"),
            (of("Title", "contains", "night market"), "dct:title:*\"night market\""),
            (of("Title", "starts with", "Blue"), "dct:title:Blue"),
            (of("Title", "is", "1984"), "dct:title=\"1984\""),
            (of("Title", "is", "a..b"), "dct:title=\"a..b\""),
            (of("Title", "contains", "*"), "dct:title:*\"*\""),
            (of("Genre", "is", "Dub"), "schema:genre=Dub"),
            (of("Creator", "is", "nova:index:aa/entry/2"), "dct:creator=nova:index:aa/entry/2"),
            (of("rating", "at least", "8.5"), "rating>=8.5"),
            (of("rating", "is", "-3"), "rating=-3"),
            (of("Size", "at most", "700 MB"), "size<=700MB"),
            (of("Size (size_on_disk)", "is", "big"), "size_on_disk=big"),
            (of("Issued", "from", "2026-01-31"), "dct:issued>=2026-01-31"),
            (of("Added", "on", "2026-01-31"), "added_at=2026-01-31"),
            (of("Live", "is", "No"), "live=false"),
        ] {
            assert_eq!(query("", std::slice::from_ref(&row), &picks).as_deref(), Ok(term));
            let (words, rows) = read(term, &picks);
            let same = Entry { value: row.value.replace(' ', ""), ..row.clone() };
            assert!(words.is_empty() && (rows == [row.clone()] || rows == [same]), "{term}: {words:?} {rows:?}");
        }
    }

    #[test]
    fn what_rows_cannot_show_stays_with_the_words() {
        let picks = sample();
        let typed = "night \"two words\" rating>3 rating:1..5 other=1 sort:rating-desc <http://purl.org/dc/terms/title>:*x live=maybe";
        let (words, rows) = read(typed, &picks);
        assert_eq!(rows, [row(&picks, "Title", "contains", "x")]);
        assert_eq!(query(&words, &[], &picks).unwrap(), typed.replace("<http://purl.org/dc/terms/title>:*x ", ""));
        assert_eq!(read("", &picks), (String::new(), vec![Entry::default()]));
        assert_eq!(read("\"open", &picks).0, "\"open");
    }

    #[test]
    fn values_are_checked_and_names_find_references() {
        let picks = sample();
        let ask = |label, condition, value| query("", &[row(&picks, label, condition, value)], &picks);
        assert_eq!(ask("Creator", "is", "oscill").as_deref(), Ok("dct:creator=nova:index:aa/entry/2"));
        for (label, condition, value, says) in [
            ("Creator", "is", "the", "Creator: several values"),
            ("Creator", "is", "Nobody", "Creator: there is no"),
            ("rating", "is", "high", "rating: enter a number"),
            ("Size", "at least", "big", "Size: enter a size"),
            ("Issued", "on", "31.1.2026", "Issued: enter a date"),
            ("Title", "is", "a \"b\"", "Title: leave out"),
        ] {
            let error = ask(label, condition, value).unwrap_err();
            assert!(error.starts_with(says), "{error}");
        }
        let entry = |name: &str, kind, value: &str| Entry { name: name.into(), kind, value: value.into() };
        assert!(query("", &[entry("", 0, "x")], &picks).unwrap_err().starts_with("Choose a field"));
        assert!(query("", &[entry("two words", 0, "x")], &picks).is_err());
        assert_eq!(query("", &[entry("mood", 0, "calm")], &picks).as_deref(), Ok("mood:*calm"));
        assert_eq!(query("a", &[entry("rating", 0, "8")], &picks).as_deref(), Ok("a rating>=8"), "a typed name");
        assert_eq!(query(" a  b ", &[entry("rating", 4, " ")], &picks).as_deref(), Ok("a  b"));
    }
}
