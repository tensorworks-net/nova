use super::*;
use crate::view::{Location, Screen};
use nova_core::semantic::{expand, Property};
use serde_json::json;
use std::sync::Arc;

fn mapped(local: &str, iri: &str, label: &str) -> Config {
    let mut cfg = Config::default();
    cfg.schema.insert(local.into(), FieldType::Text);
    let p = Property { iri: iri.into(), label: label.into(), ..Default::default() };
    cfg.semantics.properties.insert(local.into(), p);
    cfg
}

fn add(node: &Nova, id: &str, name: &str, fields: Value) {
    let path = node.directory().join(name);
    std::fs::write(&path, name).unwrap();
    node.add_files(id, &[path], fields.as_object().unwrap()).unwrap();
}

fn screen(node: &Arc<Nova>, page: Page) -> Screen {
    Screen::load(node, Location { page, ..Default::default() }, None).unwrap()
}

fn cells(s: &Screen) -> Vec<Vec<String>> {
    s.rows.iter().map(|r| s.columns.iter().map(|h| r.cell(h.slot).to_owned()).collect()).collect()
}

fn headers(s: &Screen) -> Vec<&str> {
    s.columns.iter().map(|h| h.title.as_str()).collect()
}

#[test]
fn all_files_resolves_shared_properties_by_iri_and_keeps_local_keys_separate() -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let n = Arc::new(Nova::open(dir.path())?);
    let a = n.create_index("Music")?.id;
    let b = n.create_index("Books")?.id;
    let c = n.create_index("Notes")?.id;
    n.configure(&a, &mapped("by", "dct:creator", "Artist"))?;
    n.configure(&b, &mapped("writer", &expand("dct:creator"), "Author"))?;
    n.configure(&c, &mapped("writer", "dct:title", "Title"))?;
    add(&n, &a, "A", json!({"by": ["Mara","Jane"], "rating":10, "mood":"Warm"}));
    add(&n, &b, "B", json!({"writer":"Ben","rating":2,"published":true}));
    add(&n, &c, "C", json!({"writer":"Plan", "by":"Raw", "flags":[false,true]}));
    let creator = Column::Property(expand("dct:creator"));
    let title = Column::Property(expand("dct:title"));
    let catalog = Catalog::read(&n)?;
    let mut index = Picker::read(&n, &catalog, &Page::Index(a.clone()))?;
    assert_eq!(index.selected(), Column::defaults(Some(&a)));
    index.filter("artist");
    assert_eq!(index.rows().next().unwrap().cells, ["Artist", "dct:creator", "by"]);
    index.check(0, true);
    index.filter("published");
    assert_eq!(index.rows().len(), 0);
    index.filter("");
    assert_eq!(index.selected().last(), Some(&creator), "filtering preserves checks");
    let mut all = Picker::read(&n, &catalog, &Page::Library)?;
    all.filter("writer");
    assert_eq!(
        all.rows().map(|r| &r.key).collect::<Vec<_>>(),
        [&creator, &title],
        "the same local name can map to different properties"
    );
    for term in ["ARTIST", "author", "dct:creator", &expand("dct:creator")] {
        all.filter(term);
        assert_eq!(all.rows().len(), 1, "{term}");
        let row = all.rows().next().unwrap();
        assert_eq!(row.key, creator);
        assert_eq!(row.cells[2], "Books, Music");
    }
    all.check(0, true);
    let moved = all.action(0, Some(0));
    assert_eq!(moved, Some(4));
    assert_eq!(all.selected()[4], creator);
    assert_eq!(all.rows().nth(4).unwrap().key, creator);
    all.action(1, moved);
    assert_eq!(all.selected().last(), Some(&creator));
    all.filter("Notes");
    assert_eq!(all.rows().len(), 3);
    all.filter("");
    assert!(all.rows().any(|r| r.key == Column::Field("mood".into())));
    assert!(!all.rows().any(|r| r.key == Column::Field("writer".into())));
    let chosen = vec![
        Column::Name,
        creator.clone(),
        title,
        Column::Field("by".into()),
        Column::Field("rating".into()),
        Column::Field("flags".into()),
        Column::Field("published".into()),
    ];
    layout::save_columns(n.directory(), None, chosen)?;
    let list = screen(&n, Page::Library);
    assert_eq!(headers(&list), ["Name", "Creator", "Title", "by", "rating", "flags", "published"]);
    assert_eq!(
        cells(&list),
        [
            ["A", "Mara, Jane", "", "", "10", "", ""],
            ["B", "Ben", "", "", "2", "", "Yes"],
            ["C", "", "Plan", "Raw", "", "No, Yes", ""]
        ]
    );
    // Sort numerically, with absent fields last in both directions.
    let order = |column, descending| {
        let loc = Location { sort: Some(Sort { column, descending }), ..Default::default() };
        let s = Screen::load(&n, loc, None).unwrap();
        cells(&s).into_iter().map(|r| r[0].clone()).collect::<Vec<_>>()
    };
    assert_eq!(order(list.columns[4].slot, false), ["B", "A", "C"]);
    assert_eq!(order(list.columns[4].slot, true), ["A", "B", "C"]);
    assert_eq!(order(list.columns[1].slot, false), ["B", "A", "C"]);
    assert_eq!(headers(&screen(&n, Page::Index(a.clone()))), ["Name", "Added", "Size", "Source", "Progress"]);
    layout::save_columns(n.directory(), Some(&a), vec![creator, Column::Name])?;
    let single = screen(&n, Page::Index(a.clone()));
    assert_eq!(headers(&single), ["Artist", "Name"]);
    assert_eq!(cells(&single), [["Mara, Jane", "A"]]);
    assert_eq!(headers(&screen(&n, Page::Index(b))), ["Name", "Added", "Size", "Source", "Progress"]);
    n.configure(&a, &mapped("by", "dct:creator", "Performer"))?;
    let renamed = screen(&n, Page::Index(a));
    assert_eq!(headers(&renamed), ["Performer", "Name"]);
    assert_eq!(cells(&renamed), cells(&single));
    assert_eq!(cells(&screen(&n, Page::Library)), cells(&list));
    Ok(())
}

