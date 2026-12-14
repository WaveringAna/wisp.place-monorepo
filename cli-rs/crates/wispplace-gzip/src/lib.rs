//! The gzip wisp.place blobs are written with.
//!
//! A deploy uploads a file only when the bytes it would send hash to a CID the
//! site does not already have, so every client has to compress a file to the
//! same bytes: zlib level 9 with the default strategy and window, no name,
//! mtime 0, and OS byte 3 (what zlib writes on Linux, where the server runs).
//!
//! `tests/fixtures/corpus` pins that output. This crate, the server's zlib
//! (Bun) and the WebAssembly build of this crate that the dashboard runs are
//! each tested against it.
use std::io::{self, Write};

/// The `OS` field of the gzip header: Unix.
pub const OS_BYTE: u8 = 3;

pub fn gzip(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = flate2::GzBuilder::new()
        .mtime(0)
        .operating_system(OS_BYTE)
        .write(Vec::new(), flate2::Compression::best());
    encoder.write_all(bytes)?;
    encoder.finish()
}
