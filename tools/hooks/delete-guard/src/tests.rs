//! Detection, dry-run lists, tokens and escalations, against real files in
//! scratch folders under /tmp (and real git, rsync and sqlite3); docker
//! through recorded output.

use crate::guard::{self, Decision, Input, MARKER};
use crate::model::Op;
use crate::policy::{Config, Policy};
use crate::runner::{fake::Fake, Runner, System};
use crate::walk::{self, Env};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch {
    _dir: tempfile::TempDir,
    root: PathBuf,
    work: PathBuf,
    home: PathBuf,
}

fn scratch() -> Scratch {
    let dir = tempfile::Builder::new()
        .prefix("dg-test-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = dir.path().canonicalize().unwrap();
    let work = root.join("work");
    let home = root.join("home");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&home).unwrap();
    Scratch {
        _dir: dir,
        root,
        work,
        home,
    }
}

impl Scratch {
    fn file(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.work.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, content).unwrap();
        p
    }

    /// Only the working folder is allowed (not all of /tmp), so a sibling
    /// folder under the scratch root counts as outside.
    fn policy(&self) -> Policy {
        let mut p = Policy::for_session(&self.work, &self.home, Ok(Config::default()));
        p.allowed = vec![self.work.clone()];
        p
    }

    fn decide_with(&self, cmd: &str, runner: &dyn Runner) -> Decision {
        let input = Input {
            command: cmd,
            cwd: &self.work,
            home: &self.home,
            session_id: Some("s1"),
        };
        guard::decide(&input, &self.policy(), runner)
    }

    fn decide(&self, cmd: &str) -> Decision {
        self.decide_with(cmd, &System::default())
    }

    fn ops(&self, cmd: &str) -> walk::Found {
        walk::analyze(
            cmd,
            &Env {
                home: self.home.clone(),
                cwd: self.work.clone(),
            },
        )
        .unwrap()
    }

    fn git(&self, args: &[&str]) {
        let st = Command::new("git")
            .args(args)
            .current_dir(&self.work)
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
}

/// The list lines and the token of a first-attempt refusal.
fn listed(d: &Decision) -> (Vec<String>, String) {
    let Decision::Deny(text) = d else {
        panic!("expected a refusal, got {d:?}")
    };
    let at = text
        .find(&format!("{MARKER} "))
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

fn refused_with(d: &Decision, needle: &str) {
    let Decision::Deny(text) = d else {
        panic!("expected a refusal containing {needle:?}, got Pass")
    };
    assert!(
        text.contains(needle),
        "refusal does not contain {needle:?}:\n{text}"
    );
}

fn escalated(d: &Decision, needle: &str) {
    refused_with(d, "goes to the operator");
    refused_with(d, "operator approval (ADR-040) is required");
    refused_with(d, needle);
}

fn with_token(cmd: &str, token: &str) -> String {
    format!("{cmd} {MARKER} {token}")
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
        "sqlite3 db.sqlite 'SELECT * FROM t'",
        "rsync -a src/ dst/",
        "docker ps -a",
        "for f in *.txt; do echo \"$f\"; done",
        "x=$(git rev-parse HEAD); echo $x",
        "echo '# delete-guard: 0123456789abcdef'",
        "command -v rm",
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
        ("rm 'a b'", vec![format!("file {}/a b", w.display())]),
        ("\"rm\" x.txt", vec![format!("file {}/x.txt", w.display())]),
        ("\\rm x.txt", vec![format!("file {}/x.txt", w.display())]),
        ("r'm' x.txt", vec![format!("file {}/x.txt", w.display())]),
        ("/bin/rm x.txt", vec![format!("file {}/x.txt", w.display())]),
        (
            "sudo rm -f x.txt",
            vec![format!("file {}/x.txt", w.display())],
        ),
        (
            "env LC_ALL=C nice -n 5 rm x.txt",
            vec![format!("file {}/x.txt", w.display())],
        ),
        ("rm -- -f", vec![format!("file {}/-f", w.display())]),
        (
            "rm -rf dir",
            vec![
                format!("dir {}/dir", w.display()),
                format!("file {}/dir/in.txt", w.display()),
            ],
        ),
        (
            "rm dir/in.txt x.txt",
            vec![
                format!("file {}/dir/in.txt", w.display()),
                format!("file {}/x.txt", w.display()),
            ],
        ),
        ("rmdir dir", vec![]), // not empty: rmdir deletes nothing
        ("unlink x.txt", vec![format!("file {}/x.txt", w.display())]),
        (
            "rm missing.txt",
            vec![format!("absent {}/missing.txt", w.display())],
        ),
    ];
    for (cmd, want) in cases {
        let d = s.decide(cmd);
        if want.is_empty() {
            assert_eq!(d, Decision::Pass, "{cmd}");
            continue;
        }
        let (lines, _) = listed(&d);
        let mut want = want;
        want.sort();
        assert_eq!(lines, want, "{cmd}");
    }
}

