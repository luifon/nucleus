//! Process hardening at broker start (ADR-045 Verification "Nothing on
//! disk", ADR-028 §4): no core dumps, and no debugger attachment.

use anyhow::{Result, bail};

/// Set `RLIMIT_CORE` to 0 (soft and hard), refuse debugger attachment
/// (`PT_DENY_ATTACH` on macOS, `PR_SET_DUMPABLE` 0 on Linux).
pub fn harden() -> Result<()> {
    let zero = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: plain syscall with a valid struct.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &zero) } != 0 {
        bail!("setrlimit(RLIMIT_CORE, 0): {}", std::io::Error::last_os_error());
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: PT_DENY_ATTACH takes no address or data.
        if unsafe { libc::ptrace(libc::PT_DENY_ATTACH, 0, std::ptr::null_mut(), 0) } != 0 {
            bail!("ptrace(PT_DENY_ATTACH): {}", std::io::Error::last_os_error());
        }
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: prctl with integer arguments.
        if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
            bail!("prctl(PR_SET_DUMPABLE, 0): {}", std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The current `RLIMIT_CORE` soft limit.
pub fn core_limit() -> u64 {
    let mut r = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: plain syscall writing into a valid struct.
    unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut r) };
    r.rlim_cur as u64
}