#[test]
fn the_chooser_works_on_empty_and_followed_indexes_and_resolves_reference_names() -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let n = Arc::new(Nova::open(dir.path())?);
    n.generate_key("test", None)?;
    let people = n.create_index("People")?.id;
    add(&n, &people, "Jane", json!({}));
    let root = n.publish(&people, "test", None)?.index_id;
    let url = nova_core::url(&root, Some(1));
    let album = n.create_index("Albums")?.id;
    let mut cfg = mapped("artist", "dct:creator", "Performer");
    cfg.schema.insert("artist".into(), FieldType::Reference);
    cfg.schema.insert("unfilled".into(), FieldType::Text);
    n.configure(&album, &cfg)?;
    let empty = screen(&n, Page::Index(album.clone()));
    assert!(empty.rows.is_empty());
    let options = Picker::read(&n, &empty.catalog, &empty.location.page)?;
    assert!(options.rows().any(|r| r.cells[0] == "Performer"));
    assert!(options.rows().any(|r| r.cells[0] == "unfilled"));

    add(&n, &album, "Song", json!({"artist":url, "genre":"Jazz"}));
    let published = n.publish(&album, "test", None)?;
    let remote = Page::Index(published.index_id.clone());
    n.fetch_light(&published.id, Some(&published.signer))?;
    let options = Picker::read(&n, &Catalog::read(&n)?, &remote)?;
    assert!(options.rows().any(|r| r.cells[0] == "Performer"));
    assert!(!options.rows().any(|r| r.cells[0] == "genre"), "no local database yet");
    n.fetch(&published.id, Some(&published.signer), |_, _| {})?;
    let options = Picker::read(&n, &Catalog::read(&n)?, &remote)?;
    assert!(options.rows().any(|r| r.cells[0] == "genre"));
    let chosen = vec![Column::Name, Column::Property(expand("dct:creator")), Column::Field("genre".into())];
    layout::save_columns(n.directory(), remote.scope(), chosen)?;
    let list = screen(&n, remote);
    assert_eq!(headers(&list), ["Name", "Performer", "genre"]);
    assert_eq!(cells(&list), [["Song", "Jane", "Jazz"]]);
    assert_eq!(headers(&screen(&n, Page::Index(album))), ["Name", "Added", "Size", "Source", "Progress"]);
    Ok(())
}

