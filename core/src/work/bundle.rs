//! Item clones on nodes (ADR-049 §3.2, runs package P4): git bundles between
//! the control plane's mirror and a node's mirror.
//!
//! - **To the node.** The control plane bundles the base commit of an item
//!   ([`base_bundle`]), leaving out the commits the node's mirror already
//!   holds ([`candidates`] are offered, the node answers which it has).
//!   The node fetches the bundle into its own mirror ([`receive_base`]) and
//!   makes the clone with the same `prepare_clone` as the control plane,
//!   before any agent works in it.
//! - **Back from the node.** The node imports the clone's file tree into its
//!   own mirror with the same `git::import` as the control plane (the same
//!   walk, snapshot and limits) and bundles that one commit
//!   ([`commit_bundle`]).
//! - **Into the control plane's mirror.** The control plane trusts nothing
//!   the node returns. [`verify_and_install`] reads the bundle's header
//!   itself (exactly one ref and one prerequisite, the expected base),
//!   refuses a pack with more objects than the limits allow, indexes the
//!   pack into a quarantine object folder (`index-pack --strict
//!   --max-input-size`, no loose objects), reads every object's inflated
//!   size from the index and refuses one over the limits, checks the commit
//!   (one parent, only the tree, parent, author and committer headers, the
//!   configured identity and message) and applies to its tree the same rules
//!   as the local import (`git::check_tree_rules`). Only then, after the
//!   ref's old value is compared, are the objects the commit needs packed
//!   into the mirror and the ref set by compare-and-swap; the pack is
//!   removed again when that fails. A failed check removes the quarantine
//!   and changes nothing in the mirror.
//!
//! A clone runs only the build or test command of its repository from the
//! node's own settings; the control plane names the kind, never the text.
//!
//! The drivers at the end ([`put_clone`], [`collect_clone`],
//! [`run_in_clone`], [`delete_clone`]) are the control plane's calls of the
//! node routes (`crate::node::clones`). Nothing here pushes, opens a pull
//! request, comments or merges.

use super::git::{self, CommitSpec, ImportLimits, ImportRefused, Remote};
use crate::node::client::NodeClient;
use crate::node::{CloneCollect, CloneCreate, CloneLimits, ClonePrepare, CloneRan, CloneRun, CommandKind};
use anyhow::{bail, Context, Result};
use base64::Engine;
use std::path::{Path, PathBuf};
use std::time::Duration;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// Most commits offered to a node as possible prerequisites.
pub const MAX_CANDIDATES: usize = 24;
/// Raw bytes per upward part: base64 of it fits a node request body
/// (`crate::node::server::MAX_BODY_BYTES`) with room for the JSON.
pub const UPLOAD_CHUNK_BYTES: usize = 128 * 1024;
/// Raw bytes per downward part: base64 of it fits a node answer
/// (`crate::node::client::MAX_RESPONSE_BYTES`).
pub const DOWNLOAD_CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// Longest bundle header read (the signature, prerequisites and refs).
pub const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Largest bundle of a base a node accepts.
pub const MAX_BASE_BUNDLE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

macro_rules! refuse {
    ($($t:tt)*) => {
        return Err(anyhow::Error::new(ImportRefused(format!($($t)*))))
    };
}

/// Is `s` a full object id (40 or 64 lowercase hex characters)?
pub fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// The import limits as the node routes carry them.
pub fn wire_limits(l: &ImportLimits) -> CloneLimits {
    CloneLimits {
        max_files: l.max_files,
        max_file_bytes: l.max_file_bytes,
        max_total_bytes: l.max_total_bytes,
        max_ignore_bytes: l.max_ignore_bytes,
        max_entries: l.max_entries,
    }
}

pub fn import_limits(l: &CloneLimits) -> ImportLimits {
    ImportLimits {
        max_files: l.max_files,
        max_file_bytes: l.max_file_bytes,
        max_total_bytes: l.max_total_bytes,
        max_ignore_bytes: l.max_ignore_bytes,
        max_entries: l.max_entries,
    }
}

/// Largest bundle of one collected commit the control plane reads: its
/// pack holds at most the tree's new objects, compressed.
pub fn max_commit_bundle_bytes(l: &ImportLimits) -> u64 {
    l.max_total_bytes.saturating_add(64 * 1024 * 1024)
}

