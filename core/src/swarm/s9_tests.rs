//! S9's two-direction takeover, with the real test decider, a fault proxy
//! per node, the S3 signed-answer format and the TypeScript file device.
use super::{
    report::{Http, Transport},
    role,
};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use swarm_proto::{
    clock::{Clock, FakeClock},
    keys::SigningKey,
    wire::{self, InstanceKind},
};

fn key() -> SigningKey {
    SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap()
}
fn node(root: &Path, name: &str, decider: &SigningKey) -> PathBuf {
    let ws = root.join(name);
    std::fs::create_dir_all(ws.join("memory/swarm")).unwrap();
    std::fs::write(ws.join("nucleus.toml"),format!("[swarm]\nenabled=true\ndecider_key=\"{}\"\ninternet_probe=\"127.0.0.1:9\"\nsend_margin=\"1s\"\nact_max=\"2s\"\nreport_every=\"1s\"\nrequest_timeout=\"1s\"\nrole_watch_every=\"1s\"\nwhatsapp_keepalive_every=\"4s\"\nwhatsapp_keepalive_for=\"1s\"\noutage_path=false\n[nodes]\nname=\"{name}\"\n[instance]\ntest=true\n",decider.public_key_b64())).unwrap();
    assert_eq!(role::Local::load(&ws).unwrap().instance, InstanceKind::Test);
    ws
}
async fn report(
    ws: &Path,
    name: &str,
    key: &SigningKey,
    decider: &SigningKey,
    clock: &FakeClock,
    http: &Http,
    seq: &mut u64,
) -> Result<role::StoredAnswer, String> {
    *seq += 1;
    let report = wire::Report {
        operator: Default::default(),
            node: name.into(),
        instance_kind: InstanceKind::Test,
        seq: *seq,
        sent_at_wall: clock.wall_ms(),
        self_check: wire::SelfCheck {
            internet: wire::Check::Ok,
            disk: wire::Check::Ok,
            jobs: wire::Check::Ok,
            ticks: wire::Check::Ok,
            whatsapp: wire::Check::Ok,
        },
        state: wire::NodeState {
            working: true,
            may_be_primary: true,
            why: vec![],
            copy: None,
        },
        term_seen: role::load(ws)
            .ok()
            .flatten()
            .map(|s| s.highest_term)
            .unwrap_or(0),
        list_version: None,
        clone: Default::default(),
        want_validity_ms: None,
        reconciling: None,
        broker_nonce: None,
    };
    let sent = clock.now().as_millis() as u64;
    let signed = http.send(&wire::seal(key, &report)).await?;
    let answer: wire::Answer =
        wire::open(&decider.public_key_b64(), InstanceKind::Test, &signed).unwrap();
    let stored = role::StoredAnswer {
        format: role::ANSWER_FORMAT,
        answer: signed,
        sent_at_boot_ms: sent,
        boot_id: clock.boot_id().unwrap(),
        sent_at_wall: clock.wall_ms(),
        received_at_wall: clock.wall_ms(),
        highest_term: answer.term,
        named_since_boot_ms: (answer.primary.as_deref() == Some(name)).then_some(sent),
        named_term: (answer.primary.as_deref() == Some(name)).then_some(answer.term),
    };
    role::store(ws, &stored).unwrap();
    Ok(stored)
}
fn frame(
    root: &Path,
    nodes: &[PathBuf; 2],
    clock: &FakeClock,
    name: &str,
    primary: &str,
    elapsed: u64,
    clone: Option<[usize; 2]>,
) -> Value {
    let answers = nodes
        .iter()
        .map(|ws| serde_json::to_value(role::load(ws).unwrap().unwrap()).unwrap())
        .collect::<Vec<_>>();
    json!({"name":name,"primary":primary,"at_ms":elapsed,"now_ms":clock.now().as_millis() as u64,"wall_ms":clock.wall_ms(),"boot_id":clock.boot_id(),"answers":answers,"clone":clone,"root":root})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fake_devices_follow_both_takeovers_through_the_test_decider_and_fault_proxies() {
    tokio::time::timeout(Duration::from_secs(90),async {
        let root=tempfile::tempdir().unwrap();let dk_der=SigningKey::generate().unwrap();let dk=SigningKey::from_pkcs8(&dk_der).unwrap();let ka=key();let kb=key();
        let paths=[node(root.path(),"node-a",&dk),node(root.path(),"node-b",&dk)];
        let clock=FakeClock::new(Duration::from_secs(1000),200_000_000);
        let cfg=nucleus_decider::config::Config::parse(&format!("instance=\"test\"\nlisten=\"127.0.0.1:0\"\nstate_file=\"{}\"\nkey_file=\"{}\"\norder=[\"node-a\",\"node-b\"]\nvalidity=\"6s\"\ngrace=\"1s\"\ntakeover_after=\"8s\"\n[[node]]\nname=\"node-a\"\npublic_key=\"{}\"\n[[node]]\nname=\"node-b\"\npublic_key=\"{}\"\n",root.path().join("decider.json").display(),root.path().join("decider.key").display(),ka.public_key_b64(),kb.public_key_b64())).unwrap();
        nucleus_decider::state::init(&cfg.state_file,&cfg.list,0,0).unwrap();
        let decider=Arc::new(nucleus_decider::server::Decider::new(cfg,SigningKey::from_pkcs8(&dk_der).unwrap(),Arc::new(clock.clone())));
        clock.advance(nucleus_decider::rule::MAX_VALIDITY+Duration::from_secs(3));
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();let address=listener.local_addr().unwrap();
        let server=tokio::spawn(async move{axum::serve(listener,nucleus_decider::server::router(decider)).await.unwrap()});
        let controls=[root.path().join("proxy-a"),root.path().join("proxy-b")];
        for control in &controls {std::fs::create_dir_all(control).unwrap();}
        let pa=swarm_fault_proxy::start("127.0.0.1:0".parse().unwrap(),address,&controls[0],&swarm_fault_proxy::Allowed::TestInstance(paths[0].clone())).await.unwrap();
        let pb=swarm_fault_proxy::start("127.0.0.1:0".parse().unwrap(),address,&controls[1],&swarm_fault_proxy::Allowed::TestInstance(paths[1].clone())).await.unwrap();
        let ha=Http::new(&format!("http://{}",pa.addr),Duration::from_secs(1)).unwrap();
        let hb=Http::new(&format!("http://{}",pb.addr),Duration::from_secs(1)).unwrap();
        let(mut sa,mut sb)=(0,0);
        report(&paths[0],"node-a",&ka,&dk,&clock,&ha,&mut sa).await.unwrap();report(&paths[1],"node-b",&kb,&dk,&clock,&hb,&mut sb).await.unwrap();
        let initial_wall=clock.wall_ms();let mut frames=vec![frame(root.path(),&paths,&clock,"a-primary","node-a",0,Some([0,1]))];
        clock.advance(Duration::from_secs(1));
        report(&paths[0],"node-a",&ka,&dk,&clock,&ha,&mut sa).await.unwrap();report(&paths[1],"node-b",&kb,&dk,&clock,&hb,&mut sb).await.unwrap();
        frames.push(frame(root.path(),&paths,&clock,"a-uncloned","node-a",1000,None));
        let mode=swarm_fault_proxy::set_mode;
        mode(&controls[0],swarm_fault_proxy::Mode::Drop).unwrap();tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(report(&paths[0],"node-a",&ka,&dk,&clock,&ha,&mut sa).await.is_err());
        clock.advance(Duration::from_secs(9));report(&paths[1],"node-b",&kb,&dk,&clock,&hb,&mut sb).await.unwrap();
        frames.push(frame(root.path(),&paths,&clock,"b-takeover","node-b",10000,None));
        mode(&controls[0],swarm_fault_proxy::Mode::Pass).unwrap();tokio::time::sleep(Duration::from_millis(40)).await;
        clock.advance(Duration::from_secs(1));report(&paths[0],"node-a",&ka,&dk,&clock,&ha,&mut sa).await.unwrap();
        frames.push(frame(root.path(),&paths,&clock,"a-worker-weekly","node-b",11000,Some([1,0])));
        mode(&controls[1],swarm_fault_proxy::Mode::Drop).unwrap();tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(report(&paths[1],"node-b",&kb,&dk,&clock,&hb,&mut sb).await.is_err());
        clock.advance(Duration::from_secs(10));report(&paths[0],"node-a",&ka,&dk,&clock,&ha,&mut sa).await.unwrap();
        frames.push(frame(root.path(),&paths,&clock,"a-takeover","node-a",21000,None));
        let scenario=root.path().join("scenario.json");std::fs::write(&scenario,serde_json::to_vec(&json!({"format":1,"nodes":paths,"frames":frames,"initial_wall_ms":initial_wall})).unwrap()).unwrap();
        let package=Path::new(env!("CARGO_MANIFEST_DIR")).join("../messaging/whatsapp");
        let loader=package.join("node_modules/tsx/dist/loader.mjs");assert!(loader.is_file(),"install the bot's worktree-local test dependencies first");
        let output=tokio::time::timeout(Duration::from_secs(45),tokio::process::Command::new("node").arg("--import").arg(loader).arg("--test").arg(package.join("src/swarm_role_scenario.test.ts")).env("NUCLEUS_S9_SCENARIO",&scenario).env("TMPDIR",root.path()).kill_on_drop(true).output()).await.unwrap().unwrap();
        assert!(output.status.success(),"fake-device scenario failed:\n{}\n{}",String::from_utf8_lossy(&output.stdout),String::from_utf8_lossy(&output.stderr));
        let result:Value=serde_json::from_slice(&std::fs::read(root.path().join("result.json")).unwrap()).unwrap();
        assert_eq!(result["reply_lines"],7);assert_eq!(result["accepted_uncloned_duplicates"],1);assert_eq!(result["stale_records"],2);assert_eq!(result["weekly_application_calls"],0);
        eprintln!("{}",String::from_utf8_lossy(&output.stdout));server.abort();drop((pa,pb));
    }).await.expect("S9 decider/proxy/transport time limit");
}
