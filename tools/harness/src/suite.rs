//! Service cohorts: `service --all [--filter X]` and `service DIR`.
//!
//! Stop-on-first-failure by default (`--keep-going` opts out), `-N` means
//! cohort cycles. Unlike brokkr, no mock is shared across the suite: each
//! fixture-declaring script's runtime starts its own saehrimnir.

use std::collections::HashMap;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context as _, Result};

use crate::artefacts::emit_clean_hint;
use crate::discover::{
    self, PreserveDataDir, SERVICE_SCRIPT_DIR, ScriptInfo, ScriptType, Selection,
};
use crate::project::{HarnessExe, MockPaths, artefact_parent};
use crate::run::{RunCtx, RunResult, RunSpec, run_one, test_id_for};
use crate::service::min_max_avg;
use crate::timing::format_ms;
use crate::{EXIT_FAIL, EXIT_INTERRUPTED, msg};

pub(crate) struct SuiteArgs<'a> {
    pub(crate) filter: Option<&'a str>,
    pub(crate) include_ignored: bool,
    pub(crate) keep_artefacts: bool,
    pub(crate) keep_going: bool,
    pub(crate) cycles: u32,
    /// Shown in the missing-binary refusal.
    pub(crate) invocation: &'a str,
}

struct CycleRun {
    cycle: u32,
    name: String,
    result: RunResult,
}

