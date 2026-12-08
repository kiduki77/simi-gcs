//! The child side of the protocol.

use std::io::{self, BufRead, Read};

/// Exit status of a child whose parent went away.
pub const EXIT_ORPHANED: i32 = 70;

/// Exit status of a child that saw an allocation fail and stopped, such as
/// on an `ErrorKind::OutOfMemory` from `std::fs::read`. The parent reads it
/// as [`crate::Failure::MemoryLimit`], like an abort on allocation failure.
pub const EXIT_OUT_OF_MEMORY: u8 = 71;

/// Blocks until the parent writes `go`, which it does once the limits hold.
/// From then on the process exits with [`EXIT_ORPHANED`] as soon as stdin
/// closes, so it does not outlive its parent. Call it before reading any
/// untrusted input.
pub fn wait_for_go() -> io::Result<()> {
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    if line.trim_end() != "go" {
        return Err(io::Error::other("started without the go signal"));
    }
    std::thread::spawn(|| {
        let mut buffer = [0u8; 64];
        loop {
            match io::stdin().lock().read(&mut buffer) {
                Ok(0) | Err(_) => std::process::exit(EXIT_ORPHANED),
                Ok(_) => {}
            }
        }
    });
    Ok(())
}
