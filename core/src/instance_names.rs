//! The machine-wide names of an instance, and the one rule for a test
//! instance's prefix (ADR-049 §6 step 2, package 2 fix round, P2-01/P2-03).
//!
//! Every install script asks this code, through `nucleus instance names`,
//! for the names it creates (`tools/deploy/instance-names.sh`); the gate
//! (`crate::instance`) uses the same functions. Nothing else derives a name
//! from the prefix.
//!
//! The prefix is `NUCLEUS_LAUNCHD_PREFIX`. Unset or `dev.nucleus` is the live
//! instance, whose names are exactly the ones every script used before this
//! module existed. Any other prefix must match [`PREFIX_PATTERN`]; a test
//! instance's prefix must also not be the default, a prefix or an extension
//! of it, or give any derived name that equals (ignoring case and the
//! separators an account name drops) a name of the live instance. On the
//! machine, a derived name that already exists must carry this prefix's
//! install marker ([`MARKER_FILE`], or the line [`marker_line`] in a unit or
//! plist); anything else is refused, never adopted.

use std::path::{Path, PathBuf};

/// The live instance's prefix.
pub const DEFAULT_PREFIX: &str = "dev.nucleus";

/// The pattern every non-default prefix must match, as text for the notes
/// and messages: a lower-case letter, then lower-case letters and digits,
/// in groups joined by single `.` or `-`, at most [`PREFIX_MAX`] characters.
pub const PREFIX_PATTERN: &str = "^[a-z][a-z0-9]*([.-][a-z0-9]+)*$";

/// The longest prefix: `<prefix>-signer` must fit a Linux user name (32)
/// and `_<prefix>signer` a macOS short name.
pub const PREFIX_MAX: usize = 24;

/// The file an install script writes into every folder it creates for a
/// non-default prefix; its content is the prefix.
pub const MARKER_FILE: &str = ".nucleus-instance";

/// The line a rendered unit or plist of a non-default prefix carries.
pub fn marker_line(prefix: &str) -> String {
    format!("nucleus-instance: {prefix}")
}

/// The operating system whose names are derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Macos,
}

impl Os {
    pub fn parse(s: &str) -> Option<Os> {
        match s.to_ascii_lowercase().as_str() {
            "linux" => Some(Os::Linux),
            "macos" | "darwin" => Some(Os::Macos),
            _ => None,
        }
    }

    pub fn this() -> Os {
        if cfg!(target_os = "macos") { Os::Macos } else { Os::Linux }
    }
}

/// Every machine-wide name an instance's install scripts create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Names {
    pub prefix: String,
    /// `nucleus` for the default prefix, else the prefix.
    pub name_base: String,
    /// `nucleus` for the default prefix, else the prefix with `.` as `-`.
    pub unit_prefix: String,
    pub node_lib: String,
    pub node_etc: String,
    pub node_user_unit: String,
    pub node_label: String,
    pub signer_user: String,
    pub signer_lib: String,
    pub signer_etc: String,
    pub signer_state: String,
    pub signer_socket: String,
    pub signer_key: String,
    /// The systemd system unit (Linux) or the LaunchDaemon plist path (macOS).
    pub signer_unit: String,
    pub signer_label: String,
    /// The decider's folder base on the public machine (`nucleus-decider`,
    /// else `<prefix>-decider`): `/usr/local/lib/<base>`, `/etc/<base>`,
    /// `/var/lib/<base>`; its TLS front, receiver and certificate job add a
    /// fixed suffix (`tools/deploy/setup-decider.sh`).
    pub decider_base: String,
    /// The decider's account and unit base (`nucleus-decider`, else the
    /// unit prefix with `-decider`).
    pub decider_unit: String,
    /// The status file the decider's certificate job writes on the machine
    /// that issues the certificate, read by that node's reporter
    /// (`swarm::notices`).
    pub decider_cert_status: String,
}

