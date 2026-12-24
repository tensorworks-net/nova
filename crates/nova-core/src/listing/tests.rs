use super::*;
use crate::index::NewFile;
use serde_json::json;

fn index(node: &Nova, name: &str, count: usize) -> String {
    let id = node.create_index(name).unwrap().id;
    let files: Vec<_> = (0..count)
        .map(|i| {
            // Names repeat within and between indexes, in mixed case.
            let title = format!("{} {}", ["Émile", "emile", "Track", "track"][i % 4], i * 7919 % 97);
            let fields = json!({"rating": i * 31 % 13, "tag": if i % 3 == 0 { "live" } else { "studio" }});
            NewFile::native(&title, [0; 32], (i * 37 % 50) as u64, fields.as_object().unwrap().clone())
        })
        .collect();
    index::add_files(&index::local_index(&node.dir, &id).unwrap(), &files).unwrap();
    id
}

fn ids(hits: impl IntoIterator<Item = Hit>) -> Vec<(String, u64)> {
    hits.into_iter().map(|h| (h.index_name, h.file.id)).collect()
}

#[test]
fn a_listing_has_the_order_of_the_search() {
    let dir = tempfile::tempdir().unwrap();
    let node = Nova::open(dir.path()).unwrap();
    let one = index(&node, "One", 330);
    index(&node, "Two", 90);
    index(&node, "Two", 40);
    for scope in [None, Some(one.as_str())] {
        for query in [
            "",
            "sort:name-desc",
            "sort:size",
            "sort:size-desc",
            "sort:id",
            "sort:rating-desc",
            "sort:missing",
            "track",
            "track sort:size-desc",
            "rating>=8",
            "tag:live sort:rating",
            "nothing",
        ] {
            let list = node.listing(scope, query, Mode::Local, &|| false).unwrap().unwrap();
            let all = node.search(scope, query, 1000, 0).unwrap().hits;
            let read = list.read(0..list.len()).unwrap();
            assert_eq!(ids(read.into_iter().flatten()), ids(all.clone()), "{query}");
            let part = list.read(37..52).unwrap();
            assert_eq!(ids(part.into_iter().flatten()), ids(all.iter().skip(37).take(15).cloned()), "{query}");
            if let Some(hit) = all.get(40) {
                assert_eq!(list.position(&hit.index_id, hit.file.id), Some(40));
            }
        }
    }
    let list = node.listing(Some(&one), "", Mode::Local, &|| false).unwrap().unwrap();
    let gone = list.read(5..6).unwrap().remove(0).unwrap();
    node.remove_selected(&gone).unwrap();
    assert_eq!(list.read(4..7).unwrap().iter().map(Option::is_some).collect::<Vec<_>>(), [true, false, true]);
    assert!(node.listing(None, "track", Mode::Local, &|| true).unwrap().is_none());
    assert!(node.listing(None, "size>", Mode::Local, &|| false).unwrap().is_none_or(|l| l.is_empty()));
}

#[test]
fn many_matches_are_ordered_without_keeping_their_keys() {
    let dir = tempfile::tempdir().unwrap();
    let node = Nova::open(dir.path()).unwrap();
    let id = index(&node, "One", 200);
    let conn = index::open_ro(&index::local_index(&node.dir, &id).unwrap()).unwrap();
    let q = Query::parse("track sort:name-desc", &Default::default()).unwrap();
    let Found::Keys(keys) = matches(&conn, &q, &Default::default(), &|| false).unwrap() else { panic!() };
    let mut only: Vec<_> = keys.iter().map(|(_, id)| *id).collect();
    only.sort_unstable();
    let mut walk = conn.prepare("SELECT folded_name,id FROM files ORDER BY folded_name DESC,id").unwrap();
    let mut stream = Stream::Walk(walk.query([]).unwrap(), Some(only), &q);
    for key in keys {
        assert_eq!(stream.next().unwrap(), Some(key));
    }
    assert_eq!(stream.next().unwrap(), None);
}

/// Run with `--ignored --nocapture` to time a list of a few million entries.
#[test]
#[ignore]
fn time_a_massive_list() {
    let dir = tempfile::tempdir().unwrap();
    // `KEEP` names a folder for the profile, to open it in the app too.
    let kept = std::env::var_os("KEEP").map(std::path::PathBuf::from);
    let node = Nova::open(kept.as_deref().unwrap_or(dir.path())).unwrap();
    let count = std::env::var("ROWS").ok().and_then(|n| n.parse().ok()).unwrap_or(1_000_000);
    let start = std::time::Instant::now();
    let id = index(&node, "Large", count);
    println!("created {count} in {:?}", start.elapsed());
    for query in ["", "sort:size-desc", "track", "rating>=8", "sort:rating"] {
        let start = std::time::Instant::now();
        node.search(Some(&id), query, 200, 0).unwrap();
        let first = start.elapsed();
        let start = std::time::Instant::now();
        let list = node.listing(Some(&id), query, Mode::Local, &|| false).unwrap().unwrap();
        let all = start.elapsed();
        let start = std::time::Instant::now();
        for i in 0..20 {
            let at = list.len() / 21 * i;
            list.read(at..at + 400).unwrap();
        }
        println!("{query:?}: first {first:?}, all {} in {all:?}, 400 rows in {:?}", list.len(), start.elapsed() / 20);
    }
}
