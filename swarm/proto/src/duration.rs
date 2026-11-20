//! The duration grammar of Nucleus's settings: `<n>s`, `<n>m` or `<n>h`,
//! n > 0. `nucleus_core::config::parse_duration` is this function.

use std::time::Duration;

/// Parse `<n>s`, `<n>m` or `<n>h`, n > 0.
pub fn parse(text: &str) -> Result<Duration, String> {
    let t = text.trim();
    let (num, unit) = t.split_at(t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len()));
    let bad = || format!("{text:?} is not <n>s, <n>m or <n>h");
    let n: u64 = num.parse().map_err(|_| bad())?;
    let secs = match unit {
        "s" => n,
        "m" => n.checked_mul(60).ok_or_else(bad)?,
        "h" => n.checked_mul(3600).ok_or_else(bad)?,
        _ => return Err(bad()),
    };
    if secs == 0 {
        return Err(format!("{text:?} must be longer than zero"));
    }
    Ok(Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grammar() {
        assert_eq!(parse("60s").unwrap(), Duration::from_secs(60));
        assert_eq!(parse("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse(" 1h ").unwrap(), Duration::from_secs(3600));
        for bad in ["0s", "", "5", "5d", "-1s", "1.5s"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
