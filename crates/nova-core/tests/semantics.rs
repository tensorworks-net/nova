use serde_json::{json, Value};
use std::fs;
use tempfile::tempdir;
use tensorworks_nova::{protocol::Config, query::FieldType, FetchOutcome, Nova, SearchMode};

fn config(alias: &str) -> Config {
    Config {
        schema: serde_json::from_value(json!({alias:"reference","title":"text","issued":"date","genre":"keyword"}))
            .unwrap(),
        semantics: serde_json::from_value(json!({
            "class":"schema:Book",
            "properties":{
                alias:{"iri":"dct:creator","required":true},
                "title":{"iri":"dct:title","single":true},
                "issued":{"iri":"dct:issued"},
                "genre":{"iri":"schema:genre","allowed":["Essay","Novel"]}
            },
            "about":{"dct:description":"Shared books","dct:license":{"@id":"https://example.org/License"}}
        }))
        .unwrap(),
        ..Default::default()
    }
}
#[test]
fn validation_and_shapes() {
    let mut c = config("author");
    c.validate().unwrap();
    for bad in [
        json!({}),
        json!({"author":[]}),
        json!({"author":null}),
        json!({"author":"Someone"}),
        json!({"author":[["urn:person:A"]]}),
        json!({"author":"urn:person:A","title":["one","two"]}),
        json!({"author":"urn:person:A","genre":"No"}),
        json!({"author":"urn:person:A","issued":"tomorrow"}),
    ] {
        assert!(c.check_fields(bad.as_object().unwrap()).is_err(), "{bad}");
    }
    c.check_fields(json!({"author":["urn:person:A","urn:person:B"],"genre":"Novel"}).as_object().unwrap()).unwrap();
    assert_eq!(c.context()["@context"]["author"]["@type"], "@id");
    assert_eq!(c.shapes()["sh:property"][0]["sh:minCount"], 1);
    assert_eq!(c.shapes()["sh:property"][0]["sh:nodeKind"]["@id"], "sh:IRI");
    c.semantics.properties.get_mut("author").unwrap().iri = "http://purl.org/dc/terms/title".into();
    assert!(c.validate().is_err());
    c = config("author");
    c.semantics.about.insert("dct:license".into(), json!({"@id":"relative"}));
    assert!(c.validate().is_err());
}

