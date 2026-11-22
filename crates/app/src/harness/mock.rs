//! Saehrimnir (mock provider server) lifecycle and bench outputs for the
//! Lua harness runtime.
//!
//! A script bench runs one child at a time and waits for it, so it cannot
//! keep the mock alive beside the harness the way an external orchestrator
//! did. When `RATATOSKR_HARNESS_MOCK_BINARY` is set and the script declares
//! `-- fixture: NAME`, the runtime owns the mock itself:
//!
//! - resolves the fixture under `RATATOSKR_HARNESS_FIXTURES_DIR`;
//! - spawns `MOCK --fixture PATH --readiness-file ARTEFACT/mock/readiness`
//!   with stderr in `ARTEFACT/mock/stderr.log`, in its own process group and
//!   with a parent-death signal so it cannot outlive the harness;
//! - waits for the readiness sentinel and exports one
//!   `RATATOSKR_TEST_<PROTO>_ENDPOINT` per protocol into the process env;
//! - tears it down (SIGTERM, grace period, SIGKILL) when the guard drops.
//!
//! It also records `harness.marker` timestamps and the last summary so the
//! runtime can write `RATATOSKR_HARNESS_RESULT_FILE` and
//! `RATATOSKR_HARNESS_SUMMARY_FILE` on every exit path.

use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

pub const MOCK_BINARY_ENV: &str = "RATATOSKR_HARNESS_MOCK_BINARY";
pub const FIXTURES_DIR_ENV: &str = "RATATOSKR_HARNESS_FIXTURES_DIR";
pub const SUMMARY_FILE_ENV: &str = "RATATOSKR_HARNESS_SUMMARY_FILE";
pub const RESULT_FILE_ENV: &str = "RATATOSKR_HARNESS_RESULT_FILE";

const READINESS_BUDGET: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const SHUTDOWN_BUDGET: Duration = Duration::from_millis(1500);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(25);
const MOCK_HOST: &str = "127.0.0.1";

/// The marker pair a bench ranks on.
const SPAN_START: &str = "SYNC_START";
const SPAN_END: &str = "SYNC_END";

/// One saehrimnir listener: sentinel name, endpoint env var, and whether
/// the endpoint is an HTTP origin (`http://host:port`) or bare `host:port`.
struct Protocol {
    sentinel: &'static str,
    env: &'static str,
    http: bool,
}

const PROTOCOLS: [Protocol; 9] = [
    Protocol {
        sentinel: "JMAP",
        env: "RATATOSKR_TEST_JMAP_ENDPOINT",
        http: true,
    },
    Protocol {
        sentinel: "IMAP",
        env: "RATATOSKR_TEST_IMAP_ENDPOINT",
        http: false,
    },
    Protocol {
        sentinel: "SMTP",
        env: "RATATOSKR_TEST_SMTP_ENDPOINT",
        http: false,
    },
    Protocol {
        sentinel: "GRAPH",
        env: "RATATOSKR_TEST_GRAPH_ENDPOINT",
        http: true,
    },
    Protocol {
        sentinel: "GMAIL",
        env: "RATATOSKR_TEST_GMAIL_ENDPOINT",
        http: true,
    },
    Protocol {
        sentinel: "CALDAV",
        env: "RATATOSKR_TEST_CALDAV_ENDPOINT",
        http: true,
    },
    Protocol {
        sentinel: "CARDDAV",
        env: "RATATOSKR_TEST_CARDDAV_ENDPOINT",
        http: true,
    },
    Protocol {
        sentinel: "PEOPLE",
        env: "RATATOSKR_TEST_PEOPLE_ENDPOINT",
        http: true,
    },
    Protocol {
        sentinel: "GCAL",
        env: "RATATOSKR_TEST_GCAL_ENDPOINT",
        http: true,
    },
];

type Ports = [u16; PROTOCOLS.len()];

