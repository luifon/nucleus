//! The first standalone Mac cutover has a manual, whole-workspace return.
//! The install calls capture while its writer stop and process gate hold.

use crate::{
    deps::Deps,
    install,
    store::{self, Layout},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[cfg(target_os = "macos")]
mod macos_files;

#[derive(Debug, Clone)]
pub struct Request {
    pub path: PathBuf,
    pub agents: PathBuf,
    pub prefix: String,
    pub external_stores: Vec<PathBuf>,
    pub stop_tmux: bool,
    pub user_files: Vec<PathBuf>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u8,
    workspace: PathBuf,
    agents: PathBuf,
    prefix: String,
    loaded: Vec<String>,
    external_stores: Vec<PathBuf>,
    archive_sha256: String,
    #[serde(default)]
    contents_sha256: Option<String>,
    #[serde(default)]
    user_files: Vec<PathBuf>,
    #[serde(default)]
    recovery_sha256: Option<String>,
    #[serde(default)]
    test_instance: bool,
    #[serde(default)]
    disabled_overrides: std::collections::BTreeMap<String, bool>,
}

pub fn user_files(root: &Path) -> Result<Vec<PathBuf>> {
    if nucleus_core::instance::marked_test(root) {
        // The isolated equivalents all live in the captured workspace.
        return Ok(Vec::new());
    }
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).canonicalize()?;
    let state = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty())
        .map(PathBuf::from).unwrap_or_else(|| home.join(".local/state"));
    let approval = nucleus_core::config::load_approvals_strict(root)?;
    let dashboard = &approval.dashboard;
    let totp = nucleus_core::approvals::totp::expand(&dashboard.totp_secret_file);
    let passkeys = nucleus_core::approvals::passkey::Store::from_config(dashboard).path;
    let mut paths: Vec<_> = [
        ".claude/settings.json",
        ".local/share/nucleus/hooks/approvals-hook.sh",
        ".local/share/nucleus/hooks/approvals-pre-push",
        ".local/share/nucleus/hooks/nucleus-approvals",
        ".local/share/nucleus/hooks/instance-root",
        ".local/share/nucleus/hooks/delete-guard.sh",
        ".local/share/nucleus/hooks/delete-guard",
        ".config/nucleus/approvals-key",
        ".config/nucleus/approvals-settings.seal",
        ".config/nucleus/approved-files",
        ".config/nucleus/delete-guard.toml",
        ".config/nucleus/sandbox/interactive.json",
    ].into_iter().map(|path| home.join(path)).chain([state.join("nucleus/delete-guard")]).collect();
    // Record per-user authenticator state used by resealing. A separate
    // login service's system-owned enrollment belongs to that service.
    let sidecars = |path: &Path, extensions: &[&str]| {
        extensions.iter().map(|extension| {
            let mut side = path.as_os_str().to_os_string();
            side.push(format!(".{extension}"));
            PathBuf::from(side)
        }).collect::<Vec<_>>()
    };
    for path in [totp.clone(), passkeys.clone()]
        .into_iter().chain(sidecars(&totp, &["state"])).chain(sidecars(&passkeys, &["lock", "tmp"]))
        .chain([
            nucleus_core::approvals::device::key_path(&dashboard.totp_secret_file),
            nucleus_core::approvals::device::epoch_path(&dashboard.totp_secret_file),
        ]) {
        if path.starts_with(&home) && !path.starts_with(root) {
            paths.push(path);
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Never use a redirected workspace, external store, or home destination.
/// A previously present destination may be missing on retry.
fn check_destination(path: &Path) -> Result<()> {
    use std::path::Component;
    ensure!(path.is_absolute() && path.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_))),
        "invalid checkpoint destination {}", path.display());
    for part in path.ancestors() {
        match fs::symlink_metadata(part) {
            Ok(md) => ensure!(!md.is_symlink(), "checkpoint destination traverses a symbolic link: {}", part.display()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("inspecting {}", part.display())),
        }
    }
    Ok(())
}

fn copy_entry(source: &Path, dest: &Path) -> Result<()> {
    check_destination(source)?;
    check_destination(dest)?;
    match fs::symlink_metadata(source) {
        Ok(md) if md.is_dir() => {
            #[cfg(target_os = "macos")]
            macos_files::check_access_metadata(source)?;
            fs::create_dir_all(dest)?;
            rsync(source, dest, &[], false)?;
            copy_ownership(dest, &md)?;
            #[cfg(target_os = "macos")]
            macos_files::set_attributes(dest, &macos_files::attributes(source)?)?;
            fs::set_permissions(dest, md.permissions())?;
            rsync(source, dest, &[], true)
        }
        Ok(md) if md.is_file() => {
            let parent = dest.parent().context("checkpoint file has no parent")?;
            fs::create_dir_all(parent)?;
            let scratch = private_tempdir(".return-file-", parent)?;
            let file = scratch.path().join("file");
            fs::copy(source, &file)?;
            copy_ownership(&file, &md)?;
            #[cfg(target_os = "macos")]
            {
                macos_files::check_access_metadata(source)?;
                macos_files::preserve_sparse_copy(source, &file, &md)?;
                macos_files::set_attributes(&file, &macos_files::attributes(source)?)?;
            }
            fs::File::open(&file)?.sync_all()?;
            fs::rename(&file, dest)?;
            store::sync_dir(parent)?;
            ensure!(
                store::sha256_file(source)? == store::sha256_file(dest)?
                    && (fs::metadata(dest)?.mode() & 0o7777) == (md.mode() & 0o7777),
                "restored file differs from its checkpoint: {}", dest.display()
            );
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            match fs::symlink_metadata(dest) {
                Ok(md) if md.is_dir() => fs::remove_dir_all(dest)?,
                Ok(_) => fs::remove_file(dest)?,
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            Ok(())
        }
        Ok(_) => bail!("checkpoint cannot copy special file {}", source.display()),
        Err(error) => Err(error.into()),
    }
}

fn copy_ownership(path: &Path, source: &fs::Metadata) -> Result<()> {
    let dest = fs::symlink_metadata(path)?;
    if (source.uid(), source.gid()) != (dest.uid(), dest.gid()) {
        let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        if unsafe { libc::lchown(name.as_ptr(), source.uid(), source.gid()) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("preserving ownership of {}", path.display()));
        }
    }
    Ok(())
}

pub fn location(root: &Path, path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .context("checkpoint must name a new folder")?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let path = parent.canonicalize()?.join(name);
    ensure!(
        !path.starts_with(root) && !root.starts_with(&path),
        "checkpoint must be outside the workspace"
    );
    Ok(path)
}

pub fn external_stores(
    root: &Path,
    checkpoint: &Path,
    agents: &Path,
    paths: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .and_then(|p| p.canonicalize().ok());
    let mut stores: Vec<PathBuf> = Vec::new();
    for path in paths {
        let real = path
            .canonicalize()
            .with_context(|| format!("resolving writable store {}", path.display()))?;
        if real.starts_with(root) {
            continue;
        }
        ensure!(
            real.is_dir()
                && !root.starts_with(&real)
                && !checkpoint.starts_with(&real)
                && !real.starts_with(checkpoint)
                && !agents.starts_with(&real)
                && !real.starts_with(agents)
                && home.as_ref() != Some(&real)
                && !stores
                    .iter()
                    .any(|other| real.starts_with(other) || other.starts_with(&real)),
            "unsafe or overlapping checkpoint store {}",
            real.display()
        );
        ensure!(
            fs::metadata(&real)?.uid() == unsafe { libc::geteuid() },
            "checkpoint store must be owned by the operator: {}",
            real.display()
        );
        stores.push(real);
    }
    Ok(stores)
}

fn private_tempdir(prefix: &str, parent: &Path) -> Result<tempfile::TempDir> {
    Ok(tempfile::Builder::new()
        .prefix(prefix)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?)
}

fn bytes_needed(root: &Path, filters: &[String]) -> Result<u64> {
    let mut identities = std::collections::HashSet::new();
    let mut bytes = 4096u64;
    visit(root, filters, &mut |path, md| {
        if identities.insert((md.dev(), md.ino())) {
            #[cfg(target_os = "macos")]
            let size = macos_files::copy_budget(path, md)?;
            #[cfg(not(target_os = "macos"))]
            let size = { let _ = path; md.blocks().saturating_mul(512) };
            bytes = bytes.saturating_add(4096).saturating_add(size);
        }
        Ok(())
    })?;
    Ok(bytes)
}

fn check_space(path: &Path, needed: u64, operation: &str) -> Result<()> {
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(name.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("checking free space for {}", path.display()));
    }
    let stat = unsafe { stat.assume_init() };
    let available = u64::from(stat.f_frsize).saturating_mul(u64::from(stat.f_bavail));
    println!("{operation} needs {needed} bytes in {} ({available} available)", path.display());
    ensure!(available >= needed, "insufficient disk space for {operation} in {}", path.display());
    Ok(())
}

fn publish(staging: &Path, final_path: &Path) -> Result<()> {
    let from = std::ffi::CString::new(staging.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(final_path.as_os_str().as_bytes())?;
    #[cfg(target_os = "macos")]
    let status = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(target_os = "linux")]
    let status = unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) };
    if status != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("publishing {}", final_path.display()));
    }
    Ok(())
}

