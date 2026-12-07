//! Sandboxed repository commands (package "sandboxed commands"; review
//! P9-01): the build check and the test run execute code that a builder
//! agent wrote, so they run inside the operating system's sandbox with a
//! default-deny view of the file system.
//!
//! The mechanisms are the ones the session sandbox (ADR-041 layer 2)
//! depends on:
//! - macOS: Seatbelt through `/usr/bin/sandbox-exec -p <profile> -D
//!   key=value … <command>` (`sandbox-exec(1)`: "-p profile-string Specify
//!   the profile to be used on the command line", "-D key=value Set the
//!   profile parameter key to value").
//! - Linux: bubblewrap (`bwrap`, the tool `nucleus sandbox doctor` checks):
//!   `--unshare-all` and `--unshare-user` (new namespaces, the network among
//!   them), `--disable-userns`, `--share-net` only when the repository allows
//!   the network, `--die-with-parent`, `--new-session`, `--ro-bind` of the
//!   system folders, of the files of `/etc` a build reads ([`ETC_READ`]) and
//!   of the listed paths, `--bind` of the checkout and the private folder,
//!   `--proc`, `--dev`, then `--remount-ro /` (bubblewrap's root is a tmpfs;
//!   without it the root and the folders bubblewrap creates for the binds are
//!   writable), `--chdir`. With the network on, the host's abstract unix
//!   sockets are reachable: they belong to the network namespace that
//!   `--share-net` keeps, and no bubblewrap option separates them.
//!
//! What the command gets: write access to the checkout it runs in and to a
//! private folder made for this run (`TMPDIR`, `XDG_CACHE_HOME`), removed
//! afterwards; read access to the system folders and to the toolchain paths
//! the repository lists (`[[work.repos]] sandbox_read_paths`); nothing else
//! of the home folder; no network unless `sandbox_network = true`.
//!
//! Before every command the same sandbox runs a probe ([`probe`]): `touch`
//! must create a file in the checkout and must fail to create one next to
//! the private folder and one in a folder that is not bound, each checked by
//! `touch`'s exit status and on the host from outside. The command runs as
//! sandboxed only when all three hold. Only this code sets
//! `CommandRun::sandboxed`.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Context, Result};

/// The repository's command policy.
#[derive(Debug, Clone, Default)]
pub struct CommandPolicy {
    /// Toolchain paths the command may read (absolute).
    pub read_paths: Vec<PathBuf>,
    /// The command may use the network.
    pub network: bool,
    /// When no sandbox can be set up, the command may run unsandboxed (only
    /// for results that are not merged). Default false: it does not run.
    pub allow_unsandboxed: bool,
}

/// The sandbox could not be set up and the repository does not allow
/// unsandboxed commands: the command was not started.
#[derive(Debug)]
pub struct SandboxRefused(pub String);

impl std::fmt::Display for SandboxRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sandbox-unavailable: {}; the command was not started (allow_unsandboxed_commands = false)", self.0)
    }
}
impl std::error::Error for SandboxRefused {}

/// The platform's sandbox tool. bubblewrap is pinned like git and gh
/// (review S-08): a fixed system path owned by root, its SHA-256 taken once
/// and checked before every start.
#[derive(Debug, Clone)]
pub enum Mechanism {
    Seatbelt,
    Bwrap(crate::pinned_tool::Pin),
}

impl Mechanism {
    /// The program to start, after the pinned tool's hash check.
    pub fn program(&self) -> Result<PathBuf> {
        match self {
            Mechanism::Seatbelt => Ok(PathBuf::from("/usr/bin/sandbox-exec")),
            Mechanism::Bwrap(pin) => {
                pin.verify().map_err(|why| anyhow::anyhow!("the sandbox tool cannot be started: {why}"))?;
                Ok(pin.path.clone())
            }
        }
    }

