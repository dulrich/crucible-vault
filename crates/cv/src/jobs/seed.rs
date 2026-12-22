//! The text of `cv tracker seed` (plan multi-host-hub WP-4).

use anyhow::{Result, anyhow};
use cv_protocol::{JobState, TrackerSeedResult};
use serde_json::{Map, Value};

use super::render::render_counts;
use super::wire::enum_str;

/// A completed seed that could not read every source: `text` is its normal output, printed
/// before the error, which exits 1.
#[derive(Debug)]
pub(super) struct Partial {
    pub(super) text: String,
    failed: usize,
}

impl std::fmt::Display for Partial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} source(s) could not be read; nothing was recorded for them",
            self.failed
        )
    }
}

impl std::error::Error for Partial {}

/// The counts as `<kind>_<count>=<n>` lines, then one line per failed source and the report path.
/// A failed source is a [`Partial`] error; a job that did not complete is an error.
pub(super) fn render(r: TrackerSeedResult) -> Result<String> {
    let o = match r.outcome {
        Some(o) if r.status == JobState::Done => o,
        _ => {
            return Err(anyhow!(
                "tracker seed job {} {}{}",
                r.job_id,
                enum_str(r.status),
                r.message.map(|m| format!(": {m}")).unwrap_or_default()
            ));
        }
    };
    let mut counts = Map::new();
    counts.insert("apply".into(), Value::Bool(o.apply));
    for k in &o.kinds {
        let mut put = |name: &str, v: Value| counts.insert(format!("{}_{name}", k.kind), v);
        if k.disabled {
            put("disabled", true.into());
            continue;
        }
        put("sources", k.sources.into());
        put("excluded", k.excluded.into());
        put("invalid", k.invalid.into());
        put("failed", k.failed.into());
        put("seen", k.seen.into());
        put("old", k.old.into());
        put("new", k.new.into());
        put("undated", k.undated.into());
    }
    let mut text = render_counts(&counts);
    for f in &o.failed_sources {
        let name = f.name.replace(char::is_control, " ");
        text.push_str(&format!("failed {} {name}: {}\n", f.kind, f.reason));
    }
    text.push_str(&format!("report={}\n", o.report));
    if o.failed_sources.is_empty() {
        Ok(text)
    } else {
        Err(Partial {
            text,
            failed: o.failed_sources.len(),
        }
        .into())
    }
}

#[cfg(test)]
mod tests {
    use cv_protocol::{TrackerSeedFailure, TrackerSeedKind, TrackerSeedOutcome};

    use super::*;

    #[test]
    fn renders_counts_failed_sources_and_the_report() {
        let mut o = TrackerSeedOutcome {
            apply: true,
            before: "2026-12-10T12:00:00-06:00".into(),
            kinds: vec![
                TrackerSeedKind {
                    kind: "youtube".into(),
                    disabled: true,
                    ..TrackerSeedKind::default()
                },
                TrackerSeedKind {
                    kind: "blog".into(),
                    sources: 2,
                    old: 3,
                    ..TrackerSeedKind::default()
                },
            ],
            failed_sources: Vec::new(),
            report: "/s/tracker-seed/x-apply.tsv".into(),
        };
        let result = |outcome, status| TrackerSeedResult {
            job_id: "j".into(),
            status,
            message: None,
            outcome,
        };
        let counts = "apply=true\nblog_excluded=0\nblog_failed=0\nblog_invalid=0\nblog_new=0\nblog_old=3\nblog_seen=0\nblog_sources=2\nblog_undated=0\nyoutube_disabled=true\n";
        let report = "report=/s/tracker-seed/x-apply.tsv\n";
        assert_eq!(
            render(result(Some(o.clone()), JobState::Done)).unwrap(),
            format!("{counts}{report}")
        );
        o.failed_sources.push(TrackerSeedFailure {
            kind: "blog".into(),
            name: "Gone\nFeed".into(),
            reason: "blog-feed: not found (HTTP 404)".into(),
        });
        let err = render(result(Some(o), JobState::Done)).unwrap_err();
        assert_eq!(
            err.downcast_ref::<Partial>().unwrap().text,
            format!("{counts}failed blog Gone Feed: blog-feed: not found (HTTP 404)\n{report}")
        );
        let err = render(result(None, JobState::Failed)).unwrap_err();
        assert_eq!(err.to_string(), "tracker seed job j failed");
    }
}
