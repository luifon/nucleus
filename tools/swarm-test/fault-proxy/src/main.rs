//! `fault-proxy --listen 127.0.0.1:<port> --upstream <addr>:<port>
//! --control <folder> (--workspace <test instance root> | --unit-test)`
//!
//! See the library's documentation for the modes and the control file.

use std::net::SocketAddr;
use std::path::PathBuf;

use swarm_fault_proxy::{start, Allowed};

const USAGE: &str = "usage: fault-proxy --listen 127.0.0.1:<port> --upstream <addr>:<port> --control <folder> (--workspace <test instance root> | --unit-test)";

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("fault-proxy: {e}");
        std::process::exit(2);
    }
}

async fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let (mut listen, mut upstream, mut control, mut workspace, mut unit) = (None, None, None, None, false);
    while let Some(a) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{a} needs a value; {USAGE}"));
        match a.as_str() {
            "--listen" => listen = Some(value()?.parse::<SocketAddr>().map_err(|e| format!("--listen: {e}"))?),
            "--upstream" => upstream = Some(value()?.parse::<SocketAddr>().map_err(|e| format!("--upstream: {e}"))?),
            "--control" => control = Some(PathBuf::from(value()?)),
            "--workspace" => workspace = Some(PathBuf::from(value()?)),
            "--unit-test" => unit = true,
            _ => return Err(format!("unknown argument {a}; {USAGE}")),
        }
    }
    let allowed = match (workspace, unit) {
        (Some(w), false) => Allowed::TestInstance(w),
        (None, true) => Allowed::UnitTest,
        _ => return Err(format!("give exactly one of --workspace and --unit-test; {USAGE}")),
    };
    let (Some(listen), Some(upstream), Some(control)) = (listen, upstream, control) else { return Err(USAGE.into()) };
    let p = start(listen, upstream, &control, &allowed).await?;
    eprintln!("fault-proxy: {} -> {upstream}, control {}", p.addr, control.display());
    std::future::pending::<()>().await;
    Ok(())
}
