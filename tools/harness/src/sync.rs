//! `harness sync`: list, one script, or `--all`.
//!
//! Every sync script declares a fixture. The app's Lua runtime starts and
//! stops saehrimnir itself; this tool validates the mock config and the
//! fixture up front, hands the runtime the mock binary and fixture dir, and
//! owns the artefact dir. Artefact layout per run:
//!
//! ```text
//! target/harness-runs/sync/<test>/run-N/      RATATOSKR_HARNESS_ARTEFACT_DIR
//!     run.toml, <script>.lua, binary-stdout.log, binary-stderr.log
//!     mock/                               written by the runtime
//!     ...                                 other runtime artefacts
//! ```
//!
//! brokkr used `run-N/harness/` for the harness half and `run-N/mock/` for
//! the mock half. With the runtime placing its mock output in
//! `ARTEFACT_DIR/mock/`, pointing `ARTEFACT_DIR` at `run-N/` keeps `mock/`
//! exactly where it was; the harness files move up one level.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::Args;

use crate::artefacts::emit_clean_hint;
use crate::discover::{self, SYNC_SCRIPT_DIR, ScriptInfo, ScriptType, Selection};
use crate::project::{HarnessExe, MockPaths, artefact_parent};
use crate::run::{RunCtx, RunResult, RunSpec, run_one, test_id_for};
use crate::timing::format_ms;
use crate::{EXIT_FAIL, EXIT_INTERRUPTED, msg};

#[derive(Debug, Args)]
pub(crate) struct SyncCmd {
    /// Path to a sync-test `.lua` script (frontmatter must declare
    /// `-- fixture: <NAME>`). Omit to list the discovered scripts.
    pub(crate) script: Option<String>,

    /// Run every discovered script, in discovery order, reporting each.
    /// Keeps going past a failure and exits non-zero if any failed.
    #[arg(long, conflicts_with = "script")]
    pub(crate) all: bool,

    /// Substring filter against the script's discovered name. Only with `--all`.
    #[arg(long, value_name = "SUBSTRING", requires = "all")]
    pub(crate) filter: Option<String>,

    /// Include scripts whose frontmatter says `expected: ignored`.
    #[arg(long, requires = "all")]
    pub(crate) include_ignored: bool,

    /// Preserve the artefact directory even on success.
    #[arg(long)]
    pub(crate) keep_artefacts: bool,
}

/// A sync script resolved before anything runs.
struct Resolved {
    name: String,
    script_abs: PathBuf,
    test_id: String,
    fixture: String,
    info: ScriptInfo,
}

pub(crate) fn run(cmd: &SyncCmd, project_root: &Path) -> Result<ExitCode> {
    let dir = project_root.join(SYNC_SCRIPT_DIR);
    if cmd.all {
        return run_all(cmd, project_root, &dir);
    }
    let Some(script) = cmd.script.as_deref() else {
        list(&dir)?;
        return Ok(ExitCode::SUCCESS);
    };
    let script_path = Path::new(script);
    if !script_path.is_file() {
        bail!("sync: script not found or not a file: {script}");
    }
    let stem = test_id_for(script_path)?;
    let info = discover::parse_script(script_path, &stem, ScriptType::Sync)
        .context("sync: parse script")?;
    let mock = MockPaths::load(project_root).context("sync")?;
    let resolved = resolve(info, &mock)?;
    let exe = HarnessExe::from_env(&format!("sync {script}"))?;
    let ctx = RunCtx::new(project_root, exe);

    msg(&format!(
        "running {} (fixture: {})",
        resolved.test_id, resolved.fixture
    ));
    let result = run_resolved(&ctx, &resolved, &mock, cmd.keep_artefacts)?;
    if result.succeeded {
        msg(&format!("PASS in {}", format_ms(result.elapsed_ms)));
        return Ok(ExitCode::SUCCESS);
    }
    let verdict = if result.interrupted {
        "INTERRUPTED"
    } else {
        "FAIL"
    };
    msg(&format!(
        "{verdict} in {}: {}",
        format_ms(result.elapsed_ms),
        result.label
    ));
    msg(&format!(
        "artefacts preserved at {}",
        result.artefact_display()
    ));
    emit_clean_hint();
    Ok(ExitCode::from(if result.interrupted {
        EXIT_INTERRUPTED
    } else {
        EXIT_FAIL
    }))
}

fn list(dir: &Path) -> Result<()> {
    let scripts = discover::discover_at(dir, ScriptType::Sync)?;
    if scripts.is_empty() {
        msg(&format!(
            "no sync-test scripts found under {}",
            dir.display()
        ));
        return Ok(());
    }
    println!(
        "  {:<32} {:<10} {:<14} {:<10} Description",
        "Name", "Expected", "Fixture", "Protocol"
    );
    println!("  {}", "-".repeat(78));
    for s in &scripts {
        println!(
            "  {:<32} {:<10} {:<14} {:<10} {}",
            s.name,
            s.selection.as_str(),
            s.fixture.as_deref().unwrap_or("-"),
            s.protocol.as_deref().unwrap_or("-"),
            s.description.as_deref().unwrap_or("-"),
        );
    }
    Ok(())
}

