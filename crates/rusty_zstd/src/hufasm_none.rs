//! `hufasm.rs` where it does not run: no section is for it.

use crate::error::Error;

#[inline(always)]
pub(crate) fn takes(_: usize) -> bool {
    false
}

#[inline(always)]
pub(crate) fn width(_: usize, _: usize) -> Option<u8> {
    None
}

/// Takes the switch and changes nothing.
#[cfg(any(test, feature = "bench-arms"))]
pub fn set_hufasm_arm(_: u8) {}

#[derive(Clone, Debug)]
pub(crate) struct Wide;

impl Wide {
    pub(crate) const NONE: Self = Self;

    #[inline(always)]
    pub(crate) fn ready(&self) -> bool {
        false
    }

    #[cfg(feature = "std")]
    pub(crate) fn heap_bytes(&self) -> usize {
        0
    }

    #[inline(always)]
    pub(crate) fn clear(&mut self) {}

    pub(crate) fn build(&mut self, _: &[u8; 256], _: usize, _: u8, _: u8) -> Result<(), Error> {
        Err(Error::Corruption)
    }

    pub(crate) fn decode4(&self, _: [&[u8]; 4], _: [&mut [u8]; 4]) -> Result<(), Error> {
        Err(Error::Corruption)
    }

    pub(crate) fn decode1(&self, _: &[u8], _: &mut [u8]) -> Result<(), Error> {
        Err(Error::Corruption)
    }
}
