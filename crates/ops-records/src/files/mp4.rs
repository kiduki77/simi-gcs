//! The segment index (`sidx`) of a fragmented MP4, built from its boxes without changing the file.
//! A port of the old GCS `fragmented_mp4_segment_index.py`, with two more caps.

use std::io::{self, Read, Seek, SeekFrom};

use axum::body::Bytes;

/// The sidx reference count is 16 bits.
const MAX_FRAGMENTS: usize = 65_535;
const MAX_MOOF_BYTES: u64 = 4 << 20;
const MAX_MOOF_TOTAL_BYTES: u64 = 64 << 20;
/// One `moof` and one `mdat` per fragment, plus `ftyp`, `moov`, `free`, `mfra` and the like.
const MAX_BOXES: usize = 2 * MAX_FRAGMENTS + 66;
/// Every fragment starts at a key frame (SAP type 1).
const SAP_KEY_FRAME: u32 = 0x9000_0000;

/// Sending the file's `[0, insert_at)`, then `sidx`, then `[insert_at, end)` gives an indexed MP4.
/// `end` stops before a trailing `mfra`, whose offsets count from the start of the original file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Splice {
    pub(crate) insert_at: u64,
    pub(crate) sidx: Bytes,
    pub(crate) end: u64,
}

/// The splice of the fragmented MP4 `file` of `size` bytes. `None` when it is not one recording
/// track in fragments, already has a sidx, or its boxes do not parse; the original is served then.
/// An error is a failed read, never a verdict.
pub(crate) fn segment_index<R: Read + Seek>(file: &mut R, size: u64) -> io::Result<Option<Splice>> {
    match build(file, size) {
        Ok(splice) => Ok(Some(splice)),
        Err(Fail::NoIndex) => Ok(None),
        Err(Fail::Io(error)) => Err(error),
    }
}

enum Fail {
    NoIndex,
    Io(io::Error),
}

impl From<io::Error> for Fail {
    fn from(error: io::Error) -> Fail {
        Fail::Io(error)
    }
}

#[derive(Debug, Clone, Copy)]
struct Mp4Box {
    kind: [u8; 4],
    at: u64,
    size: u64,
    header: u64,
}

impl Mp4Box {
    fn body(self) -> (u64, u64) {
        (self.at + self.header, self.at + self.size)
    }
}