fn command(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd.output().with_context(|| format!("running {cmd:?}"))?;
    ensure!(
        out.status.success(),
        "{cmd:?} failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

fn rsync(src: &Path, dest: &Path, filters: &[String], verify: bool) -> Result<()> {
    if verify {
        ensure!(
            contents_sha256(src, filters)? == contents_sha256(dest, filters)?,
            "checkpoint verification found different contents between {} and {}",
            src.display(),
            dest.display()
        );
        return Ok(());
    }
    let mut cmd = Command::new("/usr/bin/rsync");
    cmd.args(["-aS", "--hard-links", "--delete", "--checksum"]);
    command(cmd.args(filters).arg("--").arg(src.join(".")).arg(dest.join(".")))?;
    #[cfg(target_os = "macos")]
    visit(src, filters, &mut |path, md| {
        let dest = dest.join(path.strip_prefix(src)?);
        macos_files::preserve_sparse_copy(path, &dest, md)?;
        macos_files::set_attributes(&dest, &macos_files::attributes(path)?)
    })?;
    Ok(())
}

fn excluded(relative: &Path, is_dir: bool, filters: &[String]) -> bool {
    let relative = relative.as_os_str().as_bytes();
    filters
        .iter()
        .find(|filter| {
            if let Some(name) = filter.strip_prefix("--include=") {
                return relative == name.as_bytes();
            }
            let name = filter.strip_prefix("--exclude=").unwrap();
            name == "*" || name.strip_prefix('/').is_some_and(|name| {
                if let Some(name) = name.strip_suffix('/') {
                    is_dir && relative == name.as_bytes()
                } else {
                    relative == name.as_bytes()
                }
            })
        })
        .is_some_and(|filter| filter.starts_with("--exclude="))
}

fn visit(root: &Path, filters: &[String], action: &mut impl FnMut(&Path, &fs::Metadata) -> Result<()>) -> Result<()> {
    fn walk(root: &Path, dir: &Path, filters: &[String], action: &mut impl FnMut(&Path, &fs::Metadata) -> Result<()>) -> Result<()> {
        let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_unstable_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let md = entry.metadata()?;
            if !excluded(path.strip_prefix(root)?, md.is_dir(), filters) {
                action(&path, &md)?;
                if md.is_dir() {
                    walk(root, &path, filters, action)?;
                }
            }
        }
        Ok(())
    }
    walk(root, root, filters, action)
}

fn validate_live_links(root: &Path, external: &[PathBuf]) -> Result<()> {
    use std::path::Component;
    let filters = workspace_filters();
    let roots: Vec<_> = std::iter::once(root).chain(external.iter().map(PathBuf::as_path)).collect();
    for &base in &roots {
        let mut hard_links = HashMap::<(u64, u64), (PathBuf, u64, u64)>::new();
        visit(base, if base == root { &filters } else { &[] }, &mut |path, md| {
            if md.is_file() && md.nlink() > 1 {
                let entry = hard_links.entry((md.dev(), md.ino())).or_insert((path.to_owned(), md.nlink(), 0));
                entry.2 += 1;
            }
            if !md.is_symlink() {
                return Ok(());
            }
            let target = path.canonicalize().with_context(|| format!("resolving live checkpoint link {}", path.display()))?;
            let written = path.parent().unwrap().join(fs::read_link(path)?);
            let mut route = PathBuf::from("/");
            for part in written.components() {
                match part {
                    Component::ParentDir => { route.pop(); }
                    Component::Normal(name) => route.push(name),
                    _ => {}
                }
            }
            let covered = |path: &Path| {
                roots.iter().any(|base| {
                    path.strip_prefix(base).is_ok_and(|relative| {
                        *base != root || relative == Path::new("target/release/nucleus") ||
                            !relative.ancestors().any(|ancestor| excluded(ancestor, true, &filters))
                    })
                })
            };
            ensure!(covered(&target) && covered(&route), "checkpoint link {} reaches uncaptured path {} (resolved to {}); include its store explicitly",
                path.display(), route.display(), target.display());
            Ok(())
        })?;
        for (path, expected, captured) in hard_links.into_values() {
            ensure!(expected == captured, "checkpoint would break a hard link from {} to an uncaptured path", path.display());
        }
    }
    Ok(())
}

pub fn recheck(l: &Layout, request: &Request) -> Result<()> {
    #[cfg(target_os = "macos")]
    check_tmux(nucleus_core::instance::marked_test(&l.root), &request.prefix, false)?;
    check_stopped_writers(&l.root, &request.external_stores, &request.user_files)
}

fn source_stamps(root: &Path, external: &[PathBuf], user_files: &[PathBuf]) -> Result<Vec<(PathBuf, [i64; 4])>> {
    let mut observed = Vec::new();
    let mut stamp = |path: &Path, md: &fs::Metadata| {
        observed.push((path.to_owned(), [md.mtime(), md.mtime_nsec(), md.ctime(), md.ctime_nsec()]));
        Ok(())
    };
    visit(root, &workspace_filters(), &mut stamp)?;
    let binary = root.join("target/release/nucleus");
    stamp(&binary, &fs::symlink_metadata(&binary)?)?;
    for path in external.iter().chain(user_files) {
        match fs::symlink_metadata(path) {
            Ok(md) => {
                stamp(path, &md)?;
                if md.is_dir() {
                    visit(path, &[], &mut stamp)?;
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(observed)
}

// The checkpoint uses only root-relative path exclusions and exact job-file
// inclusions. Hash the same selection on disk without interpreting file data.
fn contents_sha256(root: &Path, filters: &[String]) -> Result<String> {
    let mut hash = Sha256::new();
    let mut hard_links = HashMap::<(u64, u64), Vec<u8>>::new();
    visit(root, filters, &mut |path, md| {
            let relative = path.strip_prefix(root)?.as_os_str().as_bytes();
            hash.update((relative.len() as u64).to_be_bytes());
            hash.update(relative);
            hash.update((md.mode() & 0o7777).to_be_bytes());
            hash.update(md.uid().to_be_bytes());
            hash.update(md.gid().to_be_bytes());
            #[cfg(target_os = "macos")]
            {
                macos_files::check_access_metadata(path)?;
                let attrs = macos_files::attributes(path)?;
                hash.update((attrs.len() as u64).to_be_bytes());
                for (key, value) in attrs {
                    for bytes in [key.as_bytes(), value.as_slice()] {
                        hash.update((bytes.len() as u64).to_be_bytes());
                        hash.update(bytes);
                    }
                }
            }
            if md.is_dir() {
                hash.update(b"d");
            } else if md.is_file() {
                hash.update(b"f");
                let first = if md.nlink() > 1 {
                    hard_links.entry((md.dev(), md.ino())).or_insert_with(|| relative.to_vec()).as_slice()
                } else {
                    relative
                };
                hash.update((first.len() as u64).to_be_bytes());
                hash.update(first);
                hash.update(store::sha256_file(path)?);
            } else if md.is_symlink() {
                hash.update(b"l");
                let target = fs::read_link(path)?;
                let bytes = target.as_os_str().as_bytes();
                hash.update((bytes.len() as u64).to_be_bytes());
                hash.update(bytes);
            } else {
                bail!("checkpoint cannot capture special file {}", path.display());
            }
        Ok(())
    })?;
    Ok(format!("{:x}", hash.finalize()))
}

fn workspace_filters() -> Vec<String> {
    [
        "/.git",
        "/target/",
        "/generations/",
        // The system web server's own data (certificates, owned by root and
        // unreadable to the workspace user). It is not Nucleus state.
        "/tools/caddy/data/",
        "/memory/restore-in-progress.json",
    ]
    .into_iter()
    .map(|p| format!("--exclude={p}"))
    .collect()
}

fn agent_filters(prefix: &str) -> Vec<String> {
    crate::deps::MAC_CHECKPOINT_JOBS
        .iter()
        .map(|job| format!("--include={prefix}.{job}.plist"))
        .chain(["--exclude=*".into()])
        .collect()
}

fn check_databases(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let path = entry.path();
        if ty.is_symlink() {
            continue;
        } else if ty.is_dir() {
            check_databases(&path)?;
        } else if ty.is_file() {
            let mut signature = [0; 16];
            let mut file = fs::File::open(&path)?;
            match file.read_exact(&mut signature) {
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => continue,
                r => r?,
            }
            if &signature == b"SQLite format 3\0" {
                let db = rusqlite::Connection::open_with_flags(
                    &path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .with_context(|| format!("opening checkpoint database {}", path.display()))?;
                let check: String = db
                    .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                    .with_context(|| format!("checking checkpoint database {}", path.display()))?;
                ensure!(
                    check == "ok",
                    "checkpoint database {} failed integrity_check: {check}",
                    path.display()
                );
            }
        } else {
            bail!("checkpoint cannot capture special file {}", path.display());
        }
    }
    Ok(())
}

fn archive_contents(dir: &Path, archive: &Path) -> Result<()> {
    // Apple's tar treats even literal "._" files as AppleDouble and
    // discards them. Use an archive writer that only handles Unix entries.
    fn append(
        tar: &mut tar::Builder<fs::File>,
        root: &Path,
        dir: &Path,
        links: &mut HashMap<(u64, u64), PathBuf>,
    ) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = path.strip_prefix(root)?;
            let md = entry.metadata()?;
            #[cfg(target_os = "macos")]
            macos_files::append_attributes(tar, &path)?;
            if md.is_file() && md.nlink() > 1 {
                let identity = (md.dev(), md.ino());
                if let Some(first) = links.get(&identity) {
                    let mut header = tar::Header::new_gnu();
                    header.set_metadata(&md);
                    header.set_entry_type(tar::EntryType::Link);
                    header.set_size(0);
                    tar.append_link(&mut header, name, first)?;
                    continue;
                }
                links.insert(identity, name.to_owned());
            }
            #[cfg(target_os = "macos")]
            if macos_files::append_sparse(tar, &path, name, &md)? {
                continue;
            }
            tar.append_path_with_name(&path, name)?;
            if md.is_dir() {
                append(tar, root, &path, links)?;
            }
        }
        Ok(())
    }
    let mut tar = tar::Builder::new(fs::File::create(archive)?);
    tar.follow_symlinks(false);
    append(&mut tar, dir, dir, &mut HashMap::new())?;
    tar.into_inner()?.sync_all()?;
    Ok(())
}

fn unpack(archive: &Path, into: &Path) -> Result<()> {
    let mut tar = tar::Archive::new(fs::File::open(archive)?);
    tar.set_preserve_permissions(true);
    tar.set_preserve_ownerships(true);
    tar.unpack(into).context("extracting the checkpoint archive")?;
    #[cfg(target_os = "macos")]
    restore_archive_metadata(archive, into)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn restore_archive_metadata(archive: &Path, into: &Path) -> Result<()> {
    use std::path::Component;

    // Darwin applies the umask when creating a symlink. tar restores the
    // target and timestamps, and the archived mode needs a separate lchmod.
    let root = into.canonicalize()?;
    let mut sparse_reader = fs::File::open(archive)?;
    let mut tar = tar::Archive::new(fs::File::open(archive)?);
    for entry in tar.entries_with_seek()? {
        let mut entry = entry?;
        let name = entry.path()?;
        ensure!(
            name.components().all(|c| matches!(c, Component::CurDir | Component::Normal(_))),
            "unsafe checkpoint symlink path {}",
            name.display()
        );
        let path = root.join(name);
        ensure!(
            path.parent().context("checkpoint entry has no parent")?.canonicalize()?.starts_with(&root),
            "checkpoint entry escaped its extraction directory: {}",
            path.display()
        );
        if entry.header().entry_type().is_symlink() {
            ensure!(fs::symlink_metadata(&path)?.is_symlink(), "expected an extracted symlink: {}", path.display());
            set_symlink_mode(&path, entry.header().mode()?)?;
        }
        macos_files::restore_sparse(&mut sparse_reader, &entry, &path)?;
        macos_files::apply_archive_attributes(&mut entry, &path)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn set_symlink_mode(path: &Path, mode: u32) -> Result<()> {
    unsafe extern "C" {
        fn lchmod(path: *const libc::c_char, mode: libc::mode_t) -> libc::c_int;
    }

    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: lchmod accepts this terminated path and never follows the link.
    let rc = unsafe { lchmod(name.as_ptr(), (mode & 0o7777) as libc::mode_t) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("restoring the mode of {}", path.display()));
    }
    Ok(())
}

fn read_checkpoint(dir: &Path) -> Result<Manifest> {
    let md = fs::symlink_metadata(dir)?;
    ensure!(
        md.is_dir() && md.uid() == unsafe { libc::geteuid() } && md.mode() & 0o077 == 0,
        "checkpoint must be a private directory owned by the operator"
    );
    let manifest_path = dir.join("manifest.json");
    for name in ["manifest.json", "manifest.sha256", "workspace.tar"] {
        ensure!(fs::symlink_metadata(dir.join(name))?.is_file(), "checkpoint {name} is not a regular file");
    }
    let manifest_hash = fs::read_to_string(dir.join("manifest.sha256"))
        .context("checkpoint manifest digest is missing")?;
    ensure!(
        store::sha256_file(&manifest_path)? == manifest_hash.trim(),
        "checkpoint manifest digest does not match"
    );
    let m: Manifest =
        store::read_json(&manifest_path)?.context("checkpoint manifest is missing")?;
    ensure!(
        m.format == 3 && m.contents_sha256.is_some(),
        "this checkpoint format does not support resumable recovery"
    );
    ensure!(
        store::sha256_file(&dir.join("workspace.tar"))? == m.archive_sha256,
        "checkpoint archive does not match the manifest"
    );
    Ok(m)
}

fn verify_checkpoint(dir: &Path, root: &Path, agents: &Path, prefix: &str) -> Result<Manifest> {
    let m = read_checkpoint(dir)?;
    ensure!(m.workspace == root && m.agents == agents && m.prefix == prefix,
        "checkpoint belongs to a different workspace or instance");
    Ok(m)
}

fn stage(
    root: &Path,
    agents: &Path,
    prefix: &str,
    into: &Path,
) -> Result<()> {
    let workspace = into.join("workspace");
    let jobs = into.join("agents");
    fs::create_dir(&workspace)?;
    fs::create_dir(&jobs)?;
    let filters = workspace_filters();
    fs::create_dir_all(workspace.join("target/release"))?;
    let binary = root.join("target/release/nucleus");
    ensure!(
        fs::symlink_metadata(&binary)?.file_type().is_file(),
        "the previous binary must be a regular file"
    );
    let saved_binary = workspace.join("target/release/nucleus");
    copy_entry(&binary, &saved_binary)?;
    ensure!(
        store::sha256_file(&binary)? == store::sha256_file(&saved_binary)?,
        "the captured executable differs from the previous binary"
    );
    rsync(root, &workspace, &filters, false)?;
    rsync(agents, &jobs, &agent_filters(prefix), false)?;
    rsync(root, &workspace, &filters, true)?;
    rsync(agents, &jobs, &agent_filters(prefix), true)?;
    for entry in fs::read_dir(&jobs)? {
        ensure!(
            entry?.file_type()?.is_file(),
            "a checkpoint job definition is not a regular file"
        );
    }
    Ok(())
}

pub fn previous_generation_state(l: &Layout, checkpoint: &Path) -> Result<tempfile::TempDir> {
    ensure!(
        l.dir == l.root.join("generations"),
        "the first-install checkpoint requires the workspace's generations directory"
    );
    let checkpoint = location(&l.root, checkpoint)?;
    ensure!(
        !checkpoint.exists() && !checkpoint.is_symlink(),
        "checkpoint path {} already exists",
        checkpoint.display()
    );
    let temp = private_tempdir(".previous-generations-", checkpoint.parent().unwrap())?;
    let saved = temp.path().join("generations");
    fs::create_dir(&saved)?;
    rsync(&l.dir, &saved, &[], false)?;
    rsync(&l.dir, &saved, &[], true)?;
    Ok(temp)
}

pub fn check_capture_space(l: &Layout, request: &Request, generations: &Path, recovery: Option<&Path>, user_files: &[PathBuf]) -> Result<()> {
    let checkpoint = location(&l.root, &request.path)?;
    let mut needed = bytes_needed(&l.root, &workspace_filters())?
        .saturating_add(bytes_needed(&request.agents, &agent_filters(&request.prefix))?)
        .saturating_add(bytes_needed(generations, &[])?)
        .saturating_add(fs::metadata(l.installed_bin())?.len());
    for external in &request.external_stores {
        needed = needed.saturating_add(bytes_needed(external, &[])?);
    }
    for path in user_files {
        match fs::symlink_metadata(path) {
            Ok(md) if md.is_dir() => needed = needed.saturating_add(bytes_needed(path, &[])?),
            Ok(md) => needed = needed.saturating_add(md.len()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(recovery) = recovery {
        needed = needed.saturating_add(fs::metadata(recovery)?.len());
    }
    check_space(checkpoint.parent().unwrap(), needed.saturating_mul(3).saturating_add(16 * 1024 * 1024), "checkpoint")
}

pub fn preflight(l: &Layout, request: &Request, recovery: &Path) -> Result<()> {
    check_capture_space(l, request, &l.dir, Some(recovery), &request.user_files)
}

fn check_stopped_writers(root: &Path, external: &[PathBuf], user_files: &[PathBuf]) -> Result<()> {
    let mut active: Vec<_> = nucleus_core::restore_gate::live_writers(root)
        .into_iter()
        .filter(|writer| writer.pid != std::process::id() as i32)
        .map(|writer| writer.to_string())
        .collect();
    #[cfg(target_os = "macos")]
    active.extend(open_files(root, external, user_files)?);
    #[cfg(not(target_os = "macos"))]
    let _ = (external, user_files, &mut active);
    ensure!(
        active.is_empty(),
        "workspace writers are still running: {}",
        active.join(", ")
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn open_files(root: &Path, external: &[PathBuf], user_files: &[PathBuf]) -> Result<Vec<String>> {
    use std::os::unix::ffi::OsStrExt;
    let output = Command::new("/usr/sbin/lsof").args(["-nP", "-F0pcfan"]).output()?;
    ensure!(output.status.success() && output.stderr.is_empty(),
        "cannot inspect open files: {}", String::from_utf8_lossy(&output.stderr).trim());
    let filters = workspace_filters();
    let mut active = std::collections::BTreeSet::new();
    let (mut pid, mut process, mut fd, mut access) = (0u32, &b""[..], &b""[..], &b""[..]);
    for field in output.stdout.split(|c| *c == 0) {
        let Some((&tag, value)) = field.strip_prefix(b"\n").unwrap_or(field).split_first() else { continue };
        match tag {
            b'p' => {
                pid = std::str::from_utf8(value)?.parse()?;
                process = b"";
                fd = b"";
                access = b"";
            }
            b'c' => process = value,
            b'f' => {
                fd = value;
                access = b"";
            }
            b'a' => access = value,
            b'n' if pid != std::process::id() => {
                let value = value.strip_suffix(b" (deleted)").unwrap_or(value);
                let value = value.strip_prefix(b"/System/Volumes/Data").unwrap_or(value);
                let path = Path::new(std::ffi::OsStr::from_bytes(value));
                let workspace_file = path.strip_prefix(root).is_ok_and(|relative| {
                    // The detached install guard supervises its own parent
                    // and holds this log open until that parent exits.
                    let generations_store = relative.starts_with("generations") &&
                        relative != Path::new("generations/guard.log");
                    let store = ["memory", "vault", "tier2", "claude-config", ".nucleus"]
                        .iter().any(|path| relative.starts_with(path))
                        || relative.extension().is_some_and(|ext| ["db", "sqlite", "sqlite3"].iter().any(|suffix| ext == *suffix));
                    let write_handle = fd.first().is_some_and(u8::is_ascii_digit) && access != b"r";
                    let local_child = fd == b"cwd" && !relative.as_os_str().is_empty();
                    relative == Path::new("target/release/nucleus") || generations_store ||
                        (store || write_handle || local_child) &&
                        !relative.ancestors().any(|p| excluded(p, true, &filters))
                });
                if workspace_file || external.iter().chain(user_files).any(|base| path.starts_with(base)) {
                    active.insert(format!("pid {pid} {} ({})", String::from_utf8_lossy(process), path.display()));
                }
            }
            _ => {}
        }
    }
    Ok(active.into_iter().collect())
}

#[cfg(target_os = "macos")]
fn check_tmux(test_instance: bool, prefix: &str, stop: bool) -> Result<()> {
    use std::collections::BTreeMap;
    if !test_instance && prefix != "dev.nucleus" {
        bail!("cannot determine the tmux namespace for an unmarked workspace with prefix {prefix}");
    }
    let tmux = || {
        let mut cmd = Command::new("tmux");
        cmd.env_remove("TMUX").env_remove("TMUX_PANE").env_remove("TMUX_TMPDIR");
        if test_instance {
            cmd.env("TMUX_TMPDIR", nucleus_core::instance::tmux_tmpdir(prefix));
        }
        cmd
    };
    let out = match tmux().args(["list-panes", "-a", "-F", "#{session_id}\t#{session_name}\t#{pane_pid}\t#{pane_current_command}"]).output() {
        Ok(out) => out,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let error = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() && (error.contains("no server running") || error.contains("No such file or directory")) {
        return Ok(());
    }
    ensure!(out.status.success(), "cannot inspect Nucleus tmux sessions: {}", error.trim());
    let mut sessions = BTreeMap::<String, Vec<String>>::new();
    for line in std::str::from_utf8(&out.stdout)?.lines() {
        let fields: Vec<_> = line.splitn(4, '\t').collect();
        ensure!(fields.len() == 4, "unrecognized tmux pane record");
        let [id, name, pid, command] = fields.as_slice() else { unreachable!() };
        if test_instance || *name == "nucleus" || name.starts_with("nucleus-") {
            sessions.entry(id.to_string()).or_default().push(format!("session {name}, pid {pid} {command}"));
        }
    }
    ensure!(sessions.is_empty() || stop, "Nucleus tmux panes can still write: {}; close them or pass --stop-return-tmux", sessions.values().flatten().cloned().collect::<Vec<_>>().join(", "));
    for (id, panes) in sessions {
        println!("stopping {}", panes.join(", "));
        command(&mut tmux().args(["kill-session", "-t", &id]))?;
    }
    Ok(())
}

pub fn capture(l: &Layout, request: &Request, loaded: &[String], generations: &Path, recovery: Option<&Path>) -> Result<()> {
    let Request {
        agents,
        prefix,
        path: checkpoint,
        external_stores,
        stop_tmux,
        user_files,
    } = request;
    ensure!(
        l.dir == l.root.join("generations"),
        "the first-install checkpoint requires the workspace's generations directory"
    );
    let checkpoint = location(&l.root, checkpoint)?;
    let parent = checkpoint.parent().unwrap();
    let test_instance = nucleus_core::instance::marked_test(&l.root);
    for path in user_files {
        check_destination(path)?;
        if path.is_dir() {
            visit(path, &[], &mut |entry, md| {
                ensure!(!md.is_symlink(), "cannot capture an indirect per-user path: {}", entry.display());
                Ok(())
            })?;
        }
    }
    check_capture_space(l, request, &generations.join("generations"), recovery, user_files)?;
    #[cfg(target_os = "macos")]
    if recovery.is_some() {
        check_tmux(test_instance, prefix, *stop_tmux)?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = stop_tmux;
    check_stopped_writers(&l.root, external_stores, user_files)?;
    #[cfg(target_os = "macos")]
    std::thread::sleep(Duration::from_secs(2));
    #[cfg(target_os = "macos")]
    if recovery.is_some() {
        check_tmux(test_instance, prefix, false)?;
    }
    check_stopped_writers(&l.root, external_stores, user_files)?;
    validate_live_links(&l.root, external_stores)?;
    let before = source_stamps(&l.root, external_stores, user_files)?;
    let stage_dir = private_tempdir(".checkpoint-stage-", parent)?;
    let staging = private_tempdir(".checkpoint-", parent)?;
    stage(&l.root, agents, prefix, stage_dir.path())?;
    fs::create_dir(stage_dir.path().join("user"))?;
    for (index, path) in user_files.iter().enumerate() {
        copy_entry(path, &stage_dir.path().join("user").join(index.to_string()))?;
    }
    for (i, store) in external_stores.iter().enumerate() {
        check_stopped_writers(&l.root, external_stores, user_files)?;
        let dest = stage_dir.path().join("external").join(i.to_string());
        copy_entry(store, &dest)?;
    }
    fs::create_dir(stage_dir.path().join("generations"))?;
    rsync(
        &generations.join("generations"),
        &stage_dir.path().join("generations"),
        &[],
        false,
    )?;
    let archive = staging.path().join("workspace.tar");
    check_stopped_writers(&l.root, external_stores, user_files)?;
    archive_contents(stage_dir.path(), &archive)?;
    let verification = private_tempdir(".checkpoint-verify-", parent)?;
    unpack(&archive, verification.path())?;
    let contents_sha256 = contents_sha256(stage_dir.path(), &[])?;
    ensure!(
        self::contents_sha256(verification.path(), &[])? == contents_sha256,
        "checkpoint archive does not reproduce the captured contents"
    );
    // Even a read-only SQLite connection can create WAL sidecars in a
    // writable directory. Run integrity checks on the verification copy.
    check_databases(&verification.path().join("workspace"))?;
    for (i, _) in external_stores.iter().enumerate() {
        let verified_store = verification.path().join("external").join(i.to_string());
        check_databases(&verified_store)?;
    }
    let recovery_sha256 = if let Some(path) = recovery {
        let saved = staging.path().join("recover-nucleus");
        store::copy_executable(path, &saved)?;
        Some(store::sha256_file(&saved)?)
    } else {
        None
    };
    let manifest = Manifest {
        format: 3,
        workspace: l.root.clone(),
        agents: agents.to_owned(),
        prefix: prefix.clone(),
        loaded: loaded.to_owned(),
        external_stores: external_stores.clone(),
        archive_sha256: store::sha256_file(&archive)?,
        contents_sha256: Some(contents_sha256),
        user_files: user_files.clone(),
        recovery_sha256,
        test_instance,
        disabled_overrides: if recovery.is_some() {
            #[cfg(target_os = "macos")]
            { crate::deps::macos::LaunchdServices::disabled_overrides(prefix)? }
            #[cfg(not(target_os = "macos"))]
            { Default::default() }
        } else {
            Default::default()
        },
    };
    let manifest_path = staging.path().join("manifest.json");
    store::write_json(&manifest_path, &manifest)?;
    let checksum = staging.path().join("manifest.sha256");
    fs::write(&checksum, store::sha256_file(&manifest_path)?)?;
    fs::File::open(&checksum)?.sync_all()?;
    verify_checkpoint(staging.path(), &l.root, agents, prefix)?;
    // Recheck the full source set together, after all roots were copied.
    rsync(&l.root, &stage_dir.path().join("workspace"), &workspace_filters(), true)?;
    for (i, external) in external_stores.iter().enumerate() {
        rsync(external, &stage_dir.path().join("external").join(i.to_string()), &[], true)?;
    }
    #[cfg(target_os = "macos")]
    if recovery.is_some() {
        check_tmux(test_instance, prefix, false)?;
    }
    check_stopped_writers(&l.root, external_stores, &manifest.user_files)?;
    ensure!(source_stamps(&l.root, external_stores, &manifest.user_files)? == before,
        "checkpoint sources changed during capture; the checkpoint was not published");
    store::sync_dir(staging.path())?;
    publish(staging.path(), &checkpoint)?;
    store::sync_dir(parent)?;
    println!(
        "verified first-install checkpoint: {}",
        checkpoint.display()
    );
    Ok(())
}

#[derive(Default, Serialize, Deserialize)]
struct ReturnJournal {
    candidate_saved: bool,
    #[serde(default)]
    restored: Vec<String>,
    verified: bool,
    reconciled: bool,
    jobs_started: bool,
}

fn saved_step(journal: &mut ReturnJournal, path: &Path, step: String) -> Result<()> {
    if !journal.restored.contains(&step) {
        journal.restored.push(step.clone());
        store::write_json(path, journal)?;
    }
    println!("restored and verified {step}; jobs stopped");
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn run_offline(root: Option<&Path>, checkpoint: &Path, confirm: bool, stop_tmux: bool) -> Result<()> {
    let manifest = read_checkpoint(checkpoint)
        .context("checkpoint verification failed before any workspace or job changes; use an intact checkpoint")?;
    if let Some(root) = root {
        ensure!(root.canonicalize()? == manifest.workspace, "checkpoint belongs to {}", manifest.workspace.display());
    }
    let checkpoint = location(&manifest.workspace, checkpoint)?;
    let fallback = checkpoint.join("recover-nucleus");
    let digest = manifest.recovery_sha256.as_ref().context("checkpoint has no offline recovery tool")?;
    ensure!(
        fs::symlink_metadata(&fallback)?.is_file() && store::sha256_file(&fallback)? == *digest,
        "offline recovery tool does not match the checkpoint"
    );
    let l = Layout::new(&manifest.workspace, &manifest.workspace.join("generations"));
    let current = crate::deps::macos::LaunchdServices::disabled_overrides(&manifest.prefix)?;
    ensure!(current == manifest.disabled_overrides,
        "launchd disabled overrides have changed; checkpoint {:?}, active {:?}. Restore the reviewed overrides before returning.",
        manifest.disabled_overrides, current);
    let services = crate::deps::macos::LaunchdServices::for_checkpoint(&l.root, &manifest.agents, &manifest.prefix);
    let alert = crate::deps::ChannelAlerter { root: l.root.clone(), log: l.alerts_log(), channels: Vec::new() };
    let deps = Deps {
        verifier: &crate::deps::NoVerify,
        services: &services,
        alerter: &alert,
        launcher: &crate::deps::DetachedLauncher,
        processes: &crate::deps::ProcessTable,
    };
    let retry = format!("{:?} generations return-previous --checkpoint {:?} {}{}",
        fallback, checkpoint, if confirm { "--confirm-deliveries" } else { "--discard-post-install-writes" },
        if stop_tmux { " --stop-return-tmux" } else { "" });
    restore(&l, &deps, &manifest.agents, &manifest.prefix, &checkpoint, confirm, stop_tmux)
        .with_context(|| format!("return did not finish; see the last completed step and retry with {retry}"))
}

#[cfg(not(target_os = "macos"))]
pub fn run_offline(_: Option<&Path>, _: &Path, _: bool, _: bool) -> Result<()> {
    bail!("the standalone first-install return uses the Mac's launchd job manager")
}

fn restore(
    l: &Layout,
    deps: &Deps,
    agents: &Path,
    prefix: &str,
    checkpoint: &Path,
    confirm: bool,
    stop_tmux: bool,
) -> Result<()> {
    let checkpoint = location(&l.root, checkpoint)?;
    let manifest = verify_checkpoint(&checkpoint, &l.root, agents, prefix)?;
    let paths = &manifest.external_stores;
    for path in [l.root.as_path(), agents, &l.installed_bin(), &l.lock_path(), &l.supervisor_lock(), &l.dir]
        .into_iter().chain(paths.iter().chain(&manifest.user_files).map(PathBuf::as_path)) {
        check_destination(path)?;
    }
    let _return_lock = store::FileLock::acquire(&checkpoint.join("return.lock"))?;
    let journal_path = checkpoint.join("return-journal.json");
    let mut journal: ReturnJournal = store::read_json(&journal_path)?.unwrap_or_default();
    let candidate = checkpoint.join("candidate-before-return");
    let report = checkpoint.join("post-install-actions.txt");
    if journal.jobs_started {
        println!("return complete; previous jobs started. Post-install actions: {}", report.display());
        return Ok(());
    }
    let instruction = format!("{:?} generations return-previous --checkpoint {:?} --confirm-deliveries",
        checkpoint.join("recover-nucleus"), checkpoint);
    if confirm {
        ensure!(journal.verified, "the workspace has not been restored and verified yet");
        return finish_return(l, deps, manifest, &candidate, &report, &journal_path, &mut journal);
    }
    if journal.verified {
        println!("previous install restored and verified; jobs are stopped. Read {} and run {instruction}", report.display());
        return Ok(());
    }
    let archive = checkpoint.join("workspace.tar");
    #[cfg(target_os = "macos")]
    let extraction_bytes = macos_files::archive_budget(&archive)?;
    #[cfg(not(target_os = "macos"))]
    let extraction_bytes = fs::metadata(&archive)?.len();
    let mut candidate_bytes = 0u64;
    if !journal.candidate_saved {
        candidate_bytes = bytes_needed(&l.root, &workspace_filters())?
            .saturating_add(bytes_needed(agents, &agent_filters(prefix))?);
        for path in [&l.installed_bin(), &l.dir].into_iter().chain(paths.iter()).chain(&manifest.user_files) {
            if path.is_dir() {
                candidate_bytes = candidate_bytes.saturating_add(bytes_needed(path, &[])?);
            } else if path.exists() {
                candidate_bytes = candidate_bytes.saturating_add(fs::metadata(path)?.len());
            }
        }
    }
    check_space(&checkpoint, extraction_bytes.saturating_add(candidate_bytes)
        .saturating_add(16 * 1024 * 1024), "candidate retention and return extraction")?;
    let stage = private_tempdir(".return-stage-", &checkpoint)?;
    unpack(&archive, stage.path())?;
    if let Some(digest) = &manifest.contents_sha256 {
        ensure!(
            contents_sha256(stage.path(), &[])? == *digest,
            "checkpoint contents do not match the manifest"
        );
    }
    let workspace = stage.path().join("workspace");
    let binary = workspace.join("target/release/nucleus");
    let jobs = stage.path().join("agents");
    ensure!(
        binary.is_file() && jobs.is_dir(),
        "verified checkpoint is missing the previous executable or job definitions"
    );
    let mut volumes = HashMap::<u64, (PathBuf, u64)>::new();
    let mut budget = |path: &Path, bytes| -> Result<()> {
        let ancestor = path.ancestors().find(|p| p.is_dir()).context("return destination has no available volume")?;
        let entry = volumes.entry(fs::metadata(ancestor)?.dev())
            .or_insert_with(|| (ancestor.to_owned(), 16 * 1024 * 1024));
        entry.1 = entry.1.saturating_add(bytes);
        Ok(())
    };
    budget(&checkpoint, candidate_bytes)?;
    budget(&l.root, bytes_needed(&workspace, &[])?)?;
    budget(agents, bytes_needed(&jobs, &[])?)?;
    budget(&l.dir, bytes_needed(&stage.path().join("generations"), &[])?)?;
    for (name, dirs) in [("external", paths), ("user", &manifest.user_files)] {
        for (index, path) in dirs.iter().enumerate() {
            let saved = stage.path().join(name).join(index.to_string());
            let bytes = if saved.is_dir() {
                bytes_needed(&saved, &[])?
            } else if saved.exists() {
                fs::metadata(&saved)?.len()
            } else {
                0
            };
            budget(path, bytes)?;
        }
    }
    for (_, (path, needed)) in volumes {
        check_space(&path, needed, "destination staging and candidate retention")?;
    }
    let _lock = store::FileLock::acquire(&l.lock_path())?;
    let current = deps.services.checkpoint_jobs(&l.installed_bin())?;
    let identity = nucleus_core::restore_gate::GateProc::this();
    let txn = format!("first-install-return-{}", &manifest.archive_sha256[..12]);
    let gate = nucleus_core::restore_gate::Gate::install(
        &txn,
        "return to the previous install",
        vec![identity.clone()],
    );
    nucleus_core::restore_gate::close(&l.root, &gate)?;
    println!("checkpoint verified; closing the gate and unloading candidate jobs");
    deps.services.stop_writers(&current)?;
    let _supervisor_lock = store::FileLock::try_acquire(&l.supervisor_lock())?
        .context("a supervisor is still running; wait for it to stop and retry the return")?;
    install::wait_for_binary(l, deps, Duration::from_secs(60), &[identity])?;

    #[cfg(target_os = "macos")]
    if manifest.recovery_sha256.is_some() {
        check_tmux(manifest.test_instance, prefix, stop_tmux)?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = stop_tmux;
    check_stopped_writers(&l.root, paths, &manifest.user_files)?;
    #[cfg(target_os = "macos")]
    std::thread::sleep(Duration::from_secs(2));
    #[cfg(target_os = "macos")]
    if manifest.recovery_sha256.is_some() {
        check_tmux(manifest.test_instance, prefix, false)?;
    }
    check_stopped_writers(&l.root, paths, &manifest.user_files)?;

    let mut filters = workspace_filters();
    filters.extend([
        "--exclude=/memory/generations.lock".into(),
        "--exclude=/memory/generations-supervisor.lock".into(),
    ]);
    if !journal.candidate_saved {
        if !candidate.exists() {
            let copy = private_tempdir(".candidate-before-return-", &checkpoint)?;
            stage_candidate(l, &manifest, copy.path(), &filters)?;
            check_stopped_writers(&l.root, paths, &manifest.user_files)?;
            store::sync_dir(copy.path())?;
            publish(copy.path(), &candidate)?;
            store::sync_dir(&checkpoint)?;
        }
        journal.candidate_saved = true;
        store::write_json(&journal_path, &journal)?;
    }
    println!("candidate saved at {}; restoring files with the gate closed and jobs stopped", candidate.display());
    rsync(&workspace, &l.root, &filters, false)?;
    rsync(&workspace, &l.root, &filters, true)?;
    saved_step(&mut journal, &journal_path, "workspace".into())?;
    for (i, store) in paths.iter().enumerate() {
        let saved = stage.path().join("external").join(i.to_string());
        copy_entry(&saved, store)?;
        saved_step(&mut journal, &journal_path, format!("external store {}", store.display()))?;
    }
    copy_entry(&binary, &l.installed_bin())?;
    ensure!(
        store::sha256_file(&binary)? == store::sha256_file(&l.installed_bin())?,
        "restored binary differs from the checkpoint"
    );
    saved_step(&mut journal, &journal_path, "previous executable".into())?;
    let filters = agent_filters(prefix);
    rsync(&jobs, agents, &filters, false)?;
    rsync(&jobs, agents, &filters, true)?;
    saved_step(&mut journal, &journal_path, "LaunchAgents".into())?;
    rsync(&stage.path().join("generations"), &l.dir, &[], false)?;
    rsync(&stage.path().join("generations"), &l.dir, &[], true)?;
    saved_step(&mut journal, &journal_path, "generations state".into())?;
    for (index, file) in manifest.user_files.iter().enumerate() {
        copy_entry(&stage.path().join("user").join(index.to_string()), file)?;
        saved_step(&mut journal, &journal_path, format!("per-user path {}", file.display()))?;
    }
    write_return_report(&workspace, &candidate.join("workspace"), &report)?;
    journal.verified = true;
    store::write_json(&journal_path, &journal)?;
    println!("previous install restored and verified; jobs are stopped. Read {} and run {instruction}", report.display());
    Ok(())
}

fn stage_candidate(l: &Layout, manifest: &Manifest, into: &Path, filters: &[String]) -> Result<()> {
    let workspace = into.join("workspace");
    fs::create_dir(&workspace)?;
    rsync(&l.root, &workspace, filters, false)?;
    rsync(&l.root, &workspace, filters, true)?;
    copy_entry(&l.installed_bin(), &workspace.join("target/release/nucleus"))?;
    copy_entry(&l.dir, &into.join("generations"))?;
    let agents = into.join("agents");
    fs::create_dir(&agents)?;
    rsync(&manifest.agents, &agents, &agent_filters(&manifest.prefix), false)?;
    for (index, path) in manifest.external_stores.iter().enumerate() {
        copy_entry(path, &into.join("external").join(index.to_string()))?;
    }
    for (index, path) in manifest.user_files.iter().enumerate() {
        copy_entry(path, &into.join("user").join(index.to_string()))?;
    }
    Ok(())
}

const ACTION_STORES: &[(&str, &[&str])] = &[
    ("memory/reminders.db", &["reminders", "reminder_channels", "reminder_fires"]),
    ("memory/whatsapp.db", &["outbound_queue", "session_inbox"]),
    ("memory/tasks.db", &["task_outbox"]),
    ("memory/gmail.db", &["watermark", "sender_hits", "killlist_senders"]),
    ("memory/work.db", &["runs", "items", "run_transitions", "item_transitions", "run_messages", "item_messages", "confirmations"]),
    ("memory/intake.db", &["items", "item_transitions", "item_messages", "confirmations"]),
];

fn read_action_rows(database: &Path, table: &str) -> Result<std::collections::BTreeMap<String, String>> {
    if !regular_file(database)? {
        return Ok(Default::default());
    }
    check_destination(database)?;
    let c = rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut info = c.prepare("SELECT name, pk FROM pragma_table_info(?1) ORDER BY cid")?;
    let columns = info.query_map([table], |row| Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if columns.is_empty() {
        return Ok(Default::default());
    }
    let mut keys: Vec<_> = columns.iter().filter(|(_, pk)| *pk != 0).collect();
    keys.sort_by_key(|(_, pk)| *pk);
    let state_columns = [
        "status", "state", "stage", "channel", "success", "fired_at", "last_fired_at", "next_fire_at",
        "attempts", "attempt_started_at", "sent_at", "delivered_at", "msg_id", "message_id", "wa_state",
        "enqueued_at", "created_at", "updated_at", "published_at", "pr_url", "last_attempt_at",
        "last_processed_at", "last_seen_at", "from_stage", "to_stage", "reply_status",
    ];
    let select = |fields: Vec<&str>| {
        if fields.is_empty() {
            return "rowid".to_owned();
        }
        fields.into_iter().map(|field| format!("coalesce(CAST({} AS TEXT), 'NULL')", crate::snapshot::q(field)))
            .collect::<Vec<_>>().join(" || ' | ' || ")
    };
    let key = select(keys.iter().map(|(name, _)| name.as_str()).collect());
    let state = if columns.iter().any(|(name, _)| state_columns.contains(&name.as_str())) {
        select(columns.iter().filter_map(|(name, _)| state_columns.contains(&name.as_str()).then_some(name.as_str())).collect())
    } else {
        "'recorded'".to_owned()
    };
    let mut rows = c.prepare(&format!("SELECT {key}, {state} FROM {}", crate::snapshot::q(table)))?;
    let records = rows.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(records)
}

fn regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(md) => Ok(md.is_file()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn write_return_report(old: &Path, candidate: &Path, report: &Path) -> Result<()> {
    use std::fmt::Write;
    let mut text = String::from(
        "Actions recorded after the first-install checkpoint\n\n+         Candidate files and databases are retained in candidate-before-return.\n+         Review all queued and ambiguous actions and verify any mail, calendar, publication, or device changes with the service.\n+         Confirmation applies known reminder and message receipts to the old schema. Candidate-only rows and actions without a compatible receipt need manual review.\n\n"
    );
    for (db, tables) in ACTION_STORES {
        if [old, candidate].into_iter().any(|root| root.join(db).is_symlink()) {
            writeln!(text, "{db} is a symbolic link. Inspect the captured target and reconcile its receipts manually before confirming.")?;
            continue;
        }
        for table in *tables {
            let before = read_action_rows(&old.join(db), table)?;
            let after = read_action_rows(&candidate.join(db), table)?;
            for (key, value) in &after {
                match before.get(key) {
                    Some(prior) if prior != value => writeln!(text, "{db} {table} key {key:?}: {prior:?} -> {value:?}")?,
                    None => writeln!(text, "{db} {table} key {key:?}: candidate only: {value:?}")?,
                    _ => {}
                }
            }
            for key in before.keys().filter(|key| !after.contains_key(*key)) {
                writeln!(text, "{db} {table} key {key:?}: removed in candidate")?;
            }
        }
    }
    store::write_atomic(report, text.as_bytes())
}

fn finish_return(
    l: &Layout,
    deps: &Deps,
    manifest: Manifest,
    candidate: &Path,
    report: &Path,
    journal_path: &Path,
    journal: &mut ReturnJournal,
) -> Result<()> {
    let _lock = store::FileLock::acquire(&l.lock_path())?;
    if !journal.reconciled {
        ensure!(report.is_file(), "the post-install actions report is missing: {}", report.display());
        ensure!(deps.services.checkpoint_jobs(&l.installed_bin())?.is_empty(),
            "old jobs are already loaded; unload them before reconciling post-install actions");
        check_stopped_writers(&l.root, &manifest.external_stores, &manifest.user_files)?;
        println!("jobs stopped; reconciling accepted actions in the old databases");
        let mut reconciled = Vec::new();
        for (db, _) in ACTION_STORES {
            let live = l.root.join(db);
            let saved = candidate.join("workspace").join(db);
            if regular_file(&live)? && regular_file(&saved)? {
                check_destination(&live)?;
                check_destination(&saved)?;
                reconciled.extend(crate::reconcile::reconcile_db(db, &live, &saved, &store::now())?);
            }
        }
        let summary = crate::reconcile::describe(&reconciled);
        if !summary.is_empty() {
            println!("{summary}");
        }
        store::write_json(&report.with_file_name("reconciliation.json"), &reconciled)?;
        journal.reconciled = true;
        store::write_json(journal_path, journal)?;
    }
    let txn = format!("first-install-return-{}", &manifest.archive_sha256[..12]);
    nucleus_core::restore_gate::open(&l.root, &txn)?;
    let started = deps.services.start_writers(&manifest.loaded)?;
    ensure!(started == manifest.loaded, "only these old jobs started: {started:?}");
    journal.jobs_started = true;
    store::write_json(journal_path, journal)?;
    println!("previous install restored and verified; started {}", started.join(", "));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::{DetachedLauncher, NoRestart, NoVerify, ProcessTable};

    struct Silent;
    impl crate::deps::Alerter for Silent {
        fn alert(&self, _: &str, _: &str) {}
    }

    fn deps() -> Deps<'static> {
        Deps {
            verifier: &NoVerify,
            services: &NoRestart,
            alerter: &Silent,
            launcher: &DetachedLauncher,
            processes: &ProcessTable,
        }
    }

    #[test]
    fn live_relative_links_must_point_into_the_exact_captured_set() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        let external = temp.path().join("external");
        fs::create_dir_all(root.join("target")).unwrap();
        fs::create_dir(&external).unwrap();
        fs::write(external.join("outside.db"), "fixture").unwrap();
        let link = root.join("cache.db");
        std::os::unix::fs::symlink("../external/outside.db", &link).unwrap();
        let error = validate_live_links(&root, &[]).unwrap_err().to_string();
        assert!(error.contains("cache.db") && error.contains("outside.db"), "{error}");
        validate_live_links(&root, &[external]).unwrap();
        fs::remove_file(&link).unwrap();
        fs::write(root.join("target/not-captured.db"), "fixture").unwrap();
        std::os::unix::fs::symlink("target/not-captured.db", &link).unwrap();
        assert!(validate_live_links(&root, &[]).unwrap_err().to_string().contains("not-captured.db"));
    }

    #[test]
    fn checkpoint_reconciles_whatsapp_receipts_using_the_old_columns() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.db");
        let candidate = dir.path().join("candidate.db");
        let old_queue = rusqlite::Connection::open(&old).unwrap();
        old_queue.execute_batch(
            "CREATE TABLE outbound_queue(id INTEGER PRIMARY KEY, target TEXT, source TEXT, enqueued_at TEXT,
                body TEXT, status TEXT, attempts INTEGER, sent_at TEXT, msg_id TEXT);
             CREATE TABLE session_inbox(id INTEGER PRIMARY KEY, chat TEXT, sender TEXT, source TEXT, enqueued_at TEXT,
                payload TEXT, status TEXT, attempts INTEGER, delivered_at TEXT);
             INSERT INTO outbound_queue VALUES (1, 'group', 'fixture', 't1', 'first', 'pending', 0, NULL, NULL),
                 (2, 'group', 'fixture', 't1', 'different original message', 'pending', 0, NULL, NULL);
             INSERT INTO session_inbox VALUES (1, 'dm', 'fixture sender', 'fixture', 't1', 'context', 'pending', 0, NULL);"
        ).unwrap();
        fs::copy(&old, &candidate).unwrap();
        let candidate_queue = rusqlite::Connection::open(&candidate).unwrap();
        candidate_queue.execute_batch(
            "ALTER TABLE outbound_queue ADD COLUMN dedup_key TEXT;
             ALTER TABLE outbound_queue ADD COLUMN wa_ts INTEGER;
             UPDATE outbound_queue SET status='sent', sent_at='t2', msg_id='receipt';
             UPDATE outbound_queue SET body='reused id', enqueued_at='t2' WHERE id=2;
             INSERT INTO outbound_queue VALUES (3, 'group', 'fixture', 't2', 'new message', 'sent', 1, 't3', 'new receipt', NULL, NULL);
             UPDATE session_inbox SET status='delivered', delivered_at='t2';"
        ).unwrap();
        drop(candidate_queue);
        let mark = || crate::reconcile::reconcile_db("memory/whatsapp.db", &old, &candidate, "2030-01-01T00:00:00Z").unwrap();
        assert_eq!(mark().iter().map(|table| table.marked_done).sum::<u64>(), 2);
        assert_eq!(mark().iter().map(|table| table.marked_done).sum::<u64>(), 0);
        let states: String = old_queue.query_row(
            "SELECT group_concat(status, ',') FROM (SELECT status FROM outbound_queue ORDER BY id)",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(states, "sent,pending");
        let received: String = old_queue.query_row("SELECT delivered_at FROM session_inbox WHERE id=1", [], |row| row.get(0)).unwrap();
        assert_eq!(received, "t2");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_open_file_inventory_identifies_an_unregistered_holder() {
        use std::io::BufRead;
        use std::process::Stdio;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = root.join("memory/ordinary-name");
        fs::create_dir(root.join("memory")).unwrap();
        fs::write(&store, "fixture").unwrap();
        let mut holder = Command::new("/bin/bash")
            .args(["-c", "exec 9<\"$1\"; printf 'ready\\n'; read -r line", "holder"])
            .arg(&store).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut ready = String::new();
        std::io::BufReader::new(holder.stdout.take().unwrap()).read_line(&mut ready).unwrap();
        let observed = check_stopped_writers(&root, &[], &[]);
        drop(holder.stdin.take());
        holder.wait().unwrap();
        assert_eq!(ready, "ready\n");
        let error = observed.unwrap_err().to_string();
        assert!(error.contains(&holder.id().to_string()) && error.contains("bash") && error.contains("ordinary-name"), "{error}");
        check_stopped_writers(&root, &[], &[]).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_archive_keeps_sparse_extents() {
        use std::io::{Seek, Write};
        use std::os::fd::AsRawFd;
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("source");
        let dst = temp.path().join("dest");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        let path = src.join("sparse");
        let mut file = fs::File::create(&path).unwrap();
        let stride = 2 * 1024 * 1024;
        for index in 0..7 {
            file.seek(std::io::SeekFrom::Start(index * stride)).unwrap();
            file.write_all(b"data").unwrap();
        }
        file.set_len(32 * 1024 * 1024).unwrap();
        file.sync_all().unwrap();
        // APFS may preallocate the gaps between writes. Punch real holes
        // so this fixture exercises the extended GNU sparse headers.
        for index in 0..6 {
            let mut extent = unsafe { std::mem::zeroed::<libc::fpunchhole_t>() };
            extent.fp_offset = (index * stride + 16 * 1024) as i64;
            extent.fp_length = (stride - 16 * 1024) as i64;
            assert_eq!(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &extent as *const _) }, 0);
        }
        let archive = temp.path().join("sparse.tar");
        archive_contents(&src, &archive).unwrap();
        assert!(fs::metadata(&archive).unwrap().len() < 1024 * 1024);
        unpack(&archive, &dst).unwrap();
        let restored = dst.join("sparse");
        assert!(fs::metadata(&restored).unwrap().blocks() < 2048);
        assert_eq!(store::sha256_file(&restored).unwrap(), store::sha256_file(&path).unwrap());
        let copied = temp.path().join("copied");
        fs::create_dir(&copied).unwrap();
        rsync(&src, &copied, &[], false).unwrap();
        rsync(&src, &copied, &[], true).unwrap();
        assert!(fs::metadata(copied.join("sparse")).unwrap().blocks() < 2048);
    }

    #[test]
    fn checkpoint_round_trip_preserves_wal_stores_assets_and_jobs_and_refuses_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        let agents = dir.path().join("agents");
        let checkpoint = dir.path().join("checkpoint");
        let l = Layout::new(&root, &root.join("generations"));
        for path in [
            root.join("memory"),
            agents.clone(),
            l.dir.clone(),
            root.join("target/release"),
            root.join("web"),
        ] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(l.installed_bin(), "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(l.installed_bin(), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("web/index.html"), "old web").unwrap();
        let web_link = root.join("web/latest.html");
        std::os::unix::fs::symlink("index.html", &web_link).unwrap();
        #[cfg(target_os = "macos")]
        set_symlink_mode(&web_link, 0o741).unwrap();
        let link_mode = fs::symlink_metadata(&web_link).unwrap().permissions().mode();
        let old_plist = b"<plist><dict><key>Program</key><string>true && true</string></dict></plist>";
        fs::write(agents.join("dev.nucleus.whatsapp.plist"), old_plist).unwrap();
        let settings = root.join("backup-repo");
        fs::create_dir(&settings).unwrap();
        let readonly = settings.join("config");
        fs::write(&readonly, b"read-only configuration").unwrap();
        fs::write(settings.join("._existing"), b"ordinary on-disk bytes").unwrap();
        fs::hard_link(&readonly, settings.join("config-link")).unwrap();
        #[cfg(target_os = "macos")]
        assert!(Command::new("/usr/bin/xattr")
            .args(["-w", "user.nucleus-test", "metadata"])
            .arg(&readonly).status().unwrap().success());
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o400)).unwrap();
        let custom = agents.join("dev.nucleus.custom-job.plist");
        fs::write(&custom, b"initial custom job").unwrap();
        fs::write(l.dir.join("state"), "old generations").unwrap();
        let db_path = root.join("memory/unregistered-store");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE messages (body TEXT); INSERT INTO messages VALUES ('old')").unwrap();
        let prior = previous_generation_state(&l, &checkpoint).unwrap();
        let user_settings = dir.path().join("home/claude/settings.json");
        let new_hook = dir.path().join("home/hooks/new-hook");
        fs::create_dir_all(user_settings.parent().unwrap()).unwrap();
        fs::write(&user_settings, "old user settings").unwrap();
        capture(
            &l,
            &Request {
                agents: agents.clone(),
                prefix: "dev.nucleus".into(),
                path: checkpoint.clone(),
                external_stores: Vec::new(),
                stop_tmux: false,
                user_files: vec![user_settings.clone(), new_hook.clone()],
            },
            &[],
            prior.path(),
            None,
        )
        .unwrap();
        db.execute_batch(
            "ALTER TABLE messages RENAME COLUMN body TO text; INSERT INTO messages VALUES ('new')",
        )
        .unwrap();
        drop(db);
        fs::write(l.installed_bin(), "#!/bin/sh\nexit 1\n").unwrap();
        fs::write(root.join("web/index.html"), "new web").unwrap();
        fs::write(root.join("new-store"), "new").unwrap();
        fs::write(agents.join("dev.nucleus.distiller.plist"), "new job").unwrap();
        fs::write(l.dir.join("state"), "new generations").unwrap();
        let archive = checkpoint.join("workspace.tar");
        let manifest = verify_checkpoint(&checkpoint, &root, &agents, "dev.nucleus").unwrap();
        assert!(manifest.contents_sha256.is_some());
        let mut tar = tar::Archive::new(fs::File::open(&archive).unwrap());
        let names: Vec<_> = tar.entries().unwrap()
            .map(|entry| entry.unwrap().path().unwrap().into_owned())
            .collect();
        assert!(names.contains(&PathBuf::from("workspace/backup-repo/._existing")));
        assert!(!names.contains(&PathBuf::from("workspace/backup-repo/._config")));
        fs::write(&custom, b"updated custom job").unwrap();
        fs::write(&user_settings, "candidate user settings").unwrap();
        fs::create_dir_all(new_hook.parent().unwrap()).unwrap();
        fs::write(&new_hook, "new wrapper").unwrap();
        fs::remove_file(&readonly).unwrap();
        fs::write(&readonly, b"changed").unwrap();
        let saved = fs::read(&archive).unwrap();
        fs::write(&archive, "broken archive").unwrap();
        assert!(restore(&l, &deps(), &agents, "dev.nucleus", &checkpoint, false, false).is_err());
        assert!(root.join("new-store").exists());
        assert!(!nucleus_core::restore_gate::path(&root).exists());
        fs::write(&archive, saved).unwrap();
        restore(&l, &deps(), &agents, "dev.nucleus", &checkpoint, false, false).unwrap();
        assert!(nucleus_core::restore_gate::path(&root).exists());
        assert_eq!(fs::read_to_string(&user_settings).unwrap(), "old user settings");
        assert!(!new_hook.exists());
        restore(&l, &deps(), &agents, "dev.nucleus", &checkpoint, true, false).unwrap();
        assert!(Command::new(l.installed_bin()).status().unwrap().success());
        assert_eq!(
            fs::read_to_string(root.join("web/index.html")).unwrap(),
            "old web"
        );
        assert_eq!(fs::read_link(&web_link).unwrap(), PathBuf::from("index.html"));
        assert_eq!(fs::symlink_metadata(&web_link).unwrap().permissions().mode(), link_mode);
        assert_eq!(
            fs::read(agents.join("dev.nucleus.whatsapp.plist")).unwrap(),
            old_plist
        );
        assert_eq!(fs::read(&custom).unwrap(), b"updated custom job");
        assert_eq!(fs::read(&readonly).unwrap(), b"read-only configuration");
        #[cfg(target_os = "macos")]
        assert_eq!(macos_files::attributes(&readonly).unwrap()["user.nucleus-test"], b"metadata");
        assert_eq!(fs::metadata(&readonly).unwrap().permissions().mode() & 0o777, 0o400);
        assert_eq!(fs::metadata(&readonly).unwrap().ino(), fs::metadata(settings.join("config-link")).unwrap().ino());
        assert_eq!(fs::read(settings.join("._existing")).unwrap(), b"ordinary on-disk bytes");
        assert_eq!(
            fs::read_to_string(l.dir.join("state")).unwrap(),
            "old generations"
        );
        assert!(!agents.join("dev.nucleus.distiller.plist").exists());
        assert!(!root.join("new-store").exists());
        let old = rusqlite::Connection::open(&db_path).unwrap();
        let messages: String = old
            .query_row("SELECT group_concat(body) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(messages, "old");
    }

    fn with_controlling_terminal(
        command: &mut Command,
    ) -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
        use std::os::fd::FromRawFd;
        use std::os::unix::process::CommandExt;
        let (mut master, mut slave) = (-1, -1);
        unsafe {
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut()
                ),
                0
            );
            command.pre_exec(move || {
                #[cfg(target_os = "macos")]
                let request = libc::c_ulong::from(libc::TIOCSCTTY);
                #[cfg(not(target_os = "macos"))]
                let request = libc::TIOCSCTTY;
                if libc::setsid() == -1 || libc::ioctl(slave, request, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(slave);
                libc::close(master);
                Ok(())
            });
            (
                std::os::fd::OwnedFd::from_raw_fd(master),
                std::os::fd::OwnedFd::from_raw_fd(slave),
            )
        }
    }

    #[test]
    #[ignore = "requires paths to the archived old executable and the built candidate"]
    fn historical_executables_work_again_after_first_install_and_return() {
        let old = PathBuf::from(std::env::var_os("NUCLEUS_CHECKPOINT_TEST_OLD").unwrap());
        let candidate = PathBuf::from(std::env::var_os("NUCLEUS_CHECKPOINT_TEST_NEW").unwrap());
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        let agents = dir.path().join("agents");
        let home = dir.path().join("home");
        let checkpoint = dir.path().join("checkpoint");
        let l = Layout::new(&root, &root.join("generations"));
        for d in [
            root.join("memory"),
            root.join("tier2"),
            root.join("target/release"),
            agents.clone(),
            home.clone(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(root.join("nucleus.toml.example"), "").unwrap();
        let old_config = std::env::var_os("NUCLEUS_CHECKPOINT_TEST_CONFIG").unwrap();
        fs::copy(old_config, root.join("nucleus.toml")).unwrap();
        fs::copy(old, l.installed_bin()).unwrap();
        let cli = |args: &[&str]| {
            let mut cmd = Command::new(l.installed_bin());
            let _terminal = with_controlling_terminal(&mut cmd);
            let result = cmd
                .args(args)
                .current_dir(&root)
                .env("NUCLEUS_USER_NAME", "Operator")
                .env("NUCLEUS_WORKSPACE_ROOT", &root)
                .env("NUCLEUS_TIER2_DIR", root.join("tier2"))
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap()
        };
        cli(&["needs-me", "list"]);
        cli(&["reminders", "list"]);
        cli(&["work", "list"]);
        let work = root.join("memory/work.db");
        let db = rusqlite::Connection::open(&work).unwrap();
        db.execute_batch("INSERT INTO events(id,source,external_id,kind,title,body,labels_json,state,raw_json,accepted,first_seen_at,last_seen_at)
                          VALUES (1,'github','scratch-1','issue','Before work cutover','Review','[]','open','{}',1,'2026-10-31','2026-10-31');
                          INSERT INTO items(id,event_id,repo,title,stage,created_at,updated_at)
                          VALUES (7,1,'example/review','Before work cutover','queued','2026-10-31','2026-10-31')").unwrap();
        drop(db);
        assert!(cli(&["work", "list"]).contains("Before work cutover"));
        let reminder = root.join("memory/reminders.db");
        let db = rusqlite::Connection::open(&reminder).unwrap();
        db.execute_batch("INSERT INTO reminders(id,body,title,cron,status,created_at)
                          VALUES (91,'Before cutover','Before cutover','0 8 12 * *','active','2026-10-31')").unwrap();
        drop(db);
        let cfg = nucleus_core::config::load_generations(&root).unwrap();
        let report = install::install(
            &l,
            &cfg,
            &deps(),
            &install::Args {
                binary: candidate,
                without_window: true,
                manual_checkpoint: Some(Request {
                    path: checkpoint.clone(),
                    agents: agents.clone(),
                    prefix: "dev.nucleus".into(),
                    external_stores: Vec::new(),
                    stop_tmux: false,
                    user_files: Vec::new(),
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(report.window.is_none());
        assert!(report.supervisor.is_ok(), "{:?}", report.supervisor);
        fs::write(
            root.join("nucleus.toml"),
            include_str!("../../../nucleus.toml.example"),
        )
        .unwrap();
        cli(&["needs-me", "list"]);
        cli(&["reminders", "list"]);
        let db = rusqlite::Connection::open(&reminder).unwrap();
        db.execute_batch("UPDATE reminders SET title = 'After cutover' WHERE id = 91")
            .unwrap();
        drop(db);
        assert!(cli(&["reminders", "list"]).contains("After cutover"));
        assert!(cli(&["work", "list"]).contains("Before work cutover"));
        let db = rusqlite::Connection::open(&work).unwrap();
        db.execute_batch("UPDATE runs SET title = 'After work cutover' WHERE id = 7")
            .unwrap();
        drop(db);
        assert!(cli(&["work", "list"]).contains("After work cutover"));
        restore(&l, &deps(), &agents, "dev.nucleus", &checkpoint, false, false).unwrap();
        restore(&l, &deps(), &agents, "dev.nucleus", &checkpoint, true, false).unwrap();
        cli(&["needs-me", "list"]);
        let out = cli(&["reminders", "list"]);
        assert!(
            out.contains("Before cutover") && !out.contains("After cutover"),
            "{out}"
        );
        let out = cli(&["work", "list"]);
        assert!(
            out.contains("Before work cutover") && !out.contains("After work cutover"),
            "{out}"
        );
    }
}
