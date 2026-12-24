//! What kind of file an entry is, as an IANA media type.
use crate::{semantic, Hit, Nova};
use serde_json::Value;

/// The properties that name one, from the most to the least specific.
const PROPERTIES: [&str; 4] = [
    "http://www.w3.org/ns/dcat#mediaType",
    "https://schema.org/encodingFormat",
    "http://purl.org/dc/terms/format",
    "http://purl.org/dc/elements/1.1/format",
];
/// What the general table lacks or has under another meaning.
const EXTENSIONS: &[(&str, &str)] = &[
    ("db", SQLITE),
    ("db3", SQLITE),
    ("gpkg", SQLITE),
    ("sqlite", SQLITE),
    ("sqlite3", SQLITE),
    ("mbtiles", SQLITE),
    ("ts", "text/plain"),
    ("tsx", "text/plain"),
    ("jsonl", "application/jsonl"),
    ("ndjson", "application/jsonl"),
    ("nfo", "text/plain"),
    ("srt", "text/plain"),
    ("cue", "text/plain"),
    ("opus", "audio/ogg"),
    ("mkv", "video/x-matroska"),
];
const SQLITE: &str = "application/vnd.sqlite3";
const TEXTS: [&str; 6] = ["readme", "license", "copying", "changelog", "makefile", "dockerfile"];

/// Read `video/mp4`, with or without parameters, or the address that IANA gives it.
fn parse(value: &str) -> Option<String> {
    let value = value.trim();
    let name = ["https://", "http://"].iter().find_map(|scheme| value.strip_prefix(scheme));
    let name = name.map_or(Some(value), |rest| {
        rest.trim_start_matches("www.").strip_prefix("iana.org/assignments/media-types/")
    })?;
    let name = name.split(';').next().unwrap().trim().to_ascii_lowercase();
    let (kind, subtype) = name.split_once('/')?;
    let is_token = |s: &str| {
        !s.is_empty() && s.len() < 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
    };
    (is_token(kind) && is_token(subtype)).then_some(name)
}

/// The media type that a file name suggests.
pub fn type_of_name(name: &str) -> Option<String> {
    let name = name.rsplit('/').next().unwrap().to_lowercase();
    let Some((stem, extension)) = name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty()) else {
        return TEXTS.contains(&name.as_str()).then(|| "text/plain".into());
    };
    if let Some((_, known)) = EXTENSIONS.iter().find(|(e, _)| *e == extension) {
        return Some((*known).into());
    }
    let guess = mime_guess::from_ext(extension).first_raw();
    guess.map(str::to_owned).or_else(|| TEXTS.contains(&stem).then(|| "text/plain".into()))
}

impl Nova {
    /// The media type that the publisher gave an entry.
    pub fn stated_type(&self, hit: &Hit) -> Option<String> {
        let config = self.index_config(&hit.index_id).ok()?;
        PROPERTIES.iter().find_map(|iri| {
            let value = hit.file.fields.get(config.semantics.alias(iri)?)?;
            semantic::items(value).iter().filter_map(Value::as_str).find_map(parse)
        })
    }
}

#[test]
fn media_types_come_from_metadata_or_else_from_the_name() {
    for (value, expected) in [
        ("video/mp4", Some("video/mp4")),
        (" Text/HTML; charset=utf-8", Some("text/html")),
        ("https://www.iana.org/assignments/media-types/image/svg+xml", Some("image/svg+xml")),
        ("http://iana.org/assignments/media-types/audio/flac", Some("audio/flac")),
        ("https://example.org/image/png", None),
        ("PDF", None),
        ("a/b/c", None),
        ("video/", None),
        ("video/<script>", None),
    ] {
        assert_eq!(parse(value).as_deref(), expected, "{value}");
    }
    for (name, expected) in [
        ("disc 1/Overture.FLAC", Some("audio/flac")),
        ("movie.mp4", Some("video/mp4")),
        ("photo.jpeg", Some("image/jpeg")),
        ("library.sqlite", Some(SQLITE)),
        ("main.ts", Some("text/plain")),
        ("LICENSE", Some("text/plain")),
        ("README.first", Some("text/plain")),
        ("notes.txt", Some("text/plain")),
        ("data.json", Some("application/json")),
        (".sqlite", None),
        ("archive.unknown", None),
        ("mp4", None),
    ] {
        assert_eq!(type_of_name(name).as_deref(), expected, "{name}");
    }

    let dir = tempfile::tempdir().unwrap();
    let node = Nova::open(dir.path().join("node")).unwrap();
    let id = node.create_index("Files").unwrap().id;
    let path = dir.path().join("clip.bin");
    std::fs::write(&path, "x").unwrap();
    let mut fields = serde_json::Map::new();
    fields.insert("schema:encodingFormat".into(), "video/mp4".into());
    node.add_files(&id, std::slice::from_ref(&path), &fields).unwrap();
    assert_eq!(node.stated_type(&node.file(&id, 1).unwrap()).as_deref(), Some("video/mp4"));
    let iri = "https://www.iana.org/assignments/media-types/video/webm";
    fields.insert("dcat:mediaType".into(), iri.into());
    node.set_fields(&id, 1, fields).unwrap();
    assert_eq!(node.stated_type(&node.file(&id, 1).unwrap()).as_deref(), Some("video/webm"));
    node.set_fields(&id, 1, Default::default()).unwrap();
    assert_eq!(node.stated_type(&node.file(&id, 1).unwrap()), None);
}
