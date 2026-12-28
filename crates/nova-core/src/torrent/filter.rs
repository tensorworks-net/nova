//! Import IPFilter DAT and PeerGuardian text and binary range lists.
//! Normalize overlapping ranges once, then binary search for each connection.
use std::{
    fs,
    io::Read,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};
type Ranges = Arc<Vec<(IpAddr, IpAddr)>>;
struct Cached {
    path: PathBuf,
    modified: SystemTime,
    size: u64,
    ranges: Ranges,
}
static CACHE: Mutex<Option<Cached>> = Mutex::new(None);
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RANGES: usize = 2_000_000;

pub(super) fn load(path: &Path, force: bool) -> Result<Ranges, String> {
    let err = |e| format!("Cannot read IP filter {}. {e}", path.display());
    let meta = fs::metadata(path).map_err(err)?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err("Use an IP filter file of up to 64 MiB.".into());
    }
    let modified = meta.modified().map_err(err)?;
    if let Some(c) = CACHE.lock().unwrap().as_ref() {
        if !force && c.path == path && c.modified == modified && c.size == meta.len() {
            return Ok(c.ranges.clone());
        }
    }
    let mut input = vec![];
    fs::File::open(path).map_err(err)?.take(MAX_BYTES + 1).read_to_end(&mut input).map_err(err)?;
    if input.len() as u64 != meta.len() {
        return Err("The IP filter changed while loading.".into());
    }
    let ranges = Arc::new(parse(&input).ok_or("Invalid IP filter. Choose a DAT, P2P or P2B file.")?);
    *CACHE.lock().unwrap() = Some(Cached { path: path.into(), modified, size: meta.len(), ranges: ranges.clone() });
    Ok(ranges)
}

fn address(text: &str) -> Option<IpAddr> {
    let text = text.trim();
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Some(ip.to_canonical());
    }
    // DAT often zero-pads octets.
    let mut parts = text.split('.');
    let mut octet = || parts.next()?.parse::<u8>().ok();
    let ip = Ipv4Addr::new(octet()?, octet()?, octet()?, octet()?);
    parts.next().is_none().then_some(ip.into())
}
fn text_range(line: &str) -> Option<(IpAddr, IpAddr)> {
    let (from, to) = line.split_once(',').map_or(line, |p| p.0).rsplit_once('-')?;
    let to = address(to)?;
    if line.split(',').nth(1).and_then(|n| n.trim().parse::<u32>().ok()).is_some_and(|n| n > 127) {
        return None;
    }
    let from = address(from).or_else(|| address(from.rsplit_once(':')?.1))?;
    (from.is_ipv4() == to.is_ipv4() && from <= to).then_some((from, to))
}
fn parse(input: &[u8]) -> Option<Vec<(IpAddr, IpAddr)>> {
    let mut ranges = vec![];
    if let Some(mut data) = input.strip_prefix(b"\xff\xff\xff\xffP2B") {
        fn number(data: &mut &[u8]) -> Option<u32> {
            let (n, rest) = data.split_at_checked(4)?;
            *data = rest;
            Some(u32::from_be_bytes(n.try_into().ok()?))
        }
        fn name(data: &mut &[u8]) -> Option<()> {
            *data = &data[data.iter().position(|&b| b == 0)? + 1..];
            Some(())
        }
        let version = *data.first()?;
        data = &data[1..];
        match version {
            1 | 2 => (),
            3 => {
                for _ in 0..number(&mut data)? {
                    name(&mut data)?
                }
                if number(&mut data)? as u64 * 12 != data.len() as u64 {
                    return None;
                }
            }
            _ => return None,
        }
        while !data.is_empty() {
            if version == 3 {
                number(&mut data)?;
            } else {
                name(&mut data)?;
            }
            let start = Ipv4Addr::from(number(&mut data)?);
            let end = Ipv4Addr::from(number(&mut data)?);
            if start > end || ranges.len() >= MAX_RANGES {
                return None;
            }
            ranges.push((start.into(), end.into()));
        }
    } else {
        for line in String::from_utf8_lossy(input).lines().map(str::trim).filter(|s| !s.starts_with(['#', '/'])) {
            if let Some(range) = text_range(line) {
                if ranges.len() >= MAX_RANGES {
                    return None;
                }
                ranges.push(range)
            }
        }
    }
    if ranges.is_empty() {
        return None;
    }
    ranges.sort_unstable();
    ranges.dedup_by(|next, previous| {
        if next.0 > previous.1 {
            return false;
        }
        previous.1 = previous.1.max(next.1);
        true
    });
    Some(ranges)
}
#[test]
fn recognizes_peer_guardian_and_dat() {
    let expected = vec![("1.1.1.1".parse().unwrap(), "1.1.1.5".parse().unwrap())];
    let text = b"001.001.001.001 - 001.001.001.003 , 000 , test\nlabel:1.1.1.2-1.1.1.5\n2.2.2.2-2.2.2.3, 128, allow";
    assert_eq!(parse(text).unwrap(), expected);
    for prefix in
        [b"\xff\xff\xff\xffP2B\x02test\0".as_slice(), b"\xff\xff\xff\xffP2B\x03\0\0\0\x01test\0\0\0\0\x01\0\0\0\0"]
    {
        let data = [prefix, &[1, 1, 1, 1, 1, 1, 1, 5]].concat();
        assert_eq!(parse(&data).unwrap(), expected);
        assert!(parse(&data[..data.len() - 1]).is_none());
    }
}
