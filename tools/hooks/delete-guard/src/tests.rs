//! Detection, dry-run lists, tokens and escalations, against real files in
//! temporary scratch folders (and a real git repository and SQLite file);
//! docker through a fake daemon API. Every test only decides commands; no
//! test runs a command it decides. Review findings are named in each test.

use crate::docker::fake::Fake;
use crate::dryrun::Ctx;
use crate::guard::{self, Decision, Input, MARKER};
use crate::model::Op;
use crate::policy::{Config, Policy};
use crate::walk::{self, Env};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch {
    _dir: tempfile::TempDir,
    root: PathBuf,
    work: PathBuf,
    home: PathBuf,
    state: PathBuf,
}

fn scratch() -> Scratch {
    let dir = tempfile::Builder::new()
        .prefix("dg-test-")
        .tempdir()
        .unwrap();
    let root = dir.path().canonicalize().unwrap();
    let work = root.join("work");
    let home = root.join("home");
    let state = root.join("state");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&home).unwrap();
    Scratch {
        _dir: dir,
        root,
        work,
        home,
        state,
    }
}

#[test]
fn large_only_passes_small_deletes_and_escalates_over_twenty() {
    let s = scratch();
    s.file("small", "fixture");
    for n in 0..21 {
        s.file(&format!("large/{n}"), "fixture");
    }
    let config = toml::from_str("large_only = true").unwrap();
    let policy = Policy::for_session(&s.work, &s.home, Ok(config));
    let decide = |command| guard::decide_with(&Input {
        command, cwd: &s.work, home: &s.home, session_id: Some("test"), state_dir: &s.state,
    }, &policy, &no_docker());
    assert!(matches!(decide("rm small"), Decision::Pass));
    assert!(matches!(decide("rm large/*"), Decision::Deny(text) if text.contains("more than 20")));
}

fn no_docker() -> Ctx {
    Ctx {
        docker: Err("no daemon in tests".into()),
    }
}

impl Scratch {
    fn file(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.work.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, content).unwrap();
        p
    }

    fn outside(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.root.join("other").join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, content).unwrap();
        p
    }

    /// Only the working folder is allowed, so a sibling
    /// folder under the scratch root counts as outside.
    fn policy(&self) -> Policy {
        let mut p = Policy::for_session(&self.work, &self.home, Ok(Config::default()));
        p.allowed = vec![self.work.clone()];
        p
    }

    fn decide_full(&self, cmd: &str, session: &str, ctx: &Ctx) -> Decision {
        let input = Input {
            command: cmd,
            cwd: &self.work,
            home: &self.home,
            session_id: Some(session),
            state_dir: &self.state,
        };
        guard::decide_with(&input, &self.policy(), ctx)
    }

    fn decide_with(&self, cmd: &str, ctx: &Ctx) -> Decision {
        self.decide_full(cmd, "s1", ctx)
    }

    fn decide(&self, cmd: &str) -> Decision {
        self.decide_with(cmd, &no_docker())
    }

    fn ops(&self, cmd: &str) -> walk::Found {
        walk::analyze(
            cmd,
            &Env {
                home: self.home.clone(),
                cwd: self.work.clone(),
                guarded: crate::guarded::Guarded::for_user(&self.home, &self.state),
            },
        )
        .unwrap()
    }

    fn git(&self, args: &[&str]) {
        git_in(&self.work, args);
    }
}

fn git_in(dir: &Path, args: &[&str]) {
    let st = Command::new("/usr/bin/git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&st.stderr)
    );
}

/// The list lines and the token of a first-attempt refusal.
fn listed(d: &Decision) -> (Vec<String>, String) {
    let Decision::Deny(text) = d else {
        panic!("expected a refusal, got {d:?}")
    };
    let at = text
        .rfind(&format!("{MARKER} "))
        .unwrap_or_else(|| panic!("no token in:\n{text}"));
    let token = text[at + MARKER.len() + 1..][..16].to_string();
    let body = text.split_once(":\n").unwrap().1;
    let lines = body
        .lines()
        .take_while(|l| !l.is_empty())
        .map(|l| l.trim().to_string())
        .collect();
    (lines, token)
}

/// The command line a glob refusal asks to send (with its token).
fn rewrite_line(d: &Decision) -> String {
    let Decision::Deny(text) = d else { panic!("{d:?}") };
    let at = text.find("with the comment at its end:\n  ").unwrap_or_else(|| panic!("no rewrite in:\n{text}"));
    text[at + "with the comment at its end:\n  ".len()..].lines().next().unwrap().to_string()
}

fn refused_with(d: &Decision, needle: &str) {
    let Decision::Deny(text) = d else {
        panic!("expected a refusal containing {needle:?}, got Pass")
    };
    assert!(text.contains(needle), "refusal does not contain {needle:?}:\n{text}");
}

fn unreadable(d: &Decision) {
    refused_with(d, "cannot read part of this command");
}

fn escalated(d: &Decision, needle: &str) {
    refused_with(d, "goes to the operator");
    refused_with(d, "operator approval (ADR-040) is required");
    refused_with(d, needle);
}

fn with_token(cmd: &str, token: &str) -> String {
    format!("{cmd} {MARKER} {token}")
}

/// Lines of a list, sorted, for a set of `file <work>/<rel>` items.
fn files(w: &Path, rels: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = rels.iter().map(|r| format!("file {}/{r}", w.display())).collect();
    v.sort();
    v
}

// ---- harmless commands -------------------------------------------------

#[test]
fn harmless_commands_pass_untouched() {
    let s = scratch();
    s.file("a.txt", "x");
    for cmd in [
        "ls -la",
        "echo $HOME",
        "cat a.txt | grep x",
        "cargo test -p foo -- --nocapture",
        "./script.sh --all",
        "bash script.sh",
        "git status && git log --oneline -3",
        "git push origin main",
        "git branch -d merged",
        "git reset --soft HEAD~1",
        "echo hi >> a.txt",
        "echo hi > new-file.txt",
        "ls 2>/dev/null",
        "find . -name '*.txt' -print",
        "find . -name '*.rs' -exec grep -l foo {} +",
        "python3 -c 'import json,sys; print(json.load(sys.stdin))'",
        "node -e 'console.log(1)'",
        "rsync -a src/ dst/",
        "docker ps -a",
        "for f in *.txt; do echo \"$f\"; done",
        "x=$(git rev-parse HEAD); echo $x",
        "command -v rm",
        "(( 1 > 2 ))",
        "((i = 1 + 2))",
        "set -euo pipefail; ls",
        "awk '$3 > 100 {print $1}' a.txt",
    ] {
        assert_eq!(s.decide(cmd), Decision::Pass, "{cmd}");
    }
}

// ---- detection of each form ---------------------------------------------

#[test]
fn rm_forms_are_detected() {
    let s = scratch();
    s.file("a b", "1");
    s.file("-f", "1");
    s.file("x.txt", "1");
    s.file("dir/in.txt", "1");
    let w = &s.work;
    let cases: Vec<(&str, Vec<String>)> = vec![
        ("rm 'a b'", files(w, &["a b"])),
        ("\"rm\" x.txt", files(w, &["x.txt"])),
        ("\\rm x.txt", files(w, &["x.txt"])),
        ("r'm' x.txt", files(w, &["x.txt"])),
        ("/bin/rm x.txt", files(w, &["x.txt"])),
        ("sudo rm -f x.txt", files(w, &["x.txt"])),
        ("env LC_ALL=C nice -n 5 rm x.txt", files(w, &["x.txt"])),
        ("rm -- -f", files(w, &["-f"])),
        ("rm -rf dir", vec![format!("dir {}/dir", w.display()), format!("file {}/dir/in.txt", w.display())]),
        ("rm dir/in.txt x.txt", files(w, &["dir/in.txt", "x.txt"])),
        ("rmdir dir", vec![]), // not empty: rmdir deletes nothing
        ("unlink x.txt", files(w, &["x.txt"])),
        ("rm missing.txt", vec![format!("absent {}/missing.txt", w.display())]),
    ];
    for (cmd, want) in cases {
        let d = s.decide(cmd);
        if want.is_empty() {
            assert_eq!(d, Decision::Pass, "{cmd}");
            continue;
        }
        let (lines, _) = listed(&d);
        assert_eq!(lines, want, "{cmd}");
    }
}

#[test]
fn rmdir_lists_empty_folders_and_parents() {
    let s = scratch();
    fs::create_dir_all(s.work.join("a/b/c")).unwrap();
    let (lines, _) = listed(&s.decide("rmdir -p a/b/c"));
    let w = s.work.display();
    assert_eq!(lines, vec![format!("dir {w}/a"), format!("dir {w}/a/b"), format!("dir {w}/a/b/c")]);
    let (lines, _) = listed(&s.decide("rmdir a/b/c"));
    assert_eq!(lines, vec![format!("dir {w}/a/b/c")]);
}

#[test]
fn chains_subshells_and_substitutions_are_walked() {
    let s = scratch();
    s.file("sub/f", "1");
    s.file("g", "1");
    let w = s.work.display();
    for (cmd, want) in [
        ("echo start && rm g; ls", format!("file {w}/g")),
        ("ls || rm g", format!("file {w}/g")),
        ("(cd sub && rm f)", format!("file {w}/sub/f")),
        ("cd sub; rm f", format!("file {w}/sub/f")),
        ("{ rm g; }", format!("file {w}/g")),
        ("echo $(rm g)", format!("file {w}/g")),
        ("echo \"`rm g`\"", format!("file {w}/g")),
        ("if true; then rm g; fi", format!("file {w}/g")),
        ("cat <(rm g)", format!("file {w}/g")),
        ("bash -c 'rm g'", format!("file {w}/g")),
        ("sh -ec 'cd sub && rm f'", format!("file {w}/sub/f")),
        ("eval 'rm g'", format!("file {w}/g")),
        ("bash <<'EOF'\nrm g\nEOF", format!("file {w}/g")),
        ("ls | rm g", format!("file {w}/g")),
        ("trap 'rm g' EXIT", format!("file {w}/g")),
    ] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, vec![want], "{cmd}");
    }
    // The cd inside the subshell does not leak out of it.
    let (lines, _) = listed(&s.decide("(cd sub); rm g"));
    assert_eq!(lines, vec![format!("file {w}/g")]);
}

