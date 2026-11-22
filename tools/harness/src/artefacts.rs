//! Per-run artefact directories.
//!
//! Each run gets `<parent>/<test_id>/run-N/`, N one past the highest
//! `run-N/` present, so gaps are not refilled but a removed highest number
//! is handed out again. Retention:
//!
//! - failure: preserved unconditionally ([`ArtefactDir::finalize_failure`]);
//! - success: removed unless the caller asked to keep it
//!   ([`ArtefactDir::finalize_success`]);
//! - neither finalizer called (panic, early return, interrupt): preserved.
//!   Dropping the handle does nothing; only `finalize_success` ever deletes.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, bail};

/// Print the sweep hint once per process, after the first preserved
/// failure.
pub(crate) fn emit_clean_hint() {
    static EMITTED: AtomicBool = AtomicBool::new(false);
    if !EMITTED.swap(true, Ordering::Relaxed) {
        crate::msg(
            "hint: preserved artefacts accumulate under target/harness-runs/; delete it to sweep them",
        );
    }
}

#[derive(Debug)]
pub(crate) struct ArtefactDir {
    path: PathBuf,
    keep_on_success: bool,
}

impl ArtefactDir {
    /// Allocate `<parent>/<test_id>/run-N/`. `test_id` must be one path
    /// component: no separators, not empty, no leading `.`.
    pub(crate) fn allocate(parent: &Path, test_id: &str, keep_on_success: bool) -> Result<Self> {
        validate_test_id(test_id)?;
        let test_dir = parent.join(test_id);
        fs::create_dir_all(&test_dir).with_context(|| format!("create {}", test_dir.display()))?;
        let Some(n) = highest_run_number(&test_dir)?.checked_add(1) else {
            bail!("{}: run numbers exhausted", test_dir.display());
        };
        let run_dir = test_dir.join(format!("run-{n}"));
        match fs::create_dir(&run_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                bail!("artefact dir {} already exists", run_dir.display());
            }
            Err(e) => return Err(e).with_context(|| format!("create {}", run_dir.display())),
        }
        Ok(Self {
            path: run_dir,
            keep_on_success,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Mark the run successful: removes the dir unless kept. Returns
    /// whether the dir still exists afterwards.
    pub(crate) fn finalize_success(self) -> Result<bool> {
        if self.keep_on_success {
            return Ok(true);
        }
        match fs::remove_dir_all(&self.path) {
            Ok(()) => Ok(false),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err).with_context(|| format!("remove {}", self.path.display())),
        }
    }

    /// Mark the run failed. The directory is preserved.
    pub(crate) fn finalize_failure(self) -> PathBuf {
        self.path
    }
}

fn validate_test_id(test_id: &str) -> Result<()> {
    if test_id.is_empty() {
        bail!("artefact test_id is empty");
    }
    if test_id.starts_with('.') {
        bail!("artefact test_id must not start with '.' (got {test_id:?})");
    }
    if test_id.contains(['/', '\\', '\0']) {
        bail!("artefact test_id must be a single path component, no separators (got {test_id:?})");
    }
    Ok(())
}

/// The highest `N` among `<test_dir>/run-N` entries, 0 when there are none.
pub(crate) fn highest_run_number(test_dir: &Path) -> Result<u64> {
    let read = match fs::read_dir(test_dir) {
        Ok(read) => read,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err).with_context(|| format!("read {}", test_dir.display())),
    };
    let mut highest = 0;
    for entry in read {
        let name = entry?.file_name();
        if let Some(n) = name
            .to_str()
            .and_then(|n| n.strip_prefix("run-"))
            .and_then(|rest| rest.parse::<u64>().ok())
        {
            highest = highest.max(n);
        }
    }
    Ok(highest)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn parent(name: &str) -> PathBuf {
        crate::test_scratch::scratch("artefacts", name)
    }

    #[test]
    fn first_run_is_run_1_and_numbering_skips_past_gaps() {
        let p = parent("numbering");
        let first = ArtefactDir::allocate(&p, "alpha", false).unwrap();
        assert_eq!(first.path().file_name().unwrap(), "run-1");
        first.finalize_failure();
        fs::create_dir(p.join("alpha").join("run-3")).unwrap();
        let next = ArtefactDir::allocate(&p, "alpha", false).unwrap();
        assert_eq!(next.path().file_name().unwrap(), "run-4");
        // A removed highest number is handed out again.
        assert!(!next.finalize_success().unwrap());
        let again = ArtefactDir::allocate(&p, "alpha", false).unwrap();
        assert_eq!(again.path().file_name().unwrap(), "run-4");
    }

    #[test]
    fn success_deletes_unless_kept() {
        let p = parent("success");
        let dir = ArtefactDir::allocate(&p, "gamma", false).unwrap();
        let path = dir.path().to_owned();
        fs::write(path.join("frames.jsonl"), "x").unwrap();
        assert!(!dir.finalize_success().unwrap());
        assert!(!path.exists());

        let kept = ArtefactDir::allocate(&p, "delta", true).unwrap();
        let path = kept.path().to_owned();
        assert!(kept.finalize_success().unwrap());
        assert!(path.is_dir());
    }

    #[test]
    fn failure_and_drop_preserve() {
        let p = parent("preserve");
        let dir = ArtefactDir::allocate(&p, "eps", false).unwrap();
        let path = dir.finalize_failure();
        assert!(path.is_dir());
        let dropped = {
            let dir = ArtefactDir::allocate(&p, "zeta", false).unwrap();
            dir.path().to_owned()
        };
        assert!(dropped.is_dir());
    }

    #[test]
    fn rejects_separators_and_traversal() {
        let p = parent("validate");
        for bad in [
            "",
            ".",
            "..",
            ".hidden",
            "with/slash",
            "with\\back",
            "with\0null",
        ] {
            assert!(ArtefactDir::allocate(&p, bad, false).is_err(), "{bad:?}");
        }
    }
}
