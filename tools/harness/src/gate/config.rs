//! `tools/gates.toml`: the gate definitions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// Project-relative location of the gate config.
pub const GATES_TOML: &str = "tools/gates.toml";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatesFile {
    #[serde(default)]
    pub gate: BTreeMap<String, GateConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateConfig {
    /// Project-relative sync-harness script the gate is bound to.
    pub script: String,
    #[serde(default)]
    pub baseline_label: Option<String>,
    /// hostname -> pinned baseline run UUID.
    #[serde(default)]
    pub baseline: BTreeMap<String, String>,
    #[serde(default)]
    pub metrics: BTreeMap<String, MetricRule>,
}

/// One metric's rule table, as written. Compiled by `rules::GateRules`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricRule {
    pub max: Option<f64>,
    pub min: Option<f64>,
    pub max_relative: Option<f64>,
    pub min_relative: Option<f64>,
    pub max_delta: Option<f64>,
    pub equal: Option<toml::Value>,
    pub equal_to_baseline: Option<bool>,
}

pub fn path(project_root: &Path) -> PathBuf {
    project_root.join(GATES_TOML)
}

pub fn load(project_root: &Path) -> Result<GatesFile> {
    let path = path(project_root);
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    parse(&text).with_context(|| format!("in {}", path.display()))
}

pub fn parse(text: &str) -> Result<GatesFile> {
    let file: GatesFile = toml::from_str(text).context("parse gate config")?;
    for (name, gate) in &file.gate {
        for (host, pin) in &gate.baseline {
            if pin.trim().is_empty() {
                bail!("gate `{name}`: baseline pin for host `{host}` is empty");
            }
        }
    }
    Ok(file)
}

impl GatesFile {
    pub fn get(&self, name: &str) -> Result<&GateConfig> {
        self.gate.get(name).ok_or_else(|| {
            anyhow::anyhow!("gate `{name}` is not defined under [gate] in {GATES_TOML}")
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn parses_a_gate() {
        let file = parse(
            r#"
            [gate.g]
            script = "a.lua"
            [gate.g.baseline]
            [gate.g.metrics.elapsed_ms]
            max_relative = 1.25
            max = 5000
            [gate.g.metrics."meta.correct"]
            equal = 1
            "#,
        )
        .unwrap();
        let g = file.get("g").unwrap();
        assert!(g.baseline.is_empty());
        assert_eq!(g.metrics.len(), 2);
    }

    #[test]
    fn rejects_unknown_rule_keys() {
        assert!(
            parse("[gate.g]\nscript = \"a\"\n[gate.g.metrics.elapsed_ms]\nmax_rel = 1.0\n")
                .is_err()
        );
    }

    #[test]
    fn the_shipped_config_parses_and_compiles() {
        let file = parse(include_str!("../../../gates.toml")).unwrap();
        assert!(!file.gate.is_empty());
        for (name, gate) in &file.gate {
            crate::gate::rules::GateRules::compile(name, gate).unwrap();
        }
    }
}
