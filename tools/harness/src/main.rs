//! `harness`: ratatoskr's service and sync harness orchestrator.
//!
//! Run through `brokkr run`, never directly by cargo:
//!
//! ```text
//! brokkr run --profile harness --with ratatoskr harness -- service SCRIPT
//! brokkr run --profile harness --with ratatoskr harness -- sync SCRIPT
//! brokkr run harness -- sync                (bare: list, needs no binary)
//! brokkr run harness -- mock-serve --fixture NAME
//! ```
//!
//! The tool never builds: under `--with`, brokkr builds the `ratatoskr` bin
//! and passes its path in `BROKKR_WITH_EXE`. Exit codes: 0 pass, 1 a script
//! failed, 2 a usage or config error, 130 interrupted.

mod artefacts;
mod child;
mod discover;
mod gate;
mod mock_serve;
mod project;
mod protocol;
mod run;
mod runmeta;
mod service;
mod signals;
mod suite;
mod sync;
#[cfg(test)]
mod test_scratch;
mod timing;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// A script (or iteration, or cohort member) failed.
pub(crate) const EXIT_FAIL: u8 = 1;
/// Usage, config or I/O error before or around a run.
pub(crate) const EXIT_ERROR: u8 = 2;
/// SIGINT/SIGTERM stopped the run.
pub(crate) const EXIT_INTERRUPTED: u8 = 130;

/// Operator message on stderr, prefixed like brokkr's project messages.
pub(crate) fn msg(text: &str) {
    for line in text.lines() {
        eprintln!("[harness] {line}");
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "harness",
    about = "Ratatoskr service and sync harness orchestrator"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Run service-harness scripts (bare: list them).
    Service(service::ServiceCmd),
    /// Run sync-harness scripts (bare: list them).
    Sync(sync::SyncCmd),
    /// Run saehrimnir in the foreground against one fixture.
    MockServe(mock_serve::MockServeCmd),
    /// Sync-harness gates.
    Gate(gate::GateCmd),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    signals::install();
    match dispatch(cli.command) {
        Ok(code) => code,
        Err(e) => {
            msg(&format!("error: {e:#}"));
            if signals::requested() {
                ExitCode::from(EXIT_INTERRUPTED)
            } else {
                ExitCode::from(EXIT_ERROR)
            }
        }
    }
}

fn dispatch(command: Cmd) -> anyhow::Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let root = project::find_project_root(&cwd)?;
    match command {
        Cmd::Service(cmd) => service::run(&cmd, &root),
        Cmd::Sync(cmd) => sync::run(&cmd, &root),
        Cmd::MockServe(cmd) => mock_serve::run(&cmd, &root),
        Cmd::Gate(cmd) => gate::run(cmd, &root),
    }
}
