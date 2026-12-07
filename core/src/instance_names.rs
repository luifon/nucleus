//! Resolve deployment names from `NUCLEUS_LAUNCHD_PREFIX`. The install
//! scripts check the ownership and markers of their destinations.

/// The live instance's prefix.
pub const DEFAULT_PREFIX: &str = "dev.nucleus";

/// The pattern every non-default prefix must match, as text for the notes
/// and messages: a lower-case letter, then lower-case letters and digits,
/// in groups joined by single `.` or `-`, at most [`PREFIX_MAX`] characters.
pub const PREFIX_PATTERN: &str = "^[a-z][a-z0-9]*([.-][a-z0-9]+)*$";

/// The longest prefix: `<prefix>-signer` must fit a Linux user name (32)
/// and `_<prefix>signer` a macOS short name.
pub const PREFIX_MAX: usize = 24;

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
    pub fn shell_lines(&self) -> String {
        let rows = [
            ("KIND", "live"),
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
    /// names for the default and custom prefixes.
    #[test]
    fn the_decider_names_of_the_default_and_custom_prefixes() {
        let l = names_for(None, Os::Linux);
        assert_eq!((l.decider_base.as_str(), l.decider_unit.as_str()), ("nucleus-decider", "nucleus-decider"));
        assert_eq!(l.decider_cert_status, "/var/lib/nucleus-decider-cert/status/status.json");
        let t = names_for(Some("test.copy"), Os::Linux);
        assert_eq!((t.decider_base.as_str(), t.decider_unit.as_str()), ("test.copy-decider", "test-copy-decider"));
        assert_eq!(t.decider_cert_status, "/var/lib/test.copy-decider-cert/status/status.json");
        assert!(t.shell_lines().contains("DECIDER_UNIT=test-copy-decider\n"));
        assert_eq!(t.shell_lines().lines().count(), 19, "tools/deploy/instance-names.sh reads 19 keys");
    }

    #[test]
    fn non_default_prefixes_must_match_the_pattern() {
        for bad in ["", "Test.copy", "../escape", "-x", "a b", "a..b", "a-", "1abc", "abcdefghijklmnopqrstuvwxyz"] {
            assert!(pattern_problem(bad).is_some(), "{bad:?} must be refused");
        }
        for good in ["custom.copy", "t1", "homelab-ci", "a.b-c"] {
            assert_eq!(pattern_problem(good), None, "{good}");
        }
    }
}
