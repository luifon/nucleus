//! `needs-me`: the operator's list on the machine that holds the ledger
//! (ADR-051, "One list on the homelab"). It uses only the attention module
//! of `nucleus-core` and needs no Nucleus workspace: the database path comes
//! from `--db`, `NEEDS_ME_DB` or `needs-me.toml` next to the program.

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("NEEDS_ME_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    nucleus_core::cmd::attention::run_standalone(std::env::args_os().collect()).await
}
