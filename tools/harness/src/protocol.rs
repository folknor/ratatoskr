//! The saehrimnir protocol registry, readiness-sentinel parsing and fixture
//! resolution.
//!
//! Ported from brokkr's `ratatoskr::saehrimnir`. The app's Lua runtime owns
//! the mock lifecycle for `service` and `sync` runs and carries its own copy
//! of these rules; this copy serves `mock-serve` and the up-front fixture
//! validation. The duplication is deliberate: it keeps this tool's crate
//! graph separate from the app's.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail};

const MOCK_HOST: &str = "127.0.0.1";

/// `discovery` is a harness annotation for WebFinger tests; saehrimnir
/// serves it through JMAP and does not expose a separate listener.
const DISCOVERY_ANNOTATION: &str = "discovery";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndpointFormat {
    /// `http://host:port`, for the JSON-over-HTTP protocols.
    HttpOrigin,
    /// `host:port`, for the stream protocols.
    HostPort,
}

/// A protocol exposed by saehrimnir's readiness sentinel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protocol {
    Jmap,
    Imap,
    Smtp,
    Graph,
    Gmail,
    Caldav,
    Carddav,
    People,
    Gcal,
}

/// The one place the protocol list is spelled: variant, lowercase name,
/// sentinel name, endpoint shape.
const REGISTRY: [(Protocol, &str, &str, EndpointFormat); 9] = [
    (Protocol::Jmap, "jmap", "JMAP", EndpointFormat::HttpOrigin),
    (Protocol::Imap, "imap", "IMAP", EndpointFormat::HostPort),
    (Protocol::Smtp, "smtp", "SMTP", EndpointFormat::HostPort),
    (
        Protocol::Graph,
        "graph",
        "GRAPH",
        EndpointFormat::HttpOrigin,
    ),
    (
        Protocol::Gmail,
        "gmail",
        "GMAIL",
        EndpointFormat::HttpOrigin,
    ),
    (
        Protocol::Caldav,
        "caldav",
        "CALDAV",
        EndpointFormat::HttpOrigin,
    ),
    (
        Protocol::Carddav,
        "carddav",
        "CARDDAV",
        EndpointFormat::HttpOrigin,
    ),
    (
        Protocol::People,
        "people",
        "PEOPLE",
        EndpointFormat::HttpOrigin,
    ),
    (Protocol::Gcal, "gcal", "GCAL", EndpointFormat::HttpOrigin),
];

impl Protocol {
    pub(crate) const COUNT: usize = REGISTRY.len();

    pub(crate) fn all() -> impl Iterator<Item = Self> {
        REGISTRY.into_iter().map(|row| row.0)
    }

    fn row(self) -> (Self, &'static str, &'static str, EndpointFormat) {
        REGISTRY[self.index()]
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }

    pub(crate) fn name(self) -> &'static str {
        self.row().1
    }

    pub(crate) fn sentinel_name(self) -> &'static str {
        self.row().2
    }

    fn from_sentinel(name: &str) -> Option<Self> {
        Self::all().find(|p| p.sentinel_name() == name)
    }

    pub(crate) fn endpoint(self, port: u16) -> String {
        match self.row().3 {
            EndpointFormat::HttpOrigin => format!("http://{MOCK_HOST}:{port}"),
            EndpointFormat::HostPort => format!("{MOCK_HOST}:{port}"),
        }
    }
}

pub(crate) fn is_protocol_name(name: &str) -> bool {
    name == DISCOVERY_ANNOTATION || Protocol::all().any(|p| p.name() == name)
}

/// The accepted `protocol` frontmatter values, for refusal messages.
pub(crate) fn protocol_names_phrase() -> String {
    let mut phrase = String::from("one of ");
    for protocol in Protocol::all() {
        phrase.push_str(protocol.name());
        phrase.push_str(", ");
    }
    phrase.push_str("or ");
    phrase.push_str(DISCOVERY_ANNOTATION);
    phrase
}

/// Per-protocol listening ports parsed out of the readiness sentinel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Endpoints {
    ports: [u16; Protocol::COUNT],
}

impl Endpoints {
    pub(crate) fn port(&self, protocol: Protocol) -> u16 {
        self.ports[protocol.index()]
    }
}

