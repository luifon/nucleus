//! Package S7: the journal of each sequence with a stop at every step, the
//! epoch bumped once, the history row once, the demotion's wait and its
//! limit, the role of the resident processes, the receiver's refusal, and
//! `[swarm]` off.

use super::*;
use crate::swarm::test_support::{self, Gate, PRIMARY};
use std::sync::Mutex;

/// Hooks that stop after a named step (once), and report `running` as the
/// work still running for its first `busy` looks.
struct Test {
    stop_after: Mutex<Option<&'static str>>,
    busy: Mutex<usize>,
    always_busy: bool,
}

impl Test {
    fn stop_at(step: &'static str) -> Test {
        Test { stop_after: Mutex::new(Some(step)), busy: Mutex::new(0), always_busy: false }
    }
    fn none() -> Test {
        Test { stop_after: Mutex::new(None), busy: Mutex::new(0), always_busy: false }
    }
}

impl Hooks for Test {
    fn after(&self, step: &str) -> Result<()> {
        let mut s = self.stop_after.lock().unwrap();
        if *s == Some(step) {
            *s = None;
            anyhow::bail!("stopped after {step} (a crash)");
        }
        Ok(())
    }
    fn running(&self, _: &Path) -> Vec<String> {
        let mut b = self.busy.lock().unwrap();
        if self.always_busy || *b > 0 {
            *b = b.saturating_sub(1);
            return vec!["reminders due (pid 4242)".into()];
        }
        Vec::new()
    }
    fn pause(&self) -> Duration {
        Duration::from_millis(10)
    }
    fn wait_limit(&self, _: Duration) -> Duration {
        Duration::from_millis(300)
    }
}

fn local(ws: &Path) -> Local {
    Local::load(ws).unwrap()
}

async fn history(ws: &Path) -> Vec<(i64, String)> {
    let pool = crate::swarm::store::open(ws).await.unwrap();
    let rows = sqlx::query_as("SELECT term, kind FROM switch_history ORDER BY at_wall").fetch_all(&pool).await.unwrap();
    pool.close().await;
    rows
}

async fn limited<F: std::future::Future<Output = ()>>(f: F) {
    tokio::time::timeout(Duration::from_secs(60), f).await.expect("test timed out");
}

/// A promotion stopped after each step (and between the epoch's record and
/// its bump) is completed by the next run; the epoch rises by exactly one,
/// one history row, the receiver stopped.
#[tokio::test]
async fn a_promotion_stopped_at_every_step_completes_once() {
    limited(async {
        let mut stops: Vec<&'static str> = PROMOTE_STEPS.to_vec();
        stops.extend(["epoch-recorded", "epoch-bumped"]);
        for stop in stops {
            let d = test_support::ws(PRIMARY);
            let ws = d.path();
            let before = crate::authz_epoch::current(ws).unwrap();
            let l = local(ws);
            assert!(run(ws, &l, &Test::stop_at(stop)).await.is_err(), "{stop}: stopped");
            let j = run(ws, &l, &Test::none()).await.unwrap().expect("completed");
            assert!(j.finished && j.kind == Kind::Promote, "{stop}");
            assert_eq!(j.done, PROMOTE_STEPS.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "{stop}");
            assert_eq!(crate::authz_epoch::current(ws).unwrap(), before + 1, "{stop}: the epoch rises once");
            assert_eq!(history(ws).await, vec![(1, "promote".to_string())], "{stop}: one row");
            assert!(receiver_stopped(ws), "{stop}");
            // Nothing more runs on the same answer.
            assert!(run(ws, &l, &Test::none()).await.unwrap().is_none());
            assert_eq!(crate::authz_epoch::current(ws).unwrap(), before + 1);
        }
    })
    .await;
}

/// A demotion stopped after each step is completed by the next run: it
/// waits for the running work (within its limit), starts the receiver
/// again, and writes one history row.
#[tokio::test]
async fn a_demotion_stopped_at_every_step_completes_once() {
    limited(async {
        for stop in DEMOTE_STEPS {
            let d = test_support::ws(PRIMARY);
            let ws = d.path();
            run(ws, &local(ws), &Test::none()).await.unwrap();
            test_support::set_gate(ws, Gate::NotPrimary, "");
            let l = local(ws);
            let h = Test::stop_at(stop);
            *h.busy.lock().unwrap() = 3;
            assert!(run(ws, &l, &h).await.is_err(), "{stop}");
            let j = run(ws, &l, &Test::none()).await.unwrap().expect("completed");
            assert!(j.finished && j.kind == Kind::Demote, "{stop}");
            assert_eq!(j.done, DEMOTE_STEPS.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "{stop}");
            assert!(!receiver_stopped(ws), "{stop}: the receiver starts again");
            assert_eq!(history(ws).await, vec![(1, "promote".to_string()), (1, "demote".to_string())], "{stop}");
            assert!(run(ws, &l, &Test::none()).await.unwrap().is_none());
        }
    })
    .await;
}

