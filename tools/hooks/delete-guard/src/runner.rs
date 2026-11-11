//! Running the read-only programs of a dry run (`find`, `git clean -n`,
//! `rsync --dry-run`, `docker … inspect`, `sqlite3 -readonly`).
//!
//! The trait exists so the docker dry runs can be tested with recorded
//! output; everything else is tested against real programs in temporary
//! folders.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Output {
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.status == Some(0)
    }
}

pub trait Runner {
    /// Run `program args` in `cwd` with `stdin` and return its output, or an
    /// error text when it could not be started or did not finish in time.
    fn run(
        &self,
        program: &str,
        args: &[String],
        cwd: &Path,
        stdin: Option<&[u8]>,
    ) -> Result<Output, String>;
}

/// Starts real processes, each with a time limit.
pub struct System {
    pub timeout: Duration,
}

impl Default for System {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(20),
        }
    }
}

impl Runner for System {
    fn run(
        &self,
        program: &str,
        args: &[String],
        cwd: &Path,
        stdin: Option<&[u8]>,
    ) -> Result<Output, String> {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(cwd)
            // A dry-run git must never start a pager, an editor or an
            // fsmonitor helper.
            .env("GIT_PAGER", "cat")
            .env("PAGER", "cat")
            .env("GIT_EDITOR", "true")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not start {program}: {e}"))?;
        if let Some(input) = stdin {
            let mut pipe = child.stdin.take().expect("stdin piped");
            let input = input.to_vec();
            std::thread::spawn(move || {
                let _ = pipe.write_all(&input);
            });
        }
        let mut out_pipe = child.stdout.take().expect("stdout piped");
        let mut err_pipe = child.stderr.take().expect("stderr piped");
        let out_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out_pipe.read_to_end(&mut buf);
            buf
        });
        let err_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err_pipe.read_to_end(&mut buf);
            buf
        });
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{program} did not finish within {}s",
                        self.timeout.as_secs()
                    ));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => return Err(format!("waiting for {program}: {e}")),
            }
        };
        let stdout = out_thread.join().unwrap_or_default();
        let stderr = String::from_utf8_lossy(&err_thread.join().unwrap_or_default()).into_owned();
        Ok(Output {
            status: status.code(),
            stdout,
            stderr,
        })
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::cell::RefCell;

    /// Answers by exact `program args` match; anything else fails to start.
    #[derive(Default)]
    pub struct Fake {
        pub answers: Vec<(String, Output)>,
        pub calls: RefCell<Vec<String>>,
    }

    impl Fake {
        pub fn answer(mut self, cmdline: &str, status: i32, stdout: &str) -> Self {
            self.answers.push((
                cmdline.to_string(),
                Output {
                    status: Some(status),
                    stdout: stdout.as_bytes().to_vec(),
                    stderr: String::new(),
                },
            ));
            self
        }
    }

    impl Runner for Fake {
        fn run(
            &self,
            program: &str,
            args: &[String],
            _cwd: &Path,
            _stdin: Option<&[u8]>,
        ) -> Result<Output, String> {
            let line = std::iter::once(program.to_string())
                .chain(args.iter().cloned())
                .collect::<Vec<_>>()
                .join(" ");
            self.calls.borrow_mut().push(line.clone());
            self.answers
                .iter()
                .find(|(k, _)| *k == line)
                .map(|(_, o)| o.clone())
                .ok_or_else(|| format!("fake runner has no answer for: {line}"))
        }
    }
}
