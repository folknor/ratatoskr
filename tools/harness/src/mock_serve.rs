//! `harness mock-serve --fixture NAME`: run saehrimnir in the foreground for
//! manual sessions, print its endpoints, stop it on SIGINT/SIGTERM.
//!
//! The one command where this tool spawns the mock itself. Its state dir is
//! `target/harness-runs/mock/` (the readiness sentinel lives there).

use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::Instant;

use anyhow::{Context as _, Result, bail};
use clap::Args;

use crate::child::stop_group;
use crate::project::{MockPaths, artefact_parent};
use crate::protocol::{Endpoints, Protocol, parse_sentinel};
use crate::timing::{POLL_INTERVAL, READINESS_BUDGET, SHUTDOWN_BUDGET, format_duration};
use crate::{EXIT_FAIL, msg, signals};

#[derive(Debug, Args)]
pub(crate) struct MockServeCmd {
    /// Fixture name. Resolves to `<fixtures_dir>/<NAME>.toml` or `.lua`
    /// (whichever exists; both is an error). Pass the extension to
    /// disambiguate (e.g. `--fixture jmap-small.lua`).
    #[arg(long, value_name = "NAME")]
    pub(crate) fixture: String,
}

pub(crate) fn run(cmd: &MockServeCmd, project_root: &Path) -> Result<ExitCode> {
    let paths = MockPaths::load(project_root)?;
    let fixture_path = paths.fixture(&cmd.fixture)?;
    let state_dir = artefact_parent(project_root, "mock");
    std::fs::create_dir_all(&state_dir)
        .with_context(|| format!("create {}", state_dir.display()))?;
    let readiness = state_dir.join("readiness");
    // A stale sentinel from a crashed run would resolve at once with the
    // wrong ports.
    if readiness.exists() {
        std::fs::remove_file(&readiness)
            .with_context(|| format!("remove stale {}", readiness.display()))?;
    }

    msg(&format!(
        "spawning {} (fixture: {})",
        paths.binary.display(),
        fixture_path.display()
    ));
    // Own process group so stop signals reach saehrimnir's helpers too; the
    // terminal's SIGINT reaches us and we forward it.
    let mut child = Command::new(&paths.binary)
        .arg("--fixture")
        .arg(&fixture_path)
        .arg("--readiness-file")
        .arg(&readiness)
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("spawn {}", paths.binary.display()))?;
    let pid = child.id();

    let endpoints = match wait_for_endpoints(&mut child, &readiness) {
        Ok(Some(ep)) => ep,
        Ok(None) => {
            msg("signal received before saehrimnir was ready, shutting it down");
            stop_group(&mut child, pid, SHUTDOWN_BUDGET)?;
            return Ok(ExitCode::SUCCESS);
        }
        Err(e) => {
            if let Err(cleanup) = stop_group(&mut child, pid, SHUTDOWN_BUDGET) {
                msg(&format!(
                    "mock-server cleanup also failed after readiness error: {cleanup:#}"
                ));
            }
            return Err(e);
        }
    };

    msg("listening on:");
    for protocol in Protocol::all() {
        msg(&format!(
            "  {:<8} {}",
            protocol.name(),
            protocol.endpoint(endpoints.port(protocol))
        ));
    }
    msg("press Ctrl-C to stop");

    let status = loop {
        if let Some(status) = child.try_wait().context("wait for saehrimnir")? {
            break status;
        }
        if signals::requested() {
            msg("signal received, shutting saehrimnir down");
            break stop_group(&mut child, pid, SHUTDOWN_BUDGET)?;
        }
        std::thread::sleep(POLL_INTERVAL);
    };
    match (status.code(), status.signal()) {
        (Some(0), _) => msg("saehrimnir exited cleanly"),
        (Some(code), _) => {
            msg(&format!("saehrimnir exited with code {code}"));
            return Ok(ExitCode::from(EXIT_FAIL));
        }
        (None, Some(sig)) => msg(&format!("saehrimnir terminated by signal {sig}")),
        (None, None) => msg("saehrimnir terminated (unknown cause)"),
    }
    Ok(ExitCode::SUCCESS)
}

/// Poll for the sentinel (50 ms, [`READINESS_BUDGET`]). `Ok(None)` means
/// an interrupt arrived first.
fn wait_for_endpoints(child: &mut Child, readiness: &Path) -> Result<Option<Endpoints>> {
    let started = Instant::now();
    loop {
        if signals::requested() {
            return Ok(None);
        }
        if let Some(status) = child.try_wait().context("wait for saehrimnir")? {
            bail!("saehrimnir exited ({status}) before writing the readiness sentinel");
        }
        if readiness.exists() {
            let text = std::fs::read_to_string(readiness)
                .with_context(|| format!("read {}", readiness.display()))?;
            return parse_sentinel(&text).map(Some);
        }
        if started.elapsed() > READINESS_BUDGET {
            bail!(
                "saehrimnir did not write a readiness sentinel within {}",
                format_duration(READINESS_BUDGET)
            );
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}