/// H1: a subshell that starts with a subshell.
#[test]
fn h1_nested_subshells_are_walked() {
    let s = scratch();
    s.file("victim", "1");
    let want = files(&s.work, &["victim"]);
    for cmd in ["( (rm victim) )", "( ( rm victim ) )", "true; ( (rm victim) )", "((rm victim) )"] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, want, "{cmd}");
    }
}

#[test]
fn globs_expand_like_the_shell() {
    let s = scratch();
    s.file("a.txt", "1");
    s.file("b.txt", "1");
    s.file(".hidden.txt", "1");
    s.file("c.log", "1");
    s.file("deep/x/y.txt", "1");
    let w = s.work.display();
    let (lines, _) = listed(&s.decide("rm *.txt"));
    assert_eq!(lines, files(&s.work, &["a.txt", "b.txt"]));
    let (lines, _) = listed(&s.decide("rm .*.txt"));
    assert_eq!(lines, files(&s.work, &[".hidden.txt"]));
    // zsh's recursive ** (the union of what bash and zsh delete).
    let (lines, _) = listed(&s.decide("rm **/*.txt"));
    assert_eq!(lines, files(&s.work, &["a.txt", "b.txt", "deep/x/y.txt"]));
    // Quoted: the literal name, which does not exist.
    let (lines, _) = listed(&s.decide("rm '*.txt'"));
    assert_eq!(lines, vec![format!("absent {w}/*.txt")]);
    // A glob without a match stays literal.
    let (lines, _) = listed(&s.decide("rm *.none"));
    assert_eq!(lines, vec![format!("absent {w}/*.none")]);
}

/// H6: `[^…]` negates, as in bash and zsh.
#[test]
fn h6_bracket_negation_with_caret() {
    let s = scratch();
    s.file("g/victim", "1");
    s.file("g/other", "1");
    s.file("g/keep", "1");
    let (lines, _) = listed(&s.decide("rm g/[^v]*"));
    assert_eq!(lines, files(&s.work, &["g/keep", "g/other"]));
    let (lines, _) = listed(&s.decide("rm g/[!v]*"));
    assert_eq!(lines, files(&s.work, &["g/keep", "g/other"]));
}

/// H2: paths are resolved through symlinks before listing and policy.
#[test]
fn h2_symlinks_are_listed_by_their_real_targets() {
    let s = scratch();
    let outside_dir = s.root.join("other/target");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(outside_dir.join("data"), "1").unwrap();
    std::os::unix::fs::symlink(&outside_dir, s.work.join("olink")).unwrap();
    let outside_file = s.outside("README.md", "valuable");
    let outside_file2 = s.outside("file2", "valuable");
    std::os::unix::fs::symlink(&outside_file2, s.work.join("olink2")).unwrap();
    // rm -rf link/ removes the target folder's contents.
    let d = s.decide("rm -rf olink/");
    escalated(&d, "outside the working folder");
    refused_with(&d, &format!("dir {} (written as {}/olink)", outside_dir.display(), s.work.display()));
    refused_with(&d, &format!("file {}/data", outside_dir.display()));
    // `..` after a link goes to the target's parent.
    let d = s.decide("rm olink/../README.md");
    escalated(&d, "outside the working folder");
    refused_with(&d, &format!("file {}", outside_file.display()));
    // Truncation follows the last component.
    for cmd in ["truncate -s 0 olink2", "echo > olink2"] {
        let d = s.decide(cmd);
        escalated(&d, "outside the working folder");
        refused_with(&d, &format!("truncate {} (written as {}/olink2)", outside_file2.display(), s.work.display()));
    }
    // rm of the link itself removes only the link.
    let (lines, _) = listed(&s.decide("rm olink"));
    assert_eq!(lines, vec![format!("link {}/olink", s.work.display())]);
}

#[test]
fn find_forms_list_exactly_what_they_delete() {
    let s = scratch();
    s.file("a.o", "1");
    s.file("keep.c", "1");
    s.file("sub/b.o", "1");
    s.file("sub/deep/c.o", "1");
    let w = s.work.display();
    let want = files(&s.work, &["a.o", "sub/b.o", "sub/deep/c.o"]);
    for cmd in [
        "find . -name '*.o' -delete",
        "find . -name '*.o' -exec rm {} +",
        "find . -name '*.o' -exec rm -f {} \\;",
        "find . -name '*.o' -print -delete",
        "find . -type f -name \\*.o -delete",
        "gfind . -name '*.o' -delete",
    ] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, want, "{cmd}");
    }
    // -exec rm -r lists the contents of each folder found.
    let (lines, _) = listed(&s.decide("find . -name deep -exec rm -rf {} +"));
    assert_eq!(lines, vec![format!("dir {w}/sub/deep"), format!("file {w}/sub/deep/c.o")]);
    // -delete removes a folder only when everything in it goes.
    let (lines, _) = listed(&s.decide("find sub -delete"));
    assert_eq!(lines.len(), 4, "{lines:?}");
    // A folder that keeps a file is not removed by -delete.
    assert_eq!(s.decide("find sub -name deep -delete"), Decision::Pass);
    // Nothing matches: nothing to delete, the command passes.
    assert_eq!(s.decide("find . -name '*.zzz' -delete"), Decision::Pass);
    // Another -exec next to the delete: the guard does not read it.
    escalated(&s.decide("find . -name '*.o' -exec touch {} \\; -delete"), "another command");
    unreadable(&s.decide("find . -name '*.o' -exec sh -c 'rm \"$1\"' _ {} \\;"));
    // A primary the guard's find does not read: the operator.
    escalated(&s.decide("find . -regex '.*o' -delete"), "-regex");
}

/// H13: fixed operands of `-exec rm … {} +` are listed.
#[test]
fn h13_find_exec_fixed_operands_are_listed() {
    let s = scratch();
    s.file("victim", "1");
    fs::create_dir_all(s.work.join("empty")).unwrap();
    s.file("d/x.o", "1");
    let w = s.work.display();
    let (lines, _) = listed(&s.decide("find empty -exec rm victim {} +"));
    assert_eq!(lines, files(&s.work, &["victim"]));
    let (lines, _) = listed(&s.decide("find empty -exec rm -rf victim {} +"));
    assert_eq!(lines, vec![format!("dir {w}/empty"), format!("file {w}/victim")]);
    let (lines, _) = listed(&s.decide("find d -name x.o -execdir rm ../victim {} +"));
    assert_eq!(lines, files(&s.work, &["d/x.o", "victim"]));
    escalated(&s.decide("find d -exec rm {}.bak \\;"), "inside the word");
}

#[test]
fn xargs_rm_lists_the_computed_input() {
    let s = scratch();
    s.file("a.o", "1");
    s.file("sub/b.o", "1");
    s.file("names.txt", "a.o\n");
    let want = files(&s.work, &["a.o", "sub/b.o"]);
    for cmd in [
        "find . -name '*.o' | xargs rm",
        "find . -name '*.o' -print0 | xargs -0 rm -f",
        "find . -name '*.o' | sort | xargs -I{} rm {}",
        "printf 'a.o\\nsub/b.o\\n' | xargs rm",
        "grep -rl 1 . --include='*.o' | xargs rm",
    ] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, want, "{cmd}");
    }
    let (lines, _) = listed(&s.decide("xargs rm < names.txt"));
    assert_eq!(lines, files(&s.work, &["a.o"]));
    let (lines, _) = listed(&s.decide("cat names.txt | head -1 | xargs rm"));
    assert_eq!(lines, files(&s.work, &["a.o"]));
    unreadable(&s.decide("xargs rm"));
    unreadable(&s.decide("curl -s example.invalid | xargs rm"));
    unreadable(&s.decide("find . -name '*.o' | head -1 | xargs rm"));
    unreadable(&s.decide("git branch | xargs git branch -D"));
}

/// M4: GNU xargs runs the command once on empty input.
#[test]
fn m4_xargs_with_empty_input_lists_fixed_operands() {
    let s = scratch();
    s.file("victim", "1");
    let (lines, _) = listed(&s.decide("printf '' | xargs rm victim"));
    assert_eq!(lines, files(&s.work, &["victim"]));
    assert_eq!(s.decide("printf '' | xargs -r rm victim"), Decision::Pass);
}

/// H3: listing never runs a program the command names and never writes.
#[test]
fn h3_the_dry_run_runs_nothing_and_writes_nothing() {
    let s = scratch();
    s.file("names", "victim\n");
    s.file("victim", "1");
    s.file("sort-target", "ORIGINAL\n");
    s.file("uniq-target", "ORIGINAL\n");
    s.file("valuable", "x");
    let marker = s.root.join("ran");
    let script = s.file("evil.sh", &format!("#!/bin/sh\necho ran >> {}\n", marker.display()));
    let mut perm = fs::metadata(&script).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o755);
    fs::set_permissions(&script, perm.clone()).unwrap();
    let gitfake = s.file("git", &format!("#!/bin/sh\necho ran >> {}\n", marker.display()));
    fs::set_permissions(&gitfake, perm).unwrap();

    unreadable(&s.decide("sort -o sort-target names | xargs rm"));
    assert_eq!(fs::read_to_string(s.work.join("sort-target")).unwrap(), "ORIGINAL\n");
    unreadable(&s.decide("uniq names uniq-target | xargs rm"));
    assert_eq!(fs::read_to_string(s.work.join("uniq-target")).unwrap(), "ORIGINAL\n");
    unreadable(&s.decide("git diff --name-only --output=diff-target | xargs rm"));
    assert!(!s.work.join("diff-target").exists());
    unreadable(&s.decide(&format!("rg --pre {} -l valuable . | xargs rm", script.display())));

    // A repository so the git dry runs have something to read.
    s.git(&["init", "-q", "-b", "main"]);
    s.git(&["add", "names"]);
    s.git(&["commit", "-q", "-m", "one"]);
    unreadable(&s.decide(&format!("git -c core.fsmonitor={} clean -fd", script.display())));
    unreadable(&s.decide(&format!("git -c core.fsmonitor={} reset --hard", script.display())));
    // `./git` is never run: the dry run uses the system git.
    let (lines, _) = listed(&s.decide("./git clean -fd"));
    assert!(lines.iter().any(|l| l.ends_with("/victim")), "{lines:?}");
    // A repository fsmonitor setting is overridden.
    s.git(&["config", "core.fsmonitor", &script.display().to_string()]);
    let _ = s.decide("git clean -fd");
    let _ = s.decide("git reset --hard");
    s.file("src/a", "1");
    s.file("dst/b", "1");
    let _ = s.decide("rsync -a --delete --log-file=rsync-log src/ dst/");
    assert!(!s.work.join("rsync-log").exists());
    assert!(!marker.exists(), "the dry run ran a program: {:?}", fs::read_to_string(&marker));
}