/// Parse saehrimnir's readiness sentinel: exactly one `<NAME> <port>` line
/// per [`Protocol`], in any order. Blank lines are tolerated; duplicate,
/// missing, unknown and unparseable entries all fail loudly.
pub(crate) fn parse_sentinel(text: &str) -> Result<Endpoints> {
    let mut ports = [None; Protocol::COUNT];
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let lineno = lineno + 1;
        let Some((name, rest)) = line.split_once(char::is_whitespace) else {
            bail!("saehrimnir sentinel line {lineno} has no port: {raw:?}");
        };
        let port_str = rest.trim();
        let port: u16 = port_str.parse().with_context(|| {
            format!("saehrimnir sentinel line {lineno}: port {port_str:?} for {name}")
        })?;
        let Some(protocol) = Protocol::from_sentinel(name) else {
            let expected = Protocol::all()
                .map(Protocol::sentinel_name)
                .collect::<Vec<_>>()
                .join(" / ");
            bail!(
                "saehrimnir sentinel line {lineno}: unknown protocol {name:?} (expected {expected})"
            );
        };
        let slot = &mut ports[protocol.index()];
        if slot.is_some() {
            bail!(
                "saehrimnir sentinel: duplicate {} entry",
                protocol.sentinel_name()
            );
        }
        *slot = Some(port);
    }
    let mut resolved = [0u16; Protocol::COUNT];
    let mut missing = Vec::new();
    for protocol in Protocol::all() {
        match ports[protocol.index()] {
            Some(port) => resolved[protocol.index()] = port,
            None => missing.push(protocol.sentinel_name()),
        }
    }
    if !missing.is_empty() {
        bail!(
            "saehrimnir sentinel missing entries: {}",
            missing.join(", ")
        );
    }
    Ok(Endpoints { ports: resolved })
}

/// Pick the file for a fixture name. `.toml` and `.lua` are both valid
/// saehrimnir fixture formats. A name carrying one of those extensions is
/// taken literally (the hatch when both files coexist); a bare stem picks
/// whichever exists and refuses if both do.
pub(crate) fn resolve_fixture(fixtures_dir: &Path, name: &str) -> Result<PathBuf> {
    validate_fixture_name(name)?;
    if name.ends_with(".toml") || name.ends_with(".lua") {
        let path = fixtures_dir.join(name);
        if fixture_is_inside(fixtures_dir, &path)? {
            return Ok(path);
        }
        bail!(
            "fixture {name:?} not found - looked for {}.",
            path.display()
        );
    }
    let toml_path = fixtures_dir.join(format!("{name}.toml"));
    let lua_path = fixtures_dir.join(format!("{name}.lua"));
    match (
        fixture_is_inside(fixtures_dir, &toml_path)?,
        fixture_is_inside(fixtures_dir, &lua_path)?,
    ) {
        (true, true) => bail!(
            "fixture {name:?} ambiguous - both {} and {} exist. Disambiguate by \
             writing the fixture name with its extension (e.g. {name:?}.toml or {name:?}.lua).",
            toml_path.display(),
            lua_path.display()
        ),
        (true, false) => Ok(toml_path),
        (false, true) => Ok(lua_path),
        (false, false) => bail!(
            "fixture {name:?} not found - looked for {} and {}.",
            toml_path.display(),
            lua_path.display()
        ),
    }
}

fn validate_fixture_name(name: &str) -> Result<()> {
    let mut components = Path::new(name).components();
    let single_normal = matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
        && !name.contains('/')
        && !name.contains('\\');
    if !single_normal {
        bail!(
            "invalid fixture name {name:?}: expected a single name inside the configured fixtures directory"
        );
    }
    Ok(())
}

