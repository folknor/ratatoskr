//! Metric selectors and rule predicates, ported from brokkr's sync gate.
//!
//! Vocabulary and semantics match brokkr exactly:
//!
//! - metrics: bare `elapsed_ms`, `exit_code`, `success`; `sidecar.KEY`;
//!   `meta.KEY`. Anything else is a config error.
//! - rules: `max`, `min`, `max_relative`, `min_relative`, `max_delta`,
//!   `equal`, `equal_to_baseline`. Several rules on one metric stack as AND.
//!   A metric with no rule (or only `equal_to_baseline = false`) is refused:
//!   it would check nothing and pass.
//! - `max_relative` / `min_relative` bound `current` by `baseline * factor`,
//!   inclusive. `max_delta` bounds `current - baseline` (one-sided: a drop
//!   always passes). `equal` and `equal_to_baseline` are strict scalar
//!   equality, so `1` and `1.0` are equal but `1` and `"1"` are not.
//! - a metric missing from either run, or a non-scalar value, is an
//!   evaluation error (the gate cannot judge), never a pass. A numeric rule
//!   on a string value is likewise an error. The baseline side is looked up
//!   even for rules that do not use it, as brokkr does, so a baseline missing
//!   a metric the gate names is always refused.

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value};

use super::config::{GateConfig, MetricRule};

#[derive(Debug)]
pub struct RuleOutcome {
    pub metric: String,
    pub rule: &'static str,
    pub pass: bool,
    pub detail: String,
}

#[derive(Debug)]
pub struct GateRules {
    metrics: Vec<MetricPredicates>,
}

#[derive(Debug)]
struct MetricPredicates {
    name: String,
    key: MetricKey,
    predicates: Vec<Predicate>,
}

#[derive(Debug)]
enum MetricKey {
    ElapsedMs,
    ExitCode,
    Success,
    Sidecar(String),
    Meta(String),
}

#[derive(Clone, Debug)]
enum Predicate {
    Max(f64),
    Min(f64),
    MaxRelative(f64),
    MinRelative(f64),
    MaxDelta(f64),
    Equal(Scalar),
    EqualToBaseline,
}

/// The scalar view of one run that rules evaluate against.
#[derive(Debug, Clone)]
pub struct GateRun {
    pub elapsed_ms: f64,
    pub exit_code: i64,
    pub success: bool,
    pub sidecar: Map<String, Value>,
    pub meta: Map<String, Value>,
}

impl GateRules {
    pub fn compile(gate_name: &str, gate: &GateConfig) -> Result<Self> {
        if gate.metrics.is_empty() {
            bail!(
                "gate `{gate_name}` has no [gate.{gate_name}.metrics.*] rules - an empty rule \
                 set silently passes"
            );
        }
        let mut metrics = Vec::with_capacity(gate.metrics.len());
        for (name, rule) in &gate.metrics {
            let key = MetricKey::parse(name).map_err(|r| anyhow!("gate `{gate_name}`: {r}"))?;
            let predicates = compile_predicates(gate_name, name, rule)?;
            if predicates.is_empty() {
                bail!(
                    "gate `{gate_name}`: no predicate set on metric `{name}` - a rule like that \
                     checks nothing and passes. Give it at least one of max, min, max_relative, \
                     min_relative, max_delta, equal, or equal_to_baseline = true."
                );
            }
            metrics.push(MetricPredicates {
                name: name.clone(),
                key,
                predicates,
            });
        }
        Ok(Self { metrics })
    }

    pub fn evaluate(&self, current: &GateRun, baseline: &GateRun) -> Result<Vec<RuleOutcome>> {
        let mut outcomes = Vec::new();
        for metric in &self.metrics {
            let cur = lookup_scalar(current, &metric.key, "current")?;
            let base = lookup_scalar(baseline, &metric.key, "baseline")?;
            for predicate in &metric.predicates {
                outcomes.push(predicate.evaluate(&metric.name, &cur, &base)?);
            }
        }
        Ok(outcomes)
    }

    /// Metrics carrying a rule that admits no drift from the baseline
    /// (`max_delta = 0`, `equal_to_baseline`). Rebasing silently re-anchors
    /// these onto whatever the new baseline measured.
    pub fn no_drift_metrics(&self) -> Vec<&str> {
        self.metrics
            .iter()
            .filter(|m| m.predicates.iter().any(Predicate::admits_no_drift))
            .map(|m| m.name.as_str())
            .collect()
    }
}

