//! The fault proxy of ADR-049 package S14: a small TCP proxy that sits per
//! node in front of the decider (later also in front of a fake WhatsApp
//! endpoint and the peer's node daemon), so the automated runs need no
//! firewall rule.
//!
//! It listens on a loopback address only and forwards each connection to
//! one upstream address. Its behaviour is the current mode, read from the
//! control file `fault-proxy.mode` in the test's own folder (one line; an
//! absent file is `pass`), checked every [`CONTROL_EVERY`] and applied to
//! every chunk of every connection, open or new:
//!
//! - `pass`: bytes go both ways;
//! - `drop`: bytes are read and discarded both ways; a new connection is
//!   accepted and held without an upstream connection (the client sees no
//!   answer and ends at its own time limit, as with a removed network);
//! - `delay <ms>`: each chunk is forwarded after `<ms>` milliseconds;
//! - `one-way up` / `one-way down`: only bytes from the client to the
//!   upstream (`up`) or back (`down`) go; the other direction is discarded;
//! - `cut-after <bytes>`: a connection forwards that many bytes in total
//!   (both directions) and is then closed on both sides, so a transfer is
//!   cut at a chosen byte (an addition to the plan's four commands, for the
//!   clone scenario).
//!
//! After binding it writes the port to `fault-proxy.port` in the same
//! folder. It refuses to start outside a test instance (`[instance] test =
//! true` in the workspace's `nucleus.toml`) unless `--unit-test` is given.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

pub const MODE_FILE: &str = "fault-proxy.mode";
pub const PORT_FILE: &str = "fault-proxy.port";
/// How often the control file is read.
pub const CONTROL_EVERY: Duration = Duration::from_millis(20);
const CHUNK: usize = 16 * 1024;

/// A direction of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    /// From the client to the upstream.
    Up,
    /// From the upstream to the client.
    Down,
}

/// The proxy's behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Pass,
    Drop,
    Delay(Duration),
    OneWay(Dir),
    CutAfter(u64),
}

impl Mode {
    /// Parse one control line.
    pub fn parse(line: &str) -> Result<Mode, String> {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            [] | ["pass"] => Ok(Mode::Pass),
            ["drop"] => Ok(Mode::Drop),
            ["delay", ms] => ms.parse::<u64>().map(|m| Mode::Delay(Duration::from_millis(m))).map_err(|_| format!("delay {ms}: milliseconds")),
            ["one-way", "up"] => Ok(Mode::OneWay(Dir::Up)),
            ["one-way", "down"] => Ok(Mode::OneWay(Dir::Down)),
            ["cut-after", n] => n.parse::<u64>().map(Mode::CutAfter).map_err(|_| format!("cut-after {n}: a byte count")),
            _ => Err(format!("{line:?}: give pass, drop, delay <ms>, one-way up|down or cut-after <bytes>")),
        }
    }

    pub fn line(&self) -> String {
        match self {
            Mode::Pass => "pass".into(),
            Mode::Drop => "drop".into(),
            Mode::Delay(d) => format!("delay {}", d.as_millis()),
            Mode::OneWay(Dir::Up) => "one-way up".into(),
            Mode::OneWay(Dir::Down) => "one-way down".into(),
            Mode::CutAfter(n) => format!("cut-after {n}"),
        }
    }
}

/// Set the mode of the proxy whose control folder is `dir` (written whole
/// through a rename, so the proxy never reads half a line).
pub fn set_mode(dir: &Path, mode: Mode) -> std::io::Result<()> {
    let tmp = dir.join(format!(".{MODE_FILE}.tmp"));
    std::fs::write(&tmp, mode.line() + "\n")?;
    std::fs::rename(tmp, dir.join(MODE_FILE))
}

/// Whether the workspace at `root` is a test instance (`[instance] test =
/// true` in its `nucleus.toml`).
pub fn is_test_instance(root: &Path) -> Result<bool, String> {
    let text = std::fs::read_to_string(root.join("nucleus.toml")).map_err(|e| format!("reading {}/nucleus.toml: {e}", root.display()))?;
    let v: toml::Value = text.parse().map_err(|e| format!("nucleus.toml: {e}"))?;
    Ok(v.get("instance").and_then(|i| i.get("test")).and_then(|t| t.as_bool()) == Some(true))
}

/// Where the proxy may run.
#[derive(Debug, Clone)]
pub enum Allowed {
    /// A test instance's workspace root (checked).
    TestInstance(PathBuf),
    /// The `--unit-test` flag: no workspace.
    UnitTest,
}

