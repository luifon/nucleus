//! The operator's own Claude Code sessions in the repositories that have an
//! engineer and in the area agents' folders (ADR-042 §3.8.2, §4.4).
//!
//! Claude Code keeps each session's transcript under
//! `~/.claude/projects/<encoded working directory>/<session id>.jsonl`. The
//! nightly learner reads, besides this workspace's own directory, every
//! other project directory whose sessions ran in:
//!
//! - a checkout whose repository keys ([`super::repo_key::resolve`])
//!   resolve to an engineer ([`super::profiles::engineer_for_keys`]): its
//!   sessions belong to that engineer;
//! - an area agent's `workdir` (or a folder under it): its sessions belong
//!   to that area, unless the folder is a checkout of an engineer's
//!   repository (the engineer wins).
//!
//! A transcript's working directory is read from its own records (`cwd`),
//! never from the encoded directory name, which loses `/` versus `-`.
//! Sessions Nucleus started (a task worker, a chat session, a run-log
//! entry) are not the operator's and are skipped by the review
//! ([`super::evidence::nucleus_session`]).
//!
//! [`render`] turns the new part of a transcript into the text a review
//! reads: the operator's typed turns (the same filter as the evidence
//! check, [`super::evidence::typed_text`]), the assistant's text, and the
//! names of the tools it called. Tool results are left out: they are what
//! the session read, not what the operator said.

use super::profiles::{Profile, ProfileKind};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Largest transcript read.
pub const MAX_TRANSCRIPT_BYTES: u64 = 64 * 1024 * 1024;
/// Records read to find a transcript's working directory.
const CWD_SCAN_LINES: usize = 200;
/// Longest assistant text kept per message.
const MAX_ASSISTANT_CHARS: usize = 1_500;

/// One transcript of the operator's that belongs to a profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileTranscript {
    pub profile: String,
    pub session_id: String,
    pub path: PathBuf,
    pub cwd: PathBuf,
    pub size: u64,
    /// Unix seconds of the file's last change.
    pub modified: i64,
}

/// `~/.claude/projects`, or a test instance's own (ADR-049 package 2).
pub fn projects_root() -> Option<PathBuf> {
    if std::env::var_os("HOME").is_none() && !crate::instance::current().is_some_and(|c| c.test) {
        return None;
    }
    Some(crate::instance::claude_home_of_this_process().join("projects"))
}

/// The working directory a transcript names (its first record with `cwd`).
pub fn transcript_cwd(path: &Path) -> Option<PathBuf> {
    use std::io::BufRead;
    let f = std::fs::File::open(path).ok()?;
    for line in std::io::BufReader::new(f).lines().take(CWD_SCAN_LINES) {
        let Ok(line) = line else { return None };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        if let Some(c) = v["cwd"].as_str().filter(|c| c.starts_with('/')) {
            return Some(PathBuf::from(c));
        }
    }
    None
}

fn valid_session_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// What a working directory belongs to, cached per directory.
struct Resolver<'a> {
    profiles: &'a [Profile],
    areas: Vec<(String, PathBuf)>,
    cache: HashMap<PathBuf, Option<String>>,
}

impl<'a> Resolver<'a> {
    fn new(profiles: &'a [Profile]) -> Self {
        let areas = profiles
            .iter()
            .filter(|p| p.kind == ProfileKind::Area)
            .filter_map(|p| {
                let w = PathBuf::from(p.workdir.as_deref()?);
                Some((p.name.clone(), w.canonicalize().unwrap_or(w)))
            })
            .collect();
        Resolver { profiles, areas, cache: HashMap::new() }
    }

    async fn profile_of(&mut self, cwd: &Path) -> Option<String> {
        if let Some(hit) = self.cache.get(cwd) {
            return hit.clone();
        }
        let canon = cwd.canonicalize().ok();
        let mut found = None;
        if let Some(c) = &canon {
            // A checkout of an engineer's repository is the engineer's, even
            // under an area folder (review L7): an area folder such as `~`
            // must not take every repository's sessions.
            if let Ok(keys) = super::repo_key::resolve(c).await {
                found = super::profiles::engineer_for_keys(self.profiles, &keys).map(|p| p.name.clone());
            }
            if found.is_none() {
                // The longest area folder that contains the directory.
                found = self
                    .areas
                    .iter()
                    .filter(|(_, w)| c.starts_with(w))
                    .max_by_key(|(_, w)| w.as_os_str().len())
                    .map(|(n, _)| n.clone());
            }
        }
        self.cache.insert(cwd.to_path_buf(), found.clone());
        found
    }
}

/// Every transcript under `root` (one level of project directories, the
/// `.jsonl` files directly in each) whose working directory belongs to a
/// profile, except those in `own_dir` (this workspace's directory, which
/// the ADR-038 sweep reads). Symlinks are not followed. A working directory
/// that no longer exists belongs to nothing.
pub async fn discover(root: &Path, own_dir: Option<&Path>, profiles: &[Profile]) -> Vec<ProfileTranscript> {
    let own = own_dir.and_then(|d| d.canonicalize().ok());
    let mut resolver = Resolver::new(profiles);
    let mut out = Vec::new();
    let Ok(dirs) = std::fs::read_dir(root) else { return out };
    let mut dirs: Vec<PathBuf> =
        dirs.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
    dirs.sort();
    for d in dirs {
        if own.as_ref().is_some_and(|o| d.canonicalize().ok().as_ref() == Some(o)) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&d) else { continue };
        let mut files: Vec<(PathBuf, std::fs::Metadata)> = files
            .flatten()
            .filter_map(|e| {
                let m = std::fs::symlink_metadata(e.path()).ok()?;
                (m.is_file() && e.path().extension().is_some_and(|x| x == "jsonl")).then(|| (e.path(), m))
            })
            .collect();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (path, meta) in files {
            let Some(id) = path.file_stem().and_then(|s| s.to_str()).filter(|s| valid_session_id(s)).map(str::to_string) else {
                continue;
            };
            let Some(cwd) = transcript_cwd(&path) else { continue };
            let Some(profile) = resolver.profile_of(&cwd).await else { continue };
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            out.push(ProfileTranscript { profile, session_id: id, path, cwd, size: meta.len(), modified });
        }
    }
    out
}

