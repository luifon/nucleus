//! Tests of package P4 (node clones): the control plane's verification of a
//! returned bundle, the node's clone routes, and the whole path with two
//! node daemons of a test instance.

use super::*;
use crate::node::client::tests::{client, start};
use crate::node::server::tests::test_node_cfg;
use crate::node::sign::Signer;
use std::process::Command;
use std::sync::Arc;

const REPO: &str = "acme/widget";
const NODE_ID: &str = "homelab.example-tailnet.ts.net";

fn sh(dir: &Path, script: &str) -> String {
    let out = Command::new("sh").arg("-c").arg(script).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn spec() -> CommitSpec {
    CommitSpec { author_name: "Nucleus issue pipeline".into(), author_email: "nucleus-work@localhost".into(), message: "Item 1 of run 1\n\nNucleus-Run: 1".into() }
}

fn limits() -> ImportLimits {
    ImportLimits { max_files: 1000, max_file_bytes: 1 << 20, max_total_bytes: 8 << 20, max_ignore_bytes: 1 << 16, max_entries: 10_000 }
}

/// A scratch remote with one commit on `main`, the control plane's mirror
/// of it, and its remote description.
struct Primary {
    _d: tempfile::TempDir,
    root: PathBuf,
    remote_git: PathBuf,
    mirror: PathBuf,
    remote: Remote,
    base: String,
}

async fn primary() -> Primary {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    sh(&root, "git init -q --bare -b main remote.git && git clone -q remote.git seed 2>/dev/null");
    sh(
        &root.join("seed"),
        "git config user.email t@example.invalid && git config user.name T && echo one > a.txt && mkdir src && echo fn > src/lib.rs \
         && git add -A && git commit -qm init && git push -q origin HEAD:main",
    );
    let remote_git = root.join("remote.git");
    let remote = Remote { url: remote_git.to_string_lossy().into_owned(), gh: None, gate_root: None };
    let mirror = git::sync_mirror(&root.join("primary"), REPO, &remote).await.unwrap();
    let base = sh(&root, "git --git-dir=remote.git rev-parse main");
    Primary { _d: d, root, remote_git, mirror, remote, base }
}

/// Advance the scratch remote's `main` by one commit and fetch it.
async fn advance(p: &mut Primary, file: &str) {
    sh(&p.root.join("seed"), &format!("echo x > {file} && git add -A && git commit -qm more && git push -q origin HEAD:main"));
    git::sync_mirror(&p.root.join("primary"), REPO, &p.remote).await.unwrap();
    p.base = sh(&p.root, "git --git-dir=remote.git rev-parse main");
}

// ── verification of a returned bundle ────────────────────────────────────

/// A bare repository standing in for a node's mirror, cloned from the
/// scratch remote, where a test writes the commit a node would return.
struct Forge {
    git_dir: PathBuf,
}

impl Forge {
    fn new(p: &Primary, name: &str) -> Forge {
        sh(&p.root, &format!("git clone -q --bare remote.git {name}"));
        Forge { git_dir: p.root.join(name) }
    }

    fn git(&self, script: &str) -> String {
        sh(&self.git_dir, &format!("export GIT_DIR=. GIT_AUTHOR_NAME='Nucleus issue pipeline' GIT_AUTHOR_EMAIL=nucleus-work@localhost GIT_COMMITTER_NAME='Nucleus issue pipeline' GIT_COMMITTER_EMAIL=nucleus-work@localhost; {script}"))
    }

    fn blob(&self, text: &str) -> String {
        self.git(&format!("printf '%s' '{text}' | git hash-object -w --stdin"))
    }

    /// A tree of the base plus `extra` mktree lines (`mode type oid\tpath`).
    fn tree_plus(&self, base: &str, extra: &str) -> String {
        let listing = self.git(&format!("git ls-tree {base}"));
        let all = format!("{listing}\n{extra}");
        let path = self.git_dir.join("mktree.in");
        std::fs::write(&path, all.trim()).unwrap();
        self.git("git mktree < mktree.in")
    }

    fn commit(&self, tree: &str, parent: &str, message: &str) -> String {
        // As `commit-tree -m` (what the import uses) writes it.
        std::fs::write(self.git_dir.join("msg"), format!("{message}\n")).unwrap();
        self.git(&format!("git commit-tree {tree} -p {parent} -F msg"))
    }

    /// A bundle of `refs` (each `name=sha`), without `exclude`.
    fn bundle(&self, refs: &[(&str, &str)], exclude: &[&str], out: &Path) {
        let mut names = Vec::new();
        for (n, s) in refs {
            self.git(&format!("git update-ref {n} {s}"));
            names.push(n.to_string());
        }
        let ex: Vec<String> = exclude.iter().map(|e| format!("^{e}")).collect();
        self.git(&format!("git bundle create -q {} {} {}", out.display(), names.join(" "), ex.join(" ")));
    }
}

fn exp<'a>(p: &'a Primary, commit: &'a str, s: &'a CommitSpec, l: &'a ImportLimits) -> Expected<'a> {
    Expected { base_sha: &p.base, commit, spec: s, limits: l, target_ref: "refs/nucleus/run-1/item-a", old: None }
}

/// The mirror's packs and loose objects (to show a refusal added nothing).
fn object_files(mirror: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = walkdir(mirror.join("objects"));
    v.sort();
    v
}

fn walkdir(d: PathBuf) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![d];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                out.push(e.path());
            }
        }
    }
    out
}

fn has_object(mirror: &Path, oid: &str) -> bool {
    Command::new("git").arg(format!("--git-dir={}", mirror.display())).args(["cat-file", "-e", oid]).status().unwrap().success()
}

fn scratch_left(mirror: &Path) -> bool {
    std::fs::read_dir(mirror).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with(git::SCRATCH_PREFIX))
}

