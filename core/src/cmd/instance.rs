//! `nucleus instance check` — the outward actions of this instance and
//! their state (ADR-049 §6 step 2, `crate::instance`).
//!
//! Prints every outward action as off, file or ON, and the path rules of a
//! test instance. Exits 1 in a test instance when an action is ON or a path
//! is refused; outside a test instance it only prints. Run it from the
//! workspace root (where `nucleus.toml` and `.env` are).

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "instance", about = "This instance's outward actions and the test-instance check (ADR-049)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print every outward action with its state; exit 1 in a test instance
    /// when one is ON or a path rule is refused.
    Check,
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    match cli.cmd {
        Cmd::Check => {
            let report = crate::instance::check()?;
            print!("{}", report.render());
            if !report.passes() {
                std::process::exit(1);
            }
            Ok(())
        }
    }
}
