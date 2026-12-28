//! Construct graphs from locally held signed snapshots. Do not put an unpublished
//! edit in a graph named after a signature. No HTTP, discovery or follow calls.
use super::*;
use crate::{index, protocol, Hit};
use oxigraph::{
    io::{RdfFormat, RdfSerializer},
    model::{GraphName, Literal, NamedNode, Quad, Term},
    sparql::{
        results::{QueryResultsFormat, QueryResultsSerializer},
        QueryResults, SparqlEvaluator,
    },
    store::Store,
};

fn node(iri: &str) -> Result<NamedNode, String> {
    NamedNode::new(iri).map_err(err)
}
fn object(value: &Value, kind: Option<&FieldType>) -> Result<Term, String> {
    if let Some(iri) = value
        .get("@id")
        .and_then(Value::as_str)
        .filter(|_| kind.is_none() && value.as_object().is_some_and(|v| v.len() == 1))
    {
        return Ok(node(iri)?.into());
    }
    if kind == Some(&FieldType::Reference) {
        return Ok(node(value.as_str().ok_or("Expected a reference")?)?.into());
    }
    let lexical = value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string());
    let ty = match kind {
        Some(t) => datatype(t),
        None if value.is_boolean() => "xsd:boolean",
        None if value.is_i64() || value.is_u64() => "xsd:integer",
        None if value.is_number() => "xsd:double",
        None if value.is_string() => "xsd:string",
        None => "rdf:JSON",
    };
    Ok(Literal::new_typed_literal(lexical, node(&expand(ty))?).into())
}

fn property_iri(config: &Config, index: &str, key: &str) -> String {
    config.semantics.properties.get(key).map(|p| expand(&p.iri)).unwrap_or_else(|| {
        let encoded = url::form_urlencoded::byte_serialize(key.as_bytes()).collect::<String>();
        format!("{index}/property/{encoded}")
    })
}

