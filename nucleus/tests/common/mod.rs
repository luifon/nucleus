use std::path::{Path, PathBuf};

/// The executable path of a fixture installation. Authorization in the
/// child binds to this path and the fixture's own settings at startup.
#[allow(dead_code)]
pub fn installed_program(ws: &Path) -> PathBuf {
    let bin = ws.join("target/release/nucleus");
    if !bin.exists() {
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        let built = Path::new(env!("CARGO_BIN_EXE_nucleus"));
        if std::fs::hard_link(built, &bin).is_err() {
            std::fs::copy(built, &bin).unwrap();
        }
    }
    bin
}