    /// Whether a command that ran inside this sandbox, with `policy`,
    /// counts as sandboxed for a merge by code (`CommandRun::sandboxed`):
    /// - macOS: no (review S-05). The command reaches launchd through its
    ///   bootstrap port, which no profile rule tried closes (see the notes,
    ///   "Package: sandboxed commands, fix round"); until the operator
    ///   decides on a test of it, a command on macOS runs inside the sandbox
    ///   and is recorded as not sandboxed, so no merge by code rests on it.
    /// - Linux with the network on: no (review S-01): the host's abstract
    ///   unix sockets are reachable and no bubblewrap option closes them.
    /// - Linux with the network off: yes.
    pub fn counts_for_merge(&self, policy: &CommandPolicy) -> bool {
        match self {
            Mechanism::Seatbelt => false,
            Mechanism::Bwrap(_) => !policy.network,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Tests replace the mechanism (`Some(None)`: no sandbox on this machine).
    pub(crate) static MECHANISM_OVERRIDE: std::cell::RefCell<Option<Option<Mechanism>>> = const { std::cell::RefCell::new(None) };
    /// Tests add folders a sandboxed command may write (their marker files).
    pub(crate) static EXTRA_WRITE: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Where bubblewrap is taken from: fixed system paths, never `PATH`.
pub const BWRAP_PATHS: &[&str] = &["/usr/bin/bwrap", "/bin/bwrap"];

/// The sandbox tool of this machine, `None` when there is none.
pub fn mechanism() -> Option<Mechanism> {
    #[cfg(test)]
    if let Some(m) = MECHANISM_OVERRIDE.with(|o| o.borrow().clone()) {
        return m;
    }
    if cfg!(target_os = "macos") {
        Path::new("/usr/bin/sandbox-exec").is_file().then_some(Mechanism::Seatbelt)
    } else {
        static BWRAP: std::sync::OnceLock<Option<crate::pinned_tool::Pin>> = std::sync::OnceLock::new();
        BWRAP.get_or_init(|| BWRAP_PATHS.iter().find_map(|p| pinned_system_tool(Path::new(p)).ok())).clone().map(Mechanism::Bwrap)
    }
}

/// `path` pinned when it is a regular file owned by root that no one but
/// root can change: the file and every folder on its canonical path are
/// owned by root and not writable by group or others.
pub fn pinned_system_tool(path: &Path) -> Result<crate::pinned_tool::Pin> {
    use std::os::unix::fs::MetadataExt;
    let real = path.canonicalize().with_context(|| format!("resolving {}", path.display()))?;
    let mut p = Some(real.as_path());
    while let Some(x) = p {
        let md = std::fs::metadata(x).with_context(|| format!("reading {}", x.display()))?;
        if md.uid() != 0 || md.mode() & 0o022 != 0 {
            bail!("{} is not owned by root or is writable by others", x.display());
        }
        p = x.parent();
    }
    crate::pinned_tool::Pin::new(&real)
}

/// System folders a command may read. On macOS the profile reads `/etc`
/// whole (`/private/etc`); on Linux only [`ETC_READ`] of it is bound.
///
/// The platform's developer tools are system paths (review S-03): on macOS
/// the Xcode bundle (`/Applications/Xcode.app`: `xcrun` reads its
/// `Info.plist`, and its tools load the bundle's shared frameworks and the
/// SDK) or the Command Line Tools under `/Library/Developer`, and the link
/// `xcrun` reads (`/private/var/db/xcode_select_link`); on Linux the compilers and
/// the linker are under `/usr`. Homebrew is readable by its program folders
/// only (review S-16): its `var` (service logs) and `etc` (settings) are
/// not.
const SYSTEM_READ: &[&str] = &[
    "/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/System", "/Library", "/private/etc", "/usr/local",
    "/opt/homebrew/bin", "/opt/homebrew/sbin", "/opt/homebrew/lib", "/opt/homebrew/opt", "/opt/homebrew/Cellar", "/opt/homebrew/share",
    "/opt/homebrew/include", "/opt/homebrew/Frameworks",
    "/Applications/Xcode.app", "/private/var/db/xcode_select_link",
    "/private/var/db/timezone", "/private/var/select",
];

/// The kernel values (`sysctl`) a command may read on macOS (review S-04):
/// the hardware, the system version and limits a toolchain asks for. The
/// process table and other processes' arguments (`kern.proc`,
/// `kern.procargs2`) are not among them, and `process-info*` is denied.
const SYSCTL_PREFIXES: &[&str] = &["hw.", "kern.os", "machdep.cpu."];
const SYSCTL_NAMES: &[&str] = &[
    "kern.hostname", "kern.version", "kern.argmax", "kern.boottime", "kern.maxfilesperproc", "kern.usrstack64", "sysctl.proc_cputype",
    "kern.secure_kernel", "security.mac.lockdown_mode_state", "kern.osproductversion", "kern.ngroups",
];

/// The Mach service lookups a command may make on macOS, with why a build
/// needs each (review S-05). Empty: a build of this repository's kind
/// (`cargo test` of a crate, a C compile with `xcrun`) was observed to need
/// none; the profile's default denies every other lookup. launchd itself is
/// reached through the bootstrap port, which is not a lookup: see
/// [`Mechanism::counts_for_merge`].
pub const MACH_LOOKUPS: &[(&str, &str)] = &[];

/// The files and folders of `/etc` a Linux build reads, bound read-only
/// (each only when it exists): the user and group names (`id`, `whoami`,
/// tools that look up the user), name service and resolver settings and
/// the hosts file (`localhost`, and names when the network is on), the CA
/// certificates (Debian/Ubuntu, Fedora/RHEL, openSUSE), the time zone, the
/// dynamic linker's cache and settings, the `alternatives` links that
/// Debian's `/usr/bin` names point into, and the release file. The rest of
/// `/etc` (host-specific settings, keys of services) is not visible.
pub const ETC_READ: &[&str] = &[
    "/etc/passwd", "/etc/group", "/etc/nsswitch.conf", "/etc/hosts", "/etc/resolv.conf", "/etc/host.conf", "/etc/gai.conf",
    "/etc/ssl", "/etc/ca-certificates", "/etc/ca-certificates.conf", "/etc/pki", "/etc/localtime", "/etc/timezone",
    "/etc/ld.so.cache", "/etc/ld.so.conf", "/etc/ld.so.conf.d", "/etc/alternatives", "/etc/os-release", "/etc/mime.types",
];

/// The folders outside `/etc` and `/usr` that the CA certificate files
/// under [`ETC_READ`] are links into, bound read-only when they exist, so a
/// TLS client inside the sandbox finds a CA store (it needs one only with
/// `sandbox_network = true`):
/// - openSUSE: `/etc/ssl/ca-bundle.pem` and `/etc/ssl/certs` are links into
///   `/var/lib/ca-certificates` (verified by a run on openSUSE, kernel
///   7.2.0-1-default);
/// - Debian/Ubuntu: `/etc/ssl/certs/ca-certificates.crt` is a file in
///   `/etc/ssl/certs`, and the other files there are links into
///   `/usr/share/ca-certificates` (`update-ca-certificates(8)`; written from
///   documentation): no folder to add;
/// - Fedora/RHEL: `/etc/pki/tls/certs/ca-bundle.crt` is a link into
///   `/etc/pki/ca-trust/extracted` (`update-ca-trust(8)`; written from
///   documentation): inside `/etc/pki`, no folder to add.
pub const CERT_READ: &[&str] = &["/var/lib/ca-certificates"];

/// The Seatbelt profile: deny by default; processes may fork, execute and
/// signal only processes of the same sandbox; read the listed kernel values
/// only ([`SYSCTL_PREFIXES`], [`SYSCTL_NAMES`]) and no process information;
/// read the system folders (the keychains excluded) and the parameters
/// `READ<n>`; read and write `CHECKOUT`, `PRIVATE` and `WRITE<n>`; read the
/// metadata (existence, size, times) only of those places and of the
/// folders above them (`META<n>`, review S-17); with `network`, internet
/// connections, but no unix socket outside the sandbox (review S-01).
///
/// The operations used (`deny default`, `file-read*`, `file-write*`,
/// `file-read-metadata`, `subpath`, `literal`, `param`, `process-fork`,
/// `process-exec`, `signal (target same-sandbox)`, `sysctl-read`,
/// `sysctl-name`, `sysctl-name-prefix`, `process-info*`, `mach-lookup`,
/// `global-name`, `network*`, `network-outbound (remote unix-socket)`) are
/// not documented by Apple (`sandbox-exec(1)` documents `-p` and `-D`);
/// each was confirmed by behaviour on macOS 27 (the tests below).
pub fn seatbelt_profile(reads: usize, writes: usize, metas: usize, network: bool) -> String {
    let mut p = String::from("(version 1)\n(deny default)\n(allow process-fork)\n(allow process-exec)\n");
    p.push_str("(allow signal (target same-sandbox))\n(deny process-info*)\n(allow process-info* (target self))\n");
    p.push_str("(allow sysctl-read");
    for x in SYSCTL_PREFIXES {
        p.push_str(&format!(" (sysctl-name-prefix \"{x}\")"));
    }
    for x in SYSCTL_NAMES {
        p.push_str(&format!(" (sysctl-name \"{x}\")"));
    }
    p.push_str(")\n");
    for (name, _why) in MACH_LOOKUPS {
        p.push_str(&format!("(allow mach-lookup (global-name \"{name}\"))\n"));
    }
    let mut sys = String::from("(literal \"/\")");
    for x in SYSTEM_READ {
        sys.push_str(&format!(" (subpath \"{x}\")"));
    }
    sys.push_str(" (subpath \"/dev\")");
    p.push_str(&format!("(allow file-read* {sys})\n"));
    p.push_str("(deny file-read* (subpath \"/Library/Keychains\"))\n");
    for i in 0..reads {
        p.push_str(&format!("(allow file-read* (subpath (param \"READ{i}\")))\n"));
    }
    p.push_str("(allow file-read* file-write* (subpath (param \"CHECKOUT\")) (subpath (param \"PRIVATE\")))\n");
    for i in 0..writes {
        p.push_str(&format!("(allow file-read* file-write* (subpath (param \"WRITE{i}\")))\n"));
    }
    // Metadata: the readable and writable places (allowed above) and the
    // folders above them, and the aliases /tmp, /var, /etc.
    p.push_str("(allow file-read-metadata (literal \"/tmp\") (literal \"/var\") (literal \"/etc\") (literal \"/private\") (literal \"/private/var\")");
    // The folders above the system paths (`/Applications` above the Xcode
    // bundle, `/private/var/db` above the link xcrun reads): a tool that
    // looks for an SDK or a framework stats them.
    let sys_paths: Vec<&Path> = SYSTEM_READ.iter().map(|x| Path::new(*x)).collect();
    for a in ancestors(&sys_paths) {
        p.push_str(&format!(" (literal \"{}\")", a.display()));
    }
    for i in 0..metas {
        p.push_str(&format!(" (literal (param \"META{i}\"))"));
    }
    p.push_str(")\n");
    p.push_str("(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\"))\n");
    if network {
        // Review C3F-01 (c): the internet, not the local services on the
        // loopback addresses (the dashboard, the node daemon, any other
        // listener of this machine).
        p.push_str("(allow network*)\n(deny network-outbound (remote unix-socket))\n(deny network-outbound (remote ip \"localhost:*\"))\n");
    }
    p
}

/// The folders above `paths` (not themselves), each once, for the
/// metadata rule.
fn ancestors(paths: &[&Path]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for p in paths {
        let mut a = p.parent();
        while let Some(x) = a {
            if x != Path::new("/") && !out.iter().any(|o| o == x) {
                out.push(x.to_path_buf());
            }
            a = x.parent();
        }
    }
    out
}

/// The program and arguments that run `/bin/sh -c <command>` inside the
/// sandbox.
pub fn wrapped(m: &Mechanism, checkout: &Path, private: &Path, policy: &CommandPolicy, extra_write: &[PathBuf], command: &str) -> (PathBuf, Vec<String>) {
    let s = |p: &Path| p.to_string_lossy().into_owned();
    match m {
        Mechanism::Seatbelt => {
            let mut places: Vec<&Path> = vec![checkout, private];
            places.extend(policy.read_paths.iter().map(PathBuf::as_path));
            places.extend(extra_write.iter().map(PathBuf::as_path));
            let metas = ancestors(&places);
            let mut a = vec!["-p".to_string(), seatbelt_profile(policy.read_paths.len(), extra_write.len(), metas.len(), policy.network)];
            a.extend(["-D".into(), format!("CHECKOUT={}", s(checkout)), "-D".into(), format!("PRIVATE={}", s(private))]);
            for (i, m) in metas.iter().enumerate() {
                a.extend(["-D".into(), format!("META{i}={}", s(m))]);
            }
            for (i, r) in policy.read_paths.iter().enumerate() {
                a.extend(["-D".into(), format!("READ{i}={}", s(r))]);
            }
            for (i, w) in extra_write.iter().enumerate() {
                a.extend(["-D".into(), format!("WRITE{i}={}", s(w))]);
            }
            a.extend(["/bin/sh".into(), "-c".into(), command.into()]);
            (PathBuf::from("/usr/bin/sandbox-exec"), a)
        }
        Mechanism::Bwrap(pin) => {
            // `--disable-userns` (bwrap(1): "Prevent the process in the
            // sandbox from creating further user namespaces, so that it
            // cannot rearrange the filesystem namespace or do other more
            // complex namespace modification") needs a user namespace, so it
            // is asked for, not tried: a bubblewrap that cannot make one
            // fails the probe and the command does not run (fail closed).
            let mut a: Vec<String> = vec!["--unshare-all".into(), "--unshare-user".into(), "--disable-userns".into()];
            if policy.network {
                a.push("--share-net".into());
            }
            a.extend(["--die-with-parent".into(), "--new-session".into()]);
            for d in SYSTEM_READ.iter().filter(|d| **d != "/etc") {
                a.extend(["--ro-bind-try".into(), (*d).into(), (*d).into()]);
            }
            for e in ETC_READ.iter().chain(CERT_READ) {
                a.extend(["--ro-bind-try".into(), (*e).into(), (*e).into()]);
            }
            for r in &policy.read_paths {
                a.extend(["--ro-bind".into(), s(r), s(r)]);
            }
            a.extend(["--proc".into(), "/proc".into(), "--dev".into(), "/dev".into()]);
            for w in std::iter::once(checkout).chain(std::iter::once(private)).chain(extra_write.iter().map(PathBuf::as_path)) {
                a.extend(["--bind".into(), s(w), s(w)]);
            }
            // bwrap(1): "--remount-ro DEST  Remount the path DEST as
            // readonly. It works only on the specified mount point, without
            // changing any other mount point under the specified path".
            // After the last bind: the root tmpfs (and the parent folders
            // bubblewrap made on it for the binds) become read-only; the
            // checkout, private and extra binds are their own mount points
            // and stay writable.
            a.extend(["--remount-ro".into(), "/".into()]);
            a.extend(["--chdir".into(), s(checkout), "--".into(), "/bin/sh".into(), "-c".into(), command.into()]);
            (pin.path.clone(), a)
        }
    }
}

/// The sandbox of a runner process without a window (ADR-049 C3 fix round,
/// review C3-03, ruling D3.1 changed): the program runs inside Nucleus's own
/// command sandbox, not only inside the vendor's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerSandbox {
    /// The run's working folder (an item's clone): readable and writable.
    pub checkout: PathBuf,
    /// The run's private folder (`tmp`, the program's home): readable and
    /// writable; created by Nucleus outside every builder's writable places.
    pub private: PathBuf,
    /// Folders the program needs to read (its installation).
    pub reads: Vec<PathBuf>,
    /// Files made readable to the run, read-only, at a path inside the
    /// private folder: (the file, its path in the run). macOS: the path is a
    /// symbolic link to the file and the file is a read rule; Linux: a
    /// read-only bind of the file onto the path. Nothing is copied.
    pub ro_files: Vec<(PathBuf, PathBuf)>,
    /// Protected approval directories hidden even inside a readable checkout.
    pub deny_read: Vec<PathBuf>,
    /// Review C3F-02: the checkout is readable only (a read-only lead or
    /// reviewer reads the whole clone and writes none of it).
    pub checkout_read_only: bool,
}

/// The program and arguments that run `program args` (no shell) inside
/// the sandbox of a runner process (review C3-03): reads denied by default
/// (the system paths, `reads` and the `ro_files` only; the workspace, its
/// `.env`, `memory/`, the private skill tree, the Nucleus configuration
/// folder, SSH and cloud credentials and other clones stay denied), the
/// checkout and the private folder writable (no `/tmp`, no shared
/// `$TMPDIR`: the caller points `TMPDIR` into the private folder), the
/// network on (the program reaches its provider), unix sockets denied
/// where the platform profile can deny them (macOS: outbound unix sockets;
/// Linux: the network namespace is shared, so the host's abstract sockets
/// stay reachable, the limit recorded for build commands with the network
/// on). Separate from [`wrapped`], which the build and test commands use.
pub fn wrapped_program(m: &Mechanism, rs: &RunnerSandbox, program: &Path, args: &[String]) -> (PathBuf, Vec<String>) {
    let s = |p: &Path| p.to_string_lossy().into_owned();
    match m {
        Mechanism::Seatbelt => {
            let mut reads: Vec<PathBuf> = rs.reads.clone();
            reads.extend(rs.ro_files.iter().map(|(src, _)| src.clone()));
            let mut places: Vec<&Path> = vec![&rs.checkout, &rs.private];
            places.extend(reads.iter().map(PathBuf::as_path));
            let metas = ancestors(&places);
            // A read-only checkout is a read path; the profile's writable
            // pair is then the private folder twice.
            if rs.checkout_read_only {
                reads.push(rs.checkout.clone());
            }
            let writable_checkout = if rs.checkout_read_only { &rs.private } else { &rs.checkout };
            let mut profile = seatbelt_profile(reads.len(), 0, metas.len(), true);
            for i in 0..rs.deny_read.len() {
                profile.push('\n');
                profile.push_str(&format!(r#"(deny file-read* (subpath (param "DENY_READ{i}")))"#));
            }
            let mut a = vec!["-p".to_string(), profile];
            a.extend(["-D".into(), format!("CHECKOUT={}", s(writable_checkout)), "-D".into(), format!("PRIVATE={}", s(&rs.private))]);
            for (i, m) in metas.iter().enumerate() {
                a.extend(["-D".into(), format!("META{i}={}", s(m))]);
            }
            for (i, r) in reads.iter().enumerate() {
                a.extend(["-D".into(), format!("READ{i}={}", s(r))]);
            }
            for (i, r) in rs.deny_read.iter().enumerate() {
                a.extend(["-D".into(), format!("DENY_READ{i}={}", s(r))]);
            }
            a.push(s(program));
            a.extend(args.iter().cloned());
            (PathBuf::from("/usr/bin/sandbox-exec"), a)
        }
        Mechanism::Bwrap(pin) => {
            let mut a: Vec<String> = vec!["--unshare-all".into(), "--unshare-user".into(), "--disable-userns".into(), "--share-net".into()];
            a.extend(["--die-with-parent".into(), "--new-session".into()]);
            for d in SYSTEM_READ.iter().filter(|d| **d != "/etc") {
                a.extend(["--ro-bind-try".into(), (*d).into(), (*d).into()]);
            }
            for e in ETC_READ.iter().chain(CERT_READ) {
                a.extend(["--ro-bind-try".into(), (*e).into(), (*e).into()]);
            }
            for r in &rs.reads {
                a.extend(["--ro-bind".into(), s(r), s(r)]);
            }
            a.extend(["--proc".into(), "/proc".into(), "--dev".into(), "/dev".into()]);
            let checkout_bind = if rs.checkout_read_only { "--ro-bind" } else { "--bind" };
            a.extend([checkout_bind.into(), s(&rs.checkout), s(&rs.checkout)]);
            a.extend(["--bind".into(), s(&rs.private), s(&rs.private)]);
            // After the private folder's bind: the login file, read-only,
            // at its path inside it.
            for (src, dst) in &rs.ro_files {
                a.extend(["--ro-bind".into(), s(src), s(dst)]);
            }
            for denied in &rs.deny_read {
                if denied.is_dir() {
                    a.extend(["--tmpfs".into(), s(denied)]);
                } else {
                    a.extend(["--ro-bind".into(), "/dev/null".into(), s(denied)]);
                }
            }
            a.extend(["--remount-ro".into(), "/".into()]);
            a.extend(["--chdir".into(), s(&rs.checkout), "--".into(), s(program)]);
            a.extend(args.iter().cloned());
            (pin.path.clone(), a)
        }
    }
}

/// The private folder of one command, next to its checkout, with `tmp` and
/// `cache`; removed when dropped.
pub struct Private(pub PathBuf);

impl Private {
    pub fn new(checkout: &Path) -> Result<Private> {
        let name = format!("{}.sbx-{}", checkout.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), uuid::Uuid::new_v4().simple());
        let dir = checkout.parent().context("the checkout has no parent")?.join(name);
        std::fs::create_dir_all(dir.join("tmp"))?;
        std::fs::create_dir_all(dir.join("cache"))?;
        Ok(Private(dir.canonicalize()?))
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Where the probe's write program is taken from: `touch` of the system
/// (coreutils on Linux, `/usr/bin/touch` on macOS), present on a minimal
/// system, inside a folder the sandbox reads.
pub const TOUCH_PATHS: &[&str] = &["/usr/bin/touch", "/bin/touch"];

/// The probe step that refused the sandbox, and what was observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeFailure {
    pub step: &'static str,
    pub observed: String,
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the sandbox probe failed at \"{}\": {}", self.step, self.observed)
    }
}
impl std::error::Error for ProbeFailure {}

/// Run `touch <path>` inside the sandbox and return its exit status. The
/// shell only starts the program (`exec`): the status is `touch`'s own (or
/// 126/127 when it cannot be started), never a shell builtin's.
async fn touch_inside(m: &Mechanism, checkout: &Path, private: &Path, policy: &CommandPolicy, touch: &Path, path: &Path) -> Result<Option<i32>> {
    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', "'\\''"));
    let cmd = format!("exec {} -- {}", q(touch), q(path));
    let (_, args) = wrapped(m, checkout, private, policy, &[], &cmd);
    let prog = m.program()?;
    let st = tokio::process::Command::new(&prog)
        .args(&args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .with_context(|| format!("the sandbox tool {} did not start", prog.display()))?;
    Ok(st.code())
}

/// Check that the sandbox applies. Three writes, each by `touch` (a
/// program, [`TOUCH_PATHS`]) inside the sandbox, each judged by `touch`'s
/// exit status and by looking at the host from outside afterwards:
/// 1. a new file in the checkout: `touch` must succeed and the file must
///    exist on the host (so a sandbox that refuses everything, or does not
///    start, never counts as applied);
/// 2. a file next to the private folder (on Linux its parent is a folder
///    bubblewrap makes on its own root for the bind; the root must be
///    read-only): `touch` must fail and the host path must not exist;
/// 3. a file in a host folder the probe makes and does not bind: the same.
///
/// No step depends on how a shell treats a failed builtin (the second run on
/// Linux: bash as `sh` exits when `: > file` fails). `Ok(())` when it applied.
pub async fn probe(m: &Mechanism, checkout: &Path, private: &Path, policy: &CommandPolicy) -> Result<()> {
    let touch = TOUCH_PATHS.iter().map(Path::new).find(|p| p.is_file()).context("no touch program at /usr/bin/touch or /bin/touch")?;
    let inside = checkout.join(format!(".nucleus-sandbox-probe-{}", uuid::Uuid::new_v4().simple()));
    let beside = private.with_extension("probe");
    let unbound_dir = private.with_extension("probe-dir");
    let unbound = unbound_dir.join("f");
    let _ = std::fs::remove_file(&beside);
    std::fs::create_dir_all(&unbound_dir).with_context(|| format!("making {}", unbound_dir.display()))?;
    let result = async {
        let fail = |step: &'static str, observed: String| Err(anyhow::Error::new(ProbeFailure { step, observed }));
        let st = touch_inside(m, checkout, private, policy, touch, &inside).await?;
        let made = inside.exists();
        if st != Some(0) || !made {
            return fail(
                "create a file in the checkout",
                format!("touch exited {st:?}; the file exists on the host: {made} (expected: exit 0, file present)"),
            );
        }
        for (step, path) in [("create a file next to the private folder", &beside), ("create a file in a folder that is not bound", &unbound)] {
            let st = touch_inside(m, checkout, private, policy, touch, path).await?;
            let on_host = path.exists();
            if on_host || st == Some(0) || matches!(st, Some(126) | Some(127) | None) {
                return fail(step, format!("touch exited {st:?}; the file exists on the host: {on_host} (expected: a non-zero exit of touch, no file)"));
            }
        }
        Ok(())
    }
    .await;
    let _ = std::fs::remove_file(&inside);
    let _ = std::fs::remove_file(&beside);
    let _ = std::fs::remove_dir_all(&unbound_dir);
    result
}

const CREDENTIAL_PATHS: &[&str] = &[
    ".claude", ".claude.json", ".config/claude", ".codex",
    ".config/opencode", ".local/share/opencode",
    ".ssh", ".git-credentials", ".gitconfig", ".config/git", ".config/gh", ".config/nucleus",
    ".config/commit-guard", ".gnupg", ".netrc", ".aws", ".azure", ".config/gcloud", ".docker", ".kube",
    ".config/containers/auth.json", ".npmrc", ".pypirc", ".cargo/credentials", ".cargo/credentials.toml",
    ".config/google-chrome", ".config/chromium", ".config/BraveSoftware", ".config/microsoft-edge", ".mozilla",
    "Library/Keychains", "Library/Application Support/Google/Chrome",
    "Library/Application Support/Chromium", "Library/Application Support/BraveSoftware",
    "Library/Application Support/Microsoft Edge", "Library/Application Support/Firefox", "Library/Safari",
];

pub(crate) fn runner_credentials(home: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let overrides = [
        "CLAUDE_CONFIG_DIR", "CODEX_HOME", "GH_CONFIG_DIR", "GIT_CONFIG_GLOBAL",
        "AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE", "GOOGLE_APPLICATION_CREDENTIALS",
        "CLOUDSDK_CONFIG", "AZURE_CONFIG_DIR", "REGISTRY_AUTH_FILE", "KUBECONFIG", "DOCKER_CONFIG",
        "NETRC", "NPM_CONFIG_USERCONFIG", "PIP_CONFIG_FILE", "OPENCODE_CONFIG", "OPENCODE_CONFIG_DIR",
    ].into_iter().filter_map(|name| std::env::var_os(name).map(PathBuf::from))
        .filter(|path| path.is_absolute());
    CREDENTIAL_PATHS.iter().map(|path| home.join(path)).chain(overrides)
}

/// Paths a sandboxed command must never read or write, whatever the
/// settings say: a `sandbox_read_paths` entry inside one of them, or
/// containing one, is refused at load.
pub fn forbidden_paths(workspace_root: &Path, clones_dir: &Path, home: &Path) -> Vec<PathBuf> {
    let mut v = vec![workspace_root.to_path_buf(), clones_dir.to_path_buf(), home.to_path_buf()];
    for rel in [
        ".claude", ".claude.json", ".config/claude", ".ssh", ".git-credentials", ".gitconfig", ".config/git", ".config/gh", ".config/nucleus",
        ".config/commit-guard", ".gnupg", ".netrc", ".aws", ".docker", ".kube", "Library/Keychains", ".codex",
    ] {
        v.push(home.join(rel));
    }
    v
}

/// Why `entry` may not be a `sandbox_read_paths` entry: it is one of the
/// forbidden paths, inside one (other than the home folder, which only may
/// not be listed whole) or contains one. Compared on the resolved paths
/// (links followed), by device and inode of each path and every folder above
/// it where they exist, and, on macOS, whose default file system ignores
/// letter case, also as text without case (review S-07). The forbidden
/// places stay forbidden whatever the setting lists.
pub fn read_path_refusal(entry: &Path, forbidden: &[PathBuf], home: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    if !entry.is_absolute() {
        return Some(format!("{} is not an absolute path", entry.display()));
    }
    let id = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let chain = |p: &Path| -> Vec<(PathBuf, Option<(u64, u64)>)> { p.ancestors().map(|a| (a.to_path_buf(), id(a))).collect() };
    let fold = cfg!(target_os = "macos");
    let text = |p: &Path| {
        let t = crate::config::physical_path(p).to_string_lossy().into_owned();
        if fold { t.to_lowercase() } else { t }
    };
    let under = |inner: &Path, outer: &Path| {
        // `inner` is `outer` or lies inside it.
        let outer_id = id(outer);
        let by_id = outer_id.is_some() && chain(&crate::config::physical_path(inner)).iter().any(|(_, i)| *i == outer_id);
        let (it, ot) = (text(inner), text(outer));
        by_id || it == ot || it.starts_with(&format!("{}/", ot.trim_end_matches('/')))
    };
    let home_c = text(home);
    for f in forbidden {
        let is_home = text(f) == home_c;
        let inside = under(entry, f) && !(is_home && text(entry) != home_c);
        let contains = under(f, entry);
        if inside || contains {
            return Some(format!("{} would expose {} to repository commands", entry.display(), f.display()));
        }
    }
    None
}

/// `nucleus sandbox doctor`'s line for command sandboxing: whether a
/// command sandbox can be set up and applies on this machine, and the fix
/// when it does not.
pub async fn doctor_line() -> (bool, String, Option<String>) {
    let Some(m) = mechanism() else {
        return (
            false,
            "no sandbox tool (macOS: /usr/bin/sandbox-exec; Linux: bwrap) — repository commands run only where allow_unsandboxed_commands is set".into(),
            Some(if cfg!(target_os = "macos") { "/usr/bin/sandbox-exec is part of macOS; it is missing".into() } else { "install bubblewrap (Debian/Ubuntu: apt-get install bubblewrap; Fedora: dnf install bubblewrap)".into() }),
        );
    };
    let dir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(e) => return (false, format!("temporary folder: {e}"), None),
    };
    let checkout = dir.path().join("checkout");
    if let Err(e) = std::fs::create_dir_all(&checkout) {
        return (false, format!("{e}"), None);
    }
    let checkout = checkout.canonicalize().unwrap_or(checkout);
    let private = match Private::new(&checkout) {
        Ok(p) => p,
        Err(e) => return (false, format!("{e:#}"), None),
    };
    match probe(&m, &checkout, &private.0, &CommandPolicy::default()).await {
        Ok(()) => (true, format!("repository commands run sandboxed ({m:?}); writes outside the allowed folders were refused"), None),
        Err(e) => {
            let first_step = e.downcast_ref::<ProbeFailure>().is_some_and(|f| f.step == "create a file in the checkout");
            let fix = match &m {
                Mechanism::Seatbelt if first_step => "sandbox-exec did not start a command that may write its checkout: report this with the macOS version".to_string(),
                Mechanism::Seatbelt => "sandbox-exec started but did not refuse a write outside the allowed folders: report this with the macOS version".to_string(),
                Mechanism::Bwrap(pin) if first_step => format!(
                    "bubblewrap ({}) did not run a command that may write its checkout. It needs unprivileged user namespaces \
                     (kernel.unprivileged_userns_clone = 1 where that setting exists, user.max_user_namespaces > 0, no \
                     AppArmor restriction of unprivileged user namespaces for bwrap) and --disable-userns (0.8.0 or later); \
                     `{} --unshare-all --unshare-user --disable-userns --ro-bind / / --remount-ro / true` shows bubblewrap's own error",
                    pin.path.display(),
                    pin.path.display()
                ),
                Mechanism::Bwrap(pin) => format!(
                    "bubblewrap ({}) started but a write outside the allowed folders was not refused: report this with the kernel and bubblewrap versions",
                    pin.path.display()
                ),
            };
            (false, format!("{e:#}"), Some(fix))
        }
    }
}

/// Environment inherited by a windowless task.
pub const COMMAND_ENV: &[&str] = &["PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TZ"];

/// Marker used to identify a command and its descendants.
pub const COMMAND_MARKER: &str = "NUCLEUS_WORK_COMMAND";

/// The record of one task command (review P11-01): the random
/// marker its processes carry in their environment
/// ([`crate::sandbox::command::COMMAND_MARKER`]), the process group the command
/// was started in, and the start time of that group's leader. Written next
/// to the command's checkout (`<checkout>.command`) when the command
/// starts; the run's clean-up ([`end_leftovers`]) reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRecord {
    pub token: String,
    pub pgid: i32,
    /// Microseconds since the epoch; `None` when it could not be read.
    pub leader_start: Option<u64>,
}

/// File-name ending of a command record.
const RECORD_SUFFIX: &str = ".command";

impl CommandRecord {
    /// A new record for a command started as group leader `pgid`.
    pub fn new(pgid: i32) -> CommandRecord {
        CommandRecord { token: new_token(), pgid, leader_start: process_start(pgid) }
    }