#[tokio::test]
async fn a_good_commit_is_installed_and_extra_objects_are_dropped() {
    let p = primary().await;
    let f = Forge::new(&p, "node.git");
    let b = f.blob("new file");
    let junk = f.blob("an object the commit does not need");
    let tree = f.tree_plus(&p.base, &format!("100644 blob {b}\tb.txt"));
    let c = f.commit(&tree, &p.base, &spec().message);
    // The junk blob rides along under a second ref, which is refused …
    let out = p.root.join("two-refs.bundle");
    f.git(&format!("git tag -f junk {junk}"));
    f.bundle(&[("refs/nucleus/item-9", &c), ("refs/tags/junk", &junk)], &[&p.base], &out);
    let (s, l) = (spec(), limits());
    let e = verify_and_install(&p.mirror, &p.remote, &out, &exp(&p, &c, &s, &l)).await.unwrap_err();
    assert!(format!("{e:#}").contains("2 refs"), "{e:#}");
    assert!(!has_object(&p.mirror, &c));
    // … and a bundle of the one commit is installed.
    let out = p.root.join("one.bundle");
    f.bundle(&[("refs/nucleus/item-9", &c)], &[&p.base], &out);
    let got = verify_and_install(&p.mirror, &p.remote, &out, &exp(&p, &c, &s, &l)).await.unwrap();
    assert_eq!(got, c);
    assert_eq!(sh(&p.mirror, "git --git-dir=. rev-parse refs/nucleus/run-1/item-a"), c);
    assert_eq!(sh(&p.mirror, &format!("git --git-dir=. rev-parse {c}^")), p.base);
    assert!(!has_object(&p.mirror, &junk), "an object the commit does not need entered the mirror");
    assert!(!scratch_left(&p.mirror));
    // The ref moves only by compare-and-swap.
    let e = verify_and_install(&p.mirror, &p.remote, &out, &exp(&p, &c, &s, &l)).await.unwrap_err();
    assert!(format!("{e:#}").contains("moved"), "{e:#}");
}

/// Every forged commit is refused, and a refusal adds no object, no ref and
/// no scratch folder to the mirror.
#[tokio::test]
async fn forged_commits_are_refused_and_change_nothing() {
    let p = primary().await;
    let f = Forge::new(&p, "node.git");
    let b = f.blob("new file");
    let good_tree = f.tree_plus(&p.base, &format!("100644 blob {b}\tb.txt"));
    let good = f.commit(&good_tree, &p.base, &spec().message);
    let (s, l) = (spec(), limits());
    let before = object_files(&p.mirror);
    let mut cases: Vec<(&str, String, Option<String>, &str)> = Vec::new(); // name, commit, base for the bundle, expected text

    // A second commit on top of the first.
    let second = f.commit(&good_tree, &good, &spec().message);
    cases.push(("second commit", second, None, "parent"));
    // Another parent: a commit on a different base.
    let other_base = f.commit(&good_tree, &p.base, "other");
    let on_other = f.commit(&good_tree, &other_base, &spec().message);
    cases.push(("other parent", on_other, Some(other_base.clone()), "expected base"));
    // Wrong identity.
    std::fs::write(f.git_dir.join("msg"), format!("{}\n", spec().message)).unwrap();
    let wrong_id = f.git(&format!("GIT_AUTHOR_NAME=Mallory git commit-tree {good_tree} -p {} -F msg", p.base));
    cases.push(("identity", wrong_id, None, "identity"));
    // Wrong message.
    let wrong_msg = f.commit(&good_tree, &p.base, "Fix everything");
    cases.push(("message", wrong_msg, None, "message"));
    // A submodule added.
    let sub_tree = f.tree_plus(&p.base, &format!("160000 commit {}\tvendorlib", p.base));
    let sub = f.commit(&sub_tree, &p.base, &spec().message);
    cases.push(("submodule", sub, None, "submodule"));
    // A CLAUDE.local.md added.
    let md = f.blob("operator notes");
    let md_tree = f.tree_plus(&p.base, &format!("100644 blob {md}\tCLAUDE.local.md"));
    let md_commit = f.commit(&md_tree, &p.base, &spec().message);
    cases.push(("local md", md_commit, None, "CLAUDE.local.md"));
    // An extra header (a signature).
    let raw = f.git(&format!("git cat-file commit {good}"));
    let signed = raw.replacen("\n\n", "\ngpgsig -----BEGIN PGP SIGNATURE-----\n\n", 1);
    std::fs::write(f.git_dir.join("raw"), format!("{signed}\n")).unwrap();
    let with_sig = f.git("git hash-object -t commit -w --literally raw 2>/dev/null || git hash-object -t commit -w raw");
    cases.push(("extra header", with_sig, None, "header lines"));

    for (name, commit, bundle_base, want) in cases {
        let out = p.root.join(format!("{}.bundle", name.replace(' ', "-")));
        let exclude = bundle_base.clone().unwrap_or_else(|| p.base.clone());
        f.bundle(&[("refs/nucleus/item-9", &commit)], &[&exclude], &out);
        let e = verify_and_install(&p.mirror, &p.remote, &out, &exp(&p, &commit, &s, &l)).await.unwrap_err();
        assert!(format!("{e:#}").contains(want), "{name}: {e:#}");
        assert!(e.downcast_ref::<ImportRefused>().is_some(), "{name}: a refusal is an ImportRefused: {e:#}");
        assert_eq!(object_files(&p.mirror), before, "{name}: the mirror's objects changed");
        assert!(!has_object(&p.mirror, &commit), "{name}");
        assert!(!scratch_left(&p.mirror), "{name}");
        assert!(sh(&p.mirror, "git --git-dir=. for-each-ref refs/nucleus").is_empty(), "{name}: a ref was set");
    }

    // A tree over the limits.
    let out = p.root.join("good.bundle");
    f.bundle(&[("refs/nucleus/item-9", &good)], &[&p.base], &out);
    let tight = ImportLimits { max_files: 2, ..limits() };
    let e = verify_and_install(&p.mirror, &p.remote, &out, &exp(&p, &good, &s, &tight)).await.unwrap_err();
    assert!(format!("{e:#}").contains("more than 2 files"), "{e:#}");
    let small = ImportLimits { max_file_bytes: 3, ..limits() };
    assert!(verify_and_install(&p.mirror, &p.remote, &out, &exp(&p, &good, &s, &small)).await.is_err());
    // A reported commit that is not the bundle's ref.
    let e = verify_and_install(&p.mirror, &p.remote, &out, &exp(&p, &p.base, &s, &l)).await.unwrap_err();
    assert!(format!("{e:#}").contains("reported commit"), "{e:#}");
    // Bytes that are not a bundle.
    let junk = p.root.join("junk.bundle");
    std::fs::write(&junk, b"PACK\0\0\0\x02garbage").unwrap();
    assert!(verify_and_install(&p.mirror, &p.remote, &junk, &exp(&p, &good, &s, &l)).await.is_err());
    assert_eq!(object_files(&p.mirror), before);
    assert!(!scratch_left(&p.mirror));
}

#[test]
fn bundle_headers_are_parsed_strictly() {
    let a = "a".repeat(40);
    let b = "b".repeat(40);
    let h = parse_header(format!("# v2 git bundle\n-{a} base\n{b} refs/nucleus/item-1\n\nPACK").as_bytes()).unwrap();
    assert_eq!(h.prerequisites, vec![a.clone()]);
    assert_eq!(h.refs, vec![(b.clone(), "refs/nucleus/item-1".to_string())]);
    assert_eq!(h.object_format, "sha1");
    let v3 = format!("# v3 git bundle\n@object-format=sha256\n{} refs/x\n\n", "c".repeat(64));
    assert_eq!(parse_header(v3.as_bytes()).unwrap().object_format, "sha256");
    for bad in [
        format!("# v4 git bundle\n{b} refs/x\n\n"),
        format!("# v3 git bundle\n@filter=blob:none\n{b} refs/x\n\n"),
        format!("# v2 git bundle\n{b}refs/x\n\n"),
        format!("# v2 git bundle\n-{} x\n{b} refs/x\n\n", "z".repeat(40)),
        format!("# v2 git bundle\n{b} refs/x\n"),
        format!("# v3 git bundle\n@object-format=sha256\n{b} refs/x\n\n"),
    ] {
        assert!(parse_header(bad.as_bytes()).is_err(), "{bad:?}");
    }
}