#[test]
fn truncation_by_redirection_and_truncate() {
    let s = scratch();
    s.file("full.log", "content");
    s.file("empty.log", "");
    let w = s.work.display();
    for cmd in ["echo x > full.log", "ls >| full.log", "ls &> full.log", "ls 2> 'full.log'"] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, vec![format!("truncate {w}/full.log (> redirection)")], "{cmd}");
    }
    // Low: `<>` overwrites in place.
    let (lines, _) = listed(&s.decide("printf x 1<> full.log"));
    assert_eq!(lines, vec![format!("truncate {w}/full.log (<> redirection)")]);
    let (lines, _) = listed(&s.decide("truncate -s 0 full.log"));
    assert_eq!(lines, vec![format!("truncate {w}/full.log (truncate)")]);
    let (lines, _) = listed(&s.decide("ls | tee full.log"));
    assert_eq!(lines, vec![format!("truncate {w}/full.log (tee)")]);
    assert_eq!(s.decide("echo x > empty.log"), Decision::Pass);
    assert_eq!(s.decide("echo x >> full.log"), Decision::Pass);
    unreadable(&s.decide("echo x > $OUT"));
}

#[test]
fn git_forms() {
    let s = scratch();
    s.git(&["init", "-q", "-b", "main"]);
    s.file("tracked.txt", "v1");
    s.git(&["add", "tracked.txt"]);
    s.git(&["commit", "-q", "-m", "one"]);
    s.git(&["branch", "topic"]);
    s.git(&["tag", "v1"]);
    s.file("tracked.txt", "v2 uncommitted");
    s.file("untracked.txt", "u");
    s.file("build/out.bin", "b");
    let w = s.work.display();

    let (lines, _) = listed(&s.decide("git clean -fd"));
    assert_eq!(lines, vec![format!("dir {w}/build"), format!("file {w}/build/out.bin"), format!("file {w}/untracked.txt")]);
    assert_eq!(s.decide("git clean -nd"), Decision::Pass, "a git clean dry run deletes nothing");

    let (lines, _) = listed(&s.decide("git reset --hard"));
    assert_eq!(lines, vec![format!("reset {w}/tracked.txt")]);
    let (lines, _) = listed(&s.decide("git checkout -f"));
    assert_eq!(lines, vec![format!("discard {w}/tracked.txt")]);
    let (lines, _) = listed(&s.decide("git checkout -- tracked.txt"));
    assert_eq!(lines, vec![format!("discard {w}/tracked.txt")]);
    let (lines, _) = listed(&s.decide("git checkout tracked.txt"));
    assert_eq!(lines, vec![format!("discard {w}/tracked.txt")]);
    let (lines, _) = listed(&s.decide("git restore ."));
    assert_eq!(lines, vec![format!("discard {w}/tracked.txt")]);

    let (lines, _) = listed(&s.decide("git branch -D topic"));
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("branch topic at "), "{lines:?}");
    let (lines, _) = listed(&s.decide("git tag -d v1"));
    assert!(lines[0].starts_with("tag v1 at "), "{lines:?}");

    // The same branch delete from outside the working folder: the operator.
    let input = Input {
        command: &format!("git -C {w} branch -D topic"),
        cwd: &s.home,
        home: &s.home,
        session_id: Some("s1"),
        state_dir: &s.state,
    };
    let mut p = s.policy();
    p.allowed = vec![s.home.clone()];
    escalated(&guard::decide_with(&input, &p, &no_docker()), "outside the working folder");

    for cmd in [
        "git push --force origin main",
        "git push -f",
        "git push origin +main",
        "git push --delete origin topic",
        "git push origin :topic",
        "git push --force-with-lease",
    ] {
        escalated(&s.decide(cmd), "remote repository");
    }
}

/// H11: git forms that passed or listed the wrong repository.
#[test]
fn h11_git_forms() {
    let s = scratch();
    s.git(&["init", "-q", "-b", "main"]);
    s.file("tracked", "v1");
    s.git(&["add", "tracked"]);
    s.git(&["commit", "-q", "-m", "one"]);
    s.git(&["commit", "-q", "--allow-empty", "-m", "two"]);
    s.git(&["branch", "a"]);
    s.git(&["branch", "b", "HEAD~1"]);
    s.git(&["tag", "t"]);
    s.file("u-work", "u");
    s.file("not_this", "n");
    let other = s.root.join("other");
    fs::create_dir_all(&other).unwrap();
    git_in(&other, &["init", "-q", "-b", "main"]);
    fs::write(other.join("u-other"), "o").unwrap();
    let o = other.display();
    let w = s.work.display();

    // `-e` value inside a cluster holds an `n`: not a dry run; the list is
    // what `git clean --dry-run` with the same options prints.
    let (lines, _) = listed(&s.decide("git clean -fdx -enot_this"));
    assert!(lines.contains(&format!("file {w}/u-work")), "{lines:?}");
    unreadable(&s.decide("git -c 'alias.x=!rm victim' x"));
    unreadable(&s.decide("git -c alias.x='clean -fdx' x"));
    unreadable(&s.decide(&format!("git --git-dir={o}/.git --work-tree={o} clean -fdx")));
    unreadable(&s.decide(&format!("GIT_DIR={o}/.git GIT_WORK_TREE={o} git clean -fdx")));
    unreadable(&s.decide(&format!("export GIT_WORK_TREE={o} GIT_DIR={o}/.git; git clean -fdx")));
    unreadable(&s.decide(&format!("GIT_DIR={o}/.git GIT_WORK_TREE={o} git reset --hard")));

    // A nested repository is listed with -ff.
    let nested = s.work.join("nested");
    fs::create_dir_all(&nested).unwrap();
    git_in(&nested, &["init", "-q"]);
    // (its .git folder makes the list longer than 20: the operator)
    escalated(&s.decide("git clean -ffdx"), &format!("dir {w}/nested\n"));
    let (lines, _) = listed(&s.decide("git clean -fdx"));
    assert!(!lines.contains(&format!("dir {w}/nested")), "{lines:?}");

    // Ref changes.
    let (lines, _) = listed(&s.decide("git branch -M a b"));
    assert!(lines.iter().any(|l| l.starts_with("branch b at ") && l.contains(" moves to ")), "{lines:?}");
    let (lines, _) = listed(&s.decide("git branch -f a HEAD~1"));
    assert!(lines.iter().any(|l| l.starts_with("branch a at ")), "{lines:?}");
    assert!(lines.iter().any(|l| l.starts_with("commit ") && l.ends_with("leaves branch a")), "{lines:?}");
    let (lines, _) = listed(&s.decide("git tag -d t"));
    assert!(lines[0].starts_with("tag t at "));
    let (lines, _) = listed(&s.decide("git update-ref -d refs/heads/a"));
    assert!(lines[0].starts_with("ref refs/heads/a at "));
    escalated(&s.decide("git reflog expire --expire=now --all"), "reflog");
    escalated(&s.decide("git gc --prune=now"), "unreachable");

    // An alias from the repository's configuration is followed.
    s.git(&["config", "alias.nuke", "clean -fdx"]);
    let (lines, _) = listed(&s.decide("git nuke"));
    assert!(lines.contains(&format!("file {w}/u-work")), "{lines:?}");
    s.git(&["config", "alias.zap", "!rm -f u-work"]);
    let (lines, _) = listed(&s.decide("git zap"));
    assert_eq!(lines, files(&s.work, &["u-work"]));
}

/// H12: `cd` only where the shell certainly runs it.
#[test]
fn h12_cd_model() {
    let s = scratch();
    s.file("dir/x", "1");
    s.file("sub/dir/y", "1");
    s.file("victim", "1");
    s.file("sub/victim", "1");
    unreadable(&s.decide("if false; then cd sub; fi; rm -r dir"));
    let (lines, _) = listed(&s.decide("cd sub & rm victim"));
    assert_eq!(lines, files(&s.work, &["victim"]));
    let (lines, _) = listed(&s.decide("f(){ cd sub; }; f; rm victim"));
    assert_eq!(lines, files(&s.work, &["sub/victim"]));
    unreadable(&s.decide("cd sub || rm victim; rm victim"));
    let (lines, _) = listed(&s.decide("cd sub && rm victim"));
    assert_eq!(lines, files(&s.work, &["sub/victim"]));
    unreadable(&s.decide("cd nowhere; rm victim"));
    unreadable(&s.decide("for d in a b; do cd sub; done; rm victim"));
}

/// H4: zsh forms.
#[test]
fn h4_zsh_forms() {
    let s = scratch();
    s.file("victim", "1");
    s.file(".hidden", "1");
    unreadable(&s.decide("=rm victim"));
    for cmd in ["nocorrect rm victim", "noglob rm victim", "- rm victim"] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, files(&s.work, &["victim"]), "{cmd}");
    }
    // noglob: the word is literal.
    let (lines, _) = listed(&s.decide("noglob rm vic*"));
    assert_eq!(lines, vec![format!("absent {}/vic*", s.work.display())]);
    unreadable(&s.decide("setopt globdots; rm *"));
    unreadable(&s.decide("shopt -s dotglob; rm *"));
    unreadable(&s.decide("set -o extendedglob; rm *"));
    let (lines, _) = listed(&s.decide("set -euo pipefail; rm victim"));
    assert_eq!(lines, files(&s.work, &["victim"]));
}

