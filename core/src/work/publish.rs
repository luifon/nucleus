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
    /// Scan the text of a change whose files are `paths` (read through the
    /// guarded git from the change itself): the structural path rules of
    /// the guard apply to them as to the staged paths of a commit (review
    /// P5-02).
    async fn scan_change(&self, text: &str, paths: &[String]) -> Verdict {
        let _ = paths;
        self.scan(text).await
    }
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
        self.scan_change(text, &[]).await
    }

    async fn scan_change(&self, text: &str, paths: &[String]) -> Verdict {
        let mut found: Vec<String> = crate::secret_filter::CredentialRules::from_workspace(&self.workspace_root)
            .redact(text)
            .hits
            .into_iter()
            .map(|k| format!("credential-{k}"))
            .collect();
        match run_script(&self.workspace_root, text, paths).await {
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
async fn run_script(ws: &Path, text: &str, paths: &[String]) -> Result<Vec<String>> {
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
    let mut cmd = tokio::process::Command::new("bash");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("NUCLEUS_GUARD_") {
            cmd.env_remove(k);
        }
    }
    cmd.arg(&script)
        .env("PATH", path)
        .env("NUCLEUS_GUARD_NO_GIT", "1")
        .env("NUCLEUS_GUARD_WORKSPACE_ROOT", &inputs.workspace_root)
        .env("NUCLEUS_GUARD_MAIN_CHECKOUT", &inputs.main_checkout)
        .env("NUCLEUS_GUARD_REPO_SKILLS", &inputs.repo_skills)
        .env("NUCLEUS_GUARD_STAGED_PATHS", paths.join("\n"));
    for (k, v) in [("NUCLEUS_GUARD_GIT_DIR", &inputs.git_dir), ("NUCLEUS_GUARD_GUARD_ENABLED", &inputs.guard_enabled), ("NUCLEUS_GUARD_GUARD_ALLOW", &inputs.guard_allow)] {
        if let Some(v) = v {
            cmd.env(k, v);
        }
    }
    #[cfg(test)]
    GUARD_TEST_ENV.with(|e| {
        for (k, v) in e.borrow().iter() {
            cmd.env(k, v);
        }
    });
    let mut child = cmd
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

#[cfg(test)]
thread_local! {
    /// Extra environment for the script in tests (a synthetic denylist).
    static GUARD_TEST_ENV: std::cell::RefCell<Vec<(String, String)>> = const { std::cell::RefCell::new(Vec::new()) };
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

    /// A complete copy of the promisor workspace's repository: every object
    /// present, with the same recorder as its remote's upload-pack and a
    /// per-protocol allowance in its own configuration.
    fn complete_workspace(root: &Path) -> (PathBuf, PathBuf) {
        let ws = root.join("complete");
        std::fs::create_dir_all(ws.join("tools/deploy")).unwrap();
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        std::fs::copy(repo.join("tools/check-secrets.sh"), ws.join("tools/check-secrets.sh")).unwrap();
        std::fs::copy(repo.join("tools/deploy/instance-names.sh"), ws.join("tools/deploy/instance-names.sh")).unwrap();
        let marker = root.join("complete-upload-pack-ran");
        std::fs::write(root.join("recorder2"), format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display())).unwrap();
        sh(root, "chmod +x recorder2 && git init -q --bare other2.git");
        sh(
            &ws,
            &format!(
                "git init -q && mkdir -p .claude/skills/s && echo one > .claude/skills/s/SKILL.md && git add . && git -c user.email=t@example.invalid -c user.name=T commit -q -m init \
                 && git config remote.origin.url '{other}' && git config remote.origin.uploadpack '{rec}' && git config protocol.file.allow always",
                other = root.join("other2.git").display(),
                rec = root.join("recorder2").display()
            ),
        );
        (ws, marker)
    }

    /// Review P5-03: a partial workspace repository is refused with the
    /// named error before any read of its objects; nothing is fetched.
    #[tokio::test]
    async fn a_partial_workspace_is_refused_with_the_named_error() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (ws, marker) = promisor_workspace(&root);
        let e = crate::work::git::secret_guard_inputs(&ws).await.unwrap_err();
        assert!(e.downcast_ref::<crate::work::git::PartialRepository>().is_some(), "{e:#}");
        assert!(format!("{e:#}").contains("partial-or-shallow-repository"), "{e:#}");
        // The guard fails closed on it.
        let g = ScriptGuard { workspace_root: ws.clone() };
        assert_eq!(g.scan("plain text").await, Verdict::Hit(vec!["guard-unavailable".into()]));
        assert!(!marker.exists(), "no transport was started");
        // A shallow repository too.
        let shallow = root.join("shallow");
        std::fs::create_dir_all(&shallow).unwrap();
        sh(&shallow, "git init -q && git -c user.email=t@example.invalid -c user.name=T commit -q --allow-empty -m one && git rev-parse HEAD > .git/shallow");
        let e = crate::work::git::secret_guard_inputs(&shallow).await.unwrap_err();
        assert!(e.downcast_ref::<crate::work::git::PartialRepository>().is_some(), "{e:#}");
    }

    /// Review P5-03: a complete workspace repository is read (the committed
    /// skill names) and scanned without any transport started, although its
    /// own configuration allows the file protocol.
    #[tokio::test]
    async fn a_complete_workspace_reads_without_a_transport() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (ws, marker) = complete_workspace(&root);
        let inputs = crate::work::git::secret_guard_inputs(&ws).await.unwrap();
        assert_eq!(inputs.repo_skills, "s");
        let g = ScriptGuard { workspace_root: ws.clone() };
        assert_eq!(g.scan("plain text with nothing to find").await, Verdict::Clean);
        assert!(!marker.exists(), "no transport was started");
    }

    /// Review P5-01, on the real git path: an inherited `GIT_NO_LAZY_FETCH`
    /// and a repository's own per-protocol allowance together do not let a
    /// local read start the promisor's transport.
    #[tokio::test]
    async fn an_inherited_variable_and_a_per_protocol_allowance_start_no_transport() {
        use crate::work::git::{GIT_TEST_ROOT, assert_cleared_git_environment, inherited_git_case};
        if let Some(root) = std::env::var_os(GIT_TEST_ROOT) {
            let root = std::path::PathBuf::from(root);
            let ws = root.join("ws");
            let marker = root.join("upload-pack-ran");
            let mut cmd = crate::work::git::git_command(&ws, &[], &["ls-tree", "-r", "HEAD"], &[]).unwrap();
            assert_cleared_git_environment(&cmd);
            let output = cmd.output().await.unwrap();
            assert!(!output.status.success(), "the missing tree is not fetched");
            assert!(!marker.exists(), "the promisor's upload-pack was started");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (ws, marker) = promisor_workspace(&root);
        sh(&ws, "git config protocol.file.allow always && git config protocol.allow always");
        std::fs::create_dir(root.join("live")).unwrap();
        sh(&root.join("live"), "git init -q && git -c user.name=T -c user.email=t@example.invalid commit -q --allow-empty -m poison");
        assert_eq!(ws, root.join("ws"));
        assert_eq!(marker, root.join("upload-pack-ran"));
        inherited_git_case("work::publish::tests::an_inherited_variable_and_a_per_protocol_allowance_start_no_transport", &root);
    }

    /// Review P5-02: the pipeline's no-git check and the script's normal mode
    /// decide the same for the same change. Each case is a repository with a
    /// staged change; the normal mode reads it with git, the pipeline's mode
    /// gets the change's paths and the scanner's settings from the guarded
    /// Rust reads.
    #[tokio::test(flavor = "current_thread")]
    async fn both_modes_of_the_secret_check_decide_the_same() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let denylist = root.join("denylist");
        std::fs::write(&denylist, "zorblaxquintet\n").unwrap();
        let scanner = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(".config/commit-guard/scan");
        let have_scanner = scanner.is_file();
        let repo_src = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        // (name, path, content, git config commands, expected exit when the scanner exists)
        let cases: &[(&str, &str, &str, &str, i32)] = &[
            ("clean change", "a.txt", "plain", "true", 0),
            ("private-tree path", ".nucleus/sample.txt", "plain", "true", 2),
            ("claude-config path", "claude-config/settings.json", "plain", "true", 2),
            ("denylist term", "a.txt", "has zorblaxquintet here", "true", 2),
            ("allowed term", "a.txt", "has zorblaxquintet here", "git config --add commit-guard.allow zorblaxquintet", 0),
            ("disabled scanner", "a.txt", "has zorblaxquintet here", "git config commit-guard.enabled false", 0),
        ];
        GUARD_TEST_ENV.with(|e| e.borrow_mut().push(("COMMIT_GUARD_DENYLIST".into(), denylist.display().to_string())));
        for (i, (name, path, content, config, expected)) in cases.iter().enumerate() {
            let ws = root.join(format!("case{i}"));
            std::fs::create_dir_all(ws.join("tools/deploy")).unwrap();
            std::fs::copy(repo_src.join("tools/check-secrets.sh"), ws.join("tools/check-secrets.sh")).unwrap();
            std::fs::copy(repo_src.join("tools/deploy/instance-names.sh"), ws.join("tools/deploy/instance-names.sh")).unwrap();
            sh(&ws, "git init -q && git add . && git -c user.email=t@example.invalid -c user.name=T commit -q -m init");
            let file = ws.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, content).unwrap();
            sh(&ws, &format!("git add -f -- '{path}' && {config}"));
            let diff = std::process::Command::new("git").args(["diff", "--cached", "--no-color"]).current_dir(&ws).output().unwrap().stdout;
            // The normal mode, as the commit hook runs it.
            let mut child = std::process::Command::new("bash")
                .arg(ws.join("tools/check-secrets.sh"))
                .env_remove("NUCLEUS_GUARD_NO_GIT")
                .env("COMMIT_GUARD_DENYLIST", &denylist)
                .current_dir(&ws)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            use std::io::Write;
            child.stdin.take().unwrap().write_all(&diff).unwrap();
            let normal = child.wait().unwrap().code().unwrap();
            // The pipeline's mode: the change's paths read through the
            // guarded git, the script run by `run_script`.
            let names = crate::work::git::git(&ws, &["diff", "--cached", "--name-only", "--no-renames", "-z"]).await.unwrap();
            let paths: Vec<String> = names.stdout.split('\0').filter(|p| !p.is_empty()).map(str::to_string).collect();
            let piped = match run_script(&ws, &String::from_utf8_lossy(&diff), &paths).await.unwrap() {
                c if c.is_empty() => 0,
                _ => 2,
            };
            assert_eq!(piped, normal, "{name}: the two modes differ");
            if have_scanner || !name.contains("term") && !name.contains("scanner") {
                assert_eq!(normal, *expected, "{name}");
            }
        }
        GUARD_TEST_ENV.with(|e| e.borrow_mut().clear());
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
