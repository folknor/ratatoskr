//! `harness service`: list, one script (optionally soaked with `-N`), a
//! directory cohort, or `--all`.

use std::num::NonZeroU32;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::{ArgGroup, Args};

use crate::artefacts::emit_clean_hint;
use crate::discover::{self, PreserveDataDir, SERVICE_SCRIPT_DIR, ScriptType};
use crate::project::{HarnessExe, MockPaths, artefact_parent};
use crate::run::{RunCtx, RunResult, RunSpec, run_one, test_id_for};
use crate::suite::{SuiteArgs, directory_filter, run_suite};
use crate::timing::format_ms;
use crate::{EXIT_FAIL, EXIT_INTERRUPTED, msg};

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("service_target").args(["script", "all"])))]
pub(crate) struct ServiceCmd {
    /// Path to a Lua test script, or a directory under
    /// `crates/app/tests/service-harness/` to run as a cohort.
    /// Omit to list the discovered scripts.
    pub(crate) script: Option<String>,

    /// Run every discovered script in sequence. Mutually exclusive with SCRIPT.
    #[arg(long, conflicts_with = "script")]
    pub(crate) all: bool,

    /// Substring filter against the script's relative name (e.g. `t1/`).
    /// Only meaningful with `--all`; a SCRIPT directory scopes the same way.
    #[arg(long, value_name = "SUBSTRING", requires = "all")]
    pub(crate) filter: Option<String>,

    /// Include scripts marked `expected: ignored` in the frontmatter.
    #[arg(long, requires = "all")]
    pub(crate) include_ignored: bool,

    /// Preserve the artefact directory even on success.
    #[arg(long, requires = "service_target")]
    pub(crate) keep_artefacts: bool,

    /// Repeat count. For a single script: iterations (each gets its own
    /// `run-N/`). For a directory or `--all`: cohort cycles.
    #[arg(
        short = 'N',
        long = "repeat",
        default_value_t = NonZeroU32::MIN,
        value_name = "COUNT",
        requires = "service_target"
    )]
    pub(crate) repeat: NonZeroU32,

    /// Keep going after a failed iteration. Default stops on the first
    /// failure so the artefact dir lands fast for triage.
    #[arg(long, requires = "service_target")]
    pub(crate) keep_going: bool,
}

pub(crate) fn run(cmd: &ServiceCmd, project_root: &Path) -> Result<ExitCode> {
    if cmd.all {
        return run_suite(
            project_root,
            &SuiteArgs {
                filter: cmd.filter.as_deref(),
                include_ignored: cmd.include_ignored,
                keep_artefacts: cmd.keep_artefacts,
                keep_going: cmd.keep_going,
                cycles: cmd.repeat.get(),
                invocation: "service --all",
            },
        );
    }
    let Some(script) = cmd.script.as_deref() else {
        list(project_root)?;
        return Ok(ExitCode::SUCCESS);
    };
    let script_path = Path::new(script);
    if !script_path.exists() {
        bail!("service: script not found: {script}");
    }
    if script_path.is_dir() {
        // Directory form: sugar for `--all --filter <rel>/`. Ignored scripts
        // stay skipped; `--all --include-ignored` is the way to soak them.
        let filter = directory_filter(project_root, script_path)?;
        return run_suite(
            project_root,
            &SuiteArgs {
                filter: Some(&filter),
                include_ignored: false,
                keep_artefacts: cmd.keep_artefacts,
                keep_going: cmd.keep_going,
                cycles: cmd.repeat.get(),
                invocation: "service DIR",
            },
        );
    }
    if !script_path.is_file() {
        bail!("service: script path is not a regular file: {script}");
    }
    single(project_root, script, cmd)
}

fn list(project_root: &Path) -> Result<()> {
    let scripts =
        discover::discover_at(&project_root.join(SERVICE_SCRIPT_DIR), ScriptType::Service)?;
    if scripts.is_empty() {
        msg(&format!(
            "no service-harness scripts found under {SERVICE_SCRIPT_DIR}/"
        ));
        return Ok(());
    }
    println!("  {:<40} {:<10} Description", "Name", "Expected");
    println!("  {}", "-".repeat(78));
    for s in &scripts {
        println!(
            "  {:<40} {:<10} {}",
            s.name,
            s.selection.as_str(),
            s.description.as_deref().unwrap_or("-"),
        );
    }
    Ok(())
}

