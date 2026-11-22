//! Timing budgets, the frontmatter duration grammar, and human-facing
//! duration formatting.

use std::time::Duration;

/// Time allowed for saehrimnir to publish its readiness sentinel.
pub(crate) const READINESS_BUDGET: Duration = Duration::from_secs(10);

/// Grace period before a stopped mock server is escalated to SIGKILL.
pub(crate) const SHUTDOWN_BUDGET: Duration = Duration::from_millis(1500);

/// Grace period for the harness child after an interrupt. Shorter than
/// [`SHUTDOWN_BUDGET`] on purpose: `brokkr run` gives this tool 1.5 s after
/// forwarding SIGTERM before it SIGKILLs us, and the harness child lives in
/// its own process group, so we must finish escalating before that or the
/// child is orphaned.
pub(crate) const INTERRUPT_GRACE: Duration = Duration::from_millis(1000);

/// Default per-script wall-clock ceiling when frontmatter omits one.
pub(crate) const DEFAULT_CEILING: Duration = Duration::from_secs(60);

/// Poll cadence for readiness and signal waits.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Poll cadence while waiting for a child to exit.
pub(crate) const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Parse the positive integer duration grammar used by script frontmatter.
/// Bare numbers mean seconds; supported suffixes are `ms`, `s`, `m`, and `h`.
pub(crate) fn parse_duration(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let split = value
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map_or(value.len(), |(i, _)| i);
    let (num_part, unit) = value.split_at(split);
    let n: u64 = num_part.parse().ok()?;
    if n == 0 {
        return None;
    }
    match unit {
        "" | "s" => Some(Duration::from_secs(n)),
        "ms" => Some(Duration::from_millis(n)),
        "m" => Some(Duration::from_secs(n.checked_mul(60)?)),
        "h" => Some(Duration::from_secs(n.checked_mul(3600)?)),
        _ => None,
    }
}

/// Format a duration in the same grammar accepted by [`parse_duration`].
pub(crate) fn format_frontmatter_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    let secs = duration.as_secs();
    if !duration.subsec_nanos().is_multiple_of(1_000_000)
        || secs == 0
        || duration.subsec_millis() != 0
    {
        return format!("{millis}ms");
    }
    if secs.is_multiple_of(3600) {
        return format!("{}h", secs / 3600);
    }
    if secs.is_multiple_of(60) {
        return format!("{}m", secs / 60);
    }
    format!("{secs}s")
}

/// Human-facing duration: `412ms`, `3.4s`, `2m05s`.
pub(crate) fn format_ms(ms: u128) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{}.{}s", ms / 1000, (ms % 1000) / 100)
    } else {
        let secs = ms / 1000;
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

pub(crate) fn format_duration(d: Duration) -> String {
    format_ms(d.as_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_spelling_round_trips_at_millisecond_precision() {
        for duration in [
            Duration::from_millis(1),
            Duration::from_millis(500),
            Duration::from_millis(1_500),
            Duration::from_secs(1),
            Duration::from_secs(90),
            Duration::from_secs(120),
            Duration::from_secs(3_600),
            Duration::from_secs(7_200),
        ] {
            let spelling = format_frontmatter_duration(duration);
            assert_eq!(parse_duration(&spelling), Some(duration), "{spelling}");
        }
    }

    #[test]
    fn format_ms_shapes() {
        assert_eq!(format_ms(412), "412ms");
        assert_eq!(format_ms(3_456), "3.4s");
        assert_eq!(format_ms(125_000), "2m05s");
    }
}