#[test]
fn commit_checks_are_exact() {
    let base = "a".repeat(40);
    let tree = "b".repeat(40);
    let s = spec();
    let good = format!(
        "tree {tree}\nparent {base}\nauthor {n} <{e}> 1700000000 +0000\ncommitter {n} <{e}> 1700000000 -0300\n\n{m}\n",
        n = s.author_name,
        e = s.author_email,
        m = s.message
    );
    assert_eq!(check_commit(good.as_bytes(), &base, &s).unwrap(), tree);
    let two_parents = good.replacen(&format!("parent {base}\n"), &format!("parent {base}\nparent {base}\n"), 1);
    assert!(check_commit(two_parents.as_bytes(), &base, &s).is_err());
    let no_parent = good.replacen(&format!("parent {base}\n"), "", 1);
    assert!(check_commit(no_parent.as_bytes(), &base, &s).is_err());
    let encoding = good.replacen("\n\n", "\nencoding ISO-8859-1\n\n", 1);
    assert!(check_commit(encoding.as_bytes(), &base, &s).is_err());
    let longer_name = good.replacen("author Nucleus", "author XNucleus", 1);
    assert!(check_commit(longer_name.as_bytes(), &base, &s).is_err());
    let extra_msg = good.replacen(&s.message, &format!("{}\nmore", s.message), 1);
    assert!(check_commit(extra_msg.as_bytes(), &base, &s).is_err());
}

// ── the node routes ──────────────────────────────────────────────────────

/// A node daemon of a test instance with its clone root, and a client of
/// a test control plane for it.
struct Node {
    _d: tempfile::TempDir,
    root: PathBuf,
    ws: PathBuf,
    records: PathBuf,
    /// A session root (`[nodes] workdir_roots`), apart from the clone root.
    sessions: PathBuf,
    state: Arc<crate::node::server::NodeState>,
    client: NodeClient,
    signer: Arc<Signer>,
    addr: std::net::SocketAddr,
}

async fn node(test_instance: bool) -> Node {
    node_cmd(test_instance, Some("true")).await
}

/// [`node`] whose own settings give `acme/widget` the test command `cmd`
/// (`None`: the node's settings name no repository).
async fn node_cmd(test_instance: bool, cmd: Option<&str>) -> Node {
    node_with(test_instance, cmd, |_| {}).await
}

/// [`node_cmd`] whose settings `f` changes last.
async fn node_with(test_instance: bool, cmd: Option<&str>, f: impl FnOnce(&mut crate::config::NodesConfig)) -> Node {
    let d = tempfile::tempdir().unwrap();
    let base = d.path().canonicalize().unwrap();
    let (root, ws, records, sessions) = (base.join("roots"), base.join("ws"), base.join("records"), base.join("sessions"));
    for p in [&root, &ws, &sessions] {
        std::fs::create_dir_all(p).unwrap();
    }
    let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
    let (r, rec, ses) = (root.to_string_lossy().into_owned(), records.to_string_lossy().into_owned(), sessions.to_string_lossy().into_owned());
    let (state, _host) = test_node_cfg(&ws, &ws, &signer, 4, test_instance, |c| {
        c.clone_roots = vec![r];
        c.clone_records_dir = Some(rec);
        c.workdir_roots = vec![ses];
        f(c);
    });
    let state = state.with_repo_commands(cmd.map(repo_cfg).into_iter().collect());
    let addr = start(state.clone()).await;
    let client = client(addr, signer.clone(), NODE_ID, "mac").with_instance(true);
    Node { _d: d, root, ws, records, sessions, state, client, signer, addr }
}

fn record_files(n: &Node) -> usize {
    std::fs::read_dir(&n.records).map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".json")).count()).unwrap_or(0)
}

fn repo_cfg(cmd: &str) -> crate::config::WorkRepo {
    toml::from_str(&format!("repo = \"{REPO}\"\ntest_command = {cmd:?}\n")).unwrap()
}

fn refs_of(git_dir: &Path) -> String {
    sh(git_dir, "git --git-dir=. for-each-ref --format='%(refname) %(objectname)'")
}

/// The integration test of the package: two node daemons of a test
/// instance; on each, a clone is prepared from a bundle, an "agent" edits
/// it, the configured command runs, the clone is collected, the commit is
/// verified into the control plane's mirror, and the clone is deleted.
/// Nothing reaches the remote.
#[tokio::test]
async fn two_test_nodes_prepare_run_collect_verify_and_delete() {
    let mut p = primary().await;
    let remote_refs = refs_of(&p.remote_git);
    let cmd = "ls b*.txt && echo configured-command-ran";
    let nodes = [node_cmd(true, Some(cmd)).await, node_cmd(true, Some(cmd)).await];
    let (s, l) = (spec(), limits());
    let mut commits = Vec::new();
    for (k, n) in nodes.iter().enumerate() {
        let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, Some("nucleus/item-1")).await.unwrap();
        let path = PathBuf::from(&c.path);
        assert!(path.starts_with(&n.root), "{}", c.path);
        assert_eq!(std::fs::read_to_string(path.join("a.txt")).unwrap(), "one\n");
        assert_eq!(sh(&path, "git rev-parse --abbrev-ref HEAD"), "nucleus/item-1");
        // The agent's work.
        std::fs::write(path.join(format!("b{k}.txt")), "built\n").unwrap();
        // A build run needs a collected commit (P8 fix round, H1).
        assert!(run_in_clone(&n.client, &c, REPO, CommandKind::Build, Duration::from_secs(60)).await.is_err());
        let target = format!("refs/nucleus/run-1/item-{k}");
        let commit = collect_clone(&n.client, &p.mirror, &p.remote, &c, &s, &l, &target, None).await.unwrap().expect("a change");
        // The build run checks out exactly the collected commit.
        let ran = run_in_clone(&n.client, &c, REPO, CommandKind::Build, Duration::from_secs(60)).await.unwrap();
        assert_eq!(ran.status, "passed", "{}", ran.output);
        assert!(ran.output.contains("configured-command-ran"));
        assert_eq!(ran.commit.as_deref(), Some(commit.as_str()));
        assert_eq!(sh(&p.mirror, &format!("git --git-dir=. rev-parse {target}")), commit);
        assert_eq!(sh(&p.mirror, &format!("git --git-dir=. rev-parse {commit}^")), p.base);
        assert_eq!(sh(&p.mirror, &format!("git --git-dir=. show {commit}:b{k}.txt")), "built");
        assert_eq!(sh(&p.mirror, &format!("git --git-dir=. log -1 --format=%an%n%B {commit}")), format!("{}\n{}", s.author_name, s.message));
        commits.push(commit);
        delete_clone(&n.client, &c).await.unwrap();
        assert!(!path.exists());
        assert_eq!(record_files(n), 0, "the record is gone");
    }
    assert_ne!(commits[0], commits[1]);

    // A second clone on the same node: the node has the base, no bundle.
    let n = &nodes[0];
    let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
    delete_clone(&n.client, &c).await.unwrap();
    // A newer base: the bundle builds on what the node's mirror has.
    advance(&mut p, "c.txt").await;
    let created = n
        .client
        .create_clone(&CloneCreate { task_id: fresh_task(), repo: REPO.into(), base_sha: p.base.clone(), candidates: candidates(&p.mirror, &p.base).await.unwrap() })
        .await
        .unwrap();
    assert!(!created.has_base);
    assert_eq!(created.have.len(), 1, "the node holds the previous base");
    n.client.delete_clone(&created.clone_id).await.unwrap();
    let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
    assert!(PathBuf::from(&c.path).join("c.txt").is_file());
    // An unchanged clone collects to nothing.
    assert_eq!(collect_clone(&n.client, &p.mirror, &p.remote, &c, &s, &l, "refs/nucleus/run-2/item-a", None).await.unwrap(), None);
    delete_clone(&n.client, &c).await.unwrap();

    // Nothing was pushed: the remote's refs are the ones the test wrote.
    let after = refs_of(&p.remote_git);
    assert_eq!(after.lines().count(), remote_refs.lines().count());
    assert!(!after.contains("refs/nucleus"), "{after}");
}

