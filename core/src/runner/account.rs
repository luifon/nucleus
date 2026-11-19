//! `USER` and `LOGNAME` for every session start (ADR-049 package
//! "runner", CLAUDE.md Rule 5).
//!
//! On macOS a Claude Code session whose environment has no `USER` reports
//! "Not logged in · Please run /login" although the login exists (seen on a
//! real machine; the cause inside Claude Code is not known). launchd and systemd set
//! `USER` for their jobs; a process started by hand from a shell without it,
//! or a tmux server that such a process started, does not have it. The
//! values come from the operating system's account database for the real
//! user id, never from another environment variable.

/// The account variables a session needs.
pub const ACCOUNT_VARS: [&str; 2] = ["USER", "LOGNAME"];

/// The login name of the process's real user id, read from the account
/// database (`getpwuid_r`). `None` when the database has no entry.
pub fn account_name() -> Option<String> {
    // SAFETY: getpwuid_r writes only into `pwd` and `buf`, both owned here
    // and sized as passed; `result` points into `pwd` or is null.
    unsafe {
        let uid = libc::getuid();
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0 as libc::c_char; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result);
        if rc != 0 || result.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        let name = std::ffi::CStr::from_ptr(pwd.pw_name).to_string_lossy().into_owned();
        (!name.is_empty()).then_some(name)
    }
}

/// The account variables `lookup` lacks (unset or empty), each with the
/// account name. Empty when both are set, or when the account has no name.
pub fn missing_account_vars(lookup: impl Fn(&str) -> Option<String>, account: Option<&str>) -> Vec<(String, String)> {
    let Some(name) = account.filter(|n| !n.is_empty()) else { return Vec::new() };
    ACCOUNT_VARS
        .iter()
        .filter(|v| lookup(v).map(|s| s.is_empty()).unwrap_or(true))
        .map(|v| (v.to_string(), name.to_string()))
        .collect()
}

/// The account variables this process's environment lacks.
pub fn missing_in_process() -> Vec<(String, String)> {
    missing_account_vars(|k| std::env::var(k).ok(), account_name().as_deref())
}

/// The account variables missing from a tmux server's global environment,
/// given the output of `tmux show-environment -g` (`NAME=value` lines, and
/// `-NAME` for a variable removed from it).
pub fn missing_in_tmux_listing(listing: &str, account: Option<&str>) -> Vec<(String, String)> {
    missing_account_vars(
        |k| {
            listing.lines().find_map(|l| l.strip_prefix(k).and_then(|rest| rest.strip_prefix('=')).map(str::to_string))
        },
        account,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_account_name_comes_from_the_account_database() {
        // Whatever the test's environment holds, the name is the database's:
        // `id -un` reads the same database for the real user id and ignores
        // USER and LOGNAME, given misleading values here.
        let name = account_name().expect("this user has an account entry");
        let id = std::process::Command::new("id")
            .arg("-un")
            .env("USER", "not-the-account")
            .env("LOGNAME", "not-the-account")
            .output()
            .unwrap();
        assert_eq!(name, String::from_utf8_lossy(&id.stdout).trim());
        assert_ne!(name, "not-the-account");
    }

    #[test]
    fn only_missing_or_empty_variables_are_added() {
        let none = |_: &str| None;
        assert_eq!(
            missing_account_vars(none, Some("acct")),
            vec![("USER".to_string(), "acct".to_string()), ("LOGNAME".to_string(), "acct".to_string())]
        );
        let both = |k: &str| Some(format!("{k}-set"));
        assert!(missing_account_vars(both, Some("acct")).is_empty());
        let empty_user = |k: &str| if k == "USER" { Some(String::new()) } else { Some("x".into()) };
        assert_eq!(missing_account_vars(empty_user, Some("acct")), vec![("USER".to_string(), "acct".to_string())]);
        // A value set by the caller is never replaced, even when it differs
        // from the account name.
        let other = |_: &str| Some("someone-else".to_string());
        assert!(missing_account_vars(other, Some("acct")).is_empty());
        assert!(missing_account_vars(none, None).is_empty());
    }

    #[test]
    fn a_tmux_server_listing_is_read_by_exact_name() {
        let listing = "HOME=/h\nUSERNAME=x\n-LOGNAME\nPATH=/bin\n";
        assert_eq!(
            missing_in_tmux_listing(listing, Some("acct")),
            vec![("USER".to_string(), "acct".to_string()), ("LOGNAME".to_string(), "acct".to_string())]
        );
        assert!(missing_in_tmux_listing("USER=a\nLOGNAME=a\n", Some("acct")).is_empty());
    }
}
