//! One script run inside its own artefact dir: allocate, spawn, record,
//! finalize. Shared by `service` and `sync`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

use crate::artefacts::ArtefactDir;
use crate::child::HarnessSpawn;
use crate::project::HarnessExe;
use crate::runmeta::{self, GitInfo};

/// Invariant across every run of one invocation.
pub(crate) struct RunCtx {
    pub(crate) project_root: PathBuf,
    pub(crate) exe: HarnessExe,
    pub(crate) git: Option<GitInfo>,
}

impl RunCtx {
    pub(crate) fn new(project_root: &Path, exe: HarnessExe) -> Self {
        Self {
            project_root: project_root.to_path_buf(),
            exe,
            git: GitInfo::collect(project_root),
        }
    }
}

/// What one run needs beyond the context.
pub(crate) struct RunSpec<'a> {
    pub(crate) artefact_parent: &'a Path,
    pub(crate) test_id: &'a str,
    pub(crate) script_abs: &'a Path,
    pub(crate) keep_on_success: bool,
    pub(crate) ceiling: Duration,
    pub(crate) extra_env: &'a [(&'static str, String)],
}

/// Outcome of one run. `artefact_path` is `Some` whenever the run dir is
/// still on disk: always after a failure or interrupt, after a success only
/// when it was kept.
#[derive(Debug, Clone)]
pub(crate) struct RunResult {
    pub(crate) succeeded: bool,
    pub(crate) interrupted: bool,
    pub(crate) elapsed_ms: u128,
    pub(crate) label: String,
    pub(crate) artefact_path: Option<PathBuf>,
}

impl RunResult {
    pub(crate) fn artefact_display(&self) -> String {
        self.artefact_path
            .as_ref()
            .map_or_else(|| "<missing>".to_owned(), |p| p.display().to_string())
    }
}

/// Run one script. Errors before or during the spawn propagate, but the
/// artefact dir is never deleted on those paths: only a successful run
/// reaches `finalize_success`.
pub(crate) fn run_one(ctx: &RunCtx, spec: &RunSpec<'_>) -> Result<RunResult> {
    let artefacts =
        ArtefactDir::allocate(spec.artefact_parent, spec.test_id, spec.keep_on_success)?;
    let dir = artefacts.path().to_path_buf();
    let capture = HarnessSpawn {
        exe: &ctx.exe,
        script_abs: spec.script_abs,
        cwd: &ctx.project_root,
        artefact_dir: &dir,
        extra_env: spec.extra_env,
        ceiling: spec.ceiling,
    }
    .run()?;
    runmeta::copy_script(&dir, spec.script_abs)?;
    runmeta::write_run_toml(&dir, spec.script_abs, &ctx.exe, &capture, ctx.git.as_ref())?;

    let elapsed_ms = capture.elapsed.as_millis();
    let label = capture.label();
    if capture.succeeded() {
        let kept = artefacts.finalize_success()?;
        Ok(RunResult {
            succeeded: true,
            interrupted: false,
            elapsed_ms,
            label,
            artefact_path: kept.then_some(dir),
        })
    } else {
        Ok(RunResult {
            succeeded: false,
            interrupted: capture.interrupted,
            elapsed_ms,
            label,
            artefact_path: Some(artefacts.finalize_failure()),
        })
    }
}