impl Names {
    /// `KEY=value` lines for the scripts. Every value comes from a prefix
    /// that matched [`PREFIX_PATTERN`] or from fixed text, so it holds only
    /// letters, digits, `.`, `-`, `_` and `/`.
    pub fn shell_lines(&self, kind: &str) -> String {
        let rows = [
            ("KIND", kind),
            ("PREFIX", &self.prefix),
            ("NAME_BASE", &self.name_base),
            ("UNIT_PREFIX", &self.unit_prefix),
            ("NODE_LIB", &self.node_lib),
            ("NODE_ETC", &self.node_etc),
            ("NODE_USER_UNIT", &self.node_user_unit),
            ("NODE_LABEL", &self.node_label),
            ("SIGNER_USER", &self.signer_user),
            ("SIGNER_LIB", &self.signer_lib),
            ("SIGNER_ETC", &self.signer_etc),
            ("SIGNER_STATE", &self.signer_state),
            ("SIGNER_SOCKET", &self.signer_socket),
            ("SIGNER_KEY", &self.signer_key),
            ("SIGNER_UNIT", &self.signer_unit),
            ("SIGNER_LABEL", &self.signer_label),
            ("DECIDER_BASE", &self.decider_base),
            ("DECIDER_UNIT", &self.decider_unit),
            ("DECIDER_CERT_STATUS", &self.decider_cert_status),
        ];
        rows.iter().map(|(k, v)| format!("{k}={v}\n")).collect()
    }

    /// Every name the machine check looks at, with its kind.
    fn all(&self) -> Vec<(&'static str, &str)> {
        vec![
            ("user", &self.signer_user),
            ("folder", &self.node_lib),
            ("folder", &self.node_etc),
            ("folder", &self.signer_lib),
            ("folder", &self.signer_etc),
            ("folder", &self.signer_state),
            ("socket", &self.signer_socket),
            ("file", &self.signer_unit),
            ("label", &self.signer_label),
            ("label", &self.node_label),
            ("unit", &self.node_user_unit),
            ("folder", &self.decider_base),
            ("user", &self.decider_unit),
        ]
    }
}

fn is_default(prefix: Option<&str>) -> bool {
    prefix.is_none_or(|p| p == DEFAULT_PREFIX)
}

/// The names of `prefix` on `os`. The default prefix (or none) gives the
/// live names, unchanged from before. Call [`pattern_problem`] first for
/// any other prefix.
pub fn names_for(prefix: Option<&str>, os: Os) -> Names {
    let default = is_default(prefix);
    let prefix = prefix.unwrap_or(DEFAULT_PREFIX).to_string();
    let base = if default { "nucleus".to_string() } else { prefix.clone() };
    let unit = if default { "nucleus".to_string() } else { prefix.replace('.', "-") };
    let signer = format!("{base}-signer");
    let node = format!("{base}-node");
    let (signer_user, signer_etc, signer_state, signer_socket, signer_unit) = match os {
        Os::Linux => (
            format!("{unit}-signer"),
            format!("/etc/{signer}"),
            format!("/var/lib/{signer}"),
            format!("/run/{signer}/signer.sock"),
            format!("/etc/systemd/system/{unit}-signer.service"),
        ),
        Os::Macos => (
            format!("_{}signer", unit.replace('-', "")),
            format!("/usr/local/etc/{signer}"),
            format!("/var/db/{signer}"),
            format!("/var/db/{signer}-run/signer.sock"),
            format!("/Library/LaunchDaemons/{prefix}.signer.plist"),
        ),
    };
    let decider_base = format!("{base}-decider");
    Names {
        decider_cert_status: format!("/var/lib/{decider_base}-cert/status/status.json"),
        decider_unit: format!("{unit}-decider"),
        decider_base,
        name_base: base,
        unit_prefix: unit.clone(),
        node_lib: format!("/usr/local/lib/{node}"),
        node_etc: format!("/etc/{node}"),
        node_user_unit: format!("{unit}-node.service"),
        node_label: format!("{prefix}.node"),
        signer_lib: format!("/usr/local/lib/{signer}"),
        signer_key: format!("{signer_state}/node-key.pk8"),
        signer_user,
        signer_etc,
        signer_state,
        signer_socket,
        signer_unit,
        signer_label: format!("{prefix}.signer"),
        prefix,
    }
}

