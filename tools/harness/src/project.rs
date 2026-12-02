//! Project layout: the root, the artefact tree, the harness binary handed in
//! by `brokkr run --with`, and the `[data.harness]` mock config.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use crate::protocol::resolve_fixture;

/// Env var `brokkr run --with TARGET` sets to a per-run launcher that execs
/// the built target with its cargo-recorded environment merged with the
/// caller's changes. The harness child is spawned through it.
pub(crate) const WITH_EXE_ENV: &str = "BROKKR_WITH_EXE";

/// Env var `brokkr run --with TARGET` sets to the raw snapshot of the built
/// target. Handed to the runtime as the binary it re-execs for the Service.
pub(crate) const WITH_ARTIFACT_ENV: &str = "BROKKR_WITH_ARTIFACT";

/// The profile this tool was built with. brokkr builds the `--with` peer
/// with the same profile, so it is the peer's profile too.
const BUILD_PROFILE: &str = env!("HARNESS_BUILD_PROFILE");

/// The `--with` target every run command needs.
const WITH_TARGET: &str = "ratatoskr";

/// Walk up from `start` to the first directory holding both `brokkr.toml`
/// and `Cargo.toml`.
pub(crate) fn find_project_root(start: &Path) -> Result<PathBuf> {
    for dir in start.ancestors() {
        if dir.join("brokkr.toml").is_file() && dir.join("Cargo.toml").is_file() {
            return Ok(dir.to_path_buf());
        }
    }
    bail!(
        "no project root above {}: expected a directory holding brokkr.toml and Cargo.toml",
        start.display()
    )
}

/// `<root>/target/harness-runs/<kind>/`. Each command owns one subtree
/// (`service`, `sync`, `mock`), so a service script named `sync` cannot
/// collide with the sync tree. Not `target/harness/`: that is cargo's
/// output dir for the `harness` profile the tool is run under.
pub(crate) fn artefact_parent(project_root: &Path, kind: &str) -> PathBuf {
    project_root.join("target").join("harness-runs").join(kind)
}

/// The harness binary built by `brokkr run --with ratatoskr`.
#[derive(Debug, Clone)]
pub(crate) struct HarnessExe {
    /// The launcher ([`WITH_EXE_ENV`]); what the tool spawns.
    pub(crate) binary: PathBuf,
    /// The raw snapshot ([`WITH_ARTIFACT_ENV`]); stable for the whole run,
    /// unlike the launcher's per-run directory.
    pub(crate) artifact: PathBuf,
}

impl HarnessExe {
    /// Read [`WITH_EXE_ENV`] and [`WITH_ARTIFACT_ENV`]. `invocation` is the
    /// subcommand line shown in the refusal, e.g. `service SCRIPT`.
    pub(crate) fn from_env(invocation: &str) -> Result<Self> {
        let read = |name: &str| -> Result<PathBuf> {
            let Some(raw) = std::env::var_os(name) else {
                bail!(
                    "{name} is not set: this command runs the ratatoskr binary and cannot build it. \
                     Invoke it through the brokkr.toml program: brokkr run {invocation} \
                     (it builds {WITH_TARGET} under the harness profile)"
                );
            };
            let path = PathBuf::from(raw);
            if !path.is_file() {
                bail!("{name}={} is not a file", path.display());
            }
            Ok(path)
        };
        Ok(Self {
            binary: read(WITH_EXE_ENV)?,
            artifact: read(WITH_ARTIFACT_ENV)?,
        })
    }

    /// The cargo profile both this tool and the peer were built with.
    pub(crate) fn profile_label(&self) -> String {
        BUILD_PROFILE.to_owned()
    }
}

#[derive(Debug, Default, Deserialize)]
struct BrokkrToml {
    #[serde(default)]
    data: DataTable,
}

#[derive(Debug, Default, Deserialize)]
struct DataTable {
    harness: Option<HarnessData>,
}

#[derive(Debug, Deserialize)]
struct HarnessData {
    mock_server_binary: Option<PathBuf>,
    fixtures_dir: Option<PathBuf>,
}