/// Existing fixture files must resolve below the configured directory, which
/// also rejects a symlink pointing out of the fixture tree.
fn fixture_is_inside(fixtures_dir: &Path, candidate: &Path) -> Result<bool> {
    if !candidate.exists() {
        return Ok(false);
    }
    let root = fixtures_dir
        .canonicalize()
        .with_context(|| format!("canonicalize {}", fixtures_dir.display()))?;
    let resolved = candidate
        .canonicalize()
        .with_context(|| format!("canonicalize {}", candidate.display()))?;
    if !resolved.starts_with(&root) {
        bail!(
            "fixture path {} resolves outside the configured fixtures directory {}",
            candidate.display(),
            fixtures_dir.display()
        );
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn registry_order_matches_discriminants() {
        for (i, row) in REGISTRY.iter().enumerate() {
            assert_eq!(row.0.index(), i);
        }
    }

    #[test]
    fn parses_canonical_sentinel() {
        let text = "JMAP 12345\nIMAP 23456\nSMTP 34567\nGRAPH 45678\nGMAIL 56789\nCALDAV 60000\nCARDDAV 60500\nPEOPLE 61000\nGCAL 62000\n";
        let ep = parse_sentinel(text).unwrap();
        assert_eq!(ep.port(Protocol::Jmap), 12345);
        assert_eq!(ep.port(Protocol::Gcal), 62000);
    }

    #[test]
    fn tolerates_blank_lines_and_arbitrary_order() {
        let text =
            "\nGMAIL 5\n\nCALDAV 6\nGRAPH 4\nJMAP 1\nIMAP 2\nSMTP 3\nCARDDAV 9\nPEOPLE 7\nGCAL 8\n";
        let ep = parse_sentinel(text).unwrap();
        assert_eq!(ep.port(Protocol::Jmap), 1);
        assert_eq!(ep.port(Protocol::Imap), 2);
        assert_eq!(ep.port(Protocol::Smtp), 3);
        assert_eq!(ep.port(Protocol::Graph), 4);
        assert_eq!(ep.port(Protocol::Gmail), 5);
        assert_eq!(ep.port(Protocol::Caldav), 6);
        assert_eq!(ep.port(Protocol::People), 7);
        assert_eq!(ep.port(Protocol::Gcal), 8);
        assert_eq!(ep.port(Protocol::Carddav), 9);
    }

    #[test]
    fn missing_entry_errors_with_named_protocols() {
        let msg = parse_sentinel("JMAP 1\nIMAP 2\nGMAIL 3\n")
            .unwrap_err()
            .to_string();
        assert!(msg.contains("missing entries"), "got: {msg}");
        for name in ["SMTP", "GRAPH", "CALDAV", "CARDDAV", "PEOPLE", "GCAL"] {
            assert!(msg.contains(name), "got: {msg}");
        }
    }

    #[test]
    fn duplicate_entry_errors() {
        let text = "JMAP 1\nIMAP 2\nSMTP 3\nGRAPH 4\nGMAIL 5\nCALDAV 6\nCARDDAV 9\nPEOPLE 7\nGCAL 8\nJMAP 9\n";
        let err = parse_sentinel(text).unwrap_err().to_string();
        assert!(err.contains("duplicate JMAP"), "got: {err}");
    }

    #[test]
    fn bad_lines_error() {
        let err = parse_sentinel("JMAP 1\nXMPP 9\n").unwrap_err().to_string();
        assert!(err.contains("unknown protocol"), "got: {err}");
        let err = format!("{:#}", parse_sentinel("JMAP not-a-number\n").unwrap_err());
        assert!(err.contains("port") && err.contains("JMAP"), "got: {err}");
        let err = format!("{:#}", parse_sentinel("JMAP 70000\n").unwrap_err());
        assert!(err.contains("port"), "got: {err}");
        let err = parse_sentinel("JMAP\n").unwrap_err().to_string();
        assert!(err.contains("no port"), "got: {err}");
    }

    #[test]
    fn endpoint_shapes() {
        assert_eq!(Protocol::Jmap.endpoint(5), "http://127.0.0.1:5");
        assert_eq!(Protocol::Imap.endpoint(5), "127.0.0.1:5");
    }

    #[test]
    fn protocol_names() {
        assert!(is_protocol_name("jmap"));
        assert!(is_protocol_name("discovery"));
        assert!(!is_protocol_name("imapp"));
    }

    fn dir(name: &str) -> PathBuf {
        crate::test_scratch::scratch("protocol", name)
    }

    #[test]
    fn resolve_fixture_picks_the_existing_extension() {
        let d = dir("single_ext");
        std::fs::write(d.join("alpha.toml"), "").unwrap();
        std::fs::write(d.join("beta.lua"), "").unwrap();
        assert_eq!(resolve_fixture(&d, "alpha").unwrap(), d.join("alpha.toml"));
        assert_eq!(resolve_fixture(&d, "beta").unwrap(), d.join("beta.lua"));
    }

    #[test]
    fn resolve_fixture_ambiguity_and_explicit_extension() {
        let d = dir("both");
        std::fs::write(d.join("gamma.toml"), "").unwrap();
        std::fs::write(d.join("gamma.lua"), "").unwrap();
        let err = resolve_fixture(&d, "gamma").unwrap_err().to_string();
        assert!(err.contains("ambiguous"), "got: {err}");
        assert_eq!(
            resolve_fixture(&d, "gamma.lua").unwrap(),
            d.join("gamma.lua")
        );
        let err = resolve_fixture(&d, "ghost.lua").unwrap_err().to_string();
        assert!(err.contains("not found") && err.contains("ghost.lua"));
        let err = resolve_fixture(&d, "ghost").unwrap_err().to_string();
        assert!(err.contains("not found") && err.contains("ghost"));
    }

    #[test]
    fn resolve_fixture_rejects_escapes() {
        let d = dir("escape");
        for name in ["../outside", "nested/fixture", "..\\outside", "/abs.toml"] {
            let err = resolve_fixture(&d, name).unwrap_err().to_string();
            assert!(err.contains("invalid fixture name"), "got: {err}");
        }
        let outside = dir("escape_target").join("secret.toml");
        std::fs::write(&outside, "").unwrap();
        std::os::unix::fs::symlink(&outside, d.join("external.toml")).unwrap();
        let err = resolve_fixture(&d, "external.toml")
            .unwrap_err()
            .to_string();
        assert!(err.contains("outside the configured fixtures directory"));
    }
}
