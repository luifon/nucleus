//! F-S after the third upgrade. The older supervisor is a fake binary (a
//! shell script) that answers `generations status` as a build before this
//! one does when nucleus.toml holds a key it does not know: it prints the
//! settings loader's "unknown field" error and exits 1.
use super::*;
use std::os::unix::fs::PermissionsExt;

pub(crate) const REFUSING: &str = "#!/bin/sh\necho \"Error: \\`nucleus generations\\` does not run: this is a test instance and its settings cannot be checked: loading nucleus.toml: unknown field \\`clone_failing_after\\`, expected one of \\`enabled\\`, \\`report_every\\`\" >&2\nexit 1\n";

pub(crate) fn workspace(script: Option<&str>) -> tempfile::TempDir {
    let ws = tempfile::tempdir().unwrap();
    let gens = ws.path().join("generations");
    std::fs::create_dir_all(gens.join("supervisor")).unwrap();
    std::fs::create_dir_all(ws.path().join("memory/swarm/beats")).unwrap();
    std::fs::write(ws.path().join("memory/generations-location"), gens.to_str().unwrap()).unwrap();
    std::fs::write(ws.path().join("nucleus.toml"), "[swarm]\nclone_failing_after = \"2m\"\n").unwrap();
    if let Some(s) = script {
        set_supervisor(ws.path(), s);
    }
    ws
}

pub(crate) fn set_supervisor(ws: &Path, script: &str) {
    let p = ws.join("generations/supervisor/nucleus");
    // A new inode, as an install's rename gives.
    let tmp = ws.join("generations/supervisor/.new");
    std::fs::write(&tmp, script).unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&tmp, &p).unwrap();
}

#[test]
fn fs_the_older_supervisors_own_check_names_the_refused_key() {
    let ws = workspace(Some(REFUSING));
    assert_eq!(run(ws.path()), Outcome::Cause(SupervisorCause::SettingsRefused { key: "clone_failing_after".into() }));
    // It reads the settings and answers: no problem.
    set_supervisor(ws.path(), "#!/bin/sh\n[ \"$1 $2 $3\" = \"generations status --root\" ] || exit 9\necho 'generation 6 ...'\nexit 0\n");
    assert_eq!(run(ws.path()), Outcome::Ok);
    // Another failure of the status command.
    set_supervisor(ws.path(), "#!/bin/sh\necho 'Error: something else' >&2\nexit 3\n");
    assert_eq!(run(ws.path()), Outcome::Cause(SupervisorCause::StartFailed { status: Some(3) }));
    // Bounded in time: one that hangs is ended.
    set_supervisor(ws.path(), "#!/bin/sh\nsleep 30\n");
    let t = std::time::Instant::now();
    assert_eq!(run_with(ws.path(), Duration::from_millis(300)), Outcome::Cause(SupervisorCause::StartFailed { status: None }));
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    // Missing, and no generation at all.
    std::fs::remove_file(ws.path().join("generations/supervisor/nucleus")).unwrap();
    assert_eq!(run(ws.path()), Outcome::Cause(SupervisorCause::SupervisorMissing));
    std::fs::remove_file(ws.path().join("memory/generations-location")).unwrap();
    assert_eq!(run(ws.path()), Outcome::NoGeneration);
    // The key is read from the loaders' own words, where they are about
    // the settings file (L1).
    assert_eq!(refused_key("Error: loading nucleus.toml: unknown field `x_y`, expected one of `a`").as_deref(), Some("x_y"));
    assert_eq!(refused_key("unknown field: found `x`, expected `one of` for key \"default.swarm.x\" in /w/nucleus.toml TOML file").as_deref(), Some("x"));
    assert_eq!(refused_key("loading nucleus.toml: unknown field `a b`").as_deref(), Some(""), "settings refused, no key named");
    assert_eq!(refused_key("loading nucleus.toml: missing field `x`"), None);
}

