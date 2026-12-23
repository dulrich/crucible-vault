//! The surround on screen (bug: under tiny-skia a surround change flashed between the old and the
//! new background). The CPU renderer repaints only what differs from the buffer's own last frame,
//! and the window's clear colour is not part of that comparison, so an opaque surround must paint
//! its background as part of the view: the clear colour may show through nowhere.

use iced::advanced::Renderer as _;
use iced::advanced::renderer::{Headless as _, Style};
use iced::advanced::widget::Tree;
use iced::advanced::{layout, mouse};
use iced::{Color, Rectangle, Size};

use super::find_keys::renderer;
use super::support::setup;
use crate::app::App;
use crate::message::{Message, ThemeMsg};
use crate::settings::SettingsMsg;
use crate::theme::{Rgb, Surround};

const W: u32 = 1200;
const H: u32 = 800;
/// A clear colour no surround uses.
const CLEAR: Color = Color::from_rgb8(255, 0, 255);

/// The view's pixels over [`CLEAR`].
fn pixels(app: &App) -> Vec<Rgb> {
    let mut r = renderer();
    let size = Size::new(W as f32, H as f32);
    let bounds = Rectangle::with_size(size);
    let mut el = app.view();
    let mut tree = Tree::new(&el);
    let node = el
        .as_widget_mut()
        .layout(&mut tree, &r, &layout::Limits::new(Size::ZERO, size));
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
    r.screenshot(Size::new(W, H), 1.0, CLEAR)
        .as_chunks::<4>()
        .0
        .iter()
        .map(|[r, g, b, _]| Rgb(*r, *g, *b))
        .collect()
}

fn count(px: &[Rgb], c: Rgb) -> usize {
    px.iter().filter(|p| **p == c).count()
}

#[test]
fn an_opaque_surround_paints_its_own_background_everywhere() {
    let (_dir, _fake, mut app) = setup(&["a.md"]);
    for settings in [false, true] {
        if settings {
            let _ = app.send(Message::Settings(SettingsMsg::Open));
        }
        for s in [Surround::Dark, Surround::Med, Surround::Light] {
            let _ = app.send(Message::Theme(ThemeMsg::Set(s)));
            let px = pixels(&app);
            assert_eq!(
                count(&px, Rgb(255, 0, 255)),
                0,
                "{s:?}, settings {settings}: the clear colour shows"
            );
            let bg = s.tokens().expect("tokens").bg;
            assert!(
                count(&px, bg) > px.len() / 4,
                "{s:?}, settings {settings}: bg on {} pixels",
                count(&px, bg)
            );
        }
    }
}

#[test]
fn the_transparent_surround_leaves_the_background_to_the_window() {
    let (_dir, _fake, mut app) = setup(&["a.md"]);
    let _ = app.send(Message::Theme(ThemeMsg::Set(Surround::DarkTransparent)));
    let px = pixels(&app);
    assert!(count(&px, Rgb(255, 0, 255)) > px.len() / 4);
}