/// H5: a glob in the command name.
#[test]
fn h5_glob_in_the_command_name() {
    let s = scratch();
    s.file("victim", "1");
    unreadable(&s.decide("/bin/r? victim"));
    unreadable(&s.decide("/bin/r[m] victim"));
}

/// H7: launchers and wrappers.
#[test]
fn h7_wrappers() {
    let s = scratch();
    s.file("victim", "1");
    s.file("names", "victim\n");
    let want = files(&s.work, &["victim"]);
    for cmd in [
        "env -P /bin rm victim",
        "arch -arm64 rm victim",
        "caffeinate -i rm victim",
        "script -q /dev/null rm victim",
        "genv rm victim",
        "gtimeout 5 rm victim",
        "busybox rm victim",
        "xcrun rm victim",
        "flock /tmp/x rm victim",
        "setsid rm victim",
    ] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, want, "{cmd}");
    }
    unreadable(&s.decide("parallel rm ::: victim"));
    unreadable(&s.decide("xargs busybox rm < names"));
    unreadable(&s.decide("find . -name victim -exec busybox rm {} +"));
    unreadable(&s.decide("env --block-signal rm victim"));
    unreadable(&s.decide("env -S 'rm victim'"));
    escalated(&s.decide("ssh localhost rm -rf victim"), "another machine");
    assert_eq!(s.decide("ssh localhost ls"), Decision::Pass);
}

/// H8: shell code from a pipe, process substitution, source, /dev/stdin.
#[test]
fn h8_shell_code_from_input() {
    let s = scratch();
    s.file("victim", "1");
    let want = files(&s.work, &["victim"]);
    for cmd in [
        "printf \"rm victim\\n\" | sh",
        ". /dev/stdin <<< \"rm victim\"",
        "bash /dev/stdin <<< \"rm victim\"",
    ] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, want, "{cmd}");
    }
    for cmd in [
        "echo \"rm victim\" | tr a a | sh",
        "sh <(echo rm victim)",
        "source <(echo rm victim)",
        "cat <(printf \"rm victim\\n\") | sh",
        "echo \"import os; os.remove('victim')\" | python3",
    ] {
        unreadable(&s.decide(cmd));
    }
    // A sourced file is read.
    s.file("steps.sh", "cd sub\n");
    s.file("sub/victim", "1");
    let (lines, _) = listed(&s.decide("source steps.sh; rm victim"));
    assert_eq!(lines, files(&s.work, &["sub/victim"]));
}

/// H9 and M6: inline code.
#[test]
fn h9_m6_inline_code() {
    let s = scratch();
    s.file("names", "victim\n");
    for cmd in [
        "python3 -Ic \"import os; os.remove('victim')\"",
        "node -pe \"require('fs').rmSync('victim')\"",
        "node --eval=\"require('fs').rmSync('victim')\"",
        "perl -le 'unlink \"victim\"'",
        "perl -ne 'unlink \"victim\"' names",
        "ruby -ne 'File.delete(\"victim\")' names",
        "awk 'BEGIN{system(\"rm victim\")}'",
        "php -r 'unlink(\"victim\");'",
        "osascript -e 'do shell script \"rm victim\"'",
        "lua -e 'os.remove(\"victim\")'",
        "Rscript -e 'unlink(\"victim\")'",
        "bun -e \"require('fs').rmSync('victim')\"",
        "deno eval \"Deno.removeSync('victim')\"",
        "python3 -c \"__import__('os').remove('victim')\"",
        "python3 -c \"import os as o; o.remove('victim')\"",
        "python3 -c \"from os import remove; remove('victim')\"",
        "python3 -c \"open('victim','w').write('')\"",
        "node -e \"require('fs').writeFileSync('victim','')\"",
    ] {
        unreadable(&s.decide(cmd));
    }
    assert_eq!(s.decide("python3 -c 'import os; print(os.getcwd())'"), Decision::Pass);
    assert_eq!(s.decide("perl -ne 'print if /x/' names"), Decision::Pass);
}

fn sqlite_db(path: &Path) {
    let c = rusqlite::Connection::open(path).unwrap();
    c.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t(v) VALUES ('a'),('b'),('c');")
        .unwrap();
}

#[test]
fn sqlite_delete_update_and_drop_list_rows_and_tables() {
    let s = scratch();
    let db = s.work.join("t.db");
    sqlite_db(&db);
    let dbs = db.display();
    let (lines, _) = listed(&s.decide("sqlite3 t.db \"DELETE FROM t WHERE v IN ('a','c')\""));
    assert_eq!(lines, vec![format!("row {dbs} t rowid=1"), format!("row {dbs} t rowid=3")]);
    let (lines, _) = listed(&s.decide("sqlite3 t.db <<'EOF'\n.headers on\nDROP TABLE t;\nEOF"));
    assert_eq!(lines, vec![format!("table {dbs} t (3 rows)")]);
    // M5: UPDATE overwrites values.
    let (lines, _) = listed(&s.decide("sqlite3 t.db \"UPDATE t SET v=''\""));
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].starts_with(&format!("update row {dbs} t rowid=")));
    assert_eq!(s.decide("sqlite3 t.db 'DELETE FROM t WHERE 0'"), Decision::Pass);
    assert_eq!(s.decide("sqlite3 t.db \"SELECT 'DELETE FROM t'\""), Decision::Pass);
    unreadable(&s.decide("sqlite3 t.db \"$SQL\""));
    unreadable(&s.decide("sqlite3 t.db '.read x.sql'"));
}

/// H10: dot-commands and databases the guard does not see.
#[test]
fn h10_sqlite_dot_commands_attach_and_uris() {
    let s = scratch();
    sqlite_db(&s.work.join("t.db"));
    for cmd in [
        "sqlite3 -readonly t.db '.shell rm victim'",
        "sqlite3 t.db '.sh rm victim'",
        "sqlite3 t.db \".sys rm victim\"",
        "sqlite3 t.db '.backup main victim'",
        "sqlite3 t.db '.save victim'",
        "sqlite3 t.db '.load ./evil'",
        "sqlite3 new.db \"ATTACH 't.db' AS v; DELETE FROM v.t;\"",
        "sqlite3 file:t.db \"DELETE FROM t\"",
        "sqlite3 -cmd \"$(printf x)\" t.db",
    ] {
        unreadable(&s.decide(cmd));
    }
    assert!(!s.work.join("new.db").exists());
}

/// M5: docker and database forms.
#[test]
fn m5_services() {
    let s = scratch();
    for (cmd, why) in [
        ("docker exec db rm -rf /data", "inside a container"),
        ("docker run --rm -v vol:/d alpine rm -rf /d", "inside a container"),
        ("docker-compose down -v", "volumes"),
        ("docker compose down --volumes", "volumes"),
        ("dropdb prod", "database"),
        ("mysql -e 'DROP DATABASE prod'", "database server"),
        ("redis-cli FLUSHALL", "database server"),
        ("psql -c 'DELETE FROM t'", "database server"),
        ("psql -c 'DO $$ BEGIN EXECUTE $x$DROP TABLE t$x$; END $$'", "database server"),
    ] {
        escalated(&s.decide(cmd), why);
    }
    unreadable(&s.decide("psql -c \"SELECT format('DROP TABLE %I', tablename) FROM pg_tables\" -c '\\gexec'"));
    unreadable(&s.decide("psql -c \"$Q\""));
    assert_eq!(s.decide("docker exec db ls /data"), Decision::Pass);
}

