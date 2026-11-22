//! Discovery and frontmatter parsing for service and sync harness scripts.
//!
//! Ported from brokkr's `ratatoskr::discover`. Discovery is recursive
//! (`**/*.lua`), so cohorts can live under subdirectories such as `t1/`.
//!
//! Frontmatter is a contiguous block of `--` line comments at the top of a
//! script. A blank line (or a bare `--`) ends the block after the first
//! metadata line; later comments are ordinary prose. Recognized keys:
//!
//! - `description` - free text shown by the list commands
//! - `expected: pass | ignored` - ignored scripts are skipped by cohorts
//! - `fixture` - optional for service scripts, required for sync scripts
//! - `protocol` - informational label, validated against the registry
//! - `ceiling: 60s` / `5m` / `1h` / `500ms` / `90` - wall-clock backstop
//! - `preserve_data_dir: on_success_too` - keep the artefact dir on success
//!
//! `@covers` and `measured` may repeat and are ignored here. Any other
//! lowercase `key:` line is rejected as unknown; duplicates and malformed
//! known keys are rejected too.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};

use crate::protocol::{is_protocol_name, protocol_names_phrase};
use crate::timing::{DEFAULT_CEILING, parse_duration};

/// Service-harness scripts, relative to the project root.
pub(crate) const SERVICE_SCRIPT_DIR: &str = "crates/app/tests/service-harness";
/// Sync-harness scripts, relative to the project root.
pub(crate) const SYNC_SCRIPT_DIR: &str = "crates/app/tests/sync-harness";

/// Whether a script participates in a cohort by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Selection {
    Run,
    Skip,
}

impl Selection {
    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "pass" => Some(Self::Run),
            "ignored" => Some(Self::Skip),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Run => "pass",
            Self::Skip => "ignored",
        }
    }
}

/// Artefact-dir retention override declared in frontmatter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PreserveDataDir {
    #[default]
    OnFailureOnly,
    OnSuccessToo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScriptType {
    Service,
    Sync,
}

#[derive(Debug, Clone)]
pub(crate) struct ScriptInfo {
    /// Path relative to the discovery root without `.lua`, `/`-separated
    /// (`ping_and_shutdown`, `t1/journal_replays_after_respawn`).
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) description: Option<String>,
    pub(crate) selection: Selection,
    /// Frontmatter ceiling or [`DEFAULT_CEILING`].
    pub(crate) ceiling: Duration,
    pub(crate) preserve_data_dir: PreserveDataDir,
    /// Always `Some` for sync scripts (enforced at parse time).
    pub(crate) fixture: Option<String>,
    pub(crate) protocol: Option<String>,
}

/// Discover scripts of `script_type` under `root`, recursively, sorted by
/// name. A missing root yields an empty list.
pub(crate) fn discover_at(root: &Path, script_type: ScriptType) -> Result<Vec<ScriptInfo>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    walk(root, root, &mut out, script_type)?;
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Parse one script at `path`; `display_name` is what output shows.
pub(crate) fn parse_script(
    path: &Path,
    display_name: &str,
    script_type: ScriptType,
) -> Result<ScriptInfo> {
    let body = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    build_info(display_name, path.to_path_buf(), &body, script_type)
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<ScriptInfo>, script_type: ScriptType) -> Result<()> {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("read {}", dir.display())),
    };
    for entry in read {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            walk(root, &path, out, script_type)?;
            continue;
        }
        if !file_type.is_file() || path.extension().and_then(|e| e.to_str()) != Some("lua") {
            continue;
        }
        let Some(name) = display_name_for(root, &path) else {
            continue;
        };
        out.push(parse_script(&path, &name, script_type)?);
    }
    Ok(())
}

