//! Fallible growth for everything the decoder allocates (issue #43).
//!
//! `Vec::reserve` / `resize` / `extend_from_slice` / `to_vec` panic (`no_std`)
//! or abort (`std`) when the allocator says no. On a microcontroller heap that
//! is an ordinary outcome for a valid frame, so decode paths call [`grow`]
//! first and only then write, which makes the write allocation-free.

use crate::error::Error;
use alloc::vec::Vec;

/// What an allocation failure is reported as. [`Error`] is an exhaustive
/// public enum, so a dedicated variant has to wait for a breaking release;
/// the frame's output reservation already reported this one.
pub(crate) const ALLOC_FAILED: Error = Error::ContentSizeTooLarge;

/// Make room for `extra` more elements, or return [`ALLOC_FAILED`].
#[inline(always)]
pub(crate) fn grow<T>(v: &mut Vec<T>, extra: usize) -> Result<(), Error> {
    if v.capacity() - v.len() >= extra {
        return Ok(());
    }
    grow_cold(v, extra)
}

/// Amortised growth first, exactly as `reserve` does it; if doubling does not
/// fit, the exact size still may.
#[cold]
#[inline(never)]
fn grow_cold<T>(v: &mut Vec<T>, extra: usize) -> Result<(), Error> {
    if v.try_reserve(extra).is_ok() {
        return Ok(());
    }
    v.try_reserve_exact(extra).map_err(|_| ALLOC_FAILED)
}

/// Fallible `to_vec`.
pub(crate) fn try_to_vec<T: Copy>(src: &[T]) -> Result<Vec<T>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(src.len()).map_err(|_| ALLOC_FAILED)?;
    v.extend_from_slice(src);
    Ok(v)
}