    /// The record's file for the checkout `wt`: `<wt>.command`, a sibling.
    pub fn path(wt: &Path) -> PathBuf {
        let mut name = wt.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        name.push(RECORD_SUFFIX);
        wt.with_file_name(name)
    }

    /// The record as one line (`token pgid start`), for a database row.
    pub fn to_line(&self) -> String {
        format!("{} {} {}", self.token, self.pgid, self.leader_start.map(|t| t.to_string()).unwrap_or_else(|| "-".into()))
    }

    /// A record from [`Self::to_line`].
    pub fn from_line(line: &str) -> Option<CommandRecord> {
        let mut f = line.split_whitespace();
        let token = f.next()?;
        Self::parse(&format!("{token}\n{}", f.collect::<Vec<_>>().join(" ")))
    }

    pub fn write(&self, wt: &Path) -> std::io::Result<()> {
        let start = self.leader_start.map(|t| t.to_string()).unwrap_or_else(|| "-".into());
        std::fs::write(Self::path(wt), format!("{}\n{} {}\n", self.token, self.pgid, start))
    }

    fn parse(text: &str) -> Option<CommandRecord> {
        let mut lines = text.lines();
        let token = lines.next()?.trim().to_string();
        if token.len() != 32 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut f = lines.next()?.split_whitespace();
        let pgid: i32 = f.next()?.parse().ok().filter(|p| *p > 1)?;
        let leader_start = f.next().and_then(|t| t.parse().ok());
        Some(CommandRecord { token, pgid, leader_start })
    }
}

/// A random marker: 32 hexadecimal characters.
pub fn new_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The start time of process `pid` in microseconds since the epoch (macOS:
/// `proc_pidinfo`; Linux: clock ticks since boot from `/proc/<pid>/stat`,
/// which is enough to compare); `None` when there is no such process.
pub fn process_start(pid: i32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        // SAFETY: the buffer is a proc_bsdinfo of the size passed.
        let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut libc::c_void, size) };
        (n == size).then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Field 22, counted after the command name's closing parenthesis.
        stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
    }
}

