//! Previews of files in a locked web view. A page sees one file or folder through [`gate`] and nothing else.
mod flow;
mod gate;
mod library;
#[cfg(test)]
pub(crate) mod tests;
#[cfg(windows)]
mod video;

use flow::Flow;
pub use gate::Gate;
pub use library::{add, remove, Handler, Library};
use nova_core::{type_of_name, Contents, FolderFile, Hit, Nova};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A page that is silent for this many seconds, or uses this much memory, is closed.
pub const PATIENCE: u32 = 10;
pub const MEMORY: u64 = 2 * 1024 * 1024 * 1024;
pub const SILENT: &str = "This preview stopped responding and was closed.";
pub const OUT_OF_MEMORY: &str = "This preview used too much memory and was closed.";

/// The last preview stays until the next one has something to show, but no longer than this.
#[cfg(not(target_os = "macos"))]
pub const HOLD: Duration = Duration::from_millis(500);
/// A web view waits for the next preview, so that it opens at once. Without previews it goes after a while.
#[cfg(not(target_os = "macos"))]
pub const SPARE: Duration = Duration::from_secs(10 * 60);

/// The session that a web view shows, with its address. One that waits for a preview has none.
#[cfg(not(target_os = "macos"))]
pub type Shows = std::rc::Rc<std::cell::RefCell<Option<(Arc<Session>, String)>>>;

/// Runs before the scripts of a page. The gate would refuse connections of these too.
pub const REMOVED: &str =
    "for (const name of ['RTCPeerConnection', 'webkitRTCPeerConnection', 'RTCDataChannel', 'WebTransport'])\
     try { delete globalThis[name] } catch {}";

/// What the user can let a page use. Access to a network is not on the list.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Access {
    Gamepad,
    Microphone,
    Camera,
    Midi,
    Pointer,
    FullScreen,
}

impl Access {
    pub const ALL: [Access; 6] =
        [Self::Gamepad, Self::Microphone, Self::Camera, Self::Midi, Self::Pointer, Self::FullScreen];

    pub fn label(self) -> &'static str {
        match self {
            Self::Gamepad => "Gamepad",
            Self::Microphone => "Microphone",
            Self::Camera => "Camera",
            Self::Midi => "MIDI devices",
            Self::Pointer => "Mouse capture",
            Self::FullScreen => "Full screen",
        }
    }

    /// Its names in a `Permissions-Policy`.
    fn features(self) -> &'static [&'static str] {
        match self {
            Self::Gamepad => &["gamepad"],
            Self::Microphone => &["microphone"],
            Self::Camera => &["camera"],
            Self::Midi => &["midi"],
            Self::Pointer => &[],
            Self::FullScreen => &["fullscreen"],
        }
    }

    fn bit(self) -> u32 {
        1 << self as u32
    }
}

/// Features that no page gets.
const REFUSED: &[&str] = &[
    "accelerometer",
    "bluetooth",
    "clipboard-read",
    "display-capture",
    "geolocation",
    "gyroscope",
    "hid",
    "idle-detection",
    "local-fonts",
    "magnetometer",
    "payment",
    "publickey-credentials-create",
    "publickey-credentials-get",
    "screen-wake-lock",
    "serial",
    "storage-access",
    "usb",
    "window-management",
    "xr-spatial-tracking",
];

/// The body of an answer.
enum Body {
    Bytes(Vec<u8>),
    /// The first bytes of it are here already.
    Part(Arc<Contents>, Range<u64>, Option<Arc<Flow>>, Vec<u8>),
}

struct Reply {
    status: u16,
    /// The media type.
    kind: String,
    /// Which part of the file this is.
    range: Option<String>,
    /// It is a page of the handler, not data.
    page: bool,
    body: Body,
}

impl Reply {
    fn new(status: u16, kind: &str, body: impl Into<Vec<u8>>) -> Reply {
        Reply { status, kind: kind.into(), range: None, page: false, body: Body::Bytes(body.into()) }
    }