#[test]
fn rmdir_lists_empty_folders_and_parents() {
    let s = scratch();
    fs::create_dir_all(s.work.join("a/b/c")).unwrap();
    let (lines, _) = listed(&s.decide("rmdir -p a/b/c"));
    let w = s.work.display();
    assert_eq!(
        lines,
        vec![
            format!("dir {w}/a"),
            format!("dir {w}/a/b"),
            format!("dir {w}/a/b/c")
        ]
    );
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
    ] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, vec![want], "{cmd}");
    }
    // The cd inside the subshell does not leak out of it.
    let (lines, _) = listed(&s.decide("(cd sub); rm g"));
    assert_eq!(lines, vec![format!("file {w}/g")]);
}

#[test]
fn globs_expand_like_the_shell() {
    let s = scratch();
    s.file("a.txt", "1");
    s.file("b.txt", "1");
    s.file(".hidden.txt", "1");
    s.file("c.log", "1");
    let w = s.work.display();
    let (lines, _) = listed(&s.decide("rm *.txt"));
    assert_eq!(
        lines,
        vec![format!("file {w}/a.txt"), format!("file {w}/b.txt")]
    );
    // Quoted: the literal name, which does not exist.
    let (lines, _) = listed(&s.decide("rm '*.txt'"));
    assert_eq!(lines, vec![format!("absent {w}/*.txt")]);
    // A glob without a match stays literal.
    let (lines, _) = listed(&s.decide("rm *.none"));
    assert_eq!(lines, vec![format!("absent {w}/*.none")]);
}

#[test]
fn find_forms_list_exactly_what_they_delete() {
    let s = scratch();
    s.file("a.o", "1");
    s.file("keep.c", "1");
    s.file("sub/b.o", "1");
    s.file("sub/deep/c.o", "1");
    let w = s.work.display();
    let want = vec![
        format!("file {w}/a.o"),
        format!("file {w}/sub/b.o"),
        format!("file {w}/sub/deep/c.o"),
    ];
    for cmd in [
        "find . -name '*.o' -delete",
        "find . -name '*.o' -exec rm {} +",
        "find . -name '*.o' -exec rm -f {} \\;",
        "find . -name '*.o' -print -delete",
        "find . -type f -name \\*.o -delete",
    ] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, want, "{cmd}");
    }
    // -exec rm -r lists the contents of each folder found.
    let (lines, _) = listed(&s.decide("find . -name deep -exec rm -rf {} +"));
    assert_eq!(
        lines,
        vec![
            format!("dir {w}/sub/deep"),
            format!("file {w}/sub/deep/c.o")
        ]
    );
    // Nothing matches: nothing to delete, the command passes.
    assert_eq!(s.decide("find . -name '*.zzz' -delete"), Decision::Pass);
    // Another -exec next to the delete would run in the dry run: refused.
    refused_with(
        &s.decide("find . -name '*.o' -exec touch {} \\; -delete"),
        "another -exec",
    );
    refused_with(
        &s.decide("find . -name '*.o' -exec sh -c 'rm \"$1\"' _ {} \\;"),
        "contains a variable",
    );
}

#[test]
fn xargs_rm_lists_the_producer_output() {
    let s = scratch();
    s.file("a.o", "1");
    s.file("sub/b.o", "1");
    s.file("names.txt", "a.o\n");
    let w = s.work.display();
    let want = vec![format!("file {w}/a.o"), format!("file {w}/sub/b.o")];
    for cmd in [
        "find . -name '*.o' | xargs rm",
        "find . -name '*.o' -print0 | xargs -0 rm -f",
        "find . -name '*.o' | sort | xargs -I{} rm {}",
        "printf 'a.o\\nsub/b.o\\n' | xargs rm",
    ] {
        let (lines, _) = listed(&s.decide(cmd));
        assert_eq!(lines, want, "{cmd}");
    }
    let (lines, _) = listed(&s.decide("xargs rm < names.txt"));
    assert_eq!(lines, vec![format!("file {w}/a.o")]);
    refused_with(&s.decide("xargs rm"), "caller's input");
    refused_with(
        &s.decide("curl -s example.invalid | xargs rm"),
        "the guard runs only",
    );
    refused_with(
        &s.decide("git branch | xargs git branch -D"),
        "which deletes",
    );
}

