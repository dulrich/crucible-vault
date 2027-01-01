//! The edges of the edit view under the CPU renderer (bug: lines piled up and flashed above and
//! below the text). A first or last line that is only partly scrolled into view must be cut at the
//! text area: what is painted past it lies outside every repaint region, so it stays on screen.

use iced::advanced::Renderer as _;
use iced::advanced::renderer::{Headless as _, Style};
use iced::advanced::widget::operation::Focusable;
use iced::advanced::widget::{Operation, Tree};
use iced::advanced::{layout, mouse};
use iced::widget::text_editor::{Action, Motion};
use iced::{Color, Rectangle, Size};

use super::find_keys::renderer;
use super::{app_over, fake_arc};
use crate::app::App;
use crate::daemon::DaemonClient as _;
use crate::message::{ExplorerMsg, Message, ReadingMsg, SourceMsg};
use crate::reading::ViewMode;
use crate::source::{EDITOR_PADDING, editor_id};

const W: u32 = 1000;

/// Finds the bounds of the focusable widget `id`.
struct BoundsOf {
    id: iced::widget::Id,
    found: Option<Rectangle>,
}

impl Operation for BoundsOf {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        id: Option<&iced::widget::Id>,
        bounds: Rectangle,
        _state: &mut dyn Focusable,
    ) {
        if id == Some(&self.id) {
            self.found = Some(bounds);
        }
    }
}

/// How many pixels of the padding above and below the text of `a.md` are not plain background,
/// in a window of `h` logical pixels at `scale`.
fn stray(app: &App, h: u32, scale: f32) -> (usize, usize) {
    let mut r = renderer();
    let size = Size::new(W as f32, h as f32);
    let bounds = Rectangle::with_size(size);
    let mut el = app.view();
    let mut tree = Tree::new(&el);
    let node = el
        .as_widget_mut()
        .layout(&mut tree, &r, &layout::Limits::new(Size::ZERO, size));
    let mut op = BoundsOf {
        id: editor_id("a.md"),
        found: None,
    };
    el.as_widget_mut()
        .operate(&mut tree, layout::Layout::new(&node), &r, &mut op);
    let editor = op.found.expect("the edit view is on screen");
    r.reset(bounds);
    let theme = app.theme();
    let style = Style {
        text_color: app.style(&theme).text_color,
    };
    el.as_widget().draw(
        &tree,
        &mut r,
        &theme,
        &style,
        layout::Layout::new(&node),
        mouse::Cursor::Unavailable,
        &bounds,
    );
    let physical = Size::new((W as f32 * scale) as u32, (h as f32 * scale) as u32);
    let shot = r.screenshot(physical, scale, Color::BLACK);
    let px = shot.as_chunks::<4>().0;
    let at = |x: usize, y: usize| px[y * physical.width as usize + x];

    // Inside the border and its rounded corners, outside the text area.
    let frame = editor.shrink(2.0) * scale;
    let text = editor.shrink(EDITOR_PADDING) * scale;
    let (left, right) = (text.x.ceil() as usize, (text.x + text.width) as usize);
    let plain = at(frame.x.ceil() as usize, text.center_y() as usize);
    let count = |from: f32, to: f32| {
        let rows = from.ceil() as usize..to.floor() as usize;
        assert!(!rows.is_empty(), "the padding has no pixel row");
        rows.flat_map(|y| (left..right).map(move |x| (x, y)))
            .filter(|(x, y)| at(*x, *y) != plain)
            .count()
    };
    (
        count(frame.y, text.y),
        count(text.y + text.height, frame.y + frame.height),
    )
}

#[test]
fn a_partly_visible_line_is_cut_at_the_text_area() {
    let (_dir, d) = fake_arc();
    let body = "Ágjpqy|ÁgjpqyÁgjpqy|Ágjpqy\n".repeat(200);
    d.create_note("a.md", &body).expect("create");
    let mut app = app_over(&d, None);
    let _ = app.send(Message::Explorer(ExplorerMsg::Open("a.md".to_owned())));
    let _ = app.send(Message::Reading(ReadingMsg::SetMode {
        path: "a.md".into(),
        mode: ViewMode::Source,
    }));

    // Window heights that cut a line in two: the last one at the start of the note, and the first
    // one at its end, where the last line is aligned to the bottom.
    let mut strays = Vec::new();
    for motion in [Motion::DocumentStart, Motion::DocumentEnd] {
        for h in [605, 610] {
            for scale in [1.0, 1.25] {
                let _ = stray(&app, h, scale);
                let _ = app.send(Message::Source(SourceMsg::Action(Action::Move(motion))));
                let (top, bottom) = stray(&app, h, scale);
                if (top, bottom) != (0, 0) {
                    strays.push(format!(
                        "{motion:?} {h}px x{scale}: {top} above, {bottom} below"
                    ));
                }
            }
        }
    }
    assert!(
        strays.is_empty(),
        "text past the text area:\n{}",
        strays.join("\n")
    );
}