/// The node runs the same import as the control plane: no git command in
/// the agent's clone (its hooks and config never run), symlinks stored as
/// symlinks and never followed, special files refused, limits applied.
#[tokio::test]
async fn the_node_imports_with_the_control_planes_rules() {
    let p = primary().await;
    let n = node(true).await;
    let (s, l) = (spec(), limits());
    let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
    let path = PathBuf::from(&c.path);
    // The agent plants git configuration and hooks that would run if git
    // ran in the clone.
    let marker = n.root.join("hook-ran");
    std::fs::write(path.join(".git/config"), format!("[core]\n\tfsmonitor = \"touch {}\"\n", marker.display())).unwrap();
    std::fs::create_dir_all(path.join(".git/hooks")).unwrap();
    for h in ["pre-commit", "post-checkout", "post-index-change", "reference-transaction"] {
        let f = path.join(".git/hooks").join(h);
        std::fs::write(&f, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        sh(&path, &format!("chmod +x {}", f.display()));
    }
    // A symlink to a file outside the clone.
    let secret = n.root.join("outside-secret.txt");
    std::fs::write(&secret, "do not read").unwrap();
    std::os::unix::fs::symlink(&secret, path.join("link")).unwrap();
    std::fs::write(path.join("new.txt"), "x\n").unwrap();
    let got = collect_clone(&n.client, &p.mirror, &p.remote, &c, &s, &l, "refs/nucleus/run-1/item-a", None).await.unwrap().unwrap();
    assert!(!marker.exists(), "a hook or the clone's git config ran");
    let entry = sh(&p.mirror, &format!("git --git-dir=. ls-tree {got} link"));
    assert!(entry.starts_with("120000 "), "{entry}");
    assert_eq!(sh(&p.mirror, &format!("git --git-dir=. cat-file -p {got}:link")), secret.to_string_lossy());

    // A FIFO is refused by the node's import.
    sh(&path, "mkfifo pipe");
    let e = collect_clone(&n.client, &p.mirror, &p.remote, &c, &s, &l, "refs/nucleus/run-1/item-b", None).await.unwrap_err();
    assert!(e.downcast_ref::<ImportRefused>().is_some(), "{e:#}");
    assert!(format!("{e:#}").contains("FIFO"), "{e:#}");
    std::fs::remove_file(path.join("pipe")).unwrap();
    // The limits the control plane sends apply on the node.
    let tight = ImportLimits { max_files: 2, ..limits() };
    let e = collect_clone(&n.client, &p.mirror, &p.remote, &c, &s, &tight, "refs/nucleus/run-1/item-b", None).await.unwrap_err();
    assert!(format!("{e:#}").contains("more than 2 files"), "{e:#}");
    assert!(sh(&p.mirror, "git --git-dir=. for-each-ref refs/nucleus/run-1/item-b").is_empty());
    assert!(!marker.exists());
    delete_clone(&n.client, &c).await.unwrap();
}

/// A clone lives only inside the node's clone root: a clone folder replaced
/// by a symlink, or a repository folder that is a symlink, is refused by
/// every route, and the link's target is untouched.
#[tokio::test]
async fn clone_paths_never_go_through_a_link() {
    let p = primary().await;
    let n = node_cmd(true, Some("touch ran")).await;
    let (s, l) = (spec(), limits());
    let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
    let path = PathBuf::from(&c.path);
    let elsewhere = n.ws.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("keep.txt"), "keep").unwrap();
    std::fs::remove_dir_all(&path).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
    let e = run_in_clone(&n.client, &c, REPO, CommandKind::Build, Duration::from_secs(10)).await.unwrap_err();
    assert!(format!("{e:#}").contains("symlink"), "{e:#}");
    assert!(collect_clone(&n.client, &p.mirror, &p.remote, &c, &s, &l, "refs/nucleus/run-1/item-a", None).await.is_err());
    assert!(delete_clone(&n.client, &c).await.is_err());
    assert!(elsewhere.join("keep.txt").is_file() && !elsewhere.join("ran").exists());

    // A folder of the same name made again (another inode) is not the clone.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("someone-elses.txt"), "x").unwrap();
    let e = delete_clone(&n.client, &c).await.unwrap_err();
    assert!(format!("{e:#}").contains("not the clone"), "{e:#}");
    assert!(path.join("someone-elses.txt").is_file());
    std::fs::remove_dir_all(&path).unwrap();

    // The repository folder replaced by a symlink: prepare refuses.
    let repo_dir = git::repo_dir(&n.root, REPO);
    std::fs::rename(&repo_dir, n.ws.join("moved")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &repo_dir).unwrap();
    let e = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap_err();
    assert!(format!("{e:#}").contains("symlink"), "{e:#}");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1, "nothing was made through the link");
}