impl MetricKey {
    fn parse(name: &str) -> Result<Self, String> {
        if let Some(key) = name.strip_prefix("sidecar.") {
            return if key.is_empty() {
                Err("metric `sidecar.` has an empty key".into())
            } else {
                Ok(Self::Sidecar(key.to_owned()))
            };
        }
        if let Some(key) = name.strip_prefix("meta.") {
            return if key.is_empty() {
                Err("metric `meta.` has an empty key".into())
            } else {
                Ok(Self::Meta(key.to_owned()))
            };
        }
        match name {
            "elapsed_ms" => Ok(Self::ElapsedMs),
            "exit_code" => Ok(Self::ExitCode),
            "success" => Ok(Self::Success),
            other => Err(format!(
                "unknown metric `{other}` (bare metrics are elapsed_ms, exit_code, success; \
                 other values use `sidecar.<key>` or `meta.<key>`)."
            )),
        }
    }
}

impl Predicate {
    fn name(&self) -> &'static str {
        match self {
            Self::Max(_) => "max",
            Self::Min(_) => "min",
            Self::MaxRelative(_) => "max_relative",
            Self::MinRelative(_) => "min_relative",
            Self::MaxDelta(_) => "max_delta",
            Self::Equal(_) => "equal",
            Self::EqualToBaseline => "equal_to_baseline",
        }
    }

    fn admits_no_drift(&self) -> bool {
        match self {
            Self::MaxDelta(delta) => *delta == 0.0,
            Self::EqualToBaseline => true,
            _ => false,
        }
    }

    fn evaluate(&self, metric: &str, current: &Scalar, baseline: &Scalar) -> Result<RuleOutcome> {
        let rule = self.name();
        let outcome = |pass, detail| RuleOutcome {
            metric: metric.to_owned(),
            rule,
            pass,
            detail,
        };
        Ok(match self {
            Self::Max(cap) => {
                let v = require_num(metric, rule, current, "current")?;
                outcome(v <= *cap, format!("current={} max={}", fnum(v), fnum(*cap)))
            }
            Self::Min(floor) => {
                let v = require_num(metric, rule, current, "current")?;
                outcome(
                    v >= *floor,
                    format!("current={} min={}", fnum(v), fnum(*floor)),
                )
            }
            Self::MaxRelative(factor) | Self::MinRelative(factor) => {
                let base = require_num(metric, rule, baseline, "baseline")?;
                let v = require_num(metric, rule, current, "current")?;
                let bound = base * *factor;
                let pass = if matches!(self, Self::MaxRelative(_)) {
                    v <= bound
                } else {
                    v >= bound
                };
                outcome(
                    pass,
                    format!(
                        "current={} bound={} (baseline={} * {})",
                        fnum(v),
                        fnum(bound),
                        fnum(base),
                        fnum(*factor)
                    ),
                )
            }
            Self::MaxDelta(delta) => {
                let base = require_num(metric, rule, baseline, "baseline")?;
                let v = require_num(metric, rule, current, "current")?;
                let actual = v - base;
                outcome(
                    actual <= *delta,
                    format!(
                        "current={} baseline={} delta={} max_delta={}",
                        fnum(v),
                        fnum(base),
                        fnum(actual),
                        fnum(*delta)
                    ),
                )
            }
            Self::Equal(expected) => outcome(
                current == expected,
                format!("current={} expected={}", current.fmt(), expected.fmt()),
            ),
            Self::EqualToBaseline => outcome(
                current == baseline,
                format!("current={} baseline={}", current.fmt(), baseline.fmt()),
            ),
        })
    }
}

fn compile_predicates(gate_name: &str, metric: &str, rule: &MetricRule) -> Result<Vec<Predicate>> {
    let mut p = Vec::new();
    if let Some(v) = rule.max {
        p.push(Predicate::Max(v));
    }
    if let Some(v) = rule.min {
        p.push(Predicate::Min(v));
    }
    if let Some(v) = rule.max_relative {
        p.push(Predicate::MaxRelative(v));
    }
    if let Some(v) = rule.min_relative {
        p.push(Predicate::MinRelative(v));
    }
    if let Some(v) = rule.max_delta {
        p.push(Predicate::MaxDelta(v));
    }
    if let Some(v) = &rule.equal {
        let v = toml_to_scalar(v).ok_or_else(|| {
            anyhow!(
                "gate `{gate_name}`: metric `{metric}` rule `equal`: value must be \
                 int/float/string/bool"
            )
        })?;
        p.push(Predicate::Equal(v));
    }
    if rule.equal_to_baseline == Some(true) {
        p.push(Predicate::EqualToBaseline);
    }
    Ok(p)
}

/// One scalar metric value. Bools collapse to 0/1.
#[derive(Clone, Debug, PartialEq)]
pub enum Scalar {
    Num(f64),
    Text(String),
}

impl Scalar {
    fn as_num(&self) -> Option<f64> {
        match self {
            Self::Num(n) => Some(*n),
            Self::Text(_) => None,
        }
    }
    fn fmt(&self) -> String {
        match self {
            Self::Num(n) => fnum(*n),
            Self::Text(s) => format!("\"{s}\""),
        }
    }
}

