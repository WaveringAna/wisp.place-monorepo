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
use std::io::{self, BufRead, Read, Write};

#[derive(Debug)]
pub enum GunzipError {
    NotGzip,
    Limit { limit: usize },
    Corrupt(io::Error),
}

impl std::fmt::Display for GunzipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotGzip => f.write_str("not a gzip stream"),
            Self::Limit { limit } => write!(f, "gzip output exceeds {limit} bytes"),
            Self::Corrupt(err) => write!(f, "invalid gzip stream: {err}"),
        }
    }
}

impl std::error::Error for GunzipError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Corrupt(err) => Some(err),
            _ => None,
        }
    }
}

/// Decompress `input` into `output` without buffering either; the decoded size is returned.
///
/// Every member counts against one output budget: the size in the trailer is never trusted.
pub fn gunzip_to(
    mut input: impl BufRead,
    limit: usize,
    mut output: impl Write,
) -> Result<u64, GunzipError> {
    let mut magic = [0; MAGIC.len()];
    if let Err(err) = input.read_exact(&mut magic) {
        return Err(if err.kind() == io::ErrorKind::UnexpectedEof {
            GunzipError::NotGzip
        } else {
            GunzipError::Corrupt(err)
        });
    }
    if magic != MAGIC {
        return Err(GunzipError::NotGzip);
    }
    let mut input = magic.as_slice().chain(input);
    let mut size = 0;
    // Bun's gunzip accepts zero padding after the last member. A buffered
    // decoder leaves the next header in `input`, including a corrupt one.
    while let Some(&next) = input.fill_buf().map_err(GunzipError::Corrupt)?.first() {
        if next == 0 {
            break;
        }
        let remaining = limit as u64 - size;
        let mut member = flate2::bufread::GzDecoder::new(&mut input);
        size += io::copy(&mut member.by_ref().take(remaining), &mut output)
            .map_err(GunzipError::Corrupt)?;
        if size == limit as u64 && member.read(&mut [0]).map_err(GunzipError::Corrupt)? != 0 {
            return Err(GunzipError::Limit { limit });
        }
    }
    Ok(size)
}

pub fn gunzip(data: &[u8], limit: usize) -> Result<Vec<u8>, GunzipError> {
    let mut output = Vec::new();
    gunzip_to(data, limit, &mut output)?;
    Ok(output)
}

pub fn gunzipped_size(data: &[u8], limit: usize) -> Result<u64, GunzipError> {
    gunzip_to(data, limit, io::sink())
}

const MAGIC: [u8; 2] = [0x1f, 0x8b];

pub fn is_gzipped(data: &[u8]) -> bool {
    data.starts_with(&MAGIC)
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_limit_for_all_members() {
        let mut data = gzip(b"a").unwrap();
        data.extend(gzip(b"bc").unwrap());
        let mut partial = Vec::new();
        assert!(matches!(
            gunzip_to(data.as_slice(), 2, &mut partial),
            Err(GunzipError::Limit { .. })
        ));
        assert_eq!(partial, b"ab");
        assert_eq!(gunzip(&data, 3).unwrap(), b"abc");
        assert_eq!(gunzipped_size(&data, 3).unwrap(), 3);
        assert!(matches!(
            gunzip(&data, 2),
            Err(GunzipError::Limit { limit: 2 })
        ));
        assert!(matches!(
            gunzipped_size(&data, 2),
            Err(GunzipError::Limit { .. })
        ));
        assert_eq!(gunzipped_size(&gzip(b"").unwrap(), 0).unwrap(), 0);
    }

    #[test]
    fn zero_padding_terminates_members_but_garbage_is_an_error() {
        let mut padded = gzip(b"abc").unwrap();
        padded.push(0);
        padded.extend(gzip(b"def").unwrap());
        assert_eq!(gunzip(&padded, 3).unwrap(), b"abc");
        for junk in [&b"garbage"[..], &[0x1f, 0x8b, 8]] {
            let mut data = gzip(b"abc").unwrap();
            data.extend(junk);
            assert!(matches!(gunzip(&data, 3), Err(GunzipError::Corrupt(_))));
        }
    }

    #[test]
    fn streams_from_a_reader_that_yields_one_byte_at_a_time() {
        let mut data = gzip(b"split ").unwrap();
        data.extend(gzip(b"magic").unwrap());
        let mut output = Vec::new();
        let input = io::BufReader::with_capacity(1, data.as_slice());
        assert_eq!(gunzip_to(input, 11, &mut output).unwrap(), 11);
        assert_eq!(output, b"split magic");
        assert!(is_gzipped(&data) && !is_gzipped(&data[..1]));
        assert!(matches!(
            gunzip_to(&data[..1], 11, io::sink()),
            Err(GunzipError::NotGzip)
        ));
    }

    #[test]
    fn rejects_plain_and_truncated_data_even_at_the_output_limit() {
        assert!(matches!(gunzip(b"plain", 5), Err(GunzipError::NotGzip)));
        let mut data = gzip(b"abc").unwrap();
        data.pop();
        assert!(matches!(
            gunzipped_size(&data, 3),
            Err(GunzipError::Corrupt(_))
        ));
    }
}