#[test]
fn truncation_by_redirection_and_truncate() {
    let s = scratch();
    s.file("full.log", "content");
    s.file("empty.log", "");
    let w = s.work.display();
    let (lines, _) = listed(&s.decide("echo x > full.log"));
    assert_eq!(
        lines,
        vec![format!("truncate {w}/full.log (> redirection)")]
    );
    let (lines, _) = listed(&s.decide("ls >| full.log"));
    assert_eq!(
        lines,
        vec![format!("truncate {w}/full.log (> redirection)")]
    );
    let (lines, _) = listed(&s.decide("ls &> full.log"));
    assert_eq!(
        lines,
        vec![format!("truncate {w}/full.log (> redirection)")]
    );
    let (lines, _) = listed(&s.decide("ls 2> 'full.log'"));
    assert_eq!(
        lines,
        vec![format!("truncate {w}/full.log (> redirection)")]
    );
    let (lines, _) = listed(&s.decide("truncate -s 0 full.log"));
    assert_eq!(lines, vec![format!("truncate {w}/full.log (truncate)")]);
    assert_eq!(s.decide("echo x > empty.log"), Decision::Pass);
    assert_eq!(s.decide("echo x >> full.log"), Decision::Pass);
    refused_with(&s.decide("echo x > $OUT"), "redirection target");
}

#[test]
fn git_forms() {
    let s = scratch();
    s.git(&["init", "-q", "-b", "main"]);
    s.file("tracked.txt", "v1");
    s.git(&["add", "tracked.txt"]);
    s.git(&["commit", "-q", "-m", "one"]);
    s.git(&["branch", "topic"]);
    s.file("tracked.txt", "v2 uncommitted");
    s.file("untracked.txt", "u");
    s.file("build/out.bin", "b");
    let w = s.work.display();

    let (lines, _) = listed(&s.decide("git clean -fd"));
    assert_eq!(
        lines,
        vec![
            format!("dir {w}/build"),
            format!("file {w}/build/out.bin"),
            format!("file {w}/untracked.txt")
        ]
    );
    assert_eq!(
        s.decide("git clean -nd"),
        Decision::Pass,
        "a git clean dry run deletes nothing"
    );

    let (lines, _) = listed(&s.decide("git reset --hard"));
    assert_eq!(lines, vec![format!("reset {w}/tracked.txt")]);

    let Decision::Deny(_) = s.decide("git branch -D topic") else {
        panic!()
    };
    let (lines, _) = listed(&s.decide("git branch -D topic"));
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("branch topic at "), "{lines:?}");

    // The same branch delete from outside the working folder: the operator.
    let input = Input {
        command: &format!("git -C {w} branch -D topic"),
        cwd: &s.home,
        home: &s.home,
        session_id: None,
    };
    let mut p = s.policy();
    p.allowed = vec![s.home.clone()];
    escalated(
        &guard::decide(&input, &p, &System::default()),
        "outside the working folder",
    );

    // Pushes that overwrite or delete remote refs always go to the operator.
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

#[test]
fn docker_forms_use_the_list_commands() {
    let s = scratch();
    let fake = Fake::default()
        .answer("docker container inspect --format {{.Id}} {{.Name}} web", 0, "0123456789abcdef0123 /web\n")
        .answer("docker image inspect --format {{.Id}} img:1", 0, "sha256:abc\n")
        .answer("docker volume inspect --format {{.Name}} data", 0, "data\n")
        .answer(
            "docker container ls -a --no-trunc --format {{.ID}} {{.Names}} --filter status=exited --filter status=created --filter status=dead",
            0,
            "aaaaaaaaaaaaaaaa old1\nbbbbbbbbbbbbbbbb old2\n",
        );
    let (lines, _) = listed(&s.decide_with("docker rm web", &fake));
    assert_eq!(lines, vec!["container web 0123456789ab"]);
    let (lines, _) = listed(&s.decide_with("docker rmi img:1", &fake));
    assert_eq!(lines, vec!["image img:1 sha256:abc"]);
    let (lines, _) = listed(&s.decide_with("docker container prune -f", &fake));
    assert_eq!(
        lines,
        vec!["container old1 aaaaaaaaaaaa", "container old2 bbbbbbbbbbbb"]
    );
    // Volume data is outside every folder: always the operator.
    escalated(
        &s.decide_with("docker volume rm data", &fake),
        "docker volume data",
    );
    // Build cache cannot be listed: the operator.
    escalated(
        &s.decide_with("docker builder prune -f", &fake),
        "build cache",
    );
    // A daemon that does not answer: the container is reported absent.
    let (lines, _) = listed(&s.decide_with("docker rm other", &fake));
    assert_eq!(lines, vec!["absent container other"]);
}