/// Validated saehrimnir locations from `[data.harness]`.
#[derive(Debug, Clone)]
pub(crate) struct MockPaths {
    pub(crate) binary: PathBuf,
    pub(crate) fixtures_dir: PathBuf,
}

impl MockPaths {
    /// Read and validate `[data.harness]` from `<root>/brokkr.toml`. Only
    /// that table is interpreted; everything else in the file is ignored.
    pub(crate) fn load(project_root: &Path) -> Result<Self> {
        let path = project_root.join("brokkr.toml");
        let body =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        Self::from_toml(project_root, &body).with_context(|| path.display().to_string())
    }

    fn from_toml(project_root: &Path, body: &str) -> Result<Self> {
        let parsed: BrokkrToml = toml::from_str(body).context("parse [data.harness]")?;
        let Some(harness) = parsed.data.harness else {
            bail!("no [data.harness] table; it must set mock_server_binary and fixtures_dir");
        };
        let resolve = |value: Option<PathBuf>, key: &str| -> Result<PathBuf> {
            let Some(raw) = value else {
                bail!("[data.harness] {key} is not set");
            };
            Ok(if raw.is_absolute() {
                raw
            } else {
                project_root.join(raw)
            })
        };
        let binary = resolve(harness.mock_server_binary, "mock_server_binary")?;
        if !binary.is_file() {
            bail!("saehrimnir binary is not a file: {}", binary.display());
        }
        let fixtures_dir = resolve(harness.fixtures_dir, "fixtures_dir")?;
        if !fixtures_dir.is_dir() {
            bail!(
                "fixtures_dir is not a directory: {}",
                fixtures_dir.display()
            );
        }
        Ok(Self {
            binary,
            fixtures_dir,
        })
    }

    pub(crate) fn fixture(&self, name: &str) -> Result<PathBuf> {
        resolve_fixture(&self.fixtures_dir, name)
    }

    /// The env the app's Lua runtime reads to start its own mock.
    pub(crate) fn env_pairs(&self) -> Vec<(&'static str, String)> {
        vec![
            (
                "RATATOSKR_HARNESS_MOCK_BINARY",
                self.binary.display().to_string(),
            ),
            (
                "RATATOSKR_HARNESS_FIXTURES_DIR",
                self.fixtures_dir.display().to_string(),
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn finds_root_by_walking_up() {
        let root = crate::test_scratch::scratch("project", "root");
        std::fs::write(root.join("brokkr.toml"), "").unwrap();
        std::fs::write(root.join("Cargo.toml"), "").unwrap();
        let deep = root.join("a").join("b");
        std::fs::create_dir_all(&deep).unwrap();
        // A brokkr.toml alone does not qualify.
        std::fs::write(root.join("a").join("brokkr.toml"), "").unwrap();
        assert_eq!(find_project_root(&deep).unwrap(), root);
    }

    #[test]
    fn mock_paths_read_only_data_harness() {
        let root = crate::test_scratch::scratch("project", "mock_paths");
        std::fs::create_dir_all(root.join("fixtures")).unwrap();
        std::fs::write(root.join("mock-bin"), "").unwrap();
        let body = "project = \"ratatoskr\"\n[ratatoskr]\nwhatever = 1\n\
                    [data.harness]\nmock_server_binary = \"mock-bin\"\nfixtures_dir = \"fixtures\"\n\
                    [data.other]\nx = 2\n";
        let paths = MockPaths::from_toml(&root, body).unwrap();
        assert_eq!(paths.binary, root.join("mock-bin"));
        assert_eq!(paths.fixtures_dir, root.join("fixtures"));
    }

    #[test]
    fn mock_paths_refusals() {
        let root = crate::test_scratch::scratch("project", "mock_refusals");
        let err = MockPaths::from_toml(&root, "[ratatoskr]\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no [data.harness]"), "got: {err}");
        let err = MockPaths::from_toml(&root, "[data.harness]\nfixtures_dir = \"f\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("mock_server_binary"), "got: {err}");
        let err = MockPaths::from_toml(
            &root,
            "[data.harness]\nmock_server_binary = \"nope\"\nfixtures_dir = \"f\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not a file"), "got: {err}");
    }
}