/// Why a non-default `prefix` cannot be used at all (any instance): it
/// does not match [`PREFIX_PATTERN`] or is longer than [`PREFIX_MAX`].
pub fn pattern_problem(prefix: &str) -> Option<String> {
    let bytes = prefix.as_bytes();
    let ok_chars = !bytes.is_empty()
        && bytes[0].is_ascii_lowercase()
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'.' || *b == b'-')
        && !bytes.windows(2).any(|w| matches!(w[0], b'.' | b'-') && matches!(w[1], b'.' | b'-'))
        && !matches!(bytes[bytes.len() - 1], b'.' | b'-');
    if !ok_chars {
        return Some(format!(
            "NUCLEUS_LAUNCHD_PREFIX = {prefix:?} does not match {PREFIX_PATTERN} (a lower-case letter, then lower-case \
             letters and digits in groups joined by one `.` or `-`)"
        ));
    }
    if prefix.len() > PREFIX_MAX {
        return Some(format!("NUCLEUS_LAUNCHD_PREFIX = {prefix} is longer than {PREFIX_MAX} characters"));
    }
    None
}

/// Why `prefix` cannot be a test instance's prefix, or None: missing, the
/// default, a prefix or an extension of the default, equal to it ignoring
/// case, failing the pattern, or giving a derived name that is one of the
/// live instance's names (ignoring case and, for account names, the
/// separators the derivation drops) on either system.
pub fn test_prefix_problem(prefix: Option<&str>) -> Option<String> {
    let Some(p) = prefix.filter(|p| !p.is_empty()) else {
        return Some("NUCLEUS_LAUNCHD_PREFIX is not set; a test instance needs its own prefix for machine-wide names".into());
    };
    let low = p.to_ascii_lowercase();
    if low == DEFAULT_PREFIX || DEFAULT_PREFIX.starts_with(&low) || low.starts_with(DEFAULT_PREFIX) || low.starts_with("nucleus") {
        return Some(format!(
            "NUCLEUS_LAUNCHD_PREFIX = {p} is the live prefix, a part of it or an extension of it ({DEFAULT_PREFIX}, \
             nucleus-…); a test instance needs its own prefix"
        ));
    }
    if let Some(why) = pattern_problem(p) {
        return Some(why);
    }
    let squash = |s: &str| s.to_ascii_lowercase().replace(['.', '-', '_'], "");
    for os in [Os::Linux, Os::Macos] {
        let live = names_for(None, os);
        let ours = names_for(Some(p), os);
        let live_all = live.all();
        for ((kind, a), (_, b)) in ours.all().into_iter().zip(live_all) {
            if a.eq_ignore_ascii_case(b) || (kind == "user" && squash(a) == squash(b)) {
                return Some(format!("NUCLEUS_LAUNCHD_PREFIX = {p} gives the {kind} name {a}, which is the live instance's ({b})"));
            }
        }
    }
    None
}

/// What the machine check reads. The real one reads the file system under
/// a root (`/`, or a scratch folder in tests) and the account database.
pub trait Machine {
    /// Whether an account (user or group) exists.
    fn account_exists(&self, name: &str) -> bool;
    /// The uid of a user account.
    fn user_uid(&self, name: &str) -> Option<u32>;
    /// The gid of a group account.
    fn group_gid(&self, name: &str) -> Option<u32>;
    /// `path` under the root, for file-system reads.
    fn path(&self, path: &str) -> PathBuf;
}

/// The real machine under `root` (`/` outside tests).
pub struct RealMachine {
    pub root: PathBuf,
}

impl Machine for RealMachine {
    fn account_exists(&self, name: &str) -> bool {
        let Ok(c) = std::ffi::CString::new(name) else { return false };
        // SAFETY: getpwnam and getgrnam read the account database; the
        // returned pointers are only compared with null.
        unsafe { !libc::getpwnam(c.as_ptr()).is_null() || !libc::getgrnam(c.as_ptr()).is_null() }
    }
    fn user_uid(&self, name: &str) -> Option<u32> {
        let c = std::ffi::CString::new(name).ok()?;
        // SAFETY: getpwnam reads the account database; the pointer is
        // checked for null before its uid field is read, at once.
        unsafe {
            let pw = libc::getpwnam(c.as_ptr());
            (!pw.is_null()).then(|| (*pw).pw_uid)
        }
    }
    fn group_gid(&self, name: &str) -> Option<u32> {
        let c = std::ffi::CString::new(name).ok()?;
        // SAFETY: getgrnam reads the account database; the pointer is
        // checked for null before its gid field is read, at once.
        unsafe {
            let gr = libc::getgrnam(c.as_ptr());
            (!gr.is_null()).then(|| (*gr).gr_gid)
        }
    }
    fn path(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }
}

