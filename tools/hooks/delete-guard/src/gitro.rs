//! Read-only git for the dry runs (review findings H3 and H11).
//!
//! The guard never runs the `git` the command names (`./git`, a PATH entry).
//! It runs the system git at a fixed path that must belong to root and must
//! not be writable by others, with an empty environment and these settings,
//! passed through `GIT_CONFIG_COUNT` (the highest-priority configuration, so
//! the repository's and the user's configuration cannot override them):
//!
//! - no fsmonitor, hooks, pager, external diff, attributes file, untracked
//!   cache, SSH command, credential helper, protocol (no network), automatic
//!   gc or maintenance;
//! - `GIT_OPTIONAL_LOCKS=0` (no index refresh written), `GIT_NO_LAZY_FETCH=1`
//!   (a partial clone does not fetch missing objects), `GIT_TERMINAL_PROMPT=0`.
//!
//! Only commands that read are run: `rev-parse`, `ls-files`, `ls-tree`,
//! `diff-index --cached` (index against a tree; it never reads the working
//! tree, so no clean or smudge filter runs), `rev-list`, `config --get`,
//! `for-each-ref`, and `clean --dry-run` with the user's clean options (it
//! reads the index, ignore files and folder entries; reimplementing its rules
//! for nested repositories and `-d` would list differently). Changes in the
//! working tree are found by the guard hashing the files itself (see
//! `dryrun::git_changed`).

use crate::deadline;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Candidate system git binaries, in order.
#[cfg(target_os = "macos")]
const CANDIDATES: &[&str] = &["/usr/bin/git"];
#[cfg(not(target_os = "macos"))]
const CANDIDATES: &[&str] = &["/usr/bin/git", "/bin/git"];

const OVERRIDES: &[(&str, &str)] = &[
    ("core.fsmonitor", "false"),
    ("core.hooksPath", "/dev/null"),
    ("core.pager", "cat"),
    ("core.attributesFile", "/dev/null"),
    ("core.untrackedCache", "false"),
    ("core.sshCommand", "false"),
    ("core.askPass", "false"),
    ("core.quotePath", "false"),
    ("core.splitIndex", "false"),
    ("diff.external", ""),
    ("credential.helper", ""),
    ("protocol.allow", "never"),
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
    ("fetch.recurseSubmodules", "false"),
    ("submodule.recurse", "false"),
];

/// Environment variables of the guard's own process that change which
/// repository git uses. When the session's environment has one, the dry run
/// cannot know what the command's git does.
pub const REPO_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
];

/// Configuration variables of the session's environment that the real git
/// reads too: passed on to the dry run, with the guard's settings after
/// them (a later entry wins).
const PASSED_ENV: &[&str] = &["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG_NOSYSTEM"];

/// The system git, checked: owned by root, not writable by group or others.
pub fn binary() -> Result<PathBuf, String> {
    for c in CANDIDATES {
        let p = Path::new(c);
        if let Ok(m) = std::fs::metadata(p) {
            if m.uid() == 0 && m.mode() & 0o022 == 0 && m.is_file() {
                return Ok(p.to_path_buf());
            }
        }
    }
    Err(format!(
        "no system git owned by root at {}",
        CANDIDATES.join(" or ")
    ))
}

/// Why the guard's own environment makes the git dry run unreliable.
pub fn env_problem() -> Option<String> {
    REPO_ENV
        .iter()
        .find(|k| std::env::var_os(k).is_some())
        .map(|k| format!("the session's environment sets {k}, which changes the repository git uses"))
}

/// Run read-only git in `cwd` and return its standard output.
pub fn run(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let sub = args.first().copied().unwrap_or("");
    let allowed = matches!(
        sub,
        "rev-parse" | "ls-files" | "ls-tree" | "diff-index" | "rev-list" | "config" | "for-each-ref" | "clean" | "cat-file"
    );
    assert!(allowed, "gitro::run called with {sub}");
    if sub == "clean" {
        assert!(args.contains(&"--dry-run"), "git clean without --dry-run");
    }
    if sub == "config" {
        assert!(args.get(1) == Some(&"--get"), "git config without --get");
    }
    let bin = binary()?;
    let mut cmd = Command::new(&bin);
    cmd.env_clear()
        .current_dir(cwd)
        .arg("--no-pager")
        .args(args)
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_PAGER", "cat");
    for k in PASSED_ENV {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    let inherited: usize = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    for i in 0..inherited {
        let (Some(k), Some(v)) = (
            std::env::var_os(format!("GIT_CONFIG_KEY_{i}")),
            std::env::var_os(format!("GIT_CONFIG_VALUE_{i}")),
        ) else {
            return Err(format!("GIT_CONFIG_COUNT is {inherited} but GIT_CONFIG_KEY_{i} or GIT_CONFIG_VALUE_{i} is missing"));
        };
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), k)
            .env(format!("GIT_CONFIG_VALUE_{i}"), v);
    }
    cmd.env("GIT_CONFIG_COUNT", (inherited + OVERRIDES.len()).to_string());
    if let Some(h) = std::env::var_os("HOME") {
        // The user's global configuration holds core.excludesFile, which the
        // real `git clean` honours; every setting that runs a program is
        // overridden above.
        cmd.env("HOME", h);
    }
    for (j, (k, v)) in OVERRIDES.iter().enumerate() {
        let i = inherited + j;
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), k)
            .env(format!("GIT_CONFIG_VALUE_{i}"), v);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start {}: {e}", bin.display()))?;
    let mut out_pipe = child.stdout.take().expect("piped");
    let mut err_pipe = child.stderr.take().expect("piped");
    let out_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out_pipe.read_to_end(&mut b);
        b
    });
    let err_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err_pipe.read_to_end(&mut b);
        b
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if deadline::remaining().is_zero() => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("git {} did not finish in time", args.join(" ")));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(3)),
            Err(e) => return Err(format!("waiting for git: {e}")),
        }
    };
    let out = out_t.join().unwrap_or_default();
    let err = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).into_owned();
    if status.success() {
        Ok(out)
    } else {
        Err(format!(
            "git {} exited with status {:?}: {}",
            args.join(" "),
            status.code(),
            err.trim()
        ))
    }
}

/// `run` that also accepts exit status 1 with no output as "not found"
/// (`config --get`, `rev-parse --verify --quiet`).
pub fn run_optional(cwd: &Path, args: &[&str]) -> Result<Option<Vec<u8>>, String> {
    match run(cwd, args) {
        Ok(o) => Ok(Some(o)),
        Err(e) if e.contains("status Some(1):") => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().to_string()
}