/// Delete removes only the folder of its own record; a neighbour folder
/// with a clone-like name stays.
#[tokio::test]
async fn delete_removes_only_its_own_clone() {
    let p = primary().await;
    let n = node(true).await;
    let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
    let neighbour = git::repo_dir(&n.root, REPO).join(format!("clone-{}", "f".repeat(32)));
    std::fs::create_dir_all(&neighbour).unwrap();
    delete_clone(&n.client, &c).await.unwrap();
    assert!(!PathBuf::from(&c.path).exists());
    assert!(neighbour.is_dir());
    // A made-up id: the node answers that it holds no such clone (a typed
    // answer, P8 fix round M2); the neighbour stays.
    assert_eq!(n.client.delete_clone(&"f".repeat(32)).await.unwrap(), crate::node::client::Deleted::Absent);
    assert!(neighbour.is_dir());
}

/// Prepare runs once (git runs in a clone only before an agent); collect,
/// run and delete wait for no session working in the clone.
#[tokio::test]
async fn prepare_runs_once_and_a_working_session_blocks_the_clone() {
    let p = primary().await;
    let n = node(true).await;
    let (s, l) = (spec(), limits());
    let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
    let again = n.client.prepare_clone(&c.clone_id, &ClonePrepare { bundle_len: 0, bundle_sha256: String::new(), branch: None }).await;
    assert!(format!("{:#}", again.unwrap_err()).contains("prepare runs once"));
    let task = "0123456789abcdef0123456789abcdef";
    let session = n
        .client
        .spawn_worker(&crate::node::SpawnWorker { runner: None, model: None, provider: None,
            task_id: task.into(),
            profile: "code".into(),
            workdir: Some(c.path.clone()),
            posture: crate::node::server::tests::FAKE_POSTURE.into(),
        })
        .await
        .unwrap();
    assert!(format!("{:#}", run_in_clone(&n.client, &c, REPO, CommandKind::Tests, Duration::from_secs(5)).await.unwrap_err())
        .contains("works in this clone"));
    // A session in the clone's repository folder or root cannot be started
    // (H1), so a parent session never exists; the busy check covers one
    // anyway (`the_busy_check_covers_parents_and_children`).
    assert!(collect_clone(&n.client, &p.mirror, &p.remote, &c, &s, &l, "refs/nucleus/run-1/item-a", None).await.is_err());
    assert!(delete_clone(&n.client, &c).await.is_err());
    n.client.close(&session.session_id).await.unwrap();
    delete_clone(&n.client, &c).await.unwrap();
}