/// What a folder's install marker says, as far as this user can read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    This,
    NotThis,
    /// The folder or the marker is not readable by this user (a signer's
    /// configuration and state folders are root's and the signer's own:
    /// the workspace user that runs `tools/systemd/install.sh` cannot look
    /// inside; first real run, 2026-11-22).
    Unreadable,
}

fn dir_marker(dir: &Path, prefix: &str) -> Marker {
    let m = dir.join(MARKER_FILE);
    let denied = |e: &std::io::Error| e.kind() == std::io::ErrorKind::PermissionDenied;
    match std::fs::symlink_metadata(&m) {
        Ok(md) if md.is_file() => match std::fs::read_to_string(&m) {
            Ok(t) if t.trim() == prefix => Marker::This,
            Ok(_) => Marker::NotThis,
            Err(e) if denied(&e) => Marker::Unreadable,
            Err(_) => Marker::NotThis,
        },
        Ok(_) => Marker::NotThis,
        Err(e) if denied(&e) => Marker::Unreadable,
        Err(_) => Marker::NotThis,
    }
}

fn dir_marker_is(dir: &Path, prefix: &str) -> bool {
    dir_marker(dir, prefix) == Marker::This
}

/// A signer folder whose marker this user cannot read counts as this
/// prefix's only when all of these hold: it is owned by root or by the
/// signer account, nobody but its owner can write it (its group only when
/// that is root's group or the signer's own, review L4), and the
/// signer's program folder, which the same run of
/// `tools/deploy/setup-signer-user.sh` creates readable for everyone, carries
/// this prefix's marker. The derived names of a valid test prefix are its
/// own ([`test_prefix_problem`]), so another install with these exact names
/// would have to have copied that marker.
fn unreadable_signer_folder_is_ours(path: &Path, names: &Names, machine: &dyn Machine) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(md) = std::fs::symlink_metadata(path) else { return false };
    let owner_ok = md.uid() == 0 || machine.user_uid(&names.signer_user) == Some(md.uid());
    let group_ok = md.mode() & 0o020 == 0 || md.gid() == 0 || machine.group_gid(&names.signer_user) == Some(md.gid());
    owner_ok && group_ok && md.mode() & 0o002 == 0 && dir_marker_is(&machine.path(&names.signer_lib), &names.prefix)
}

fn file_marker_is(file: &Path, prefix: &str) -> bool {
    std::fs::symlink_metadata(file).is_ok_and(|md| md.is_file())
        && std::fs::read_to_string(file).is_ok_and(|t| t.lines().any(|l| l.contains(&marker_line(prefix))))
}

/// The derived names of a test `prefix` that already exist on `machine`
/// without this prefix's install marker (or as a link). An existing account
/// counts as this prefix's when the signer's state folder carries the
/// marker (the script creates both in one run).
pub fn machine_collisions(names: &Names, machine: &dyn Machine, user_home: &Path) -> Vec<String> {
    machine_collisions_scoped(names, machine, user_home, true)
}