#[test]
fn aliases_graphs_and_peer_queries() -> Result<(), String> {
    let dir = tempdir().unwrap();
    let n = Nova::open(dir.path().join("owner"))?;
    n.generate_key("demo", None)?;
    let a = n.create_index("Books")?.id;
    let b = n.create_index("Stories")?.id;
    let input = dir.path().join("title.txt");
    fs::write(&input, b"demo").unwrap();
    let iri = "https://example.org/people/Case";
    for (id, key) in [(&a, "author"), (&b, "writer")] {
        n.configure(id, &config(key))?;
        n.add_files(
            id,
            std::slice::from_ref(&input),
            json!({key:iri,"title":"Blue","issued":"2026-04-02"}).as_object().unwrap(),
        )?;
    }
    let pa = n.publish(&a, "demo", None)?;
    let pb = n.publish(&b, "demo", None)?;
    let query = format!("dct:creator={iri} dct:issued>=2026-03-01");
    assert_eq!(n.search(None, &query, 20, 0)?.hits.len(), 2);
    assert!(n.search(None, &query.to_lowercase(), 20, 0)?.hits.is_empty());
    assert_eq!(n.search(None, "<http://purl.org/dc/terms/title>=Blue", 20, 0)?.hits.len(), 2);
    assert_eq!(n.search(None, "rdf:type=schema:Book", 20, 0)?.hits.len(), 2);
    let q = "SELECT ?g ?creator WHERE { GRAPH ?g { ?s dct:creator ?creator } }";
    let results = n.sparql(None, q)?;
    assert_eq!(results["results"]["bindings"].as_array().unwrap().len(), 2);
    assert_eq!(results["results"]["bindings"][0]["creator"]["value"], iri);
    let mut out = vec![];
    n.write_jsonld(&a, &mut out)?;
    let graph: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(graph[0]["@id"], format!("nova:version:{}", pa.id));
    assert!(graph.to_string().contains("http://www.w3.org/2001/XMLSchema#date"));
    assert!(graph.to_string().contains("https://example.org/License"));
    let hit = n.file(&a, 1)?;
    let relation: Value = serde_json::from_str(&n.entry_jsonld(&hit, Some("author"))?).unwrap();
    let subject = tensorworks_nova::url(&pa.index_id, Some(1));
    let creator = "http://purl.org/dc/terms/creator";
    assert_eq!(relation[0]["@id"], subject);
    assert_eq!(relation[0][creator][0]["@id"], iri);
    assert_eq!(relation[0].as_object().unwrap().len(), 2);
    let full: Value = serde_json::from_str(&n.entry_jsonld(&hit, None)?).unwrap();
    assert_eq!(full[0]["@id"], subject);
    assert_eq!(full[0][creator], relation[0][creator]);
    assert!(full.to_string().contains("http://www.w3.org/2001/XMLSchema#date"));
    assert!(full.to_string().contains("Blue"));
    assert!(n.entry_jsonld(&hit, Some("absent")).is_err());
    let server = n.serve_direct()?;
    let mut reader = Nova::open(dir.path().join("reader"))?;
    reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    assert!(matches!(reader.fetch_light(&pa.id, Some(&pa.signer))?, FetchOutcome::Done { .. }));
    let found = reader.search_mode(Some(&pa.index_id), &query, 20, 0, SearchMode::Distributed)?;
    assert_eq!(found.hits.len(), 1);
    reader.fetch(&pb.id, Some(&pb.signer), |_, _| {})?;
    assert_eq!(reader.sparql(Some(&pb.index_id), q)?["results"]["bindings"][0]["creator"]["value"], iri);
    let copy = reader.create_index("New books")?.id;
    let mut cfg = Config::default();
    reader.import_vocabulary(&copy, &pb.index_id, &mut cfg)?;
    assert_eq!(cfg.semantics.source, Some(pb.id));
    assert!(cfg.semantics.about.is_empty());
    reader.configure(&copy, &cfg)?;
    reader.add_entry(&copy, &found.hits[0], None)?;
    assert_eq!(reader.file(&copy, 1)?.file.fields["writer"], iri);
    let mut edit = n.index_config(&a)?;
    edit.semantics.properties.get_mut("author").unwrap().iri = "dct:contributor".into();
    n.configure(&a, &edit)?;
    assert!(n.is_publishable(&a)?);
    assert!(n.unpublished_changes(&a, 0, 10)?.semantics.is_some());
    assert_eq!(n.sparql(Some(&a), q)?["results"]["bindings"][0]["creator"]["value"], iri);
    let next = n.publish(&a, "demo", None)?;
    assert_ne!(pa.id, next.id);
    assert_eq!(next.index_id, pa.index_id);
    assert!(n.sparql(Some(&a), q)?["results"]["bindings"].as_array().unwrap().is_empty());
    Ok(())
}

#[test]
fn backlinks_and_taxonomy() -> Result<(), String> {
    let dir = tempdir().unwrap();
    let n = Nova::open(dir.path().join("node"))?;
    n.generate_key("demo", None)?;
    let a = n.create_index("Topics")?.id;
    let mut c = config("parent");
    c.semantics.class = "skos:Concept".into();
    let prop = c.semantics.properties.get_mut("parent").unwrap();
    prop.iri = "skos:broader".into();
    prop.required = false;
    n.configure(&a, &c)?;
    for name in ["Arts", "Music", "Jazz"] {
        let input = dir.path().join(name);
        fs::write(&input, name).unwrap();
        let mut v = json!({"title":name});
        if name != "Arts" {
            let parent = n.related(&n.file(&a, if name == "Music" { 1 } else { 2 })?)?.subject;
            v["parent"] = json!([parent]);
        }
        n.add_files(&a, &[input], v.as_object().unwrap())?;
        n.publish(&a, "demo", None)?;
    }
    let links = n.related(&n.file(&a, 2)?)?;
    assert_eq!(links.incoming[0].1, "Jazz");
    assert_eq!(links.outgoing[0].0, "skos:broader");
    assert_eq!(links.labels.get(&links.outgoing[0].1).unwrap(), "Arts");
    let ask = r#"ASK { ?j dct:title "Jazz" . ?j skos:broader+ ?a . ?a dct:title "Arts" }"#;
    assert_eq!(n.sparql(None, ask)?["boolean"], true);
    Ok(())
}

