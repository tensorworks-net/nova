//! Shared signed mirrors and the verification boundary for native adoption.
use crate::{
    entry::{Source, TorrentSource},
    files::{parse_hash, FetchError, Hash},
    protocol::err,
    usenet::{Map, MAX_MAP},
    DownloadCancel, Nova,
};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
};

pub(crate) type Pieces<'a> = (&'a crate::torrent::pieces::Layout, std::ops::Range<u64>);
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Mirrors {
    pub maps: Vec<Map>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<crate::exact::Link>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentSource>,
}

impl Mirrors {
    pub fn validate(&self, folder: bool) -> Result<(), FetchError> {
        if (self.maps.is_empty() && self.links.is_empty())
            || self.maps.iter().any(|m| m.root.len() != 32 || m.file.len() != 32 || !(1..=MAX_MAP).contains(&m.size))
        {
            return Err(FetchError::Corrupt("Invalid mirror metadata".into()));
        }
        for link in &self.links {
            link.validate().map_err(FetchError::Corrupt)?;
        }
        if let Some(t) = &self.torrent {
            let source = if t.infohash.len() == 32 { Source::TorrentV2(t.clone()) } else { Source::Torrent(t.clone()) };
            source.validate(folder)?;
        }
        Ok(())
    }
    pub fn member(&self, f: &crate::FolderFile) -> Option<Source> {
        let maps: Vec<_> = self.maps.iter().filter(|a| Some(&a.file) == f.root.as_ref()).cloned().collect();
        let mut torrent = self.torrent.clone();
        if let Some(t) = &mut torrent {
            t.file = f.file;
        }
        let links: Vec<_> = self.links.iter().filter(|a| Some(&a.file) == f.root.as_ref()).cloned().collect();
        if maps.is_empty() && links.is_empty() {
            return torrent.map(|t| if t.infohash.len() == 32 { Source::TorrentV2(t) } else { Source::Torrent(t) });
        }
        Some(Self { maps, links, torrent }.into_source())
    }
    pub fn into_source(self) -> Source {
        if self.links.is_empty() {
            Source::Usenet(self)
        } else {
            Source::Mirrors(self)
        }
    }
}

impl Nova {
    pub(crate) fn attach_mirror(
        &self,
        index: &str,
        db: &Path,
        id: u64,
        member: Option<&str>,
        fetch: impl FnOnce(u64, Option<Hash>, Option<&Pieces<'_>>, &mut Mirrors) -> Result<Hash, String>,
    ) -> Result<(), String> {
        let hit = self.file(index, id)?;
        let old = &hit.file;
        let mut new = old.clone();
        let mut mirrors = match old.source.as_ref().map(Source::from_json).transpose()? {
            Some(Source::Usenet(m) | Source::Mirrors(m)) => m,
            Some(Source::Torrent(t) | Source::TorrentV2(t)) => Mirrors { torrent: Some(t), ..Default::default() },
            None => Mirrors::default(),
            _ => return Err("Expected a file or folder".into()),
        };
        let mut files = if old.is_folder() { self.folder_files(&hit)? } else { vec![] };
        let selected = match (old.is_folder(), member) {
            (true, Some(path)) => Some(files.iter_mut().find(|f| f.path == path).ok_or("Unknown folder member")?),
            (false, None) => None,
            _ => return Err("Specify --path only for a folder member".into()),
        };
        let target = selected.as_ref().map(|f| old.member(f)).unwrap_or_else(|| old.clone());
        let expected = target.root.as_deref().map(|s| parse_hash(s).ok_or("Invalid native root")).transpose()?;
        let layout = mirrors
            .torrent
            .as_ref()
            .map(|t| crate::torrent::fetch_layout(&mut self.fetcher(), &self.files, t).map(|x| x.0))
            .transpose()?;
        let piece_check = if let Some(layout) = &layout {
            let n = selected
                .as_ref()
                .and_then(|f| f.file)
                .or_else(|| mirrors.torrent.as_ref()?.file)
                .ok_or("Missing torrent file")?;
            let span = layout.interval(n, target.size)?;
            if expected.is_none()
                && layout
                    .indices(&span)
                    .any(|i| i * layout.unit < span.start || i * layout.unit + layout.block(i).size > span.end)
            {
                return Err(
                    "A torrent piece crosses file boundaries. Link the complete verified native folder first.".into()
                );
            }
            Some((layout, span))
        } else {
            None
        };
        if expected.is_none() && piece_check.is_none() {
            return Err("No independent verification hash".into());
        }
        let root = fetch(target.size, expected, piece_check.as_ref(), &mut mirrors)?;
        if let Some(f) = selected {
            f.root = Some(root.to_vec().into());
            new.files = Some(crate::folder::save(&self.files, &crate::access::Reader::Plain, &files)?);
        } else {
            new.root = Some(hex::encode(root));
        }
        new.source = Some(mirrors.into_source().to_json());
        let _lock = crate::write_lock(&self.dir)?;
        crate::index::replace(db, old, &new)
    }

    pub(crate) fn adopt_mirror(
        &self,
        mut tmp: tempfile::NamedTempFile,
        root: Hash,
        size: u64,
        expected: Option<Hash>,
        torrent: Option<&Pieces<'_>>,
        cancel: &DownloadCancel,
    ) -> Result<(), String> {
        crate::transfers::check_cancel(cancel)?;
        if expected.is_none() && torrent.is_none() {
            return Err("Missing independent verification hash".into());
        }
        if size == 0 || tmp.as_file().metadata().map_err(err)?.len() != size || expected.is_some_and(|h| h != root) {
            return Err("Mirror failed file verification".into());
        }
        if let Some((layout, span)) = torrent {
            let mut verified = 0;
            for i in layout.indices(span) {
                crate::transfers::check_cancel(cancel)?;
                let block = layout.block(i);
                let start = i * layout.unit;
                if start < span.start || start + block.size > span.end {
                    if expected.is_none() {
                        return Err("Incomplete torrent piece".into());
                    }
                    continue;
                }
                tmp.seek(SeekFrom::Start(start - span.start)).map_err(err)?;
                let mut data = vec![0; block.size as usize];
                tmp.read_exact(&mut data).map_err(err)?;
                if !block.verifies(&data) {
                    return Err(format!("External data failed torrent piece {i} verification"));
                }
                verified += block.size;
            }
            if expected.is_none() && verified != size {
                return Err("Incomplete torrent coverage".into());
            }
        }
        self.files.finish_download(&tmp.into_temp_path(), &root, cancel)?;
        if let Some((layout, span)) = torrent {
            layout.remember(self.directory(), [(root, span.clone())]);
        }
        Ok(())
    }
}