/// L1 (review after the acceptance): an "unknown field" the older binary
/// prints about another file (a generation record or the window file of a
/// newer build) is not a settings refusal: no key is named and the beat is
/// not written for it.
#[test]
fn l1_an_unknown_field_of_another_file_is_not_a_settings_refusal() {
    let ws = workspace(Some("#!/bin/sh\necho 'Error: reading /w/generations/gen-000007/generation.json: unknown field `added_by_newer`, expected one of `n`' >&2\nexit 1\n"));
    assert_eq!(run(ws.path()), Outcome::Cause(SupervisorCause::StartFailed { status: Some(1) }));
    set_supervisor(ws.path(), "#!/bin/sh\necho 'Error: unknown field `x` at line 1 column 9' >&2\nexit 1\n");
    assert_eq!(run(ws.path()), Outcome::Cause(SupervisorCause::StartFailed { status: Some(1) }), "no file named: not the settings");
    assert_eq!(refused_key("reading /g/window.json: unknown field `x` (loaded with nucleus.toml)"), None);
}

/// L2: a check that did not answer (here it times out once) is not kept as
/// "no problem" for the fingerprint: it runs again after a while, and then
/// names the refusal.
#[test]
fn l2_a_check_that_did_not_answer_runs_again() {
    let ws = workspace(None);
    let flag = ws.path().join("hung-once");
    let script = format!(
        "#!/bin/sh\nif [ ! -f {f} ]; then touch {f}; exit 7; fi\n{}",
        REFUSING.trim_start_matches("#!/bin/sh\n"),
        f = flag.display()
    );
    set_supervisor(ws.path(), &script);
    assert_eq!(refresh(ws.path(), 1_000), None, "the first run did not answer");
    assert_eq!(refresh(ws.path(), 1_000 + RETRY_AFTER_MS - 1), None, "not again before the retry time");
    let p = refresh(ws.path(), 1_000 + RETRY_AFTER_MS).expect("run again with the same settings and binary");
    assert!(matches!(p.cause, SupervisorCause::SettingsRefused { .. }));
}

/// L3: the episode is the cause's kind: a second refused key after the
/// first was removed keeps the episode (one notice, not one per key).
#[test]
fn l3_a_second_refused_key_is_the_same_episode() {
    let ws = workspace(Some(REFUSING));
    let first = refresh(ws.path(), 1_000).unwrap();
    std::fs::write(ws.path().join("nucleus.toml"), "[swarm]\nreturn_stall_notice_after = \"6h\"\n").unwrap();
    set_supervisor(ws.path(), &REFUSING.replace("clone_failing_after", "return_stall_notice_after"));
    let second = refresh(ws.path(), 2_000).unwrap();
    assert_eq!(second.cause, SupervisorCause::SettingsRefused { key: "return_stall_notice_after".into() });
    assert_eq!(second.since_wall, first.since_wall, "the same episode");
}

/// L5: a descendant that keeps standard error open after the binary ended
/// does not hold the check, and what was printed is still read.
#[test]
fn l5_a_descendant_holding_the_pipe_does_not_hold_the_check() {
    let ws = workspace(Some("#!/bin/sh\necho 'Error: loading nucleus.toml: unknown field `k`' >&2\nsleep 30 &\nexit 1\n"));
    let t = std::time::Instant::now();
    assert_eq!(run(ws.path()), Outcome::Cause(SupervisorCause::SettingsRefused { key: "k".into() }));
    assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
}