#[test]
fn rsync_delete_lists_the_deleted_files() {
    let s = scratch();
    s.file("src/keep.txt", "1");
    s.file("dst/keep.txt", "1");
    s.file("dst/extra.txt", "1");
    let w = s.work.display();
    let d = s.decide("rsync -a --delete src/ dst/");
    let (lines, _) = listed(&d);
    assert_eq!(lines, vec![format!("file {w}/dst/extra.txt")]);
    escalated(
        &s.decide("rsync -a --delete src/ host:dst/"),
        "another machine",
    );
    assert_eq!(s.decide("rsync -a src/ dst/"), Decision::Pass);
}

#[test]
fn sqlite_delete_and_drop_list_rows_and_tables() {
    let s = scratch();
    let db = s.work.join("t.db");
    let ok = Command::new("sqlite3")
        .arg(&db)
        .arg("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t(v) VALUES ('a'),('b'),('c');")
        .status()
        .unwrap();
    assert!(ok.success());
    let dbs = db.display();
    let (lines, _) = listed(&s.decide("sqlite3 t.db \"DELETE FROM t WHERE v IN ('a','c')\""));
    assert_eq!(
        lines,
        vec![
            format!("row {dbs} t rowid=1"),
            format!("row {dbs} t rowid=3")
        ]
    );
    let (lines, _) = listed(&s.decide("sqlite3 t.db <<'EOF'\n.headers on\nDROP TABLE t;\nEOF"));
    assert_eq!(lines, vec![format!("table {dbs} t (3 rows)")]);
    assert_eq!(
        s.decide("sqlite3 t.db 'DELETE FROM t WHERE 0'"),
        Decision::Pass
    );
    assert_eq!(
        s.decide("sqlite3 t.db \"SELECT 'DELETE FROM t'\""),
        Decision::Pass
    );
    refused_with(&s.decide("sqlite3 t.db \"$SQL\""), "not literal");
    refused_with(&s.decide("sqlite3 t.db '.read x.sql'"), ".read");
    escalated(&s.decide("psql -c 'DELETE FROM t'"), "database server");
}

// ---- refusals of what cannot be read --------------------------------------