#[test]
fn inline_contexts_are_offline_and_atomic() {
    let mut cfg = Config::default();
    cfg.import_context(&json!({"@context":{
        "dc":"http://purl.org/dc/terms/","title":"dc:title",
        "writer":{"@id":"dc:creator","@type":"@id"},
        "published":{"@id":"dc:issued","@type":"xsd:date"}
    }}))
    .unwrap();
    assert_eq!(cfg.semantics.alias("dct:creator"), Some("writer"));
    let mut copy = Config::default();
    copy.import_context(&cfg.context()).unwrap();
    assert_eq!(copy.schema, cfg.schema);
    assert_eq!(copy.context(), cfg.context());
    for bad in [
        json!({"@context":"https://example.org/ctx"}),
        json!({"@import":"https://example.org/ctx"}),
        json!({"other":"dc:creator","name":{"@id":"schema:name","@container":"@set"}}),
    ] {
        assert!(copy.import_context(&bad).is_err());
        assert_eq!(copy.context(), cfg.context());
    }
}

#[test]
fn automatic_keys_are_stable_and_labels_do_not_change_identity() -> Result<(), String> {
    use tensorworks_nova::semantic::property_name;
    for (predicate, expected) in [
        ("dct:isPartOf", "Is Part Of"),
        ("schema:isbn", "ISBN"),
        ("http://www.w3.org/2004/02/skos/core#prefLabel", "Preferred Label"),
        ("https://example.org/vocabulary#track_number", "Track Number"),
        ("urn:editor:URLValue", "URL Value"),
    ] {
        assert_eq!(property_name(predicate), expected);
    }

    let home = tempdir().unwrap();
    let owner = Nova::open(home.path().join("owner"))?;
    let id = owner.create_index("Recordings")?.id;
    owner.generate_key("editor", None)?;
    let path = home.path().join("sound");
    fs::write(&path, "sound").unwrap();
    let add = |fields: Value| owner.add_files(&id, std::slice::from_ref(&path), fields.as_object().unwrap());
    add(json!({"title":"local"}))?;
    add(json!({"dct:title":"Blue", "dct:creator":"urn:artist:1","https://example.org/name":"Name"}))?;
    let mut cfg = owner.index_config(&id)?;
    assert_eq!(cfg.semantics.alias("dct:title"), Some("title_2"));
    assert_eq!(owner.unmapped_fields(&id, &cfg)?, ["title"]);
    assert_eq!(cfg.semantics.alias("https://example.org/name"), Some("property_name"));
    assert_eq!(owner.file(&id, 2)?.file.fields["title_2"], "Blue");
    assert_eq!(owner.search(Some(&id), "dct:title=local", 10, 0)?.hits.len(), 0);
    let first = owner.publish(&id, "editor", None)?;
    let p = cfg.semantics.properties.get_mut("creator").unwrap();
    assert_eq!(p.display_name(), "Creator");
    p.label = "Recording Artist".into();
    owner.configure(&id, &cfg)?;
    assert_eq!(owner.file(&id, 2)?.file.fields["creator"], "urn:artist:1");
    assert_eq!(owner.search(Some(&id), "creator=urn:artist:1", 10, 0)?.hits.len(), 1);
    owner.publish(&id, "editor", None)?;
    let server = owner.serve_direct()?;
    let mut reader = Nova::open(home.path().join("reader"))?;
    reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    reader.fetch(&first.index_id, Some(&first.signer), |_, _| {})?;
    let remote = reader.index_config(&first.index_id)?;
    assert_eq!(remote.semantics.properties["creator"].display_name(), "Recording Artist");
    assert_eq!(reader.search(None, "dct:creator=urn:artist:1", 10, 0)?.hits.len(), 1);
    assert!(remote.shapes().to_string().contains("Recording Artist"));
    let bad = json!({"dct:issued":"bad date"});
    assert!(owner.set_fields(&id, 2, bad.as_object().unwrap().clone()).is_err());
    assert!(owner.index_config(&id)?.semantics.alias("dct:issued").is_none());
    assert!(add(json!({"dct:title":"Blue","http://purl.org/dc/terms/title":"Green"})).is_err());
    owner.set_fields(
        &id,
        2,
        json!({"dct:title":"Gold","https://example.org/member":{"@id":"urn:member:1"}}).as_object().unwrap().clone(),
    )?;
    assert_eq!(owner.file(&id, 2)?.file.fields["title_2"], "Gold");
    assert_eq!(owner.search(Some(&id), "<https://example.org/member>=urn:member:1", 10, 0)?.hits.len(), 1);
    Ok(())
}