#[allow(clippy::cast_possible_truncation)]
pub fn fnum(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

#[allow(clippy::cast_precision_loss)]
fn lookup_scalar(run: &GateRun, key: &MetricKey, side: &str) -> Result<Scalar> {
    match key {
        MetricKey::ElapsedMs => Ok(Scalar::Num(run.elapsed_ms)),
        MetricKey::ExitCode => Ok(Scalar::Num(run.exit_code as f64)),
        MetricKey::Success => Ok(Scalar::Num(if run.success { 1.0 } else { 0.0 })),
        MetricKey::Sidecar(name) => lookup_in(&run.sidecar, name, "sidecar", side),
        MetricKey::Meta(name) => lookup_in(&run.meta, name, "meta", side),
    }
}

fn lookup_in(map: &Map<String, Value>, key: &str, ns: &str, side: &str) -> Result<Scalar> {
    let v = map
        .get(key)
        .ok_or_else(|| anyhow!("missing `{ns}.{key}` in {side} run data - cannot evaluate rule"))?;
    json_to_scalar(v).ok_or_else(|| {
        anyhow!(
            "`{ns}.{key}` in {side} run is not a scalar (got {})",
            kind_of(v)
        )
    })
}

pub fn json_to_scalar(v: &Value) -> Option<Scalar> {
    match v {
        Value::Number(n) => n.as_f64().map(Scalar::Num),
        Value::String(s) => Some(Scalar::Text(s.clone())),
        Value::Bool(b) => Some(Scalar::Num(if *b { 1.0 } else { 0.0 })),
        _ => None,
    }
}

fn kind_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[allow(clippy::cast_precision_loss)]
fn toml_to_scalar(v: &toml::Value) -> Option<Scalar> {
    match v {
        toml::Value::Integer(i) => Some(Scalar::Num(*i as f64)),
        toml::Value::Float(f) => Some(Scalar::Num(*f)),
        toml::Value::String(s) => Some(Scalar::Text(s.clone())),
        toml::Value::Boolean(b) => Some(Scalar::Num(if *b { 1.0 } else { 0.0 })),
        _ => None,
    }
}

fn require_num(metric: &str, rule: &str, s: &Scalar, side: &str) -> Result<f64> {
    s.as_num()
        .ok_or_else(|| anyhow!("metric `{metric}` rule `{rule}`: {side} value is not numeric"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::collections::BTreeMap;

    fn run(elapsed: f64, meta: &str) -> GateRun {
        GateRun {
            elapsed_ms: elapsed,
            exit_code: 0,
            success: true,
            sidecar: Map::new(),
            meta: serde_json::from_str(meta).unwrap(),
        }
    }

    fn gate(metric: &str, rule: MetricRule) -> GateConfig {
        let mut metrics = BTreeMap::new();
        metrics.insert(metric.to_owned(), rule);
        GateConfig {
            script: "x.lua".into(),
            baseline_label: None,
            baseline: BTreeMap::new(),
            metrics,
        }
    }

    fn eval(g: &GateConfig, cur: &GateRun, base: &GateRun) -> Result<Vec<RuleOutcome>> {
        GateRules::compile("g", g)?.evaluate(cur, base)
    }

    #[test]
    fn max_and_min() {
        let g = gate(
            "elapsed_ms",
            MetricRule {
                max: Some(1000.0),
                ..Default::default()
            },
        );
        assert!(eval(&g, &run(800.0, "{}"), &run(1.0, "{}")).unwrap()[0].pass);
        assert!(!eval(&g, &run(1001.0, "{}"), &run(1.0, "{}")).unwrap()[0].pass);
        let g = gate(
            "meta.mps",
            MetricRule {
                min: Some(300.0),
                ..Default::default()
            },
        );
        let base = run(0.0, r#"{"mps":1}"#);
        assert!(eval(&g, &run(0.0, r#"{"mps":300}"#), &base).unwrap()[0].pass);
        assert!(!eval(&g, &run(0.0, r#"{"mps":299.9}"#), &base).unwrap()[0].pass);
    }

    #[test]
    fn relative_bounds_are_inclusive() {
        let g = gate(
            "elapsed_ms",
            MetricRule {
                max_relative: Some(1.25),
                ..Default::default()
            },
        );
        assert!(eval(&g, &run(1000.0, "{}"), &run(800.0, "{}")).unwrap()[0].pass);
        assert!(!eval(&g, &run(1000.5, "{}"), &run(800.0, "{}")).unwrap()[0].pass);
        let g = gate(
            "elapsed_ms",
            MetricRule {
                min_relative: Some(0.5),
                ..Default::default()
            },
        );
        assert!(eval(&g, &run(400.0, "{}"), &run(800.0, "{}")).unwrap()[0].pass);
        assert!(!eval(&g, &run(399.0, "{}"), &run(800.0, "{}")).unwrap()[0].pass);
    }

    #[test]
    fn max_delta_zero_is_one_sided_and_no_drift() {
        let g = gate(
            "meta.req",
            MetricRule {
                max_delta: Some(0.0),
                ..Default::default()
            },
        );
        let base = run(0.0, r#"{"req":12}"#);
        assert!(!eval(&g, &run(0.0, r#"{"req":13}"#), &base).unwrap()[0].pass);
        assert!(eval(&g, &run(0.0, r#"{"req":11}"#), &base).unwrap()[0].pass);
        assert_eq!(
            GateRules::compile("g", &g).unwrap().no_drift_metrics(),
            vec!["meta.req"]
        );
    }

    #[test]
    fn equal_and_equal_to_baseline() {
        let g = gate(
            "meta.correct",
            MetricRule {
                equal: Some(toml::Value::Integer(1)),
                ..Default::default()
            },
        );
        let base = run(0.0, r#"{"correct":0}"#);
        assert!(eval(&g, &run(0.0, r#"{"correct":true}"#), &base).unwrap()[0].pass);
        assert!(!eval(&g, &run(0.0, r#"{"correct":"1"}"#), &base).unwrap()[0].pass);
        let g = gate(
            "meta.n",
            MetricRule {
                equal_to_baseline: Some(true),
                ..Default::default()
            },
        );
        assert!(!eval(&g, &run(0.0, r#"{"n":999}"#), &run(0.0, r#"{"n":1000}"#)).unwrap()[0].pass);
        assert!(
            eval(&g, &run(0.0, r#"{"n":1000}"#), &run(0.0, r#"{"n":1000.0}"#)).unwrap()[0].pass
        );
    }

    #[test]
    fn missing_values_cannot_be_judged() {
        let g = gate(
            "meta.x",
            MetricRule {
                max: Some(1.0),
                ..Default::default()
            },
        );
        let err = eval(&g, &run(0.0, "{}"), &run(0.0, r#"{"x":1}"#))
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing `meta.x` in current"), "got: {err}");
        // The baseline is required even for an absolute rule.
        let err = eval(&g, &run(0.0, r#"{"x":1}"#), &run(0.0, "{}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("baseline"), "got: {err}");
    }

    #[test]
    fn non_numeric_and_non_scalar_cannot_be_judged() {
        let g = gate(
            "meta.x",
            MetricRule {
                max: Some(1.0),
                ..Default::default()
            },
        );
        assert!(eval(&g, &run(0.0, r#"{"x":"a"}"#), &run(0.0, r#"{"x":1}"#)).is_err());
        assert!(eval(&g, &run(0.0, r#"{"x":null}"#), &run(0.0, r#"{"x":1}"#)).is_err());
        assert!(eval(&g, &run(0.0, r#"{"x":[1]}"#), &run(0.0, r#"{"x":1}"#)).is_err());
    }

    #[test]
    fn compile_refusals() {
        assert!(
            GateRules::compile(
                "g",
                &gate(
                    "elapsed",
                    MetricRule {
                        max: Some(1.0),
                        ..Default::default()
                    }
                )
            )
            .is_err()
        );
        assert!(
            GateRules::compile(
                "g",
                &gate(
                    "meta.",
                    MetricRule {
                        max: Some(1.0),
                        ..Default::default()
                    }
                )
            )
            .is_err()
        );
        assert!(GateRules::compile("g", &gate("elapsed_ms", MetricRule::default())).is_err());
        assert!(
            GateRules::compile(
                "g",
                &gate(
                    "meta.n",
                    MetricRule {
                        equal_to_baseline: Some(false),
                        ..Default::default()
                    }
                )
            )
            .is_err()
        );
        assert!(
            GateRules::compile(
                "g",
                &gate(
                    "meta.n",
                    MetricRule {
                        equal: Some(toml::Value::Array(vec![])),
                        ..Default::default()
                    }
                )
            )
            .is_err()
        );
        let mut empty = gate("elapsed_ms", MetricRule::default());
        empty.metrics.clear();
        assert!(GateRules::compile("g", &empty).is_err());
    }

    #[test]
    fn rules_stack_as_and() {
        let g = gate(
            "elapsed_ms",
            MetricRule {
                max: Some(1000.0),
                max_relative: Some(1.10),
                ..Default::default()
            },
        );
        let r = eval(&g, &run(771.0, "{}"), &run(700.0, "{}")).unwrap();
        assert_eq!(r.len(), 2);
        assert!(r.iter().any(|o| o.pass));
        assert!(r.iter().any(|o| !o.pass));
    }
}
