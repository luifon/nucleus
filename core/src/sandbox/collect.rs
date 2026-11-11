//! `nucleus sandbox collect`: read the sandbox violations of the operator's
//! sessions during the trial week (ADR-041 §3 stage 1) and propose
//! `allowWrite` additions.
//!
//! Where the violations are. On macOS Claude Code reads the Seatbelt denials
//! from the system log and appends them to the Bash tool result as
//!
//! ```text
//! <sandbox_violations>
//! touch(4242) deny(1) file-write-create /Users/u/sandbox-probe
//! </sandbox_violations>
//! ```
//!
//! (one line per denial, the text after `Sandbox:` in the log; network
//! denials from the sandbox proxy read `deny network-outbound host:port
//! (reason)`). The tool result is stored in the session transcript, so the
//! transcripts under `~/.claude/projects/` hold every violation. On Linux,
//! bubblewrap reports nothing; a denied write shows only as the command's
//! own `Read-only file system` error, which this module reads as a weaker
//! source (`Source::ErrorText`).
//!
//! The helper reads only; it changes no file. Its output is a report and a
//! `[sandbox.extra_write]` snippet for `nucleus.toml`.
//!
//! Data it keeps. Transcripts hold commands, file contents and secrets. The
//! helper parses only the lines that contain a violation marker, takes the
//! denied paths and hosts out of the tool result's text, and drops the rest
//! of the line at once. It keeps no command, no tool input and no output
//! text, and it writes nothing to disk. The report holds paths and hosts;
//! `--project` limits the read to one project's transcripts.

use super::{Sandbox, WriteProfile, expand_entry};
use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// A `file-write*` denial.
    Write,
    /// A `network*` denial (a host, or a Unix socket path).
    Network,
    /// Anything else the sandbox denied (reads, Mach lookups, …).
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    /// A line of a `<sandbox_violations>` block.
    Block,
    /// A `Read-only file system` error in the command's output (Linux).
    ErrorText,
}

#[derive(Debug, Clone, Serialize)]
pub struct Violation {
    pub kind: Kind,
    /// The operation (`file-write-create`, `network-outbound`, …); empty for
    /// error text.
    pub operation: String,
    /// The path or host the operation was denied on.
    pub target: String,
    pub source: Source,
    pub session: String,
    pub timestamp: Option<String>,
}

/// One line of a `<sandbox_violations>` block: kind, operation, target.
pub fn parse_block_line(line: &str) -> Option<(Kind, String, String)> {
    let line = line.trim();
    // Seatbelt: `proc(pid) deny(1) <operation> <target>`.
    let rest = if let Some(i) = line.find(" deny(") {
        let after = &line[i + " deny(".len()..];
        after.split_once(") ")?.1
    } else {
        // Sandbox proxy: `deny <operation> <target> (<reason>)`.
        line.strip_prefix("deny ")?
    };
    let (op, target) = rest.split_once(' ').unwrap_or((rest, ""));
    let mut target = target.trim().to_string();
    if !op.starts_with("file") {
        // `host:port (reason)` → `host:port`.
        if let Some(i) = target.find(" (") {
            target.truncate(i);
        }
    }
    let kind = if op.starts_with("file-write") {
        Kind::Write
    } else if op.starts_with("network") {
        Kind::Network
    } else {
        Kind::Other
    };
    Some((kind, op.to_string(), target))
}

/// The lines of every `<sandbox_violations>` block in a tool result.
pub fn block_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<sandbox_violations>") {
        let after = &rest[start + "<sandbox_violations>".len()..];
        let (body, next) = match after.find("</sandbox_violations>") {
            Some(end) => (&after[..end], &after[end + "</sandbox_violations>".len()..]),
            None => (after, ""),
        };
        out.extend(body.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from));
        rest = next;
    }
    out
}