// ── bundle header ───────────────────────────────────────────────────────

/// A bundle's header (git's v2 or v3 format).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// `sha1` or `sha256` (v3 `@object-format`; v2 is always sha1).
    pub object_format: String,
    pub prerequisites: Vec<String>,
    /// (object id, ref name)
    pub refs: Vec<(String, String)>,
    /// Where the pack starts.
    pub pack_offset: usize,
}

/// Parse the header at the start of `data` (at most [`MAX_HEADER_BYTES`]
/// are looked at). Strict: an unknown capability, a malformed line or a
/// header without its end is refused.
pub fn parse_header(data: &[u8]) -> Result<Header> {
    let window = &data[..data.len().min(MAX_HEADER_BYTES)];
    let Some(end) = window.windows(2).position(|w| w == b"\n\n") else {
        bail!("the bundle header has no end within {MAX_HEADER_BYTES} bytes");
    };
    let text = std::str::from_utf8(&window[..end]).context("the bundle header is not UTF-8")?;
    let mut lines = text.split('\n');
    let v3 = match lines.next() {
        Some("# v2 git bundle") => false,
        Some("# v3 git bundle") => true,
        _ => bail!("not a git bundle (v2 or v3)"),
    };
    let mut h = Header { object_format: "sha1".into(), prerequisites: vec![], refs: vec![], pack_offset: end + 2 };
    let mut caps_done = !v3;
    for line in lines {
        if let Some(cap) = line.strip_prefix('@') {
            if caps_done {
                bail!("a bundle capability after the refs");
            }
            match cap.strip_prefix("object-format=") {
                Some(f @ ("sha1" | "sha256")) => h.object_format = f.to_string(),
                _ => bail!("unknown bundle capability {cap:?}"),
            }
            continue;
        }
        caps_done = true;
        if let Some(rest) = line.strip_prefix('-') {
            let oid = rest.split(' ').next().unwrap_or("");
            if !is_oid(oid) {
                bail!("a bundle prerequisite is not an object id");
            }
            h.prerequisites.push(oid.to_string());
            continue;
        }
        let (oid, name) = line.split_once(' ').context("a bundle ref line has no name")?;
        if !is_oid(oid) || name.is_empty() || name.chars().any(|c| c.is_control() || c == ' ') {
            bail!("a bundle ref line is malformed");
        }
        h.refs.push((oid.to_string(), name.to_string()));
    }
    let want = if h.object_format == "sha1" { 40 } else { 64 };
    if h.prerequisites.iter().chain(h.refs.iter().map(|r| &r.0)).any(|o| o.len() != want) {
        bail!("a bundle object id does not match the object format {}", h.object_format);
    }
    Ok(h)
}

fn read_header(path: &Path) -> Result<Header> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut buf = Vec::with_capacity(MAX_HEADER_BYTES);
    (&mut f).take(MAX_HEADER_BYTES as u64).read_to_end(&mut buf)?;
    parse_header(&buf)
}

/// The mirror's object format (`sha1` or `sha256`).
async fn object_format(mirror: &Path) -> Result<String> {
    Ok(git::mirror_ok(mirror, &["rev-parse", "--show-object-format"]).await?.trim().to_string())
}

// ── control plane: the base going out ─────────────────────────────────────

/// Commits of the mirror the node may already have: the base and its
/// first-parent ancestors at distances 1, 2, 4, … (at most
/// [`MAX_CANDIDATES`]).
pub async fn candidates(mirror: &Path, base_sha: &str) -> Result<Vec<String>> {
    if !is_oid(base_sha) {
        bail!("the base is not an object id");
    }
    let out = git::mirror_ok(mirror, &["rev-list", "--first-parent", "--max-count=8193", base_sha]).await?;
    let all: Vec<&str> = out.lines().map(str::trim).filter(|l| is_oid(l)).collect();
    let mut picked = Vec::new();
    let mut i = 0usize;
    while i < all.len() && picked.len() < MAX_CANDIDATES {
        picked.push(all[i].to_string());
        i = if i == 0 { 1 } else { i * 2 };
    }
    Ok(picked)
}