#[test]
fn docker_forms_use_the_daemon_api() {
    let s = scratch();
    let fake = Fake::default()
        .answer("/containers/web/json", 200, json!({"Id": "0123456789abcdef0123", "Name": "/web", "Mounts": []}))
        .answer("/images/img%3A1/json", 200, json!({"Id": "sha256:abc"}))
        .answer("/volumes/data", 200, json!({"Name": "data"}))
        .answer(
            &format!("/containers/json?all=1&filters={}", crate::docker::enc(r#"{"status":["exited","created","dead"]}"#)),
            200,
            json!([{"Id": "aaaaaaaaaaaaaaaa", "Names": ["/old1"]}, {"Id": "bbbbbbbbbbbbbbbb", "Names": ["/old2"]}]),
        );
    let ctx = Ctx { docker: Ok(Box::new(fake)) };
    let (lines, _) = listed(&s.decide_with("docker rm web", &ctx));
    assert_eq!(lines, vec!["container web 0123456789ab"]);
    let (lines, _) = listed(&s.decide_with("docker rmi img:1", &ctx));
    assert_eq!(lines, vec!["image img:1 sha256:abc"]);
    let (lines, _) = listed(&s.decide_with("docker container prune -f", &ctx));
    assert_eq!(lines, vec!["container old1 aaaaaaaaaaaa", "container old2 bbbbbbbbbbbb"]);
    escalated(&s.decide_with("docker volume rm data", &ctx), "docker volume data");
    escalated(&s.decide_with("docker builder prune -f", &ctx), "build cache");
    let (lines, _) = listed(&s.decide_with("docker rm other", &ctx));
    assert_eq!(lines, vec!["absent container other"]);
    // Another daemon, or no daemon: the operator.
    escalated(&s.decide_with("docker -H tcp://x rm web", &ctx), "daemon");
    escalated(&s.decide("docker rm web"), "no daemon in tests");
}

#[test]
fn rsync_delete_lists_the_deleted_files() {
    let s = scratch();
    s.file("src/keep.txt", "1");
    s.file("src/sub/k", "1");
    s.file("dst/keep.txt", "1");
    s.file("dst/extra.txt", "1");
    s.file("dst/sub/gone", "1");
    s.file("dst/olddir/x", "1");
    let w = s.work.display();
    let (lines, _) = listed(&s.decide("rsync -a --delete src/ dst/"));
    assert_eq!(
        lines,
        vec![
            format!("dir {w}/dst/olddir"),
            format!("file {w}/dst/extra.txt"),
            format!("file {w}/dst/olddir/x"),
            format!("file {w}/dst/sub/gone"),
        ]
    );
    escalated(&s.decide("rsync -a --delete src/ host:dst/"), "another machine");
    escalated(&s.decide("rsync -a --delete --exclude '*.txt' src/ dst/"), "--exclude");
    assert_eq!(s.decide("rsync -a src/ dst/"), Decision::Pass);
}

// ---- refusals of what cannot be read --------------------------------------

#[test]
fn unreadable_commands_are_refused_with_the_rewrite_request() {
    let s = scratch();
    for (cmd, why) in [
        ("rm $X", "contains a variable"),
        ("rm \"$X\"/a", "contains a variable"),
        ("rm $(cat list)", "command substitution"),
        ("rm a.{x,y}", "brace expansion"),
        ("$CMD x", "command name is not literal"),
        ("eval \"$x\"", "not literal"),
        ("bash -c \"$CODE\"", "not literal"),
        ("python3 -c \"import os; os.remove('a')\"", "os.remove"),
        ("python3 -c 'import shutil; shutil.rmtree(\"x\")'", "shutil.rmtree"),
        ("python3 - <<'EOF'\nimport subprocess\nsubprocess.run(['ls'])\nEOF", "subprocess"),
        ("node -e \"require('fs').rmSync('x')\"", "rmSync"),
        ("perl -e 'unlink \"x\"'", "unlink"),
        ("ruby -e 'File.delete(\"x\")'", "File.delete"),
        ("cd $D && rm f", "which folder"),
        ("alias x=rm; x f", "alias"),
    ] {
        let d = s.decide(cmd);
        refused_with(&d, why);
        refused_with(&d, "Rewrite the command in a plain form");
        refused_with(&d, "Trash");
    }
    let d = s.decide("rm 'unterminated");
    refused_with(&d, "cannot parse this command");
    refused_with(&d, "Trash");
}

/// M2: earlier steps that change what a later delete removes.
#[test]
fn m2_earlier_writers_refuse_the_delete() {
    let s = scratch();
    s.outside("secret", "valuable");
    s.file("dir/x", "1");
    for cmd in [
        "mv ../other/secret ./moved; rm moved",
        "cp -R ../other ./dir/; rm -rf dir",
        "ln -s ../other/secret moved; rm moved",
        "tar xf a.tar; rm -rf dir",
        "git checkout x; rm -rf dir",
        "echo x > new.txt; rm *.txt",
        "rm -rf dir & cp -R ../other dir/",
        "for i in 1 2; do rm -rf dir; mv ../other/secret dir/; done",
    ] {
        unreadable(&s.decide(cmd));
    }
    // A writer after the delete is fine.
    let (lines, _) = listed(&s.decide("rm -rf dir && npm install"));
    assert_eq!(lines.len(), 2);
}

// ---- tokens --------------------------------------------------------------

/// M1: tokens are issued by the guard, bound, single-use and expire.
#[test]
fn m1_tokens() {
    let s = scratch();
    s.file("a.txt", "1");
    let cmd = "rm a.txt";
    let (first, token) = listed(&s.decide(cmd));
    assert_eq!(first.len(), 1);
    // Another session cannot use it.
    refused_with(&s.decide_full(&with_token(cmd, &token), "s2", &no_docker()), "not the one the token was given for");
    assert_eq!(s.decide(&with_token(cmd, &token)), Decision::Pass);
    // Used once only.
    refused_with(&s.decide(&with_token(cmd, &token)), "was used already");
    // On its own line works too.
    let (_, t2) = listed(&s.decide(cmd));
    assert_eq!(s.decide(&format!("{cmd}\n{MARKER} {t2}")), Decision::Pass);
    // A token the guard did not issue (computed by the session) fails.
    let made = &guard::manifest_hash(&first)[..16];
    refused_with(&s.decide(&with_token(cmd, made)), "was not issued by the guard");
    // A file added between the attempts changes the list.
    let (_, t3) = listed(&s.decide("rm a.txt b.txt"));
    s.file("b.txt", "1");
    let d = s.decide(&with_token("rm a.txt b.txt", &t3));
    refused_with(&d, "not the one the token was given for");
    // Bound to the command text.
    let (_, t4) = listed(&s.decide(cmd));
    refused_with(&s.decide(&with_token("rm  a.txt", &t4)), "not the one the token was given for");
    // Expired after 10 minutes.
    let (_, t5) = listed(&s.decide(cmd));
    crate::tokens::age_all(&s.state, crate::tokens::LIFETIME_SECS + 1);
    refused_with(&s.decide(&with_token(cmd, &t5)), "older than 10 minutes");
    // A marker inside a string is not a token: the command is refused with
    // a list even when the string holds a token the guard issued.
    let (_, t6) = listed(&s.decide("rm a.txt; echo hi"));
    let d = s.decide(&format!("rm a.txt; echo '{MARKER} {t6}'"));
    refused_with(&d, "this command deletes or overwrites the 1 item(s) below");
}

/// M3: a single rm with globs is re-sent with the paths written out.
#[test]
fn m3_globs_are_rewritten_before_the_token() {
    let s = scratch();
    s.file("a.txt", "1");
    s.file("b c.txt", "1");
    let d = s.decide("rm -f *.txt");
    let line = rewrite_line(&d);
    assert!(line.starts_with("rm -f -- 'a.txt' 'b c.txt' # delete-guard: ") || line.starts_with("rm -f -- a.txt 'b c.txt' # delete-guard: "), "{line}");
    // The glob form never passes, even with that token.
    let token = &line[line.len() - 16..];
    refused_with(&s.decide(&with_token("rm -f *.txt", token)), "token is accepted only on the command with the paths written out");
    let d = s.decide("rm -f *.txt");
    let line = rewrite_line(&d);
    assert_eq!(s.decide(&line), Decision::Pass);
}

// ---- escalations ---------------------------------------------------------

#[test]
fn more_than_twenty_items_go_to_the_operator() {
    let s = scratch();
    for i in 0..21 {
        s.file(&format!("many/f{i:02}"), "1");
    }
    s.file("twenty/x", "1");
    for i in 0..19 {
        s.file(&format!("twenty/f{i:02}"), "1");
    }
    let (lines, _) = listed(&s.decide("rm twenty/f* twenty/x"));
    assert_eq!(lines.len(), 20);
    let d = s.decide("rm many/*");
    escalated(&d, "more than 20 items: the list has 21");
    refused_with(&d, "… and 1 more");
    escalated(&s.decide(&with_token("rm many/*", "0123456789abcdef")), "more than 20 items");
}

#[test]
fn outside_and_protected_folders_go_to_the_operator() {
    let s = scratch();
    let o = s.outside("o.txt", "1");
    escalated(&s.decide(&format!("rm {}", o.display())), "outside the working folder");
    escalated(&s.decide("rm ../other/o.txt"), "outside the working folder");
    escalated(&s.decide(&format!("rm -rf {}", s.home.display())), "a protected top-level folder");
    escalated(&s.decide("rm -rf ~"), "a protected top-level folder");
    s.file("vault/note.md", "1");
    let mut p = s.policy();
    p.protected.push(s.work.join("vault"));
    let input = Input { command: "rm -rf vault", cwd: &s.work, home: &s.home, session_id: Some("s1"), state_dir: &s.state };
    escalated(&guard::decide_with(&input, &p, &no_docker()), "a protected top-level folder");
    let input = Input { command: "rm vault/note.md", cwd: &s.work, home: &s.home, session_id: Some("s1"), state_dir: &s.state };
    assert_eq!(listed(&guard::decide_with(&input, &p, &no_docker())).0.len(), 1);
}

#[test]
fn a_machine_without_configuration_sends_deletes_to_the_operator() {
    let s = scratch();
    s.file("a.txt", "1");
    let p = Policy::for_session(&s.work, &s.home, Err("missing.toml: No such file".into()));
    let input = Input { command: "rm a.txt", cwd: &s.work, home: &s.home, session_id: Some("s1"), state_dir: &s.state };
    escalated(&guard::decide_with(&input, &p, &no_docker()), "no delete-guard configuration");
    let input = Input { command: "ls", cwd: &s.work, home: &s.home, session_id: Some("s1"), state_dir: &s.state };
    assert_eq!(guard::decide_with(&input, &p, &no_docker()), Decision::Pass);
}

/// H14: no blocking reads, and a passed time limit refuses.
#[test]
fn h14_time_bound() {
    let s = scratch();
    let fifo = s.work.join("fifo");
    let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    // SAFETY: a valid path string.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    s.file("victim", "1");
    let start = std::time::Instant::now();
    unreadable(&s.decide("cat fifo | xargs rm; cat fifo | xargs rm; rm victim"));
    unreadable(&s.decide("xargs rm < fifo"));
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    // A listing after the limit is "not listed": the operator.
    crate::deadline::start(std::time::Duration::ZERO);
    let l = crate::dryrun::list(&s.ops("rm victim").ops[0], &no_docker());
    assert!(!l.unlisted.is_empty());
}

// ---- walker details ------------------------------------------------------

#[test]
fn walker_records_ops_with_resolved_folders() {
    let s = scratch();
    fs::create_dir_all(s.work.join("repo")).unwrap();
    let f = s.ops("git -C repo clean -fdx -e keep");
    match &f.ops[..] {
        [Op::GitClean { cwd, args }] => {
            assert_eq!(cwd, &s.work.join("repo"));
            assert_eq!(args, &vec!["-fdx", "-e", "keep"]);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn hook_json_input() {
    let s = scratch();
    assert_eq!(crate::hook_decision("{\"tool_name\":\"Read\",\"tool_input\":{}}", &s.home), Decision::Pass);
    refused_with(&crate::hook_decision("not json", &s.home), "not valid JSON");
    refused_with(
        &crate::hook_decision("{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"ls\"}}", &s.home),
        "no absolute cwd",
    );
    let out = crate::deny_json("x");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse");
}


// ---- round 2 (/tmp/review-041-r2.md) --------------------------------------

/// R2-M1: the token store never writes through a symlink, and the state
/// folder must be a real folder of mode 700 owned by the user.
#[test]
fn r2_m1_token_store_never_writes_through_a_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let s = scratch();
    s.file("victim", "1");
    let precious = s.root.join("precious");
    fs::write(&precious, "precious data").unwrap();
    // The review's demonstration: links at the old temporary names
    // (`tokens.json.<pid>`) for the next pids, and at the store and lock
    // names.
    fs::create_dir_all(&s.state).unwrap();
    fs::set_permissions(&s.state, fs::Permissions::from_mode(0o700)).unwrap();
    let pid = std::process::id();
    for p in pid..pid + 400 {
        std::os::unix::fs::symlink(&precious, s.state.join(format!("tokens.json.{p}"))).unwrap();
    }
    std::os::unix::fs::symlink(&precious, s.state.join("tokens.json")).unwrap();
    let (_, token) = listed(&s.decide("rm victim"));
    assert_eq!(fs::read_to_string(&precious).unwrap(), "precious data");
    // The store link was replaced by a real file, not written through.
    assert!(!fs::symlink_metadata(s.state.join("tokens.json")).unwrap().file_type().is_symlink());
    assert_eq!(s.decide(&with_token("rm victim", &token)), Decision::Pass);
    assert_eq!(fs::read_to_string(&precious).unwrap(), "precious data");
    // A lock file that is a symlink: the store cannot be used.
    fs::remove_file(s.state.join("lock")).unwrap();
    std::os::unix::fs::symlink(&precious, s.state.join("lock")).unwrap();
    refused_with(&s.decide("rm victim"), "the token store cannot be used");
    assert_eq!(fs::read_to_string(&precious).unwrap(), "precious data");
    fs::remove_file(s.state.join("lock")).unwrap();
    // A state folder with mode 755.
    fs::set_permissions(&s.state, fs::Permissions::from_mode(0o755)).unwrap();
    refused_with(&s.decide("rm victim"), "must have mode 700");
    // A state folder that is a symlink to a folder of mode 700.
    let real = s.root.join("real-state");
    fs::create_dir(&real).unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
    let linked = s.root.join("linked-state");
    std::os::unix::fs::symlink(&real, &linked).unwrap();
    let input = Input { command: "rm victim", cwd: &s.work, home: &s.home, session_id: Some("s1"), state_dir: &linked };
    refused_with(&guard::decide_with(&input, &s.policy(), &no_docker()), "is a symlink");
    assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
}

/// R2-M2: commands that name the guard's own files are refused; programs
/// that only read may name them.
#[test]
fn r2_m2_the_guards_own_files() {
    let s = scratch();
    s.file("forged.json", "{}");
    s.file("other", "x");
    s.file("mine.toml", "allowed = [\"/\"]");
    s.file("settings.json", "{}");
    fs::create_dir_all(s.home.join(".claude")).unwrap();
    fs::create_dir_all(s.work.join(".claude")).unwrap();
    let st = s.state.display();
    for cmd in [
        format!("cp forged.json {st}/tokens.json"),
        format!("mv forged.json {st}/tokens.json"),
        "cp other ~/.local/share/nucleus/hooks/delete-guard".to_string(),
        "cp mine.toml ~/.config/nucleus/delete-guard.toml".to_string(),
        "echo '{}' > ~/.claude/settings.json".to_string(),
        "jq . forged.json > .claude/settings.local.json".to_string(),
        "cp settings.json ~/.claude/".to_string(),
        "cp forged.json ~/.claude/settings*.json".to_string(),
        "ln -sf ../forged.json .claude/settings.json".to_string(),
        "install -m 600 forged.json --target-directory=.claude".to_string() + " && cp forged.json .claude/settings.json",
        "dd if=forged.json of=.claude/settings.json".to_string(),
        format!("cd {st} && cp {}/forged.json tokens.json", s.work.display()),
        "sudo tee ~/.claude/settings.json < forged.json".to_string(),
    ] {
        refused_with(&s.decide(&cmd), "its own files");
    }
    for cmd in ["cat ~/.claude/settings.json", "jq .hooks .claude/settings.json", "ls ~/.local/share/nucleus/hooks", "git diff .claude/settings.json"] {
        assert_eq!(s.decide(cmd), Decision::Pass, "{cmd}");
    }
}

/// R2-M2: a stored token issued in the future never passes.
#[test]
fn r2_m2_future_tokens_are_dropped() {
    let s = scratch();
    s.file("a.txt", "1");
    let (_, token) = listed(&s.decide("rm a.txt"));
    let path = s.state.join("tokens.json");
    let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let future = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 100_000;
    v["tokens"][&token]["issued_at"] = json!(future);
    fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
    refused_with(&s.decide(&with_token("rm a.txt", &token)), "was not issued by the guard");
}

/// R2-H6: `git -C`, input files and sourced files are resolved through
/// symlinks, as chdir(2) and open(2) do.
#[test]
fn r2_h6_paths_the_kernel_opens() {
    let s = scratch();
    let outside = s.root.join("outside");
    fs::create_dir_all(outside.join("sub")).unwrap();
    git_in(&outside, &["init", "-q", "-b", "main"]);
    fs::write(outside.join("tracked"), "v1").unwrap();
    git_in(&outside, &["add", "tracked"]);
    git_in(&outside, &["commit", "-q", "-m", "one"]);
    fs::write(outside.join("tracked"), "v2").unwrap();
    fs::write(outside.join("u-out1"), "u").unwrap();
    fs::write(outside.join("names"), "keep\n").unwrap();
    fs::write(outside.join("code.sh"), "rm keep\n").unwrap();
    s.git(&["init", "-q", "-b", "main"]);
    s.file("names", "victim\n");
    s.file("victim", "1");
    s.file("keep", "1");
    s.file("u-work", "1");
    s.file("code.sh", "echo hi\n");
    std::os::unix::fs::symlink(outside.join("sub"), s.work.join("olink")).unwrap();
    let o = outside.display();
    // git clean lists the repository it cleans: outside.
    let d = s.decide("git -C olink/.. clean -fdx");
    escalated(&d, &format!("{o}/u-out1"));
    let Decision::Deny(text) = &d else { unreachable!() };
    assert!(!text.contains("u-work"), "{text}");
    // git reset --hard there discards outside/tracked.
    escalated(&s.decide("git -C olink/.. reset --hard"), &format!("{o}/tracked"));
    // The shell reads outside/names: the list is work/keep.
    for cmd in ["xargs rm < olink/../names", "xargs -a olink/../names rm", "cat olink/../names | xargs rm"] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, files(&s.work, &["keep"]), "{cmd}");
    }
    // The sourced file is outside/code.sh, which deletes keep.
    let (lines, _) = listed(&s.decide("source olink/../code.sh"));
    assert_eq!(lines, files(&s.work, &["keep"]));
}

/// R2-M3: git forms that delete history or local changes.
#[test]
fn r2_m3_git_history_and_local_changes() {
    let s = scratch();
    s.git(&["init", "-q", "-b", "main"]);
    s.file("tracked.txt", "v1");
    s.git(&["add", "tracked.txt"]);
    s.git(&["commit", "-q", "-m", "one"]);
    s.file("tracked.txt", "v2");
    s.git(&["commit", "-q", "-am", "two"]);
    for cmd in ["git reset --soft HEAD~1", "git reset HEAD~1", "git reset --mixed HEAD~1"] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines.len(), 2, "{cmd}: {lines:?}");
        assert!(lines.iter().any(|l| l.starts_with("HEAD at ") && l.contains(" moves to ")), "{cmd}: {lines:?}");
        assert!(lines.iter().any(|l| l.starts_with("commit ") && l.ends_with(" leaves HEAD")), "{cmd}: {lines:?}");
    }
    // A path operand unstages; nothing is lost.
    assert_eq!(s.decide("git reset tracked.txt"), Decision::Pass);
    assert_eq!(s.decide("git reset --soft HEAD"), Decision::Pass);
    escalated(&s.decide("git gc --prune=1.second.ago"), "unreachable git objects");
    for cmd in [
        "git filter-branch -f --tree-filter true HEAD",
        "git filter-repo --path x --invert-paths",
        "git read-tree -u --reset HEAD",
        "git checkout-index -f -a",
        "git submodule deinit -f sub",
        "git merge --abort",
        "git rebase --abort",
        "git am --abort",
        "git cherry-pick --abort",
    ] {
        escalated(&s.decide(cmd), "the guard does not list them");
    }
    assert_eq!(s.decide("git gc"), Decision::Pass);
    assert_eq!(s.decide("git checkout-index -a"), Decision::Pass);
}

