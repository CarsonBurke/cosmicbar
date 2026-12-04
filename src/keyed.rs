//! A column whose children keep their widget state - above all the keyboard
//! focus - by key rather than by position.
//!
//! Popup rows move: a device that connects jumps to the top of the known
//! devices, a network a scan hears louder climbs the list, one that pairs
//! leaves the nearby block. iced matches widget state to children by index,
//! so the focus a row held would land on whichever row took its place, and
//! the next Enter would disconnect the wrong headset or join the wrong
//! network. iced's own `keyed::Column` does not help here: it only recognises
//! one run of insertions or removals, and a row moving within an unchanged
//! list is diffed by index all the same.
//!
//! So the column's child states are reordered by key before a plain column
//! diffs them: a row that moved takes its own state along, a new one starts
//! fresh, and a row that left the column takes its focus with it rather than
//! passing it on.

use std::hash::{BuildHasher, Hash};

use cosmic::Element;
use cosmic::iced::advanced::widget::{Operation, Tree, tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use cosmic::iced::{Length, Rectangle, Size, Vector};

use crate::bar::Message;
use crate::popup;

/// A [`popup::column`] of `children`, each under its key: a device's object
/// path, a network's name, or a fixed name for a label or line among them.
/// Keys are told apart by hash, so they need only be unique within the
/// column.
pub fn column<'a, K: Hash>(
    children: impl IntoIterator<Item = (K, Element<'a, Message>)>,
) -> Element<'a, Message> {
    spaced(popup::GAP, children)
}

/// A [`column`] whose children sit `spacing` apart: rows whose own inset
/// already parts their highlights.
pub fn spaced<'a, K: Hash>(
    spacing: f32,
    children: impl IntoIterator<Item = (K, Element<'a, Message>)>,
) -> Element<'a, Message> {
    // Fixed seeds: a key has to hash the same from one view to the next.
    let hasher = std::hash::BuildHasherDefault::<std::hash::DefaultHasher>::default();
    let (keys, children): (Vec<u64>, Vec<Element<'a, Message>>) = children
        .into_iter()
        .map(|(key, child)| (hasher.hash_one(key), child))
        .unzip();
    Element::new(Keyed {
        keys,
        column: popup::column().spacing(spacing).extend(children).into(),
    })
}

struct Keyed<'a> {
    keys: Vec<u64>,
    column: Element<'a, Message>,
}

/// What a child state of the column was last drawn for.
struct KeyedState(Vec<u64>);

/// `states`, last drawn for `old`, rearranged to line up with `new`: a key
/// in both keeps its state, a new key gets an empty one that its widget's
/// own diff fills in.
fn rekey(states: Vec<Tree>, old: &[u64], new: &[u64]) -> Vec<Tree> {
    let mut states: Vec<Option<Tree>> = states.into_iter().map(Some).collect();
    new.iter()
        .map(|key| {
            old.iter()
                .position(|old| old == key)
                .and_then(|index| states.get_mut(index)?.take())
                .unwrap_or_else(Tree::empty)
        })
        .collect()
}

impl Widget<Message, cosmic::Theme, cosmic::Renderer> for Keyed<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<KeyedState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(KeyedState(self.keys.clone()))
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.column)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<KeyedState>();
        if state.0 != self.keys
            && let Some(column) = tree.children.first_mut()
        {
            let states = std::mem::take(&mut column.children);
            column.children = rekey(states, &state.0, &self.keys);
        }
        state.0.clone_from(&self.keys);
        tree.diff_children(std::slice::from_mut(&mut self.column));
    }

    fn size(&self) -> Size<Length> {
        self.column.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.column.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.column
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.column
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &cosmic::iced::Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.column.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        self.column.as_widget().mouse_interaction(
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
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.column.as_widget().draw(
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
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>> {
        self.column.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_state_follows_its_key_through_a_reorder() {
        use cosmic::iced::advanced::widget::Tree as WidgetTree;
        let state = |key: u64| WidgetTree {
            state: tree::State::new(key),
            ..WidgetTree::empty()
        };
        let held = |tree: &WidgetTree| match &tree.state {
            tree::State::Some(_) => Some(*tree.state.downcast_ref::<u64>()),
            tree::State::None => None,
        };
        // [label, a, b, c]: c connects and moves to the top, b leaves, d
        // arrives. Each keeps its own state, d starts without one, and
        // nothing inherits b's.
        let old = [0, 1, 2, 3];
        let new = [0, 3, 1, 4];
        let states = rekey(old.iter().map(|&key| state(key)).collect(), &old, &new);
        let held: Vec<Option<u64>> = states.iter().map(held).collect();
        assert_eq!(held, [Some(0), Some(3), Some(1), None]);
    }
}
