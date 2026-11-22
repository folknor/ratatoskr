//! Projecting a stored bench run onto the gate's scalar view, and checking
//! that two runs measured the same thing.
//!
//! Best-of-N: brokkr's old sync gate kept the iteration with the shortest
//! `SYNC_START`..`SYNC_END` marker span. The stored run's `result_iteration`
//! is brokkr's generic pick, the fastest *wall* time, which includes Service
//! spawn and mock setup and so can disagree with the span. The gate therefore
//! ignores `result_iteration` and selects on `record.elapsed_ms`, which the
//! bench script sets to the marker span when the harness emitted one and to
//! the harness wall otherwise.
//!
//! Success: brokkr's old gate only ever saw runs in which every iteration
//! exited 0 (a failed iteration aborted before the gate row was written), so
//! `success` and `exit_code` were constants. Here a failed harness run still
//! completes its bench iteration, so the projection reproduces "every
//! iteration must succeed" explicitly: `success` is 1 only when every
//! iteration recorded success, and `exit_code` is the first non-zero exit
//! across iterations (0 when all were clean). The best iteration is chosen
//! among successful iterations, so a fast crash cannot become the sample the
//! timing and meta rules read; if none succeeded, among all of them.

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value};

use super::results_json::{Iteration, StoredRun};
use super::rules::GateRun;

/// The child whose sidecar supplies `sidecar.*` metrics.
pub const MEASURED_PROGRAM: &str = "ratatoskr";

/// The bench name gate runs must come from.
pub const SYNC_BENCH: &str = "sync";

/// One iteration's harness-level facts, read from its `record`.
#[derive(Debug, Clone)]
pub struct IterFacts<'a> {
    pub iteration: &'a Iteration,
    pub elapsed_ms: f64,
    pub success: bool,
    pub exit_code: i64,
    pub marker_span: bool,
    pub meta: Map<String, Value>,
}

pub fn iter_facts(it: &Iteration) -> Result<IterFacts<'_>> {
    let record = it
        .record
        .as_ref()
        .ok_or_else(|| anyhow!("iteration {} stored no record", it.index))?;
    let num = |key: &str| {
        record
            .get(key)
            .and_then(Value::as_f64)
            .ok_or_else(|| anyhow!("iteration {} record has no numeric `{key}`", it.index))
    };
    let elapsed_ms = num("elapsed_ms")?;
    let success = num("success")? != 0.0;
    let exit_code = record
        .get("exit_code")
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow!("iteration {} record has no integer `exit_code`", it.index))?;
    let marker_span = record
        .get("marker_span")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let meta = match record.get("meta") {
        Some(Value::Object(m)) => m.clone(),
        None | Some(Value::Null) => Map::new(),
        Some(_) => bail!("iteration {} record `meta` is not a JSON object", it.index),
    };
    Ok(IterFacts {
        iteration: it,
        elapsed_ms,
        success,
        exit_code,
        marker_span,
        meta,
    })
}

/// Pick the best iteration: shortest `elapsed_ms` among successful
/// iterations, or among all of them when none succeeded. Ties go to the
/// earliest iteration.
pub fn select_best<'a, 'b>(facts: &'b [IterFacts<'a>]) -> Option<&'b IterFacts<'a>> {
    let any_ok = facts.iter().any(|f| f.success);
    facts
        .iter()
        .filter(|f| f.success || !any_ok)
        .min_by(|a, b| a.elapsed_ms.total_cmp(&b.elapsed_ms))
}

/// The gate's view of a stored run, plus what the report shows about it.
#[derive(Debug)]
pub struct Projected {
    pub run: GateRun,
    pub best_index: u64,
    pub iterations: usize,
    pub marker_span: bool,
    pub failed_iterations: usize,
}

