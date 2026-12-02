//! The tool-owned artefacts of a run: `run.toml` and the script copy.
//!
//! `run.toml` keeps brokkr's field names (`script`, `binary`, `profile`,
//! `elapsed_ms`, `exit_code`, `signal`, the `git_*` trio) so one reader
//! handles old and new runs. Differences from brokkr: `brokkr_version` is
//! `harness_version`; `features` is gone (the build is `brokkr run`'s, and
//! its feature set is not visible here); `profile` is the cargo profile this
//! tool was built with, which `brokkr run --with` shares with the peer; sync's `[mock]` table is gone because the
//! app's runtime owns the mock now and records it under `mock/`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result};
use serde::Serialize;

use crate::child::Capture;
use crate::project::HarnessExe;

#[derive(Serialize)]
struct RunMetadata {
    harness_version: String,
    script: String,
    binary: String,
    profile: String,
    elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal: Option<i32>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    killed_on_deadline: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    interrupted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_clean: Option<bool>,
}

/// Git facts for `run.toml`; `None` when git is unavailable.
pub(crate) struct GitInfo {
    commit: String,
    subject: String,
    clean: bool,
}

impl GitInfo {
    pub(crate) fn collect(project_root: &Path) -> Option<Self> {
        let git = |args: &[&str]| -> Option<String> {
            let out = Command::new("git")
                .args(args)
                .current_dir(project_root)
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
        };
        Some(Self {
            commit: git(&["rev-parse", "HEAD"])?,
            subject: git(&["log", "-1", "--format=%s"])?,
            clean: git(&["status", "--porcelain"])?.is_empty(),
        })
    }
}

/// Copy the script into the artefact dir so it is self-contained.
pub(crate) fn copy_script(artefact_dir: &Path, script_abs: &Path) -> Result<()> {
    let name: PathBuf = script_abs
        .file_name()
        .map_or_else(|| PathBuf::from("script.lua"), PathBuf::from);
    fs::copy(script_abs, artefact_dir.join(name))
        .with_context(|| format!("copy {} into the artefact dir", script_abs.display()))?;
    Ok(())
}

pub(crate) fn render_run_toml(
    script_abs: &Path,
    exe: &HarnessExe,
    capture: &Capture,
    git: Option<&GitInfo>,
) -> Result<String> {
    let meta = RunMetadata {
        harness_version: env!("CARGO_PKG_VERSION").to_owned(),
        script: script_abs.display().to_string(),
        binary: exe.binary.display().to_string(),
        profile: exe.profile_label(),
        elapsed_ms: u64::try_from(capture.elapsed.as_millis()).unwrap_or(u64::MAX),
        exit_code: capture.ending.code(),
        signal: capture.ending.signal(),
        killed_on_deadline: capture.killed_on_deadline,
        interrupted: capture.interrupted,
        git_commit: git.map(|g| g.commit.clone()),
        git_subject: git.map(|g| g.subject.clone()),
        git_clean: git.map(|g| g.clean),
    };
    toml::to_string(&meta).context("serialize run.toml")
}

/// Write `run.toml` into the artefact dir.
pub(crate) fn write_run_toml(
    artefact_dir: &Path,
    script_abs: &Path,
    exe: &HarnessExe,
    capture: &Capture,
    git: Option<&GitInfo>,
) -> Result<()> {
    let body = render_run_toml(script_abs, exe, capture, git)?;
    fs::write(artefact_dir.join("run.toml"), body).context("write run.toml")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::time::Duration;

    use super::*;
    use crate::child::Ending;

    fn exe() -> HarnessExe {
        HarnessExe {
            binary: PathBuf::from("/t/launch/ratatoskr"),
            artifact: PathBuf::from("/t/artifacts/ratatoskr"),
        }
    }

    fn capture(ending: Ending) -> Capture {
        Capture {
            ending,
            elapsed: Duration::from_millis(42),
            killed_on_deadline: false,
            interrupted: false,
            ceiling: Duration::from_secs(60),
        }
    }

    #[test]
    fn run_toml_records_exit_and_omits_absent_fields() {
        let body = render_run_toml(
            Path::new("/s/a.lua"),
            &exe(),
            &capture(Ending::Exited(0)),
            None,
        )
        .unwrap();
        assert!(body.contains("elapsed_ms = 42"), "{body}");
        assert!(body.contains("exit_code = 0"), "{body}");
        assert!(
            body.contains(&format!("profile = \"{}\"", env!("HARNESS_BUILD_PROFILE"))),
            "{body}"
        );
        assert!(!body.contains("signal"), "{body}");
        assert!(!body.contains("git_"), "{body}");
        assert!(!body.contains("killed_on_deadline"), "{body}");
    }

    #[test]
    fn run_toml_records_signal_and_escapes_strings() {
        let git = GitInfo {
            commit: "abc".into(),
            subject: "quote \" and \\ backslash".into(),
            clean: true,
        };
        let body = render_run_toml(
            Path::new("/s/b.lua"),
            &exe(),
            &capture(Ending::Signalled(9)),
            Some(&git),
        )
        .unwrap();
        assert!(body.contains("signal = 9"), "{body}");
        assert!(!body.contains("exit_code"), "{body}");
        let parsed: toml::Table = toml::from_str(&body).unwrap();
        assert_eq!(
            parsed["git_subject"].as_str(),
            Some("quote \" and \\ backslash")
        );
    }

    #[test]
    fn copy_script_lands_beside_logs() {
        let dir = crate::test_scratch::scratch("runmeta", "copy");
        let script = dir.join("alpha.lua");
        fs::write(&script, "-- example\n").unwrap();
        let out = dir.join("out");
        fs::create_dir(&out).unwrap();
        copy_script(&out, &script).unwrap();
        assert_eq!(
            fs::read_to_string(out.join("alpha.lua")).unwrap(),
            "-- example\n"
        );
    }
}