fn read_at<R: Read + Seek>(file: &mut R, at: u64, len: u64) -> Result<Vec<u8>, Fail> {
    let len = usize::try_from(len).map_err(|_| Fail::NoIndex)?;
    let mut bytes = vec![0; len];
    file.seek(SeekFrom::Start(at))?;
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// The boxes laid end to end in `[start, end)`. A box past `end` is a broken file.
fn boxes<R: Read + Seek>(file: &mut R, start: u64, end: u64) -> Result<Vec<Mp4Box>, Fail> {
    let mut found = Vec::new();
    let mut at = start;
    while at + 8 <= end {
        if found.len() == MAX_BOXES {
            return Err(Fail::NoIndex);
        }
        let head = read_at(file, at, (end - at).min(16))?;
        let size = u64::from(be_u32(&head, 0)?);
        let kind = [head[4], head[5], head[6], head[7]];
        let (size, header) = match size {
            1 => (be_u64(&head, 8)?, 16),
            0 => (end - at, 8),
            size => (size, 8),
        };
        if size < header || at.checked_add(size).is_none_or(|stop| stop > end) {
            return Err(Fail::NoIndex);
        }
        found.push(Mp4Box {
            kind,
            at,
            size,
            header,
        });
        at += size;
    }
    Ok(found)
}

fn inner<R: Read + Seek>(file: &mut R, parent: Mp4Box) -> Result<Vec<Mp4Box>, Fail> {
    let (start, end) = parent.body();
    boxes(file, start, end)
}

fn one(boxes: &[Mp4Box], kind: &[u8; 4]) -> Result<Mp4Box, Fail> {
    let mut found = boxes.iter().filter(|b| &b.kind == kind);
    match (found.next(), found.next()) {
        (Some(only), None) => Ok(*only),
        _ => Err(Fail::NoIndex),
    }
}

/// At most `limit` bytes of the box body.
fn body_prefix<R: Read + Seek>(file: &mut R, b: Mp4Box, limit: u64) -> Result<Vec<u8>, Fail> {
    let (start, end) = b.body();
    read_at(file, start, (end - start).min(limit))
}

fn be_u32(bytes: &[u8], at: usize) -> Result<u32, Fail> {
    bytes
        .get(at..at + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or(Fail::NoIndex)
}

fn be_u64(bytes: &[u8], at: usize) -> Result<u64, Fail> {
    let high = be_u32(bytes, at)?;
    let low = be_u32(bytes, at + 4)?;
    Ok((u64::from(high) << 32) | u64::from(low))
}

/// The timescale of the only track. Two tracks (sound, say) cannot share one track's index.
fn timescale<R: Read + Seek>(file: &mut R, moov: Mp4Box) -> Result<u32, Fail> {
    let trak = one(&inner(file, moov)?, b"trak")?;
    let mdia = one(&inner(file, trak)?, b"mdia")?;
    let mdhd = one(&inner(file, mdia)?, b"mdhd")?;
    let mdhd = body_prefix(file, mdhd, 24)?;
    match mdhd.first() {
        Some(1) => be_u32(&mdhd, 20),
        _ => be_u32(&mdhd, 12),
    }
}

/// One fragment: its track, its start time, and the sum of its sample durations when every
/// sample states one.
struct Fragment {
    track: u32,
    start: u64,
    duration: Option<u64>,
}

/// `moof` is the whole box, its header `header` bytes long.
fn fragment(moof: &[u8], header: u64) -> Result<Fragment, Fail> {
    let mut moof = io::Cursor::new(moof);
    let size = moof.get_ref().len() as u64;
    let traf = one(&boxes(&mut moof, header, size)?, b"traf")?;
    let parts = inner(&mut moof, traf)?;
    let tfhd = body_prefix(&mut moof, one(&parts, b"tfhd")?, 8)?;
    let track = be_u32(&tfhd, 4)?;
    let tfdt = body_prefix(&mut moof, one(&parts, b"tfdt")?, 12)?;
    let start = match tfdt.first() {
        Some(1) => be_u64(&tfdt, 4)?,
        _ => u64::from(be_u32(&tfdt, 4)?),
    };
    let mut duration = Some(0u64);
    for trun in parts.iter().filter(|b| &b.kind == b"trun") {
        let trun = body_prefix(&mut moof, *trun, u64::MAX)?;
        let flags = be_u32(&trun, 0)? & 0x00FF_FFFF;
        if flags & 0x100 == 0 {
            duration = None;
            break;
        }
        let count = be_u32(&trun, 4)?;
        let first = 8 + if flags & 0x1 != 0 { 4 } else { 0 } + if flags & 0x4 != 0 { 4 } else { 0 };
        let fields = [0x100, 0x200, 0x400, 0x800]
            .iter()
            .filter(|bit| flags & *bit != 0)
            .count();
        for n in 0..usize::try_from(count).map_err(|_| Fail::NoIndex)? {
            let at = n
                .checked_mul(4 * fields)
                .and_then(|offset| offset.checked_add(first))
                .ok_or(Fail::NoIndex)?;
            let sample = u64::from(be_u32(&trun, at)?);
            duration = duration.and_then(|sum| sum.checked_add(sample));
            if duration.is_none() {
                return Err(Fail::NoIndex);
            }
        }
    }
    Ok(Fragment {
        track,
        start,
        duration,
    })
}

fn build<R: Read + Seek>(file: &mut R, size: u64) -> Result<Splice, Fail> {
    let top = boxes(file, 0, size)?;
    let moofs: Vec<Mp4Box> = top.iter().filter(|b| &b.kind == b"moof").copied().collect();
    let first_of = |kind: &[u8; 4]| top.iter().position(|b| &b.kind == kind);
    let moov_at = first_of(b"moov");
    if first_of(b"sidx").is_some()
        || top.iter().filter(|b| &b.kind == b"moov").count() != 1
        || moofs.is_empty()
        || moofs.len() > MAX_FRAGMENTS
        || moov_at > first_of(b"moof")
    {
        return Err(Fail::NoIndex);
    }
    let timescale = timescale(file, one(&top, b"moov")?)?;
    let end = match top.last() {
        Some(last) if &last.kind == b"mfra" => last.at,
        _ => size,
    };
    let mut read = 0u64;
    let mut fragments = Vec::with_capacity(moofs.len());
    for moof in &moofs {
        read += moof.size;
        if moof.size > MAX_MOOF_BYTES || read > MAX_MOOF_TOTAL_BYTES {
            return Err(Fail::NoIndex);
        }
        fragments.push(fragment(&read_at(file, moof.at, moof.size)?, moof.header)?);
    }
    let track = fragments[0].track;
    let times: Vec<u64> = fragments.iter().map(|f| f.start).collect();
    let last = match fragments[fragments.len() - 1].duration {
        Some(duration) => Some(duration),
        None if times.len() > 1 => times[times.len() - 1].checked_sub(times[times.len() - 2]),
        None => Some(0),
    };
    let mut references = Vec::with_capacity(12 * moofs.len());
    for (n, (moof, fragment)) in moofs.iter().zip(&fragments).enumerate() {
        let next = moofs.get(n + 1).map_or(end, |next| next.at);
        let length = next.checked_sub(moof.at).ok_or(Fail::NoIndex)?;
        let duration = match times.get(n + 1) {
            Some(next) => next.checked_sub(times[n]),
            None => last,
        };
        let length = u32::try_from(length)
            .ok()
            .filter(|l| *l > 0 && *l < 1 << 31);
        let duration = duration.and_then(|d| u32::try_from(d).ok());
        let (Some(length), Some(duration), true) = (length, duration, fragment.track == track)
        else {
            return Err(Fail::NoIndex);
        };
        for word in [length, duration, SAP_KEY_FRAME] {
            references.extend(word.to_be_bytes());
        }
    }
    let count = u16::try_from(moofs.len()).map_err(|_| Fail::NoIndex)?;
    let mut body = Vec::with_capacity(32 + references.len());
    for word in [1u32 << 24, track, timescale] {
        body.extend(word.to_be_bytes());
    }
    body.extend(times[0].to_be_bytes());
    body.extend(0u64.to_be_bytes());
    body.extend(0u16.to_be_bytes());
    body.extend(count.to_be_bytes());
    body.extend(references);
    let box_size = u32::try_from(8 + body.len()).map_err(|_| Fail::NoIndex)?;
    let mut sidx = Vec::with_capacity(8 + body.len());
    sidx.extend(box_size.to_be_bytes());
    sidx.extend(b"sidx");
    sidx.extend(body);
    Ok(Splice {
        insert_at: moofs[0].at,
        sidx: Bytes::from(sidx),
        end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let size = u32::try_from(8 + body.len()).unwrap();
        [&size.to_be_bytes()[..], kind, body].concat()
    }

    fn walk(bytes: &[u8]) -> Result<Vec<Mp4Box>, Fail> {
        boxes(&mut io::Cursor::new(bytes), 0, bytes.len() as u64)
    }

    fn verdict(bytes: &[u8]) -> Option<Splice> {
        segment_index(&mut io::Cursor::new(bytes), bytes.len() as u64).unwrap()
    }

    #[test]
    fn a_64_bit_size_is_read() {
        let mut large = 1u32.to_be_bytes().to_vec();
        large.extend(b"mdat");
        large.extend(20u64.to_be_bytes());
        large.extend([7; 4]);
        let found = walk(&large).ok().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].size, found[0].header), (20, 16));
    }

    #[test]
    fn a_zero_size_runs_to_the_end() {
        let mut open = 0u32.to_be_bytes().to_vec();
        open.extend(b"mdat");
        open.extend([1; 40]);
        let found = [mp4_box(b"free", &[0; 4]), open].concat();
        let found = walk(&found).ok().unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!((found[1].at, found[1].size), (12, 48));
    }

    #[test]
    fn a_box_past_the_end_is_no_index() {
        let mut past = 100u32.to_be_bytes().to_vec();
        past.extend(b"mdat");
        past.extend([0; 10]);
        assert!(matches!(walk(&past), Err(Fail::NoIndex)));
        let mut short_large = 1u32.to_be_bytes().to_vec();
        short_large.extend(b"mdat");
        short_large.extend([0; 2]);
        assert!(matches!(walk(&short_large), Err(Fail::NoIndex)));
        assert_eq!(verdict(&past), None);
    }

    #[test]
    fn a_size_below_its_header_is_no_index() {
        let mut tiny = 4u32.to_be_bytes().to_vec();
        tiny.extend(b"free");
        assert!(matches!(walk(&tiny), Err(Fail::NoIndex)));
    }

    #[test]
    fn trailing_bytes_shorter_than_a_header_are_ignored() {
        let found = [mp4_box(b"free", &[]), vec![0; 7]].concat();
        assert_eq!(walk(&found).ok().unwrap().len(), 1);
    }

    #[test]
    fn too_many_boxes_is_no_index() {
        let many = mp4_box(b"free", &[]).repeat(MAX_BOXES + 1);
        assert!(matches!(walk(&many), Err(Fail::NoIndex)));
        assert_eq!(walk(&many[..8 * MAX_BOXES]).ok().unwrap().len(), MAX_BOXES);
    }

    /// A reader whose reads of more than `fail_over` bytes fail, as a disk error would. Box
    /// headers and the `mdhd` prefix are shorter; a whole `moof` is not.
    struct Failing {
        bytes: io::Cursor<Vec<u8>>,
        fail_over: usize,
    }

    impl Read for Failing {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.len() > self.fail_over {
                return Err(io::Error::other("disk read failed"));
            }
            self.bytes.read(buf)
        }
    }

    impl Seek for Failing {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.bytes.seek(to)
        }
    }

    fn one_track_moov() -> Vec<u8> {
        let mut mdhd = vec![0; 12];
        mdhd.extend(90_000u32.to_be_bytes());
        mdhd.extend([0; 8]);
        let mdia = mp4_box(b"mdia", &mp4_box(b"mdhd", &mdhd));
        mp4_box(b"moov", &mp4_box(b"trak", &mdia))
    }

    #[test]
    fn a_failed_moof_read_is_an_error_not_a_verdict() {
        let bytes = [
            mp4_box(b"ftyp", &[0; 8]),
            one_track_moov(),
            mp4_box(b"moof", &[0; 64]),
        ]
        .concat();
        let size = bytes.len() as u64;
        let mut failing = Failing {
            bytes: io::Cursor::new(bytes.clone()),
            fail_over: 32,
        };
        assert!(segment_index(&mut failing, size).is_err());
        assert_eq!(
            verdict(&bytes),
            None,
            "the same bytes read fine are no index"
        );
    }
}
