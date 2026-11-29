//! Reading table renderer (split out of `reading/view.rs`, plan tn-review-2026-11-28-remediation
//! WP-R11; moved as is): a table block and its cells.

use super::*;

/// A table block: the header row, a rule, then the body rows, boxed.
pub(super) fn table_view<'a>(
    cx: &Ctx<'a, '_>,
    header: &'a [editor_model::render::Cell],
    rows: &'a [Vec<editor_model::render::Cell>],
    alignments: &[Align],
) -> Element<'a, Message> {
    let t = cx.t;
    let cell = |c: &'a editor_model::render::Cell, i: usize, bold: bool| -> Element<'a, Message> {
        let align = match alignments.get(i) {
            Some(Align::Center) => iced::alignment::Horizontal::Center,
            Some(Align::Right) => iced::alignment::Horizontal::Right,
            _ => iced::alignment::Horizontal::Left,
        };
        container(cell_view(cx, c, bold))
            .padding(4)
            .width(Length::FillPortion(1))
            .align_x(align)
            .into()
    };
    let mut lines: Vec<Element<'a, Message>> = vec![
        row(header.iter().enumerate().map(|(i, c)| cell(c, i, true))).into(),
        rule::horizontal(1).into(),
    ];
    for r in rows {
        lines.push(row(r.iter().enumerate().map(|(i, c)| cell(c, i, false))).into());
    }
    boxed(column(lines).into(), t, t.line)
}

/// Plan round-25 WP-2: a table cell's parts in source order — inline runs as text, images as
/// the same element as a top-level [`Block::Image`] (one run slot each, as the visible walk
/// assigns them). The cell's `FillPortion` width bounds each image: it shrinks to fit, and an
/// explicit `|N` width is a maximum.
pub(super) fn cell_view<'a>(
    cx: &Ctx<'a, '_>,
    c: &'a editor_model::render::Cell,
    bold: bool,
) -> Element<'a, Message> {
    if let [CellPart::Inlines(inlines)] = c.as_slice() {
        return inlines_view(cx, inlines, 15.0, None, bold);
    }
    if c.is_empty() {
        return inlines_view(cx, &[], 15.0, None, bold);
    }
    column(c.iter().map(|part| match part {
        CellPart::Inlines(inlines) => inlines_view(cx, inlines, 15.0, None, bold),
        CellPart::Image(img) => container(image_view(cx, img)).width(Length::Fill).into(),
    }))
    .spacing(4)
    .into()
}
