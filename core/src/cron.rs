//! Five-field cron expressions evaluated in a time zone. The scheduled jobs
//! whose schedule is a `nucleus.toml` setting (`[backup] cron`,
//! `[vault_check] cron`) wake often and use [`next_match_utc`] to decide
//! whether a slot is due.

use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use croner::Cron;
use std::str::FromStr;

/// The first match of `cron` after `from`, evaluated in `tz`.
pub fn next_match_utc(cron: &str, from: DateTime<Utc>, tz: Tz) -> Result<DateTime<Utc>> {
    let parsed = Cron::from_str(cron).map_err(|e| anyhow!("invalid cron {cron:?}: {e}"))?;
    let local = from.with_timezone(&tz);
    let next = parsed
        .find_next_occurrence(&local, false)
        .map_err(|e| anyhow!("cron has no future match: {e}"))?;
    Ok(next.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_match_is_read_in_the_given_zone() {
        let from: DateTime<Utc> = "2026-11-14T10:00:00Z".parse().unwrap();
        // 20:00 in São Paulo (UTC-3) is 23:00 UTC.
        let next = next_match_utc("0 20 * * *", from, chrono_tz::America::Sao_Paulo).unwrap();
        assert_eq!(next, "2026-11-14T23:00:00Z".parse::<DateTime<Utc>>().unwrap());
        assert!(next_match_utc("not a cron", from, chrono_tz::UTC).is_err());
    }
}
