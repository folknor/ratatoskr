//! Sync regression gates: judge a stored `brokkr bench sync` run.
//!
//! brokkr measures and stores; the judgement is ratatoskr's. A gate run is
//! `brokkr bench sync --script SCRIPT`, which brokkr keeps in its bench store
//! under a run UUID. This module reads that run (through
//! [`results_json`], the one seam to brokkr's document) and decides pass or
//! fail against this host's baseline using the rules in `tools/gates.toml`.
//!
//! # Why baselines are committed snapshots
//!
//! brokkr stores bench runs on its results server, outside the repository. A
//! baseline that was only a UUID pin into it would reintroduce the hazard the
//! old committed `.brokkr/ratatoskr/gate.db` existed to remove: the pin is in
//! git, the numbers are not, and losing the store orphans every baseline with
//! no recovery. Re-recording is not a safe recovery either, because it
//! re-anchors every baseline-relative rule (`max_delta = 0`,
//! `equal_to_baseline`) onto whatever the current tree measures.
//!
//! So `gate baseline` writes the run's full stored document to
//! `tools/gate-baselines/NAME/HOSTNAME.json`, which is committed, and prints
//! the `[gate.NAME.baseline]` pin to paste. `gate check` reads the baseline
//! from that snapshot, never from brokkr, and refuses when the snapshot is
//! missing or its UUID disagrees with the pin. The pin stays as provenance
//! and as the consistency check that the snapshot is the one someone chose.
//!
//! Exit codes for `gate check`: 0 pass, 1 breach, 2 cannot judge.

mod config;
mod results_json;
mod rules;
mod run;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand};

use config::GateConfig;
use results_json::{Outcome, StoredRun};
use rules::GateRules;

/// Project-relative directory of committed baseline snapshots.
pub const BASELINE_DIR: &str = "tools/gate-baselines";

const EXIT_BREACH: u8 = 1;
const EXIT_CANNOT_JUDGE: u8 = 2;

#[derive(Debug, Args)]
pub struct GateCmd {
    #[command(subcommand)]
    pub command: GateSub,
}

#[derive(Debug, Subcommand)]
pub enum GateSub {
    /// List gates with their script, label and whether this host has a baseline.
    List,
    /// Judge a stored `brokkr bench sync` run against this host's baseline.
    /// Exits 0 on pass, 1 on a rule breach, 2 when the run cannot be judged.
    Check {
        /// Gate name from tools/gates.toml.
        name: String,
        /// brokkr bench run UUID (a unique prefix is accepted by brokkr).
        uuid: String,
        /// Read the run's `brokkr results UUID --json` document from a file
        /// instead of asking brokkr.
        #[arg(long, value_name = "PATH")]
        from_file: Option<PathBuf>,
        /// Read the baseline document from this file instead of the committed
        /// snapshot. It must still match this host's pin. For tests.
        #[arg(long, value_name = "PATH")]
        baseline_from_file: Option<PathBuf>,
    },
    /// Validate a stored run as this host's baseline, snapshot it under
    /// tools/gate-baselines/, and print the pin to paste into tools/gates.toml.
    Baseline {
        /// Gate name from tools/gates.toml.
        name: String,
        /// brokkr bench run UUID.
        uuid: String,
        /// Read the run's document from a file instead of asking brokkr.
        #[arg(long, value_name = "PATH")]
        from_file: Option<PathBuf>,
    },
}

pub fn run(cmd: GateCmd, project_root: &Path) -> Result<ExitCode> {
    match cmd.command {
        GateSub::List => list(project_root),
        GateSub::Check {
            name,
            uuid,
            from_file,
            baseline_from_file,
        } => Ok(
            match check(
                project_root,
                &name,
                &uuid,
                from_file.as_deref(),
                baseline_from_file.as_deref(),
            ) {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("gate `{name}`: CANNOT JUDGE - {e:#}");
                    ExitCode::from(EXIT_CANNOT_JUDGE)
                }
            },
        ),
        GateSub::Baseline {
            name,
            uuid,
            from_file,
        } => baseline(project_root, &name, &uuid, from_file.as_deref()),
    }
}

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

