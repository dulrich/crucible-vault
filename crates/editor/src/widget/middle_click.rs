//! A wrapper that publishes one message on a middle-button press, carrying the cursor position
//! (relative to the wrapper's bounds) — editor-usability-round WP-5.
//!
//! WP-1's PRIMARY paste wrapped the source editor in a `mouse_area` whose `on_move` published a
//! `SourceMsg::Pointer` on every mouse move, i.e. a full `update` + `view` per motion event, only
//! to remember where a later middle click landed. This widget reads the position at press time
//! instead, so plain pointer motion costs no message at all.
//!
//! Plan usability-sprint-captures-links WP-3: [`MiddleClick::on_command_left`] adds the
//! Ctrl/Cmd+left-press seam (link follow in source mode). Modifiers are tracked from
//! `ModifiersChanged` in the widget state; a modified press is published and captured *before*
//! the content sees it, while a plain left press is forwarded untouched (normal cursor placement).

use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use iced::{Element, Event, Length, Point, Rectangle, Size, Vector};

/// How much shorter than its content the wrapper lays out, in logical pixels (far below one pixel).
///
/// iced's CPU renderer (`iced_tiny_skia` 0.14) cuts a text editor at its text area only when the
/// editor's own size does not fit in there. The two are equal, so a first or last line that is
/// partly scrolled into view was painted past the text area, outside every repaint region, and
/// stayed on screen. With this difference the text is always cut. Drop it with iced 0.15, which
/// always cuts (iced-rs/iced `23170119`).
const CLIP_SLACK: f32 = 0.01;

/// See the module docs.
pub struct MiddleClick<'a, Message, Theme, Renderer> {
    content: Element<'a, Message, Theme, Renderer>,
    on_middle: Box<dyn Fn(Point) -> Message + 'a>,
    on_command_left: Option<Box<dyn Fn(Point) -> Message + 'a>>,
}

/// The keyboard modifiers last seen.
#[derive(Debug, Default)]
struct State {
    modifiers: iced::keyboard::Modifiers,
}

impl<'a, Message, Theme, Renderer> MiddleClick<'a, Message, Theme, Renderer> {
    /// A Ctrl/Cmd+left press over the content publishes `f(local position)` instead of reaching
    /// the content.
    #[must_use]
    pub fn on_command_left(mut self, f: impl Fn(Point) -> Message + 'a) -> Self {
        self.on_command_left = Some(Box::new(f));
        self
    }
}

/// Wraps `content`; a middle press over it publishes `on_middle(local position)`.
pub fn middle_click<'a, Message, Theme, Renderer>(
    content: impl Into<Element<'a, Message, Theme, Renderer>>,
    on_middle: impl Fn(Point) -> Message + 'a,
) -> MiddleClick<'a, Message, Theme, Renderer> {
    MiddleClick {
        content: content.into(),
        on_middle: Box::new(on_middle),
        on_command_left: None,
    }
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for MiddleClick<'_, Message, Theme, Renderer>
where
    Renderer: renderer::Renderer,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let size = node.size();
        layout::Node::with_children(
            Size::new(size.width, (size.height - CLIP_SLACK).max(0.0)),
            node.children().to_vec(),
        )
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Keyboard(iced::keyboard::Event::ModifiersChanged(m)) = event {
            tree.state.downcast_mut::<State>().modifiers = *m;
        }
        if let Some(f) = &self.on_command_left
            && let Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) = event
            && tree.state.downcast_ref::<State>().modifiers.command()
            && let Some(at) = cursor.position_in(layout.bounds())
        {
            shell.publish(f(at));
            shell.capture_event();
            return;
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if shell.is_event_captured() {
            return;
        }
        if let Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Middle)) = event
            && let Some(at) = cursor.position_in(layout.bounds())
        {
            shell.publish((self.on_middle)(at));
            shell.capture_event();
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message, Theme, Renderer> From<MiddleClick<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: 'a + renderer::Renderer,
{
    fn from(w: MiddleClick<'a, Message, Theme, Renderer>) -> Self {
        Element::new(w)
    }
}
