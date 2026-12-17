use std::cell::Cell;
use std::cmp::Ordering;
use std::hash::{BuildHasher, RandomState};

use zeroize::Zeroize;

use uv_secret::Secret;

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
