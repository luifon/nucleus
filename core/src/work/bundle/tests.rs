//! Tests of package P4 (node clones): the control plane's verification of a
//! returned bundle, the node's clone routes, and the whole path with two
//! node daemons of a test instance.

use super::*;
use crate::node::client::tests::{client, start};
use crate::node::server::tests::test_node_roots;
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
    let remote = Remote { url: remote_git.to_string_lossy().into_owned(), gh: None };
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
    cases.push(("extra header", with_sig, None, "returned"));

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
    let d = tempfile::tempdir().unwrap();
    let base = d.path().canonicalize().unwrap();
    let (root, ws) = (base.join("roots"), base.join("ws"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
    let (state, _host) = test_node_roots(&ws, &ws, &signer, 4, test_instance, vec![root.to_string_lossy().into_owned()]);
    let state = state.with_repo_commands(cmd.map(repo_cfg).into_iter().collect());
    let addr = start(state.clone()).await;
    let client = client(addr, signer.clone(), NODE_ID, "mac").with_instance(true);
    Node { _d: d, root, ws, state, client, signer, addr }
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
        let c = put_clone(&n.client, &p.mirror, REPO, &p.base, Some("nucleus/item-1")).await.unwrap();
        let path = PathBuf::from(&c.path);
        assert!(path.starts_with(&n.root), "{}", c.path);
        assert_eq!(std::fs::read_to_string(path.join("a.txt")).unwrap(), "one\n");
        assert_eq!(sh(&path, "git rev-parse --abbrev-ref HEAD"), "nucleus/item-1");
        // The agent's work.
        std::fs::write(path.join(format!("b{k}.txt")), "built\n").unwrap();
        let ran = run_in_clone(&n.client, &c, REPO, CommandKind::Build, Duration::from_secs(60)).await.unwrap();
        assert_eq!(ran.status, "passed", "{}", ran.output);
        assert!(ran.output.contains("configured-command-ran"));
        let target = format!("refs/nucleus/run-1/item-{k}");
        let commit = collect_clone(&n.client, &p.mirror, &p.remote, &c, &s, &l, &target, None).await.unwrap().expect("a change");
        assert_eq!(sh(&p.mirror, &format!("git --git-dir=. rev-parse {target}")), commit);
        assert_eq!(sh(&p.mirror, &format!("git --git-dir=. rev-parse {commit}^")), p.base);
        assert_eq!(sh(&p.mirror, &format!("git --git-dir=. show {commit}:b{k}.txt")), "built");
        assert_eq!(sh(&p.mirror, &format!("git --git-dir=. log -1 --format=%an%n%B {commit}")), format!("{}\n{}", s.author_name, s.message));
        commits.push(commit);
        delete_clone(&n.client, &c).await.unwrap();
        assert!(!path.exists());
        assert!(std::fs::read_dir(n.ws.join("memory/node/clones")).unwrap().next().is_none(), "the record is gone");
    }
    assert_ne!(commits[0], commits[1]);

    // A second clone on the same node: the node has the base, no bundle.
    let n = &nodes[0];
    let c = put_clone(&n.client, &p.mirror, REPO, &p.base, None).await.unwrap();
    delete_clone(&n.client, &c).await.unwrap();
    // A newer base: the bundle builds on what the node's mirror has.
    advance(&mut p, "c.txt").await;
    let created = n
        .client
        .create_clone(&CloneCreate { repo: REPO.into(), base_sha: p.base.clone(), candidates: candidates(&p.mirror, &p.base).await.unwrap() })
        .await
        .unwrap();
    assert!(!created.has_base);
    assert_eq!(created.have.len(), 1, "the node holds the previous base");
    n.client.delete_clone(&created.clone_id).await.unwrap();
    let c = put_clone(&n.client, &p.mirror, REPO, &p.base, None).await.unwrap();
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
    let c = put_clone(&n.client, &p.mirror, REPO, &p.base, None).await.unwrap();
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
    let c = put_clone(&n.client, &p.mirror, REPO, &p.base, None).await.unwrap();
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
    let e = put_clone(&n.client, &p.mirror, REPO, &p.base, None).await.unwrap_err();
    assert!(format!("{e:#}").contains("symlink"), "{e:#}");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1, "nothing was made through the link");
}