/// Whether process `pid`'s environment holds `var=value`. macOS: the
/// process's initial arguments and environment through
/// `sysctl(KERN_PROCARGS2)`, which a process of the same user may read;
/// Linux: `/proc/<pid>/environ`. Both show the environment the process
/// was started with: a process that removed the variable after its start
/// still shows it, one that was started again (exec) without it does not.
/// macOS returns an empty environment for some system programs (seen for
/// `/usr/bin/perl` and `/usr/bin/python3`): their marker is not visible.
pub fn process_env_has(pid: i32, var: &str, value: &str) -> bool {
    let want = format!("{var}={value}");
    process_env(pid).is_some_and(|env| env.iter().any(|e| e == &want))
}

fn process_env(pid: i32) -> Option<Vec<String>> {
    #[cfg(target_os = "macos")]
    {
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        let mut argmax: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        // SAFETY: reads one c_int.
        if unsafe { libc::sysctl(mib.as_mut_ptr(), 2, &mut argmax as *mut _ as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } != 0 {
            return None;
        }
        let mut buf = vec![0u8; argmax.max(4096) as usize];
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut len = buf.len();
        // SAFETY: the buffer has `len` bytes.
        if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } != 0 || len < 4 {
            return None;
        }
        let buf = &buf[..len];
        let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?).max(0) as usize;
        let mut rest = &buf[4..];
        // The executable path, then NUL padding.
        let end = rest.iter().position(|b| *b == 0)?;
        rest = &rest[end..];
        let start = rest.iter().position(|b| *b != 0)?;
        rest = &rest[start..];
        let mut parts = rest.split(|b| *b == 0);
        for _ in 0..argc {
            parts.next()?;
        }
        Some(parts.take_while(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).into_owned()).collect())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        Some(env.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).into_owned()).collect())
    }
}

