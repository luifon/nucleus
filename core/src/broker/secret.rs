//! A secret value held in memory that is zeroed when it is dropped.
//!
//! `Debug` shows only the length; there is no `Display` and no `Serialize`,
//! so a value cannot reach a log line or a response by accident. The one
//! place a value is serialized is the `value` verb's response, which builds
//! it from [`Secret::expose`] explicitly.

use zeroize::Zeroizing;

pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(s: String) -> Self {
        Self(Zeroizing::new(s))
    }

    /// The value. Every caller is a place where the value is used: a fill
    /// into the broker's own browser, the `value` verb's response, or the
    /// store's unlock.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secret({} characters)", self.len())
    }
}

impl<'de> serde::Deserialize<'de> for Secret {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Secret::new(String::deserialize(d)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_the_value() {
        let s = Secret::new("hunter2-xyz".into());
        assert_eq!(format!("{s:?}"), "Secret(11 characters)");
    }
}