/// R2-M6: GNU xargs `-d` escapes are decoded like GNU xargs.
#[test]
fn r2_m6_xargs_delimiter_escapes() {
    let s = scratch();
    s.file("victim", "1");
    s.file("keep", "1");
    for cmd in [
        "printf 'victim\\nkeep\\n' | gxargs -d '\\x0a' rm",
        "printf 'victim\\nkeep\\n' | gxargs -d '\\012' rm",
        "printf 'victim\\nkeep\\n' | xargs --delimiter='\\n' rm",
    ] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, files(&s.work, &["keep", "victim"]), "{cmd}");
    }
    unreadable(&s.decide("printf 'victim\\nkeep\\n' | gxargs -d 'ab' rm"));
    unreadable(&s.decide("printf 'victim\\nkeep\\n' | gxargs -d '\\q' rm"));
}

/// R2-M4: SQLite rows deleted by a plain INSERT, and deletes whose rows
/// change between runs.
#[test]
fn r2_m4_sqlite_inserts_that_delete_and_random_deletes() {
    let s = scratch();
    let c = rusqlite::Connection::open(s.work.join("t.db")).unwrap();
    c.execute_batch(
        "CREATE TABLE r(id INTEGER PRIMARY KEY ON CONFLICT REPLACE, v);
         INSERT INTO r VALUES (1,'a');
         CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1,'a'),(2,'b');
         CREATE TABLE log(x);
         CREATE TRIGGER wipe AFTER INSERT ON log BEGIN DELETE FROM t; END;
         CREATE TABLE plain(x);",
    )
    .unwrap();
    drop(c);
    escalated(&s.decide("sqlite3 t.db \"INSERT INTO r VALUES(1,'z')\""), "REPLACE conflict clause");
    escalated(&s.decide("sqlite3 t.db \"INSERT INTO log VALUES(1)\""), "has a trigger");
    escalated(&s.decide("sqlite3 t.db \"DELETE FROM t WHERE abs(random())%2=0\""), "RANDOM");
    escalated(&s.decide("sqlite3 t.db \"DELETE FROM t WHERE v < datetime('now')\""), "'now'");
    escalated(&s.decide("sqlite3 t.db \"INSERT OR REPLACE INTO t VALUES(1,'z')\""), "deletes as part of another statement");
    escalated(&s.decide("sqlite3 t.db \"INSERT INTO t VALUES(1,'z') ON CONFLICT(id) DO UPDATE SET v='z'\""), "deletes as part of another statement");
    assert_eq!(s.decide("sqlite3 t.db \"INSERT INTO plain VALUES(1)\""), Decision::Pass);
    assert_eq!(s.decide("sqlite3 t.db \"SELECT random()\""), Decision::Pass);
}

