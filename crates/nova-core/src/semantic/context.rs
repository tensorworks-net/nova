//! The finite, offline subset of JSON-LD term definitions usable as Nova fields.
//! Normalize prefixes on import. Peers only receive the resulting field definitions.
use super::*;

fn namespace(v: &str) -> bool {
    v.ends_with(['/', '#', ':']) && is_iri(v)
}

impl Config {
    /// Import a local @context with string aliases, prefix definitions and
    /// {"@id":..., "@type":...} terms. Unsupported constructs fail as a unit.
    pub fn import_context(&mut self, document: &Value) -> Result<(), String> {
        let terms = document
            .get("@context")
            .unwrap_or(document)
            .as_object()
            .ok_or("Supply an inline JSON-LD context object. Nova never retrieves remote contexts.")?;
        let mut next = self.clone();
        let resolve = |name: &str| -> Result<String, String> {
            if let Some((prefix, suffix)) = name.split_once(':') {
                if let Some(base) = terms.get(prefix).and_then(Value::as_str).filter(|s| namespace(s)) {
                    return term(&format!("{base}{suffix}"));
                }
            }
            term(name)
        };
        for (alias, def) in terms {
            if alias.starts_with('@') {
                return Err(format!("Unsupported context keyword {alias}"));
            }
            if def.as_str().is_some_and(namespace) {
                continue;
            }
            let (iri, ty) = if let Some(s) = def.as_str() {
                (s, None)
            } else {
                let obj = def.as_object().ok_or_else(|| format!("Missing definition for {alias}"))?;
                if obj.keys().any(|k| k != "@id" && k != "@type") {
                    return Err(format!("Unsupported term definition for {alias}"));
                }
                let iri = obj.get("@id").and_then(Value::as_str).ok_or_else(|| format!("{alias} needs @id"))?;
                let ty = obj.get("@type").map(|t| t.as_str().ok_or("Expected a string for @type")).transpose()?;
                (iri, ty)
            };
            let iri = resolve(iri)?;
            let kind = match ty {
                None => next.schema.get(alias).cloned().unwrap_or(FieldType::Text),
                Some("@id") => FieldType::Reference,
                Some(t) => {
                    let datatype_iri = resolve(t)?;
                    [
                        FieldType::Text,
                        FieldType::Integer,
                        FieldType::Unsigned,
                        FieldType::Number,
                        FieldType::Date,
                        FieldType::Timestamp,
                        FieldType::Boolean,
                    ]
                    .into_iter()
                    .find(|kind| expand(datatype(kind)) == datatype_iri)
                    .ok_or_else(|| format!("Unsupported datatype {t}"))?
                }
            };
            next.schema.insert(alias.clone(), kind);
            next.semantics.properties.entry(alias.clone()).or_default().iri = iri;
        }
        next.validate()?;
        *self = next;
        Ok(())
    }
}