pub fn project(stored: &StoredRun) -> Result<Projected> {
    if stored.iterations.is_empty() {
        bail!("run {} has no iterations", stored.uuid);
    }
    let facts = stored
        .iterations
        .iter()
        .map(iter_facts)
        .collect::<Result<Vec<_>>>()?;
    let best =
        select_best(&facts).ok_or_else(|| anyhow!("run {} has no iterations", stored.uuid))?;
    let failed_iterations = facts.iter().filter(|f| !f.success).count();
    let exit_code = facts
        .iter()
        .map(|f| f.exit_code)
        .find(|c| *c != 0)
        .unwrap_or(0);
    // A record without its own sidecar map leaves `sidecar.*` empty; a rule
    // naming one of those keys then fails as missing, as it would in brokkr.
    let sidecar = best
        .iteration
        .children
        .iter()
        .find(|c| c.program == MEASURED_PROGRAM)
        .and_then(|c| c.sidecar.clone())
        .unwrap_or_default();
    Ok(Projected {
        run: GateRun {
            elapsed_ms: best.elapsed_ms,
            exit_code,
            success: failed_iterations == 0,
            sidecar,
            meta: scalar_meta(&best.meta),
        },
        best_index: best.iteration.index,
        iterations: facts.len(),
        marker_span: best.marker_span,
        failed_iterations,
    })
}