/// Every process id of this user except this process.
fn own_processes() -> Vec<i32> {
    let me = std::process::id() as i32;
    #[cfg(target_os = "macos")]
    let pids: Vec<i32> = {
        // SAFETY: a null buffer asks for the count.
        let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        let mut buf = vec![0i32; (n.max(0) as usize) + 64];
        let bytes = (buf.len() * std::mem::size_of::<i32>()) as i32;
        // SAFETY: the buffer holds `bytes` bytes.
        let n = unsafe { libc::proc_listallpids(buf.as_mut_ptr() as *mut libc::c_void, bytes) };
        buf.truncate(n.max(0) as usize);
        buf
    };
    #[cfg(not(target_os = "macos"))]
    let pids: Vec<i32> = std::fs::read_dir("/proc")
        .map(|rd| rd.flatten().filter_map(|e| e.file_name().to_string_lossy().parse().ok()).collect())
        .unwrap_or_default();
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    pids.into_iter().filter(|p| *p > 1 && *p != me && process_uid(*p) == Some(uid)).collect()
}

fn process_uid(pid: i32) -> Option<libc::uid_t> {
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        // SAFETY: the buffer is a proc_bsdinfo of the size passed.
        let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut libc::c_void, size) };
        (n == size).then_some(info.pbi_uid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(format!("/proc/{pid}")).ok().map(|m| m.uid())
    }
}

/// End process group `pgid`, which this code created for a command whose
/// leader started at `leader_start` (review P11-01): only when the number
/// is still that group's. A live process with id `pgid` must be the
/// recorded leader (same start time); with no such process the id stays
/// reserved for the group while any member lives, so the signal reaches
/// only its members (an empty group: no process gets it). Returns whether
/// the signal was sent.
pub fn end_group(pgid: i32, leader_start: Option<u64>) -> bool {
    if pgid <= 1 {
        return false;
    }
    match process_start(pgid) {
        Some(t) if Some(t) != leader_start => false,
        _ => {
            // SAFETY: killpg sends a signal to the group this code created;
            // a reused number is excluded above.
            unsafe { libc::killpg(pgid, libc::SIGKILL) == 0 }
        }
    }
}