/// Parse saehrimnir's readiness sentinel: exactly one `NAME port` line per
/// protocol, any order, blank lines tolerated. Duplicates, missing entries,
/// unknown names and bad ports all fail.
pub fn parse_sentinel(text: &str) -> Result<Ports, String> {
    let mut ports: [Option<u16>; PROTOCOLS.len()] = [None; PROTOCOLS.len()];
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let (name, rest) = line.split_once(char::is_whitespace).ok_or_else(|| {
            format!(
                "saehrimnir sentinel line {} has no port: {raw:?}",
                lineno + 1
            )
        })?;
        let port_str = rest.trim();
        let port: u16 = port_str.parse().map_err(|e| {
            format!(
                "saehrimnir sentinel line {}: port {port_str:?} for {name}: {e}",
                lineno + 1
            )
        })?;
        let Some(index) = PROTOCOLS.iter().position(|p| p.sentinel == name) else {
            let expected = PROTOCOLS
                .iter()
                .map(|p| p.sentinel)
                .collect::<Vec<_>>()
                .join(" / ");
            return Err(format!(
                "saehrimnir sentinel line {}: unknown protocol {name:?} (expected {expected})",
                lineno + 1
            ));
        };
        if ports[index].is_some() {
            return Err(format!("saehrimnir sentinel: duplicate {name} entry"));
        }
        ports[index] = Some(port);
    }
    let mut resolved = [0u16; PROTOCOLS.len()];
    let mut missing = Vec::new();
    for (index, protocol) in PROTOCOLS.iter().enumerate() {
        match ports[index] {
            Some(port) => resolved[index] = port,
            None => missing.push(protocol.sentinel),
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "saehrimnir sentinel missing entries: {}",
            missing.join(", ")
        ));
    }
    Ok(resolved)
}

/// `(env var, endpoint)` pairs for parsed ports.
fn endpoint_envs(ports: &Ports) -> Vec<(&'static str, String)> {
    PROTOCOLS
        .iter()
        .zip(ports)
        .map(|(protocol, port)| {
            let value = if protocol.http {
                format!("http://{MOCK_HOST}:{port}")
            } else {
                format!("{MOCK_HOST}:{port}")
            };
            (protocol.env, value)
        })
        .collect()
}

/// Extract `fixture` from the script frontmatter: the leading block of
/// `--` comment lines (blank lines before it are skipped; a blank line, a
/// bare `--`, or a code line ends it). Same block rule as the runner's
/// discovery; only the `fixture` key is interpreted here.
pub fn frontmatter_fixture(source: &str) -> Result<Option<String>, String> {
    let mut in_frontmatter = false;
    let mut fixture = None;
    for (index, line) in source.lines().enumerate() {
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
            if rest.split_whitespace().next() == Some("fixture") {
                return Err(format!(
                    "frontmatter line {}: malformed `fixture` field; expected `key: value`",
                    index + 1
                ));
            }
            continue;
        };
        if key.trim() != "fixture" {
            continue;
        }
        let value = value.trim();
        if value.is_empty() {
            return Err(format!(
                "frontmatter line {}: `fixture` requires a non-empty fixture name",
                index + 1
            ));
        }
        if fixture.is_some() {
            return Err(format!(
                "frontmatter line {}: duplicate `fixture` field",
                index + 1
            ));
        }
        fixture = Some(value.to_owned());
    }
    Ok(fixture)
}

/// Pick the fixture file. A name ending in `.toml` / `.lua` is taken as-is;
/// a bare stem picks whichever of `NAME.toml` / `NAME.lua` exists and
/// refuses when both do. Names must be one plain component and resolve
/// inside `fixtures_dir` (symlinks out of it are refused).
pub fn resolve_fixture(fixtures_dir: &Path, name: &str) -> Result<PathBuf, String> {
    let mut components = Path::new(name).components();
    let single = matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
        && !name.contains('/')
        && !name.contains('\\');
    if !single {
        return Err(format!(
            "invalid fixture name {name:?}: expected a single name inside the fixtures directory"
        ));
    }
    if name.ends_with(".toml") || name.ends_with(".lua") {
        let path = fixtures_dir.join(name);
        return if fixture_is_inside(fixtures_dir, &path)? {
            Ok(path)
        } else {
            Err(format!(
                "fixture {name:?} not found - looked for {}.",
                path.display()
            ))
        };
    }
    let toml_path = fixtures_dir.join(format!("{name}.toml"));
    let lua_path = fixtures_dir.join(format!("{name}.lua"));
    match (
        fixture_is_inside(fixtures_dir, &toml_path)?,
        fixture_is_inside(fixtures_dir, &lua_path)?,
    ) {
        (true, true) => Err(format!(
            "fixture {name:?} ambiguous - both {} and {} exist; write the name with its extension",
            toml_path.display(),
            lua_path.display()
        )),
        (true, false) => Ok(toml_path),
        (false, true) => Ok(lua_path),
        (false, false) => Err(format!(
            "fixture {name:?} not found - looked for {} and {}.",
            toml_path.display(),
            lua_path.display()
        )),
    }
}