/// brokkr stored only scalar summary values; nested ones were dropped.
fn scalar_meta(meta: &Map<String, Value>) -> Map<String, Value> {
    meta.iter()
        .filter(|(_, v)| matches!(v, Value::Number(_) | Value::String(_) | Value::Bool(_)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Normalise a script path for comparison: `./` and repeated separators are
/// ignored, and an absolute path under the project root compares as its
/// project-relative suffix (brokkr's moved-checkout rule, generalised).
pub fn same_script(a: &str, b: &str, project_root: &std::path::Path) -> bool {
    let norm = |s: &str| {
        let p = std::path::Path::new(s);
        let p = p
            .strip_prefix(project_root)
            .map_or_else(|_| p.to_path_buf(), std::path::Path::to_path_buf);
        p.components()
            .filter(|c| !matches!(c, std::path::Component::CurDir))
            .collect::<std::path::PathBuf>()
    };
    let (a, b) = (norm(a), norm(b));
    a == b
        || (a.is_absolute() && b.is_relative() && a.ends_with(&b))
        || (b.is_absolute() && a.is_relative() && b.ends_with(&a))
}

/// Why two runs cannot be compared. The first difference wins.
pub fn identity_mismatch(
    baseline: &StoredRun,
    current: &StoredRun,
    root: &std::path::Path,
) -> Option<String> {
    if baseline.bench != current.bench {
        return Some(format!(
            "baseline is bench `{}`, this run is bench `{}`",
            baseline.bench, current.bench
        ));
    }
    match (baseline.script_param(), current.script_param()) {
        (Some(b), Some(c)) if same_script(b, c, root) => {}
        (b, c) => {
            return Some(format!(
                "baseline script `{}` != current `{}`",
                b.unwrap_or("<none>"),
                c.unwrap_or("<none>")
            ));
        }
    }
    if baseline.hostname != current.hostname {
        return Some(format!(
            "baseline was measured on `{}`, this run on `{}`",
            baseline.hostname, current.hostname
        ));
    }
    if baseline.build.target != current.build.target {
        return Some(format!(
            "baseline built target `{}`, this run `{}`",
            baseline.build.target.as_deref().unwrap_or("<none>"),
            current.build.target.as_deref().unwrap_or("<none>")
        ));
    }
    if baseline.build.profile != current.build.profile {
        return Some(format!(
            "baseline was built `{}` but this run is `{}`. Re-run under the baseline's \
             profile, or record a baseline under this one.",
            baseline.build.profile.as_deref().unwrap_or("<none>"),
            current.build.profile.as_deref().unwrap_or("<none>")
        ));
    }
    let feats = |r: &StoredRun| {
        let mut f = r.build.features.clone();
        f.sort();
        f.dedup();
        f
    };
    let (bf, cf) = (feats(baseline), feats(current));
    if bf != cf {
        let label = |f: &[String]| {
            if f.is_empty() {
                "default features".to_owned()
            } else {
                format!("features `{}`", f.join(","))
            }
        };
        return Some(format!(
            "baseline was built with {} but this run with {}",
            label(&bf),
            label(&cf)
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp)]
    use super::*;
    use crate::gate::results_json::{parse, tests::SAMPLE};
    use std::path::Path;

    fn three_iterations() -> StoredRun {
        parse(
            r#"{"schema":"brokkr-results-run","version":1,"uuid":"aa","bench":"sync",
            "commit":"c","dirty":false,"hostname":"h",
            "build":{"target":"ratatoskr","profile":"harness","features":["b","a"]},
            "outcome":"completed","result":{"iteration":3},
            "document":{"params":{"script":{"many":false,"values":[{"key":"s.lua"}]}}},
            "iterations":[
              {"index":1,"wall_us":100000,"record":{"exit_code":0,"success":1,"elapsed_ms":90,"marker_span":true,
                 "meta":{"provider_requests":2,"nested":{"x":1}}},
               "children":[{"program":"/a/ratatoskr","exit_code":0,"peak_rss_kb":10}]},
              {"index":2,"wall_us":500000,"record":{"exit_code":0,"success":1,"elapsed_ms":40,"marker_span":true,
                 "meta":{"provider_requests":3}},
               "children":[{"program":"/usr/bin/other","peak_rss_kb":1},
                           {"program":"/a/ratatoskr","exit_code":0,"peak_rss_kb":20}]},
              {"index":3,"wall_us":50000,"record":{"exit_code":0,"success":1,"elapsed_ms":60,"marker_span":true,
                 "meta":{"provider_requests":4}},
               "children":[{"program":"/a/ratatoskr","exit_code":0,"peak_rss_kb":30}]}
            ]}"#,
        )
        .unwrap()
    }

    #[test]
    fn best_is_shortest_elapsed_not_brokkrs_pick() {
        let p = project(&three_iterations()).unwrap();
        assert_eq!(p.best_index, 2);
        assert_eq!(p.run.elapsed_ms, 40.0);
        assert_eq!(p.run.meta["provider_requests"], 3);
        assert_eq!(p.run.sidecar["rss_peak_kb"], 20);
        assert!(p.run.success);
    }

    #[test]
    fn nested_meta_is_dropped() {
        let mut run = three_iterations();
        run.iterations.truncate(1);
        let p = project(&run).unwrap();
        assert!(!p.run.meta.contains_key("nested"));
    }

    #[test]
    fn a_failed_iteration_fails_success_and_is_not_best() {
        let mut run = three_iterations();
        let rec = run.iterations[1].record.as_mut().unwrap();
        rec.insert("success".into(), 0.into());
        rec.insert("exit_code".into(), 3.into());
        let p = project(&run).unwrap();
        assert!(!p.run.success);
        assert_eq!(p.run.exit_code, 3);
        assert_eq!(p.failed_iterations, 1);
        assert_eq!(p.best_index, 3);
    }

    #[test]
    fn all_failed_still_projects() {
        let mut run = three_iterations();
        for it in &mut run.iterations {
            it.record
                .as_mut()
                .unwrap()
                .insert("success".into(), 0.into());
        }
        let p = project(&run).unwrap();
        assert!(!p.run.success);
        assert_eq!(p.best_index, 2);
    }

    #[test]
    fn missing_record_is_an_error() {
        let mut run = three_iterations();
        run.iterations[0].record = None;
        assert!(project(&run).is_err());
    }

    #[test]
    fn identity_checks() {
        let root = Path::new("/proj");
        let a = three_iterations();
        let mut b = three_iterations();
        b.build.features = vec!["a".into(), "b".into()];
        assert!(
            identity_mismatch(&a, &b, root).is_none(),
            "feature order is not identity"
        );
        b.build.profile = Some("release".into());
        assert!(identity_mismatch(&a, &b, root).unwrap().contains("profile"));
        let mut c = three_iterations();
        c.build.features.push("x".into());
        assert!(
            identity_mismatch(&a, &c, root)
                .unwrap()
                .contains("features")
        );
        let mut d = three_iterations();
        d.hostname = "other".into();
        assert!(identity_mismatch(&a, &d, root).is_some());
        let sample = parse(SAMPLE).unwrap();
        assert!(
            identity_mismatch(&a, &sample, root)
                .unwrap()
                .contains("script")
        );
    }

    #[test]
    fn script_paths_normalise() {
        let root = Path::new("/proj");
        assert!(same_script("./a/b.lua", "a/b.lua", root));
        assert!(same_script("/proj/a/b.lua", "a/b.lua", root));
        assert!(same_script("/elsewhere/a/b.lua", "a/b.lua", root));
        assert!(!same_script("a/c.lua", "a/b.lua", root));
    }
}