pub(crate) fn machine_collisions_scoped(
    names: &Names, machine: &dyn Machine, user_home: &Path, check_launch_agents: bool,
) -> Vec<String> {
    let p = &names.prefix;
    let mut out = Vec::new();
    let check_dir = |d: &str, signer: bool, out: &mut Vec<String>| {
        let path = machine.path(d);
        match std::fs::symlink_metadata(&path) {
            Err(_) => {}
            Ok(md) if md.file_type().is_symlink() => out.push(format!("{} is a symbolic link", path.display())),
            Ok(md) if !md.is_dir() => out.push(format!("{} exists and is not a folder", path.display())),
            Ok(_) => match dir_marker(&path, p) {
                Marker::This => {}
                Marker::Unreadable if signer && unreadable_signer_folder_is_ours(&path, names, machine) => {}
                Marker::Unreadable => out.push(format!(
                    "{} exists and this user cannot read its {MARKER_FILE}; check it once as root \
                     (sudo cat {}/{MARKER_FILE} must print {p})",
                    path.display(),
                    d.trim_end_matches('/'),
                )),
                Marker::NotThis => {
                    out.push(format!("{} exists and was not created for the prefix {p} (no {MARKER_FILE})", path.display()))
                }
            },
        }
    };
    for d in [&names.node_lib, &names.node_etc, &names.signer_lib] {
        check_dir(d, false, &mut out);
    }
    for d in [&names.signer_etc, &names.signer_state] {
        check_dir(d, true, &mut out);
    }
    if let Some(sock_dir) = Path::new(&names.signer_socket).parent() {
        // The socket's folder (Linux: systemd's RuntimeDirectory, created at start).
        let path = machine.path(&sock_dir.to_string_lossy());
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            out.push(format!("{} is a symbolic link", path.display()));
        }
    }
    let check_file = |f: PathBuf, out: &mut Vec<String>| match std::fs::symlink_metadata(&f) {
        Err(_) => {}
        Ok(md) if md.file_type().is_symlink() => out.push(format!("{} is a symbolic link", f.display())),
        Ok(_) if !file_marker_is(&f, p) => out.push(format!("{} exists and was not installed for the prefix {p}", f.display())),
        Ok(_) => {}
    };
    check_file(machine.path(&names.signer_unit), &mut out);
    // A Linux unit prefix folds dots into hyphens. Probe all potential
    // jobs of this instance so an unrelated unit cannot hide a collision
    // just because the node service has never been installed.
    for (enabled, dir, prefix, suffixes) in [
        (true, user_home.join(".config/systemd/user"), format!("{}-", names.unit_prefix), &[".service", ".timer"][..]),
        (check_launch_agents, user_home.join("Library/LaunchAgents"), format!("{}.", names.prefix), &[".plist"][..]),
    ] {
        if !enabled {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut paths: Vec<_> = entries.flatten().filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let job = name.strip_prefix(&prefix)?;
                let job = suffixes.iter().find_map(|suffix| job.strip_suffix(suffix))?;
                (!job.is_empty() && job.bytes().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-'))
                    .then(|| entry.path())
            }).collect();
            paths.sort();
            for path in paths {
                check_file(path, &mut out);
            }
        }
    }
    let state = machine.path(&names.signer_state);
    let state_ours = match dir_marker(&state, p) {
        Marker::This => true,
        Marker::Unreadable => unreadable_signer_folder_is_ours(&state, names, machine),
        Marker::NotThis => false,
    };
    if machine.account_exists(&names.signer_user) && !state_ours {
        out.push(format!("the account {} exists and was not created for the prefix {p}", names.signer_user));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_names_are_the_live_names() {
        let l = names_for(None, Os::Linux);
        assert_eq!(l, names_for(Some(DEFAULT_PREFIX), Os::Linux));
        assert_eq!(
            (l.node_lib.as_str(), l.node_etc.as_str(), l.signer_user.as_str(), l.signer_socket.as_str()),
            ("/usr/local/lib/nucleus-node", "/etc/nucleus-node", "nucleus-signer", "/run/nucleus-signer/signer.sock")
        );
        assert_eq!(l.signer_key, "/var/lib/nucleus-signer/node-key.pk8");
        assert_eq!(l.signer_unit, "/etc/systemd/system/nucleus-signer.service");
        let m = names_for(None, Os::Macos);
        assert_eq!(m.signer_user, "_nucleussigner");
        assert_eq!(m.signer_socket, "/var/db/nucleus-signer-run/signer.sock");
        assert_eq!(m.signer_unit, "/Library/LaunchDaemons/dev.nucleus.signer.plist");
        assert_eq!(m.signer_label, "dev.nucleus.signer");
    }

    /// The decider's installation (tools/deploy/setup-decider.sh): the live
    /// names, and a test prefix's own.
    #[test]
    fn the_decider_names_of_the_live_and_a_test_instance() {
        let l = names_for(None, Os::Linux);
        assert_eq!((l.decider_base.as_str(), l.decider_unit.as_str()), ("nucleus-decider", "nucleus-decider"));
        assert_eq!(l.decider_cert_status, "/var/lib/nucleus-decider-cert/status/status.json");
        let t = names_for(Some("test.copy"), Os::Linux);
        assert_eq!((t.decider_base.as_str(), t.decider_unit.as_str()), ("test.copy-decider", "test-copy-decider"));
        assert_eq!(t.decider_cert_status, "/var/lib/test.copy-decider-cert/status/status.json");
        assert!(t.shell_lines("test").contains("DECIDER_UNIT=test-copy-decider\n"));
        assert_eq!(t.shell_lines("test").lines().count(), 19, "tools/deploy/instance-names.sh reads 19 keys");
    }

    #[test]
    fn test_prefixes_are_refused_when_unsafe_or_overlapping_the_live_names() {
        for bad in [
            None,
            Some(""),
            Some(DEFAULT_PREFIX),
            Some("dev"),
            Some("dev.nuc"),
            Some("dev.nucleus.x"),
            Some("DEV.NUCLEUS"),
            Some("Test.copy"),
            Some("nucleus-test"),
            Some("n.uc.leus"),
            Some("../escape"),
            Some("-x"),
            Some("test';id;#"),
            Some("a b"),
            Some("a|b"),
            Some("a..b"),
            Some("a-"),
            Some("1abc"),
            Some("abcdefghijklmnopqrstuvwxyz"),
        ] {
            assert!(test_prefix_problem(bad).is_some(), "{bad:?} must be refused");
        }
        for good in ["test.copy", "t1", "homelab-test", "a.b-c"] {
            assert_eq!(test_prefix_problem(Some(good)), None, "{good}");
        }
    }

    struct Fake {
        root: PathBuf,
        accounts: Vec<String>,
        /// The signer's group is another group than the test user's.
        other_group: bool,
    }
    impl Machine for Fake {
        fn account_exists(&self, n: &str) -> bool {
            self.accounts.iter().any(|a| a == n)
        }
        fn user_uid(&self, n: &str) -> Option<u32> {
            // The fake signer account is this test's own user, so the
            // scratch folders it creates count as the signer's.
            self.account_exists(n).then(|| unsafe { libc::getuid() })
        }
        fn group_gid(&self, n: &str) -> Option<u32> {
            let mine = unsafe { libc::getgid() };
            self.account_exists(n).then_some(if self.other_group { mine.wrapping_add(1) } else { mine })
        }
        fn path(&self, p: &str) -> PathBuf {
            self.root.join(p.trim_start_matches('/'))
        }
    }

    #[test]
    fn folded_linux_prefixes_detect_collisions_for_non_node_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let units = home.join(".config/systemd/user");
        std::fs::create_dir_all(&units).unwrap();
        let unit = units.join("test-copy-reminders-tick.timer");
        std::fs::write(&unit, "# nucleus-instance: test.copy\n").unwrap();
        let machine = Fake { root: dir.path().join("sys"), accounts: vec![], other_group: false };
        let names = names_for(Some("test-copy"), Os::Linux);
        let collisions = machine_collisions(&names, &machine, &home);
        assert_eq!(collisions.len(), 1);
        assert!(collisions[0].contains("reminders-tick.timer"));
    }

    #[test]
    fn existing_names_without_this_prefix_marker_are_collisions() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let names = names_for(Some("test.copy"), Os::Linux);
        let mut f = Fake { root: d.path().join("sys"), accounts: vec![], other_group: false };
        assert!(machine_collisions(&names, &f, &home).is_empty(), "a clean machine");
        // A folder created by someone else, a link, an account of another install.
        let etc = f.path(&names.node_etc);
        std::fs::create_dir_all(&etc).unwrap();
        assert_eq!(machine_collisions(&names, &f, &home).len(), 1);
        std::fs::write(etc.join(MARKER_FILE), "test.copy\n").unwrap();
        assert!(machine_collisions(&names, &f, &home).is_empty(), "this prefix's folder");
        std::fs::write(etc.join(MARKER_FILE), "other\n").unwrap();
        assert_eq!(machine_collisions(&names, &f, &home).len(), 1, "another prefix's marker");
        std::fs::remove_dir_all(&etc).unwrap();
        let outside = d.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(etc.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &etc).unwrap();
        assert!(machine_collisions(&names, &f, &home)[0].contains("symbolic link"));
        std::fs::remove_file(&etc).unwrap();
        f.accounts.push("test-copy-signer".into());
        assert!(machine_collisions(&names, &f, &home)[0].contains("account"));
        // A unit file that is not ours.
        f.accounts.clear();
        let unit = f.path(&names.signer_unit);
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, "[Unit]\n").unwrap();
        assert_eq!(machine_collisions(&names, &f, &home).len(), 1);
        std::fs::write(&unit, format!("# {}\n", marker_line("test.copy"))).unwrap();
        assert!(machine_collisions(&names, &f, &home).is_empty());
    }

    /// First real run (2026-11-22): the signer's configuration and state
    /// folders are not readable by the workspace user, so their markers
    /// cannot be read. Such a folder counts as this prefix's only when it is
    /// owned by root or the signer account, is not writable by others, and
    /// the readable program folder of the same install carries the marker;
    /// otherwise the refusal names the one-time check as root.
    #[test]
    fn an_unreadable_signer_folder_is_this_prefixs_only_with_the_evidence() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return; // root reads every folder; the case cannot arise
        }
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let names = names_for(Some("test.copy"), Os::Linux);
        let mut f = Fake { root: d.path().join("sys"), accounts: vec!["test-copy-signer".into()], other_group: false };
        let lib = f.path(&names.signer_lib);
        let etc = f.path(&names.signer_etc);
        let state = f.path(&names.signer_state);
        for dir in [&lib, &etc, &state] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(MARKER_FILE), "test.copy\n").unwrap();
        }
        let lock = |dir: &Path, mode: u32| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
        lock(&etc, 0o750);
        lock(&state, 0o700);
        assert!(machine_collisions(&names, &f, &home).is_empty(), "readable markers");
        // The workspace user cannot look inside (mode 0 stands for root's folder).
        lock(&etc, 0o000);
        lock(&state, 0o000);
        assert!(machine_collisions(&names, &f, &home).is_empty(), "the install's own folders, recognised");
        // Without the program folder's marker the evidence is missing.
        std::fs::write(lib.join(MARKER_FILE), "other\n").unwrap();
        let out = machine_collisions(&names, &f, &home);
        assert_eq!(out.len(), 4, "{out:?}"); // lib, etc, state, the account
        assert!(out.iter().any(|l| l.contains("sudo cat /etc/test.copy-signer/.nucleus-instance must print test.copy")), "{out:?}");
        std::fs::write(lib.join(MARKER_FILE), "test.copy\n").unwrap();
        // A folder writable by others is never adopted.
        lock(&etc, 0o002);
        let out = machine_collisions(&names, &f, &home);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].contains("cannot read"), "{out:?}");
        // Review L4: a folder its group can write is adopted only when that
        // group is root's or the signer's (here the test user's group).
        lock(&etc, 0o070);
        assert!(machine_collisions(&names, &f, &home).is_empty(), "group-writable by the signer's own group");
        if unsafe { libc::getgid() } != 0 {
            f.other_group = true;
            let out = machine_collisions(&names, &f, &home);
            assert_eq!(out.len(), 1, "group-writable by another group: {out:?}");
            f.other_group = false;
        }
        // A node folder (not the signer's) never counts without its marker.
        lock(&etc, 0o750);
        let node_etc = f.path(&names.node_etc);
        std::fs::create_dir_all(&node_etc).unwrap();
        std::fs::write(node_etc.join(MARKER_FILE), "test.copy\n").unwrap();
        lock(&node_etc, 0o000);
        let out = machine_collisions(&names, &f, &home);
        assert_eq!(out.len(), 1, "only the node folder: {out:?}");
        for dir in [&etc, &state, &node_etc] {
            lock(dir, 0o700);
        }
    }
}
