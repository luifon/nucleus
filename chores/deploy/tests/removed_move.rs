use std::path::{Path, PathBuf};
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files(&path));
        } else {
            out.push(path);
        }
    }
    out
}
#[test]
fn the_old_manual_move_is_gone_from_the_code() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for name in [
        "chores/deploy/src/moving.rs",
        "chores/deploy/src/holders.rs",
        "chores/deploy/src/services.rs",
        "chores/deploy/tests/move_it.rs",
        "core/src/restore_gate_node_jobs.rs",
        "tools/deploy/control-state.sh",
    ] {
        assert!(!root.join(name).exists(), "removed module returned: {name}");
    }
    let banned = [
        "NUCLEUS_MACHINE_ROLE",
        "NODE_JOB_COMMANDS",
        "NODE_TOOL_COMMANDS",
        "NODE_DBS",
        "MOVED_OUT_DIR",
        "alert_channels_here",
        "acquire_exclusive_for_move",
        "restore_gate_node_jobs.rs",
        "control-state.sh",
        "deploy move",
        "nucleus-roles:",
    ];
    for file in nucleus_core::source_scan::workspace_sources(&root) {
        let text = nucleus_core::source_scan::production(&std::fs::read_to_string(&file).unwrap())
            .unwrap();
        for old in banned {
            assert!(!text.contains(old), "{} still names {old}", file.display());
        }
    }
    let mut scripts = vec![
        root.join("tools/restart-bots.sh"),
        root.join("tools/jobs.toml"),
        root.join("messaging/whatsapp/src/restore_gate.ts"),
    ];
    for dir in [
        "tools/deploy",
        "tools/launchd",
        "tools/systemd",
        "tools/caddy",
    ] {
        scripts.extend(
            files(&root.join(dir))
                .into_iter()
                .filter(|p| p.extension().is_some_and(|x| x == "sh" || x == "example")),
        );
    }
    for file in scripts {
        let text = std::fs::read_to_string(&file).unwrap();
        for old in banned {
            assert!(!text.contains(old), "{} still names {old}", file.display());
        }
    }
    let gate = std::fs::read_to_string(root.join("core/src/restore_gate.rs")).unwrap();
    for old in ["pub const FENCE_PATH:", "pub const ELSEWHERE_PATH:", "pub struct Fence", "pub struct Elsewhere", "pub fn fence(", "pub fn fence_path(", "pub fn set_fence(", "pub fn clear_fence(", "pub fn elsewhere(", "pub fn elsewhere_path(", "pub fn set_elsewhere(", "pub fn clear_elsewhere(", "pub fn runs_on_a_node(", "pub fn opens_on_a_node("] {
        assert!(!gate.contains(old), "restore gate recovered removed API {old}");
    }
    let units = std::fs::read_to_string(root.join("chores/deploy/src/units.rs")).unwrap();
    for old in ["pub roles:", "pub gate:", "node_job_commands", "node_jobs_rs", "roles_of("] {
        assert!(!units.contains(old), "job manifest recovered removed API {old}");
    }
    let cli = std::fs::read_to_string(root.join("chores/deploy/src/lib.rs")).unwrap();
    for old in ["MoveCmd", "HandOverCmd", "run_move(", "LIVE_STANDBY_EXIT", "LIVE_UNKNOWN_EXIT"] {
        assert!(!cli.contains(old), "CLI recovered removed API {old}");
    }
    let manifest = std::fs::read_to_string(root.join("tools/jobs.toml")).unwrap();
    assert!(!manifest.contains("\nroles ="));
    assert!(!manifest.contains("\ngate ="));
}