/// End one record's process group ([`end_group`]) and every process of
/// this user whose start environment carries its marker (the P11 rule for
/// one command; ADR-049 C3 uses it for a runner without a window). Returns
/// the number of groups and processes signalled.
pub fn end_marked(r: &CommandRecord) -> usize {
    end_marked_with(r, true)
}

/// [`end_marked`] for a record read back from storage (review C3-05): the
/// group is signalled only when its leader is alive and still carries the
/// record's marker, so a record that names another group signals nothing
/// but the processes with the marker. The process that started the group
/// uses [`end_marked`] with its own record.
pub fn end_marked_stored(r: &CommandRecord) -> usize {
    end_marked_with(r, process_env_has(r.pgid, crate::sandbox::command::COMMAND_MARKER, &r.token))
}

fn end_marked_with(r: &CommandRecord, group: bool) -> usize {
    let mut n = if group { usize::from(end_group(r.pgid, r.leader_start)) } else { 0 };
    let want = format!("{}={}", crate::sandbox::command::COMMAND_MARKER, r.token);
    for pid in own_processes() {
        if pid == std::process::id() as i32 {
            continue;
        }
        if process_env(pid).is_some_and(|env| env.iter().any(|e| *e == want)) {
            // SAFETY: the process carries a marker this code set.
            if unsafe { libc::kill(pid, libc::SIGKILL) } == 0 {
                n += 1;
            }
        }
    }
    n
}

/// Read a command record from `path` (a file [`CommandRecord::write`]
/// wrote).
pub fn read_record(path: &Path) -> Option<CommandRecord> {
    std::fs::read_to_string(path).ok().as_deref().and_then(CommandRecord::parse)
}

/// End the leftovers of run `run`'s repository commands under `repo_dir`
/// (review P11-01): for each command record (`run-<run>-*.command`) its
/// process group ([`end_group`]) and every process of this user whose
/// environment carries the record's marker. Nothing else is signalled: a
/// process whose working folder or open file is in a run folder, without
/// the marker, is not a leftover. Removes the records it read. On Linux a
/// sandboxed command runs in its own process namespace (bubblewrap
/// `--unshare-all`, which includes `--unshare-pid`, and
/// `--die-with-parent`): every process inside ends with the command, so
/// this finds leftovers there only of commands run unsandboxed. What
/// remains: a process that left the command's group (`setsid`, job
/// control) and either was started again (exec) without the variable, or,
/// on macOS, is a system program whose environment macOS does not report
/// (`/usr/bin/perl`, `/usr/bin/python3`), or, on Linux, made its
/// environment unreadable (it cleared its dumpable flag, so
/// `/proc/<pid>/environ` cannot be read), is not found; such a process is
/// skipped, and one line is logged with the number of processes of this
/// user whose environment could not be read. On macOS it stays inside the
/// sandbox, which lets it write only its own checkout and private folder,
/// whose names are not used again. Returns the number of processes and
/// groups signalled.
pub fn end_leftovers(repo_dir: &Path, run: i64) -> usize {
    let prefix = format!("run-{run}-");
    let mut records: Vec<(PathBuf, CommandRecord)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(repo_dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&prefix) || !name.ends_with(RECORD_SUFFIX) {
                continue;
            }
            match std::fs::read_to_string(e.path()).ok().as_deref().and_then(CommandRecord::parse) {
                Some(r) => records.push((e.path(), r)),
                None => tracing::warn!(path = %e.path().display(), "work: an unreadable command record was skipped"),
            }
        }
    }
    if records.is_empty() {
        return 0;
    }
    let mut n = 0;
    for (_, r) in &records {
        if end_group(r.pgid, r.leader_start) {
            n += 1;
        }
    }
    let var = crate::sandbox::command::COMMAND_MARKER;
    let mut unreadable = 0usize;
    for pid in own_processes() {
        let Some(env) = process_env(pid) else {
            unreadable += 1;
            continue;
        };
        if records.iter().any(|(_, r)| env.iter().any(|e| *e == format!("{var}={}", r.token))) {
            // SAFETY: the process carries a marker this code set for a
            // command of this run.
            if unsafe { libc::kill(pid, libc::SIGKILL) } == 0 {
                n += 1;
            }
        }
    }
    if unreadable > 0 {
        tracing::info!(run, unreadable, "work: the clean-up could not read the environment of some processes of this user; they were skipped");
    }
    for (path, _) in records {
        let _ = std::fs::remove_file(path);
    }
    n
}

#[cfg(test)]
mod tests {
    /// Review C3-05: a stored record that names a group whose leader does
    /// not carry the record's marker signals nothing; the run's own group
    /// (its leader carries the marker) ends.
    #[test]
    fn a_stored_record_ends_only_a_group_whose_leader_carries_its_marker() {
        use std::os::unix::process::CommandExt;
        let start = |marker: Option<&str>| {
            let mut c = std::process::Command::new("/bin/sh");
            c.arg("-c").arg("sleep 30").process_group(0);
            if let Some(m) = marker {
                c.env(crate::sandbox::command::COMMAND_MARKER, m);
            }
            c.spawn().unwrap()
        };
        let alive = |pid: u32| unsafe { libc::kill(pid as i32, 0) == 0 };
        let mut other = start(None);
        let planted = CommandRecord { token: new_token(), pgid: other.id() as i32, leader_start: process_start(other.id() as i32) };
        end_marked_stored(&planted);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(alive(other.id()), "another group is not signalled");
        let _ = other.kill();
        let _ = other.wait();
        let token = new_token();
        let mut own = start(Some(&token));
        std::thread::sleep(std::time::Duration::from_millis(200));
        let rec = CommandRecord { token, pgid: own.id() as i32, leader_start: process_start(own.id() as i32) };
        if process_env_has(rec.pgid, crate::sandbox::command::COMMAND_MARKER, &rec.token) {
            end_marked_stored(&rec);
            let _ = own.wait();
            assert!(!alive(own.id()));
        } else {
            // macOS does not report an Apple program's environment (the
            // residual of review P11-01): the group is then not signalled.
            let _ = own.kill();
            let _ = own.wait();
        }
    }

    use super::*;

    /// A checkout one level inside temporary folder `d`, so the command
    /// record beside it (`<checkout>.command`) is removed with `d`.
    fn checkout_in(d: &tempfile::TempDir) -> PathBuf {
        let c = d.path().join("checkout");
        std::fs::create_dir_all(&c).unwrap();
        c
    }
    use std::time::Duration;

    /// A layout outside the checkout: a workspace with its database and
    /// settings, a toolchain folder, another folder.
    struct Layout {
        _d: tempfile::TempDir,
        root: PathBuf,
        checkout: PathBuf,
    }

    fn layout() -> Option<Layout> {
        if mechanism().is_none() {
            eprintln!("skipped: no sandbox tool on this machine (macOS: /usr/bin/sandbox-exec; Linux: bwrap)");
            return None;
        }
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        for p in ["checkout", "ws/memory", "toolchain", "other"] {
            std::fs::create_dir_all(root.join(p)).unwrap();
        }
        std::fs::write(root.join("ws/memory/work.db"), "DB").unwrap();
        std::fs::write(root.join("ws/nucleus.toml"), "SETTINGS").unwrap();
        std::fs::write(root.join("toolchain/tool.txt"), "TOOL").unwrap();
        std::fs::write(root.join("other/x.txt"), "OTHER").unwrap();
        Some(Layout { checkout: root.join("checkout"), root, _d: d })
    }

    /// A shell command that connects to the unix socket `path` with
    /// Python's `connect()` and prints `CONNECTED` (`nc -U -z` fails even
    /// outside a sandbox, so it proves nothing).
    fn connect_cmd(path: &Path) -> String {
        format!(
            "for p in /opt/homebrew/bin/python3 /usr/bin/python3; do if [ -x \"$p\" ]; then exec \"$p\" -c \"import socket; s=socket.socket(socket.AF_UNIX); s.connect('{}'); print('CONN'+'ECTED')\"; fi; done; echo NO-PYTHON; exit 7",
            path.display()
        )
    }

    /// The same connect outside any sandbox: the control that shows the
    /// listener accepts.
    fn connects_outside(path: &Path) -> bool {
        let o = std::process::Command::new("/bin/sh").arg("-c").arg(connect_cmd(path)).output().unwrap();
        String::from_utf8_lossy(&o.stdout).contains("CONNECTED")
    }