/// The part of a transcript from line `from` on, as a review reads it, and
/// the number of lines the transcript has. At most `max_chars`: when the
/// part is longer, its newest text is kept.
pub fn render(transcript: &str, from: usize, max_chars: usize) -> (String, usize, usize) {
    let mut parts: Vec<String> = Vec::new();
    let mut lines = 0;
    let mut typed = 0;
    for (i, line) in transcript.lines().enumerate() {
        lines = i + 1;
        if i < from {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        match v["type"].as_str() {
            Some("user") => {
                if let Some(t) = super::evidence::typed_text(&v) {
                    typed += 1;
                    parts.push(format!("OPERATOR: {}", t.trim()));
                }
            }
            Some("assistant") if v["isSidechain"] != true => {
                if let Some(items) = v["message"]["content"].as_array() {
                    for b in items {
                        match b["type"].as_str() {
                            Some("text") => {
                                let t = b["text"].as_str().unwrap_or("").trim();
                                if !t.is_empty() {
                                    let t: String = t.chars().take(MAX_ASSISTANT_CHARS).collect();
                                    parts.push(format!("ASSISTANT: {t}"));
                                }
                            }
                            Some("tool_use") => parts.push(format!("[tool {}]", b["name"].as_str().unwrap_or("?"))),
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let mut text = parts.join("\n\n");
    let n = text.chars().count();
    if n > max_chars {
        text = format!("[… {} earlier characters left out]\n{}", n - max_chars, text.chars().skip(n - max_chars).collect::<String>());
    }
    (text, lines, typed)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn rec(v: serde_json::Value) -> String {
        format!("{v}\n")
    }

    #[test]
    fn the_render_keeps_typed_turns_and_assistant_text_only() {
        let t = [
            rec(serde_json::json!({"type":"user","cwd":"/x","message":{"content":"Please always use the `just` recipes here."}})),
            rec(serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":"Sure."},{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}})),
            rec(serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","content":"SECRET OUTPUT"}]}})),
            rec(serde_json::json!({"type":"user","isMeta":true,"message":{"content":"meta text"}})),
            rec(serde_json::json!({"type":"user","message":{"content":"No, that is wrong: never touch `vendor/`."}})),
        ]
        .concat();
        let (text, lines, typed) = render(&t, 0, 10_000);
        assert_eq!((lines, typed), (5, 2));
        assert!(text.contains("OPERATOR: Please always use") && text.contains("ASSISTANT: Sure.") && text.contains("[tool Bash]"));
        assert!(!text.contains("SECRET OUTPUT") && !text.contains("meta text"), "{text}");
        let (later, _, typed) = render(&t, 2, 10_000);
        assert_eq!(typed, 1);
        assert!(!later.contains("Please always") && later.contains("never touch"));
        let (short, _, _) = render(&t, 0, 40);
        assert!(short.starts_with("[…") && short.contains("vendor/"), "{short}");
    }

    #[tokio::test]
    async fn transcripts_are_matched_to_area_folders_and_this_workspace_is_skipped() {
        let d = tempfile::tempdir().unwrap();
        let area_dir = d.path().join("area-folder");
        std::fs::create_dir_all(area_dir.join("sub")).unwrap();
        let other = d.path().join("elsewhere");
        std::fs::create_dir_all(&other).unwrap();
        let root = d.path().join("projects");
        for (dir, id, cwd) in [
            ("p-area", "11111111-aaaa", area_dir.join("sub")),
            ("p-other", "22222222-bbbb", other.clone()),
            ("p-own", "33333333-cccc", area_dir.clone()),
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(
                root.join(dir).join(format!("{id}.jsonl")),
                rec(serde_json::json!({"type":"user","cwd": cwd, "message":{"content":"hello there"}})),
            )
            .unwrap();
        }
        let mut area = crate::agents::worklog::tests_support::engineer("garden");
        area.kind = ProfileKind::Area;
        area.engineer = None;
        area.workdir = Some(area_dir.to_string_lossy().into_owned());
        let found = discover(&root, Some(&root.join("p-own")), &[area.clone()]).await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].profile.as_str(), found[0].session_id.as_str()), ("garden", "11111111-aaaa"));
        // A checkout of an engineer's repository under the area folder is
        // the engineer's.
        let checkout = area_dir.join("widget");
        std::fs::create_dir_all(&checkout).unwrap();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git").arg("-C").arg(&checkout).args(args).output().unwrap().status.success());
        };
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "https://github.com/acme/widget.git"]);
        std::fs::create_dir_all(root.join("p-widget")).unwrap();
        std::fs::write(
            root.join("p-widget/44444444-dddd.jsonl"),
            rec(serde_json::json!({"type":"user","cwd": checkout, "message":{"content":"hello there"}})),
        )
        .unwrap();
        let eng = crate::agents::worklog::tests_support::engineer("widget");
        let found = discover(&root, Some(&root.join("p-own")), &[area, eng]).await;
        let w = found.iter().find(|t| t.session_id == "44444444-dddd").expect("found");
        assert_eq!(w.profile, "widget");
    }
}