#[test]
fn references_retain_distinct_historical_labels() -> Result<(), String> {
    let dir = tempdir().unwrap();
    let n = Nova::open(dir.path().join("node"))?;
    n.generate_key("demo", None)?;
    let a = n.create_index("Topics")?.id;
    let mut c = config("parent");
    c.semantics.properties.get_mut("parent").unwrap().required = false;
    n.configure(&a, &c)?;
    let input = dir.path().join("topic");
    fs::write(&input, "topic").unwrap();
    n.add_files(&a, &[input], json!({"title":"Original"}).as_object().unwrap())?;
    let v0 = n.publish(&a, "demo", None)?;
    let exact = tensorworks_nova::version_url(&v0.id, 1);
    let live = tensorworks_nova::url(&v0.index_id, Some(1));
    n.set_fields(&a, 1, json!({"title":"Updated"}).as_object().unwrap().clone())?;
    let reference = dir.path().join("ref");
    fs::write(&reference, "ref").unwrap();
    n.add_files(&a, &[reference], json!({"parent":[live, exact]}).as_object().unwrap())?;
    let v1 = n.publish(&a, "demo", None)?;
    let links = n.related(&n.file(&a, 2)?)?;
    assert_eq!(links.labels[&live], "Updated");
    assert_eq!(links.labels[&exact], "Original");
    assert_eq!(links.snapshots[&exact].seq, 0);
    assert!(!links.snapshots.contains_key(&live));
    n.remove_file(&a, 1)?;
    n.publish(&a, "demo", None)?;
    let links = n.related(&n.file(&a, 2)?)?;
    assert_eq!(links.labels[&exact], "Original");
    assert_eq!(links.labels[&live], "Updated");
    assert_eq!(links.snapshots[&live].removed_in, Some(2));
    assert_eq!(links.snapshots[&live].url, tensorworks_nova::version_url(&v1.id, 1));
    let ask = format!("ASK {{ ?s dct:creator <{live}>, <{exact}> }}");
    assert_eq!(n.sparql(Some(&a), &ask)?["boolean"], true);
    Ok(())
}

