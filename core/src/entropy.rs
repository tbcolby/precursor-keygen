//! Fallible randomness, re-exported from `precursor-appkit-core` (shared by
//! every Precursor app). A failed draw aborts generation with
//! [`EntropyError`]; nothing partially random is returned. On the device the
//! source is `precursor_appkit::rng::Trng`, which implements [`Entropy`].

pub use precursor_appkit_core::entropy::{below, fill, pick, shuffle, Entropy, EntropyError, MAX_REJECTIONS};

/// Passes draws through and fails once the source returns the same word three
/// times running, which a working one does about once in 2^64 draws. This
/// catches an output stuck at one value (an all-zero pad, say) and nothing
/// subtler: it is not a test of randomness.
pub struct NotStuck<'a, E: ?Sized> {
    source: &'a mut E,
    last: Option<u32>,
    repeats: u32,
}

impl<'a, E: Entropy + ?Sized> NotStuck<'a, E> {
    pub fn new(source: &'a mut E) -> Self { NotStuck { source, last: None, repeats: 0 } }
}

impl<E: Entropy + ?Sized> Entropy for NotStuck<'_, E> {
    fn try_u32(&mut self) -> Result<u32, EntropyError> {
        let v = self.source.try_u32()?;
        self.repeats = if self.last == Some(v) { self.repeats + 1 } else { 0 };
        self.last = Some(v);
        if self.repeats >= 2 {
            return Err(EntropyError);
        }
        Ok(v)
    }
}

#[cfg(test)]
pub(crate) use precursor_appkit_core::entropy::testing;