fn list(project_root: &Path) -> Result<ExitCode> {
    let gates = config::load(project_root)?;
    let host = hostname()?;
    if gates.gate.is_empty() {
        println!("no gates in {}", config::GATES_TOML);
        return Ok(ExitCode::SUCCESS);
    }
    println!("host `{host}`");
    for (name, gate) in &gates.gate {
        let status = match gate.baseline.get(&host) {
            None => "no baseline".to_owned(),
            Some(pin) => {
                let snap = snapshot_path(project_root, name, &host);
                if snap.is_file() {
                    format!("baseline {}", short(pin))
                } else {
                    format!("baseline {} pinned but snapshot missing", short(pin))
                }
            }
        };
        println!("{name}  [{status}]");
        println!("    script: {}", gate.script);
        if let Some(label) = &gate.baseline_label {
            println!("    label:  {label}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

// ---------------------------------------------------------------------------
// check
// ---------------------------------------------------------------------------

fn check(
    project_root: &Path,
    name: &str,
    uuid: &str,
    from_file: Option<&Path>,
    baseline_from_file: Option<&Path>,
) -> Result<ExitCode> {
    let gates = config::load(project_root)?;
    let gate = gates.get(name)?;
    let rules = GateRules::compile(name, gate)?;
    let host = hostname()?;

    let pin = gate.baseline.get(&host).ok_or_else(|| {
        anyhow!(
            "no baseline pinned for host `{host}` in [gate.{name}.baseline] of {}. Record one \
             with `brokkr bench sync --script {}` then `harness gate baseline {name} UUID`.",
            config::GATES_TOML,
            gate.script
        )
    })?;

    let current = results_json::load(uuid, from_file, project_root)?.run;
    validate_run_for_gate(&current, name, gate, &host, project_root)?;

    let baseline = load_baseline(project_root, name, &host, pin, baseline_from_file)?;
    validate_run_for_gate(&baseline, name, gate, &host, project_root)
        .context("baseline snapshot")?;
    if results_json::uuid_matches(&baseline.uuid, &current.uuid) {
        bail!(
            "run {} is this host's baseline; a run judged against itself passes every \
             baseline-relative rule by construction",
            short(&current.uuid)
        );
    }
    if let Some(m) = run::identity_mismatch(&baseline, &current, project_root) {
        bail!("{m}");
    }

    match current.outcome {
        Outcome::Completed => {}
        Outcome::Interrupted => bail!("run {} was interrupted", short(&current.uuid)),
        Outcome::Failed => {
            println!(
                "gate `{name}` FAILED: run {} did not complete (outcome `failed`: an iteration \
                 produced no harness result)",
                short(&current.uuid)
            );
            return Ok(ExitCode::from(EXIT_BREACH));
        }
    }

    let cur = run::project(&current).context("current run")?;
    let base = run::project(&baseline).context("baseline run")?;
    let outcomes = rules.evaluate(&cur.run, &base.run)?;

    let label = gate
        .baseline_label
        .as_deref()
        .map(|l| format!(" ({l})"))
        .unwrap_or_default();
    println!(
        "gate `{name}` run {} vs baseline {}{label} ({} rules):",
        short(&current.uuid),
        short(&baseline.uuid),
        outcomes.len()
    );
    println!(
        "  run: best-of-{} iteration {} ({}), commit {}{}",
        cur.iterations,
        cur.best_index,
        if cur.marker_span {
            "marker span"
        } else {
            "harness wall, no marker span"
        },
        short(&current.commit),
        if current.dirty { " (dirty)" } else { "" }
    );
    if cur.failed_iterations > 0 {
        println!(
            "  run: {} of {} iterations reported harness failure",
            cur.failed_iterations, cur.iterations
        );
    }
    if baseline.dirty {
        eprintln!(
            "warning: baseline was recorded on a dirty git tree; consider re-recording on a \
             clean checkout"
        );
    }
    if cur.marker_span != base.marker_span {
        eprintln!(
            "warning: elapsed_ms is a marker span on one side and the harness wall on the \
             other; timing rules compare different measurements"
        );
    }
    let width = outcomes.iter().map(|o| o.metric.len()).max().unwrap_or(0);
    for o in &outcomes {
        let tag = if o.pass { "OK  " } else { "FAIL" };
        println!(
            "  [{tag}] {:width$} :: {:<17} {}",
            o.metric, o.rule, o.detail
        );
    }
    if outcomes.iter().all(|o| o.pass) {
        println!("gate `{name}` PASSED");
        Ok(ExitCode::SUCCESS)
    } else {
        println!("gate `{name}` FAILED: one or more rules breached");
        Ok(ExitCode::from(EXIT_BREACH))
    }
}

fn load_baseline(
    project_root: &Path,
    name: &str,
    host: &str,
    pin: &str,
    override_file: Option<&Path>,
) -> Result<StoredRun> {
    let path = override_file.map_or_else(
        || snapshot_path(project_root, name, host),
        Path::to_path_buf,
    );
    if !path.is_file() {
        bail!(
            "host `{host}` pins baseline {} for gate `{name}`, but the snapshot {} is missing. \
             Restore it from git; it is the only copy of the reference numbers. Re-recording \
             is not a safe fix: it re-anchors every baseline-relative rule onto the current \
             tree's numbers.",
            short(pin),
            path.display()
        );
    }
    let run = results_json::from_file(&path)?.run;
    if !results_json::uuid_matches(&run.uuid, pin) {
        bail!(
            "snapshot {} holds run `{}`, but [gate.{name}.baseline] pins `{pin}` for host \
             `{host}`. Either the pin or the snapshot was changed without the other.",
            path.display(),
            run.uuid
        );
    }
    Ok(run)
}

/// Checks every gate run must pass, baseline or not: right bench, right
/// script, measured on this host.
fn validate_run_for_gate(
    run: &StoredRun,
    name: &str,
    gate: &GateConfig,
    host: &str,
    project_root: &Path,
) -> Result<()> {
    if run.bench != run::SYNC_BENCH {
        bail!(
            "run {} is bench `{}`, gate `{name}` judges `{}` runs",
            short(&run.uuid),
            run.bench,
            run::SYNC_BENCH
        );
    }
    let script = run
        .script_param()
        .ok_or_else(|| anyhow!("run {} has no `script` param", short(&run.uuid)))?;
    if !run::same_script(script, &gate.script, project_root) {
        bail!(
            "run {} measured `{script}`, but gate `{name}` is bound to `{}`",
            short(&run.uuid),
            gate.script
        );
    }
    if run.hostname != host {
        bail!(
            "run {} was measured on `{}`, not on this host `{host}`; a host's numbers only \
             compare against its own baseline",
            short(&run.uuid),
            run.hostname
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// baseline
// ---------------------------------------------------------------------------

fn baseline(
    project_root: &Path,
    name: &str,
    uuid: &str,
    from_file: Option<&Path>,
) -> Result<ExitCode> {
    let gates = config::load(project_root)?;
    let gate = gates.get(name)?;
    let rules = GateRules::compile(name, gate)?;
    let host = hostname()?;
    check_host_is_filename(&host)?;

    let fetched = results_json::load(uuid, from_file, project_root)?;
    let stored = &fetched.run;
    validate_run_for_gate(stored, name, gate, &host, project_root)?;
    if stored.outcome != Outcome::Completed {
        bail!(
            "run {} has outcome `{}`; only a completed run can be a baseline",
            short(&stored.uuid),
            stored.outcome.as_str()
        );
    }
    let projected = run::project(stored)?;
    if projected.failed_iterations > 0 {
        bail!(
            "run {}: {} of {} iterations reported harness failure; a baseline needs every \
             iteration to succeed",
            short(&stored.uuid),
            projected.failed_iterations,
            projected.iterations
        );
    }
    // Every metric the gate names must be present and scalar in the run, or
    // every later check against it would be unjudgeable.
    rules
        .evaluate(&projected.run, &projected.run)
        .context("run lacks a metric the gate reads")?;

    if stored.dirty {
        eprintln!(
            "WARNING: run {} was measured on a DIRTY tree at {}. Its commit does not describe \
             the code that produced these numbers. Prefer recording from a clean checkout.",
            short(&stored.uuid),
            short(&stored.commit)
        );
    }

    let snap = snapshot_path(project_root, name, &host);
    if snap.is_file() {
        let previous = results_json::from_file(&snap).map(|f| f.run.uuid);
        match previous {
            Ok(prev) if results_json::uuid_matches(&prev, &stored.uuid) => {
                println!(
                    "snapshot {} already holds this run; rewriting it",
                    snap.display()
                );
            }
            prev => {
                let prev =
                    prev.map_or_else(|_| "an unreadable run".to_owned(), |p| short(&p).to_owned());
                eprintln!(
                    "WARNING: gate `{name}` already has a baseline snapshot for host `{host}` \
                     ({prev}). Overwriting it re-anchors every baseline-relative rule onto \
                     this run's numbers."
                );
                let strict = rules.no_drift_metrics();
                if !strict.is_empty() {
                    eprintln!(
                        "WARNING: `{}` admit no drift at all. If this tree has regressed, \
                         re-recording blesses the regression and the gate goes blind to it. \
                         Re-record only from a tree you have independently confirmed good, \
                         and one gate at a time.",
                        strict.join("`, `")
                    );
                }
            }
        }
    }

    if let Some(dir) = snap.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let mut text = fetched.text.clone();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    std::fs::write(&snap, text).with_context(|| format!("write {}", snap.display()))?;
    println!("wrote baseline snapshot {} (commit it)", snap.display());

    println!(
        "Pin it in {} by REPLACING any existing `{host} = ...` key in this table (do not \
         insert a second line under the header; a duplicate key makes the file unparseable):",
        config::GATES_TOML
    );
    println!("    [gate.{name}.baseline]");
    println!("    {host} = \"{}\"", stored.uuid);
    if let Some(pinned) = gate.baseline.get(&host)
        && !results_json::uuid_matches(&stored.uuid, pinned)
    {
        println!(
            "Until you do, `gate check {name}` refuses: the current pin is {}.",
            short(pinned)
        );
    }
    Ok(ExitCode::SUCCESS)
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn snapshot_path(project_root: &Path, name: &str, host: &str) -> PathBuf {
    project_root
        .join(BASELINE_DIR)
        .join(name)
        .join(format!("{host}.json"))
}

fn check_host_is_filename(host: &str) -> Result<()> {
    if host.is_empty() || host.starts_with('.') || host.contains(['/', '\\', '\0']) {
        bail!("hostname `{host}` cannot name a snapshot file");
    }
    Ok(())
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// The host name as libc `gethostname` reports it, which is what brokkr
/// records in a run's `hostname`.
fn hostname() -> Result<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for `buf.len()` bytes and gethostname
    // writes at most that many.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("gethostname");
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    let host = std::str::from_utf8(&buf[..end])
        .context("hostname is not UTF-8")?
        .trim()
        .to_owned();
    if host.is_empty() {
        bail!("gethostname returned an empty name");
    }
    Ok(host)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn snapshot_paths_and_host_names() {
        let p = snapshot_path(Path::new("/r"), "g", "plantasjen");
        assert_eq!(p, Path::new("/r/tools/gate-baselines/g/plantasjen.json"));
        assert!(check_host_is_filename("plantasjen").is_ok());
        assert!(check_host_is_filename("../x").is_err());
        assert!(check_host_is_filename("").is_err());
    }

    #[test]
    fn short_is_char_safe() {
        assert_eq!(short("0123456789"), "01234567");
        assert_eq!(short("abc"), "abc");
        assert_eq!(short("ééééé"), "éééé");
    }

    #[test]
    fn hostname_is_nonempty() {
        assert!(!hostname().unwrap().is_empty());
    }
}
