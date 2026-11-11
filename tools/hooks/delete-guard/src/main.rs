//! The standalone delete guard binary (ADR-041 layer 1). The installer copies
//! it next to the hook wrapper; it does not depend on a Nucleus build.

fn main() {
    std::process::exit(delete_guard::run(std::env::args_os().collect()));
}
