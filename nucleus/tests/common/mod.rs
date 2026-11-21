//! The swarm's binary tests run in test instances (ADR-049 fix round of
//! S10, H7: no build feature turns the interlock off; a workspace that is
//! not a test instance refuses `[swarm] enabled = true`).

use std::path::Path;

/// The prefix of the tests' instances (machine-wide names: tmux, broker).
pub const PREFIX: &str = "swarmtest";

/// `toml` (the example's text) as a test instance's settings in `ws`: the
/// vault inside the workspace and `[instance] test = true`; the `.env` names
/// the instance's prefix and its tier-2 folder inside the workspace.
pub fn test_instance(ws: &Path, toml: &str) -> String {
    let vault = ws.join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::create_dir_all(ws.join("memory/tier2")).unwrap();
    std::fs::write(
        ws.join(".env"),
        // The instance's own (test) decider; these tests store their answers
        // directly and never reach it.
        format!("NUCLEUS_LAUNCHD_PREFIX={PREFIX}\nNUCLEUS_TIER2_DIR={}\nNUCLEUS_DECIDER_URL=http://127.0.0.1:9\n", ws.join("memory/tier2").display()),
    )
    .unwrap();
    let out = toml.replacen("vault_path = \"~/Documents/Obsidian\"", &format!("vault_path = \"{}\"", vault.display()), 1);
    assert!(out.contains(&vault.display().to_string()), "the example's vault_path moved");
    format!("{out}\n[instance]\ntest = true\n")
}