#[test]
fn fields_are_listed_with_names_and_searched_by_part_and_day() -> Result<(), String> {
    let dir = tempdir().unwrap();
    let n = Nova::open(dir.path().join("owner"))?;
    n.generate_key("demo", None)?;
    let file = |name: &str| {
        let path = dir.path().join(name);
        fs::write(&path, name).unwrap();
        [path]
    };
    let map = |value: Value| value.as_object().unwrap().clone();
    let artists = n.create_index("Artists")?.id;
    let mut c = config("knows");
    c.semantics.class = "schema:Person".into();
    c.semantics.properties.get_mut("knows").unwrap().required = false;
    n.configure(&artists, &c)?;
    n.add_files(&artists, &file("one"), &map(json!({"title":"The Oscillators"})))?;
    n.add_files(&artists, &file("two"), &map(json!({"title":"Mara Lind"})))?;
    let artist = n.publish(&artists, "demo", None)?.index_id;
    let (first, second) = (tensorworks_nova::url(&artist, Some(1)), tensorworks_nova::url(&artist, Some(2)));
    let albums = n.create_index("Albums")?.id;
    n.configure(&albums, &config("by"))?;
    let album = |name: &str, fields| n.add_files(&albums, &file(name), &map(fields)).map(|_| ());
    album("three", json!({"by":first,"title":"Night Market","issued":"2026-04-02","rating":8,"live":true}))?;
    album("four", json!({"by":[first, second],"title":"Blue 50%","issued":"2025-01-31","mood":"calm"}))?;
    let published = n.publish(&albums, "demo", None)?;

    let keys = n.local_metadata_keys(Some(&albums))?;
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[&albums], ["by", "issued", "live", "mood", "rating", "title"]);
    assert_eq!(n.local_metadata_keys(None)?[&artists], ["title"]);
    let all = n.search_fields(None)?;
    let of = |key: &str| all.iter().find(|f| f.key == key).unwrap_or_else(|| panic!("{key}: {all:?}"));
    assert_eq!(of("dct:creator").label, "Creator");
    assert_eq!(
        of("dct:creator").values,
        [(second.clone(), "Mara Lind".into()), (first.clone(), "The Oscillators".into())]
    );
    assert_eq!(of("dct:title").values.len(), 4, "one field, whatever each index calls it");
    assert_eq!(of("schema:genre").values.len(), 2, "the values that are allowed");
    assert_eq!(of("rdf:type").values.len(), 2);
    assert_eq!((&of("rating").kind, &of("live").kind), (&FieldType::Number, &FieldType::Boolean));
    assert_eq!(of("mood").values, [("calm".into(), "calm".into())]);
    let own = n.search_fields(Some(&albums))?;
    assert!(own.iter().any(|f| f.key == "by" && f.label == "Creator" && f.values.len() == 2));
    assert!(!own.iter().any(|f| f.key == "rdf:type" || f.key == "knows"));

    let today = chrono::Local::now().format("%Y-%m-%d");
    let queries = [
        ("dct:title:*market".to_owned(), 1),
        ("dct:title:*\"T MARK\"".into(), 1),
        ("dct:title:*50%".into(), 1),
        ("dct:title:*5_%".into(), 0),
        ("<http://purl.org/dc/terms/title>:night".into(), 1),
        ("dct:title:market".into(), 0),
        ("mood:*al".into(), 1),
        (format!("dct:creator={second}"), 1),
        (format!("dct:creator={first} dct:title:*night"), 1),
        ("dct:issued>=2026-04-02 dct:issued<=2026-04-02".into(), 1),
        ("rdf:type=schema:Person".into(), 2),
        (format!("added_at={today}"), 4),
        (format!("added_at>={today} added_at<={today}"), 4),
        ("added_at<2026-01-01".into(), 0),
        (format!("added_at>{today}"), 0),
    ];
    let server = n.serve_direct()?;
    let mut reader = Nova::open(dir.path().join("reader"))?;
    reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    reader.fetch_light(&published.id, Some(&published.signer))?;
    for (query, count) in &queries {
        assert_eq!(n.search(None, query, 20, 0)?.hits.len(), *count, "{query}");
        let own = n.search(Some(&albums), query, 20, 0)?.hits.len();
        for mode in [SearchMode::Distributed, SearchMode::Verify] {
            let far = reader.search_mode(Some(&published.index_id), query, 20, 0, mode)?;
            assert_eq!(far.hits.len(), own, "{query}");
            assert!(far.complete || mode == SearchMode::Distributed, "{query}: {:?}", far.warnings);
        }
    }
    // A lightweight index has declared fields. Nothing is known about their values.
    let light = reader.search_fields(None)?;
    assert!(reader.local_metadata_keys(None)?.is_empty());
    assert!(light.iter().any(|f| f.key == "dct:title" && f.values.is_empty()));
    assert!(light.iter().any(|f| f.key == "schema:genre" && f.values.len() == 2));
    Ok(())
}

#[test]
fn clipboard_jsonld_preserves_local_structured_values_and_empty_fields() -> Result<(), String> {
    let dir = tempdir().unwrap();
    let n = Nova::open(dir.path().join("profile"))?;
    let index = n.create_index("Draft")?.id;
    let path = dir.path().join("entry.txt");
    fs::write(&path, b"entry").unwrap();
    n.add_files(&index, &[path], &Default::default())?;
    let mut hit = n.file(&index, 1)?;
    hit.file.fields =
        json!({"a/b":{"@id":"literal"}, "empty":[], "none":null, "flag":false}).as_object().unwrap().clone();
    let record: Value = serde_json::from_str(&n.entry_jsonld(&hit, None)?).unwrap();
    let subject = tensorworks_nova::url(&index, Some(1));
    assert_eq!(record[0]["@id"], subject);
    for (field, encoded) in [("a/b", "a%2Fb"), ("empty", "empty"), ("none", "none")] {
        let single: Value = serde_json::from_str(&n.entry_jsonld(&hit, Some(field))?).unwrap();
        let predicate = format!("nova:index:{index}/property/{encoded}");
        assert_eq!(single[0]["@id"], subject);
        let literal = &single[0][&predicate][0];
        assert_eq!(literal, &record[0][&predicate][0]);
        assert_eq!(literal["@type"], tensorworks_nova::semantic::expand("rdf:JSON"));
        assert_eq!(serde_json::from_str::<Value>(literal["@value"].as_str().unwrap()).unwrap(), hit.file.fields[field]);
    }
    assert!(record.to_string().contains("XMLSchema#boolean"));
    Ok(())
}
