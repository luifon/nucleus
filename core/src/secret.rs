//! A secret value held in memory that is zeroed when it is dropped.
//!
//! `Debug` shows only the length; there is no `Display` and no `Serialize`,
//! so a value cannot reach a log line or a response by accident. Every use
//! of the value goes through [`Secret::expose`].

use zeroize::Zeroizing;

/// `n` random bytes as hex, from the system's random source: keys made at
/// start (the dashboard's route grants) and unguessable file names
/// (`memory_files`).
pub fn random_hex(n: usize) -> anyhow::Result<String> {
    use anyhow::Context;
    use std::io::Read;
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .context("opening /dev/urandom")?
        .read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(s: String) -> Self {
        Self(Zeroizing::new(s))
    }

    /// The value. Every caller is a place where the value is used.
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
