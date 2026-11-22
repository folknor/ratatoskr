//! The one seam to brokkr's stored-run document.
//!
//! Every byte of `brokkr results UUID --json` is parsed here and nowhere
//! else, so a change to that document's shape is a change to this file only.
//! The document's contract is `brokkr man results json`: `schema` is
//! `brokkr-results-run`, `version` an integer raised on any change a reader
//! could misread, so this parser refuses a version it does not know.
//!
//! The raw `Raw*` structs mirror the parts of brokkr's document the gate
//! reads; [`StoredRun`] is the model the rest of the gate module sees, and
//! never touches JSON. The translation lives in `From` impls below:
//!
//! - a child's `program` is the snapshot's absolute path; the model keeps
//!   the file name, which is what identifies the measured `ratatoskr` child;
//! - a child's sidecar figures become the `sidecar.*` metric map:
//!   `rss_peak_kb` (the name the gates have always used) is the larger of
//!   `peak_rss_kb` and `peak_vm_hwm_kb`, plus `vm_hwm_peak_kb` and
//!   `samples` as reported;
//! - the bound params live in `document.params.NAME.values[].key`; the model
//!   flattens each single-valued param to its key.
//!
//! The document is obtained by spawning `brokkr results UUID --json`, which
//! takes no brokkr lock and is therefore safe to call from inside
//! `brokkr run`, or read from a file holding the same JSON (`--from-file`,
//! and the committed baseline snapshots).

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value};

/// The document schema this parser understands.
pub const SCHEMA: &str = "brokkr-results-run";
/// The document version this parser understands.
pub const VERSION: u64 = 1;

