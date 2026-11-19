//! What Nucleus publishes on GitHub for a run (ADR-036): the draft pull
//! request's title and body, the issue comment, and the secret scan every
//! published text and every pushed diff passes first.
//!
//! The pull request body is built from code-owned fields only: the issue
//! link, the branch, the changed files, the test command and its result,
//! and the footer. No model text and no raw test output go into it. The
//! issue comment is the code-owned `[work.texts] pr_comment` with the pull
//! request link; Nucleus publishes no model-written text.
//!
//! Before a push, the diff to be pushed and the pull request's title and
//! body go through [`SecretGuard`]; before the comment is posted, the
//! comment does. The production guard runs the repository's own
//! `tools/check-secrets.sh` from the Nucleus workspace root (`.env` values,
//! the `~/.config/commit-guard/denylist` denylist, personal-information patterns,
//! home paths, private skill names) and the credential shapes of
//! `secret_filter`. A hit, or a guard that cannot run, blocks the step:
//! the run moves to `blocked` with the finding categories, never the
//! matched values.

use super::store::Run;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The result of a secret scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Clean,
    /// Finding categories (for example `pii-email`, `env-value`); never the
    /// matched text.
    Hit(Vec<String>),
}

/// Scans text that is about to be published.
#[async_trait::async_trait]
pub trait SecretGuard: Send + Sync {
    async fn scan(&self, text: &str) -> Verdict;
}

/// `tools/check-secrets.sh` of the Nucleus workspace, plus the credential
/// shapes of [`crate::secret_filter::CredentialRules`].
pub struct ScriptGuard {
    pub workspace_root: PathBuf,
}

/// The category of one finding line of `check-secrets.sh` (`    - value:…`,
/// `    - denylist/skill:…`, `    - pii-email`); the matched text after
/// the colon is dropped.
fn category(line: &str) -> Option<String> {
    let run = line.trim_start().strip_prefix("- ")?.trim();
    let head = run.split(':').next().unwrap_or(run).trim();
    Some(match head {
        "value" => "env-value".to_string(),
        "denylist/skill" => "denylist-or-private-skill".to_string(),
        other if other.starts_with("pii-") => other.to_string(),
        _ => "other".to_string(),
    })
}

#[async_trait::async_trait]
impl SecretGuard for ScriptGuard {
    async fn scan(&self, text: &str) -> Verdict {
        let mut found: Vec<String> = crate::secret_filter::CredentialRules::from_workspace(&self.workspace_root)
            .redact(text)
            .hits
            .into_iter()
            .map(|k| format!("credential-{k}"))
            .collect();
        match run_script(&self.workspace_root, text).await {
            Ok(mut cats) => found.append(&mut cats),
            Err(e) => {
                tracing::warn!(err = %format!("{e:#}"), "work: the secret guard could not run");
                found.push("guard-unavailable".into());
            }
        }
        found.sort();
        found.dedup();
        if found.is_empty() {
            Verdict::Clean
        } else {
            Verdict::Hit(found)
        }
    }
}

/// Run the guard script with `text` on stdin. Exit 0: no findings; exit 2:
/// the categories it printed; anything else is an error.
async fn run_script(ws: &Path, text: &str) -> Result<Vec<String>> {
    use tokio::io::AsyncWriteExt;
    let script = ws.join("tools/check-secrets.sh");
    if !script.is_file() {
        anyhow::bail!("tools/check-secrets.sh is missing");
    }
    // The script starts no git (review P3-01): what it would read with git
    // is read here through the pinned, guarded git (`git::git`, which goes
    // through `tools::Pin::start` and its test-instance rule) and handed
    // to it; its PATH starts with a git that refuses, so neither the script
    // nor a program it runs (the commit-guard scanner) can start one.
    let inputs = super::git::secret_guard_inputs(ws).await?;
    struct Dir(std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let bin = Dir(std::env::temp_dir().join(format!("nucleus-guard-{}", uuid::Uuid::new_v4().simple())));
    std::fs::create_dir(&bin.0).context("creating a private bin directory")?;
    {
        use std::os::unix::fs::PermissionsExt;
        let stub = bin.0.join("git");
        std::fs::write(&stub, "#!/bin/sh\necho 'git is not started by the secret guard' >&2\nexit 1\n")?;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))?;
    }
    let path = format!("{}:{}", bin.0.display(), std::env::var("PATH").unwrap_or_default());
    let mut child = tokio::process::Command::new("bash")
        .arg(&script)
        .env("PATH", path)
        .env("NUCLEUS_GUARD_NO_GIT", "1")
        .env("NUCLEUS_GUARD_WORKSPACE_ROOT", &inputs.workspace_root)
        .env("NUCLEUS_GUARD_MAIN_CHECKOUT", &inputs.main_checkout)
        .env("NUCLEUS_GUARD_REPO_SKILLS", &inputs.repo_skills)
        .current_dir(ws)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting the secret guard")?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    let input = text.to_string();
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(input.as_bytes()).await;
        drop(stdin);
    });
    let out = tokio::time::timeout(Duration::from_secs(120), child.wait_with_output())
        .await
        .context("the secret guard did not finish within 120 s")??;
    let _ = writer.await;
    match out.status.code() {
        Some(0) => Ok(vec![]),
        Some(2) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let mut cats: Vec<String> = stderr.lines().filter_map(category).collect();
            if cats.is_empty() {
                cats.push("other".into());
            }
            Ok(cats)
        }
        code => anyhow::bail!("the secret guard exited with {code:?}"),
    }
}

