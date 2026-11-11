//! Install of a signed build as a new generation (ADR-043 §1–§3).
//!
//! `tools/build.sh` signs and verifies a copy of the build, then runs
//! `<copy> generations install --binary <copy> --root <root>`. With
//! `generations.lock` held, this:
//!
//! 1. identifies the installed generation by the hash of
//!    `target/release/nucleus`; an installed file that matches no
//!    generation is adopted as one (the first install that keeps
//!    generations, or a file installed by other means);
//! 2. reads the candidate's `--version` and `schema-versions`; a candidate
//!    that cannot answer is not installed;
//! 3. stores the candidate as generation N;
//! 4. snapshots every database whose ledger lacks a version of the
//!    candidate, into the previous generation's directory; a failed
//!    snapshot stops the install;
//! 5. moves a copy of generation N over `target/release/nucleus`;
//! 6. opens the check window (or a new one in the chain of an open window,
//!    when the install is a fix inside the window);
//! 7. removes the oldest generations beyond [`store::KEEP`], never one that
//!    the open window or the installed binary needs.
//!
//! After the lock is released it restarts the services and starts the
//! window supervisor from the rollback target's binary. Any failure before
//! step 5 leaves `target/release/nucleus` unchanged and removes what the
//! install created.

use crate::deps::{Deps, run_with_timeout};
use crate::schema::{self, SchemaVersions};
use crate::store::{self, GenerationRecord, Layout, State};
use crate::window::{Status, Window};
use anyhow::{Context, Result, bail};
use nucleus_core::config::GenerationsConfig;
use std::path::{Path, PathBuf};
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default)]
pub struct Args {
    pub binary: PathBuf,
    pub built_at: Option<String>,
    pub source_rev: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Report {
    /// True when the build is identical to the installed generation: nothing
    /// was installed, no window opened.
    pub unchanged: bool,
    pub generation: u64,
    pub version: String,
    pub previous: Option<u64>,
    pub adopted: Option<u64>,
    pub snapshots: Vec<String>,
    pub window: Option<Window>,
    /// Why no window runs, when none does.
    pub no_window: Option<String>,
    pub removed: Vec<u64>,
    pub restarted: Result<Vec<String>, String>,
    pub supervisor: Result<(), String>,
}

pub fn install(l: &Layout, cfg: &GenerationsConfig, deps: &Deps, args: &Args) -> Result<Report> {
    std::fs::create_dir_all(&l.dir)?;
    let lock = store::FileLock::acquire(&l.lock_path())?;
    let mut state = store::load_state(l)?;
    let window = store::read_json::<Window>(&l.window_path())?;

    // 1. The installed generation.
    let mut adopted = None;
    let previous = match store::identify_installed(l, &state)? {
        Some(n) => Some(n),
        None if l.installed_bin().exists() => {
            let n = adopt(l, &mut state)?;
            adopted = Some(n);
            Some(n)
        }
        None => None,
    };

    // 2. The candidate answers.
    let version = probe(&args.binary, &["--version"], &l.root)?.trim().to_string();
    let schemas = SchemaVersions::parse(&probe(&args.binary, &["schema-versions"], &l.root)?)?;
    let sha = store::sha256_file(&args.binary)?;
    if let Some(p) = previous {
        if store::load_record(l, p)?.sha256 == sha {
            return Ok(Report {
                unchanged: true,
                generation: p,
                version,
                previous,
                adopted,
                snapshots: Vec::new(),
                window: None,
                no_window: Some(format!("the build is identical to the installed generation {p}; nothing was installed")),
                removed: Vec::new(),
                restarted: Ok(Vec::new()),
                supervisor: Ok(()),
            });
        }
    }

    // 3. Generation N.
    let n = state.last_number.max(l.generations()?.last().copied().unwrap_or(0)) + 1;
    let open = window.as_ref().filter(|w| w.is_open());
    let (target, chain) = match (open, previous) {
        // A fix inside the window: the rollback target stays the known-good
        // generation, and this install joins the chain.
        (Some(w), _) => (Some(w.target), w.chain.iter().copied().chain([n]).collect::<Vec<_>>()),
        (None, Some(p)) => (Some(p), vec![n]),
        (None, None) => (None, vec![n]),
    };
    let mut record = GenerationRecord {
        format: store::FORMAT,
        number: n,
        version: version.clone(),
        built_at: args.built_at.clone(),
        source_rev: args.source_rev.clone(),
        created_at: store::now(),
        sha256: sha,
        migrations: Some(schemas.as_map()),
        adopted: false,
        installed_over: previous,
        snapshots: None,
        rolled_back_at: None,
    };
    let staging = l.dir.join(format!(".staging-gen-{n:06}"));
    let _ = std::fs::remove_dir_all(&staging);
    let created = (|| -> Result<()> {
        store::copy_executable(&args.binary, &staging.join("nucleus"))?;
        if store::sha256_file(&staging.join("nucleus"))? != record.sha256 {
            bail!("the copy of the build does not match the build");
        }
        store::write_json(&staging.join("generation.json"), &record)?;
        std::fs::rename(&staging, l.gen_dir(n))?;
        store::sync_dir(&l.dir)
    })();
    if let Err(e) = created {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e.context(format!("storing generation {n}")));
    }
    let undo_gen = |l: &Layout| {
        let _ = std::fs::remove_dir_all(l.gen_dir(n));
    };

