//! Addresses of indexes and their entries, as in the RDF export and in reference fields.
use crate::parse_hash;

const INDEX: &str = "nova:index:";
const VERSION: &str = "nova:version:";
const ENTRY: &str = "/entry/";

/// The address of an index by its permanent ID, or of one file or folder in it.
pub fn url(index_id: &str, entry: Option<u64>) -> String {
    let entry = entry.map(|id| format!("{ENTRY}{id}")).unwrap_or_default();
    format!("{INDEX}{index_id}{entry}")
}

/// A particular signed state of an entry, including its metadata at that time.
pub fn version_url(version: &str, entry: u64) -> String {
    format!("{VERSION}{version}{ENTRY}{entry}")
}

fn parts(rest: &str) -> Option<(String, Option<u64>)> {
    let (id, entry) = match rest.split_once(ENTRY) {
        Some((id, entry)) => {
            let n: u64 = entry.parse().ok()?;
            if !(1..=i64::MAX as u64).contains(&n) || entry != n.to_string() {
                return None;
            }
            (id, Some(n))
        }
        None => (rest, None),
    };
    if id.len() != 64 {
        return None;
    }
    Some((hex::encode(parse_hash(id)?), entry))
}

/// Parse a permanent index or entry address. A version hash must never be treated as an index ID.
pub fn parse_url(text: &str) -> Option<(String, Option<u64>)> {
    parts(text.trim().strip_prefix(INDEX)?)
}

/// A bare version IRI names an RDF graph. Only an entry in it is an entry link.
pub fn parse_version_url(text: &str) -> Option<(String, u64)> {
    let (version, entry) = parts(text.trim().strip_prefix(VERSION)?)?;
    Some((version, entry?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_links_are_distinct_even_for_genesis() {
        let hash = "ab".repeat(32);
        let link = version_url(&hash.to_uppercase(), 5);
        assert_eq!(parse_version_url(&link), Some((hash.clone(), 5)));
        assert!(parse_url(&link).is_none());
        assert!(parse_version_url(&url(&hash, Some(5))).is_none());
        assert!(parse_version_url(&format!("nova:version:{hash}")).is_none());
        for bad in ["", "0", "-1", "+1", "05", "1/2", "9223372036854775808"] {
            assert!(parse_version_url(&format!("nova:version:{hash}/entry/{bad}")).is_none());
            assert!(parse_url(&format!("nova:index:{hash}/entry/{bad}")).is_none());
        }
    }
}