fn single(project_root: &Path, script: &str, cmd: &ServiceCmd) -> Result<ExitCode> {
    let script_abs = Path::new(script)
        .canonicalize()
        .with_context(|| format!("service: canonicalize script path {script}"))?;
    let test_id = test_id_for(&script_abs)?;
    let parsed = discover::parse_script(&script_abs, &test_id, ScriptType::Service)
        .with_context(|| format!("service: failed to read script {script}"))?;
    let keep_on_success =
        cmd.keep_artefacts || parsed.preserve_data_dir == PreserveDataDir::OnSuccessToo;
    let extra_env = match parsed.fixture.as_deref() {
        Some(fixture) => fixture_env(project_root, &test_id, fixture)?,
        None => Vec::new(),
    };
    let exe = HarnessExe::from_env(&format!("service {script}"))?;
    let ctx = RunCtx::new(project_root, exe);
    let parent = artefact_parent(project_root, "service");
    let spec = RunSpec {
        artefact_parent: &parent,
        test_id: &test_id,
        script_abs: &script_abs,
        keep_on_success,
        ceiling: parsed.ceiling,
        extra_env: &extra_env,
    };
    let repeat = cmd.repeat.get();
    if repeat == 1 {
        msg(&format!(
            "running {test_id} against {}",
            ctx.exe.binary.display()
        ));
        let result = run_one(&ctx, &spec)?;
        if result.succeeded {
            msg(&format!("PASS in {}", format_ms(result.elapsed_ms)));
            return Ok(ExitCode::SUCCESS);
        }
        msg(&format!(
            "{} {} in {} (artefacts: {})",
            if result.interrupted {
                "INTERRUPTED"
            } else {
                "FAIL"
            },
            result.label,
            format_ms(result.elapsed_ms),
            result.artefact_display()
        ));
        emit_clean_hint();
        let code = if result.interrupted {
            EXIT_INTERRUPTED
        } else {
            EXIT_FAIL
        };
        return Ok(ExitCode::from(code));
    }

    msg(&format!(
        "running {test_id} against {} (-N {repeat}{})",
        ctx.exe.binary.display(),
        if cmd.keep_going { ", --keep-going" } else { "" }
    ));
    let mut results: Vec<(u32, RunResult)> = Vec::new();
    for iter in 1..=repeat {
        if crate::signals::requested() {
            break;
        }
        let result = run_one(&ctx, &spec)?;
        msg(&format_iter_line(iter, repeat, &result));
        let interrupted = result.interrupted;
        let stop = !result.succeeded && !cmd.keep_going;
        results.push((iter, result));
        if interrupted || stop {
            break;
        }
    }
    if crate::signals::requested() {
        msg(&format!(
            "soak: interrupted after {} of {repeat} iterations",
            results.len()
        ));
        emit_clean_hint();
        return Ok(ExitCode::from(EXIT_INTERRUPTED));
    }
    msg(&format_soak_summary(&results, repeat));
    if results.iter().any(|(_, r)| !r.succeeded) {
        emit_clean_hint();
        Ok(ExitCode::from(EXIT_FAIL))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

/// Validate a fixture-declaring script's mock config up front and return the
/// env the runtime needs to start the mock itself.
pub(crate) fn fixture_env(
    project_root: &Path,
    script_name: &str,
    fixture: &str,
) -> Result<Vec<(&'static str, String)>> {
    let paths = MockPaths::load(project_root).with_context(|| {
        format!(
            "service: script {script_name} needs a mock fixture but the mock config is unusable"
        )
    })?;
    paths
        .fixture(fixture)
        .with_context(|| format!("service: script {script_name} declares fixture `{fixture}`"))?;
    Ok(paths.env_pairs())
}

pub(crate) fn format_iter_line(iter: u32, total: u32, result: &RunResult) -> String {
    if result.succeeded {
        format!(
            "iter {iter}/{total}: PASS in {}",
            format_ms(result.elapsed_ms)
        )
    } else {
        format!(
            "iter {iter}/{total}: FAIL {} in {} (artefacts: {})",
            result.label,
            format_ms(result.elapsed_ms),
            result.artefact_display()
        )
    }
}

/// All passed: `soak: N/total passed (min, max, avg)`. Stopped early:
/// `soak: stopped at iter F/total (P passed, 1 failed)`. Keep-going:
/// `soak: P/total passed, F failed (iters i, j)`.
pub(crate) fn format_soak_summary(results: &[(u32, RunResult)], total: u32) -> String {
    let pass_times: Vec<u128> = results
        .iter()
        .filter_map(|(_, r)| r.succeeded.then_some(r.elapsed_ms))
        .collect();
    let fail_iters: Vec<u32> = results
        .iter()
        .filter_map(|(i, r)| (!r.succeeded).then_some(*i))
        .collect();
    let pass_count = pass_times.len();
    let fail_count = fail_iters.len();
    let ran = u32::try_from(results.len()).unwrap_or(u32::MAX);
    if fail_iters.is_empty() {
        let (min, max, avg) = min_max_avg(&pass_times);
        format!(
            "soak: {pass_count}/{total} passed (min {}, max {}, avg {})",
            format_ms(min),
            format_ms(max),
            format_ms(avg)
        )
    } else if ran < total {
        format!(
            "soak: stopped at iter {}/{total} ({pass_count} passed, {fail_count} failed)",
            fail_iters[0]
        )
    } else {
        let iters = fail_iters
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        format!("soak: {pass_count}/{total} passed, {fail_count} failed (iters {iters})")
    }
}

pub(crate) fn min_max_avg(times: &[u128]) -> (u128, u128, u128) {
    let min = times.iter().min().copied().unwrap_or(0);
    let max = times.iter().max().copied().unwrap_or(0);
    let avg = match u128::try_from(times.len()) {
        Ok(0) | Err(_) => 0,
        Ok(n) => times.iter().sum::<u128>() / n,
    };
    (min, max, avg)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    use super::*;

    pub(crate) fn pass(elapsed_ms: u128) -> RunResult {
        RunResult {
            succeeded: true,
            interrupted: false,
            elapsed_ms,
            label: "exit=0".into(),
            artefact_path: None,
        }
    }

    pub(crate) fn fail(elapsed_ms: u128, label: &str, dir: &str) -> RunResult {
        RunResult {
            succeeded: false,
            interrupted: false,
            elapsed_ms,
            label: label.into(),
            artefact_path: Some(PathBuf::from(dir)),
        }
    }

    #[test]
    fn iter_lines() {
        assert_eq!(
            format_iter_line(7, 200, &pass(412)),
            "iter 7/200: PASS in 412ms"
        );
        assert_eq!(
            format_iter_line(12, 200, &fail(380, "exit=1", "/r/run-12")),
            "iter 12/200: FAIL exit=1 in 380ms (artefacts: /r/run-12)"
        );
    }

    #[test]
    fn soak_summaries() {
        let all = vec![(1, pass(400)), (2, pass(500)), (3, pass(600))];
        assert_eq!(
            format_soak_summary(&all, 3),
            "soak: 3/3 passed (min 400ms, max 600ms, avg 500ms)"
        );
        let stopped = vec![
            (1, pass(400)),
            (2, pass(420)),
            (3, fail(380, "exit=1", "/r")),
        ];
        assert_eq!(
            format_soak_summary(&stopped, 10),
            "soak: stopped at iter 3/10 (2 passed, 1 failed)"
        );
        let kept = vec![
            (1, pass(400)),
            (2, fail(380, "exit=1", "/r")),
            (3, pass(410)),
            (4, fail(420, "signal=11", "/r")),
            (5, pass(415)),
        ];
        assert_eq!(
            format_soak_summary(&kept, 5),
            "soak: 3/5 passed, 2 failed (iters 2, 4)"
        );
        let none = vec![
            (1, fail(400, "exit=1", "/r")),
            (2, fail(450, "exit=1", "/r")),
        ];
        assert_eq!(
            format_soak_summary(&none, 2),
            "soak: 0/2 passed, 2 failed (iters 1, 2)"
        );
    }
}
