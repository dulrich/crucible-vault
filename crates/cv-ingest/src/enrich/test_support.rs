//! Test helpers shared by the `enrich` and `fold` test modules.

use super::{BannerRef, Deletion, EnrichEdit, EnrichOpts, EnrichOutput, enrich_with};

pub(crate) fn opts() -> EnrichOpts {
    EnrichOpts { headings: true }
}

/// [`enrich_with`] without the deletion tier.
pub(crate) fn enrich(
    body: &str,
    output: &EnrichOutput,
    banners: &[BannerRef],
    opts: EnrichOpts,
) -> EnrichEdit {
    enrich_with(body, output, banners, opts, Deletion::default())
}