/// Artefact key for a script: its file stem. Nested scripts collapse to
/// the stem, so two same-stem scripts under different parents share a test
/// dir and just take successive run numbers (as in brokkr).
pub(crate) fn test_id_for(script: &Path) -> Result<String> {
    script
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("script path has no usable file stem: {}", script.display()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    /// A fake harness binary: echoes its argv and env, sleeps if asked,
    /// exits with `$FAKE_EXIT`.
    fn setup(name: &str) -> (PathBuf, RunCtx, PathBuf) {
        let root = crate::test_scratch::scratch("run", name);
        let bin_dir = root.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let binary = bin_dir.join("ratatoskr");
        fs::write(
            &binary,
            "#!/bin/sh\necho \"$1 $RATATOSKR_HARNESS_ARTEFACT_DIR\"\necho err >&2\n\
             [ -n \"$FAKE_SLEEP\" ] && sleep \"$FAKE_SLEEP\"\nexit \"$FAKE_EXIT\"\n",
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let script = root.join("alpha.lua");
        fs::write(&script, "-- description: x\n").unwrap();
        let ctx = RunCtx {
            project_root: root.clone(),
            exe: HarnessExe {
                artifact: binary.clone(),
                binary,
            },
            git: None,
        };
        (root.join("artefacts"), ctx, script)
    }

    fn spec<'a>(
        parent: &'a Path,
        script: &'a Path,
        keep: bool,
        ceiling: Duration,
        env: &'a [(&'static str, String)],
    ) -> RunSpec<'a> {
        RunSpec {
            artefact_parent: parent,
            test_id: "alpha",
            script_abs: script,
            keep_on_success: keep,
            ceiling,
            extra_env: env,
        }
    }

    #[test]
    fn success_deletes_and_failure_keeps_full_record() {
        let (parent, ctx, script) = setup("retention");
        let ok = [("FAKE_EXIT", "0".to_owned())];
        let result = run_one(
            &ctx,
            &spec(&parent, &script, false, Duration::from_secs(10), &ok),
        )
        .unwrap();
        assert!(result.succeeded);
        assert!(result.artefact_path.is_none());
        assert!(!parent.join("alpha").join("run-1").exists());

        let bad = [("FAKE_EXIT", "3".to_owned())];
        let result = run_one(
            &ctx,
            &spec(&parent, &script, false, Duration::from_secs(10), &bad),
        )
        .unwrap();
        assert!(!result.succeeded);
        assert_eq!(result.label, "exit=3");
        let dir = result.artefact_path.unwrap();
        assert_eq!(dir, parent.join("alpha").join("run-1"));
        let stdout = fs::read_to_string(dir.join("binary-stdout.log")).unwrap();
        assert!(stdout.starts_with("--test-harness "), "{stdout}");
        assert!(stdout.contains(dir.to_str().unwrap()), "{stdout}");
        assert_eq!(
            fs::read_to_string(dir.join("binary-stderr.log")).unwrap(),
            "err\n"
        );
        assert!(dir.join("alpha.lua").is_file());
        let toml = fs::read_to_string(dir.join("run.toml")).unwrap();
        assert!(toml.contains("exit_code = 3"), "{toml}");
        assert!(
            toml.contains(&format!("profile = \"{}\"", env!("HARNESS_BUILD_PROFILE"))),
            "{toml}"
        );

        let result = run_one(
            &ctx,
            &spec(&parent, &script, true, Duration::from_secs(10), &ok),
        )
        .unwrap();
        assert_eq!(
            result.artefact_path,
            Some(parent.join("alpha").join("run-2"))
        );
    }

    #[test]
    fn ceiling_kills_and_preserves() {
        let (parent, ctx, script) = setup("ceiling");
        let env = [
            ("FAKE_EXIT", "0".to_owned()),
            ("FAKE_SLEEP", "5".to_owned()),
        ];
        let result = run_one(
            &ctx,
            &spec(&parent, &script, false, Duration::from_millis(200), &env),
        )
        .unwrap();
        assert!(!result.succeeded);
        assert_eq!(result.label, "ceiling=200ms");
        let toml = fs::read_to_string(result.artefact_path.unwrap().join("run.toml")).unwrap();
        assert!(toml.contains("killed_on_deadline = true"), "{toml}");
    }

    #[test]
    fn spawn_failure_leaves_breadcrumb() {
        let (parent, mut ctx, script) = setup("spawn_error");
        ctx.exe.binary = ctx.exe.binary.with_file_name("missing");
        let err = run_one(
            &ctx,
            &spec(&parent, &script, false, Duration::from_secs(1), &[]),
        );
        assert!(err.is_err());
        assert!(
            parent
                .join("alpha")
                .join("run-1")
                .join("spawn-error.txt")
                .is_file()
        );
    }
}