fn fixture_is_inside(fixtures_dir: &Path, candidate: &Path) -> Result<bool, String> {
    if !candidate.exists() {
        return Ok(false);
    }
    let root = fixtures_dir
        .canonicalize()
        .map_err(|e| format!("fixtures dir {}: {e}", fixtures_dir.display()))?;
    let resolved = candidate
        .canonicalize()
        .map_err(|e| format!("fixture {}: {e}", candidate.display()))?;
    if !resolved.starts_with(&root) {
        return Err(format!(
            "fixture path {} resolves outside the fixtures directory {}",
            candidate.display(),
            fixtures_dir.display()
        ));
    }
    Ok(true)
}

/// A running saehrimnir. Dropping it tears the process group down:
/// SIGTERM, up to [`SHUTDOWN_BUDGET`], then SIGKILL, always reaped.
pub struct MockGuard {
    child: Option<std::process::Child>,
}

impl Drop for MockGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            shutdown(&mut child);
        }
    }
}

fn signal_group(pid: u32, signal: i32) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(pid) {
        // SAFETY: plain syscall on a process group this harness created.
        let _ = unsafe { libc::kill(-pid, signal) };
    }
    #[cfg(not(unix))]
    let _ = (pid, signal);
}

fn shutdown(child: &mut std::process::Child) {
    let pid = child.id();
    #[cfg(unix)]
    signal_group(pid, libc::SIGTERM);
    #[cfg(not(unix))]
    let _ = child.kill();
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if started.elapsed() <= SHUTDOWN_BUDGET => {
                std::thread::sleep(SHUTDOWN_POLL_INTERVAL);
            }
            _ => break,
        }
    }
    log::warn!("saehrimnir did not exit within {SHUTDOWN_BUDGET:?}, escalating to SIGKILL");
    #[cfg(unix)]
    signal_group(pid, libc::SIGKILL);
    let _ = child.kill();
    let _ = child.wait();
}

/// Start the mock if the env and frontmatter both ask for one. Returns
/// `Ok(None)` when `RATATOSKR_HARNESS_MOCK_BINARY` is unset or the script
/// declares no fixture (an outer orchestrator may inject endpoints itself).
///
/// Must be called while the process is still single-threaded: on success it
/// exports the endpoint env vars into this process's environment.
pub fn start_from_env(source: &str, artefact_dir: &Path) -> Result<Option<MockGuard>, String> {
    let Some(binary) = std::env::var_os(MOCK_BINARY_ENV).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let Some(fixture_name) = frontmatter_fixture(source)? else {
        return Ok(None);
    };
    let fixtures_dir = std::env::var_os(FIXTURES_DIR_ENV)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{MOCK_BINARY_ENV} is set but {FIXTURES_DIR_ENV} is not"))?;
    let fixtures_dir = absolute(PathBuf::from(fixtures_dir))?;
    // A bare program name keeps PATH lookup; anything with a separator is
    // pinned against the current dir.
    let binary = PathBuf::from(binary);
    let binary = if binary.components().count() > 1 {
        absolute(binary)?
    } else {
        binary
    };
    let fixture = resolve_fixture(&fixtures_dir, &fixture_name)?;
    let mock_dir = artefact_dir.join("mock");
    std::fs::create_dir_all(&mock_dir).map_err(|e| format!("{}: {e}", mock_dir.display()))?;
    let readiness = mock_dir.join("readiness");
    match std::fs::remove_file(&readiness) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("remove stale {}: {e}", readiness.display())),
    }
    let stderr_path = mock_dir.join("stderr.log");
    let stderr = std::fs::File::create(&stderr_path)
        .map_err(|e| format!("{}: {e}", stderr_path.display()))?;

    let mut command = std::process::Command::new(&binary);
    command
        .arg("--fixture")
        .arg(&fixture)
        .arg("--readiness-file")
        .arg(&readiness)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr);
    configure_lifetime(&mut command);
    let child = command
        .spawn()
        .map_err(|e| format!("spawn saehrimnir {}: {e}", binary.display()))?;
    // From here on the guard owns teardown, including readiness failures.
    let mut guard = MockGuard { child: Some(child) };
    let ports = wait_for_ready(&mut guard, &readiness, &stderr_path)?;
    for (name, value) in endpoint_envs(&ports) {
        // SAFETY: called from `harness::run` before the tokio runtime, the
        // script thread, or any other thread exists, so no concurrent env
        // reader can observe the mutation.
        unsafe { std::env::set_var(name, value) };
    }
    Ok(Some(guard))
}

