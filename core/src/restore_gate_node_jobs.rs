// GENERATED from tools/jobs.toml by `nucleus deploy units write`; do not edit.

/// The restore-gate command of every job whose roles include `node` in
/// `tools/jobs.toml`: each runs on a retired machine (ADR-047 review r4 M3).
pub const NODE_JOB_COMMANDS: &[&str] = &["backup", "generations", "machine-upkeep", "node", "skill-learner-machine", "swarm", "vault-sync"];
