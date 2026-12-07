//! Run a command with a timeout and end its process group.

#[derive(Debug)]
pub struct NotCompleted(pub String);

impl std::fmt::Display for NotCompleted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not-completed: {}", self.0)
    }
}
impl std::error::Error for NotCompleted {}

pub async fn output_in_group(mut cmd: tokio::process::Command, limit: std::time::Duration, what: &str) -> anyhow::Result<std::process::Output> {
    use anyhow::Context;
    use tokio::io::AsyncReadExt;
    let token = crate::sandbox::command::new_token();
    cmd.env(crate::sandbox::command::COMMAND_MARKER, &token)
        .process_group(0)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("starting {what}"))?;
    let pgid = child.id().map(|p| p as i32);
    let mut out_r = child.stdout.take().context("no stdout")?;
    let mut err_r = child.stderr.take().context("no stderr")?;
    let out_t = tokio::spawn(async move {
        let mut b = Vec::new();
        let _ = out_r.read_to_end(&mut b).await;
        b
    });
    let err_t = tokio::spawn(async move {
        let mut b = Vec::new();
        let _ = err_r.read_to_end(&mut b).await;
        b
    });
    // The child stays held while the group is ended: its tree is read
    // before its leader ends.
    let status = tokio::time::timeout(limit, child.wait()).await;
    if let Some(g) = pgid {
        end_all(g, &token).await;
    }
    match status {
        Ok(st) => {
            let status = st.with_context(|| format!("running {what}"))?;
            Ok(std::process::Output { status, stdout: out_t.await.unwrap_or_default(), stderr: err_t.await.unwrap_or_default() })
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_t.abort();
            err_t.abort();
            Err(anyhow::Error::new(NotCompleted(format!("{what} did not finish within {} s; every process of it was ended", limit.as_secs()))))
        }
    }
}

/// End the group `pgid` and every process whose start environment carries
/// `token`, and wait until none is left (at most 10 s).
async fn end_all(pgid: i32, token: &str) {
    let marker = format!("{}={token}", crate::sandbox::command::COMMAND_MARKER);
    let marked = || -> Vec<i32> { crate::proc_tree::processes().into_iter().filter(|(_, _, env)| env.iter().any(|e| e == &marker)).map(|(p, _, _)| p).collect() };
    // The leader's descendants, read before anything ends (a child that
    // left the group keeps its parent link until its parent ends).
    let mut tree = crate::proc_tree::descendants(pgid);
    let end = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        // SAFETY: killpg and kill send SIGKILL to the group this code created
        // and to the processes that carry this run's own random marker.
        unsafe { libc::killpg(pgid, libc::SIGKILL) };
        let mut left = marked();
        tree.retain(|p| crate::proc_tree::process_is_live(*p));
        left.extend(tree.iter().copied());
        for p in &left {
            unsafe { libc::kill(*p, libc::SIGKILL) };
        }
        if (!crate::proc_tree::group_is_live(pgid) && left.is_empty()) || tokio::time::Instant::now() >= end {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;
    use std::time::Duration;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_timed_outward_program_has_its_own_namespace_init() {
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", r#"printf '%s' "$$""#]);
        let out = output_with_containment(command, Duration::from_secs(5), "namespace probe", true).await.unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.stdout, b"1");
    }

    /// S3-02: a program whose children outlive it (one ignores the end of
    /// its parent, one leaves the process group) does not finish its act
    /// after the limit: nothing of it runs on, and the result is
    /// "not completed". A program that ends in time gives its output.
    #[tokio::test]
    async fn an_act_past_its_limit_ends_with_every_process_of_it() {
        let d = tempfile::tempdir().unwrap();
        let late = d.path().join("late");
        let left = d.path().join("left");
        let script = format!(
            "(trap '' HUP TERM; sleep 2; touch {l}) & perl -e 'use POSIX; POSIX::setsid(); sleep 2; open(F, \">\", \"{g}\")' & wait",
            l = late.display(),
            g = left.display()
        );
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c").arg(&script).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        let started = std::time::Instant::now();
        let e = output_in_group(cmd, Duration::from_millis(500), "test program").await.unwrap_err();
        assert!(e.downcast_ref::<NotCompleted>().is_some(), "{e:#}");
        assert!(started.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!late.exists(), "the child that ignored its parent's end did not finish");
        assert!(!left.exists(), "the child that left the group did not finish");
        let mut ok = tokio::process::Command::new("/bin/sh");
        ok.arg("-c").arg("echo done");
        let out = output_in_group(ok, Duration::from_secs(5), "echo").await.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
    }
}
