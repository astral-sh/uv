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

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::cmp::Ordering;
    use std::hash::{BuildHasher, RandomState};

    use super::*;

    #[test]
    fn construct_and_expose() {
        let password = Secret::<String>::new("password");
        assert_eq!(password.expose(), "password");

        let mut token = Secret::from(vec![1u8, 2]);
        token.expose_mut().push(3);
        assert_eq!(token.expose().as_slice(), &[1, 2, 3]);
    }

    #[test]
    fn debug_masks_values_without_requiring_debug() {
        fn password() -> impl Zeroize {
            String::from("password")
        }

        let secret = Secret::from(password());
        assert_eq!(format!("{secret:?}"), "****");
        assert_eq!(format!("{secret:#?}"), "****");
    }

    #[test]
    fn zeroizes_before_dropping_the_value() {
        struct Payload<'a> {
            value: u8,
            value_on_drop: &'a Cell<Option<u8>>,
        }

        impl Zeroize for Payload<'_> {
            fn zeroize(&mut self) {
                self.value.zeroize();
            }
        }

        impl Drop for Payload<'_> {
            fn drop(&mut self) {
                self.value_on_drop.set(Some(self.value));
            }
        }

        let value_on_drop = Cell::new(None);
        let secret = Secret::from(Payload {
            value: 42,
            value_on_drop: &value_on_drop,
        });
        assert_eq!(secret.expose().value, 42);
        drop(secret);
        assert_eq!(value_on_drop.get(), Some(0));
    }

    #[test]
    fn forwards_value_traits() {
        let secret = Secret::<String>::new("password");
        let empty = Secret::<String>::default();
        assert!(empty.expose().is_empty());
        assert_eq!(secret, secret.clone());
        assert_ne!(secret, empty);
        assert_eq!(secret.cmp(&empty), Ordering::Greater);

        let state = RandomState::new();
        assert_eq!(state.hash_one(&secret), state.hash_one(secret.expose()));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn transparent_json_roundtrip() -> serde_json::Result<()> {
        let secret = Secret::<String>::new("password");
        let json = serde_json::to_string(&secret)?;
        assert_eq!(json, r#""password""#);
        assert_eq!(serde_json::from_str::<Secret<String>>(&json)?, secret);
        Ok(())
    }
}