pub(crate) fn run_suite(project_root: &Path, args: &SuiteArgs<'_>) -> Result<ExitCode> {
    let all = discover::discover_at(&project_root.join(SERVICE_SCRIPT_DIR), ScriptType::Service)?;
    let total_discovered = all.len();
    let selection = select_suite(all, args.filter, args.include_ignored);
    if selection.runnable.is_empty() {
        msg(&format_empty_suite(
            total_discovered,
            selection.filtered_out,
            selection.skipped_ignored,
            args.filter,
        ));
        return Ok(ExitCode::SUCCESS);
    }
    let runnable = selection.runnable;

    // Fixture preflight before anything runs.
    let mut fixture_env: HashMap<String, Vec<(&'static str, String)>> = HashMap::new();
    if let Some(needy) = runnable.iter().find(|s| s.fixture.is_some()) {
        let paths = MockPaths::load(project_root).with_context(|| {
            format!(
                "service: script {} needs a mock fixture but the mock config is unusable",
                needy.name
            )
        })?;
        for script in &runnable {
            if let Some(fixture) = script.fixture.as_deref() {
                paths.fixture(fixture).with_context(|| {
                    format!(
                        "service: script {} declares fixture `{fixture}`",
                        script.name
                    )
                })?;
                fixture_env.insert(script.name.clone(), paths.env_pairs());
            }
        }
    }

    let exe = HarnessExe::from_env(args.invocation)?;
    let ctx = RunCtx::new(project_root, exe);
    msg(&format_suite_header(
        runnable.len(),
        selection.skipped_ignored,
        selection.filtered_out,
        args.filter,
        args.cycles,
    ));

    let parent = artefact_parent(project_root, "service");
    let total = runnable.len();
    let mut results: Vec<CycleRun> = Vec::new();
    let mut bailed = false;
    let mut interrupted = false;
    'cycles: for cycle in 1..=args.cycles {
        for (idx, script) in runnable.iter().enumerate() {
            if crate::signals::requested() {
                interrupted = true;
                break 'cycles;
            }
            let script_abs = script
                .path
                .canonicalize()
                .with_context(|| format!("canonicalize {}", script.path.display()))?;
            let test_id = test_id_for(&script_abs)?;
            let no_env = Vec::new();
            let extra_env = fixture_env.get(&script.name).unwrap_or(&no_env);
            let result = run_one(
                &ctx,
                &RunSpec {
                    artefact_parent: &parent,
                    test_id: &test_id,
                    script_abs: &script_abs,
                    keep_on_success: args.keep_artefacts
                        || script.preserve_data_dir == PreserveDataDir::OnSuccessToo,
                    ceiling: script.ceiling,
                    extra_env,
                },
            )?;
            msg(&format_suite_iter_line(
                cycle,
                args.cycles,
                idx + 1,
                total,
                &script.name,
                &result,
            ));
            let stop = !result.succeeded && !args.keep_going;
            interrupted = result.interrupted;
            results.push(CycleRun {
                cycle,
                name: script.name.clone(),
                result,
            });
            if interrupted {
                break 'cycles;
            }
            if stop {
                bailed = true;
                break 'cycles;
            }
        }
    }

    if interrupted {
        let passed = results.iter().filter(|r| r.result.succeeded).count();
        msg(&format!(
            "suite: interrupted after {} runs ({passed} passed)",
            results.len()
        ));
        emit_clean_hint();
        return Ok(ExitCode::from(EXIT_INTERRUPTED));
    }
    msg(&format_suite_summary(&results, total, args.cycles, bailed));
    if results.iter().any(|r| !r.result.succeeded) {
        emit_clean_hint();
        Ok(ExitCode::from(EXIT_FAIL))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

/// Resolve a directory under the service script root to a substring
/// filter: the relative path plus a trailing `/` (so `t1` cannot match
/// `t1abc`), or empty for the root itself.
pub(crate) fn directory_filter(project_root: &Path, dir: &Path) -> Result<String> {
    let canon = dir.canonicalize().with_context(|| {
        format!(
            "service: failed to canonicalize directory {}",
            dir.display()
        )
    })?;
    let script_root = project_root.join(SERVICE_SCRIPT_DIR);
    let root_canon = script_root.canonicalize().with_context(|| {
        format!(
            "service: failed to canonicalize script root {}. Is the harness directory present?",
            script_root.display()
        )
    })?;
    let rel = canon.strip_prefix(&root_canon).map_err(|_| {
        anyhow::anyhow!(
            "service: directory {} is not under {}",
            dir.display(),
            script_root.display()
        )
    })?;
    let mut filter = rel.to_string_lossy().into_owned();
    if !filter.is_empty() && !filter.ends_with('/') {
        filter.push('/');
    }
    Ok(filter)
}

struct SuiteSelection {
    runnable: Vec<ScriptInfo>,
    skipped_ignored: usize,
    filtered_out: usize,
}

fn select_suite(
    scripts: Vec<ScriptInfo>,
    filter: Option<&str>,
    include_ignored: bool,
) -> SuiteSelection {
    let mut sel = SuiteSelection {
        runnable: Vec::new(),
        skipped_ignored: 0,
        filtered_out: 0,
    };
    for script in scripts {
        if !filter.is_none_or(|f| script.name.contains(f)) {
            sel.filtered_out += 1;
        } else if !include_ignored && script.selection == Selection::Skip {
            sel.skipped_ignored += 1;
        } else {
            sel.runnable.push(script);
        }
    }
    sel
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn format_suite_header(
    runnable: usize,
    skipped_ignored: usize,
    filtered_out: usize,
    filter: Option<&str>,
    cycles: u32,
) -> String {
    let mut head = format!("suite: {runnable} script{}", plural(runnable));
    if cycles > 1 {
        let total_runs = u64::try_from(runnable).unwrap_or(u64::MAX) * u64::from(cycles);
        head = format!("{head} x {cycles} cycles ({total_runs} runs)");
    }
    let mut parts = vec![head];
    if let Some(f) = filter {
        parts.push(format!("filter=\"{f}\""));
    }
    if skipped_ignored > 0 {
        parts.push(format!("{skipped_ignored} ignored"));
    }
    if filtered_out > 0 && filter.is_some() {
        parts.push(format!("{filtered_out} filtered out"));
    }
    parts.join(", ")
}

fn format_empty_suite(
    total_discovered: usize,
    filtered_out: usize,
    skipped_ignored: usize,
    filter: Option<&str>,
) -> String {
    if total_discovered == 0 {
        return format!("no service-harness scripts found under {SERVICE_SCRIPT_DIR}/");
    }
    if let Some(f) = filter {
        if filtered_out == total_discovered {
            return format!("filter \"{f}\" matched no scripts ({total_discovered} discovered)");
        }
        if skipped_ignored > 0 {
            return format!(
                "filter \"{f}\" matched {skipped_ignored} script{} but all are ignored \
                 (use --include-ignored to run them)",
                plural(skipped_ignored)
            );
        }
    }
    if skipped_ignored == total_discovered {
        return format!(
            "all {total_discovered} discovered script{} are ignored (use --include-ignored to run them)",
            plural(total_discovered)
        );
    }
    "no scripts to run".to_owned()
}

fn format_suite_iter_line(
    cycle: u32,
    cycles: u32,
    pos: usize,
    total: usize,
    name: &str,
    result: &RunResult,
) -> String {
    let prefix = if cycles > 1 {
        format!("[cycle {cycle}/{cycles}][{pos}/{total}]")
    } else {
        format!("[{pos}/{total}]")
    };
    if result.succeeded {
        format!("{prefix} PASS {name} in {}", format_ms(result.elapsed_ms))
    } else {
        format!(
            "{prefix} FAIL {name} {} in {} (artefacts: {})",
            result.label,
            format_ms(result.elapsed_ms),
            result.artefact_display()
        )
    }
}

fn format_suite_summary(results: &[CycleRun], total: usize, cycles: u32, bailed: bool) -> String {
    if cycles <= 1 {
        return format_single_cycle_summary(results, total, bailed);
    }
    let pass_count = results.iter().filter(|r| r.result.succeeded).count();
    let fail_count = results.len() - pass_count;
    let cohort_total = u64::try_from(total).unwrap_or(u64::MAX) * u64::from(cycles);
    let mut head = if fail_count == 0 {
        let times: Vec<u128> = results.iter().map(|r| r.result.elapsed_ms).collect();
        let (min, max, avg) = min_max_avg(&times);
        format!(
            "soak: {pass_count}/{cohort_total} cohort runs passed across {cycles} cycles \
             (min {}, max {}, avg {})",
            format_ms(min),
            format_ms(max),
            format_ms(avg)
        )
    } else if bailed && let Some(first) = results.iter().find(|r| !r.result.succeeded) {
        format!(
            "soak: stopped at cycle {}/{cycles} {} ({pass_count} passed, {fail_count} failed)",
            first.cycle, first.name
        )
    } else {
        format!(
            "soak: {pass_count}/{cohort_total} cohort runs passed, {fail_count} failed across {cycles} cycles"
        )
    };
    // Per-script totals in cohort order, so failing scripts are not
    // scattered by a name sort.
    let mut order: Vec<&str> = Vec::new();
    let mut stats: HashMap<&str, (u32, u32)> = HashMap::new();
    for r in results {
        let entry = stats.entry(r.name.as_str()).or_insert_with(|| {
            order.push(r.name.as_str());
            (0, 0)
        });
        entry.1 += 1;
        if r.result.succeeded {
            entry.0 += 1;
        }
    }
    let width = order.iter().copied().map(str::len).max().unwrap_or(0);
    head.push_str("\n  per-script totals:");
    for name in &order {
        let (pass, runs) = stats.get(name).copied().unwrap_or_default();
        let marker = if pass == runs { " " } else { "!" };
        head.push_str(&format!("\n    {marker} {name:<width$}  {pass}/{runs}"));
    }
    head
}

fn format_single_cycle_summary(results: &[CycleRun], total: usize, bailed: bool) -> String {
    let pass_times: Vec<u128> = results
        .iter()
        .filter_map(|r| r.result.succeeded.then_some(r.result.elapsed_ms))
        .collect();
    let fail_names: Vec<&str> = results
        .iter()
        .filter_map(|r| (!r.result.succeeded).then_some(r.name.as_str()))
        .collect();
    let pass_count = pass_times.len();
    let fail_count = fail_names.len();
    if fail_names.is_empty() {
        let (min, max, avg) = min_max_avg(&pass_times);
        format!(
            "suite: {pass_count}/{total} passed (min {}, max {}, avg {})",
            format_ms(min),
            format_ms(max),
            format_ms(avg)
        )
    } else if bailed {
        format!(
            "suite: stopped at {} ({pass_count} passed, {fail_count} failed)",
            fail_names[0]
        )
    } else {
        format!(
            "suite: {pass_count}/{total} passed, {fail_count} failed ({})",
            fail_names.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;
    use crate::service::tests::{fail, pass};

    fn info(name: &str, selection: Selection) -> ScriptInfo {
        ScriptInfo {
            name: name.to_owned(),
            path: PathBuf::from(format!("{name}.lua")),
            description: None,
            selection,
            ceiling: Duration::from_secs(60),
            preserve_data_dir: PreserveDataDir::OnFailureOnly,
            fixture: None,
            protocol: None,
        }
    }

    fn names(sel: &SuiteSelection) -> Vec<&str> {
        sel.runnable.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn selection_filters_then_skips_ignored() {
        let scripts = vec![
            info("t1/journal", Selection::Run),
            info("t1/wedge", Selection::Skip),
            info("boot/ping", Selection::Run),
        ];
        let sel = select_suite(scripts.clone(), Some("t1/"), false);
        assert_eq!(names(&sel), vec!["t1/journal"]);
        assert_eq!((sel.skipped_ignored, sel.filtered_out), (1, 1));
        let sel = select_suite(scripts, None, true);
        assert_eq!(sel.runnable.len(), 3);
    }

    #[test]
    fn empty_suite_messages() {
        assert_eq!(
            format_empty_suite(0, 0, 0, None),
            format!("no service-harness scripts found under {SERVICE_SCRIPT_DIR}/")
        );
        assert_eq!(
            format_empty_suite(5, 5, 0, Some("nope")),
            "filter \"nope\" matched no scripts (5 discovered)"
        );
        assert_eq!(
            format_empty_suite(3, 1, 2, Some("t1/")),
            "filter \"t1/\" matched 2 scripts but all are ignored (use --include-ignored to run them)"
        );
        assert_eq!(
            format_empty_suite(4, 0, 4, None),
            "all 4 discovered scripts are ignored (use --include-ignored to run them)"
        );
    }

    #[test]
    fn headers_and_iter_lines() {
        assert_eq!(format_suite_header(1, 0, 0, None, 1), "suite: 1 script");
        assert_eq!(
            format_suite_header(2, 1, 5, Some("t1/"), 1),
            "suite: 2 scripts, filter=\"t1/\", 1 ignored, 5 filtered out"
        );
        assert_eq!(
            format_suite_header(11, 0, 0, None, 50),
            "suite: 11 scripts x 50 cycles (550 runs)"
        );
        assert_eq!(
            format_suite_iter_line(1, 1, 2, 7, "t1/journal", &pass(412)),
            "[2/7] PASS t1/journal in 412ms"
        );
        assert_eq!(
            format_suite_iter_line(7, 50, 3, 7, "boot/ping", &fail(380, "exit=1", "/r")),
            "[cycle 7/50][3/7] FAIL boot/ping exit=1 in 380ms (artefacts: /r)"
        );
    }

    fn cr(cycle: u32, name: &str, result: RunResult) -> CycleRun {
        CycleRun {
            cycle,
            name: name.to_owned(),
            result,
        }
    }

    #[test]
    fn single_cycle_summaries() {
        let ok = vec![cr(1, "a", pass(400)), cr(1, "b", pass(600))];
        assert_eq!(
            format_suite_summary(&ok, 2, 1, false),
            "suite: 2/2 passed (min 400ms, max 600ms, avg 500ms)"
        );
        let stopped = vec![
            cr(1, "alpha", pass(400)),
            cr(1, "beta", fail(1, "exit=1", "/r")),
        ];
        assert_eq!(
            format_suite_summary(&stopped, 5, 1, true),
            "suite: stopped at beta (1 passed, 1 failed)"
        );
        assert_eq!(
            format_suite_summary(&stopped, 2, 1, false),
            "suite: 1/2 passed, 1 failed (beta)"
        );
    }

    #[test]
    fn soak_summary_lists_per_script_totals() {
        let results = vec![
            cr(1, "alpha", pass(400)),
            cr(1, "beta", pass(500)),
            cr(2, "alpha", pass(410)),
            cr(2, "beta", fail(380, "exit=1", "/r")),
        ];
        let s = format_suite_summary(&results, 2, 50, true);
        assert!(
            s.starts_with("soak: stopped at cycle 2/50 beta (3 passed, 1 failed)"),
            "{s}"
        );
        assert!(s.contains("\n      alpha  2/2"), "{s}");
        assert!(s.contains("\n    ! beta   1/2"), "{s}");
        let s = format_suite_summary(&results, 2, 3, false);
        assert!(
            s.starts_with("soak: 3/6 cohort runs passed, 1 failed across 3 cycles"),
            "{s}"
        );
    }

    #[test]
    fn directory_filter_is_relative_with_trailing_slash() {
        let root = crate::test_scratch::scratch("suite", "dirfilter");
        let t1 = root.join(SERVICE_SCRIPT_DIR).join("t1");
        std::fs::create_dir_all(&t1).unwrap();
        assert_eq!(directory_filter(&root, &t1).unwrap(), "t1/");
        assert_eq!(
            directory_filter(&root, &root.join(SERVICE_SCRIPT_DIR)).unwrap(),
            ""
        );
        assert!(directory_filter(&root, &root).is_err());
    }
}