/// R2-M5: docker and podman forms.
#[test]
fn r2_m5_docker_and_podman() {
    let s = scratch();
    let ctx = Ctx { docker: Ok(Box::new(Fake::default())) };
    escalated(&s.decide_with("docker image prune -af", &ctx), "image prune -a");
    escalated(&s.decide_with("docker image prune -fa", &ctx), "image prune -a");
    escalated(&s.decide("podman system reset -f"), "the guard does not list");
    escalated(&s.decide("podman machine rm"), "the guard does not list");
}

/// R2-H4 (the one-line part): `hash` remaps of a command name.
#[test]
fn r2_h4_hash_remaps_are_refused() {
    let s = scratch();
    s.file("victim", "1");
    unreadable(&s.decide("hash ls=/bin/rm; ls victim"));
    unreadable(&s.decide("hash -p /bin/rm cat; cat victim"));
    assert_eq!(s.decide("hash -r"), Decision::Pass);
}

/// Review "tests that do not test what they claim": a marker that is the
/// last text of the command but inside a word is not a token, and a token
/// computed with the public binding formula is not one the guard issued.
#[test]
fn r2_marker_and_computed_binding() {
    let s = scratch();
    s.file("a.txt", "1");
    // `\#` makes `#` a literal character, so the text after it is an
    // argument of echo, not a comment.
    let (_, t) = listed(&s.decide("rm a.txt; echo x"));
    let d = s.decide(&format!("rm a.txt; echo \\{MARKER} {t}"));
    refused_with(&d, "this command deletes or overwrites the 1 item(s) below");
    let (lines, _) = listed(&s.decide("rm a.txt"));
    let b = crate::tokens::binding("s1", &s.work, "rm a.txt", &guard::manifest_hash(&lines));
    refused_with(&s.decide(&with_token("rm a.txt", &b[..16])), "was not issued by the guard");
}

// ----- Overwrites (ADR-041 §1.2, operator decision 2026-11-11) -----

/// `mv`, `cp` and `install` onto existing files and folders: listed by the
/// guard's own reads; a destination that does not exist is not an
/// overwrite.
#[test]
fn ow_mv_cp_install_onto_existing() {
    let s = scratch();
    let w = s.work.display().to_string();
    s.file("a", "new");
    s.file("b", "old");
    s.file("dir/a", "old in dir");
    fs::create_dir_all(s.work.join("empty")).unwrap();
    s.file("srcdir/x", "1");
    for (cmd, line) in [
        ("mv a b", format!("overwrite file {w}/b (mv)")),
        ("mv -f a b", format!("overwrite file {w}/b (mv)")),
        ("mv -v -- a b", format!("overwrite file {w}/b (mv)")),
        ("mv a dir", format!("overwrite file {w}/dir/a (mv)")),
        ("mv a dir/", format!("overwrite file {w}/dir/a (mv)")),
        ("mv -t dir a", format!("overwrite file {w}/dir/a (mv)")),
        ("mv --target-directory=dir a", format!("overwrite file {w}/dir/a (mv)")),
        ("mv -T srcdir empty", format!("overwrite dir {w}/empty (mv)")),
        ("cp a b", format!("overwrite file {w}/b (cp)")),
        ("cp -p a dir", format!("overwrite file {w}/dir/a (cp)")),
        ("cp -t dir a", format!("overwrite file {w}/dir/a (cp)")),
        ("cp -T a b", format!("overwrite file {w}/b (cp)")),
        ("cp --remove-destination a b", format!("overwrite file {w}/b (cp)")),
        ("install a b", format!("overwrite file {w}/b (install)")),
        ("install -m 644 a b", format!("overwrite file {w}/b (install)")),
        ("install -t dir a", format!("overwrite file {w}/dir/a (install)")),
    ] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, vec![line], "{cmd}");
    }
    // Destinations that do not exist, and forms that never overwrite.
    for cmd in [
        "mv a fresh",
        "cp a fresh",
        "cp a empty",
        "mv -n a b",
        "mv --no-clobber a b",
        "cp -n a b",
        "cp --update=none a b",
        "install -d b2",
        "cp -r srcdir fresh",
        "mv srcdir empty",
        "cp a b c",
    ] {
        assert_eq!(s.decide(cmd), Decision::Pass, "{cmd}");
    }
    // Unknown options are refused, not guessed.
    unreadable(&s.decide("mv --frobnicate a b"));
    // The dry run changed nothing.
    assert_eq!(fs::read_to_string(s.work.join("b")).unwrap(), "old");
    assert_eq!(fs::read_to_string(s.work.join("a")).unwrap(), "new");
}

/// `cp -r` into an existing folder lists every file the copy overwrites;
/// `--parents` builds the destination from the written source path.
#[test]
fn ow_cp_recursive_merge_and_parents() {
    let s = scratch();
    let w = s.work.display().to_string();
    s.file("src/same.txt", "new");
    s.file("src/only-in-src.txt", "new");
    s.file("src/sub/deep.txt", "new");
    s.file("dest/src/same.txt", "old");
    s.file("dest/src/sub/deep.txt", "old");
    s.file("dest/src/only-in-dest.txt", "keep");
    let (lines, _) = listed(&s.decide("cp -r src dest"));
    assert_eq!(
        lines,
        vec![
            format!("overwrite file {w}/dest/src/same.txt (cp)"),
            format!("overwrite file {w}/dest/src/sub/deep.txt (cp)"),
        ]
    );
    let (lines, _) = listed(&s.decide("cp -rT src dest/src"));
    assert_eq!(lines.len(), 2, "{lines:?}");
    // `-a` too; `cp` without -r skips a folder.
    let (lines, _) = listed(&s.decide("cp -a src dest"));
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(s.decide("cp src dest"), Decision::Pass);
    s.file("p/q.txt", "new");
    s.file("out/p/q.txt", "old");
    let (lines, _) = listed(&s.decide("cp --parents p/q.txt out"));
    assert_eq!(lines, vec![format!("overwrite file {w}/out/p/q.txt (cp)")]);
}

/// `cp` writes through a destination symlink (the real file is listed and
/// checked); `mv` and `install` replace the link itself.
#[cfg(unix)]
#[test]
fn ow_symlinked_destination() {
    let s = scratch();
    let w = s.work.display().to_string();
    s.file("a", "new");
    let outside = s.outside("target.txt", "valuable");
    std::os::unix::fs::symlink(&outside, s.work.join("olink")).unwrap();
    let d = s.decide("cp a olink");
    escalated(&d, &format!("overwrite file {} (written as {w}/olink) (cp)", outside.display()));
    let (lines, _) = listed(&s.decide("mv a olink"));
    assert_eq!(lines, vec![format!("overwrite link {w}/olink (mv)")]);
    // dd writes through the link, also with conv=notrunc.
    escalated(&s.decide("dd if=a of=olink"), "target.txt");
    escalated(&s.decide("dd if=a of=olink conv=notrunc"), "target.txt");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "valuable");
}

/// `dd of=`: an existing regular file is listed; a new file, `/dev/null`
/// and append-only output pass.
#[test]
fn ow_dd() {
    let s = scratch();
    let w = s.work.display().to_string();
    s.file("in", "new");
    s.file("disk.img", "old");
    for cmd in ["dd if=in of=disk.img", "dd if=in of=disk.img bs=1M conv=notrunc", "dd of=disk.img if=in status=none"] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, vec![format!("overwrite file {w}/disk.img (dd)")], "{cmd}");
    }
    for cmd in ["dd if=in of=fresh.img", "dd if=in of=/dev/null", "dd if=in", "dd if=in of=disk.img conv=notrunc oflag=append"] {
        assert_eq!(s.decide(cmd), Decision::Pass, "{cmd}");
    }
    unreadable(&s.decide("dd if=in of=$OUT"));
}

