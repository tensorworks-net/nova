//! How copies lie on disk: compressed as they are sent, so that a peer can pass them on without packing them again.
//!
//! A range starts with its codec, where the size of its file has a zero byte otherwise. A provider block is kept as it
//! is, or behind a mark as one payload for each fragment that peers ask for.
use super::rounded;
use crate::{
    compression::{self, accepts, NONE, STORED, ZSTD},
    files::{hash_bytes, Hash, MAX_ENCODED, RANGE_BYTES},
    protocol::MAX_BLOCK,
};
use std::io::{self, Read, Seek, SeekFrom};

const MARK: &[u8; 8] = b"\x00NOVAPK1";
/// Codec, size of the file and checksum of the payload.
const HEAD: usize = 8 + 32;

/// A payload and its codec.
pub(crate) type Payload = (u8, Vec<u8>);

/// The bytes to write for an object, if they take less space than its own.
pub(super) fn pack(key: &str, data: &[u8], compress: bool) -> Option<Vec<u8>> {
    // It would read as a packed one.
    let marked = key.starts_with('p') && data.starts_with(MARK);
    if !compress && !marked {
        return None;
    }
    let packed = match key.as_bytes().first()? {
        b'r' => {
            let (size, proof) = data.split_at_checked(8)?;
            let payload = compression::pack(proof, STORED)?;
            let mut out = Vec::with_capacity(HEAD + payload.len());
            out.extend(size);
            out[0] = ZSTD;
            out.extend(hash_bytes(&payload));
            out.extend(payload);
            out
        }
        b'p' => {
            let parts: Vec<_> = data.chunks(RANGE_BYTES as usize).map(|part| compression::pack(part, STORED)).collect();
            let mut out = [MARK.as_slice(), &(data.len() as u64).to_be_bytes()].concat();
            for (raw, part) in data.chunks(RANGE_BYTES as usize).zip(&parts) {
                let (codec, len) = part.as_ref().map_or((NONE, raw.len()), |p| (ZSTD, p.len()));
                out.extend(((u32::from(codec) << 24) | len as u32).to_be_bytes());
            }
            for (raw, part) in data.chunks(RANGE_BYTES as usize).zip(&parts) {
                out.extend(part.as_deref().unwrap_or(raw));
            }
            out
        }
        _ => return None,
    };
    (marked || rounded(packed.len() as u64) < rounded(data.len() as u64)).then_some(packed)
}

/// The object that a file holds.
pub(super) fn unpack(key: &str, mut file: Vec<u8>) -> Option<Vec<u8>> {
    if key.starts_with('r') && file.first().is_some_and(|codec| *codec != NONE) {
        let (_, codec, payload) = range(&file)?;
        let proof = compression::unpack(codec, payload.to_vec(), MAX_ENCODED).ok()?;
        file.truncate(8);
        file[0] = 0;
        file.extend(proof);
    } else if key.starts_with('p') && file.starts_with(MARK) {
        let mut data = vec![];
        let mut file = io::Cursor::new(file);
        while let Some((_, (codec, payload))) = fragment(&mut file, data.len() as u64).ok()? {
            data.extend(compression::unpack(codec, payload, RANGE_BYTES as usize).ok()?);
        }
        return Some(data);
    }
    Some(file)
}

/// The size of the file that a range belongs to, and its payload. A compressed one is checked here, because nobody
/// unpacks it before it is sent.
pub(super) fn range(file: &[u8]) -> Option<(u64, u8, &[u8])> {
    let (head, payload) = file.split_at_checked(8)?;
    let size = u64::from_be_bytes(head.try_into().unwrap());
    let codec = head[0];
    if codec == NONE {
        return Some((size, NONE, payload));
    }
    let (sum, payload) = payload.split_at_checked(32)?;
    let intact = accepts(compression::ACCEPTED, codec) && hash_bytes(payload) == Hash::try_from(sum).unwrap();
    intact.then_some((size & (u64::MAX >> 8), codec, payload))
}