/// A started proxy. Dropping it stops the listener and closes every open
/// connection.
pub struct Proxy {
    pub addr: SocketAddr,
    /// Bytes forwarded so far, both directions.
    pub forwarded: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Start the proxy: listen on `listen` (loopback only) and forward to
/// `upstream`, controlled by the files in `control`.
pub async fn start(listen: SocketAddr, upstream: SocketAddr, control: &Path, allowed: &Allowed) -> Result<Proxy, String> {
    if let Allowed::TestInstance(root) = allowed {
        if !is_test_instance(root)? {
            return Err(format!("{} is not a test instance ([instance] test = true); the fault proxy runs only there", root.display()));
        }
    }
    if !listen.ip().is_loopback() {
        return Err(format!("listen = {listen}: the fault proxy listens on a loopback address only"));
    }
    if !control.is_dir() {
        return Err(format!("the control folder {} does not exist", control.display()));
    }
    let listener = TcpListener::bind(listen).await.map_err(|e| format!("binding {listen}: {e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    std::fs::write(control.join(PORT_FILE), format!("{}\n", addr.port())).map_err(|e| e.to_string())?;
    let (tx, rx) = watch::channel(read_mode(control));
    let control = control.to_path_buf();
    let forwarded = Arc::new(AtomicU64::new(0));
    let count = forwarded.clone();
    let task = tokio::spawn(async move {
        let watcher = tokio::spawn(async move {
            loop {
                tokio::time::sleep(CONTROL_EVERY).await;
                let m = read_mode(&control);
                if *tx.borrow() != m {
                    let _ = tx.send(m);
                }
            }
        });
        // The connections belong to this task: dropping the proxy closes
        // every one of them.
        let mut connections = tokio::task::JoinSet::new();
        while let Ok((client, _)) = listener.accept().await {
            connections.spawn(connection(client, upstream, rx.clone(), count.clone()));
            while connections.try_join_next().is_some() {}
        }
        watcher.abort();
    });
    Ok(Proxy { addr, forwarded, task })
}

/// The current mode; a control line that cannot be read is `drop` (a fault
/// proxy whose control is broken lets nothing through).
fn read_mode(control: &Path) -> Mode {
    match std::fs::read_to_string(control.join(MODE_FILE)) {
        Ok(t) => Mode::parse(t.trim()).unwrap_or(Mode::Drop),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Mode::Pass,
        Err(_) => Mode::Drop,
    }
}

async fn connection(mut client: TcpStream, upstream: SocketAddr, mode: watch::Receiver<Mode>, count: Arc<AtomicU64>) {
    if *mode.borrow() == Mode::Drop {
        // Held without an upstream: read and discard until the client ends.
        let mut buf = vec![0u8; CHUNK];
        while matches!(client.read(&mut buf).await, Ok(n) if n > 0) {}
        return;
    }
    let Ok(up) = TcpStream::connect(upstream).await else { return };
    let (cr, cw) = client.into_split();
    let (ur, uw) = up.into_split();
    let total = Arc::new(AtomicU64::new(0));
    let cut = Arc::new(tokio::sync::Notify::new());
    let a = tokio::spawn(direction(cr, uw, Dir::Up, mode.clone(), total.clone(), count.clone(), cut.clone()));
    let b = tokio::spawn(direction(ur, cw, Dir::Down, mode, total, count, cut.clone()));
    let (abort_a, abort_b) = (a.abort_handle(), b.abort_handle());
    tokio::select! {
        _ = cut.notified() => {
            // Dropping both halves closes both sockets.
            abort_a.abort();
            abort_b.abort();
        }
        _ = async { let _ = a.await; let _ = b.await; } => {}
    }
}

async fn direction(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    dir: Dir,
    mode: watch::Receiver<Mode>,
    total: Arc<AtomicU64>,
    count: Arc<AtomicU64>,
    cut: Arc<tokio::sync::Notify>,
) {
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => {
                let _ = to.shutdown().await;
                return;
            }
            Ok(n) => n,
        };
        let m = *mode.borrow();
        let send = match m {
            Mode::Pass => n,
            Mode::Drop => 0,
            Mode::Delay(d) => {
                tokio::time::sleep(d).await;
                n
            }
            Mode::OneWay(only) => {
                if only == dir {
                    n
                } else {
                    0
                }
            }
            Mode::CutAfter(limit) => {
                let before = total.fetch_add(n as u64, Ordering::SeqCst);
                let room = limit.saturating_sub(before).min(n as u64) as usize;
                if room < n {
                    let _ = to.write_all(&buf[..room]).await;
                    count.fetch_add(room as u64, Ordering::SeqCst);
                    let _ = to.shutdown().await;
                    cut.notify_one();
                    return;
                }
                n
            }
        };
        if send > 0 {
            if !matches!(m, Mode::CutAfter(_)) {
                total.fetch_add(send as u64, Ordering::SeqCst);
            }
            if to.write_all(&buf[..send]).await.is_err() {
                return;
            }
            count.fetch_add(send as u64, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_parse_and_print() {
        for line in ["pass", "drop", "delay 250", "one-way up", "one-way down", "cut-after 4096"] {
            assert_eq!(Mode::parse(line).unwrap().line(), line);
        }
        assert_eq!(Mode::parse("").unwrap(), Mode::Pass);
        assert!(Mode::parse("delay x").is_err());
        assert!(Mode::parse("one-way sideways").is_err());
        assert!(Mode::parse("reset").is_err());
    }

    /// An echo server and a client through the proxy, in each mode.
    #[tokio::test]
    async fn each_mode_on_a_connection() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upstream = echo.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((mut s, _)) = echo.accept().await {
                    tokio::spawn(async move {
                        let (mut r, mut w) = s.split();
                        let _ = tokio::io::copy(&mut r, &mut w).await;
                    });
                }
            });
            let dir = tempfile::tempdir().unwrap();
            let p = start("127.0.0.1:0".parse().unwrap(), upstream, dir.path(), &Allowed::UnitTest).await.unwrap();
            assert_eq!(std::fs::read_to_string(dir.path().join(PORT_FILE)).unwrap().trim(), p.addr.port().to_string());
            let roundtrip = |wait: Duration| async move {
                let mut s = TcpStream::connect(p.addr).await.unwrap();
                s.write_all(b"ping").await.unwrap();
                let mut buf = [0u8; 4];
                tokio::time::timeout(wait, s.read_exact(&mut buf)).await.ok().and_then(|r| r.ok()).map(|_| buf)
            };
            let settle = || tokio::time::sleep(CONTROL_EVERY * 4);
            assert_eq!(roundtrip(Duration::from_secs(2)).await, Some(*b"ping"), "pass");
            set_mode(dir.path(), Mode::Drop).unwrap();
            settle().await;
            assert_eq!(roundtrip(Duration::from_millis(300)).await, None, "drop: no answer");
            set_mode(dir.path(), Mode::OneWay(Dir::Up)).unwrap();
            settle().await;
            assert_eq!(roundtrip(Duration::from_millis(300)).await, None, "one-way up: the answer is discarded");
            set_mode(dir.path(), Mode::Delay(Duration::from_millis(200))).unwrap();
            settle().await;
            let t = std::time::Instant::now();
            assert_eq!(roundtrip(Duration::from_secs(2)).await, Some(*b"ping"));
            assert!(t.elapsed() >= Duration::from_millis(400), "delayed both ways: {:?}", t.elapsed());
            set_mode(dir.path(), Mode::CutAfter(6)).unwrap();
            settle().await;
            let mut s = TcpStream::connect(p.addr).await.unwrap();
            s.write_all(b"abcd").await.unwrap();
            let mut got = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut got)).await;
            assert_eq!(got, b"ab", "4 bytes up, 2 back, then closed");
            // A mode that changes on an open connection applies to it.
            set_mode(dir.path(), Mode::Pass).unwrap();
            settle().await;
            let mut s = TcpStream::connect(p.addr).await.unwrap();
            s.write_all(b"one!").await.unwrap();
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.unwrap();
            set_mode(dir.path(), Mode::Drop).unwrap();
            settle().await;
            s.write_all(b"two!").await.unwrap();
            assert!(tokio::time::timeout(Duration::from_millis(300), s.read_exact(&mut buf)).await.is_err(), "dropped on the open connection");
        })
        .await
        .expect("time limit");
    }

    #[tokio::test]
    async fn it_refuses_outside_a_test_instance_and_off_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let up: SocketAddr = "127.0.0.1:9".parse().unwrap();
        std::fs::write(dir.path().join("nucleus.toml"), "[instance]\ntest = false\n").unwrap();
        let live = Allowed::TestInstance(dir.path().to_path_buf());
        let e = start("127.0.0.1:0".parse().unwrap(), up, dir.path(), &live).await.err().unwrap();
        assert!(e.contains("not a test instance"), "{e}");
        std::fs::write(dir.path().join("nucleus.toml"), "[nodes]\nname = \"x\"\n").unwrap();
        assert!(start("127.0.0.1:0".parse().unwrap(), up, dir.path(), &live).await.is_err(), "no [instance] table: not a test instance");
        std::fs::write(dir.path().join("nucleus.toml"), "[instance]\ntest = true\n").unwrap();
        assert!(start("127.0.0.1:0".parse().unwrap(), up, dir.path(), &live).await.is_ok());
        let e = start("0.0.0.0:0".parse().unwrap(), up, dir.path(), &Allowed::UnitTest).await.err().unwrap();
        assert!(e.contains("loopback"), "{e}");
    }
}