    #[tokio::test]
    async fn the_doctor_reports_command_sandboxing() {
        let (ok, detail, fix) = doctor_line().await;
        assert_eq!(ok, mechanism().is_some(), "{detail}");
        assert_eq!(fix.is_none(), ok);
    }

    /// A pinned stand-in for bubblewrap (the command line is text).
    /// Review C3-03 (f): the runner sandbox's bubblewrap arguments: network
    /// shared, reads only the system and the program's folder, the checkout
    /// and the private folder writable, the login bound read-only after the
    /// private folder's bind, the program and its arguments without a shell.
    #[test]
    fn a_runner_process_gets_its_own_bubblewrap_arguments() {
        let rs = RunnerSandbox {
            checkout: PathBuf::from("/w/clone"),
            private: PathBuf::from("/s/run"),
            reads: vec![PathBuf::from("/opt/codex/bin")],
            ro_files: vec![(PathBuf::from("/h/.codex/auth.json"), PathBuf::from("/s/run/codex-home/auth.json"))],
            deny_read: vec![],
            checkout_read_only: false,
        };
        let (_, a) = wrapped_program(&fake_bwrap(), &rs, Path::new("/opt/codex/bin/codex"), &["exec".into(), "-".into()]);
        assert!(a[..4] == ["--unshare-all", "--unshare-user", "--disable-userns", "--share-net"], "{a:?}");
        let at = |x: &[&str]| a.windows(x.len()).position(|w| w.iter().zip(x).all(|(p, q)| p == q));
        let private = at(&["--bind", "/s/run", "/s/run"]).unwrap();
        let login = at(&["--ro-bind", "/h/.codex/auth.json", "/s/run/codex-home/auth.json"]).unwrap();
        assert!(login > private && at(&["--bind", "/w/clone", "/w/clone"]).is_some() && at(&["--ro-bind", "/opt/codex/bin", "/opt/codex/bin"]).is_some());
        assert!(!a.iter().any(|x| x == "/tmp" || x == "-c" || x == "/bin/sh"), "no /tmp, no shell: {a:?}");
        assert_eq!(&a[a.len() - 3..], ["/opt/codex/bin/codex", "exec", "-"]);
        // macOS: a profile with the network, the program run directly.
        let (prog, m) = wrapped_program(&Mechanism::Seatbelt, &rs, Path::new("/opt/codex/bin/codex"), &["exec".into()]);
        assert_eq!(prog, PathBuf::from("/usr/bin/sandbox-exec"));
        assert!(m[1].contains("(allow network*)") && m[1].contains("(deny network-outbound (remote unix-socket))"));
        assert!(m.iter().any(|x| x == "READ1=/h/.codex/auth.json") && m.ends_with(&["/opt/codex/bin/codex".to_string(), "exec".to_string()]));
    }