    // 4. Snapshots, stored with the generation installed before.
    let changes = match schema::changes(&l.root, &schemas) {
        Ok(c) => c,
        Err(e) => {
            undo_gen(l);
            return Err(e.context("reading the database ledgers"));
        }
    };
    let mut snapshot_dbs = Vec::new();
    if !changes.is_empty() {
        match previous {
            Some(p) => match crate::snapshot::take(l, p, n, &changes) {
                Ok(r) => {
                    snapshot_dbs = r.databases.clone();
                    record.snapshots = Some(r);
                    if let Err(e) = store::write_json(&l.gen_record(n), &record) {
                        let _ = std::fs::remove_dir_all(l.snapshot_dir(p, n));
                        undo_gen(l);
                        return Err(e);
                    }
                }
                Err(e) => {
                    undo_gen(l);
                    return Err(e.context("snapshot before the install failed; the installed binary is unchanged"));
                }
            },
            None => eprintln!(
                "no earlier generation to roll back to: the databases this build changes ({}) are not copied",
                changes.iter().map(|c| c.db.as_str()).collect::<Vec<_>>().join(", ")
            ),
        }
    }

    // 5. The move into the fixed path.
    if let Err(e) = store::replace_by_rename(&l.gen_bin(n), &l.installed_bin(), |tmp| deps.verifier.verify(tmp)) {
        if let Some(p) = previous {
            let _ = std::fs::remove_dir_all(l.snapshot_dir(p, n));
        }
        undo_gen(l);
        return Err(e.context("moving the build into place; the installed binary is unchanged"));
    }
    state.last_number = n;
    state.installed = Some(n);
    if state.known_good.is_none() && target.is_none() {
        // The very first generation has nothing to be checked against.
        state.known_good = Some(n);
    }
    store::write_json(&l.state_path(), &state)?;

    // 6. The window.
    let mut no_window = None;
    let mut new_window = None;
    if let Some(t) = target {
        let supervisor_ok = supervisor_protocol(l, t);
        let length = cfg.window()?.as_secs();
        let interval = cfg.interval()?.as_secs();
        if let Some(mut old) = window.clone().filter(|w| w.is_open()) {
            old.close(Status::Superseded, chrono::Utc::now().timestamp(), format!("generation {n} installed inside the window"));
            store::append_line(&l.windows_log(), &serde_json::to_string(&old)?)?;
        }
        let mut w = Window::new(n, t, chain.clone(), chrono::Utc::now().timestamp(), length, interval);
        match supervisor_ok {
            Ok(()) => {
                store::replace_by_rename(&l.gen_bin(t), &l.supervisor_bin(), |_| Ok(()))?;
                new_window = Some(w.clone());
            }
            Err(why) => {
                w.close(Status::Abandoned, w.started_at, format!("no window: {why}"));
                no_window = Some(why);
            }
        }
        store::write_json(&l.window_path(), &w)?;
        if !w.is_open() {
            store::append_line(&l.windows_log(), &serde_json::to_string(&w)?)?;
        }
    } else {
        no_window = Some("this is the first generation; there is nothing to roll back to".to_string());
    }

    // 7. Rotation.
    let removed = rotate(l, &state, new_window.as_ref())?;
    drop(lock);

