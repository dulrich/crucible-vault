//! `cv intake pending [--days N] [--verbose]` (plan `intake-foundations` WP-1): for every intake
//! note dated in the last N days (default `pipelines.toml` `[intake_converge] window_days`), which stages are done and why the others are
//! not, judged by [`cv_ingest::stage::stage_states`] through the shared facts builder
//! ([`crate::note_facts`], plan `intake-stage-jobs` WP-2) under the configured attempt cap ([`note_facts::attempt_cap`]).
//!
//! Daemon-free and read-only (the `cv removals export` shape): `index.db` (the current
//! generation), `state.db` and `search.db` are opened read-only and never migrated or created;
//! notes are read from the vault filesystem and the config from `CV_CONFIG_DIR`. A `state.db` without the v22 `stage_outcomes` table
//! (or none at all) has no recorded outcomes (and, when absent, no image records).
//!
//! **Population.** The intake classifier of `steps::intake_kind`: `post-id` → blog, `message-id`
//! → mail, a YouTube `source` → youtube, any other `source` → clip; markdown notes outside
//! `.trash/`, the index's skipped dirs and `_`/`.`-prefixed top folders, whose note
//! date is inside the window ([`note_facts::windowed_candidates`], the sweep's population too):
//! the frontmatter `created` date (`YYYY-MM-DD` as UTC midnight, or an ISO date-time), else the
//! day-folder date; a note with neither is outside (file times are never read).
//! The first output line names the vault root read.
//!
//! **Facts**: [`crate::note_facts`] (the one builder the runner's stage guard reads too).
//!
//! **Output.** Aggregate counts per stage and state; `--verbose` adds one line per note with an
//! unsettled stage (kind, path, and each unsettled stage's state).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{Context, Result};
use cv_actions::ConfigSet;
use cv_index::Reader;
use cv_ingest::stage::{IntakeKind, Stage, State};
use cv_search::IndexedHashes;
use cv_state::StateReader;

use crate::config::Config;
use crate::note_facts::{self, FactEnv};

/// Usage line(s) for `cv --help` (part of [`crate::jobs::USAGE`]).
pub const USAGE: &str = "  cv intake pending [--days N] [--verbose]   read-only, daemon-free: intake notes dated in the last N days (default [intake_converge] window_days) by stage and state; --verbose lists each unfinished note\n";

/// Where the report reads from.
#[derive(Debug, Clone)]
pub struct Sources {
    pub vault: PathBuf,
    pub index_db: PathBuf,
    pub state_db: PathBuf,
    pub search_db: PathBuf,
    /// `CV_CONFIG_DIR` (`auto_file`'s kind rules, the finalize decision, the channel step); a
    /// missing directory is an empty config.
    pub config_dir: PathBuf,
}

/// `cv intake pending …` with parsed options; returns the exit code.
pub fn run(days: Option<u32>, verbose: bool) -> i32 {
    // The socket is unused; a missing XDG_RUNTIME_DIR must not stop a read-only report.
    let r = Config::resolve(|k| {
        std::env::var(k)
            .ok()
            .or_else(|| (k == "CV_SOCKET").then(|| "/nonexistent".to_owned()))
    })
    .and_then(|c| {
        let src = Sources {
            vault: c.vault,
            index_db: c.index_db,
            state_db: c.state_db,
            search_db: c.search_db,
            config_dir: c.config_dir,
        };
        report(&src, crate::now_ms(), days, verbose)
    });
    match r {
        Ok(text) => {
            print!("{text}");
            0
        }
        Err(e) => {
            eprintln!("cv: {e:#}");
            1
        }
    }
}

/// Builds the report text at clock `now_ms`; `days` overrides the configured window
/// (`[intake_converge] window_days`).
pub fn report(src: &Sources, now_ms: i64, days: Option<u32>, verbose: bool) -> Result<String> {
    let reader = Reader::open_current(&src.index_db)
        .with_context(|| format!("opening the index at {}", src.index_db.display()))?;
    let state = if src.state_db.is_file() {
        Some(
            StateReader::open(&src.state_db)
                .with_context(|| format!("opening {}", src.state_db.display()))?,
        )
    } else {
        None
    };
    let indexed = IndexedHashes::open_read_only(&src.search_db)
        .with_context(|| format!("opening {}", src.search_db.display()))?;
    let mut config = ConfigSet::new();
    if src.config_dir.is_dir() {
        crate::runner::load_config_dir(&src.config_dir, &mut config);
    }
    let env = FactEnv {
        vault: &src.vault,
        config: &config,
        reader: &reader,
        state: state.as_ref().map(|s| s as &dyn cv_state::IntakeRead),
        indexed: Some(&indexed),
    };

    let days = days.unwrap_or(config.pipelines().intake_converge.window_days);
    let cap = note_facts::attempt_cap(&config);
    let since = note_facts::window_start(now_ms, days);
    let mut notes = 0_usize;
    let mut by_kind: BTreeMap<IntakeKind, usize> = BTreeMap::new();
    let mut counts: BTreeMap<(Stage, &'static str), usize> = BTreeMap::new();
    let mut lines = Vec::new();
    for path in note_facts::windowed_candidates(&reader, &config, since)? {
        let Some(view) = note_facts::note_view(&env, &path)? else {
            continue;
        };
        let kind = view.kind();
        let states = view.states(cap);
        notes += 1;
        *by_kind.entry(kind).or_default() += 1;
        for (stage, st) in &states {
            *counts.entry((*stage, st.as_str())).or_default() += 1;
        }
        if verbose {
            let open: Vec<String> = states
                .iter()
                .filter(|(_, s)| !s.is_settled())
                .map(|(stage, s)| format!("{}={}", stage.as_str(), describe(s)))
                .collect();
            if !open.is_empty() {
                lines.push(format!("{} {path}: {}", kind.as_str(), open.join(" ")));
            }
        }
    }
    let mut out = format!("vault: {}\n", src.vault.display());
    out.push_str(&render(notes, days, &by_kind, &counts, &lines));
    Ok(out)
}

fn describe(s: &State) -> String {
    match s {
        State::Skipped { reason: r } => format!("skipped({r})"),
        State::Failed { attempts: n } => format!("failed({n})"),
        State::Exhausted { attempts: n } => format!("exhausted({n})"),
        other => other.as_str().to_owned(),
    }
}

const STATES: [&str; 7] = [
    "done",
    "pending",
    "skipped",
    "unfinished",
    "failed",
    "exhausted",
    "stuck",
];
fn render(
    notes: usize,
    days: u32,
    by_kind: &BTreeMap<IntakeKind, usize>,
    counts: &BTreeMap<(Stage, &'static str), usize>,
    lines: &[String],
) -> String {
    let mut out = format!("intake notes (last {days} days): {notes}");
    for k in IntakeKind::ALL {
        let _ = write!(
            out,
            " {}={}",
            k.as_str(),
            by_kind.get(&k).copied().unwrap_or(0)
        );
    }
    out.push('\n');
    let _ = write!(out, "{:<18}", "stage");
    for s in STATES {
        let _ = write!(out, " {s:>10}");
    }
    out.push('\n');
    for stage in Stage::ALL {
        let _ = write!(out, "{:<18}", stage.as_str());
        for s in STATES {
            let n = counts.get(&(stage, s)).copied().unwrap_or(0);
            let _ = write!(out, " {n:>10}");
        }
        out.push('\n');
    }
    for l in lines {
        out.push_str(l);
        out.push('\n');
    }
    out
}

#[cfg(test)]
#[path = "intake_pending_tests.rs"]
mod tests;