#[test]
fn unreadable_commands_are_refused_with_the_rewrite_request() {
    let s = scratch();
    for (cmd, why) in [
        ("rm $X", "contains a variable"),
        (
            "rm \"$X\"/a",
            "an operand \"\\\"$X\\\"/a\" contains a variable",
        ),
        ("rm $(cat list)", "command substitution"),
        ("rm a.{x,y}", "brace expansion"),
        ("$CMD x", "command name is not literal"),
        ("eval \"$x\"", "not literal"),
        ("bash -c \"$CODE\"", "not literal"),
        ("python3 -c \"import os; os.remove('a')\"", "os.remove"),
        (
            "python3 -c 'import shutil; shutil.rmtree(\"x\")'",
            "shutil.rmtree",
        ),
        (
            "python3 - <<'EOF'\nimport subprocess\nsubprocess.run(['ls'])\nEOF",
            "subprocess",
        ),
        ("node -e \"require('fs').rmSync('x')\"", "rmSync"),
        ("perl -e 'unlink \"x\"'", "unlink"),
        ("ruby -e 'File.delete(\"x\")'", "File.delete"),
        ("cd $D && rm f", "cannot resolve"),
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

// ---- tokens --------------------------------------------------------------

#[test]
fn token_match_passes_and_mismatch_is_refused() {
    let s = scratch();
    s.file("a.txt", "1");
    let cmd = "rm *.txt";
    let (first, token) = listed(&s.decide(cmd));
    assert_eq!(first.len(), 1);
    assert_eq!(s.decide(&with_token(cmd, &token)), Decision::Pass);
    // On its own line works too.
    assert_eq!(
        s.decide(&format!("{cmd}\n{MARKER} {token}")),
        Decision::Pass
    );
    // A file added between the attempts changes the list.
    s.file("b.txt", "1");
    let d = s.decide(&with_token(cmd, &token));
    refused_with(&d, "not the one the token was given for");
    let (lines, token2) = listed(&d);
    assert_eq!(lines.len(), 2);
    assert_ne!(token, token2);
    // The token is bound to the command text too.
    refused_with(
        &s.decide(&with_token("rm  *.txt", &token2)),
        "not the one the token was given for",
    );
    // A wrong token is refused.
    refused_with(
        &s.decide(&with_token(cmd, "0000000000000000")),
        "not the one the token was given for",
    );
    // A marker inside a string is not a token.
    let (_, t3) = listed(&s.decide("rm a.txt b.txt; echo '# delete-guard: 0123456789abcdef'"));
    assert_eq!(t3.len(), 16);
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
    // 20 items: the limit itself is not escalated.
    let (lines, _) = listed(&s.decide("rm twenty/f* twenty/x"));
    assert_eq!(lines.len(), 20);
    let d = s.decide("rm many/*");
    escalated(&d, "more than 20 items: the list has 21");
    refused_with(&d, "… and 1 more");
    // Even with the token a first attempt would have given, it is refused.
    let lines: Vec<String> = (0..21)
        .map(|i| format!("file {}/many/f{i:02}", s.work.display()))
        .collect();
    let token = guard::token(&s.work, "rm many/*", &guard::manifest_hash(&lines));
    escalated(
        &s.decide(&with_token("rm many/*", &token)),
        "more than 20 items",
    );
}

#[test]
fn outside_and_protected_folders_go_to_the_operator() {
    let s = scratch();
    let outside = s.root.join("other");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("o.txt"), "1").unwrap();
    escalated(
        &s.decide(&format!("rm {}/o.txt", outside.display())),
        "outside the working folder",
    );
    escalated(&s.decide("rm ../other/o.txt"), "outside the working folder");
    // The home folder itself.
    escalated(
        &s.decide(&format!("rm -rf {}", s.home.display())),
        "a protected top-level folder",
    );
    escalated(&s.decide("rm -rf ~"), "a protected top-level folder");
    // A configured protected folder inside the working folder.
    s.file("vault/note.md", "1");
    let mut p = s.policy();
    p.protected.push(s.work.join("vault"));
    let input = Input {
        command: "rm -rf vault",
        cwd: &s.work,
        home: &s.home,
        session_id: None,
    };
    escalated(
        &guard::decide(&input, &p, &System::default()),
        "a protected top-level folder",
    );
    // A file inside it is not the folder itself.
    let input = Input {
        command: "rm vault/note.md",
        cwd: &s.work,
        home: &s.home,
        session_id: None,
    };
    assert!(
        listed(&guard::decide(&input, &p, &System::default()))
            .0
            .len()
            == 1
    );
}

#[test]
fn a_machine_without_configuration_sends_deletes_to_the_operator() {
    let s = scratch();
    s.file("a.txt", "1");
    let p = Policy::for_session(&s.work, &s.home, Err("missing.toml: No such file".into()));
    let input = Input {
        command: "rm a.txt",
        cwd: &s.work,
        home: &s.home,
        session_id: None,
    };
    escalated(
        &guard::decide(&input, &p, &System::default()),
        "no delete-guard configuration",
    );
    let input = Input {
        command: "ls",
        cwd: &s.work,
        home: &s.home,
        session_id: None,
    };
    assert_eq!(
        guard::decide(&input, &p, &System::default()),
        Decision::Pass
    );
}

// ---- walker details ------------------------------------------------------

#[test]
fn walker_records_ops_with_resolved_folders() {
    let s = scratch();
    let f = s.ops("cd /var && git -C repo clean -fdx -e keep");
    match &f.ops[..] {
        [Op::GitClean { cwd, dry_args, .. }] => {
            assert_eq!(cwd, Path::new("/var/repo"));
            assert_eq!(dry_args, &vec!["clean", "-n", "-dx", "-e", "keep"]);
        }
        other => panic!("{other:?}"),
    }
    let f = s.ops("find . -name x -delete");
    match &f.ops[..] {
        [Op::Find { dry_args, .. }] => {
            assert_eq!(dry_args, &vec![".", "-depth", "-name", "x", "-print0"])
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn hook_json_input() {
    let s = scratch();
    s.file("a.txt", "1");
    let cfg = s.root.join("cfg.toml");
    fs::write(&cfg, "protected = []\nallowed = []\n").unwrap();
    // The config path comes from the environment in the hook; this test
    // uses hook_decision's parsing only for inputs that never reach it.
    assert_eq!(
        crate::hook_decision(
            "{\"tool_name\":\"Read\",\"tool_input\":{}}",
            &s.home,
            &System::default()
        ),
        Decision::Pass
    );
    refused_with(
        &crate::hook_decision("not json", &s.home, &System::default()),
        "not valid JSON",
    );
    refused_with(
        &crate::hook_decision(
            "{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"ls\"}}",
            &s.home,
            &System::default(),
        ),
        "no absolute cwd",
    );
    let out = crate::deny_json("x");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse");
}