#[test]
fn storage_only_indexes_offer_standard_columns_and_no_unreadable_properties() -> Result<(), String> {
    use nova_core::{IndexKeys, Secret};
    let dir = tempfile::tempdir().unwrap();
    let owner = Nova::open(dir.path().join("owner"))?;
    owner.generate_key("test", None)?;
    let keys = IndexKeys { peering: Some(Secret::generate()), encryption: Some(Secret::generate()) };
    let id = owner.create_private_index("Private", &keys)?.id;
    owner.configure(&id, &mapped("by", "dct:creator", "Artist"))?;
    add(&owner, &id, "Record", json!({"by":"Jane","extra":"value"}));
    let published = owner.publish(&id, "test", None)?;
    let server = owner.serve_direct()?;
    let mut vault = Nova::open(dir.path().join("vault"))?;
    vault.set_peers(vec![(std::net::Ipv4Addr::LOCALHOST, server.port).into()]);
    vault.follow_for_replication(&owner.invite(&id, false)?, Some(&published.signer))?;
    let catalog = Catalog::read(&vault)?;
    assert!(catalog.unreadable.contains(&published.index_id));
    for page in [Page::Library, Page::Index(published.index_id)] {
        let picker = Picker::read(&vault, &catalog, &page)?;
        assert_eq!(picker.rows().len(), FIRST_FIELD);
        assert_eq!(picker.selected(), Column::defaults(page.scope()));
    }
    Ok(())
}

#[test]
fn repeated_labels_reserved_keys_and_many_columns_stay_distinct() -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let n = Arc::new(Nova::open(dir.path())?);
    let id = n.create_index("Photos")?.id;
    let mut cfg = mapped("photo", "dct:title", "Title");
    let other = mapped("caption", "schema:name", "Title");
    cfg.schema.extend(other.schema);
    cfg.semantics.properties.extend(other.semantics.properties);
    cfg.schema.insert("fields.size".into(), FieldType::Text);
    cfg.schema.insert("camera.year".into(), FieldType::Number);
    n.configure(&id, &cfg)?;
    add(
        &n,
        &id,
        "Image",
        json!({"photo":"First","caption":"Second","size":"Medium","camera":{"year":2020},
        "Source":"Copy", "notes here":"line\nbreak", "tags":["A","B"], "rating": 8}),
    );
    let current = vec![
        Column::Progress,
        Column::Name,
        Column::Size,
        Column::Property(expand("dct:title")),
        Column::Property(expand("schema:name")),
        Column::Field("size".into()),
        Column::Field("camera.year".into()),
        Column::Source,
        Column::Field("Source".into()),
        Column::Field("notes here".into()),
        Column::Field("tags".into()),
        Column::Field("rating".into()),
    ];
    layout::save_columns(n.directory(), Some(&id), current)?;
    let list = screen(&n, Page::Index(id));
    let h = headers(&list);
    assert_eq!(h[3..6], ["Title (dct:title)", "Title (schema:name)", "size (Local field)"]);
    assert_eq!(h[8], "Source (Local field)");
    let values = cells(&list);
    assert_eq!(&values[0][1..7], ["Image", "5 B", "First", "Second", "Medium", "2020"]);
    assert_eq!(&values[0][8..], ["Copy", "line break", "A, B", "8"]);
    assert_eq!(list.rows[0].cell(0), "Image", "a name still identifies the row");
    Ok(())
}
