//! `wispplace_gzip::gzip` for a caller that shares nothing with it but linear
//! memory.
//!
//! `scripts/build-gzip-wasm.sh` builds this for `wasm32-unknown-unknown` and
//! puts the module where the dashboard loads it (`apps/dashboard/src/gzip`).
//! There is no bindings generator: these three exports are the whole interface.
use std::{ptr, slice};

/// Room for `len` bytes, for the caller to fill and hand to [`wisp_gzip`].
/// Release it with [`wisp_free`] and the same `len`.
#[unsafe(no_mangle)]
pub extern "C" fn wisp_alloc(len: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; len].into_boxed_slice()).cast()
}

/// Releases memory from [`wisp_alloc`] or [`wisp_gzip`].
///
/// # Safety
/// `pointer` and `len` must be exactly what one of those returned, not yet
/// released.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wisp_free(pointer: *mut u8, len: usize) {
    drop(unsafe { Box::from_raw(ptr::slice_from_raw_parts_mut(pointer, len)) });
}

/// Gzips the `len` bytes at `input`. Returns where the output is and writes
/// its length to `output_len`; the output is the caller's to release with
/// [`wisp_free`]. Null if it could not be produced.
///
/// # Safety
/// `input` must be valid for reads of `len` bytes and `output_len` for one
/// write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wisp_gzip(
    input: *const u8,
    len: usize,
    output_len: *mut usize,
) -> *mut u8 {
    let bytes = unsafe { slice::from_raw_parts(input, len) };
    let Ok(output) = wispplace_gzip::gzip(bytes) else {
        return ptr::null_mut();
    };
    let output = output.into_boxed_slice();
    unsafe { output_len.write(output.len()) };
    Box::into_raw(output).cast()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The round trip a host makes: fill a buffer, compress it, read the
    /// result out, release both.
    #[test]
    fn a_host_gets_the_same_bytes_as_a_rust_caller() {
        for input in [&b""[..], b"hello, wisp!\n", &[b'a'; 100_000]] {
            let buffer = wisp_alloc(input.len());
            let mut output_len = 0usize;
            let output = unsafe {
                buffer.copy_from_nonoverlapping(input.as_ptr(), input.len());
                wisp_gzip(buffer, input.len(), &mut output_len)
            };
            assert!(!output.is_null());
            let produced = unsafe { slice::from_raw_parts(output, output_len) }.to_vec();
            unsafe {
                wisp_free(buffer, input.len());
                wisp_free(output, output_len);
            }
            assert_eq!(produced, wispplace_gzip::gzip(input).unwrap());
        }
    }
}