/// The part of a provider block at this offset. None after its end.
pub(super) fn fragment(file: &mut (impl Read + Seek), start: u64) -> io::Result<Option<(u64, Payload)>> {
    let damaged = || io::Error::from(io::ErrorKind::InvalidData);
    let total = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(0))?;
    let read = |file: &mut dyn Read, len: u64| -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; len as usize];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    };
    let mut head = [0; 16];
    if total < 16 || file.read_exact(&mut head).is_err() || &head[..8] != MARK {
        if start >= total || total > MAX_BLOCK {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(start))?;
        return Ok(Some((total, (NONE, read(file, (total - start).min(RANGE_BYTES))?))));
    }
    let size = u64::from_be_bytes(head[8..].try_into().unwrap());
    if size > MAX_BLOCK {
        return Err(damaged());
    }
    if start >= size {
        return Ok(None);
    }
    let (count, index) = (size.div_ceil(RANGE_BYTES), (start / RANGE_BYTES) as usize);
    let table = read(file, count * 4)?;
    let entry = |i: usize| u32::from_be_bytes(table[i * 4..][..4].try_into().unwrap());
    let len = |i: usize| u64::from(entry(i) & 0xff_ffff);
    let before: u64 = (0..index).map(len).sum();
    if len(index) > RANGE_BYTES {
        return Err(damaged());
    }
    file.seek(SeekFrom::Start(16 + count * 4 + before))?;
    Ok(Some((size, ((entry(index) >> 24) as u8, read(file, len(index))?))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(len: usize, of: impl Fn(usize) -> u8) -> Vec<u8> {
        (0..len).map(of).collect()
    }

    #[test]
    fn packed_copies_give_back_what_went_in() {
        let mib = RANGE_BYTES as usize;
        let mut mixed = block(3 * mib + 77, |i| (i / 999) as u8);
        mixed[mib..2 * mib].iter_mut().for_each(|b| *b = rand::random());
        for data in [mixed.clone(), block(9000, |_| 7), [MARK.as_slice(), b"not one of ours"].concat()] {
            let file = pack("p", &data, true).unwrap();
            assert_eq!(unpack("p", file.clone()).unwrap(), data);
            for (i, part) in data.chunks(mib).enumerate() {
                let (size, (codec, sent)) = fragment(&mut io::Cursor::new(&file), (i * mib) as u64).unwrap().unwrap();
                assert_eq!(size, data.len() as u64);
                assert_eq!(compression::unpack(codec, sent, mib).unwrap(), part);
            }
            assert!(fragment(&mut io::Cursor::new(&file), data.len() as u64 + RANGE_BYTES).unwrap().is_none());
        }
        assert!(pack("p", &block(2 * mib, |_| rand::random()), true).is_none(), "nothing to gain");
        assert!(pack("p", b"short", true).is_none(), "one disk block either way");
        assert!(pack("p", &block(9000, |_| 7), false).is_none());
        assert!(pack("p", MARK, false).is_some(), "it must not be taken for a packed one");
        assert!(pack(&"a".repeat(64), &mixed, true).is_none(), "records stay as they are");

        let mut data = (5 * RANGE_BYTES).to_be_bytes().to_vec();
        data.extend(block(mib, |i| (i / 50) as u8));
        let file = pack("r", &data, true).unwrap();
        assert!(file.len() < data.len() / 10);
        let (size, codec, payload) = range(&file).unwrap();
        assert_eq!((size, codec), (5 * RANGE_BYTES, ZSTD));
        assert_eq!(compression::unpack(codec, payload.to_vec(), MAX_ENCODED).unwrap(), data[8..]);
        assert_eq!(unpack("r", file.clone()).unwrap(), data);
        assert_eq!(unpack("r", data.clone()).unwrap(), data, "copies from before compression");
        for at in [0, 20, file.len() - 1] {
            let mut bad = file.clone();
            bad[at] ^= 2;
            assert!(range(&bad).is_none() && unpack("r", bad).is_none(), "damage at {at}");
        }
        for bad in [&file[..20], &[1; 8], &[]] {
            assert!(range(bad).is_none());
        }
    }

    #[test]
    fn a_damaged_table_cannot_ask_for_much_memory() {
        let mut file = [MARK.as_slice(), &u64::MAX.to_be_bytes()].concat();
        assert!(fragment(&mut io::Cursor::new(&file), 0).is_err());
        file.splice(8..16, 10u64.to_be_bytes());
        file.extend([1, 255, 255, 255]);
        assert!(fragment(&mut io::Cursor::new(&file), 0).is_err());
        assert!(unpack("p", file).is_none());
    }
}