struct Graph<'a> {
    name: GraphName,
    index: NamedNode,
    config: &'a Config,
    emit: &'a mut dyn FnMut(Quad) -> Result<(), String>,
}
impl Graph<'_> {
    fn add(&mut self, subject: &NamedNode, predicate: &str, value: impl Into<Term>) -> Result<(), String> {
        (self.emit)(Quad::new(subject.clone(), node(&expand(predicate))?, value.into(), self.name.clone()))
    }
    fn header(&mut self, title: &str, signer: &str) -> Result<(), String> {
        let id = self.index.clone();
        self.add(&id, "rdf:type", node("nova:Index")?)?;
        self.add(&id, "rdfs:label", Literal::new_simple_literal(title))?;
        let GraphName::NamedNode(version) = &self.name else { return Err("Missing version graph".into()) };
        self.add(&id, "dct:hasVersion", version.clone())?;
        self.add(&id, "dct:publisher", node(&format!("nova:publisher:{signer}"))?)?;
        if let Some(source) = &self.config.semantics.source {
            self.add(&id, "dct:conformsTo", node(&format!("nova:version:{source}"))?)?;
        }
        for (key, val) in &self.config.semantics.about {
            for v in items(val) {
                self.add(&id, key, object(v, None)?)?;
            }
        }
        Ok(())
    }
    fn entry(&mut self, file: &FileEntry) -> Result<(), String> {
        let id = node(&format!("{}/entry/{}", self.index.as_str(), file.id))?;
        self.add(&id, "rdf:type", node("nova:Entry")?)?;
        let class = if file.is_folder() {
            "nova:Folder"
        } else if file.index().is_some() {
            "nova:Listing"
        } else {
            "nova:File"
        };
        self.add(&id, "rdf:type", node(class)?)?;
        self.add(&id, "rdfs:label", Literal::new_simple_literal(&file.name))?;
        self.add(&id, "dct:isPartOf", self.index.clone())?;
        if let Some(other) = file.index() {
            self.add(&id, "nova:lists", node(&format!("nova:index:{}", other.index_id))?)?;
            self.add(&id, "nova:listsVersion", node(&format!("nova:version:{}", other.version))?)?;
        }
        if let Some(root) = file.root.as_ref().or_else(|| file.files.as_ref().map(|f| &f.root)) {
            self.add(&id, "nova:content", node(&format!("nova:content:{root}"))?)?;
        }
        let profile = &self.config.semantics;
        if !profile.class.is_empty() {
            self.add(&id, "rdf:type", node(&expand(&profile.class))?)?;
        }
        for (key, val) in &file.fields {
            self.property(&id, key, val)?;
        }
        Ok(())
    }

    fn property(&mut self, id: &NamedNode, key: &str, val: &Value) -> Result<(), String> {
        let kind = self.config.schema.get(key);
        let pred = property_iri(self.config, self.index.as_str(), key);
        // Nulls and empty arrays have no RDF edges. Preserve them in clipboard JSON.
        if self.name.is_default_graph() && (items(val).is_empty() || items(val).iter().any(Value::is_null)) {
            return self.add(id, &pred, Literal::new_typed_literal(val.to_string(), node(&expand("rdf:JSON"))?));
        }
        for v in items(val).iter().filter(|v| !v.is_null()) {
            // Unmapped structured JSON remains a literal, including objects named @id.
            let term = if v.is_object() || v.is_array() {
                Literal::new_typed_literal(v.to_string(), node(&expand("rdf:JSON"))?).into()
            } else {
                object(v, kind)?
            };
            self.add(id, &pred, term)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ReferenceVersion {
    pub url: String,
    pub seq: u64,
    pub removed_in: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Relations<P = String> {
    pub subject: String,
    pub outgoing: Vec<(P, String)>,
    pub labels: BTreeMap<String, String>,
    /// Explicit version references and permanent references resolved from history.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub snapshots: BTreeMap<String, ReferenceVersion>,
    pub incoming: Vec<(P, String, String)>,
    pub partial: bool,
}

pub(crate) fn label(config: &Config, name: &str, fields: &Value) -> String {
    ["skos:prefLabel", "dct:title", "schema:name"]
        .iter()
        .filter_map(|term| config.semantics.alias(term))
        .find_map(|k| fields[k].as_str())
        .unwrap_or(name)
        .to_owned()
}

impl Nova {
    fn signed_graphs(
        &self,
        scope: Option<&str>,
        mut emit: impl FnMut(Quad) -> Result<(), String>,
    ) -> Result<(), String> {
        for db in self.databases(scope)? {
            let version = db.version.or_else(|| index::load_published(&db.node.dir, &db.id).map(|p| p.id));
            let Some(version) = version else {
                if scope.is_some() {
                    return Err("Publish this index first.".into());
                }
                continue;
            };
            let store = &db.node.files;
            let hash = crate::parse_hash(&version).ok_or("Bad version")?;
            let mut local = store.clone();
            let m = index::Manifest::decode(&store.fetch_small(&mut local, &hash).map_err(err)?)?;
            let (dir, config) = protocol::header(&mut local, store, &m)?;
            if !config.reader.readable() {
                return Err(crate::access::NO_KEY.into());
            }
            let index = hex::encode(m.index_id_or(&hash)?);
            let mut graph = Graph {
                name: node(&format!("nova:version:{version}"))?.into(),
                index: node(&format!("nova:index:{index}"))?,
                config: &config,
                emit: &mut emit,
            };
            graph.header(&m.name, &m.signer_hex())?;
            protocol::walk_metadata(&mut local, store, &config, &dir.metadata, "", &mut |file| graph.entry(&file))
                .map_err(|e| format!("{} needs complete local metadata. {e}", m.name))?;
        }
        Ok(())
    }

    /// Expanded JSON-LD for the visible entry or one of its original metadata keys.
    /// Local edits use the default graph, never a graph named for a signed snapshot.
    pub fn entry_jsonld(&self, hit: &Hit, key: Option<&str>) -> Result<String, String> {
        let config = self.index_config(&hit.index_id)?;
        let id = index::load_published(&self.of(&hit.index_id).dir, &hit.index_id)
            .map(|p| p.index_id)
            .unwrap_or_else(|| hit.index_id.clone());
        let index = node(&crate::url(&id, None))?;
        let mut out =
            RdfSerializer::from_format(RdfFormat::JsonLd { profile: Default::default() }).for_writer(Vec::new());
        let mut graph = Graph {
            name: GraphName::DefaultGraph,
            index,
            config: &config,
            emit: &mut |q| out.serialize_quad(&q).map_err(err),
        };
        if let Some(key) = key {
            let value = hit.file.fields.get(key).ok_or("This metadata property is no longer available.")?;
            graph.property(&node(&crate::url(&id, Some(hit.file.id)))?, key, value)?;
        } else {
            graph.entry(&hit.file)?;
        }
        // The streaming serializer can emit separate nodes for each predicate.
        // A clipboard record has one subject, including when a field has multiple targets.
        let fragments: Vec<Map<String, Value>> = serde_json::from_slice(&out.finish().map_err(err)?).map_err(err)?;
        let mut record = Map::new();
        for fragment in fragments {
            for (key, value) in fragment {
                match value {
                    Value::Array(mut values) => {
                        let slot = record.entry(key).or_insert_with(|| Value::Array(vec![]));
                        slot.as_array_mut().ok_or("Inconsistent JSON-LD property")?.append(&mut values);
                    }
                    value => {
                        record.insert(key, value);
                    }
                }
            }
        }
        serde_json::to_string_pretty(&[record]).map_err(err)
    }

    /// Stream expanded JSON-LD without materializing the dataset.
    pub fn write_jsonld(&self, index: &str, writer: impl std::io::Write) -> Result<(), String> {
        let mut out = RdfSerializer::from_format(RdfFormat::JsonLd { profile: Default::default() }).for_writer(writer);
        self.signed_graphs(Some(index), |q| out.serialize_quad(&q).map_err(err))?;
        out.finish().map_err(err)?;
        Ok(())
    }

    /// Finish the complete stream before replacing an existing export.
    pub fn export_jsonld(&self, index: &str, path: &std::path::Path) -> Result<(), String> {
        use std::io::Write;
        let mut file =
            tempfile::NamedTempFile::new_in(path.parent().unwrap_or_else(|| std::path::Path::new("."))).map_err(err)?;
        let mut writer = std::io::BufWriter::new(&mut file);
        self.write_jsonld(index, &mut writer)?;
        writer.flush().map_err(err)?;
        drop(writer);
        file.persist(path).map_err(err)?;
        Ok(())
    }

    /// Build a transient graph only on explicit local requests. SERVICE and HTTP
    /// support are absent from the Oxigraph build.
    pub fn sparql(&self, scope: Option<&str>, query: &str) -> Result<Value, String> {
        let mut eval = SparqlEvaluator::new();
        for &(prefix, iri) in PREFIXES {
            eval = eval.with_prefix(prefix, iri).map_err(err)?;
        }
        let mut prepared = eval.parse_query(query).map_err(err)?;
        if prepared.dataset().is_default_dataset() {
            prepared.dataset_mut().set_default_graph_as_union();
        }
        let store = Store::new().map_err(err)?;
        let mut batch = Vec::with_capacity(4096);
        self.signed_graphs(scope, |quad| {
            batch.push(quad);
            if batch.len() == 4096 {
                store.extend(batch.drain(..)).map_err(err)?;
            }
            Ok(())
        })?;
        store.extend(batch).map_err(err)?;
        let serializer = QueryResultsSerializer::from_format(QueryResultsFormat::Json);
        let bytes = match prepared.on_store(&store).execute().map_err(err)? {
            QueryResults::Boolean(b) => serializer.serialize_boolean_to_writer(Vec::new(), b).map_err(err)?,
            QueryResults::Solutions(rows) => {
                let mut out =
                    serializer.serialize_solutions_to_writer(Vec::new(), rows.variables().to_vec()).map_err(err)?;
                for row in rows {
                    out.serialize(&row.map_err(err)?).map_err(err)?;
                }
                out.finish().map_err(err)?
            }
            QueryResults::Graph(triples) => {
                let mut out = RdfSerializer::from_format(RdfFormat::JsonLd { profile: Default::default() })
                    .for_writer(Vec::new());
                for triple in triples {
                    out.serialize_triple(&triple.map_err(err)?).map_err(err)?;
                }
                out.finish().map_err(err)?
            }
        };
        serde_json::from_slice(&bytes).map_err(err)
    }

    /// Follow only explicit references. Read reverse links from the existing
    /// (key, value) index, then compare the original value case-sensitively.
    pub fn related(&self, hit: &Hit) -> Result<Relations, String> {
        self.relations(hit, |_, cfg, key| {
            cfg.and_then(|c| c.semantics.properties.get(key)).map_or_else(|| key.into(), |p| p.iri.clone())
        })
    }

    /// Resolve each link using the vocabulary of the index that declares it.
    /// Incoming links may use the same local key for entirely different properties.
    pub fn related_named(&self, hit: &Hit) -> Result<Relations<Property>, String> {
        self.relations(hit, |root, cfg, key| {
            let Some(cfg) = cfg else {
                return Property { label: "Lists index".into(), iri: key.into(), ..Default::default() };
            };
            let label =
                cfg.semantics.properties.get(key).map(Property::display_name).unwrap_or_else(|| property_name(key));
            Property { iri: property_iri(cfg, &crate::url(root, None), key), label, ..Default::default() }
        })
    }

    fn relations<P: Clone>(
        &self,
        hit: &Hit,
        describe: impl Fn(&str, Option<&Config>, &str) -> P,
    ) -> Result<Relations<P>, String> {
        let permanent =
            |id: &str| index::load_published(&self.of(id).dir, id).map(|p| p.index_id).unwrap_or_else(|| id.to_owned());
        let root = permanent(&hit.index_id);
        let subject = crate::url(&root, Some(hit.file.id));
        let cfg = self.index_config(&hit.index_id)?;
        let mut links = Relations {
            subject,
            outgoing: vec![],
            labels: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            incoming: vec![],
            partial: false,
        };
        if let Some(other) = hit.file.index() {
            links.outgoing.push((describe(&root, None, "nova:lists"), crate::url(&other.index_id, None)));
        }
        for (k, kind) in &cfg.schema {
            if *kind != FieldType::Reference {
                continue;
            }
            let Some(value) = hit.file.fields.get(k) else { continue };
            for v in items(value).iter().filter_map(Value::as_str) {
                links.outgoing.push((describe(&root, Some(&cfg), k), v.into()));
            }
        }
        // Group references by permanent index ID. A version must match its own
        // signed history, even if a newer row happens to have the same entry ID.
        let mut targets = BTreeMap::new();
        for (_, target) in &links.outgoing {
            let (root, entry, version) = if let Some((root, Some(entry))) = crate::parse_url(target) {
                (root, entry, None)
            } else if let Some((version, entry)) = crate::parse_version_url(target) {
                let Ok(Some(root)) = self.version_index(&version) else { continue };
                (root, entry, Some(version))
            } else {
                continue;
            };
            targets.entry(root).or_insert_with(BTreeMap::new).insert(target.clone(), (entry, version));
        }
        for db in self.databases(None)? {
            let from = db.version.as_ref().map(|_| db.id.clone()).unwrap_or_else(|| {
                index::load_published(&db.node.dir, &db.id).map(|p| p.index_id).unwrap_or_else(|| db.id.clone())
            });
            let light = db.evaluates(crate::SearchMode::Local);
            let conn = (!light).then(|| db.open()).transpose()?;
            let cfg = conn.as_ref().map(protocol::config).transpose()?;
            for (target, (id, version)) in targets.get(&from).into_iter().flatten() {
                use rusqlite::OptionalExtension;
                if let (None, Some(conn), Some(cfg)) = (version, &conn, &cfg) {
                    let row = conn
                        .query_row("SELECT name,fields FROM files WHERE id=?", [*id as i64], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .optional()
                        .map_err(err)?;
                    if let Some((name, raw)) = row {
                        let fields = serde_json::from_str(&raw).map_err(err)?;
                        links.labels.insert(target.clone(), label(cfg, &name, &fields));
                        continue;
                    }
                }
                match db.node.local_record(&db.id, *id, version.as_deref()) {
                    Ok(Some((record, config))) => {
                        let snapshot = ReferenceVersion {
                            url: record.version_url(),
                            seq: record.seq,
                            removed_in: record.removed_in,
                        };
                        links.snapshots.insert(target.clone(), snapshot);
                        links.labels.insert(
                            target.clone(),
                            label(&config, &record.file.name, &Value::Object(record.file.fields)),
                        );
                    }
                    Ok(None) => (),
                    Err(_) => links.partial = true,
                }
            }
            let (Some(conn), Some(cfg)) = (conn, cfg) else {
                links.partial = true;
                continue;
            };
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT f.id,f.name FROM file_fields a
                     JOIN files f ON f.id=a.file_id
                     WHERE a.key=?1 AND a.value=?2 AND a.value COLLATE BINARY=?2 LIMIT 101",
                )
                .map_err(err)?;
            for (k, kind) in &cfg.schema {
                if *kind != FieldType::Reference {
                    continue;
                }
                let pred = describe(&from, Some(&cfg), k);
                let rows = stmt
                    .query_map([k, &links.subject], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                    .map_err(err)?;
                for row in rows {
                    if links.incoming.len() >= 100 {
                        links.partial = true;
                        return Ok(links);
                    }
                    let (id, name) = row.map_err(err)?;
                    links.incoming.push((pred.clone(), name, format!("nova:index:{from}/entry/{id}")));
                }
            }
        }
        Ok(links)
    }
}
