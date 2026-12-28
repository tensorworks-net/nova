//! Keep the torrent's logical paths intact for the protocol, but give its
//! file storage private, collision-free paths next to the eventual outputs.
use librqbit::{
    storage::{filesystem::FilesystemStorageFactory, BoxStorageFactory, StorageFactory, TorrentStorage},
    ManagedTorrentShared, TorrentMetadata,
};
use std::{collections::HashMap, path::PathBuf, sync::Arc};

#[derive(Clone, Default)]
pub(crate) struct Partials(pub Arc<HashMap<usize, PathBuf>>, pub Option<Arc<tempfile::TempDir>>);

impl StorageFactory for Partials {
    type Storage = Box<dyn TorrentStorage>;

    fn clone_box(&self) -> BoxStorageFactory {
        Box::new(self.clone())
    }

    fn create(&self, shared: &ManagedTorrentShared, meta: &TorrentMetadata) -> anyhow::Result<Self::Storage> {
        Ok(Box::new(FilesystemStorageFactory::default().create(shared, meta)?))
    }

    fn create_and_init(&self, shared: &ManagedTorrentShared, meta: &TorrentMetadata) -> anyhow::Result<Self::Storage> {
        let mut storage = self.create(shared, meta)?;
        let mut files = meta.file_infos.clone();
        for (&id, path) in self.0.iter() {
            let file = files.get_mut(id).ok_or_else(|| anyhow::anyhow!("Missing torrent file {id}"))?;
            anyhow::ensure!(path.is_absolute() && !file.attrs.padding, "Invalid partial file");
            // The filesystem backend joins each filename to the scratch directory.
            // An absolute path replaces that prefix. Boundary files stay private.
            file.relative_filename = path.clone();
        }
        storage.init(
            shared,
            &TorrentMetadata {
                file_infos: files,
                info: meta.info.clone(),
                info_bytes: meta.info_bytes.clone(),
                torrent_bytes: meta.torrent_bytes.clone(),
            },
        )?;
        Ok(storage)
    }
}