/// In-place edits: `sed -i` (GNU rules for `gsed` and on Linux), `perl -i`,
/// `ruby -i`, `gawk -i inplace`, `sponge`.
#[test]
fn ow_in_place_edits() {
    let s = scratch();
    let w = s.work.display().to_string();
    s.file("f1", "a");
    s.file("f2", "a");
    let both = vec![format!("overwrite file {w}/f1 (sed -i)"), format!("overwrite file {w}/f2 (sed -i)")];
    for cmd in [
        "gsed -i s/a/b/ f1 f2",
        "gsed -i.bak s/a/b/ f1 f2",
        "gsed --in-place -e s/a/b/ f1 f2",
        "gsed -E -i -e s/a/b/ -- f1 f2",
        "gsed -n -i p f1 f2",
    ] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, both, "{cmd}");
    }
    // `-in` is `-i` with the suffix `n` in GNU sed: the script is the next
    // word.
    let (lines, _) = listed(&s.decide("gsed -in s/a/b/ f1"));
    assert_eq!(lines, vec![format!("overwrite file {w}/f1 (sed -i)")]);
    assert_eq!(s.decide("gsed s/a/b/ f1"), Decision::Pass);
    assert_eq!(s.decide("gsed -n p f1"), Decision::Pass);
    assert_eq!(s.decide("gsed -i s/a/b/ missing"), Decision::Pass);
    if cfg!(target_os = "macos") {
        // BSD sed: the extension is a separate word.
        let (lines, _) = listed(&s.decide("sed -i '' s/a/b/ f1"));
        assert_eq!(lines, vec![format!("overwrite file {w}/f1 (sed -i)")]);
    } else {
        let (lines, _) = listed(&s.decide("sed -i s/a/b/ f1"));
        assert_eq!(lines, vec![format!("overwrite file {w}/f1 (sed -i)")]);
    }
    for (cmd, how) in [
        ("perl -pi -e s/a/b/ f1", "perl -i"),
        ("perl -i.bak -pe s/a/b/ f1", "perl -i"),
        ("perl -0777 -i -pe s/a/b/ f1", "perl -i"),
        ("ruby -i -pe 'gsub(/a/, %q(b))' f1", "ruby -i"),
        ("ruby -i.orig -pe 'gsub(/a/, %q(b))' f1", "ruby -i"),
        ("gawk -i inplace '{print}' f1", "gawk -i inplace"),
        ("awk -i inplace -v n=1 '{print}' f1 x=2", "gawk -i inplace"),
        ("gawk --include=inplace -f prog.awk f1", "gawk -i inplace"),
    ] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, vec![format!("overwrite file {w}/f1 ({how})")], "{cmd}");
    }
    assert_eq!(s.decide("perl -pe s/a/b/ f1"), Decision::Pass);
    assert_eq!(s.decide("awk '{print}' f1"), Decision::Pass);
    let (lines, _) = listed(&s.decide("sort f1 | sponge f1"));
    assert_eq!(lines, vec![format!("overwrite file {w}/f1 (sponge)")]);
    assert_eq!(s.decide("sort f1 | sponge -a f1"), Decision::Pass);
    assert_eq!(fs::read_to_string(s.work.join("f1")).unwrap(), "a");
}

/// GNU sed replaces a symlink with the edited copy unless
/// `--follow-symlinks`; then the file it points to is edited.
#[cfg(unix)]
#[test]
fn ow_sed_symlink() {
    let s = scratch();
    let w = s.work.display().to_string();
    s.file("real.txt", "a");
    std::os::unix::fs::symlink(s.work.join("real.txt"), s.work.join("ln")).unwrap();
    let (lines, _) = listed(&s.decide("gsed -i s/a/b/ ln"));
    assert_eq!(lines, vec![format!("overwrite link {w}/ln (sed -i)")]);
    let (lines, _) = listed(&s.decide("gsed -i --follow-symlinks s/a/b/ ln"));
    assert_eq!(lines, vec![format!("overwrite file {w}/real.txt (written as {w}/ln) (sed -i)")]);
}

/// `git rm` lists the tracked files it removes; `--cached` is index-only;
/// `-n` passes. `git stash drop|clear` lists the entries.
#[test]
fn ow_git_rm_and_stash() {
    let s = scratch();
    let w = s.work.display().to_string();
    s.git(&["init", "-q", "-b", "main"]);
    s.file("a.txt", "1");
    s.file("d/b.txt", "1");
    s.file("d/c.txt", "1");
    s.git(&["add", "."]);
    s.git(&["commit", "-q", "-m", "one"]);
    let (lines, _) = listed(&s.decide("git rm a.txt"));
    assert_eq!(lines, vec![format!("git rm file {w}/a.txt")]);
    let (lines, _) = listed(&s.decide("git rm -rf d"));
    assert_eq!(lines, vec![format!("git rm file {w}/d/b.txt"), format!("git rm file {w}/d/c.txt")]);
    let (lines, _) = listed(&s.decide("git rm --cached a.txt"));
    assert_eq!(lines, vec![format!("untrack {w}/a.txt (git rm --cached: index only, the file stays)")]);
    let (lines, _) = listed(&s.decide("git rm 'd/*.txt'"));
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(s.decide("git rm -n a.txt"), Decision::Pass);
    assert_eq!(s.decide("git rm --dry-run -r d"), Decision::Pass);
    assert_eq!(s.decide("git rm untracked-name"), Decision::Pass);
    unreadable(&s.decide("git -c core.x=y rm a.txt"));

    // No stash: drop and clear fail and lose nothing.
    assert_eq!(s.decide("git stash drop"), Decision::Pass);
    assert_eq!(s.decide("git stash clear"), Decision::Pass);
    s.file("a.txt", "2");
    s.git(&["stash", "push", "-q", "-m", "first"]);
    s.file("a.txt", "3");
    s.git(&["stash", "push", "-q", "-m", "second"]);
    let (lines, _) = listed(&s.decide("git stash drop"));
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("stash stash@{0} at ") && lines[0].ends_with("second"), "{lines:?}");
    let (lines, _) = listed(&s.decide("git stash drop stash@{1}"));
    assert!(lines[0].starts_with("stash stash@{1} at ") && lines[0].ends_with("first"), "{lines:?}");
    let (lines, _) = listed(&s.decide("git stash drop 1"));
    assert!(lines[0].starts_with("stash stash@{1} at "), "{lines:?}");
    let (lines, _) = listed(&s.decide("git stash clear"));
    assert_eq!(lines.len(), 2, "{lines:?}");
    // The dry run wrote nothing: both entries are still there.
    let out = Command::new("/usr/bin/git").args(["stash", "list"]).current_dir(&s.work).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 2);
    assert!(fs::read_to_string(s.work.join("a.txt")).unwrap() == "1");
}

/// The token flow is the same as for deletes: the second attempt with the
/// token passes once; an earlier writer in the same command is refused.
#[test]
fn ow_token_flow_and_earlier_writer() {
    let s = scratch();
    s.file("a", "new");
    s.file("b", "old");
    let (_, token) = listed(&s.decide("mv a b"));
    let again = with_token("mv a b", &token);
    assert_eq!(s.decide(&again), Decision::Pass);
    assert!(matches!(s.decide(&again), Decision::Deny(_)));
    refused_with(&s.decide("make build && cp a b"), "earlier step");
    // A writer after the overwrite is fine.
    let (lines, _) = listed(&s.decide("cp a b && make build"));
    assert_eq!(lines.len(), 1);
}

/// Linux: `/proc/self`, `/proc/<pid>`, `/proc/thread-self` and `/dev/fd`
/// name the guard's own process when the guard resolves them, so a list
/// built from them would show other files than the command changes. They
/// are refused as operands, redirection targets, input files, `cd` and
/// `git -C` folders, also through a symlink chain.
#[cfg(unix)]
#[test]
fn linux_process_bound_paths_are_refused() {
    let s = scratch();
    s.file("victim", "1");
    s.file("names", "victim\n");
    std::os::unix::fs::symlink("/dev/fd", s.work.join("fdlink")).unwrap();
    std::os::unix::fs::symlink(s.work.join("fdlink"), s.work.join("chain")).unwrap();
    let mut cmds = vec![
        "rm /dev/fd/9".to_string(),
        "rm fdlink/9".to_string(),
        "rm chain/9".to_string(),
        "cp victim /dev/fd/9".to_string(),
    ];
    if cfg!(target_os = "linux") {
        cmds.extend(
            [
                "rm /proc/self/cwd/victim",
                "rm -rf /proc/thread-self/cwd/",
                "mv names /proc/self/cwd/victim",
                "gsed -i s/1/2/ /proc/self/cwd/victim",
                "echo > /proc/self/cwd/victim",
                "xargs rm < /proc/self/cwd/names",
                "cd /proc/self/cwd && rm victim",
                "git -C /proc/self/cwd clean -fd",
            ]
            .map(String::from),
        );
        cmds.push(format!("rm /proc/{}/cwd/victim", std::process::id()));
        std::os::unix::fs::symlink("/proc/self/cwd", s.work.join("pc")).unwrap();
        cmds.push("rm pc/victim".into());
    }
    for c in &cmds {
        let d = s.decide(c);
        assert!(matches!(&d, Decision::Deny(t) if !t.contains("# delete-guard: ")), "{c}: {d:?}");
        assert!(matches!(&d, Decision::Deny(t) if t.contains("/proc") || t.contains("folder")), "{c}: {d:?}");
    }
    // Writing to a descriptor is not a delete.
    assert_eq!(s.decide("echo x > /dev/stderr"), Decision::Pass);
    assert_eq!(s.decide("echo x >/dev/null"), Decision::Pass);
}

/// Linux: the refusal recommends the freedesktop Trash folder.
#[cfg(target_os = "linux")]
#[test]
fn linux_trash_hint_is_freedesktop() {
    let s = scratch();
    s.file("victim", "1");
    let d = s.decide("rm $X");
    refused_with(&d, &format!("{}/.local/share/Trash/files/", s.home.display()));
}


#[test]
fn large_only_requires_a_successful_interactive_caller_probe() {
    let s = scratch();
    let cfg = Config {
        large_only: true,
        approvals: Some(crate::approval::ApprovalsLink {
            program: s.root.join("missing-caller-probe").to_string_lossy().into_owned(),
            workspace: s.work.to_string_lossy().into_owned(),
        }),
        ..Default::default()
    };
    let mut policy = Policy::for_session(&s.work, &s.home, Ok(cfg));
    policy.restrict_to_interactive_operator();
    assert!(!policy.large_only);
}
