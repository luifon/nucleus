//! The broker's own browser (ADR-045 §3): Chrome or Chromium driven over
//! the DevTools protocol, one browser process per login.
//!
//! [`ChromeBrowser::new_context`] starts a browser process of the broker's
//! OS user for one login:
//!
//! - `--remote-debugging-pipe`: the protocol runs over two pipes only the
//!   broker holds ([`cdp`]). No TCP debugging port exists, so no other
//!   process can attach.
//! - A fresh profile directory (mode 0700, owned by the broker's user),
//!   removed when the context closes, and an in-memory browser context
//!   (`Target.createBrowserContext`) for the login itself, so cookies never
//!   reach a profile on disk. The environment is empty but for `PATH` and
//!   the broker's own `HOME` (any other `HOME` makes macOS show a "Keychain
//!   Not Found" dialog); `--use-mock-keychain` and `--password-store=basic`
//!   keep the browser away from the keychain.
//! - Headless, no extensions, no sync, no background networking, no
//!   component updates, no password store; certificate errors are never
//!   ignored outside the tests.
//! - Every connection through the login's egress proxy ([`proxy`]), which
//!   passes only `CONNECT` to the permitted origins; WebRTC is limited to
//!   proxied TCP.
//!
//! The context ([`context::CdpContext`]) arms every target before it runs
//! and fails every request outside the permitted origins before it is
//! sent. Closing it disposes the browser context, closes the browser
//! (`Browser.close`), waits up to [`EXIT_LIMIT`] for the process to exit,
//! kills it only if it is still there, and removes the profile directory.
//!
//! On macOS, Chrome normally copies its app bundle into a new folder
//! `<user temp>/../X/<bundle id>.code_sign_clone/code_sign_clone.XXXXXX` at
//! every start and deletes it only on a normal exit, so every killed
//! browser left one copy of the app behind. The copy keeps the main
//! executable as a hard link of the installed one, so the folder cannot be
//! matched to a process to delete it afterwards. The broker's browser is
//! started with the feature off (`MacAppCodeSignClone`): it makes no copy,
//! and a killed browser leaves nothing behind. The copy only keeps a
//! long-running browser's code signature valid across an update of the
//! installed app; a login's browser lives for one login.
//!
//! The tests drive [`context::CdpContext`] against a scripted protocol peer
//! ([`fake_cdp`]). The real-browser test ([`real_tests`]) runs only when
//! `NUCLEUS_TEST_CHROME` names a Chrome or Chromium executable.

pub mod cdp;
pub mod context;
#[cfg(test)]
pub mod fake_cdp;
pub mod proxy;
#[cfg(test)]
mod real_tests;
#[cfg(test)]
mod tests;
pub mod scripts;

use crate::broker::browser::{BrowserContext, BrowserError, LoginBrowser};
use async_trait::async_trait;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::time::Duration;

/// Longest wait for the browser to exit after `Browser.close` before it is
/// killed.
pub const EXIT_LIMIT: Duration = Duration::from_secs(10);

/// A login's browser process and what it uses.
struct ChromeProcess {
    child: std::process::Child,
    proxy: proxy::Proxy,
    profile: tempfile::TempDir,
}

impl context::BrowserProcess for ChromeProcess {
    fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    fn finish(mut self: Box<Self>) {
        if matches!(self.child.try_wait(), Ok(None)) {
            tracing::info!(pid = self.child.id(), "killing the login browser");
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        let ChromeProcess { proxy, profile, .. } = *self;
        drop(proxy);
        drop(profile);
    }
}

pub struct ChromeBrowser {
    executable: PathBuf,
    /// Extra command-line arguments; only the tests set them (a certificate
    /// pin for the local test server).
    extra_args: Vec<String>,
}

impl ChromeBrowser {
    /// The browser at `executable`, which must be protected like the
    /// allowlist (`trusted_owners`), so the workspace user cannot replace
    /// the program that receives the passwords.
    pub fn new(executable: PathBuf, trusted_owners: &[u32]) -> anyhow::Result<Self> {
        let canonical = std::fs::canonicalize(&executable)?;
        crate::broker::allowlist::check_protected_path(&canonical, trusted_owners)?;
        Ok(Self { executable: canonical, extra_args: Vec::new() })
    }

    #[cfg(test)]
    pub fn for_test(executable: PathBuf, extra_args: Vec<String>) -> Self {
        Self { executable, extra_args }
    }