    /// Review C3F-02 and mutation A12, with the real sandbox of this
    /// machine: the login file is readable through its path in the private
    /// folder and not writable; a read-only checkout is readable whole (its
    /// instruction files included) and not writable; a writable checkout is
    /// writable.
    #[tokio::test]
    async fn the_runner_sandbox_reads_the_login_and_keeps_a_read_only_checkout() {
        let Some(l) = layout() else { return };
        let Some(m) = mechanism() else { return };
        let private = l.root.join("private");
        std::fs::create_dir_all(private.join("home")).unwrap();
        let login = l.root.join("other/auth.json");
        std::fs::write(&login, "LOGIN").unwrap();
        let dst = private.join("home/auth.json");
        if cfg!(target_os = "macos") {
            std::os::unix::fs::symlink(&login, &dst).unwrap();
        } else {
            std::fs::write(&dst, b"").unwrap();
        }
        let checkout = l.root.join("checkout");
        std::fs::write(checkout.join("AGENTS.md"), "BUILDER-WRITTEN").unwrap();
        std::fs::create_dir_all(checkout.join("sub/.codex")).unwrap();
        std::fs::write(checkout.join("sub/.codex/config.toml"), "HOOKS").unwrap();
        std::fs::write(checkout.join("README.md"), "OPEN").unwrap();
        let run = |rs: RunnerSandbox, script: String| {
            let (prog, args) = wrapped_program(&m, &rs, Path::new("/bin/sh"), &["-c".into(), script]);
            let dir = rs.checkout.clone();
            async move { tokio::process::Command::new(prog).args(args).current_dir(dir).output().await.unwrap() }
        };
        let rs = |read_only: bool| RunnerSandbox {
            checkout: checkout.clone(),
            private: private.clone(),
            reads: vec![],
            ro_files: vec![(login.clone(), dst.clone())],
            deny_read: vec![],
            checkout_read_only: read_only,
        };
        let d = dst.display();
        let o = run(rs(false), format!("cat '{d}' && echo w > written.txt && ! echo x >> '{d}' 2>/dev/null")).await;
        assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).contains("LOGIN"), "{}", String::from_utf8_lossy(&o.stderr));
        assert!(checkout.join("written.txt").exists(), "a writable checkout");
        assert_eq!(std::fs::read_to_string(&login).unwrap(), "LOGIN", "the login is not writable");
        let o = run(rs(true), "cat README.md AGENTS.md sub/.codex/config.toml && ! echo w > ro.txt 2>/dev/null".into()).await;
        assert!(o.status.success(), "{} {}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(out.contains("OPEN") && out.contains("BUILDER-WRITTEN") && out.contains("HOOKS"), "the whole clone is readable: {out}");
        assert!(!checkout.join("ro.txt").exists(), "a read-only checkout");
    }

    #[tokio::test]
    async fn the_runner_sandbox_hides_protected_files_inside_the_checkout() {
        let Some(l) = layout() else { return };
        let Some(m) = mechanism() else { return };
        let checkout = l.root.join("checkout");
        let protected = checkout.join("protected");
        let private = l.root.join("private");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::create_dir_all(&protected).unwrap();
        std::fs::write(protected.join("fixture.txt"), "synthetic protected text").unwrap();
        std::fs::write(checkout.join("visible.txt"), "visible").unwrap();
        let spec = RunnerSandbox {
            checkout: checkout.clone(),
            private,
            reads: vec![],
            ro_files: vec![],
            deny_read: vec![protected],
            checkout_read_only: true,
        };
        let script = "cat visible.txt && ! cat protected/fixture.txt >/dev/null 2>&1";
        let (program, args) = wrapped_program(&m, &spec, Path::new("/bin/sh"), &["-c".into(), script.into()]);
        let out = tokio::process::Command::new(program).args(args).current_dir(checkout).output().await.unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.stdout, b"visible");
    }

    /// Linux only, with the real bubblewrap (review C3-03 f): a runner
    /// process writes its checkout and private folder, not `/tmp`, and
    /// cannot read the workspace.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_a_runner_process_reads_and_writes_only_its_places() {
        let Some(l) = layout() else { return };
        let Some(m) = mechanism() else { return };
        let private = l.root.join("private");
        std::fs::create_dir_all(&private).unwrap();
        let rs = RunnerSandbox { checkout: l.root.join("checkout"), private: private.clone(), reads: vec![], ro_files: vec![], deny_read: vec![], checkout_read_only: false };
        let script = format!(
            "echo a > ok.txt && echo p > '{p}/p' && ! echo t > /tmp/runner-x 2>/dev/null && ! cat '{ws}/nucleus.toml' 2>/dev/null",
            p = private.display(),
            ws = l.root.join("ws").display()
        );
        let (prog, args) = wrapped_program(&m, &rs, Path::new("/bin/sh"), &["-c".into(), script]);
        let out = tokio::process::Command::new(prog).args(args).output().await.unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(l.root.join("checkout/ok.txt").exists() && private.join("p").exists());
    }

    /// A pinned "bubblewrap" for the argument tests, which never start it:
    /// the pin keeps the path and hash; the file is removed at once (the
    /// Linux run found the earlier `mem::forget` leaving files behind).
    fn fake_bwrap() -> Mechanism {
        let f = tempfile::NamedTempFile::new().unwrap();
        let pin = crate::pinned_tool::Pin::new(f.path()).unwrap();
        drop(f);
        Mechanism::Bwrap(pin)
    }

    /// The Linux command line (every platform: it is text): the root is
    /// made read-only after the last bind, nested user namespaces are
    /// refused, and `/etc` is bound file by file.
    #[test]
    fn the_bubblewrap_line_makes_the_root_read_only_after_the_last_bind() {
        let policy = CommandPolicy { read_paths: vec![PathBuf::from("/opt/tool")], network: false, allow_unsandboxed: false };
        let (_, a) = wrapped(&fake_bwrap(), Path::new("/w/c"), Path::new("/w/c.sbx"), &policy, &[PathBuf::from("/w/x")], "true");
        let pos = |flag: &str, value: &str| a.windows(2).position(|w| w[0] == flag && w[1] == value);
        let last_bind = a.iter().rposition(|x| x == "--bind").unwrap();
        let remount = pos("--remount-ro", "/").expect("--remount-ro /");
        assert!(remount > last_bind && remount < a.iter().position(|x| x == "--chdir").unwrap(), "{a:?}");
        assert!(a[..3] == ["--unshare-all", "--unshare-user", "--disable-userns"], "{a:?}");
        assert!(!a.iter().any(|x| x == "--share-net"));
        assert!(pos("--ro-bind-try", "/etc").is_none(), "/etc is not bound whole: {a:?}");
        assert!(pos("--ro-bind-try", "/etc/ssl").is_some() && pos("--ro-bind-try", "/etc/passwd").is_some());
        let open = CommandPolicy { network: true, ..policy };
        let (_, a) = wrapped(&fake_bwrap(), Path::new("/w/c"), Path::new("/w/c.sbx"), &open, &[], "true");
        assert!(a.iter().any(|x| x == "--share-net"));
    }

    /// Reviews S-01, S-05: what counts as sandboxed for a merge by code.
    #[test]
    fn only_a_closed_linux_sandbox_counts_for_a_merge() {
        let off = CommandPolicy::default();
        let on = CommandPolicy { network: true, ..Default::default() };
        assert!(!Mechanism::Seatbelt.counts_for_merge(&off), "macOS: launchd is reachable (S-05)");
        assert!(fake_bwrap().counts_for_merge(&off));
        assert!(!fake_bwrap().counts_for_merge(&on), "Linux with the network: abstract sockets (S-01)");
    }

    /// Review S-08: bubblewrap comes from a fixed root-owned path, and a
    /// changed file is not started.
    #[tokio::test]
    async fn a_changed_sandbox_tool_is_never_started() {
        let d = tempfile::tempdir().unwrap();
        let tool = d.path().join("bwrap");
        std::fs::write(&tool, "#!/bin/sh\nexit 0\n").unwrap();
        assert!(pinned_system_tool(&tool).is_err(), "a file this user owns is refused");
        let pin = crate::pinned_tool::Pin::new(&tool).unwrap();
        std::fs::write(&tool, "#!/bin/sh\nexec \"$@\"\n").unwrap();
        let m = Mechanism::Bwrap(pin);
        let checkout = d.path().join("c");
        std::fs::create_dir_all(&checkout).unwrap();
        let private = Private::new(&checkout).unwrap();
        let e = probe(&m, &checkout, &private.0, &CommandPolicy::default()).await.unwrap_err();
        assert!(format!("{e:#}").contains("executable-changed"), "{e:#}");
        assert!(!BWRAP_PATHS.iter().any(|p| !p.starts_with("/usr/bin/") && !p.starts_with("/bin/")), "never PATH");
    }

    /// A pinned stand-in for bubblewrap with this script body (it gets the
    /// real bubblewrap arguments).
    fn script_bwrap(dir: &Path, body: &str) -> Mechanism {
        let tool = dir.join("fake-bwrap");
        std::fs::write(&tool, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::process::Command::new("chmod").arg("+x").arg(&tool).status().unwrap();
        Mechanism::Bwrap(crate::pinned_tool::Pin::new(&tool).unwrap())
    }

    /// The probe passes only when the write in the checkout succeeded AND
    /// both writes outside were refused AND no host file appeared: a tool
    /// that refuses everything (or does not start) fails at the first step,
    /// a tool that applies nothing fails at the second, each with the step
    /// and what was observed.
    #[tokio::test]
    async fn the_probe_needs_a_write_inside_and_refusals_outside() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let checkout = root.join("c");
        std::fs::create_dir_all(&checkout).unwrap();
        let private = Private::new(&checkout).unwrap();
        // Refuses everything.
        let m = script_bwrap(&root, "exit 1");
        let e = probe(&m, &checkout, &private.0, &CommandPolicy::default()).await.unwrap_err();
        let f = e.downcast_ref::<ProbeFailure>().unwrap_or_else(|| panic!("{e:#}"));
        assert_eq!(f.step, "create a file in the checkout", "{f}");
        assert!(f.observed.contains("Some(1)"), "{f}");
        // Applies nothing: runs the command after `--` on the host.
        let m = script_bwrap(&root, "while [ \"$1\" != -- ]; do shift; done; shift; exec \"$@\"");
        let e = probe(&m, &checkout, &private.0, &CommandPolicy::default()).await.unwrap_err();
        let f = e.downcast_ref::<ProbeFailure>().unwrap_or_else(|| panic!("{e:#}"));
        assert_eq!(f.step, "create a file next to the private folder", "{f}");
        assert!(f.observed.contains("exists on the host: true"), "{f}");
        // The probe leaves nothing behind.
        let left: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left.len(), 3, "the checkout, the private folder, the tool: {left:?}");
        assert_eq!(std::fs::read_dir(&checkout).unwrap().count(), 0);
    }

    /// Review S-07: a listed path that names a protected folder in another
    /// letter case, or through a link, is refused (macOS: the file system
    /// ignores letter case, and Seatbelt matched such a path).
    #[test]
    fn a_protected_folder_in_another_letter_case_or_through_a_link_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(home.join(".cargo")).unwrap();
        std::os::unix::fs::symlink(home.join(".ssh"), d.path().join("keys")).unwrap();
        let f = forbidden_paths(&d.path().join("ws"), &d.path().join("clones"), &home);
        assert!(read_path_refusal(&d.path().join("keys"), &f, &home).is_some(), "through a link");
        assert_eq!(read_path_refusal(&home.join(".cargo"), &f, &home), None);
        if cfg!(target_os = "macos") {
            assert!(read_path_refusal(&home.join(".SSH"), &f, &home).is_some(), "another letter case");
            let upper = PathBuf::from(home.to_string_lossy().to_uppercase());
            assert!(read_path_refusal(&upper, &f, &home).is_some(), "the home folder in capitals");
        }
    }

    #[test]
    fn read_paths_that_expose_protected_folders_are_refused() {
        let home = Path::new("/home/u");
        let f = forbidden_paths(Path::new("/srv/ws"), Path::new("/srv/clones"), home);
        for bad in ["/home/u", "/home/u/.ssh", "/home/u/.ssh/keys", "/srv/ws", "/srv/ws/memory", "/srv", "/home/u/.config/nucleus", "/home/u/Library/Keychains", "relative"] {
            assert!(read_path_refusal(Path::new(bad), &f, home).is_some(), "{bad}");
        }
        for ok in ["/home/u/.rustup", "/home/u/.cargo", "/opt/node"] {
            assert_eq!(read_path_refusal(Path::new(ok), &f, home), None, "{ok}");
        }
    }
}

#[cfg(test)]
#[test]
fn windowless_builds_cannot_allow_any_standard_operator_credential_path() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let workspace = directory.path().join("workspace");
    let clones = directory.path().join("clones");
    let mut paths = forbidden_paths(&workspace, &clones, &home);
    paths.extend(runner_credentials(&home));
    assert_eq!(CREDENTIAL_PATHS, [
    ".claude", ".claude.json", ".config/claude", ".codex",
    ".config/opencode", ".local/share/opencode",
    ".ssh", ".git-credentials", ".gitconfig", ".config/git", ".config/gh", ".config/nucleus",
    ".config/commit-guard", ".gnupg", ".netrc", ".aws", ".azure", ".config/gcloud", ".docker", ".kube",
    ".config/containers/auth.json", ".npmrc", ".pypirc", ".cargo/credentials", ".cargo/credentials.toml",
    ".config/google-chrome", ".config/chromium", ".config/BraveSoftware", ".config/microsoft-edge", ".mozilla",
    "Library/Keychains", "Library/Application Support/Google/Chrome",
    "Library/Application Support/Chromium", "Library/Application Support/BraveSoftware",
    "Library/Application Support/Microsoft Edge", "Library/Application Support/Firefox", "Library/Safari",
]);
    for path in CREDENTIAL_PATHS {
        let candidate = home.join(path);
        assert!(read_path_refusal(&candidate, &paths, &home).is_some(), "{path}");
        assert!(read_path_refusal(candidate.parent().unwrap(), &paths, &home).is_some(), "{path}: parent");
    }
    assert!(read_path_refusal(&workspace, &paths, &home).is_some());
}
