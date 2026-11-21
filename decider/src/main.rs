//! `nucleus-decider`: the decider's commands.
//!
//! ```text
//! nucleus-decider serve  --config <file>
//! nucleus-decider init   --config <file> [--term-floor <n>]
//! nucleus-decider keygen --config <file>
//! nucleus-decider pubkey --config <file>
//! nucleus-decider check  --config <file>
//! ```

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use nucleus_decider::config::Config;
use nucleus_decider::server::{router, Decider};
use nucleus_decider::state;
use swarm_proto::clock::SystemClock;
use swarm_proto::keys::SigningKey;

const USAGE: &str = "usage: nucleus-decider <serve|init|keygen|pubkey|check> --config <file> [--term-floor <n>]";

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nucleus-decider: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<String>) -> Result<(), String> {
    let mut it = args.into_iter();
    let cmd = it.next().ok_or(USAGE)?;
    let (mut config, mut floor) = (None::<PathBuf>, 0u64);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--config" => config = Some(it.next().ok_or(USAGE)?.into()),
            "--term-floor" => floor = it.next().ok_or(USAGE)?.parse().map_err(|_| "--term-floor takes a number")?,
            _ => return Err(USAGE.into()),
        }
    }
    let cfg = Config::load(&config.ok_or(USAGE)?)?;
    match cmd.as_str() {
        "check" => {
            println!("instance {}; {} nodes; list version {}", cfg.instance.label(), cfg.list.len(), swarm_proto::wire::list_version(&cfg.list));
            Ok(())
        }
        "keygen" => {
            let public = SigningKey::create_file(&cfg.key_file)?;
            println!("{public}");
            Ok(())
        }
        "pubkey" => {
            println!("{}", SigningKey::load(&cfg.key_file)?.public_key_b64());
            Ok(())
        }
        "init" => {
            state::init(&cfg.state_file, &cfg.list, floor, swarm_proto::clock::wall_ms())?;
            println!("state file written: term {floor}, no primary");
            Ok(())
        }
        "serve" => serve(cfg),
        _ => Err(USAGE.into()),
    }
}

fn serve(cfg: Config) -> Result<(), String> {
    let key = SigningKey::load(&cfg.key_file)?;
    let listen = cfg.listen;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let decider = Arc::new(Decider::new(cfg, key, Arc::new(SystemClock)));
        let push_decider=decider.clone();
        tokio::spawn(async move {loop {
            if let Err(word)=nucleus_decider::push::tick(&push_decider).await {eprintln!("decider: {word}")}
            tokio::time::sleep(push_decider.config().push_every).await;
        }});
        let listener = tokio::net::TcpListener::bind(listen).await.map_err(|e| format!("listening on {listen}: {e}"))?;
        eprintln!("decider: listening on {listen}");
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).map_err(|e| e.to_string())?;
        axum::serve(listener, router(decider))
            .with_graceful_shutdown(async move {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            })
            .await
            .map_err(|e| e.to_string())
    })
}
