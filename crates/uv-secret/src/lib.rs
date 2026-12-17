//! Secret handling for uv.

use std::fmt;

use zeroize::{Zeroize, ZeroizeOnDrop};

/// A value that prints as `****` under [`fmt::Debug`] and is zeroized on drop.
///
/// Cloning a secret clones the inner value. Each wrapper calls
/// [`Zeroize::zeroize`] on its value before dropping it. This cannot erase
/// copies left behind by moves or reallocations.
///
/// Comparisons and hashing delegate to `T`. Comparisons have no constant-time
/// guarantee, and hashing can expose the secret to the hasher.
///
/// With the `serde` feature enabled, serialization and deserialization use
/// the same representation as `T`. Serialization exposes the unmasked value.
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct Secret<T: Zeroize>(T);

impl<T: Zeroize> Secret<T> {
    /// Convert a value into `T` and wrap it in a [`Secret`].
    pub fn new(value: impl Into<T>) -> Self {
        Self(value.into())
    }

    /// Borrow the unmasked value.
    pub fn expose(&self) -> &T {
        &self.0
    }

    /// Mutably borrow the unmasked value.
    ///
    /// Only the value held at drop is zeroized. If you move the value out
    /// (e.g., with [`std::mem::take`]), you are responsible for zeroizing it.
    pub fn expose_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: Zeroize> From<T> for Secret<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

impl<T: Zeroize> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("****")
    }
}

impl<T: Zeroize> Drop for Secret<T> {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl<T: Zeroize> ZeroizeOnDrop for Secret<T> {}