/// `<relative path under root>` minus `.lua`, with `/` separators. `None`
/// for paths without a usable UTF-8 stem.
fn display_name_for(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in rel.components() {
        parts.push(component.as_os_str().to_str()?.to_owned());
    }
    let last = parts.last_mut()?;
    if let Some(stripped) = last.strip_suffix(".lua") {
        *last = stripped.to_owned();
    }
    if last.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn build_info(
    name: &str,
    path: PathBuf,
    body: &str,
    script_type: ScriptType,
) -> Result<ScriptInfo> {
    let parsed = parse_frontmatter(body).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    if script_type == ScriptType::Sync && parsed.fixture.is_none() {
        return Err(anyhow!(
            "{}: sync frontmatter requires `fixture: <NAME>`",
            path.display()
        ));
    }
    Ok(ScriptInfo {
        name: name.to_owned(),
        path,
        description: parsed.description,
        selection: parsed.selection.unwrap_or(Selection::Run),
        ceiling: parsed.ceiling.unwrap_or(DEFAULT_CEILING),
        preserve_data_dir: parsed.preserve_data_dir.unwrap_or_default(),
        fixture: parsed.fixture,
        protocol: parsed.protocol,
    })
}

#[derive(Debug, Default)]
struct ParsedFrontmatter {
    description: Option<String>,
    selection: Option<Selection>,
    ceiling: Option<Duration>,
    preserve_data_dir: Option<PreserveDataDir>,
    fixture: Option<String>,
    protocol: Option<String>,
}

const KNOWN_KEYS: [&str; 6] = [
    "description",
    "expected",
    "ceiling",
    "preserve_data_dir",
    "fixture",
    "protocol",
];

fn parse_frontmatter(body: &str) -> Result<ParsedFrontmatter, String> {
    let mut out = ParsedFrontmatter::default();
    let mut in_frontmatter = false;
    let mut seen = BTreeSet::new();
    for (line_index, line) in body.lines().enumerate() {
        let line_number = line_index + 1;
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            if in_frontmatter {
                break;
            }
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("--") else {
            break;
        };
        in_frontmatter = true;
        let rest = rest.trim();
        if rest.is_empty() {
            break;
        }
        let Some((key, value)) = rest.split_once(':') else {
            let key = rest.split_whitespace().next().unwrap_or_default();
            if KNOWN_KEYS.contains(&key) || is_annotation_key(key) {
                return Err(format!(
                    "frontmatter line {line_number}: malformed `{key}` field; expected `key: value`"
                ));
            }
            continue;
        };
        let value = value.trim();
        let key = key.trim();
        // Consumed by ratatoskr's script tooling; may occur more than once.
        if matches!(key, "@covers" | "measured") {
            continue;
        }
        if !seen.insert(key.to_owned()) {
            return Err(format!(
                "frontmatter line {line_number}: duplicate `{key}` field"
            ));
        }
        let invalid = |expected: &str| invalid_value(line_number, key, value, expected);
        match key {
            "description" if !value.is_empty() => out.description = Some(value.to_owned()),
            "description" => return Err(invalid("non-empty text")),
            "expected" => {
                out.selection =
                    Some(Selection::parse(value).ok_or_else(|| invalid("pass or ignored"))?);
            }
            "ceiling" => {
                out.ceiling = Some(
                    parse_duration(value)
                        .ok_or_else(|| invalid("a positive duration such as 60s, 5m, or 90"))?,
                );
            }
            "preserve_data_dir" => {
                if value != "on_success_too" {
                    return Err(invalid("on_success_too"));
                }
                out.preserve_data_dir = Some(PreserveDataDir::OnSuccessToo);
            }
            "fixture" if value.is_empty() => return Err(invalid("a non-empty fixture name")),
            "fixture" => out.fixture = Some(value.to_owned()),
            "protocol" if is_protocol_name(value) => out.protocol = Some(value.to_owned()),
            "protocol" => return Err(invalid(&protocol_names_phrase())),
            key if is_annotation_key(key) => {
                return Err(format!(
                    "frontmatter line {line_number}: unknown key `{key}`"
                ));
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Lowercase key-shaped comments with a colon are annotations; title-case
/// prose headings such as `-- Outside-review:` remain ordinary comments.
fn is_annotation_key(key: &str) -> bool {
    let mut chars = key.chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn invalid_value(line: usize, key: &str, value: &str, expected: &str) -> String {
    format!("frontmatter line {line}: invalid `{key}` value {value:?}; expected {expected}")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn root(name: &str) -> PathBuf {
        crate::test_scratch::scratch("discover", name)
    }

    fn write(root: &Path, name: &str, body: &str) {
        let path = root.join(format!("{name}.lua"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn service(root: &Path) -> Result<Vec<ScriptInfo>> {
        discover_at(root, ScriptType::Service)
    }

    #[test]
    fn missing_dir_returns_empty() {
        assert!(service(&root("missing").join("nope")).unwrap().is_empty());
    }

    #[test]
    fn parses_description_and_defaults() {
        let r = root("parse");
        write(
            &r,
            "drop_test",
            "-- description: dropping client terminates child\n-- expected: pass\n\nlocal c = 1\n",
        );
        write(&r, "bare", "local c = 1\n");
        let scripts = service(&r).unwrap();
        assert_eq!(scripts.len(), 2);
        let bare = &scripts[0];
        assert_eq!(bare.name, "bare");
        assert!(bare.description.is_none());
        assert_eq!(bare.selection, Selection::Run);
        assert_eq!(bare.ceiling, DEFAULT_CEILING);
        let s = &scripts[1];
        assert_eq!(
            s.description.as_deref(),
            Some("dropping client terminates child")
        );
        assert_eq!(s.preserve_data_dir, PreserveDataDir::OnFailureOnly);
    }

    #[test]
    fn ignored_and_preserve_round_trip() {
        let r = root("ignored");
        write(
            &r,
            "wedge",
            "-- expected: ignored\n-- preserve_data_dir: on_success_too\n",
        );
        let s = &service(&r).unwrap()[0];
        assert_eq!(s.selection, Selection::Skip);
        assert_eq!(s.preserve_data_dir, PreserveDataDir::OnSuccessToo);
    }

    #[test]
    fn unknown_annotation_keys_are_rejected_but_script_comments_are_not() {
        let r = root("unknown");
        write(
            &r,
            "noisy",
            "-- description: d\n-- author: someone\n--\nlocal x = 1\n",
        );
        let error = service(&r).unwrap_err().to_string();
        assert!(error.contains("unknown key `author`"), "got: {error}");
        write(
            &r,
            "noisy",
            "-- description: d\n\n-- author: prose\n-- Outside-review: ok\nlocal x = 1\n",
        );
        assert_eq!(service(&r).unwrap().len(), 1);
    }

    #[test]
    fn covers_and_measured_may_repeat() {
        let parsed =
            parse_frontmatter("-- @covers: a\n-- @covers: b\n-- measured: x\n-- measured: y\n");
        assert!(parsed.is_ok());
    }

    #[test]
    fn skips_non_lua_and_sorts_nested() {
        let r = root("nested");
        write(&r, "zeta", "");
        write(&r, "t1/journal_replays", "-- description: journal\n");
        write(&r, "extract/pdf_basic", "");
        fs::write(r.join("README.md"), "# notes").unwrap();
        let names: Vec<String> = service(&r).unwrap().into_iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec!["extract/pdf_basic", "t1/journal_replays", "zeta"]
        );
    }

    #[test]
    fn frontmatter_stops_at_code() {
        let parsed = parse_frontmatter(
            "-- description: the real one\nlocal x = 1\n-- description: too late\n",
        )
        .unwrap();
        assert_eq!(parsed.description.as_deref(), Some("the real one"));
    }

    #[test]
    fn parses_ceiling_with_units() {
        for (body, expected) in [
            ("-- ceiling: 30s\n", Duration::from_secs(30)),
            ("-- ceiling: 5m\n", Duration::from_secs(300)),
            ("-- ceiling: 1h\n", Duration::from_secs(3600)),
            ("-- ceiling: 500ms\n", Duration::from_millis(500)),
            ("-- ceiling: 90\n", Duration::from_secs(90)),
        ] {
            assert_eq!(
                parse_frontmatter(body).unwrap().ceiling,
                Some(expected),
                "{body}"
            );
        }
    }

    #[test]
    fn invalid_known_frontmatter_values_fail_with_line() {
        let cases = [
            ("-- expected: ignore\n", "expected"),
            ("-- ceiling: not-a-number\n", "ceiling"),
            ("-- ceiling: -5s\n", "ceiling"),
            ("-- ceiling: 0s\n", "ceiling"),
            ("-- ceiling: 5y\n", "ceiling"),
            ("-- preserve_data_dir: maybe\n", "preserve_data_dir"),
            ("-- fixture: \n", "fixture"),
            ("-- fixtures: jmap-small\n", "fixtures"),
            ("-- protocol: imapp\n", "protocol"),
            ("-- expected pass\n", "expected"),
            ("-- description: \n", "description"),
        ];
        for (body, key) in cases {
            let error = parse_frontmatter(body).expect_err(body);
            assert!(error.contains("frontmatter line 1"), "got: {error}");
            assert!(error.contains(key), "got: {error}");
        }
    }

    #[test]
    fn duplicate_frontmatter_is_refused() {
        let error = parse_frontmatter("-- expected: pass\n-- expected: ignored\n").unwrap_err();
        assert!(error.contains("duplicate `expected`"), "got: {error}");
    }

    #[test]
    fn discovery_error_names_the_file() {
        let r = root("path_error");
        write(&r, "bad", "-- expected: ignore\n");
        let error = service(&r).unwrap_err().to_string();
        assert!(
            error.contains("bad.lua") && error.contains("frontmatter line 1"),
            "got: {error}"
        );
    }

    #[test]
    fn sync_requires_fixture_and_parses_protocol() {
        let r = root("sync");
        write(
            &r,
            "jmap_initial",
            "-- fixture: jmap-small\n-- protocol: jmap\n",
        );
        let s = &discover_at(&r, ScriptType::Sync).unwrap()[0];
        assert_eq!(s.fixture.as_deref(), Some("jmap-small"));
        assert_eq!(s.protocol.as_deref(), Some("jmap"));
        write(&r, "missing", "-- description: no fixture\n");
        let error = discover_at(&r, ScriptType::Sync).unwrap_err().to_string();
        assert!(error.contains("requires `fixture: <NAME>`"), "got: {error}");
        // The same file is a fine service script.
        assert_eq!(service(&r).unwrap().len(), 2);
    }

    #[test]
    fn parse_script_handles_single_path() {
        let r = root("single");
        write(&r, "lone", "-- description: lone wolf\n-- ceiling: 10s\n");
        let info = parse_script(&r.join("lone.lua"), "lone", ScriptType::Service).unwrap();
        assert_eq!(info.description.as_deref(), Some("lone wolf"));
        assert_eq!(info.ceiling, Duration::from_secs(10));
    }
}