fn absolute(path: PathBuf) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Ok(path);
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .map_err(|e| format!("current dir: {e}"))
}

/// Own process group (so teardown reaches any helper listeners) and, on
/// Linux, `PR_SET_PDEATHSIG = SIGKILL` so a SIGKILLed harness cannot leak
/// the mock. The fork happens on the main thread, which lives until the
/// harness exits, so the thread-scoped pdeathsig is the process lifetime.
fn configure_lifetime(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: getpid is async-signal-safe; called before fork.
        let parent = unsafe { libc::getpid() };
        // SAFETY: the closure only calls async-signal-safe libc functions
        // (prctl, getppid) between fork and exec.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The parent may have died before prctl took effect.
                if libc::getppid() != parent {
                    return Err(std::io::Error::other("harness exited before mock exec"));
                }
                Ok(())
            });
        }
    }
}

fn wait_for_ready(guard: &mut MockGuard, readiness: &Path, stderr: &Path) -> Result<Ports, String> {
    let started = Instant::now();
    loop {
        let Some(child) = guard.child.as_mut() else {
            return Err("saehrimnir handle missing".into());
        };
        if let Some(status) = child
            .try_wait()
            .map_err(|e| format!("saehrimnir wait: {e}"))?
        {
            guard.child = None;
            return Err(format!(
                "saehrimnir exited ({status}) before writing the readiness sentinel; see {}",
                stderr.display()
            ));
        }
        if readiness.exists() {
            let text = std::fs::read_to_string(readiness)
                .map_err(|e| format!("{}: {e}", readiness.display()))?;
            return parse_sentinel(&text);
        }
        if started.elapsed() > READINESS_BUDGET {
            return Err(format!(
                "saehrimnir did not write a readiness sentinel within {READINESS_BUDGET:?}"
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

// ---------------------------------------------------------------------------
// Bench outputs
// ---------------------------------------------------------------------------

/// Markers emitted via `harness.marker`, as (UNIX epoch microseconds, name),
/// in emission order.
static MARKERS: Mutex<Vec<(i64, String)>> = Mutex::new(Vec::new());
/// Pretty JSON of the last `harness.write_summary` object.
static LAST_SUMMARY: Mutex<Option<String>> = Mutex::new(None);

pub fn record_marker(timestamp_us: i64, name: &str) {
    MARKERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((timestamp_us, name.to_owned()));
}

pub fn record_summary(text: &str) {
    *LAST_SUMMARY.lock().unwrap_or_else(PoisonError::into_inner) = Some(text.to_owned());
}

/// The bench span, in microseconds: from the LAST `SYNC_START` to the
/// first `SYNC_END` strictly after it, over markers sorted by timestamp
/// (stable on emission order). `None` when no such pair exists. This is
/// the rule the external bench used for its marker span.
pub fn marker_span_us(markers: &[(i64, String)]) -> Option<i64> {
    let mut sorted: Vec<&(i64, String)> = markers.iter().collect();
    sorted.sort_by_key(|(ts, _)| *ts);
    let begin = sorted.iter().rfind(|(_, name)| name == SPAN_START)?.0;
    let finish = sorted
        .iter()
        .find(|(ts, name)| name == SPAN_END && *ts > begin)?
        .0;
    finish.checked_sub(begin)
}

/// Write the optional bench files. Called once at the end of every
/// `harness::run`, whatever the outcome.
#[allow(
    clippy::cast_precision_loss,
    reason = "millisecond spans of a test run fit f64 exactly"
)]
pub fn write_bench_outputs(success: bool, error: Option<&str>, wall: Duration) {
    if let Some(path) = std::env::var_os(SUMMARY_FILE_ENV).filter(|v| !v.is_empty()) {
        let text = LAST_SUMMARY
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| "{}".to_owned());
        if let Err(e) = std::fs::write(&path, text) {
            log::warn!("write {SUMMARY_FILE_ENV}={path:?}: {e}");
        }
    }
    if let Some(path) = std::env::var_os(RESULT_FILE_ENV).filter(|v| !v.is_empty()) {
        let span = {
            let markers = MARKERS.lock().unwrap_or_else(PoisonError::into_inner);
            marker_span_us(&markers)
        };
        let record = serde_json::json!({
            "success": success,
            "error": error,
            "marker_span_ms": span.map(|us| us as f64 / 1000.0),
            "wall_ms": wall.as_secs_f64() * 1000.0,
        });
        if let Err(e) = std::fs::write(&path, format!("{record}\n")) {
            log::warn!("write {RESULT_FILE_ENV}={path:?}: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn parses_canonical_sentinel() {
        let text = "JMAP 12345\nIMAP 23456\nSMTP 34567\nGRAPH 45678\nGMAIL 56789\nCALDAV 60000\nCARDDAV 60500\nPEOPLE 61000\nGCAL 62000\n";
        assert_eq!(
            parse_sentinel(text).unwrap(),
            [
                12345, 23456, 34567, 45678, 56789, 60000, 60500, 61000, 62000
            ]
        );
    }

    #[test]
    fn tolerates_blank_lines_and_arbitrary_order() {
        let text =
            "\nGMAIL 5\n\nCALDAV 6\nGRAPH 4\nJMAP 1\nIMAP 2\nSMTP 3\nCARDDAV 9\nPEOPLE 7\nGCAL 8\n";
        assert_eq!(parse_sentinel(text).unwrap(), [1, 2, 3, 4, 5, 6, 9, 7, 8]);
    }

    #[test]
    fn missing_entry_errors_with_named_protocols() {
        let msg = parse_sentinel("JMAP 1\nIMAP 2\nGMAIL 3\n").unwrap_err();
        assert!(msg.contains("missing entries"), "got: {msg}");
        for name in ["SMTP", "GRAPH", "CALDAV", "CARDDAV", "PEOPLE", "GCAL"] {
            assert!(msg.contains(name), "got: {msg}");
        }
    }

    #[test]
    fn duplicate_entry_errors() {
        let text = "JMAP 1\nIMAP 2\nSMTP 3\nGRAPH 4\nGMAIL 5\nCALDAV 6\nCARDDAV 9\nPEOPLE 7\nGCAL 8\nJMAP 9\n";
        let err = parse_sentinel(text).unwrap_err();
        assert!(err.contains("duplicate JMAP"), "got: {err}");
    }

    #[test]
    fn unknown_protocol_errors() {
        let err = parse_sentinel("JMAP 1\nXMPP 9\n").unwrap_err();
        assert!(err.contains("unknown protocol"), "got: {err}");
    }

    #[test]
    fn unparseable_port_errors() {
        let msg = parse_sentinel("JMAP not-a-number\n").unwrap_err();
        assert!(msg.contains("port"), "got: {msg}");
        assert!(msg.contains("JMAP"), "got: {msg}");
    }

    #[test]
    fn port_out_of_range_errors() {
        let err = parse_sentinel("JMAP 70000\n").unwrap_err();
        assert!(err.contains("port"), "got: {err}");
    }

    #[test]
    fn line_with_only_a_name_errors() {
        let err = parse_sentinel("JMAP\n").unwrap_err();
        assert!(err.contains("no port"), "got: {err}");
    }

    #[test]
    fn endpoint_shapes_follow_protocol_kind() {
        let envs = endpoint_envs(&[1, 2, 3, 4, 5, 6, 7, 8, 9]);
        let pair = |name: &'static str, value: &str| (name, String::from(value));
        assert_eq!(
            envs[0],
            pair("RATATOSKR_TEST_JMAP_ENDPOINT", "http://127.0.0.1:1")
        );
        assert_eq!(envs[1], pair("RATATOSKR_TEST_IMAP_ENDPOINT", "127.0.0.1:2"));
        assert_eq!(envs[2], pair("RATATOSKR_TEST_SMTP_ENDPOINT", "127.0.0.1:3"));
        assert_eq!(
            envs[8],
            pair("RATATOSKR_TEST_GCAL_ENDPOINT", "http://127.0.0.1:9")
        );
    }

    #[test]
    fn frontmatter_fixture_extraction() {
        let src = "-- description: x\n-- fixture: jmap-small\n-- ceiling: 30s\nlocal a = 1\n";
        assert_eq!(
            frontmatter_fixture(src).unwrap().as_deref(),
            Some("jmap-small")
        );
        assert_eq!(frontmatter_fixture("-- description: none\n").unwrap(), None);
        // Leading blank lines are skipped, a blank line ends the block.
        assert_eq!(
            frontmatter_fixture("\n-- fixture: a\n").unwrap().as_deref(),
            Some("a")
        );
        assert_eq!(
            frontmatter_fixture("-- x: y\n\n-- fixture: a\n").unwrap(),
            None
        );
        // Code ends the block.
        assert_eq!(
            frontmatter_fixture("local a\n-- fixture: a\n").unwrap(),
            None
        );
        // `fixtures:` is a different key.
        assert_eq!(frontmatter_fixture("-- fixtures: a\n").unwrap(), None);
        assert!(frontmatter_fixture("-- fixture: \n").is_err());
        assert!(frontmatter_fixture("-- fixture a\n").is_err());
        assert!(frontmatter_fixture("-- fixture: a\n-- fixture: b\n").is_err());
    }

    #[test]
    fn marker_span_uses_last_start_and_first_end_after_it() {
        let m = |ts, name: &str| (ts, name.to_owned());
        assert_eq!(
            marker_span_us(&[m(10, "SYNC_START"), m(50, "SYNC_END")]),
            Some(40)
        );
        // Last start wins; first end after it wins.
        assert_eq!(
            marker_span_us(&[
                m(10, "SYNC_START"),
                m(20, "SYNC_START"),
                m(30, "OTHER"),
                m(45, "SYNC_END"),
                m(90, "SYNC_END"),
            ]),
            Some(25)
        );
        // Ends before the last start do not count.
        assert_eq!(
            marker_span_us(&[m(10, "SYNC_START"), m(20, "SYNC_END"), m(30, "SYNC_START")]),
            None
        );
        assert_eq!(marker_span_us(&[m(10, "SYNC_START")]), None);
        assert_eq!(marker_span_us(&[m(10, "SYNC_END")]), None);
        assert_eq!(marker_span_us(&[]), None);
        // Sorted by timestamp, not emission order; equal timestamps are not a span.
        assert_eq!(
            marker_span_us(&[m(50, "SYNC_END"), m(10, "SYNC_START")]),
            Some(40)
        );
        assert_eq!(
            marker_span_us(&[m(10, "SYNC_START"), m(10, "SYNC_END")]),
            None
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/harness-mock-tests")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolve_fixture_rules() {
        let dir = scratch("resolve");
        std::fs::write(dir.join("alpha.toml"), "").unwrap();
        std::fs::write(dir.join("beta.lua"), "").unwrap();
        std::fs::write(dir.join("gamma.toml"), "").unwrap();
        std::fs::write(dir.join("gamma.lua"), "").unwrap();
        assert_eq!(
            resolve_fixture(&dir, "alpha").unwrap(),
            dir.join("alpha.toml")
        );
        assert_eq!(resolve_fixture(&dir, "beta").unwrap(), dir.join("beta.lua"));
        assert!(
            resolve_fixture(&dir, "gamma")
                .unwrap_err()
                .contains("ambiguous")
        );
        assert_eq!(
            resolve_fixture(&dir, "gamma.lua").unwrap(),
            dir.join("gamma.lua")
        );
        assert_eq!(
            resolve_fixture(&dir, "gamma.toml").unwrap(),
            dir.join("gamma.toml")
        );
        let err = resolve_fixture(&dir, "alpha.lua").unwrap_err();
        assert!(
            err.contains("not found") && err.contains("alpha.lua"),
            "got: {err}"
        );
        let err = resolve_fixture(&dir, "ghost").unwrap_err();
        assert!(
            err.contains("not found") && err.contains("ghost"),
            "got: {err}"
        );
        for name in ["../outside", "nested/fixture", "..\\outside", "/abs/x.toml"] {
            let err = resolve_fixture(&dir, name).unwrap_err();
            assert!(err.contains("invalid fixture name"), "got: {err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_fixture_rejects_symlink_escape() {
        let dir = scratch("symlink_escape");
        let outside = scratch("symlink_target").join("secret.toml");
        std::fs::write(&outside, "").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("external.toml")).unwrap();
        let err = resolve_fixture(&dir, "external.toml").unwrap_err();
        assert!(err.contains("outside the fixtures directory"), "got: {err}");
    }
}
