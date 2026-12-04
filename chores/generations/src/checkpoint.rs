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
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Request {
    pub path: PathBuf,
    pub agents: PathBuf,
    pub prefix: String,
    pub external_stores: Vec<PathBuf>,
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
    cmd.args(["-a", "--hard-links", "--delete", "--checksum"]);
    command(cmd.args(filters).arg("--").arg(src.join(".")).arg(dest.join(".")))?;
    Ok(())
}

// The checkpoint uses only root-relative path exclusions and exact job-file
// inclusions. Hash the same selection on disk without interpreting file data.
fn contents_sha256(root: &Path, filters: &[String]) -> Result<String> {
    fn walk(root: &Path, dir: &Path, filters: &[String], hash: &mut Sha256) -> Result<()> {
        let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_unstable_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let relative = path.strip_prefix(root)?.as_os_str().as_bytes();
            let ty = entry.file_type()?;
            if let Some(filter) = filters.iter().find(|filter| {
                if let Some(name) = filter.strip_prefix("--include=") {
                    return relative == name.as_bytes();
                }
                let name = filter.strip_prefix("--exclude=").unwrap();
                name == "*" || name.strip_prefix('/').is_some_and(|name| {
                    if let Some(name) = name.strip_suffix('/') {
                        ty.is_dir() && relative == name.as_bytes()
                    } else {
                        relative == name.as_bytes()
                    }
                })
            }) {
                if filter.starts_with("--exclude=") {
                    continue;
                }
            }
            hash.update((relative.len() as u64).to_be_bytes());
            hash.update(relative);
            hash.update((entry.metadata()?.mode() & 0o7777).to_be_bytes());
            if ty.is_dir() {
                hash.update(b"d");
                walk(root, &path, filters, hash)?;
            } else if ty.is_file() {
                hash.update(b"f");
                hash.update(store::sha256_file(&path)?);
            } else if ty.is_symlink() {
                hash.update(b"l");
                let target = fs::read_link(&path)?;
                let bytes = target.as_os_str().as_bytes();
                hash.update((bytes.len() as u64).to_be_bytes());
                hash.update(bytes);
            } else {
                bail!("checkpoint cannot capture special file {}", path.display());
            }
        }
        Ok(())
    }

    let mut hash = Sha256::new();
    walk(root, root, filters, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn workspace_filters() -> Vec<String> {
    [
        "/.git",
        "/target/",
        "/generations/",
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

fn check_databases(dir: &Path, root: &Path, source: &Path, external: &[PathBuf]) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let path = entry.path();
        if ty.is_symlink() {
            let target = fs::read_link(&path)?;
            let relative_target = if target.is_absolute() {
                target
            } else {
                path.parent().unwrap().join(target)
            };
            if let Ok(real) = relative_target.canonicalize() {
                ensure!(
                    real.starts_with(root)
                        || real.starts_with(source)
                        || external.iter().any(|store| real.starts_with(store)),
                    "checkpoint cannot capture external symlink {}",
                    path.display()
                );
            }
        } else if ty.is_dir() {
            check_databases(&path, root, source, external)?;
        } else if ty.is_file() {
            let mut signature = [0; 16];
            let mut file = fs::File::open(&path)?;
            use std::io::ErrorKind;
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
    tar.unpack(into).context("extracting the checkpoint archive")?;
    #[cfg(target_os = "macos")]
    restore_symlink_modes(archive, into)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn restore_symlink_modes(archive: &Path, into: &Path) -> Result<()> {
    use std::path::Component;

    // Darwin applies the umask when creating a symlink. tar restores the
    // target and timestamps, and the archived mode needs a separate lchmod.
    let root = into.canonicalize()?;
    let mut tar = tar::Archive::new(fs::File::open(archive)?);
    for entry in tar.entries_with_seek()? {
        let entry = entry?;
        if !entry.header().entry_type().is_symlink() {
            continue;
        }
        let name = entry.path()?;
        ensure!(
            name.components().all(|c| matches!(c, Component::CurDir | Component::Normal(_))),
            "unsafe checkpoint symlink path {}",
            name.display()
        );
        let path = root.join(name);
        ensure!(
            path.parent().context("checkpoint symlink has no parent")?.canonicalize()?.starts_with(&root)
                && fs::symlink_metadata(&path)?.is_symlink(),
            "checkpoint symlink escaped its extraction directory: {}",
            path.display()
        );
        set_symlink_mode(&path, entry.header().mode()?)?;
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

fn verify_checkpoint(dir: &Path, root: &Path, agents: &Path, prefix: &str) -> Result<Manifest> {
    let md = fs::symlink_metadata(dir)?;
    ensure!(
        md.is_dir() && md.uid() == unsafe { libc::geteuid() } && md.mode() & 0o077 == 0,
        "checkpoint must be a private directory owned by the operator"
    );
    let manifest_path = dir.join("manifest.json");
    let manifest_hash = fs::read_to_string(dir.join("manifest.sha256"))
        .context("checkpoint manifest digest is missing")?;
    ensure!(
        store::sha256_file(&manifest_path)? == manifest_hash.trim(),
        "checkpoint manifest digest does not match"
    );
    let m: Manifest =
        store::read_json(&manifest_path)?.context("checkpoint manifest is missing")?;
    ensure!(
        (m.format == 1 || (m.format == 2 && m.contents_sha256.is_some()))
            && m.workspace == root && m.agents == agents && m.prefix == prefix,
        "checkpoint belongs to a different workspace, instance, or format"
    );
    ensure!(
        store::sha256_file(&dir.join("workspace.tar"))? == m.archive_sha256,
        "checkpoint archive does not match the manifest"
    );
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
    store::copy_executable(&binary, &saved_binary)?;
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

fn check_stopped_writers(root: &Path) -> Result<()> {
    let active: Vec<_> = nucleus_core::restore_gate::live_writers(root)
        .into_iter()
        .filter(|writer| writer.pid != std::process::id() as i32)
        .map(|writer| writer.to_string())
        .collect();
    ensure!(
        active.is_empty(),
        "workspace writers are still running: {}",
        active.join(", ")
    );
    Ok(())
}

pub fn capture(l: &Layout, request: &Request, loaded: &[String], generations: &Path) -> Result<()> {
    let Request {
        agents,
        prefix,
        path: checkpoint,
        external_stores,
    } = request;
    ensure!(
        l.dir == l.root.join("generations"),
        "the first-install checkpoint requires the workspace's generations directory"
    );
    let checkpoint = location(&l.root, checkpoint)?;
    let parent = checkpoint.parent().unwrap();
    let stage_dir = private_tempdir(".checkpoint-stage-", parent)?;
    let staging = private_tempdir(".checkpoint-", parent)?;
    check_stopped_writers(&l.root)?;
    stage(&l.root, agents, prefix, stage_dir.path())?;
    for (i, store) in external_stores.iter().enumerate() {
        let dest = stage_dir.path().join("external").join(i.to_string());
        fs::create_dir_all(&dest)?;
        rsync(store, &dest, &[], false)?;
        rsync(store, &dest, &[], true)?;
    }
    fs::create_dir(stage_dir.path().join("generations"))?;
    rsync(
        &generations.join("generations"),
        &stage_dir.path().join("generations"),
        &[],
        false,
    )?;
    let archive = staging.path().join("workspace.tar");
    check_stopped_writers(&l.root)?;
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
    let verified_workspace = verification.path().join("workspace");
    check_databases(&verified_workspace, &verified_workspace, &l.root, external_stores)?;
    for (i, store) in external_stores.iter().enumerate() {
        let verified_store = verification.path().join("external").join(i.to_string());
        check_databases(&verified_store, &verified_store, store, external_stores)?;
    }
    let manifest = Manifest {
        format: 2,
        workspace: l.root.clone(),
        agents: agents.to_owned(),
        prefix: prefix.clone(),
        loaded: loaded.to_owned(),
        external_stores: external_stores.clone(),
        archive_sha256: store::sha256_file(&archive)?,
        contents_sha256: Some(contents_sha256),
    };
    let manifest_path = staging.path().join("manifest.json");
    store::write_json(&manifest_path, &manifest)?;
    let checksum = staging.path().join("manifest.sha256");
    fs::write(&checksum, store::sha256_file(&manifest_path)?)?;
    fs::File::open(&checksum)?.sync_all()?;
    verify_checkpoint(staging.path(), &l.root, agents, prefix)?;
    // Reserve this exact name so a previous checkpoint cannot be replaced.
    fs::DirBuilder::new().mode(0o700).create(&checkpoint)?;
    fs::rename(&archive, checkpoint.join("workspace.tar"))?;
    fs::rename(manifest_path, checkpoint.join("manifest.json"))?;
    fs::rename(checksum, checkpoint.join("manifest.sha256"))?;
    store::sync_dir(&checkpoint)?;
    store::sync_dir(parent)?;
    println!(
        "verified first-install checkpoint: {}",
        checkpoint.display()
    );
    Ok(())
}

pub fn restore(
    l: &Layout,
    deps: &Deps,
    agents: &Path,
    prefix: &str,
    checkpoint: &Path,
) -> Result<()> {
    let checkpoint = location(&l.root, checkpoint)?;
    let manifest = verify_checkpoint(&checkpoint, &l.root, agents, prefix)?;
    let paths = external_stores(&l.root, &checkpoint, agents, &manifest.external_stores)?;
    ensure!(
        paths == manifest.external_stores,
        "an external writable store has moved since the checkpoint"
    );
    let stage = private_tempdir(".return-stage-", checkpoint.parent().unwrap())?;
    unpack(&checkpoint.join("workspace.tar"), stage.path())?;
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
    let _lock = store::FileLock::acquire(&l.lock_path())?;
    let current = deps.services.checkpoint_jobs(&l.installed_bin())?;
    let identity = nucleus_core::restore_gate::GateProc::this();
    let gate = nucleus_core::restore_gate::Gate::install(
        "first-install-return",
        "return to the previous install",
        vec![identity.clone()],
    );
    nucleus_core::restore_gate::close(&l.root, &gate)?;
    println!("returning to the previous install discards everything written after the install");
    deps.services.stop_writers(&current)?;
    let _supervisor_lock = store::FileLock::try_acquire(&l.supervisor_lock())?
        .context("a supervisor is still running; wait for it to stop and retry the return")?;
    install::wait_for_binary(l, deps, Duration::from_secs(60), &[identity])?;

    check_stopped_writers(&l.root)?;

    // Keep the restore gate and generations lock in place until the
    // workspace, executable and jobs have all been verified in place.
    let mut filters = workspace_filters();
    filters.extend([
        "--exclude=/memory/generations.lock".into(),
        "--exclude=/memory/generations-supervisor.lock".into(),
    ]);
    rsync(&workspace, &l.root, &filters, false)?;
    rsync(&workspace, &l.root, &filters, true)?;
    for (i, store) in paths.iter().enumerate() {
        let saved = stage.path().join("external").join(i.to_string());
        rsync(&saved, store, &[], false)?;
        rsync(&saved, store, &[], true)?;
    }
    store::replace_by_rename(&binary, &l.installed_bin(), |_| Ok(()))?;
    ensure!(
        store::sha256_file(&binary)? == store::sha256_file(&l.installed_bin())?,
        "restored binary differs from the checkpoint"
    );
    let filters = agent_filters(prefix);
    rsync(&jobs, agents, &filters, false)?;
    rsync(&jobs, agents, &filters, true)?;
    rsync(&stage.path().join("generations"), &l.dir, &[], false)?;
    rsync(&stage.path().join("generations"), &l.dir, &[], true)?;
    nucleus_core::restore_gate::open(&l.root, "first-install-return")?;
    let started = deps.services.start_writers(&manifest.loaded)?;
    println!(
        "previous install restored and verified; started {}",
        started.join(", ")
    );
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
        capture(
            &l,
            &Request {
                agents: agents.clone(),
                prefix: "dev.nucleus".into(),
                path: checkpoint.clone(),
                external_stores: Vec::new(),
            },
            &[],
            prior.path(),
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
        fs::remove_file(&readonly).unwrap();
        fs::write(&readonly, b"changed").unwrap();
        let saved = fs::read(&archive).unwrap();
        fs::write(&archive, "broken archive").unwrap();
        assert!(restore(&l, &deps(), &agents, "dev.nucleus", &checkpoint).is_err());
        assert!(root.join("new-store").exists());
        assert!(!nucleus_core::restore_gate::path(&root).exists());
        fs::write(&archive, saved).unwrap();
        restore(&l, &deps(), &agents, "dev.nucleus", &checkpoint).unwrap();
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
        restore(&l, &deps(), &agents, "dev.nucleus", &checkpoint).unwrap();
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