/// Write a bundle of `base_sha` to `out`, without the commits in `haves`
/// (they become its prerequisites). The ref it carries is a temporary one
/// under `refs/nucleus/transfer/`, removed again.
pub async fn base_bundle(mirror: &Path, base_sha: &str, haves: &[String], out: &Path) -> Result<()> {
    if !is_oid(base_sha) || haves.iter().any(|h| !is_oid(h)) {
        bail!("a commit of the bundle is not an object id");
    }
    let tmp = format!("refs/nucleus/transfer/{}", uuid::Uuid::new_v4().simple());
    git::mirror_ok(mirror, &["update-ref", &tmp, base_sha]).await?;
    let out_s = out.to_string_lossy().into_owned();
    let excluded: Vec<String> = haves.iter().map(|h| format!("^{h}")).collect();
    let mut args = vec!["bundle", "create", "--quiet", out_s.as_str(), tmp.as_str()];
    args.extend(excluded.iter().map(String::as_str));
    let r = git::mirror_git(mirror, &[], &args, &[]).await;
    let _ = git::mirror_git(mirror, &[], &["update-ref", "-d", &tmp], &[]).await;
    let r = r?;
    if !r.ok {
        bail!("git bundle create failed: {}", r.stderr);
    }
    Ok(())
}

// ── node: the base coming in, the commit going out ───────────────────────

/// Which of `shas` the mirror holds as commits.
pub async fn have_commits(mirror: &Path, shas: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    if !mirror.join("objects").is_dir() {
        return Ok(out);
    }
    for s in shas.iter().filter(|s| is_oid(s)).take(MAX_CANDIDATES) {
        let r = git::mirror_git(mirror, &[], &["cat-file", "-e", &format!("{s}^{{commit}}")], &[]).await?;
        if r.ok {
            out.push(s.clone());
        }
    }
    Ok(out)
}

/// Put the base from the uploaded bundle into the node's mirror under
/// `keep_ref`. The bundle must carry exactly one ref, at `base_sha`. Its
/// pack is read by `git index-pack --stdin --fix-thin --strict` into the
/// mirror's objects: a local command, so it starts through the guarded
/// start with every transport denied (`git::LOCAL_ONLY`); no fetch runs.
pub async fn receive_base(mirror: &Path, bundle: &Path, base_sha: &str, keep_ref: &str) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    let h = read_header(bundle)?;
    if h.object_format != object_format(mirror).await? {
        bail!("the bundle's object format is not the mirror's");
    }
    let [(oid, name)] = h.refs.as_slice() else { bail!("the bundle of a base must carry exactly one ref") };
    if oid != base_sha {
        bail!("the bundle's ref is not the base");
    }
    let _ = name;
    let mut pack = std::fs::File::open(bundle)?;
    pack.seek(SeekFrom::Start(h.pack_offset as u64))?;
    let gd = vec![format!("--git-dir={}", mirror.display())];
    let mut cmd = git::git_command(mirror, &gd, &["index-pack", "--stdin", "--fix-thin", "--strict"], &[])?;
    cmd.stdin(std::process::Stdio::from(pack)).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
    let out = tokio::time::timeout(Duration::from_secs(1800), cmd.output()).await.context("git index-pack timed out")??;
    if !out.status.success() {
        bail!("reading the base bundle failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    // The base and everything it reaches must now be in the mirror.
    let r = git::mirror_git(mirror, &[], &["rev-list", "--objects", "--quiet", base_sha], &[]).await?;
    if !r.ok {
        bail!("the base bundle does not make the base complete in this node's mirror: {}", r.stderr);
    }
    set_ref(mirror, keep_ref, Some(base_sha)).await
}

/// Point `name` at `sha` in the mirror (`None`: delete it).
pub async fn set_ref(mirror: &Path, name: &str, sha: Option<&str>) -> Result<()> {
    let r = match sha {
        Some(s) => git::mirror_git(mirror, &[], &["update-ref", name, s], &[]).await?,
        None => git::mirror_git(mirror, &[], &["update-ref", "-d", name], &[]).await?,
    };
    if !r.ok {
        bail!("git update-ref {name} failed: {}", r.stderr);
    }
    Ok(())
}

/// Write a bundle of the one commit at `ref_name` (on `base_sha`) to `out`.
/// Returns the commit.
pub async fn commit_bundle(mirror: &Path, ref_name: &str, base_sha: &str, out: &Path) -> Result<String> {
    let commit = git::mirror_ok(mirror, &["rev-parse", "--verify", &format!("{ref_name}^{{commit}}")]).await?.trim().to_string();
    let r = git::mirror_git(
        mirror,
        &[],
        &["bundle", "create", "--quiet", &out.to_string_lossy(), ref_name, &format!("^{base_sha}")],
        &[],
    )
    .await?;
    if !r.ok {
        bail!("git bundle create failed: {}", r.stderr);
    }
    Ok(commit)
}

// ── control plane: the commit coming back ─────────────────────────────────

/// What the control plane expects of a collected commit.
#[derive(Debug, Clone)]
pub struct Expected<'a> {
    pub base_sha: &'a str,
    /// The commit the node reported.
    pub commit: &'a str,
    pub spec: &'a CommitSpec,
    pub limits: &'a ImportLimits,
    /// The mirror ref the commit goes to.
    pub target_ref: &'a str,
    /// The ref's current value (`None`: the ref must not exist yet).
    pub old: Option<&'a str>,
}