/// The demotion waits for running ticks and task workers, at most its
/// limit, and records what still ran.
#[tokio::test]
async fn the_demotions_wait_ends_at_its_limit() {
    limited(async {
        let d = test_support::ws(PRIMARY);
        let ws = d.path();
        run(ws, &local(ws), &Test::none()).await.unwrap();
        test_support::set_gate(ws, Gate::NotPrimary, "");
        let h = Test { always_busy: true, ..Test::none() };
        let started = std::time::Instant::now();
        let j = run(ws, &local(ws), &h).await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(j.wait.as_deref().unwrap().contains("still running at the limit: reminders due"), "{:?}", j.wait);
        // Work that ends within the limit is waited for.
        let d = test_support::ws(PRIMARY);
        let ws = d.path();
        run(ws, &local(ws), &Test::none()).await.unwrap();
        test_support::set_gate(ws, Gate::NotPrimary, "");
        let h = Test::none();
        *h.busy.lock().unwrap() = 2;
        let j = run(ws, &local(ws), &h).await.unwrap().unwrap();
        assert_eq!(j.wait.as_deref(), Some("nothing left running"));
    })
    .await;
}

/// A node that never switched starts no demotion; `[swarm]` off runs
/// nothing and writes nothing.
#[tokio::test]
async fn off_or_a_first_worker_answer_runs_nothing() {
    limited(async {
        let d = test_support::ws(Gate::NotPrimary);
        assert!(run(d.path(), &local(d.path()), &Test::none()).await.unwrap().is_none());
        assert!(journal(d.path()).unwrap().is_none());
        let d = test_support::ws(Gate::Off);
        assert!(run(d.path(), &local(d.path()), &Test::none()).await.unwrap().is_none());
        assert!(journal(d.path()).unwrap().is_none());
        assert_eq!(role_now(d.path()), NodeRole::Off);
    })
    .await;
}

/// The resident processes' role: primary while the node holds a permit,
/// a worker naming the primary otherwise; the receiver refuses while
/// stopped.
#[tokio::test]
async fn the_role_follows_the_stored_answer_and_the_receiver_refuses_while_stopped() {
    limited(async {
        let d = test_support::ws(PRIMARY);
        let ws = d.path();
        assert_eq!(role_now(ws), NodeRole::Primary { term: 1 });
        assert!(role_now(ws).acts());
        run(ws, &local(ws), &Test::none()).await.unwrap();
        let r = crate::swarm::receive::check(ws, &local(ws), &swarm_proto::clock::SystemClock, "tasks.db", "node-b", 1);
        assert_eq!(r.unwrap_err(), crate::swarm::receive::Refusal::Stopped);
        test_support::set_gate(ws, Gate::NotPrimary, "");
        assert_eq!(role_now(ws), NodeRole::Worker { primary: Some("node-b".into()) });
        assert!(!role_now(ws).acts());
        let w = RoleWatch::new(ws);
        assert_eq!(w.every(), Duration::from_secs(2));
        assert!(!w.role().acts());
    })
    .await;
}

/// The promotion's steps that change what the node may do take the role
/// lock (they wait while another holder, such as the receiver's final step,
/// has it); the demotion's wait for running work holds no lock.
#[tokio::test(flavor = "multi_thread")]
async fn the_steps_take_the_role_lock_and_the_wait_holds_none() {
    limited(async {
        let d = test_support::ws(PRIMARY);
        let ws = d.path().to_path_buf();
        let w2 = ws.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _l = crate::swarm::state::role_lock(&w2).unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(400));
        });
        rx.recv().unwrap();
        let started = std::time::Instant::now();
        run(&ws, &local(&ws), &Test::none()).await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(350), "the first step waited for the lock");
        holder.join().unwrap();
        // During the demotion's wait another process takes the lock at once.
        test_support::set_gate(&ws, Gate::NotPrimary, "");
        let w3 = ws.clone();
        let taken = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let t = std::time::Instant::now();
            let _l = crate::swarm::state::role_lock(&w3).unwrap();
            t.elapsed()
        });
        let h = Test { always_busy: true, ..Test::none() };
        run(&ws, &local(&ws), &h).await.unwrap();
        assert!(taken.join().unwrap() < Duration::from_millis(100), "the wait holds no lock");
    })
    .await;
}

