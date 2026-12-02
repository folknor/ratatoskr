//! Spawn `<ratatoskr> --test-harness SCRIPT` and wait for it under a
//! wall-clock ceiling and the interrupt flag.
//!
//! stdout and stderr go straight into `binary-stdout.log` and
//! `binary-stderr.log` in the artefact dir (brokkr piped and wrote them after
//! exit; writing them live keeps a hung run inspectable and avoids pipe
//! readers that a lingering grandchild could hold open).

use std::fs::File;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};

use crate::project::HarnessExe;
use crate::signals;
use crate::timing::{CHILD_POLL_INTERVAL, INTERRUPT_GRACE, format_frontmatter_duration};

/// Argument that switches the ratatoskr binary into script mode.
pub(crate) const HARNESS_MODE_FLAG: &str = "--test-harness";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ending {
    Exited(i32),
    Signalled(i32),
    Unknown,
}

impl Ending {
    fn from_status(status: ExitStatus) -> Self {
        match (status.code(), status.signal()) {
            (Some(code), _) => Self::Exited(code),
            (None, Some(sig)) => Self::Signalled(sig),
            (None, None) => Self::Unknown,
        }
    }

    pub(crate) fn code(self) -> Option<i32> {
        match self {
            Self::Exited(code) => Some(code),
            _ => None,
        }
    }

    pub(crate) fn signal(self) -> Option<i32> {
        match self {
            Self::Signalled(sig) => Some(sig),
            _ => None,
        }
    }
}

/// How one harness invocation ended.
#[derive(Debug, Clone)]
pub(crate) struct Capture {
    pub(crate) ending: Ending,
    pub(crate) elapsed: Duration,
    /// The ceiling expired and we SIGKILLed the child's group.
    pub(crate) killed_on_deadline: bool,
    /// SIGINT/SIGTERM arrived and we stopped the child's group.
    pub(crate) interrupted: bool,
    pub(crate) ceiling: Duration,
}

impl Capture {
    pub(crate) fn succeeded(&self) -> bool {
        !self.killed_on_deadline && !self.interrupted && self.ending == Ending::Exited(0)
    }

    /// `exit=N`, `signal=N`, `ceiling=60s`, `interrupted` or `unknown exit`.
    pub(crate) fn label(&self) -> String {
        if self.interrupted {
            return "interrupted".to_owned();
        }
        if self.killed_on_deadline {
            return format!("ceiling={}", format_frontmatter_duration(self.ceiling));
        }
        match self.ending {
            Ending::Exited(code) => format!("exit={code}"),
            Ending::Signalled(sig) => format!("signal={sig}"),
            Ending::Unknown => "unknown exit".to_owned(),
        }
    }
}

/// One harness spawn.
pub(crate) struct HarnessSpawn<'a> {
    pub(crate) exe: &'a HarnessExe,
    pub(crate) script_abs: &'a Path,
    pub(crate) cwd: &'a Path,
    pub(crate) artefact_dir: &'a Path,
    pub(crate) extra_env: &'a [(&'static str, String)],
    pub(crate) ceiling: Duration,
}

impl HarnessSpawn<'_> {
    /// Run the child to completion. A spawn failure leaves a
    /// `spawn-error.txt` breadcrumb in the artefact dir and returns `Err`.
    pub(crate) fn run(&self) -> Result<Capture> {
        let stdout = File::create(self.artefact_dir.join("binary-stdout.log"))
            .context("create binary-stdout.log")?;
        let stderr = File::create(self.artefact_dir.join("binary-stderr.log"))
            .context("create binary-stderr.log")?;
        let mut cmd = Command::new(&self.exe.binary);
        cmd.arg(HARNESS_MODE_FLAG)
            .arg(self.script_abs)
            .current_dir(self.cwd)
            .env("RATATOSKR_HARNESS_ARTEFACT_DIR", self.artefact_dir)
            .env("RATATOSKR_HARNESS_BINARY", &self.exe.artifact)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .process_group(0);
        for (name, value) in self.extra_env {
            cmd.env(name, value);
        }
        let started = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                std::fs::write(
                    self.artefact_dir.join("spawn-error.txt"),
                    format!("failed to spawn {}: {e}\n", self.exe.binary.display()),
                )
                .ok();
                return Err(e).with_context(|| format!("spawn {}", self.exe.binary.display()));
            }
        };
        let pid = child.id();
        let mut killed_on_deadline = false;
        let mut interrupted = false;
        let status = loop {
            if let Some(status) = child.try_wait().context("wait for harness child")? {
                break status;
            }
            if signals::requested() {
                interrupted = true;
                break stop_group(&mut child, pid, INTERRUPT_GRACE)?;
            }
            if started.elapsed() > self.ceiling {
                killed_on_deadline = true;
                signals::signal_group(pid, libc::SIGKILL);
                break child.wait().context("reap harness child")?;
            }
            std::thread::sleep(CHILD_POLL_INTERVAL);
        };
        Ok(Capture {
            ending: Ending::from_status(status),
            elapsed: started.elapsed(),
            killed_on_deadline,
            interrupted,
            ceiling: self.ceiling,
        })
    }
}

/// SIGTERM the group led by `pid`, wait up to `grace`, then SIGKILL the
/// group. Always reaps.
pub(crate) fn stop_group(child: &mut Child, pid: u32, grace: Duration) -> Result<ExitStatus> {
    signals::signal_group(pid, libc::SIGTERM);
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().context("wait for child")? {
            return Ok(status);
        }
        if started.elapsed() > grace {
            crate::msg(&format!(
                "child {pid} did not exit within {}, escalating to SIGKILL",
                crate::timing::format_duration(grace)
            ));
            signals::signal_group(pid, libc::SIGKILL);
            return child.wait().context("reap child");
        }
        std::thread::sleep(CHILD_POLL_INTERVAL);
    }
}