    fn error(status: u16, message: &str) -> Reply {
        Self::new(status, "text/plain; charset=utf-8", message)
    }
}

/// One file or folder that is open in a preview.
pub struct Session {
    #[cfg(windows)]
    decoder: video::Decoder,
    handler: Handler,
    node: Arc<Nova>,
    hit: Hit,
    /// The file, or all files of a folder by path.
    files: HashMap<String, FolderFile>,
    single: bool,
    title: String,
    /// What `nova.js` tells the page.
    about: serde_json::Value,
    open: Mutex<HashMap<String, Arc<Contents>>>,
    flows: Mutex<HashMap<String, Arc<Flow>>>,
    #[cfg(test)]
    asked: Mutex<Vec<String>>,
    access: AtomicU32,
    closed: AtomicBool,
}

impl Session {
    /// Open an entry, or one file of a folder. This can ask peers for the list of files.
    pub fn open(node: Arc<Nova>, library: &Library, hit: Hit, member: Option<&str>) -> Result<Arc<Session>, String> {
        let folder = hit.file.is_folder();
        let list = if folder { node.folder_files(&hit)? } else { vec![] };
        let (title, kind, single) = match member {
            Some(path) => (path.rsplit('/').next().unwrap().to_owned(), type_of_name(path), true),
            None => (hit.file.name.clone(), node.stated_type(&hit), !folder),
        };
        let handler = library.find(kind.as_deref(), &title, !single).ok_or_else(|| {
            let kind = kind
                .clone()
                .or_else(|| type_of_name(&title))
                .unwrap_or_else(|| if single { "this file type" } else { "this folder" }.into());
            format!("There is no preview for {kind}. You can add one in Settings.")
        })?;
        let kind = kind.or_else(|| type_of_name(&title));
        let described = |path: &str, size: u64| {
            let kind = type_of_name(path).unwrap_or_default();
            serde_json::json!({"path": path, "size": size, "type": kind})
        };
        let mut about = serde_json::json!({
            "file": {"name": title, "type": kind.unwrap_or_default(), "size": hit.file.size},
            "files": null,
        });
        let mut files = HashMap::new();
        if let Some(path) = member {
            let file = list.into_iter().find(|f| f.path == path).ok_or("This file is not in the folder.")?;
            about["file"]["size"] = file.size.into();
            files.insert(String::new(), file);
        } else if folder {
            about["files"] = list.iter().map(|f| described(&f.path, f.size)).collect();
            files.extend(list.into_iter().map(|f| (f.path.clone(), f)));
        }
        let access = if handler.is_built_in() { Access::FullScreen.bit() } else { 0 };
        let session = Session {
            #[cfg(windows)]
            decoder: Default::default(),
            handler,
            node,
            hit,
            files,
            single,
            title,
            about,
            open: Mutex::default(),
            flows: Mutex::default(),
            #[cfg(test)]
            asked: Mutex::default(),
            access: AtomicU32::new(access),
            closed: AtomicBool::new(false),
        };
        if single {
            // Every page needs the start, and it can come while the page loads.
            session.contents("")?.begin(0);
        }
        Ok(Arc::new(session))
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn is_built_in(&self) -> bool {
        self.handler.is_built_in()
    }

    /// The line below the title.
    pub fn status(&self) -> String {
        let open = self.open.lock().unwrap();
        let loaded: u64 = open.values().map(|c| c.loaded()).sum();
        let size = self.about["file"]["size"].as_u64().unwrap_or(0);
        let mut text = match loaded {
            _ if loaded >= size => crate::view::size(size),
            0 if !open.is_empty() => "Waiting for a peer…".into(),
            _ => format!("{} of {} loaded", crate::view::size(loaded), crate::view::size(size)),
        };
        for access in Access::ALL.into_iter().filter(|a| *a != Access::FullScreen && self.allows(*a)) {
            text.push_str(" · ");
            text.push_str(access.label());
        }
        text
    }

    pub fn allows(&self, access: Access) -> bool {
        self.access.load(Ordering::Acquire) & access.bit() != 0
    }

    /// The page can listen to the room, so what it reads must not tell peers anything.
    fn is_listening(&self) -> bool {
        self.allows(Access::Microphone) || self.allows(Access::Camera)
    }

    /// Allow something or not. It holds from the next load of the page, which remembers nothing of this one.
    pub fn toggle(self: &Arc<Self>, access: Access) {
        let listening = self.is_listening();
        self.access.fetch_xor(access.bit(), Ordering::AcqRel);
        if self.is_listening() && !listening {
            let session = self.clone();
            std::thread::spawn(move || session.fetch_in_order());
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// End all reads. The page is gone.
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        #[cfg(windows)]
        self.decoder.close();
        for contents in self.open.lock().unwrap().values() {
            contents.close();
        }
    }

    /// Fetch everything from the first file to the last, whatever the page asks for.
    fn fetch_in_order(&self) {
        let mut paths: Vec<_> = self.files.keys().cloned().collect();
        paths.sort();
        if self.single {
            paths = vec![String::new()];
        }
        for path in paths {
            let Ok(contents) = self.contents(&path) else { continue };
            let mut at = 0;
            while at < contents.size() {
                if !self.is_listening() || self.is_closed() {
                    return;
                }
                match contents.read(at, 1024 * 1024) {
                    Ok(bytes) => at += bytes.len() as u64,
                    Err(_) => std::thread::sleep(Duration::from_secs(1)),
                }
            }
        }
    }

    fn contents(&self, path: &str) -> Result<Arc<Contents>, String> {
        let mut open = self.open.lock().unwrap();
        if let Some(contents) = open.get(path) {
            return Ok(contents.clone());
        }
        let file = self.files.get(path);
        if file.is_none() && !(self.single && path.is_empty()) {
            return Err("This file is not in the folder.".into());
        }
        let contents = Arc::new(self.node.contents(&self.hit, file)?);
        if self.is_closed() {
            contents.close();
        }
        open.insert(path.into(), contents.clone());
        Ok(contents)
    }

    fn read(&self, contents: &Contents, start: u64, len: u64, flow: Option<&Flow>) -> Result<Vec<u8>, String> {
        match flow {
            _ if self.is_listening() => contents.read_arrived(start, len),
            Some(flow) => contents.read_up_to(start, len, flow.limit(start)),
            None => contents.read(start, len),
        }
    }

    /// The answer to a request, by its decoded path below the token.
    fn answer(&self, path: &str, query: &str, range: Option<&str>) -> Reply {
        #[cfg(test)]
        self.asked.lock().unwrap().push(path.to_owned());
        if path == gate::SHOWN {
            return Reply::new(200, "text/plain", "");
        }
        if path == "nova.js" {
            let script = include_str!("../previews/nova.js").replacen("ABOUT", &self.about.to_string(), 1);
            return Reply::new(200, "text/javascript; charset=utf-8", script);
        }
        if path == "nova.css" {
            return Reply::new(200, "text/css; charset=utf-8", include_str!("../previews/nova.css"));
        }
        if let Some(rest) = path.strip_prefix("file").filter(|r| r.is_empty() || r.starts_with('/')) {
            let path = rest.trim_start_matches('/');
            let flow =
                query.starts_with("play").then(|| self.flows.lock().unwrap().entry(path.into()).or_default().clone());
            if let (Some(flow), Some(played)) = (&flow, query.strip_prefix("played=")) {
                flow.add(played.parse().ok());
                return Reply::new(200, "text/plain", "");
            }
            return self.file(path, range, flow);
        }
        let path = if path.is_empty() { self.handler.page() } else { path };
        match self.handler.read(path) {
            Some(bytes) => {
                let kind = match path.rsplit('.').next() {
                    Some("js" | "mjs") => "text/javascript".into(),
                    Some("wasm") => "application/wasm".into(),
                    _ => type_of_name(path).unwrap_or_else(|| "application/octet-stream".into()),
                };
                let text = kind.starts_with("text/");
                let kind = if text { format!("{kind}; charset=utf-8") } else { kind };
                Reply { page: true, ..Reply::new(200, &kind, bytes) }
            }
            None => Reply::error(404, "The preview has no such file."),
        }
    }

    fn file(&self, path: &str, range: Option<&str>, flow: Option<Arc<Flow>>) -> Reply {
        let contents = match self.contents(path) {
            Ok(contents) => contents,
            Err(error) => return Reply::error(404, &error),
        };
        let size = contents.size();
        let named = if path.is_empty() { self.about["file"]["type"].as_str().map(str::to_owned) } else { None };
        let kind = named.filter(|k| !k.is_empty()).or_else(|| type_of_name(path));
        let kind = kind.unwrap_or_else(|| "application/octet-stream".into());
        let (part, range) = match range.map(|r| parse_range(r, size)) {
            None => (0..size, None),
            Some(Some(part)) => (part.clone(), Some(format!("bytes {}-{}/{size}", part.start, part.end - 1))),
            Some(None) => {
                let range = Some(format!("bytes */{size}"));
                return Reply { range, ..Reply::error(416, "There is no such part.") };
            }
        };
        let status = if range.is_some() { 206 } else { 200 };
        let len = part.end - part.start;
        let short = flow.is_none() && len <= 1024 * 1024;
        // What goes wrong can only be told before the answer begins. Small, so that a sound or video starts soon.
        let begin = match &flow {
            Some(flow) => {
                flow.begin(part.start);
                flow.take(part.start, len.min(gate::STEP))
            }
            None => len.min(if short { len } else { gate::STEP }),
        };
        let bytes = match self.read(&contents, part.start, begin, flow.as_deref()) {
            Ok(bytes) => bytes,
            Err(error) => return Reply::error(503, &error),
        };
        let body = if short { Body::Bytes(bytes) } else { Body::Part(contents, part, flow, bytes) };
        Reply { status, kind, range, page: false, body }
    }

    /// What the page may load and use. Both rules hold for documents only.
    fn rules(&self) -> [String; 2] {
        let pointer = if self.allows(Access::Pointer) { " allow-pointer-lock" } else { "" };
        let content = format!(
            "default-src 'none'; script-src 'self' 'unsafe-inline' 'unsafe-eval' blob:; style-src 'self' 'unsafe-inline'; \
             img-src 'self' data: blob:; media-src 'self' data: blob:; font-src 'self' data:; connect-src 'self' data: blob:; \
             worker-src 'none'; frame-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'; \
             sandbox allow-scripts allow-same-origin{pointer}"
        );
        let mut features: Vec<_> = REFUSED.iter().map(|name| format!("{name}=()")).collect();
        for access in Access::ALL {
            let to = if self.allows(access) { "self" } else { "" };
            features.extend(access.features().iter().map(|name| format!("{name}=({to})")));
        }
        [content, features.join(", ")]
    }
}

/// Parse `bytes=a-b`, `bytes=a-` or `bytes=-n`. Several ranges at once count as none.
fn parse_range(text: &str, size: u64) -> Option<Range<u64>> {
    let (start, end) = text.trim().strip_prefix("bytes=")?.split_once('-')?;
    let part = if start.is_empty() {
        size.saturating_sub(end.trim().parse().ok()?)..size
    } else {
        let end = end.trim();
        let end = if end.is_empty() { size } else { end.parse::<u64>().ok()?.saturating_add(1).min(size) };
        start.trim().parse().ok()?..end
    };
    (part.start < part.end).then_some(part)
}