/// A stored script-bench run, as the gate sees it.
#[derive(Debug, Clone)]
pub struct StoredRun {
    pub uuid: String,
    pub bench: String,
    pub commit: String,
    pub dirty: bool,
    pub hostname: String,
    pub build: Build,
    /// Single-valued bound params, by name, as their key.
    pub params: BTreeMap<String, String>,
    pub outcome: Outcome,
    /// brokkr's own `result` pick (fastest measured-child wall) is not
    /// modelled: the gate selects on `record.elapsed_ms`, the marker span,
    /// see `run::select_best`.
    pub iterations: Vec<Iteration>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Build {
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Completed,
    Failed,
    Interrupted,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Iteration {
    pub index: u64,
    /// Whatever the bench script stored; `None` when the iteration failed
    /// before the script recorded anything.
    pub record: Option<Map<String, Value>>,
    pub children: Vec<Child>,
}

#[derive(Debug, Clone)]
pub struct Child {
    /// The executable's file name (brokkr reports the snapshot's full path).
    pub program: String,
    /// `rss_peak_kb` (max of the RSS and high-water peaks), `vm_hwm_peak_kb`
    /// and `samples`, each present only when brokkr reported it. `None` when the child had no sidecar samples.
    pub sidecar: Option<Map<String, Value>>,
}

impl StoredRun {
    /// The `script` bench parameter, if the run carried one.
    pub fn script_param(&self) -> Option<&str> {
        self.params.get("script").map(String::as_str)
    }
}

#[derive(Deserialize)]
struct RawRun {
    schema: String,
    version: u64,
    uuid: String,
    bench: String,
    commit: String,
    dirty: bool,
    hostname: String,
    build: Build,
    outcome: Outcome,
    #[serde(default)]
    iterations: Vec<RawIteration>,
    #[serde(default)]
    document: RawDocument,
}

#[derive(Deserialize, Default)]
struct RawDocument {
    #[serde(default)]
    params: BTreeMap<String, RawParam>,
}

#[derive(Deserialize)]
struct RawParam {
    #[serde(default)]
    many: bool,
    #[serde(default)]
    values: Vec<RawParamValue>,
}

#[derive(Deserialize)]
struct RawParamValue {
    key: String,
}

#[derive(Deserialize)]
struct RawIteration {
    index: u64,
    #[serde(default)]
    record: Option<Map<String, Value>>,
    #[serde(default)]
    children: Vec<RawChild>,
}

#[derive(Deserialize)]
struct RawChild {
    program: String,
    #[serde(default)]
    samples: Option<u64>,
    #[serde(default)]
    peak_rss_kb: Option<u64>,
    #[serde(default)]
    peak_vm_hwm_kb: Option<u64>,
}

impl From<RawChild> for Child {
    fn from(raw: RawChild) -> Self {
        let program = Path::new(&raw.program)
            .file_name()
            .map_or_else(|| raw.program.clone(), |n| n.to_string_lossy().into_owned());
        let mut sidecar = Map::new();
        // brokkr's retired gate defined `rss_peak_kb` as the max of the
        // kernel's high-water mark and every RSS sample; both peaks are in
        // the document, so the gate metric keeps that meaning.
        if let Some(kb) = raw.peak_rss_kb.max(raw.peak_vm_hwm_kb) {
            sidecar.insert("rss_peak_kb".into(), kb.into());
        }
        if let Some(kb) = raw.peak_vm_hwm_kb {
            sidecar.insert("vm_hwm_peak_kb".into(), kb.into());
        }
        if let Some(n) = raw.samples {
            sidecar.insert("samples".into(), n.into());
        }
        Self {
            program,
            sidecar: (!sidecar.is_empty()).then_some(sidecar),
        }
    }
}

impl From<RawIteration> for Iteration {
    fn from(raw: RawIteration) -> Self {
        Self {
            index: raw.index,
            record: raw.record,
            children: raw.children.into_iter().map(Child::from).collect(),
        }
    }
}

/// Parse a stored-run document.
pub fn parse(text: &str) -> Result<StoredRun> {
    let raw: RawRun = serde_json::from_str(text).context("parse brokkr stored-run JSON")?;
    if raw.schema != SCHEMA {
        bail!(
            "brokkr stored-run JSON has schema `{}`, this tool understands `{SCHEMA}`",
            raw.schema
        );
    }
    if raw.version != VERSION {
        bail!(
            "brokkr stored-run JSON is version {}, this tool understands version {VERSION}",
            raw.version
        );
    }
    let params = raw
        .document
        .params
        .into_iter()
        .filter_map(|(name, param)| match param.values.as_slice() {
            [only] if !param.many => Some((name, only.key.clone())),
            _ => None,
        })
        .collect();
    Ok(StoredRun {
        uuid: raw.uuid,
        bench: raw.bench,
        commit: raw.commit,
        dirty: raw.dirty,
        hostname: raw.hostname,
        build: raw.build,
        params,
        outcome: raw.outcome,
        iterations: raw.iterations.into_iter().map(Iteration::from).collect(),
    })
}

/// The raw document text plus its parse. The text is kept so a baseline
/// snapshot stores exactly what brokkr reported.
pub struct Fetched {
    pub text: String,
    pub run: StoredRun,
}

/// Read the document from a file.
pub fn from_file(path: &Path) -> Result<Fetched> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read stored-run JSON {}", path.display()))?;
    let run = parse(&text).with_context(|| format!("in {}", path.display()))?;
    Ok(Fetched { text, run })
}

/// Ask brokkr for the document.
pub fn from_brokkr(uuid: &str, project_root: &Path) -> Result<Fetched> {
    let output = Command::new("brokkr")
        .args(["results", uuid, "--json"])
        .current_dir(project_root)
        .output()
        .context("spawn `brokkr results UUID --json`")?;
    if !output.status.success() {
        bail!(
            "`brokkr results {uuid} --json` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = String::from_utf8(output.stdout)
        .context("`brokkr results --json` printed non-UTF-8 output")?;
    let run = parse(&text).with_context(|| format!("from `brokkr results {uuid} --json`"))?;
    Ok(Fetched { text, run })
}

/// Load from a file when given one, otherwise from brokkr.
pub fn load(uuid: &str, from_file: Option<&Path>, project_root: &Path) -> Result<Fetched> {
    match from_file {
        Some(path) => from_file_checked(uuid, path),
        None => from_brokkr(uuid, project_root),
    }
}

fn from_file_checked(uuid: &str, path: &Path) -> Result<Fetched> {
    let fetched = from_file(path)?;
    if !uuid_matches(&fetched.run.uuid, uuid) {
        bail!(
            "{} holds run `{}`, not the requested `{uuid}`",
            path.display(),
            fetched.run.uuid
        );
    }
    Ok(fetched)
}

/// A requested UUID matches a stored one exactly, or as a prefix of it
/// (brokkr accepts short UUIDs on the command line). Hyphens are ignored so
/// a hyphenated and a bare spelling compare equal.
pub fn uuid_matches(stored: &str, requested: &str) -> bool {
    let norm = |s: &str| {
        s.chars()
            .filter(|c| *c != '-')
            .collect::<String>()
            .to_lowercase()
    };
    let stored = norm(stored);
    let requested = norm(requested);
    !requested.is_empty() && stored.starts_with(&requested)
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    /// Trimmed from a real `brokkr results UUID --json` document (version 1):
    /// one iteration, the stored `document` reduced to its params.
    pub(crate) const SAMPLE: &str = r#"{
      "schema": "brokkr-results-run", "version": 1,
      "uuid": "0123456789abcdef0123456789abcdef", "project": "ratatoskr",
      "bench": "sync", "stored_bench": "sync",
      "commit": "deadbeef", "dirty": false, "hostname": "plantasjen",
      "started_unix_ms": 1795370441914, "measurement": "timing",
      "build": { "target": "ratatoskr", "profile": "harness", "features": [],
                 "default_features": true,
                 "resolved": { "bin": "ratatoskr", "features": ["default"] } },
      "outcome": "completed", "iterations_requested": 1, "hidden": [],
      "result": { "iteration": 0, "verdict": null, "wall_of": "measured_child", "wall_us": 800100 },
      "iterations": [
        { "index": 0, "result": true, "outcome": { "completed": { "verdict": null } },
          "wall_us": 812400, "result_wall_us": 800100,
          "record": { "exit_code": 0, "success": 1, "elapsed_ms": 300.5, "marker_span": true,
                      "meta": { "provider_requests": 2, "correct": 1 } },
          "children": [ { "index": 0, "measured": true,
                          "program": "/x/.brokkr/artifacts/abc/ratatoskr",
                          "argv": ["--test-harness", "s.lua"],
                          "ending": { "exited": { "code": 0 } }, "exit_code": 0,
                          "samples": 12, "peak_rss_kb": 123456, "peak_vm_hwm_kb": 123460,
                          "wall_us": 800100 } ] }
      ],
      "document": { "params": { "script": { "from": null, "many": false,
        "values": [ { "digest": null,
                      "key": "crates/app/tests/sync-harness/jmap-steady-state-delta.lua" } ] } } }
    }"#;

    #[test]
    fn parses_the_real_shape() {
        let run = parse(SAMPLE).unwrap();
        assert_eq!(run.bench, "sync");
        assert_eq!(run.outcome, Outcome::Completed);
        assert_eq!(
            run.script_param(),
            Some("crates/app/tests/sync-harness/jmap-steady-state-delta.lua")
        );
        assert_eq!(run.build.profile.as_deref(), Some("harness"));
        assert_eq!(run.iterations.len(), 1);
        let child = &run.iterations[0].children[0];
        assert_eq!(child.program, "ratatoskr");
        let sidecar = child.sidecar.as_ref().unwrap();
        assert_eq!(
            sidecar["rss_peak_kb"], 123_460,
            "the larger of the two peaks"
        );
        assert_eq!(sidecar["vm_hwm_peak_kb"], 123_460);
    }

    #[test]
    fn refuses_an_unknown_schema_or_version() {
        let text = SAMPLE.replace("\"version\": 1", "\"version\": 2");
        let err = parse(&text).unwrap_err().to_string();
        assert!(err.contains("version 2"), "got: {err}");
        let text = SAMPLE.replace("brokkr-results-run", "something-else");
        let err = parse(&text).unwrap_err().to_string();
        assert!(err.contains("something-else"), "got: {err}");
    }

    #[test]
    fn refuses_an_unknown_outcome() {
        let text = SAMPLE.replace("\"outcome\": \"completed\"", "\"outcome\": \"exploded\"");
        assert!(parse(&text).is_err());
    }

    #[test]
    fn null_record_and_no_samples_parse() {
        let text = r#"{"schema":"brokkr-results-run","version":1,"uuid":"ab","bench":"sync",
            "commit":"c","dirty":true,"hostname":"h","build":{},"outcome":"failed",
            "result":null,
            "iterations":[{"index":0,"record":null,"children":[
                {"program":"ratatoskr","exit_code":null,"peak_rss_kb":null}]}]}"#;
        let run = parse(text).unwrap();
        assert!(run.iterations[0].record.is_none());
        assert!(run.iterations[0].children[0].sidecar.is_none());
        assert_eq!(run.script_param(), None);
    }

    #[test]
    fn many_valued_params_are_not_flattened() {
        let text = SAMPLE.replace("\"many\": false", "\"many\": true");
        assert_eq!(parse(&text).unwrap().script_param(), None);
    }

    #[test]
    fn uuid_prefix_and_hyphen_matching() {
        assert!(uuid_matches("0123456789abcdef", "01234567"));
        assert!(uuid_matches("01234567-89ab-cdef", "0123456789AB"));
        assert!(!uuid_matches("0123456789abcdef", "1234"));
        assert!(!uuid_matches("0123456789abcdef", ""));
    }
}