/// Verify a bundle a node returned and, only when every check passes, put
/// the one commit into the mirror under `exp.target_ref`. Returns the
/// commit. See the module documentation for the checks. A refusal of the
/// commit's content is an [`ImportRefused`].
pub async fn verify_and_install(mirror: &Path, remote: &Remote, bundle: &Path, exp: &Expected<'_>) -> Result<String> {
    git::reset_mirror(mirror, remote).await?;
    let drivers = git::mirror_git(mirror, &[], &["config", "--get-regexp", r"^(filter|diff|merge)\.[^.]+\."], &[]).await?;
    if !drivers.stdout.trim().is_empty() {
        bail!("the mirror's configuration defines a filter, diff or merge driver");
    }
    if !is_oid(exp.base_sha) || !is_oid(exp.commit) || exp.old.is_some_and(|o| !is_oid(o)) {
        bail!("an expected commit is not an object id");
    }
    if !exp.target_ref.starts_with("refs/nucleus/") || git::check_branch_name(&exp.target_ref["refs/".len()..]).is_err() {
        bail!("{} is not a ref Nucleus keeps collected work in", exp.target_ref);
    }
    let meta = std::fs::symlink_metadata(bundle).with_context(|| format!("reading {}", bundle.display()))?;
    if !meta.is_file() {
        bail!("the bundle is not a regular file");
    }
    if meta.len() > max_commit_bundle_bytes(exp.limits) {
        refuse!("the returned bundle is larger than the import limits allow; nothing entered the mirror");
    }
    let h = read_header(bundle).map_err(|e| anyhow::Error::new(ImportRefused(format!("the returned bundle is malformed: {e:#}"))))?;
    if h.object_format != object_format(mirror).await? {
        refuse!("the returned bundle's object format is not the mirror's");
    }
    if h.prerequisites != [exp.base_sha.to_string()] {
        refuse!("the returned bundle does not build on exactly the expected base");
    }
    let [(oid, _)] = h.refs.as_slice() else { refuse!("the returned bundle carries {} refs, not one", h.refs.len()) };
    if oid != exp.commit {
        refuse!("the returned bundle's ref is not the reported commit");
    }
    let q = mirror.join(format!("{}q-{}", git::SCRATCH_PREFIX, uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(q.join("objects"))?;
    let r = verify_in(mirror, bundle, &h, exp, &q).await;
    let _ = std::fs::remove_dir_all(&q);
    r
}

/// Most objects a returned pack may hold: the commit, and at most one tree
/// and one blob per file within the limits.
pub fn max_objects(l: &ImportLimits) -> u64 {
    (l.max_files as u64).saturating_mul(2).saturating_add(16)
}

/// Read the object count from a pack's 12-byte header (`PACK`, version 2
/// or 3, count).
fn pack_object_count(head: &[u8]) -> Result<u64> {
    if head.len() < 12 || &head[..4] != b"PACK" || !matches!(u32::from_be_bytes([head[4], head[5], head[6], head[7]]), 2 | 3) {
        bail!("the returned bundle holds no git pack");
    }
    Ok(u32::from_be_bytes([head[8], head[9], head[10], head[11]]) as u64)
}

async fn verify_in(mirror: &Path, bundle: &Path, h: &Header, exp: &Expected<'_>, q: &Path) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    use tokio::io::AsyncWriteExt;
    let objects = q.join("objects");
    let objects_s = objects.to_string_lossy().into_owned();
    let mirror_objects = mirror.join("objects").to_string_lossy().into_owned();
    let env = [("GIT_OBJECT_DIRECTORY", objects_s.as_str()), ("GIT_ALTERNATE_OBJECT_DIRECTORIES", mirror_objects.as_str())];
    let gd = vec![format!("--git-dir={}", mirror.display())];

    // The object count, from the pack header, before git reads the pack.
    let mut pack = std::fs::File::open(bundle)?;
    pack.seek(SeekFrom::Start(h.pack_offset as u64))?;
    let mut head = [0u8; 12];
    (&mut pack).take(12).read_exact(&mut head).map_err(|_| anyhow::Error::new(ImportRefused("the returned bundle holds no git pack".into())))?;
    let count = pack_object_count(&head).map_err(|e| anyhow::Error::new(ImportRefused(format!("{e:#}"))))?;
    if count > max_objects(exp.limits) {
        refuse!("the returned pack holds {count} objects, more than the import limits allow; nothing entered the mirror");
    }
    pack.seek(SeekFrom::Start(h.pack_offset as u64))?;

    // Index the pack into the quarantine: git writes the pack itself (its
    // compressed bytes, at most `--max-input-size`), not inflated loose
    // objects; `--strict` runs fsck on every object; `--fix-thin` adds the
    // delta bases from the mirror; objects above `core.bigFileThreshold`
    // are streamed, not held in memory.
    let big = format!("core.bigFileThreshold={}", exp.limits.max_file_bytes.max(1));
    let max_input = format!("--max-input-size={}", max_commit_bundle_bytes(exp.limits));
    let mut pre = gd.clone();
    pre.extend(["-c".to_string(), big]);
    let mut cmd = git::git_command(mirror, &pre, &["index-pack", "--stdin", "--fix-thin", "--strict", &max_input], &env)?;
    cmd.stdin(std::process::Stdio::from(pack)).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let out = tokio::time::timeout(Duration::from_secs(600), cmd.output()).await.context("git index-pack timed out")??;
    if !out.status.success() {
        refuse!("the returned objects failed git's checks: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let pack_hash = String::from_utf8_lossy(&out.stdout).split_whitespace().last().unwrap_or("").to_string();
    let idx = objects.join("pack").join(format!("pack-{pack_hash}.idx"));
    if !is_oid(&pack_hash) || !idx.is_file() {
        bail!("git index-pack wrote no index");
    }

    // Every object's inflated size, from the index, before any other git
    // command reads an object: blobs within the per-file and total limits,
    // trees and the commit within the listing limit, no tag.
    let idx_file = std::fs::File::open(&idx)?;
    let mut cmd = git::git_command(mirror, &gd, &["show-index"], &env)?;
    cmd.stdin(std::process::Stdio::from(idx_file)).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let listed = tokio::time::timeout(Duration::from_secs(120), cmd.output()).await.context("git show-index timed out")??;
    if !listed.status.success() {
        bail!("git show-index failed: {}", String::from_utf8_lossy(&listed.stderr).trim());
    }
    let ids: Vec<String> =
        String::from_utf8_lossy(&listed.stdout).lines().filter_map(|l| l.split_whitespace().nth(1)).filter(|o| is_oid(o)).map(str::to_string).collect();
    if ids.len() as u64 > max_objects(exp.limits) {
        refuse!("the returned pack holds more objects than the import limits allow; nothing entered the mirror");
    }
    let mut cmd = git::git_command(mirror, &gd, &["cat-file", "--batch-check=%(objectname) %(objecttype) %(objectsize)"], &env)?;
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().context("running git cat-file")?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    let input = format!("{}\n", ids.join("\n"));
    let writer = async move {
        let r = stdin.write_all(input.as_bytes()).await;
        drop(stdin);
        r
    };
    let (w, sizes) = tokio::join!(writer, tokio::time::timeout(Duration::from_secs(120), child.wait_with_output()));
    w?;
    let sizes = sizes.context("git cat-file timed out")??;
    let (mut blobs, mut others) = (0u64, 0u64);
    let other_cap = git::tree_listing_cap(exp.limits) as u64;
    for line in String::from_utf8_lossy(&sizes.stdout).lines() {
        let mut f = line.split(' ');
        let (Some(_), Some(kind), Some(size)) = (f.next(), f.next(), f.next().and_then(|s| s.parse::<u64>().ok())) else {
            bail!("unexpected git cat-file output");
        };
        match kind {
            "blob" => {
                if size > exp.limits.max_file_bytes {
                    refuse!("a returned object is larger than the per-file limit of {} bytes; nothing entered the mirror", exp.limits.max_file_bytes);
                }
                blobs = blobs.saturating_add(size);
            }
            "tree" | "commit" => others = others.saturating_add(size),
            _ => refuse!("the returned pack holds a {kind} object; nothing entered the mirror"),
        }
        if blobs > exp.limits.max_total_bytes || others > other_cap {
            refuse!("the returned objects inflate to more than the import limits allow; nothing entered the mirror");
        }
    }

    // The commit itself.
    let Some(raw) = git::run_capped(mirror, &gd, &["cat-file", "commit", exp.commit], &env, 1 << 20).await? else {
        refuse!("the returned commit is larger than a Nucleus commit can be");
    };
    let tree = check_commit(&raw, exp.base_sha, exp.spec)?;

    // The tree: the same rules as the local import (`git::check_tree_rules`).
    let cap = git::tree_listing_cap(exp.limits);
    let Some(new_listing) = git::run_capped(mirror, &gd, &["ls-tree", "-r", "-t", "-l", "-z", &tree], &env, cap).await? else {
        refuse!("the returned tree lists more than the import limits allow; nothing entered the mirror");
    };
    let Some(base_listing) = git::run_capped(mirror, &gd, &["ls-tree", "-r", "-z", exp.base_sha], &env, cap.saturating_mul(2)).await? else {
        refuse!("the base tree lists more than the import limits allow; nothing entered the mirror");
    };
    git::check_tree_rules(&new_listing, &base_listing, exp.limits)?;

    // Every object the commit needs is present (in the quarantine or the
    // mirror); only those enter the mirror.
    let Some(needed) = git::run_capped(mirror, &gd, &["rev-list", "--objects", exp.commit, &format!("^{}", exp.base_sha)], &env, cap.saturating_mul(2)).await?
    else {
        refuse!("the returned commit needs more objects than the import limits allow");
    };
    let mut needed: Vec<String> =
        String::from_utf8_lossy(&needed).lines().filter_map(|l| l.split(' ').next()).filter(|o| is_oid(o)).map(str::to_string).collect();
    needed.sort();
    needed.dedup();

    // The ref's old value is checked before any object is installed, and
    // the installed pack is removed again when the compare-and-swap fails.
    let now = git::mirror_git(mirror, &[], &["rev-parse", "--verify", "--quiet", exp.target_ref], &[]).await?;
    let current = now.ok.then(|| now.stdout.trim().to_string());
    if current.as_deref() != exp.old {
        bail!("{} moved while the commit was verified", exp.target_ref);
    }
    let installed = git::install_pack_of(mirror, &objects, &needed).await?;
    let zero = "0".repeat(exp.base_sha.len());
    let old = exp.old.unwrap_or(&zero);
    let r = git::mirror_git(mirror, &[], &["update-ref", exp.target_ref, exp.commit, old], &[]).await;
    if !matches!(&r, Ok(o) if o.ok) {
        // The index first: git ignores a pack without one.
        for f in installed.iter().rev() {
            let _ = std::fs::remove_file(f);
        }
        let why = match r {
            Ok(o) => o.stderr,
            Err(e) => format!("{e:#}"),
        };
        bail!("{} moved while the commit was verified: {why}", exp.target_ref);
    }
    Ok(exp.commit.to_string())
}

/// Check a raw commit object: exactly the headers `tree`, one `parent`
/// (`base_sha`), `author` and `committer` (both `spec`'s identity), and
/// `spec`'s message. Returns the tree. Pure.
pub fn check_commit(raw: &[u8], base_sha: &str, spec: &CommitSpec) -> Result<String> {
    let Some(split) = raw.windows(2).position(|w| w == b"\n\n") else { refuse!("the returned commit has no message") };
    let Ok(head) = std::str::from_utf8(&raw[..split]) else { refuse!("the returned commit's headers are not UTF-8") };
    let message = &raw[split + 2..];
    let lines: Vec<&str> = head.split('\n').collect();
    let [tree, parent, author, committer] = lines.as_slice() else {
        refuse!("the returned commit has {} header lines, not tree, one parent, author and committer", lines.len());
    };
    let Some(tree) = tree.strip_prefix("tree ").filter(|t| is_oid(t)) else { refuse!("the returned commit's first header is not its tree") };
    if parent.strip_prefix("parent ") != Some(base_sha) {
        refuse!("the returned commit's parent is not the expected base");
    }
    let ident_ok = |line: &str, key: &str| -> bool {
        let Some(rest) = line.strip_prefix(key) else { return false };
        let want = format!("{} <{}> ", spec.author_name, spec.author_email);
        let Some(when) = rest.strip_prefix(&want) else { return false };
        let mut w = when.split(' ');
        matches!((w.next(), w.next(), w.next()), (Some(ts), Some(tz), None)
            if !ts.is_empty() && ts.chars().all(|c| c.is_ascii_digit())
            && tz.len() == 5 && (tz.starts_with('+') || tz.starts_with('-')) && tz[1..].chars().all(|c| c.is_ascii_digit()))
    };
    if !ident_ok(author, "author ") || !ident_ok(committer, "committer ") {
        refuse!("the returned commit's author or committer is not the configured identity");
    }
    let want_msg = if spec.message.ends_with('\n') { spec.message.clone() } else { format!("{}\n", spec.message) };
    if message != want_msg.as_bytes() {
        refuse!("the returned commit's message is not the code-owned message");
    }
    Ok(tree.to_string())
}

// ── the control plane's calls of the node routes ─────────────────────────

/// A clone the control plane made on a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeClone {
    pub node: String,
    pub clone_id: String,
    /// The clone's folder on the node (the working directory of its tasks).
    pub path: String,
    pub base_sha: String,
}

/// A bundle file in a private temporary directory.
struct TempBundle {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn temp_bundle() -> Result<TempBundle> {
    let dir = tempfile::Builder::new().prefix("nucleus-bundle-").tempdir()?;
    let path = dir.path().join("x.bundle");
    Ok(TempBundle { _dir: dir, path })
}

fn sha256_file(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Make a clone of `repo` at `base_sha` on the client's node: reserve it,
/// send the bundle of the base (only what the node's mirror lacks), and
/// have the node make the clone (with `branch` created at the base when
/// given). The base must be in `mirror`.
pub async fn put_clone(client: &NodeClient, task_id: &str, mirror: &Path, repo: &str, base_sha: &str, branch: Option<&str>) -> Result<NodeClone> {
    git::check_repo_name(repo)?;
    if let Some(b) = branch {
        git::check_branch_name(b)?;
    }
    let want = crate::node::clone_id_for_task(task_id).context("a clone is made for a task; the task id is not one")?;
    let cands = candidates(mirror, base_sha).await?;
    let created = client
        .create_clone(&CloneCreate { task_id: task_id.to_string(), repo: repo.to_string(), base_sha: base_sha.to_string(), candidates: cands.clone() })
        .await?;
    if created.clone_id != want {
        let _ = client.delete_clone(&created.clone_id).await;
        bail!("node {} named the clone {}, not the id of task {task_id}", client.node(), created.clone_id);
    }
    let id = created.clone_id.clone();
    let work = async {
        let haves: Vec<String> = created.have.iter().filter(|h| cands.contains(h)).cloned().collect();
        let (len, sha) = if created.has_base || haves.iter().any(|h| h == base_sha) {
            (0, String::new())
        } else {
            let b = temp_bundle()?;
            base_bundle(mirror, base_sha, &haves, &b.path).await?;
            upload(client, &id, &b.path).await?;
            (std::fs::metadata(&b.path)?.len(), sha256_file(&b.path)?)
        };
        let prepared = client
            .prepare_clone(&id, &ClonePrepare { bundle_len: len, bundle_sha256: sha, branch: branch.map(str::to_string) })
            .await?;
        if prepared.base_sha != base_sha || prepared.path != created.path {
            bail!("node {} made the clone at another base or folder than requested", client.node());
        }
        Ok(NodeClone { node: client.node().to_string(), clone_id: id.clone(), path: created.path.clone(), base_sha: base_sha.to_string() })
    };
    match work.await {
        Ok(c) => Ok(c),
        Err(e) => {
            let _ = client.delete_clone(&id).await;
            Err(e)
        }
    }
}

async fn upload(client: &NodeClient, id: &str, path: &Path) -> Result<()> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut offset = 0u64;
    let mut buf = vec![0u8; UPLOAD_CHUNK_BYTES];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        client.upload_chunk(id, offset, &B64.encode(&buf[..n])).await?;
        offset += n as u64;
    }
}

/// Collect the clone: the node imports its file tree as one commit on the
/// clone's base with `spec`, and the commit is verified and put into
/// `mirror` under `target_ref` (old value `old`). Returns the commit, or
/// `None` when the tree equals the base. A refusal by the node's import or
/// by the verification is an [`ImportRefused`]; the mirror is unchanged.
#[allow(clippy::too_many_arguments)]
pub async fn collect_clone(
    client: &NodeClient,
    mirror: &Path,
    remote: &Remote,
    clone: &NodeClone,
    spec: &CommitSpec,
    limits: &ImportLimits,
    target_ref: &str,
    old: Option<&str>,
) -> Result<Option<String>> {
    let got = client
        .collect_clone(
            &clone.clone_id,
            &CloneCollect {
                author_name: spec.author_name.clone(),
                author_email: spec.author_email.clone(),
                message: spec.message.clone(),
                limits: wire_limits(limits),
            },
        )
        .await?;
    if let Some(why) = got.refused {
        return Err(anyhow::Error::new(ImportRefused(format!("node {}: {why}", clone.node))));
    }
    let Some(commit) = got.commit else { return Ok(None) };
    if !is_oid(&commit) {
        bail!("node {} reported a commit that is not an object id", clone.node);
    }
    if got.bundle_len > max_commit_bundle_bytes(limits) {
        refuse!("node {}'s bundle is larger than the import limits allow; nothing entered the mirror", clone.node);
    }
    let b = temp_bundle()?;
    download(client, &clone.clone_id, got.bundle_len, &b.path).await?;
    if sha256_file(&b.path)? != got.bundle_sha256 {
        bail!("node {}'s bundle does not match the digest it reported", clone.node);
    }
    let exp = Expected { base_sha: &clone.base_sha, commit: &commit, spec, limits, target_ref, old };
    verify_and_install(mirror, remote, &b.path, &exp).await.map(Some)
}

async fn download(client: &NodeClient, id: &str, len: u64, path: &Path) -> Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut offset = 0u64;
    loop {
        let c = client.download_chunk(id, offset).await?;
        if c.offset != offset {
            bail!("node answered a bundle part at another offset");
        }
        let data = B64.decode(c.data.as_bytes()).context("a bundle part is not base64")?;
        if data.len() > DOWNLOAD_CHUNK_BYTES || offset + data.len() as u64 > len {
            bail!("node answered more bundle bytes than it reported");
        }
        f.write_all(&data)?;
        offset += data.len() as u64;
        if c.last || data.is_empty() {
            break;
        }
    }
    if offset != len {
        bail!("node answered {offset} bundle bytes, not the {len} it reported");
    }
    Ok(())
}

/// Run the build or test command of the clone's repository in the clone.
/// The control plane sends no command text: the node reads the command for
/// `repo` and `kind` from its own settings.
pub async fn run_in_clone(client: &NodeClient, clone: &NodeClone, repo: &str, kind: CommandKind, timeout: Duration) -> Result<CloneRan> {
    let r = client
        .run_in_clone(&clone.clone_id, &CloneRun { repo: repo.to_string(), kind, timeout_secs: timeout.as_secs().max(1) })
        .await?;
    if !matches!(r.status.as_str(), "passed" | "failed" | "timeout") {
        bail!("node {} answered an unknown run status", clone.node);
    }
    Ok(r)
}

/// Delete the clone on the node (only the clone this route created).
pub async fn delete_clone(client: &NodeClient, clone: &NodeClone) -> Result<crate::node::client::Deleted> {
    client.delete_clone(&clone.clone_id).await
}

/// The commit `name` points to in the mirror, if it exists.
pub async fn ref_commit(mirror: &Path, name: &str) -> Result<Option<String>> {
    let r = git::mirror_git(mirror, &[], &["rev-parse", "-q", "--verify", &format!("{name}^{{commit}}")], &[]).await?;
    Ok(r.ok.then(|| r.stdout.trim().to_string()))
}

#[cfg(test)]
mod tests;