/// Absolute paths named in `Read-only file system` errors: GNU tools
/// (`touch: cannot touch '/p': Read-only file system`, also with `‘’`
/// quotes), Python (`[Errno 30] Read-only file system: '/p'`), and the bare
/// `/p: Read-only file system`.
pub fn read_only_paths(text: &str) -> Vec<String> {
    const MARK: &str = "Read-only file system";
    let mut out = Vec::new();
    for line in text.lines().filter(|l| l.contains(MARK)) {
        let mut found = quoted_abs_paths(line);
        if found.is_empty() {
            if let Some(before) = line.split(MARK).next() {
                if let Some(tok) = before.trim_end().trim_end_matches(':').split_whitespace().last() {
                    if tok.starts_with('/') {
                        found.push(tok.to_string());
                    }
                }
            }
        }
        out.extend(found);
    }
    out
}

fn quoted_abs_paths(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (open, close) in [('\'', '\''), ('"', '"'), ('‘', '’'), ('`', '\'')] {
        let mut rest = line;
        while let Some(i) = rest.find(open) {
            let after = &rest[i + open.len_utf8()..];
            let Some(j) = after.find(close) else { break };
            let inner = &after[..j];
            if inner.starts_with('/') && !inner.contains('\n') {
                out.push(inner.to_string());
            }
            rest = &after[j + close.len_utf8()..];
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The text of a `tool_result` content (a string, or text blocks).
fn result_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(|i| i.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

pub struct Options {
    /// `~/.claude/projects` (`[usage] claude_projects_dir`).
    pub projects_dir: PathBuf,
    /// Lines older than this are skipped.
    pub since: chrono::DateTime<chrono::Utc>,
    /// Sessions not to read (the bots' sessions).
    pub exclude_sessions: HashSet<String>,
    /// Also read `Read-only file system` errors (the Linux source).
    pub error_text: bool,
    /// Read only the transcripts of this project folder name (Claude Code's
    /// encoded working folder, [`crate::claude_session::project_dir_name`]).
    pub project: Option<String>,
}

/// Every violation in the transcripts of `opts.projects_dir` changed since
/// `opts.since`.
pub fn collect(opts: &Options) -> Result<Vec<Violation>> {
    let mut out = Vec::new();
    let since_sys: std::time::SystemTime = opts.since.into();
    let dirs = match std::fs::read_dir(&opts.projects_dir) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e).with_context(|| format!("reading {}", opts.projects_dir.display())),
    };
    for project in dirs.flatten() {
        if opts.project.as_ref().is_some_and(|want| project.file_name().to_string_lossy() != want.as_str()) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(project.path()) else { continue };
        for f in files.flatten() {
            let p = f.path();
            if p.extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            let session = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            if opts.exclude_sessions.contains(&session) {
                continue;
            }
            let fresh = f.metadata().and_then(|m| m.modified()).map(|m| m >= since_sys).unwrap_or(false);
            if !fresh {
                continue;
            }
            scan_transcript(&p, &session, opts, &mut out)?;
        }
    }
    Ok(out)
}

/// The violations of one transcript.
pub fn scan_transcript(path: &Path, session: &str, opts: &Options, out: &mut Vec<Violation>) -> Result<()> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else { break };
        // Only lines that can hold a violation are parsed; every other line
        // (commands, file contents) is dropped unread.
        let has_block = line.contains("sandbox_violations");
        let has_ro = opts.error_text && line.contains("Read-only file system");
        if !(has_block || has_ro) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        let ts = v.get("timestamp").and_then(|t| t.as_str()).map(String::from);
        if let Some(t) = ts.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()) {
            if t < opts.since {
                continue;
            }
        }
        let Some(items) = v.pointer("/message/content").and_then(|c| c.as_array()) else { continue };
        for item in items {
            match item.get("type").and_then(|t| t.as_str()) {
                Some("tool_result") => {
                    let text = result_text(item.get("content").unwrap_or(&serde_json::Value::Null));
                    let push = |out: &mut Vec<Violation>, kind, operation: String, target: String, source| {
                        out.push(Violation {
                            kind,
                            operation,
                            target,
                            source,
                            session: session.to_string(),
                            timestamp: ts.clone(),
                        })
                    };
                    for l in block_lines(&text) {
                        if let Some((kind, op, target)) = parse_block_line(&l) {
                            push(out, kind, op, target, Source::Block);
                        }
                    }
                    if opts.error_text {
                        for p in read_only_paths(&text) {
                            push(out, Kind::Write, String::new(), p, Source::ErrorText);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Session ids of every Nucleus-spawned session, from the run logs
/// (`memory/logs/<agent>/runs.jsonl`, ADR-016).
pub fn bot_session_ids(workspace_root: &Path) -> HashSet<String> {
    let mut ids = HashSet::new();
    let Ok(agents) = std::fs::read_dir(workspace_root.join("memory/logs")) else { return ids };
    for a in agents.flatten() {
        let name = a.file_name().to_string_lossy().into_owned();
        ids.extend(crate::runlog::read(workspace_root, &name).into_iter().map(|r| r.session_id));
    }
    ids
}

/// A proposed `allowWrite` entry and the denied paths it covers.
#[derive(Debug, Clone, Serialize)]
pub struct Proposal {
    pub entry: String,
    pub count: usize,
    /// Up to five of the denied paths.
    pub examples: Vec<String>,
    /// True when every violation behind it came from error text only.
    pub error_text_only: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Report {
    pub profile: String,
    pub proposals: Vec<Proposal>,
    /// Write denials inside a `denyWrite` entry: expected, not proposed.
    pub denied_on_purpose: BTreeMap<String, usize>,
    /// Write denials already covered by the current list (sessions that
    /// started before the list changed), or inside a folder the sandbox
    /// protects on its own (`.git/hooks`, `.claude/` …).
    pub covered: BTreeMap<String, usize>,
    /// Non-write denials (network, Unix sockets, reads), for information.
    pub other: BTreeMap<String, usize>,
    /// The `[sandbox.extra_write]` line for the profile with the proposals
    /// added, `None` when there is nothing to add.
    pub toml: Option<String>,
}

/// Folders under the home folder that hold many unrelated tools' folders;
/// a proposal goes one level below them (two below `Library/Caches`, …).
fn anchor_depth(rel: &[String]) -> usize {
    let first = rel.first().map(String::as_str).unwrap_or("");
    let second = rel.get(1).map(String::as_str).unwrap_or("");
    match first {
        "Library" => match second {
            "Caches" | "Application Support" | "Preferences" | "Logs" | "Containers" | "Group Containers" => 3,
            _ => 2,
        },
        ".local" => if second == "bin" { 2 } else { 3 },
        ".config" | ".cache" | "Documents" | "Development" | "Desktop" | "Downloads" | "orca" => 2,
        _ => 1,
    }
}

/// Group the write violations into `allowWrite` proposals for `profile`.
pub fn propose(violations: &[Violation], sandbox: &Sandbox, profile: WriteProfile) -> Report {
    let mut report = Report { profile: profile.as_str().to_string(), ..Default::default() };
    let Some(paths) = &sandbox.paths else { return report };
    let home = &paths.home;
    let lists = sandbox.lists(profile);
    let allow: Vec<PathBuf> = lists.allow_write.iter().map(|e| expand_entry(e, home)).collect();
    let deny: Vec<PathBuf> = lists.deny_write.iter().map(|e| expand_entry(e, home)).collect();
    // macOS reports the real path (/private/var/… for /var/…, /private/tmp
    // for /tmp); the configured paths may use either form.
    let alt = |p: &Path| -> Option<PathBuf> {
        for (real, link) in [("/private/var", "/var"), ("/private/tmp", "/tmp"), ("/private/etc", "/etc")] {
            if let Ok(rest) = p.strip_prefix(real) {
                return Some(Path::new(link).join(rest));
            }
            if let Ok(rest) = p.strip_prefix(link) {
                return Some(Path::new(real).join(rest));
            }
        }
        None
    };
    let under = |p: &Path, roots: &[PathBuf]| {
        roots.iter().any(|r| p.starts_with(r) || alt(p).is_some_and(|a| a.starts_with(r)))
    };
    // Paths the sandbox denies whatever the lists say (Claude Code's
    // protected paths): no allowWrite entry can open them.
    let protected_by_claude = |p: &Path| {
        let comps: Vec<&str> = p.components().filter_map(|c| c.as_os_str().to_str()).collect();
        comps.contains(&".claude")
            || comps.windows(2).any(|w| w[0] == ".git" && matches!(w[1], "hooks" | "config"))
    };

    struct Acc {
        count: usize,
        examples: Vec<String>,
        block: bool,
    }
    let mut groups: BTreeMap<String, Acc> = BTreeMap::new();
    for v in violations {
        if v.kind != Kind::Write {
            let key = format!("{} {}", if v.operation.is_empty() { "?" } else { &v.operation }, v.target);
            *report.other.entry(key).or_default() += 1;
            continue;
        }
        if !v.target.starts_with('/') {
            continue;
        }
        let p = PathBuf::from(&v.target);
        // Use the form the home folder is written in.
        let p = match alt(&p) {
            Some(a) if !p.starts_with(home) && a.starts_with(home) => a,
            _ => p,
        };
        if under(&p, &deny) {
            *report.denied_on_purpose.entry(v.target.clone()).or_default() += 1;
            continue;
        }
        if under(&p, &allow) || protected_by_claude(&p) {
            *report.covered.entry(v.target.clone()).or_default() += 1;
            continue;
        }
        let dir = if p.is_dir() { p.clone() } else { p.parent().map(Path::to_path_buf).unwrap_or_else(|| p.clone()) };
        let entry = proposal_entry(&dir, home, &deny);
        let Some(entry) = entry else { continue };
        let acc = groups.entry(entry).or_insert(Acc { count: 0, examples: Vec::new(), block: false });
        acc.count += 1;
        acc.block |= v.source == Source::Block;
        if acc.examples.len() < 5 && !acc.examples.contains(&v.target) {
            acc.examples.push(v.target.clone());
        }
    }
    report.proposals = groups
        .into_iter()
        .map(|(entry, a)| Proposal { entry, count: a.count, examples: a.examples, error_text_only: !a.block })
        .collect();
    report.proposals.sort_by(|a, b| b.count.cmp(&a.count).then(a.entry.cmp(&b.entry)));
    if !report.proposals.is_empty() && profile != WriteProfile::NoBash {
        let mut list: Vec<String> = sandbox.config.extra_write.for_profile(profile).to_vec();
        for p in &report.proposals {
            if !list.contains(&p.entry) {
                list.push(p.entry.clone());
            }
        }
        let quoted: Vec<String> = list.iter().map(|e| format!("{e:?}")).collect();
        report.toml = Some(format!("[sandbox.extra_write]\n{} = [{}]\n", profile.as_str(), quoted.join(", ")));
    }
    report
}

/// The entry to propose for a denied write in folder `dir`: the folder one
/// level below the home folder (or below a folder of many tools, see
/// [`anchor_depth`]), written as `~/…`; outside the home folder, `dir`
/// itself. Falls back to `dir` when the broader folder would contain a
/// `denyWrite` entry, and gives nothing for the home folder or `/`.
fn proposal_entry(dir: &Path, home: &Path, deny: &[PathBuf]) -> Option<String> {
    let render = |p: &Path| -> String {
        match p.strip_prefix(home) {
            Ok(rel) if !rel.as_os_str().is_empty() => format!("~/{}", rel.to_string_lossy()),
            _ => p.to_string_lossy().into_owned(),
        }
    };
    let ok = |p: &Path| p != Path::new("/") && !home.starts_with(p);
    let broad = match dir.strip_prefix(home) {
        Ok(rel) => {
            let comps: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            if comps.is_empty() {
                return None;
            }
            let n = anchor_depth(&comps).min(comps.len());
            let mut a = home.to_path_buf();
            for c in &comps[..n] {
                a.push(c);
            }
            a
        }
        Err(_) => dir.to_path_buf(),
    };
    let covers_deny = |p: &Path| deny.iter().any(|d| d.starts_with(p));
    if ok(&broad) && !covers_deny(&broad) {
        return Some(render(&broad));
    }
    (ok(dir) && !covers_deny(dir)).then(|| render(dir))
}