/// Delete removes only the folder of its own record; a neighbour folder
/// with a clone-like name stays.
#[tokio::test]
async fn delete_removes_only_its_own_clone() {
    let p = primary().await;
    let n = node(true).await;
    let c = put_clone(&n.client, &p.mirror, REPO, &p.base, None).await.unwrap();
    let neighbour = git::repo_dir(&n.root, REPO).join(format!("clone-{}", "f".repeat(32)));
    std::fs::create_dir_all(&neighbour).unwrap();
    delete_clone(&n.client, &c).await.unwrap();
    assert!(!PathBuf::from(&c.path).exists());
    assert!(neighbour.is_dir());
    // A made-up id is not found; the neighbour stays.
    assert!(n.client.delete_clone(&"f".repeat(32)).await.is_err());
    assert!(neighbour.is_dir());
}

/// Prepare runs once (git runs in a clone only before an agent); collect,
/// run and delete wait for no session working in the clone.
#[tokio::test]
async fn prepare_runs_once_and_a_working_session_blocks_the_clone() {
    let p = primary().await;
    let n = node(true).await;
    let (s, l) = (spec(), limits());
    let c = put_clone(&n.client, &p.mirror, REPO, &p.base, None).await.unwrap();
    let again = n.client.prepare_clone(&c.clone_id, &ClonePrepare { bundle_len: 0, bundle_sha256: String::new(), branch: None }).await;
    assert!(format!("{:#}", again.unwrap_err()).contains("prepare runs once"));
    let task = "0123456789abcdef0123456789abcdef";
    let session = n
        .client
        .spawn_worker(&crate::node::SpawnWorker {
            task_id: task.into(),
            profile: "code".into(),
            workdir: Some(c.path.clone()),
            posture: crate::node::server::tests::FAKE_POSTURE.into(),
        })
        .await
        .unwrap();
    assert!(format!("{:#}", run_in_clone(&n.client, &c, REPO, CommandKind::Tests, Duration::from_secs(5)).await.unwrap_err())
        .contains("works in this clone"));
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
    let c = put_clone(&n.client, &p.mirror, REPO, &p.base, None).await.unwrap();
    for kind in [CommandKind::Build, CommandKind::Tests] {
        let r = run_in_clone(&n.client, &c, REPO, kind, Duration::from_secs(10)).await.unwrap();
        assert_eq!((r.status.as_str(), r.output.trim()), ("passed", "n=0 0=sh"));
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
        let c = put_clone(&n.client, &p.mirror, REPO, &p.base, None).await.unwrap();
        assert_eq!(run_in_clone(&n.client, &c, REPO, CommandKind::Build, Duration::from_secs(limit)).await.unwrap().status, want);
        delete_clone(&n.client, &c).await.unwrap();
    }
    // A node whose settings have no command for the repository.
    for cmd in [None, Some("  ")] {
        let n = node_cmd(true, cmd).await;
        let c = put_clone(&n.client, &p.mirror, REPO, &p.base, None).await.unwrap();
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
        let r = http
            .request(method.clone(), format!("http://{}{path}", live.addr))
            .header(crate::node::sign::HEADER_CALLER, "mac")
            .header(crate::node::sign::HEADER_INSTANCE, crate::node::sign::INSTANCE_TEST)
            .body(big.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 401, "{method} {path} at a live daemon");
        // A live caller (no statement) at a test daemon.
        let r = http
            .request(method.clone(), format!("http://{}{path}", test.addr))
            .header(crate::node::sign::HEADER_CALLER, "mac")
            .body(big.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 401, "{method} {path} from a live caller");
        // An unknown caller.
        let r = http
            .request(method.clone(), format!("http://{}{path}", test.addr))
            .header(crate::node::sign::HEADER_CALLER, "laptop")
            .header(crate::node::sign::HEADER_INSTANCE, crate::node::sign::INSTANCE_TEST)
            .body(big.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 401, "{method} {path} from an unknown caller");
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
    let req = CloneCreate { repo: REPO.into(), base_sha: "a".repeat(40), candidates: vec![] };
    assert!(as_live.create_clone(&req).await.is_err());
    assert!(live.client.create_clone(&req).await.is_err());
    for n in [&live, &test] {
        assert!(!n.ws.join("memory/node/clones").exists(), "a clone record was written");
    }
    // The same request from the matching kind is served.
    assert!(test.client.create_clone(&req).await.is_ok());
    let _ = &test.state;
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