/// The command comes only from the node's own settings: the request names
/// the repository and the kind; a request carrying a command, naming
/// another repository or an unknown kind is refused, and a node without a
/// command for the repository refuses. The configured string runs as
/// `sh -c` with no other argument and nothing from the request in it.
#[tokio::test]
async fn the_run_is_the_nodes_configured_command_only() {
    let p = primary().await;
    let n = node_cmd(true, Some("echo \"n=$# 0=$0\"")).await;
    let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
    for kind in [CommandKind::Tests] {
        let r = run_in_clone(&n.client, &c, REPO, kind, Duration::from_secs(10)).await.unwrap();
        assert_eq!((r.status.as_str(), r.output.trim()), ("passed", "n=0 0=/bin/sh"));
    }
    let run_path = format!("/v1/clones/{}/run", c.clone_id);
    let marker = n.root.join("from-request");
    for body in [
        // A command text in the request.
        serde_json::json!({"repo": REPO, "kind": "build", "timeout_secs": 10, "command": format!("touch {}", marker.display())}),
        // An unknown kind.
        serde_json::json!({"repo": REPO, "kind": "deploy", "timeout_secs": 10}),
        // Another repository than the clone's.
        serde_json::json!({"repo": "acme/other", "kind": "build", "timeout_secs": 10}),
    ] {
        let e = n.client.post_raw(&run_path, body.clone()).await.unwrap_err();
        assert!(format!("{e:#}").contains("answered 4"), "{body}: {e:#}");
    }
    assert!(!marker.exists());
    delete_clone(&n.client, &c).await.unwrap();

    // Exit status and time limit.
    for (cmd, want, limit) in [("exit 3", "failed", 10), ("sleep 5", "timeout", 1)] {
        let n = node_cmd(true, Some(cmd)).await;
        let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
        assert_eq!(run_in_clone(&n.client, &c, REPO, CommandKind::Tests, Duration::from_secs(limit)).await.unwrap().status, want);
        delete_clone(&n.client, &c).await.unwrap();
    }
    // A node whose settings have no command for the repository.
    for cmd in [None, Some("  ")] {
        let n = node_cmd(true, cmd).await;
        let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
        let e = run_in_clone(&n.client, &c, REPO, CommandKind::Tests, Duration::from_secs(5)).await.unwrap_err();
        assert!(format!("{e:#}").contains("no Tests command"), "{e:#}");
        delete_clone(&n.client, &c).await.unwrap();
    }
    assert!(serde_json::from_str::<crate::node::CloneRun>(r#"{"repo":"acme/widget","kind":"build","timeout_secs":1,"command":"x"}"#).is_err());
}

/// Every clone route passes the caller, signature and instance checks before
/// its body is read: a request of the other instance kind or of an unknown
/// caller with a body over the size limit is refused 401, not 413.
#[tokio::test]
async fn every_clone_route_checks_the_caller_before_the_body() {
    let live = node(false).await;
    let test = node(true).await;
    let id = "a".repeat(32);
    let routes: Vec<(reqwest::Method, String)> = vec![
        (reqwest::Method::POST, "/v1/clones".into()),
        (reqwest::Method::POST, format!("/v1/clones/{id}/bundle")),
        (reqwest::Method::GET, format!("/v1/clones/{id}/bundle?offset=0")),
        (reqwest::Method::POST, format!("/v1/clones/{id}/prepare")),
        (reqwest::Method::POST, format!("/v1/clones/{id}/collect")),
        (reqwest::Method::POST, format!("/v1/clones/{id}/run")),
        (reqwest::Method::DELETE, format!("/v1/clones/{id}")),
    ];
    let big = vec![b'x'; crate::node::server::MAX_BODY_BYTES * 2];
    let http = reqwest::Client::new();
    for (method, path) in &routes {
        // A test caller at a live daemon (it sends the test statement).
        let r = status_of(&http, method, &format!("http://{}{path}", live.addr), &[(crate::node::sign::HEADER_CALLER, "mac"), (crate::node::sign::HEADER_INSTANCE, crate::node::sign::INSTANCE_TEST)], &big).await;
        assert_eq!(r, 401, "{method} {path} at a live daemon");
        // A live caller (no statement) at a test daemon.
        let r = status_of(&http, method, &format!("http://{}{path}", test.addr), &[(crate::node::sign::HEADER_CALLER, "mac")], &big).await;
        assert_eq!(r, 401, "{method} {path} from a live caller");
        // An unknown caller.
        let r = status_of(&http, method, &format!("http://{}{path}", test.addr), &[(crate::node::sign::HEADER_CALLER, "laptop"), (crate::node::sign::HEADER_INSTANCE, crate::node::sign::INSTANCE_TEST)], &big).await;
        assert_eq!(r, 401, "{method} {path} from an unknown caller");
        // Without a valid signature.
        let r = http
            .request(method.clone(), format!("http://{}{path}", test.addr))
            .header(crate::node::sign::HEADER_CALLER, "mac")
            .header(crate::node::sign::HEADER_INSTANCE, crate::node::sign::INSTANCE_TEST)
            .header(crate::node::sign::HEADER_TIMESTAMP, chrono::Utc::now().timestamp().to_string())
            .header(crate::node::sign::HEADER_NONCE, "n1")
            .header(crate::node::sign::HEADER_SIGNATURE, "AAAA")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 401, "{method} {path} unsigned");
    }
    // The signed clients: a live control plane at the test daemon, and a
    // test control plane at the live daemon, are refused; nothing was made.
    let as_live = client(test.addr, test.signer.clone(), NODE_ID, "mac");
    let req = CloneCreate { task_id: fresh_task(), repo: REPO.into(), base_sha: "a".repeat(40), candidates: vec![] };
    assert!(as_live.create_clone(&req).await.is_err());
    assert!(live.client.create_clone(&req).await.is_err());
    for n in [&live, &test] {
        assert_eq!(record_files(n), 0, "a clone record was written");
    }
    // The same request from the matching kind is served.
    assert!(test.client.create_clone(&req).await.is_ok());
    let _ = &test.state;
}

/// The status a daemon answers to a request with an oversized body. The
/// daemon answers before it reads the body and closes the connection, so the
/// client can fail while it still sends the body; such a send is tried again
/// (at most 5 times) until the status is read.
async fn status_of(http: &reqwest::Client, method: &reqwest::Method, url: &str, headers: &[(&str, &str)], body: &[u8]) -> u16 {
    for _ in 0..5 {
        let mut req = http.request(method.clone(), url).body(body.to_vec()).timeout(Duration::from_secs(20));
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        if let Ok(r) = req.send().await {
            return r.status().as_u16();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{method} {url}: no status after 5 sends");
}

/// What a node answers about a reserved clone is checked before use.
#[test]
fn a_reserved_clone_answer_is_checked() {
    let ok = crate::node::CloneCreated { clone_id: "a".repeat(32), path: format!("/srv/x/clone-{}", "a".repeat(32)), has_base: false, have: vec![] };
    assert!(crate::node::client::check_clone_created("homelab", &ok).is_ok());
    for path in [format!("relative/clone-{}", "a".repeat(32)), format!("/srv/../clone-{}", "a".repeat(32)), "/srv/x/other".to_string()] {
        let bad = crate::node::CloneCreated { path, ..ok.clone() };
        assert!(crate::node::client::check_clone_created("homelab", &bad).is_err());
    }
    let bad = crate::node::CloneCreated { clone_id: "../x".into(), ..ok };
    assert!(crate::node::client::check_clone_created("homelab", &bad).is_err());
}

// ── fix round of P4 ──────────────────────────────────────────────────────

async fn spawn_in(n: &Node, dir: &Path) -> Result<crate::node::Spawned> {
    n.client
        .spawn_worker(&crate::node::SpawnWorker { runner: None, model: None, provider: None,
            task_id: format!("{:032x}", rand_id()),
            profile: "code".into(),
            workdir: Some(dir.to_string_lossy().into_owned()),
            posture: crate::node::server::tests::FAKE_POSTURE.into(),
        })
        .await
}

fn rand_id() -> u128 {
    uuid::Uuid::new_v4().as_u128()
}

/// H1: a session's folder in the clone root is exactly a prepared clone of
/// the caller, never the mirror, the repository folder, the root, a folder
/// inside a clone or a reserved clone; a session root works as before.
#[tokio::test]
async fn a_session_starts_only_at_a_prepared_clone_or_in_a_session_root() {
    let p = primary().await;
    let n = node(true).await;
    let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
    let repo_dir = git::repo_dir(&n.root, REPO);
    let inside = PathBuf::from(&c.path).join("src");
    for bad in [repo_dir.join("mirror.git"), repo_dir.clone(), n.root.clone(), inside] {
        let e = spawn_in(&n, &bad).await.unwrap_err();
        assert!(format!("{e:#}").contains("400"), "{}: {e:#}", bad.display());
    }
    // A reserved clone without its folder made yet.
    let reserved = n.client.create_clone(&CloneCreate { task_id: fresh_task(), repo: REPO.into(), base_sha: p.base.clone(), candidates: vec![] }).await.unwrap();
    std::fs::create_dir_all(&reserved.path).unwrap();
    assert!(spawn_in(&n, Path::new(&reserved.path)).await.is_err());
    // The records folder and the workspace are outside every session root.
    assert!(spawn_in(&n, &n.records).await.is_err());
    // A session root and the prepared clone itself are accepted.
    let ok = spawn_in(&n, &n.sessions).await.unwrap();
    n.client.close(&ok.session_id).await.unwrap();
    let ok = spawn_in(&n, Path::new(&c.path)).await.unwrap();
    n.client.close(&ok.session_id).await.unwrap();
}

/// H1: the busy check holds for a session whose folder is the clone, is
/// inside it, or contains it.
#[test]
fn the_busy_check_covers_parents_and_children() {
    let clone = Path::new("/r/acme__widget/clone-x");
    for w in ["/r/acme__widget/clone-x", "/r/acme__widget/clone-x/src", "/r/acme__widget", "/r"] {
        assert!(crate::node::clones::overlaps(Path::new(w), clone), "{w}");
    }
    for w in ["/r/acme__widget/clone-y", "/r/acme__widget/clone-xy", "/s"] {
        assert!(!crate::node::clones::overlaps(Path::new(w), clone), "{w}");
    }
}

/// M2 and H1: the folder rules refused at start: a root that contains the
/// workspace or the records folder, clone and session roots that contain
/// one another, records inside the workspace, clone roots without records.
#[tokio::test]
async fn the_folder_rules_are_checked_at_start() {
    let d = tempfile::tempdir().unwrap();
    let b = d.path().canonicalize().unwrap();
    let ws = b.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let s = |p: PathBuf| p.to_string_lossy().into_owned();
    let cfg = |clone: Vec<String>, sess: Vec<String>, rec: Option<String>| {
        let mut c = crate::config::NodesConfig::default();
        c.clone_roots = clone;
        c.workdir_roots = sess;
        c.clone_records_dir = rec;
        c
    };
    let ok = cfg(vec![s(b.join("clones"))], vec![s(b.join("dev"))], Some(s(b.join("records"))));
    crate::node::clones::check_folders(&ok, &ws).unwrap();
    for (name, bad) in [
        ("clone root contains the workspace", cfg(vec![s(b.clone())], vec![], Some(s(b.join("..").join("records"))))),
        ("session root contains the workspace", cfg(vec![], vec![s(b.clone())], None)),
        ("clone root contains the records", cfg(vec![s(b.join("clones"))], vec![], Some(s(b.join("clones/records"))))),
        ("session root contains the records", cfg(vec![s(b.join("clones"))], vec![s(b.join("dev"))], Some(s(b.join("dev/records"))))),
        ("session root contains the clone root", cfg(vec![s(b.join("dev/clones"))], vec![s(b.join("dev"))], Some(s(b.join("records"))))),
        ("clone root contains the session root", cfg(vec![s(b.join("clones"))], vec![s(b.join("clones/dev"))], Some(s(b.join("records"))))),
        ("records in the workspace", cfg(vec![s(b.join("clones"))], vec![], Some(s(ws.join("records"))))),
        ("clone roots without records", cfg(vec![s(b.join("clones"))], vec![], None)),
    ] {
        assert!(crate::node::clones::check_folders(&bad, &ws).is_err(), "{name}");
    }
    // The daemon refuses to serve with such settings.
    let signer = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
    let (state, _) = test_node_cfg(&ws, &ws, &signer, 1, true, |c| {
        c.clone_roots = vec![s(b.join("clones"))];
        c.clone_records_dir = Some(s(b.join("clones/records")));
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    // Without the check the daemon would serve and never return: a time
    // limit makes that a failure instead of a hang.
    let served = tokio::time::timeout(Duration::from_secs(10), crate::node::server::serve(state, listener, std::future::pending())).await;
    assert!(matches!(served, Ok(Err(_))), "the daemon did not refuse to start");
}

/// M2: a route never acts on a path from the record: a record edited to
/// name another folder (with that folder's device and inode) makes delete
/// refuse; the other folder stays.
#[tokio::test]
async fn an_edited_record_cannot_point_a_route_elsewhere() {
    use std::os::unix::fs::MetadataExt;
    let p = primary().await;
    let n = node(true).await;
    let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
    let victim = n.root.join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("keep.txt"), "keep").unwrap();
    let meta = std::fs::metadata(&victim).unwrap();
    let rec_file = n.records.join(format!("{}.json", c.clone_id));
    let mut rec: serde_json::Value = serde_json::from_slice(&std::fs::read(&rec_file).unwrap()).unwrap();
    rec["path"] = serde_json::json!(victim.to_string_lossy());
    rec["dev"] = serde_json::json!(meta.dev());
    rec["ino"] = serde_json::json!(meta.ino());
    std::fs::write(&rec_file, serde_json::to_vec(&rec).unwrap()).unwrap();
    assert!(delete_clone(&n.client, &c).await.is_err());
    assert!(victim.join("keep.txt").is_file(), "delete removed a folder the record named");
    assert!(PathBuf::from(&c.path).is_dir());
    // The records folder is the daemon's own (0700).
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&n.records).unwrap().permissions().mode() & 0o777, 0o700);
}

/// M1: a bundle whose pack inflates past the limits (objects the commit
/// does not need) or holds more objects than the limits allow is refused,
/// and nothing enters the mirror.
#[tokio::test]
async fn a_pack_over_the_inflated_limits_is_refused() {
    let p = primary().await;
    let f = Forge::new(&p, "node.git");
    let b = f.blob("new file");
    let tree = f.tree_plus(&p.base, &format!("100644 blob {b}\tb.txt"));
    let c = f.commit(&tree, &p.base, &spec().message);
    let (s, l) = (spec(), limits());
    let before = object_files(&p.mirror);
    // 20 blobs of 900 KB of zeros: each under the per-file limit (1 MiB),
    // 18 MB in all against a total of 8 MiB; the pack is a few KB.
    let mut junk = Vec::new();
    for i in 0..20 {
        junk.push(f.git(&format!("head -c 900000 /dev/zero | tr '\\0' '{}' | git hash-object -w --stdin", (b'a' + i) as char)));
    }
    let pack_of = |extra: &[String], out: &Path| {
        let mut ids = vec![c.clone(), tree.clone(), b.clone()];
        ids.extend(extra.iter().cloned());
        std::fs::write(f.git_dir.join("ids"), ids.join("\n") + "\n").unwrap();
        f.git("git pack-objects --stdout < ids > pack.out");
        let mut data = format!("# v2 git bundle\n-{} base\n{c} refs/nucleus/item-9\n\n", p.base).into_bytes();
        data.extend(std::fs::read(f.git_dir.join("pack.out")).unwrap());
        std::fs::write(out, data).unwrap();
    };
    let out = p.root.join("bomb.bundle");
    pack_of(&junk, &out);
    assert!(std::fs::metadata(&out).unwrap().len() < 1 << 20, "the test bundle is small");
    let e = verify_and_install(&p.mirror, &p.remote, &out, &exp(&p, &c, &s, &l)).await.unwrap_err();
    assert!(format!("{e:#}").contains("inflate to more"), "{e:#}");
    // More objects than the limits allow (max_files 3: at most 22).
    let few = ImportLimits { max_files: 3, ..limits() };
    let mut many = Vec::new();
    for i in 0..30 {
        many.push(f.blob(&format!("small {i}")));
    }
    let out = p.root.join("many.bundle");
    pack_of(&many, &out);
    let e = verify_and_install(&p.mirror, &p.remote, &out, &exp(&p, &c, &s, &few)).await.unwrap_err();
    assert!(format!("{e:#}").contains("objects, more than"), "{e:#}");
    assert_eq!(object_files(&p.mirror), before);
    assert!(!has_object(&p.mirror, &c) && !scratch_left(&p.mirror));
}

/// H2: the returned commit passes exactly the local import's tree rules
/// (`git::check_tree_rules`): a case variant of `.gitmodules` at any depth,
/// too many entries, a symlink over the per-file limit.
#[tokio::test]
async fn the_returned_tree_gets_the_local_import_rules() {
    let p = primary().await;
    let f = Forge::new(&p, "node.git");
    let (s, l) = (spec(), limits());
    let before = object_files(&p.mirror);
    let modules = f.blob("[submodule \"x\"]\n\tpath = x\n\turl = https://example.invalid/x\n");
    let nested = {
        let sub = f.git(&format!("printf '100644 blob {modules}\\t.GitModules\\n' | git mktree"));
        f.tree_plus(&p.base, &format!("040000 tree {sub}\tsub"))
    };
    let link = f.blob(&"x".repeat(64));
    let cases = [
        ("top-level case variant", f.tree_plus(&p.base, &format!("100644 blob {modules}\t.GITMODULES")), limits(), "case variant of .gitmodules"),
        ("nested case variant", nested, limits(), "case variant of .gitmodules"),
        ("entries", f.tree_plus(&p.base, &format!("100644 blob {link}\tb.txt")), ImportLimits { max_entries: 3, ..limits() }, "entries"),
        ("symlink size", f.tree_plus(&p.base, &format!("120000 blob {link}\tlink")), ImportLimits { max_file_bytes: 32, ..limits() }, "per-file limit"),
    ];
    for (name, tree, lim, want) in cases {
        let c = f.commit(&tree, &p.base, &s.message);
        let out = p.root.join(format!("{}.bundle", name.replace(' ', "-")));
        f.bundle(&[("refs/nucleus/item-9", &c)], &[&p.base], &out);
        let e = verify_and_install(&p.mirror, &p.remote, &out, &exp(&p, &c, &s, &lim)).await.unwrap_err();
        assert!(format!("{e:#}").contains(want), "{name}: {e:#}");
        assert!(e.downcast_ref::<ImportRefused>().is_some(), "{name}");
    }
    let _ = l;
    assert_eq!(object_files(&p.mirror), before);
}

/// H2: the tree rules on listings git itself would not write (a `.git`
/// component in any case, a mode that is not a file, link, directory or
/// submodule), checked directly on the shared function.
#[test]
fn the_shared_tree_rules_refuse_names_and_modes() {
    let l = limits();
    let oid = "a".repeat(40);
    let rec = |mode: &str, kind: &str, size: &str, path: &str| format!("{mode} {kind} {oid} {size}\t{path}\0");
    let base = format!("100644 blob {oid}\ta.txt\0");
    let ok = rec("100644", "blob", "3", "a.txt");
    git::check_tree_rules(ok.as_bytes(), base.as_bytes(), &l).unwrap();
    for (path, mode) in [("x/.Git/config", "100644"), ("x/../y", "100644"), (".git", "100644"), ("dev", "020000"), ("sub/.gitModules", "100644")] {
        let listing = format!("{ok}{}", rec(mode, "blob", "1", path));
        assert!(git::check_tree_rules(listing.as_bytes(), base.as_bytes(), &l).is_err(), "{path} {mode}");
    }
}

/// L1: the node's run uses the main branch's one rule for a command's
/// environment (`git::run_command`: `git::COMMAND_ENV` plus the
/// repository's `env_pass`), not the daemon's environment.
#[tokio::test]
async fn the_run_gets_the_command_environment_rule() {
    let p = primary().await;
    let n = node_cmd(true, Some("env")).await;
    let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
    let r = run_in_clone(&n.client, &c, REPO, CommandKind::Tests, Duration::from_secs(10)).await.unwrap();
    assert_eq!(r.status, "passed");
    assert!(r.output.lines().any(|l| l.starts_with("PATH=")), "{}", r.output);
    assert!(!r.output.contains("CARGO_MANIFEST_DIR"), "a variable of the daemon reached the command: {}", r.output);
    for line in r.output.lines() {
        let key = line.split('=').next().unwrap_or("");
        assert!(git::COMMAND_ENV.contains(&key) || ["PWD", "SHLVL", "_", "OLDPWD", git::COMMAND_MARKER, "XDG_CACHE_HOME"].contains(&key), "{line}");
    }
    delete_clone(&n.client, &c).await.unwrap();
}

/// L2: when the ref is not at the expected old value, nothing is installed.
#[tokio::test]
async fn a_lost_compare_and_swap_installs_nothing() {
    let p = primary().await;
    let f = Forge::new(&p, "node.git");
    let b = f.blob("new file");
    let tree = f.tree_plus(&p.base, &format!("100644 blob {b}\tb.txt"));
    let c = f.commit(&tree, &p.base, &spec().message);
    let out = p.root.join("one.bundle");
    f.bundle(&[("refs/nucleus/item-9", &c)], &[&p.base], &out);
    sh(&p.mirror, &format!("git --git-dir=. update-ref refs/nucleus/run-1/item-a {}", p.base));
    let before = object_files(&p.mirror);
    let (s, l) = (spec(), limits());
    let e = verify_and_install(&p.mirror, &p.remote, &out, &exp(&p, &c, &s, &l)).await.unwrap_err();
    assert!(format!("{e:#}").contains("moved"), "{e:#}");
    assert_eq!(object_files(&p.mirror), before);
    assert!(!has_object(&p.mirror, &c));
}

/// L3: a long run holds no connection permit: with one permit, other
/// requests are served while the run goes on.
#[tokio::test]
async fn a_long_run_holds_no_connection_permit() {
    let p = primary().await;
    let command = "touch .fixture-started && while [ ! -f .fixture-finish ]; do sleep 0.05; done";
    let n = node_with(true, Some(command), |c| c.max_connections = 1).await;
    let c = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap();
    let clone = Path::new(&c.path);
    let path = format!("/v1/clones/{}/run", c.clone_id);
    n.client.post_raw(&path, serde_json::json!({"repo": REPO, "kind": "tests", "timeout_secs": 120})).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !clone.join(".fixture-started").is_file() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("the node did not start the sandboxed test command");
    n.client.health().await.unwrap();
    // The clone is busy while it runs.
    assert!(format!("{:#}", delete_clone(&n.client, &c).await.unwrap_err()).contains("run of this clone"));
    let r = run_in_clone(&n.client, &c, REPO, CommandKind::Tests, Duration::from_secs(1)).await;
    assert!(r.is_err(), "a second run while one goes on is refused");
    std::fs::write(clone.join(".fixture-finish"), b"").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if delete_clone(&n.client, &c).await.is_ok() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the run did not end");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// A new task id for a clone (P8 fix round: one clone per task).
fn fresh_task() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// P10's live-folder rule holds for the node's git starts: a clone made on
/// a node whose clone root is inside a live folder is refused there.
#[tokio::test]
async fn a_node_runs_no_git_inside_a_live_folder() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let p = primary().await;
        let n = node(true).await;
        // This test's own folder only: the registration is per process.
        git::add_live_folders(vec![n.root.clone()]);
        let e = put_clone(&n.client, &fresh_task(), &p.mirror, REPO, &p.base, None).await.unwrap_err();
        assert!(format!("{e:#}").contains("live-folder"), "{e:#}");
        assert!(std::fs::read_dir(git::repo_dir(&n.root, REPO)).map(|d| d.filter_map(|e| e.ok()).all(|e| !e.file_name().to_string_lossy().starts_with("clone-"))).unwrap_or(true));
    })
    .await
    .expect("time limit");
}
