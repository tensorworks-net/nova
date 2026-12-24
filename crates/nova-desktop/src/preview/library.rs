//! The handlers that show files, built in or added by the user.
use nova_core::type_of_name;
use serde::Deserialize;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub const MANIFEST: &str = "preview.json";
const FOLDER: &str = "previews";
/// The limits of a handler that is added.
const MOST_FILES: usize = 2000;
const MOST_BYTES: u64 = 256 * 1024 * 1024;

type Assets = &'static [(&'static str, &'static [u8])];

macro_rules! assets {
    ($id:literal: $($name:literal),*) => {
        ($id, &[$(($name, include_bytes!(concat!("../../previews/", $id, "/", $name)))),*])
    };
}

const BUILT_IN: [(&str, Assets); 5] = [
    assets!("text": "preview.json", "index.html"),
    assets!("image": "preview.json", "index.html"),
    assets!("audio": "preview.json", "index.html"),
    assets!("video": "preview.json", "index.html"),
    assets!("sqlite": "preview.json", "index.html", "main.js", "wa-sqlite-async.mjs", "wa-sqlite-async.wasm",
        "sqlite-api.js", "sqlite-constants.js", "LICENSE"),
];

const ANY: &str = "*";

#[derive(Deserialize)]
struct Manifest {
    name: String,
    /// Media types, in which one `*` stands for anything. A `*` alone is for what no other handler shows.
    #[serde(default)]
    types: Vec<String>,
    #[serde(default)]
    extensions: Vec<String>,
    /// It shows whole folders of these types too.
    #[serde(default)]
    folders: bool,
    #[serde(default = "index")]
    page: String,
}

fn index() -> String {
    "index.html".into()
}

impl Manifest {
    fn parse(bytes: &[u8]) -> Result<Manifest, String> {
        let manifest: Manifest = serde_json::from_slice(bytes).map_err(|e| format!("{MANIFEST}: {e}"))?;
        let name = manifest.name.trim();
        if name.is_empty() || name.chars().count() > 60 || name.chars().any(char::is_control) {
            return Err(format!("{MANIFEST} needs a name of up to 60 characters."));
        }
        if manifest.types.is_empty() && manifest.extensions.is_empty() {
            return Err(format!("{MANIFEST} needs types or extensions."));
        }
        Ok(manifest)
    }
}

#[derive(Clone, Copy)]
enum Fit {
    Type,
    Wildcard,
    Extension,
}

#[derive(Clone)]
enum Files {
    BuiltIn(Assets),
    Folder(PathBuf),
}

#[derive(Clone)]
pub struct Handler {
    manifest: Arc<Manifest>,
    files: Files,
}

impl Handler {
    pub fn name(&self) -> &str {
        self.manifest.name.trim()
    }

    pub fn is_built_in(&self) -> bool {
        matches!(self.files, Files::BuiltIn(_))
    }

    /// Where a handler that the user added is.
    pub fn folder(&self) -> Option<&Path> {
        match &self.files {
            Files::BuiltIn(_) => None,
            Files::Folder(path) => Some(path),
        }
    }

    /// The types and extensions, for a list.
    pub fn shows(&self) -> String {
        let extensions = self.manifest.extensions.iter().map(|e| format!(".{}", e.trim_start_matches('.')));
        self.manifest.types.iter().cloned().chain(extensions).collect::<Vec<_>>().join(", ")
    }

    pub(super) fn page(&self) -> &str {
        &self.manifest.page
    }

    /// Read one of its files. Those of the user are read each time, so changes show after a reload.
    pub(super) fn read(&self, path: &str) -> Option<Vec<u8>> {
        match &self.files {
            Files::BuiltIn(assets) => assets.iter().find(|(name, _)| *name == path).map(|(_, bytes)| bytes.to_vec()),
            Files::Folder(folder) => {
                let relative = Path::new(path);
                if path.contains(['\\', ':']) || !relative.components().all(|c| matches!(c, Component::Normal(_))) {
                    return None;
                }
                let folder = folder.canonicalize().ok()?;
                let path = folder.join(relative).canonicalize().ok().filter(|p| p.starts_with(&folder))?;
                let size = fs::metadata(&path).ok().filter(|m| m.is_file())?.len();
                (size <= MOST_BYTES).then(|| fs::read(path).ok())?
            }
        }
    }

    fn fits(&self, kind: Option<&str>, extension: Option<&str>) -> Option<Fit> {
        let matches = |pattern: &String| {
            let (kind, pattern) = (kind?, pattern.to_ascii_lowercase());
            match pattern.split_once('*') {
                None => (pattern == kind).then_some(Fit::Type),
                Some((start, end)) => {
                    let long = kind.len() >= start.len() + end.len();
                    (long && kind.starts_with(start) && kind.ends_with(end)).then_some(Fit::Wildcard)
                }
            }
        };
        let types = self.manifest.types.iter().filter(|t| *t != ANY).filter_map(matches).min_by_key(|fit| *fit as u8);
        types.or_else(|| {
            let named = |e: &String| extension.is_some_and(|x| e.trim_start_matches('.').eq_ignore_ascii_case(x));
            self.manifest.extensions.iter().any(named).then_some(Fit::Extension)
        })
    }
}