// Keep one decider key for the lifetime of a process: the production
// database admission intentionally caches settings until the next start.
fn signed_role(ws:&Path,key:&swarm_proto::keys::SigningKey,primary:bool) {
    let mut stored=role::load(ws).unwrap().unwrap();
    let mut answer:swarm_proto::wire::Answer=serde_json::from_str(&stored.answer.body).unwrap();
    let old=local(ws).cfg.decider_key;
    let path=ws.join("nucleus.toml");
    std::fs::write(&path,std::fs::read_to_string(&path).unwrap().replace(&old,&key.public_key_b64())).unwrap();
    answer.primary=Some(if primary{"node-a"}else{"node-b"}.into());answer.term+=1;answer.seq+=1;
    stored.highest_term=answer.term;stored.named_term=primary.then_some(answer.term);
    stored.answer=swarm_proto::wire::seal(key,&answer);role::store(ws,&stored).unwrap();
}

#[tokio::test]
async fn every_partial_switch_is_abandoned_when_its_role_changes() {
    limited(async {
        for stop in PROMOTE_STEPS.iter().copied().chain(["epoch-recorded", "epoch-bumped"]) {
            let d=test_support::ws(PRIMARY);let ws=d.path();
            let key=swarm_proto::keys::SigningKey::from_pkcs8(&swarm_proto::keys::SigningKey::generate().unwrap()).unwrap();signed_role(ws,&key,true);
            assert!(run(ws,&local(ws),&Test::stop_at(stop)).await.is_err());
            let epoch=crate::authz_epoch::current(ws).unwrap();
            signed_role(ws,&key,false);
            let j=run(ws,&local(ws),&Test::none()).await.unwrap().unwrap();
            assert_eq!(j.kind,Kind::Demote,"{stop}");
            assert_eq!(crate::authz_epoch::current(ws).unwrap(),epoch,"{stop}: no old promotion's epoch step resumes");
            assert!(!receiver_stopped(ws),"{stop}: the actual worker can receive");
        }
        for stop in DEMOTE_STEPS {
            let d=test_support::ws(PRIMARY);let ws=d.path();
            let key=swarm_proto::keys::SigningKey::from_pkcs8(&swarm_proto::keys::SigningKey::generate().unwrap()).unwrap();signed_role(ws,&key,true);
            run(ws,&local(ws),&Test::none()).await.unwrap();
            signed_role(ws,&key,false);
            assert!(run(ws,&local(ws),&Test::stop_at(stop)).await.is_err());
            signed_role(ws,&key,true);
            let j=run(ws,&local(ws),&Test::none()).await.unwrap().unwrap();
            assert_eq!(j.kind,Kind::Promote,"{stop}");assert!(receiver_stopped(ws));
        }
    }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_switch_runners_cannot_replay_one_epoch_intent() {
    struct Pause {
        ready: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        resume: Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl Hooks for Pause {
        fn after(&self, step: &str) -> Result<()> {
            if step == "base-copied" {
                self.ready.lock().unwrap().take().unwrap().send(()).unwrap();
                self.resume.lock().unwrap().recv_timeout(Duration::from_secs(15))?;
            }
            Ok(())
        }
    }

    limited(async {
        let dir = test_support::ws(PRIMARY);
        let ws = dir.path().to_path_buf();
        let before = crate::authz_epoch::current(&ws).unwrap();
        let (ready, started) = tokio::sync::oneshot::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        let first_ws = ws.clone();
        let first = tokio::spawn(async move {
            let hooks = Pause { ready: Mutex::new(Some(ready)), resume: Mutex::new(wait) };
            run(&first_ws, &local(&first_ws), &hooks).await
        });
        started.await.unwrap();
        let second = run(&ws, &local(&ws), &Test::none()).await;
        resume.send(()).unwrap();
        first.await.unwrap().unwrap();
        assert!(second.unwrap().is_none(), "only the runner holding the sequence lock ran");
        assert_eq!(crate::authz_epoch::current(&ws).unwrap(), before + 1);
        assert_eq!(history(&ws).await, vec![(1, "promote".to_string())]);
    }).await;
}


#[test]
fn the_role_guard_is_not_send() {
    trait AmbiguousIfSend<A> { fn check() {} }
    impl<T: ?Sized> AmbiguousIfSend<()> for T {}
    impl<T: ?Sized + Send> AmbiguousIfSend<u8> for T {}
    let _ = <super::super::state::RoleLock as AmbiguousIfSend<_>>::check;
}

#[tokio::test]
async fn a_role_change_after_epoch_intent_prevents_the_bump() {
    struct Change { root: std::path::PathBuf }
    impl Hooks for Change {
        fn after(&self, step: &str) -> Result<()> {
            if step == "epoch-recorded" {
                std::fs::remove_file(self.root.join(crate::swarm::ANSWER_FILE))?;
            }
            Ok(())
        }
    }
    let ws = test_support::ws(PRIMARY);
    let l = local(ws.path());
    let epoch = crate::authz_epoch::current(ws.path()).unwrap();
    let hook = Change { root: ws.path().to_path_buf() };
    assert!(run(ws.path(), &l, &hook).await.is_err());
    assert_eq!(crate::authz_epoch::current(ws.path()).unwrap(), epoch);
}

#[tokio::test]
async fn a_superseded_demotion_checks_the_role_before_waiting_again() {
    struct LoseAuthority(std::sync::atomic::AtomicUsize);
    impl Hooks for LoseAuthority {
        fn running(&self, ws: &Path) -> Vec<String> {
            if self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                std::fs::remove_file(ws.join(crate::swarm::ANSWER_FILE)).unwrap();
            }
            vec!["fixture work".into()]
        }
        fn pause(&self) -> Duration {
            panic!("a superseded demotion must not sleep again")
        }
        fn wait_limit(&self, _: Duration) -> Duration {
            Duration::from_millis(100)
        }
    }
    let ws = test_support::ws(PRIMARY);
    run(ws.path(), &local(ws.path()), &Test::none()).await.unwrap().unwrap();
    test_support::set_gate(ws.path(), Gate::NotPrimary, "");
    let local = local(ws.path());
    let hook = LoseAuthority(std::sync::atomic::AtomicUsize::new(0));
    assert!(run(ws.path(), &local, &hook).await.is_err());
    assert_eq!(hook.0.load(std::sync::atomic::Ordering::Relaxed), 1);
}

/// Review H1: a clone install and then a promotion leave tasks.db, and the
/// `-wal` and `-shm` a writer makes after them, readable by the signer's
/// group (mode 0640, the group of `memory/`); every other database 0600.
/// Before the fix the installed replica kept its staging file's 0600, and
/// the promotion's conversion made 0600 log files.
#[tokio::test]
async fn h1_a_clone_install_and_a_promotion_keep_the_ledger_readable_by_the_signers_group() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    struct Copy(std::path::PathBuf);
    #[async_trait::async_trait]
    impl crate::swarm::receive::ReplicaSide for Copy {
        async fn run(&self, _db: &str, staging: &Path, _limit: Duration) -> Result<()> {
            std::fs::write(staging, std::fs::read(&self.0)?)?;
            Ok(())
        }
    }
    limited(async {
        let d = test_support::ws(Gate::NotPrimary);
        let ws = d.path();
        let memory = ws.join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        // `memory/` carries the signer's group (the script's chgrp; in a
        // test its own group stands in, see `memory_files`).
        crate::memory_files::declare_signer_group_for_tests(&memory);
        let g = std::fs::metadata(&memory).unwrap().gid();
        let readable = |f: &str| {
            let m = std::fs::metadata(memory.join(f)).unwrap_or_else(|e| panic!("{f}: {e}"));
            (m.mode() & 0o777, m.gid())
        };
        // The primary's candidate.
        let source = ws.join("origin.db");
        {
            let c = rusqlite::Connection::open(&source).unwrap();
            c.execute_batch("CREATE TABLE tasks (id TEXT); INSERT INTO tasks VALUES ('a');").unwrap();
        }
        let sha = crate::swarm::receive::content_sha256(&source).unwrap();
        let l = local(ws);
        let inc = crate::swarm::receive::Incoming { db: "tasks.db", sender: "node-b", term: 1, sha256: &sha, limit: Duration::from_secs(20), into_compare: false };
        crate::swarm::receive::receive(ws, &l, &swarm_proto::clock::SystemClock, &inc, &Copy(source.clone()), &crate::swarm::state::NoStop).await.expect("the clone installs");
        assert_eq!(readable("tasks.db"), (0o640, g), "the installed replica");
        // A database the signer does not read, installed the same way: 0600.
        let inc = crate::swarm::receive::Incoming { db: "work.db", ..inc };
        crate::swarm::receive::receive(ws, &l, &swarm_proto::clock::SystemClock, &inc, &Copy(source), &crate::swarm::state::NoStop).await.expect("the clone installs");
        assert_eq!(readable("work.db").0, 0o600);
        // The node is promoted: the promotion converts tasks.db to WAL.
        std::fs::set_permissions(memory.join("tasks.db"), std::fs::Permissions::from_mode(0o600)).unwrap();
        test_support::set_gate(ws, PRIMARY, "");
        let j = run(ws, &local(ws), &Test::none()).await.unwrap().expect("promoted");
        assert!(j.finished && j.kind == Kind::Promote);
        assert!(crate::swarm::state::in_wal_mode(&memory.join("tasks.db")), "the promotion converted it");
        assert_eq!(readable("tasks.db"), (0o640, g), "after the promotion");
        // A writer opens it: the log files it makes carry the mode.
        let w = rusqlite::Connection::open(memory.join("tasks.db")).unwrap();
        w.execute_batch("INSERT INTO tasks VALUES ('b');").unwrap();
        for f in ["tasks.db-wal", "tasks.db-shm"] {
            assert_eq!(readable(f), (0o640, g), "{f}");
        }
        drop(w);
    })
    .await;
}