#[test]
fn fs_the_check_runs_again_only_when_the_settings_or_the_binary_change_and_keeps_its_episode() {
    let ws = workspace(None);
    let count = ws.path().join("count");
    let script = format!("#!/bin/sh\necho run >> {}\n{}", count.display(), REFUSING.trim_start_matches("#!/bin/sh\n"));
    set_supervisor(ws.path(), &script);
    let runs = || std::fs::read_to_string(&count).map(|t| t.lines().count()).unwrap_or(0);
    let p = refresh(ws.path(), 1000).unwrap();
    assert_eq!(p, SupervisorProblem { cause: SupervisorCause::SettingsRefused { key: "clone_failing_after".into() }, since_wall: 1000, install_refused_wall: None });
    assert_eq!(refresh(ws.path(), 2000), Some(p.clone()));
    assert_eq!(runs(), 1, "unchanged settings and binary: not run again");
    assert_eq!(current(ws.path()), Some(p.clone()));
    // The settings change but keep the key: run again, same episode.
    std::fs::write(ws.path().join("nucleus.toml"), "[swarm]\nclone_failing_after = \"3m\"\n").unwrap();
    assert_eq!(current(ws.path()), None, "a result is for the file it was taken for");
    assert_eq!(refresh(ws.path(), 3000), Some(p.clone()));
    assert_eq!(runs(), 2);
    // The key removed: the supervisor reads the file, the problem clears.
    set_supervisor(ws.path(), &format!("#!/bin/sh\necho run >> {}\nexit 0\n", count.display()));
    assert_eq!(refresh(ws.path(), 4000), None);
    assert_eq!(runs(), 3);
    assert_eq!(current(ws.path()), None);
    // A new refusal is a new episode.
    set_supervisor(ws.path(), REFUSING);
    assert_eq!(refresh(ws.path(), 5000).unwrap().since_wall, 5000);
    // A failure of another kind is not named before the job fails.
    set_supervisor(ws.path(), "#!/bin/sh\nexit 3\n");
    assert_eq!(refresh(ws.path(), 6000), None);
}

#[test]
fn fs_the_jobs_own_failure_line_is_the_start_failed_cause() {
    let ws = workspace(None);
    let log = ws.path().join(JOB_LOG);
    assert_eq!(job_failure(ws.path(), Duration::from_secs(60)), None);
    std::fs::write(&log, "generations-supervisor: the window supervisor /g/supervisor/nucleus did not start or ended at once with status 126\nError: generations-supervisor: the window supervisor did not start or ended at once with status 126; the jobs beat goes stale\ngenerations-supervisor: no supervisor runs, so no progress mark is written and the jobs beat goes stale\n").unwrap();
    assert_eq!(job_failure(ws.path(), Duration::from_secs(60)), Some(Some(126)));
    // Finding 5's one-line form.
    std::fs::write(&log, "generations-supervisor: the window supervisor /g/s did not start or ended at once with status 3; no supervisor runs, so no progress mark is written and the jobs beat goes stale\n").unwrap();
    assert_eq!(job_failure(ws.path(), Duration::from_secs(60)), Some(Some(3)));
    // The installed build wrote the beat after it: not a failure.
    std::fs::write(&log, "generations-supervisor: the window supervisor /g/s did not start or ended at once with status 1\ngenerations-supervisor: the window supervisor refuses nucleus.toml ...; no check window is open, so the installed build wrote the jobs beat\n").unwrap();
    assert_eq!(job_failure(ws.path(), Duration::from_secs(60)), None);
    // stale_cause: the check's cause first.
    set_supervisor(ws.path(), REFUSING);
    refresh(ws.path(), 10);
    assert!(matches!(stale_cause(ws.path(), Duration::from_secs(60), 20).unwrap().cause, SupervisorCause::SettingsRefused { .. }));
}

#[test]
fn fs_the_line_names_the_cause_and_the_two_ways_out() {
    let l = line("node-a", &SupervisorCause::SettingsRefused { key: "clone_failing_after".into() });
    assert!(l.contains("node-a's window supervisor") && l.contains("`clone_failing_after`"), "{l}");
    assert!(l.contains("Choices:") && l.contains("remove the key from nucleus.toml") && l.contains("nucleus generations supervisor-from-current"), "{l}");
    assert!(l.contains("not supervised until the supervisor is replaced"), "the consequence: {l}");
    assert!(!l.contains("until the next upgrade"), "no advice to leave the key: {l}");
    let l = line("node-a", &SupervisorCause::SettingsRefused { key: "bad key`".into() });
    assert!(!l.contains('`'), "a key that is not a key path is not named: {l}");
}