/// All handlers, those of the user first.
#[derive(Clone)]
pub struct Library(Vec<Handler>);

impl Library {
    pub fn load(profile: &Path) -> Library {
        let mut folders: Vec<_> = fs::read_dir(profile.join(FOLDER)).into_iter().flatten().flatten().collect();
        folders.sort_by_key(|f| f.file_name());
        let added = folders.into_iter().filter(|f| !f.file_name().to_string_lossy().starts_with('.')).filter_map(|f| {
            let manifest = fs::read(f.path().join(MANIFEST)).map_err(|e| e.to_string());
            match manifest.and_then(|bytes| Manifest::parse(&bytes)) {
                Ok(manifest) => Some(Handler { manifest: manifest.into(), files: Files::Folder(f.path()) }),
                Err(error) => {
                    eprintln!("Preview {}: {error}", f.path().display());
                    None
                }
            }
        });
        let built_in = BUILT_IN.iter().map(|(_, assets)| Handler {
            manifest: Manifest::parse(assets[0].1).unwrap().into(),
            files: Files::BuiltIn(assets),
        });
        Library(added.chain(built_in).collect())
    }

    pub fn handlers(&self) -> &[Handler] {
        &self.0
    }

    pub fn shows_folders(&self) -> bool {
        self.0.iter().any(|h| h.manifest.folders)
    }

    /// The handler for a media type. Without one, or if nothing shows it, the name decides.
    pub fn find(&self, kind: Option<&str>, name: &str, folder: bool) -> Option<Handler> {
        let kind = kind.filter(|k| *k != "application/octet-stream");
        let guess = type_of_name(name);
        let extension = name.rsplit_once('.').map(|(_, e)| e);
        let able = || self.0.iter().filter(|h| h.manifest.folders || !folder);
        let best = |kind: Option<&str>, extension: Option<&str>| {
            // One that the user added goes before a better fit that is built in.
            let fits = able().filter_map(|h| {
                let fit = h.fits(kind, extension)?;
                Some(((h.is_built_in(), fit as u8), h))
            });
            fits.min_by_key(|(order, _)| *order).map(|(_, h)| h.clone())
        };
        let any = || able().find(|h| h.manifest.types.iter().any(|t| t == ANY)).cloned();
        kind.and_then(|kind| best(Some(kind), None)).or_else(|| best(guess.as_deref(), extension)).or_else(any)
    }
}

/// Copy a handler into the profile. One of the same name is replaced.
pub fn add(profile: &Path, source: &Path) -> Result<String, String> {
    let read = |e: std::io::Error| format!("{}: {e}", source.display());
    let bytes = fs::read(source.join(MANIFEST)).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("This folder has no {MANIFEST}."),
        _ => read(e),
    })?;
    let manifest = Manifest::parse(&bytes)?;
    if !source.join(&manifest.page).is_file() {
        return Err(format!("This folder has no {}.", manifest.page));
    }
    let base = profile.join(FOLDER);
    let source = source.canonicalize().map_err(read)?;
    fs::create_dir_all(&base).map_err(read)?;
    if base.canonicalize().is_ok_and(|base| source.starts_with(&base) || base.starts_with(&source)) {
        return Err("Choose a folder outside the Nova profile.".into());
    }
    let name: String = manifest.name.trim().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    let staging = tempfile::Builder::new().prefix(".new-").tempdir_in(&base).map_err(read)?;
    let (mut files, mut bytes) = (0, 0);
    copy(&source, &staging.path().join("new"), &mut files, &mut bytes, 0)?;
    let target = base.join(name.to_lowercase());
    let old = staging.path().join("old");
    if target.exists() {
        fs::rename(&target, &old).map_err(read)?;
    }
    fs::rename(staging.path().join("new"), &target).map_err(|e| {
        let _ = fs::rename(&old, &target);
        read(e)
    })?;
    Ok(manifest.name.trim().into())
}

fn copy(from: &Path, to: &Path, files: &mut usize, bytes: &mut u64, depth: usize) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{}: {e}", from.display());
    fs::create_dir(to).map_err(failed)?;
    for entry in fs::read_dir(from).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let kind = entry.file_type().map_err(failed)?;
        let hidden = entry.file_name().to_string_lossy().starts_with('.');
        // Links could lead out of the folder.
        if hidden || kind.is_symlink() {
            continue;
        }
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            if depth == 16 {
                return Err("This preview has too many nested folders.".into());
            }
            copy(&entry.path(), &target, files, bytes, depth + 1)?;
            continue;
        }
        *files += 1;
        *bytes += entry.metadata().map_err(failed)?.len();
        if *files > MOST_FILES || *bytes > MOST_BYTES {
            return Err("This preview is too large. It can have 2,000 files and 256 MiB.".into());
        }
        fs::copy(entry.path(), target).map_err(failed)?;
    }
    Ok(())
}

pub fn remove(handler: &Handler) -> Result<(), String> {
    let Some(folder) = handler.folder() else { return Err("This preview is part of Nova.".into()) };
    fs::remove_dir_all(folder).map_err(|e| e.to_string())
}