    fn args(&self, profile: &std::path::Path, proxy_port: u16) -> Vec<String> {
        let mut a: Vec<String> = [
            "--remote-debugging-pipe",
            "--headless=new",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-extensions",
            "--disable-component-extensions-with-background-pages",
            "--disable-background-networking",
            "--disable-sync",
            "--disable-component-update",
            "--disable-default-apps",
            "--disable-domain-reliability",
            "--disable-client-side-phishing-detection",
            "--disable-breakpad",
            "--disable-crash-reporter",
            "--no-pings",
            "--metrics-recording-only",
            "--password-store=basic",
            "--use-mock-keychain",
            "--dns-prefetch-disable",
            // MacAppCodeSignClone: no copy of the app per start (see above).
            "--disable-features=Translate,OptimizationHints,MediaRouter,AutofillServerCommunication,NetworkPrediction,DialMediaRouteProvider,MacAppCodeSignClone",
            "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
            "--proxy-bypass-list=<-loopback>",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        a.push(format!("--proxy-server=http://127.0.0.1:{proxy_port}"));
        a.push(format!("--user-data-dir={}", profile.display()));
        a.extend(self.extra_args.iter().cloned());
        a.push("about:blank".into());
        a
    }
}

/// Held from the creation of a login's pipes until its browser is started,
/// so where `pipe` and `fcntl` are two steps (macOS), no other login's
/// browser can inherit these pipe ends in between (review L2).
static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A pipe with both ends close-on-exec (atomically where the system has
/// `pipe2`; under [`SPAWN`] elsewhere).
fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    #[cfg(target_os = "linux")]
    {
        // SAFETY: pipe2 writes two descriptors into the array.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: pipe writes two descriptors into the array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for fd in fds {
            // SAFETY: fcntl on descriptors just created.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
    }
    // SAFETY: the descriptors are new and owned here.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

#[async_trait]
impl LoginBrowser for ChromeBrowser {
    async fn new_context(&self) -> Result<Box<dyn BrowserContext>, BrowserError> {
        use std::os::unix::process::CommandExt;
        let e = |m: &str, x: std::io::Error| BrowserError(format!("{m}: {x}"));
        let profile = tempfile::Builder::new().prefix("nucleus-broker-chrome-").tempdir().map_err(|x| e("profile directory", x))?;
        let proxy = proxy::Proxy::start().await.map_err(|x| e("egress proxy", x))?;
        let spawning = SPAWN.lock().unwrap_or_else(|p| p.into_inner());
        let (cmd_r, cmd_w) = pipe().map_err(|x| e("pipe", x))?;
        let (out_r, out_w) = pipe().map_err(|x| e("pipe", x))?;
        let (child_in, child_out) = (cmd_r.as_raw_fd(), out_w.as_raw_fd());
        let mut cmd = std::process::Command::new(&self.executable);
        cmd.args(self.args(profile.path(), proxy.port))
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        // The real HOME: with any other, macOS finds no login keychain and
        // shows the operator a "Keychain Not Found" dialog on every start.
        // The profile is the temporary --user-data-dir, and
        // --use-mock-keychain with --password-store=basic keep the browser
        // away from the keychain.
        if let Some(home) = std::env::var_os("HOME") {
            cmd.env("HOME", home);
        }
        cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // SAFETY: only async-signal-safe calls (fcntl, dup2, close) between fork
        // and exec. The descriptors are first copied above 9 so that dup2
        // onto 3 and 4 cannot clobber one with the other; dup2 clears
        // close-on-exec on the copies the browser keeps.
        unsafe {
            cmd.pre_exec(move || {
                let a = libc::fcntl(child_in, libc::F_DUPFD, 10);
                let b = libc::fcntl(child_out, libc::F_DUPFD, 10);
                if a < 0 || b < 0 || libc::dup2(a, 3) < 0 || libc::dup2(b, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The copies are not needed past dup2 (review L2).
                libc::close(a);
                libc::close(b);
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|x| e("starting the browser", x))?;
        drop(cmd_r);
        drop(out_w);
        drop(spawning);
        let writer = tokio::net::unix::pipe::Sender::from_owned_fd(cmd_w).map_err(|x| e("pipe", x))?;
        let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(out_r).map_err(|x| e("pipe", x))?;
        let (conn, events) = cdp::Cdp::start(reader, writer);
        let permitted = proxy.permitted.clone();
        let process = Box::new(ChromeProcess { child, proxy, profile });
        let ctx = context::CdpContext::open(conn, events, Some(permitted), Some(process)).await?;
        Ok(Box::new(ctx))
    }
}