fn resolve(info: ScriptInfo, mock: &MockPaths) -> Result<Resolved> {
    let script_abs = info
        .path
        .canonicalize()
        .context("sync: canonicalize script")?;
    let test_id = test_id_for(&script_abs)?;
    let Some(fixture) = info.fixture.clone() else {
        bail!("sync: script {} declares no fixture", info.name);
    };
    mock.fixture(&fixture)
        .with_context(|| format!("sync: script {}", info.name))?;
    Ok(Resolved {
        name: info.name.clone(),
        script_abs,
        test_id,
        fixture,
        info,
    })
}

fn run_resolved(
    ctx: &RunCtx,
    resolved: &Resolved,
    mock: &MockPaths,
    keep_artefacts: bool,
) -> Result<RunResult> {
    let parent = artefact_parent(&ctx.project_root, "sync");
    // brokkr's sync ignored `preserve_data_dir`; honouring it here matches
    // the documented frontmatter contract for every script.
    let keep_on_success = keep_artefacts
        || resolved.info.preserve_data_dir == discover::PreserveDataDir::OnSuccessToo;
    run_one(
        ctx,
        &RunSpec {
            artefact_parent: &parent,
            test_id: &resolved.test_id,
            script_abs: &resolved.script_abs,
            keep_on_success,
            ceiling: resolved.info.ceiling,
            extra_env: &mock.env_pairs(),
        },
    )
}

/// Keep-going by default: a sync cohort exists to say what is broken, and
/// each script owns its own artefact dir. An empty discovery or selection
/// is a refusal, not a vacuous pass.
fn run_all(cmd: &SyncCmd, project_root: &Path, dir: &Path) -> Result<ExitCode> {
    let scripts = discover::discover_at(dir, ScriptType::Sync)?;
    if scripts.is_empty() {
        bail!(
            "sync --all: no sync-test scripts found under {}",
            dir.display()
        );
    }
    let discovered = scripts.len();
    let selected: Vec<ScriptInfo> = scripts
        .into_iter()
        .filter(|s| cmd.filter.as_deref().is_none_or(|f| s.name.contains(f)))
        .filter(|s| cmd.include_ignored || s.selection != Selection::Skip)
        .collect();
    if selected.is_empty() {
        bail!(
            "sync --all: no scripts matched (filter: {}, {discovered} discovered)",
            cmd.filter.as_deref().unwrap_or("none")
        );
    }
    let mock = MockPaths::load(project_root).context("sync")?;
    let resolved = selected
        .into_iter()
        .map(|info| resolve(info, &mock))
        .collect::<Result<Vec<_>>>()?;
    let exe = HarnessExe::from_env("sync --all")?;
    let ctx = RunCtx::new(project_root, exe);
    let total = resolved.len();
    msg(&format!(
        "sync cohort: {total} script{}",
        if total == 1 { "" } else { "s" }
    ));

    let mut failures: Vec<&str> = Vec::new();
    let mut any_preserved = false;
    let mut interrupted_at = None;
    for (idx, script) in resolved.iter().enumerate() {
        // Keep-going covers script failures, not an interrupt: continuing
        // would start every remaining script only to kill it at once.
        if crate::signals::requested() {
            interrupted_at = Some(idx);
            break;
        }
        let result = run_resolved(&ctx, script, &mock, cmd.keep_artefacts)?;
        if result.succeeded {
            msg(&format!(
                "{}: PASS in {}",
                script.name,
                format_ms(result.elapsed_ms)
            ));
            continue;
        }
        let verdict = if result.interrupted {
            "INTERRUPTED"
        } else {
            "FAIL"
        };
        msg(&format!(
            "{}: {verdict} in {} - {}",
            script.name,
            format_ms(result.elapsed_ms),
            result.label
        ));
        if result.artefact_path.is_some() {
            msg(&format!(
                "  artefacts preserved at {}",
                result.artefact_display()
            ));
            any_preserved = true;
        }
        if result.interrupted {
            interrupted_at = Some(idx);
            break;
        }
        failures.push(script.name.as_str());
    }
    if any_preserved {
        emit_clean_hint();
    }
    if let Some(idx) = interrupted_at {
        msg(&format!(
            "sync cohort: interrupted at script {}/{total} ({} passed, {} failed before it)",
            idx + 1,
            idx - failures.len(),
            failures.len()
        ));
        return Ok(ExitCode::from(EXIT_INTERRUPTED));
    }
    let passed = total - failures.len();
    msg(&format!("sync cohort: {passed}/{total} passed"));
    if failures.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    msg(&format!(
        "sync --all: {} of {total} failed: {}",
        failures.len(),
        failures.join(", ")
    ));
    Ok(ExitCode::from(EXIT_FAIL))
}
