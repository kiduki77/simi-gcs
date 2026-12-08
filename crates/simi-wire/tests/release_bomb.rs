//! Its own test binary: the allocator below counts every Rust heap byte the process holds, so no other
//! test may run beside it. liblzma allocates through C `malloc`, which [`MAX_XZ_DECODER_BYTES`] caps.
//!
//! [`MAX_XZ_DECODER_BYTES`]: simi_wire::release::MAX_XZ_DECODER_BYTES

use std::io::{self, Read};

use peak_alloc::PeakAlloc;
use simi_wire::release::{ReleaseRejected, TrustedKeys, verify_release};

#[global_allocator]
static HEAP: PeakAlloc = PeakAlloc;

struct Counting<'a> {
    inner: &'a [u8],
    read: usize,
}

impl Read for Counting<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.read += read;
        Ok(read)
    }
}

#[test]
fn an_xz_bomb_is_refused_from_its_first_kilobytes() {
    const INFLATED: u64 = 256 * 1024 * 1024;
    let mut bomb = Vec::new();
    liblzma::read::XzEncoder::new(io::repeat(0).take(INFLATED), 0)
        .read_to_end(&mut bomb)
        .expect("xz encodes");
    assert!(bomb.len() < 64 * 1024, "{} bytes", bomb.len());

    let mut source = Counting {
        inner: &bomb,
        read: 0,
    };
    let held_before = HEAP.current_usage();
    HEAP.reset_peak_usage();
    let verdict = verify_release(&mut source, &TrustedKeys::default());
    let peak = HEAP.peak_usage() - held_before;

    assert_eq!(
        verdict,
        Err(ReleaseRejected::BadBundle("fewer than two members"))
    );
    assert!(peak < 1024 * 1024, "held {peak} heap bytes at most");
    assert!(
        source.read <= 16 * 1024,
        "read {} compressed bytes",
        source.read
    );
}
