//! How far a move of files is, and a way to stop it.
use crate::{DownloadCancel, DOWNLOAD_CANCELLED};
use std::fs::File;
use std::io::{self, Read};

/// How much is read or written between two reports.
const STEP: u64 = 4 << 20;
/// Write to the drive this often. Otherwise a slow one would still be busy long after the last report.
const FLUSH: u64 = 64 << 20;

/// Counts the bytes that are read to check them and those that are copied.
pub(crate) struct Moving<'a> {
    done: u64,
    total: u64,
    cancel: &'a DownloadCancel,
    report: &'a mut dyn FnMut(u64, u64),
}

impl<'a> Moving<'a> {
    pub fn new(cancel: &'a DownloadCancel, report: &'a mut dyn FnMut(u64, u64)) -> Self {
        Self { done: 0, total: 0, cancel, report }
    }

    /// For work that nobody follows.
    pub fn unseen<T>(work: impl FnOnce(&mut Moving) -> T) -> T {
        work(&mut Moving::new(&DownloadCancel::new(), &mut |_, _| {}))
    }

    pub fn expect(&mut self, bytes: u64) {
        self.total += bytes;
    }

    pub fn check(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::other(DOWNLOAD_CANCELLED));
        }
        Ok(())
    }

    pub fn add(&mut self, bytes: u64) -> io::Result<()> {
        self.check()?;
        self.done += bytes;
        if self.total > 0 {
            (self.report)(self.done.min(self.total), self.total);
        }
        Ok(())
    }

    /// Copy up to this many bytes. Returns how many there were.
    pub fn copy(&mut self, input: &mut File, output: &mut File, len: u64) -> io::Result<u64> {
        let (mut copied, mut flushed) = (0, 0);
        while copied < len {
            // The system copies between files by itself where it can.
            let n = io::copy(&mut input.take(STEP.min(len - copied)), output)?;
            if n == 0 {
                break;
            }
            copied += n;
            if copied - flushed >= FLUSH {
                output.sync_data()?;
                flushed = copied;
            }
            self.add(n)?;
        }
        Ok(copied)
    }

    pub fn hash(&mut self, input: &mut File, hash: &mut blake3::Hasher) -> io::Result<()> {
        loop {
            let before = hash.count();
            let n = hash.update_reader(input.take(STEP))?.count() - before;
            if n == 0 {
                return Ok(());
            }
            self.add(n)?;
        }
    }
}