/// Text on one line without control characters, `@` replaced by the
/// full-width `＠` (no mention), at most `max` characters.
pub fn plain_line(s: &str, max: usize) -> String {
    let one: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('@', "＠");
    super::clip(&one, max)
}

/// A file path as a Markdown code span: no backticks, no control
/// characters, at most 200 characters. Inside a code span GitHub renders
/// no mention, link, image or HTML.
fn code_span(path: &str) -> String {
    let p: String = path.chars().map(|c| if c.is_control() || c == '`' { '?' } else { c }).collect();
    format!("`{}`", super::clip(&p, 200))
}

/// Most changed files listed in the pull request body.
const MAX_FILES: usize = 100;

/// The draft pull request's title: `Nucleus #<run>: <issue title>`.
pub fn pr_title(run: &Run) -> String {
    format!("Nucleus #{}: {}", run.id, plain_line(run.rev_title.as_deref().unwrap_or(&run.title), 150))
}

/// Everything the pull request body is built from.
pub struct PrFacts<'a> {
    pub run: &'a Run,
    /// `Closes #12`, `Refs owner/name#12` or `Source: …`.
    pub link: String,
    pub branch: &'a str,
    pub files: &'a [String],
    pub test_command: Option<&'a str>,
}

/// The draft pull request's body, from code-owned fields only.
pub fn pr_body(f: &PrFacts<'_>) -> String {
    let mut files = String::new();
    for p in f.files.iter().take(MAX_FILES) {
        files.push_str(&format!("- {}\n", code_span(p)));
    }
    if f.files.len() > MAX_FILES {
        files.push_str(&format!("- and {} more\n", f.files.len() - MAX_FILES));
    }
    if f.files.is_empty() {
        files.push_str("- none\n");
    }
    let tests = match (f.run.tests_status.as_deref(), f.test_command) {
        (Some(s), Some(cmd)) if s != "not_run" => {
            format!("{} — {s} (run by Nucleus after the agent finished)", code_span(cmd))
        }
        _ => "not run (no test command is configured)".to_string(),
    };
    format!(
        "{link}\n\n**Branch:** {branch}\n\n**Changed files ({count}):**\n{files}\n**Tests:** {tests}\n\n---\n\
         Draft opened by the Nucleus issue pipeline (item #{n}). Review before merging; Nucleus never merges.\n\n\
         🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\n<!-- {marker}item-{n} -->",
        link = f.link,
        branch = code_span(f.branch),
        count = f.files.len(),
        n = f.run.id,
        marker = super::github::COMMENT_MARKER_PREFIX,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, script: &str) {
        let out = std::process::Command::new("sh").arg("-c").arg(script).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// A workspace with the real secret-check script, whose git repository
    /// is a partial clone that misses its HEAD tree, with a promisor remote
    /// whose upload-pack is a recorder (review P3-01's reproduction).
    fn promisor_workspace(root: &Path) -> (PathBuf, PathBuf) {
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("tools/deploy")).unwrap();
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        std::fs::copy(repo.join("tools/check-secrets.sh"), ws.join("tools/check-secrets.sh")).unwrap();
        std::fs::copy(repo.join("tools/deploy/instance-names.sh"), ws.join("tools/deploy/instance-names.sh")).unwrap();
        let marker = root.join("upload-pack-ran");
        std::fs::write(root.join("recorder"), format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display())).unwrap();
        sh(root, "chmod +x recorder && git init -q --bare other.git");
        sh(
            &ws,
            &format!(
                "git init -q && mkdir -p .claude/skills/s && echo one > .claude/skills/s/SKILL.md && git add . && git -c user.email=t@example.invalid -c user.name=T commit -q -m init \
                 && git config core.repositoryformatversion 1 && git config extensions.partialClone origin \
                 && git config remote.origin.url '{other}' && git config remote.origin.promisor true \
                 && git config remote.origin.uploadpack '{rec}' \
                 && t=$(git rev-parse 'HEAD^{{tree}}') && rm -f .git/objects/$(echo $t | cut -c1-2)/$(echo $t | cut -c3-)",
                other = root.join("other.git").display(),
                rec = root.join("recorder").display()
            ),
        );
        (ws, marker)
    }

    /// Review P3-01: the secret guard starts no git, so a repository whose
    /// git reads would fetch from a promisor remote never contacts it.
    #[tokio::test]
    async fn the_secret_guard_starts_no_git_and_triggers_no_fetch() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (ws, marker) = promisor_workspace(&root);
        let g = ScriptGuard { workspace_root: ws.clone() };
        assert_eq!(g.scan("plain text with nothing to find").await, Verdict::Clean);
        assert_eq!(g.scan("diff --git a/x b/x\n+++ b/x\n+hello\n").await, Verdict::Clean);
        assert!(!marker.exists(), "no git started by the script reached the promisor remote");
    }

    /// Every work git runs with automatic network activity off: a local read
    /// in a repository with a promisor remote and a missing object fails
    /// instead of fetching (review P3-01).
    #[tokio::test]
    async fn a_local_git_read_never_becomes_a_fetch() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (ws, marker) = promisor_workspace(&root);
        let out = crate::work::git::git(&ws, &["ls-tree", "-r", "HEAD"]).await.unwrap();
        assert!(!out.ok, "the missing tree is not fetched");
        assert!(!marker.exists(), "no transport was started");
    }

    /// The script run as the pipeline runs it (no-git mode) never starts the
    /// git on its PATH, for each kind of input.
    #[test]
    fn the_script_in_no_git_mode_never_starts_git() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (ws, _) = promisor_workspace(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let ran = root.join("git-ran");
        std::fs::write(bin.join("git"), format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n", ran.display())).unwrap();
        sh(&bin, "chmod +x git");
        for input in ["plain text", "diff --git a/x b/x\n+++ b/x\n+hello\n"] {
            let mut child = std::process::Command::new("bash")
                .arg(ws.join("tools/check-secrets.sh"))
                .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()))
                .env("NUCLEUS_GUARD_NO_GIT", "1")
                .env("NUCLEUS_GUARD_WORKSPACE_ROOT", &ws)
                .current_dir(&ws)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            use std::io::Write;
            child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
            let out = child.wait_with_output().unwrap();
            assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        }
        // The script's own git reads never happen. The commit-guard scanner it
        // runs asks for `git rev-parse --git-dir` and `git config`: those
        // reach this refusing program (the pipeline puts the same in front of
        // PATH), never a real git, and the scanner works without them.
        let calls = std::fs::read_to_string(&ran).unwrap_or_default();
        for own in ["show-toplevel", "git-common-dir", "ls-tree", "HEAD^{tree}", "diff --cached"] {
            assert!(!calls.contains(own), "the script started git for {own}: {calls}");
        }
        assert!(calls.lines().all(|l| l.contains("rev-parse --git-dir") || l.contains(" config ")), "{calls}");
    }

    #[test]
    fn guard_categories_drop_the_matched_text() {
        assert_eq!(category("    - value:s3cr3t-token").as_deref(), Some("env-value"));
        assert_eq!(category("    - denylist/skill:somename").as_deref(), Some("denylist-or-private-skill"));
        assert_eq!(category("    - pii-email").as_deref(), Some("pii-email"));
        assert_eq!(category("✖ possible personal information"), None);
    }

    #[test]
    fn pr_text_is_code_owned() {
        let mut run = crate::work::briefs::tests::test_run();
        run.rev_title = Some("Fix @someone's typo\nsecond line".into());
        run.impl_summary = Some("MODEL-SUMMARY".into());
        run.tests_status = Some("passed".into());
        run.tests_output = Some("RAW-TEST-OUTPUT".into());
        let title = pr_title(&run);
        assert_eq!(title, "Nucleus #1: Fix ＠someone's typo second line");
        let files = vec!["src/a.rs".to_string(), "we`ird\n.md".to_string()];
        let body = pr_body(&PrFacts { run: &run, link: "Closes #3".into(), branch: "nucleus/item-1-fix", files: &files, test_command: Some("cargo test") });
        assert!(body.starts_with("Closes #3\n"), "{body}");
        assert!(body.contains("- `src/a.rs`") && body.contains("- `we?ird?.md`"), "{body}");
        assert!(body.contains("`cargo test` — passed"), "{body}");
        assert!(body.contains("Generated with [Claude Code](https://claude.com/claude-code)"));
        assert!(!body.contains("MODEL-SUMMARY") && !body.contains("RAW-TEST-OUTPUT"), "{body}");
    }
}
