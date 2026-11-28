//! Controls the main window's pages share ("Controls" in
//! docs/internals/desktop.md): a segmented control, a pop-up button and a
//! page's title, drawn the same wherever a page has them. The app's buttons
//! are in `button.rs`, and the Settings window's controls, drawn as
//! AppKit's, are in `settings/controls.rs`.

use gpui::{
    App, ClickEvent, Context, ElementId, FontWeight, InteractiveElement, ParentElement, Stateful,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::theme;
use crate::tracked::{Tracked, tracked};

/// A segmented control: its choices side by side on `fill`, the one chosen
/// raised on a card of its own. Each choice is named by its label within
/// the control's `id`, and a click on one hands its place in `choices` to
/// `on_choose`.
pub(crate) fn segmented<V: 'static>(
    id: impl Into<ElementId>,
    choices: &[(&'static str, bool)],
    cx: &mut Context<V>,
    on_choose: impl Fn(&mut V, usize, &mut Context<V>) + Clone + 'static,
) -> Stateful<gpui::Div> {
    let id = id.into();
    let scope = id.to_string();
    let segments = choices.iter().enumerate().map(|(at, &(label, on))| {
        let choose = on_choose.clone();
        let selector = format!("{scope}-{label}");
        let base = div()
            .id(label)
            .debug_selector(move || selector.clone())
            .flex()
            .items_center()
            .h(px(28.))
            .px(px(13.))
            .rounded(px(8.))
            .whitespace_nowrap()
            .on_click(cx.listener(move |view, _, _, cx| choose(view, at, cx)));
        if on {
            base.bg(theme::raised())
                .text_color(theme::ink())
                .font_weight(FontWeight(600.))
                .shadow(vec![theme::css_shadow(1., 3., gpui::rgba(0x00000024))])
                .child(label)
        } else {
            base.text_color(theme::dim())
                .font_weight(FontWeight(500.))
                .hover(theme::hovered_ink)
                .active(theme::pressed)
                .child(label)
        }
    });
    div()
        .id(id)
        .flex()
        .p(px(2.))
        .rounded(px(10.))
        .bg(theme::fill())
        .text_size(px(13.))
        .children(segments)
}

/// A pop-up button: its choice on `fill`, `width` wide so that it does not
/// change size with the choice, and the chevron at its right in the accent,
/// as the system's pop-ups have theirs. The menu it opens is `on_click`'s.
pub(crate) fn pop_up(
    id: impl Into<ElementId>,
    label: impl Into<gpui::SharedString>,
    width: f32,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<gpui::Div> {
    div()
        .id(id)
        .relative()
        .flex()
        .items_center()
        .w(px(width))
        .h(px(30.))
        .pl(px(12.))
        .rounded(px(8.))
        .bg(theme::fill())
        .hover(theme::hovered_on_fill)
        .active(theme::pressed)
        .text_size(px(13.))
        .text_color(theme::ink())
        .font_weight(FontWeight(600.))
        .on_click(on_click)
        .child(label.into())
        .child(
            div()
                .absolute()
                .right(px(9.))
                .top(px(8.))
                .child(crate::icons::icon("chevron", 14., theme::acc())),
        )
}

/// A page's title, at its top left: 30 points on a line of 42, bold, drawn
/// a little tighter (−0.022 em), as the system's large titles are.
pub(crate) fn page_title(text: impl Into<gpui::SharedString>) -> Tracked {
    tracked(text, 30., 42., FontWeight::BOLD, theme::ink(), -0.022)
}

#[cfg(test)]
mod tests {
    use gpui::{IntoElement, Modifiers, Render, VisualContext as _, size};

    use super::*;

    struct Host {
        chosen: usize,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let choices = [("Artists", self.chosen == 0), ("Albums", self.chosen == 1)];
            div()
                .flex()
                .flex_col()
                .child(segmented(
                    "kinds",
                    &choices,
                    cx,
                    |host: &mut Self, at, cx| {
                        host.chosen = at;
                        cx.notify();
                    },
                ))
                .child(
                    pop_up("sort", "Recently added", 141., |_, _, _| {})
                        .debug_selector(|| "pop-up".into()),
                )
                .child(
                    div()
                        .debug_selector(|| "title".into())
                        .child(page_title("Library")),
                )
        }
    }

    #[gpui::test]
    fn a_segment_clicked_is_chosen_and_a_pop_up_keeps_its_width(cx: &mut gpui::TestAppContext) {
        let (host, cx) = cx.add_window_view(|_, _| Host { chosen: 0 });
        cx.simulate_window_resize(cx.window_handle(), size(px(600.), px(400.)));
        assert!(cx.refresh().is_ok());

        let albums = cx.debug_bounds("kinds-Albums");
        assert!(albums.is_some(), "the Albums segment is drawn");
        if let Some(albums) = albums {
            assert_eq!(albums.size.height, px(28.));
            cx.simulate_click(albums.center(), Modifiers::none());
        }
        assert_eq!(host.read_with(cx, |host, _| host.chosen), 1);

        assert_eq!(
            cx.debug_bounds("pop-up").map(|bounds| bounds.size),
            Some(size(px(141.), px(30.))),
        );
        assert_eq!(
            cx.debug_bounds("title").map(|bounds| bounds.size.height),
            Some(px(42.)),
        );
    }
}