    let restarted = deps.services.restart(&l.installed_bin()).map_err(|e| format!("{e:#}"));
    let supervisor = match &new_window {
        Some(_) => deps.launcher.start_supervisor(&l.supervisor_bin(), l).map_err(|e| format!("{e:#}")),
        None => Ok(()),
    };
    Ok(Report {
        unchanged: false,
        generation: n,
        version,
        previous,
        adopted,
        snapshots: snapshot_dbs,
        window: new_window,
        no_window,
        removed,
        restarted,
        supervisor,
    })
}

/// Run the candidate with `args` and return its stdout; any failure stops
/// the install.
fn probe(bin: &Path, args: &[&str], root: &Path) -> Result<String> {
    let a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let out = run_with_timeout(bin, &a, root, PROBE_TIMEOUT)?;
    if !out.ok {
        bail!("`{} {}` failed: {}", bin.display(), args.join(" "), out.tail);
    }
    Ok(out.stdout)
}

/// Keep the installed file as a generation of its own.
fn adopt(l: &Layout, state: &mut State) -> Result<u64> {
    let n = state.last_number.max(l.generations()?.last().copied().unwrap_or(0)) + 1;
    let bin = l.installed_bin();
    let version = run_with_timeout(&bin, &["--version".to_string()], &l.root, Duration::from_secs(10))
        .ok()
        .filter(|o| o.ok)
        .map(|o| o.stdout.trim().to_string())
        .unwrap_or_else(|| "unknown (adopted)".to_string());
    let migrations = run_with_timeout(&bin, &["schema-versions".to_string()], &l.root, Duration::from_secs(10))
        .ok()
        .filter(|o| o.ok)
        .and_then(|o| SchemaVersions::parse(&o.stdout).ok())
        .map(|s| s.as_map());
    let staging = l.dir.join(format!(".staging-gen-{n:06}"));
    let _ = std::fs::remove_dir_all(&staging);
    store::copy_executable(&bin, &staging.join("nucleus"))?;
    let rec = GenerationRecord {
        format: store::FORMAT,
        number: n,
        version,
        built_at: None,
        source_rev: None,
        created_at: store::now(),
        sha256: store::sha256_file(&staging.join("nucleus"))?,
        migrations,
        adopted: true,
        installed_over: None,
        snapshots: None,
        rolled_back_at: None,
    };
    store::write_json(&staging.join("generation.json"), &rec)?;
    std::fs::rename(&staging, l.gen_dir(n))?;
    state.last_number = n;
    state.installed = Some(n);
    state.known_good = Some(n);
    store::write_json(&l.state_path(), state)?;
    Ok(n)
}

/// Ok when the target generation can run a window supervisor of this
/// protocol. An adopted binary built before ADR-043 cannot; then no window
/// runs, because the supervisor must not run from the candidate.
fn supervisor_protocol(l: &Layout, target: u64) -> std::result::Result<(), String> {
    let bin = l.gen_bin(target);
    match run_with_timeout(&bin, &["generations".into(), "protocol".into()], &l.root, Duration::from_secs(10)) {
        Ok(o) if o.ok && o.stdout.trim() == store::PROTOCOL.to_string() => Ok(()),
        Ok(o) if o.ok => Err(format!("generation {target} speaks supervisor protocol {:?}, this build {}", o.stdout.trim(), store::PROTOCOL)),
        Ok(_) | Err(_) => Err(format!("generation {target} has no window supervisor (built before ADR-043)")),
    }
}

/// Remove the oldest generations beyond [`store::KEEP`]. Never removed: the
/// installed generation, the known-good one, and every generation of the
/// open window (its target and chain hold the snapshots a rollback needs).
pub fn rotate(l: &Layout, state: &State, window: Option<&Window>) -> Result<Vec<u64>> {
    let mut all = l.generations()?;
    let mut protected: Vec<u64> = state.installed.into_iter().chain(state.known_good).collect();
    if let Some(w) = window.filter(|w| w.is_open()) {
        protected.push(w.target);
        protected.extend(&w.chain);
    }
    let mut removed = Vec::new();
    while all.len() > store::KEEP {
        let Some(pos) = all.iter().position(|g| !protected.contains(g)) else { break };
        let g = all.remove(pos);
        std::fs::remove_dir_all(l.gen_dir(g)).with_context(|| format!("removing generation {g}"))?;
        removed.push(g);
    }
    Ok(removed)
}
