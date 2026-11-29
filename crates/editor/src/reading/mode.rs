//! A tab's Reading display mode (split out of `mod.rs`, plan tn-review-2026-11-28-remediation
//! WP-R11, to keep it under the file-size line; moved as is).

/// A tab's display mode: source / reading / split (D9). New tabs open in Reading (plan
/// editor-cutover-blockers). Persisted per path in `editor.json` (`ui_state::UiState::modes`)
/// as `"source"` / `"reading"` / `"split"` (the spellings of the former `ui_state::Layout`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewMode {
    Source,
    #[default]
    Reading,
    /// Source left, reading right.
    Split,
}

impl ViewMode {
    /// Source → Reading → Split → Source.
    pub fn next(self) -> Self {
        match self {
            Self::Source => Self::Reading,
            Self::Reading => Self::Split,
            Self::Split => Self::Source,
        }
    }

    /// Ctrl+E (editor-usability-round WP-3): Source ↔ Reading; Split goes to Source.
    pub fn toggle(self) -> Self {
        match self {
            Self::Source => Self::Reading,
            Self::Reading | Self::Split => Self::Source,
        }
    }

    pub fn shows_reading(self) -> bool {
        self != Self::Source
    }

    /// The source buffer is on screen (Source or Split) and needs its shaped `Content`.
    pub fn shows_source(self) -> bool {
        self != Self::Reading
    }
}
