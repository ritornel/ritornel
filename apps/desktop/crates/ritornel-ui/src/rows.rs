//! A long list whose rows are all of one height, built only where they are
//! in sight.
//!
//! Every element of a page is built again on each frame it is drawn in, so a
//! list of 1,000 rows costs a frame 1,000 rows wherever it is scrolled to.
//! Use [`rows_in_sight`] for a list with no bound on its length, on a page
//! that scrolls as a whole. Do not use it where rows differ in height, for a
//! list that is always short, or where something needs the bounds of a row
//! out of sight: such a row has none.

use std::ops::Range;

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, Canvas, Pixels, Styled, Window, canvas, point, px,
    size,
};

/// How many rows out of sight on either side are built: Tab can go on to
/// them, and what a row paints past its edge shows.
const AROUND: f32 = 2.;

/// Room for the rows `part` of a list of `count`, each `tall` high. The parts
/// of a list drawn in several, under headings or in columns, share its count.
///
/// As the list is placed, `build` is told which rows to make: those in sight,
/// and what Tab can reach out of it, which is the first and the last row and
/// those beside `keys`. It returns one element for each, in the same order.
/// `also` is a row the page has to find. A screen reader reads what is built,
/// so for one all are.
///
/// `keys` is the row that has the keys, or had them last, and `keys_in` is
/// told which it is as that row is placed. Remember what is in the row, not
/// its number: rows that come or go above it would move the keys to another.
pub fn rows_in_sight(
    part: Range<usize>,
    count: usize,
    tall: Pixels,
    keys: Option<usize>,
    also: Option<usize>,
    build: impl FnOnce(&[usize], &mut Window, &mut App) -> Vec<AnyElement> + 'static,
    keys_in: impl Fn(usize, &mut App) + 'static,
) -> Canvas<Vec<AnyElement>> {
    let room = tall * part.len() as f32;
    canvas(
        move |bounds, window, cx| {
            let near = near(bounds, window.content_mask().bounds, tall);
            let every = window.is_a11y_active();
            let rows = wanted(&part, count, &near, keys, also, every);
            let mut built = build(&rows, window, cx);
            debug_assert_eq!(built.len(), rows.len(), "one element for each row");
            let row = size(bounds.size.width, tall).map(AvailableSpace::Definite);
            for (index, element) in rows.into_iter().zip(&mut built) {
                let down = tall * (index - part.start) as f32;
                let at = bounds.origin + point(px(0.), down);
                if element.prepaint_as_root(at, row, window, cx).is_some() {
                    keys_in(index, cx);
                }
            }
            built
        },
        |_, built, window, cx| {
            for mut element in built {
                element.paint(window, cx);
            }
        },
    )
    .flex_none()
    .w_full()
    .h(room)
}

/// The rows of a part at `bounds` that are in sight or close to it, counted
/// from the part's first.
fn near(bounds: Bounds<Pixels>, sight: Bounds<Pixels>, tall: Pixels) -> Range<usize> {
    let from = ((sight.top() - bounds.top()) / tall - AROUND).floor();
    let to = ((sight.bottom() - bounds.top()) / tall + AROUND).ceil();
    from.max(0.) as usize..to.max(0.) as usize
}

fn wanted(
    part: &Range<usize>,
    count: usize,
    near: &Range<usize>,
    keys: Option<usize>,
    also: Option<usize>,
    every: bool,
) -> Vec<usize> {
    let wanted = |index: &usize| {
        every
            || near.contains(&(index - part.start))
            || *index == 0
            || index + 1 == count
            || keys.is_some_and(|at| at.abs_diff(*index) <= 1)
            || also == Some(*index)
    };
    part.clone().filter(wanted).collect()
}

#[cfg(test)]
mod tests {
    use gpui::{
        AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
        Render, TestAppContext, VisualContext as _, VisualTestContext, div, rgba,
    };

    use super::*;
    use crate::{InteractiveExt as _, ScrollState, ScrollView, ScrollbarStyle, reveal_focus};

    const ROWS: usize = 90;
    const TALL: f32 = 40.;

    /// A list in three parts under headings that end between pixels.
    struct List {
        scroll: Entity<ScrollState>,
        keys: Option<usize>,
        /// Every row is built, by the page itself.
        plain: bool,
    }

    fn row(index: usize) -> AnyElement {
        let row = div()
            .id(("row", index))
            .debug_selector(move || format!("row-{index}"))
            .h(px(TALL))
            .w_full()
            .keyboard_button(format!("Row {index}"), rgba(0x5588ffff));
        div().w_full().child(reveal_focus(row)).into_any_element()
    }

    impl Render for List {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let viewport = f32::from(window.viewport_size().height);
            let _ = (self.scroll).update(cx, |scroll, cx| scroll.frame(viewport, window, cx));
            let tall = window.pixel_snap(px(TALL));
            let mut list = div().flex().flex_col();
            for part in [0..4, 4..70, 70..ROWS] {
                list = list.child(div().h(px(33.3)).flex_none());
                list = if self.plain {
                    list.children(part.map(row))
                } else {
                    let build = |rows: &[usize], _: &mut Window, _: &mut App| {
                        rows.iter().copied().map(row).collect()
                    };
                    let page = cx.entity();
                    let keys_in = move |row, cx: &mut App| {
                        page.update(cx, |page, _| page.keys = Some(row));
                    };
                    list.child(rows_in_sight(
                        part, ROWS, tall, self.keys, None, build, keys_in,
                    ))
                };
            }
            let clear = rgba(0);
            let bar = ScrollbarStyle {
                thumb: clear,
                thumb_hover: clear,
                track_hover: clear,
            };
            ScrollView::new("list", self.scroll.clone(), 300., bar, list).top_inset(20.)
        }
    }

    fn list(cx: &mut TestAppContext) -> (Entity<List>, &mut VisualTestContext) {
        let scroll = cx.new(|_| ScrollState::new());
        let (list, cx) = cx.add_window_view(|_, _| List {
            scroll,
            keys: None,
            plain: false,
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(300.), px(400.)));
        cx.run_until_parked();
        (list, cx)
    }

    fn settle(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
    }

    fn scroll_to(list: &Entity<List>, top: f32, cx: &mut VisualTestContext) {
        let scroll = list.read_with(cx, |list, _| list.scroll.clone());
        scroll.update(cx, |scroll, cx| scroll.jump(top - scroll.top(), 400., cx));
        list.update(cx, |_, cx| cx.notify());
        // In the one frame that draws it: a second would hide a gap in the first.
        cx.run_until_parked();
    }

    fn built(cx: &mut VisualTestContext) -> Vec<(usize, Bounds<Pixels>)> {
        (0..ROWS)
            .filter_map(|index| {
                let name: &'static str = Box::leak(format!("row-{index}").into_boxed_str());
                cx.debug_bounds(name).map(|bounds| (index, bounds))
            })
            .collect()
    }

    /// Presses Tab, or Shift-Tab: the row the keys are in then, which is in sight.
    fn step(list: &Entity<List>, back: bool, cx: &mut VisualTestContext) -> Option<usize> {
        cx.update(|window, cx| match back {
            true => window.focus_prev(cx),
            false => window.focus_next(cx),
        });
        settle(cx);
        let held = list.read_with(cx, |list, _| list.keys)?;
        let (_, row) = built(cx).into_iter().find(|(index, _)| *index == held)?;
        assert!(row.top() >= px(20.) && row.bottom() <= px(400.), "{held}");
        Some(held)
    }

    #[gpui::test]
    fn rows_in_sight_are_where_a_plain_column_has_them(cx: &mut TestAppContext) {
        let (list, cx) = list(cx);
        for scale in [1., 1.25, 1.5, 2.] {
            cx.simulate_scale_factor_change(scale);
            for top in [0., 151., 160.4, 1333.3, 2790., 9999.] {
                scroll_to(&list, top, cx);
                let shown = built(cx);
                assert!(shown.len() < 20, "{} rows built", shown.len());
                list.update(cx, |list, cx| {
                    list.plain = true;
                    cx.notify();
                });
                cx.run_until_parked();
                let all = built(cx);
                assert_eq!(all.len(), ROWS);
                for (index, row) in all {
                    let drawn = shown.iter().find(|(at, _)| *at == index);
                    let hidden = row.bottom() <= px(0.) || row.top() >= px(400.);
                    assert!(drawn.is_some() || hidden, "{scale}, {top}: no row {index}");
                    if let Some((_, drawn)) = drawn {
                        assert_eq!(*drawn, row, "{scale}, {top}: row {index}");
                    }
                }
                list.update(cx, |list, _| list.plain = false);
            }
        }
    }

    #[gpui::test]
    fn keys_reach_every_row_in_order(cx: &mut TestAppContext) {
        let (list, cx) = list(cx);
        for index in 0..ROWS {
            assert_eq!(step(&list, false, cx), Some(index));
        }
        for index in (0..ROWS - 1).rev() {
            assert_eq!(step(&list, true, cx), Some(index));
        }
    }

    #[gpui::test]
    fn keys_go_on_from_a_row_scrolled_away(cx: &mut TestAppContext) {
        let (list, cx) = list(cx);
        // Row 3 is the last of its part: the next one is in another.
        for index in 0..=3 {
            assert_eq!(step(&list, false, cx), Some(index));
        }
        for (back, next) in [(false, 4), (true, 3)] {
            scroll_to(&list, 9999., cx);
            settle(cx);
            assert_eq!(step(&list, back, cx), Some(next));
        }
    }

    #[test]
    fn row_to_find_is_built_and_for_a_screen_reader_all_are() {
        let rows = |keys, also, every| wanted(&(10..40), 100, &(5..7), keys, also, every);
        assert_eq!(rows(None, None, false), [15, 16]);
        assert_eq!(rows(None, Some(30), false), [15, 16, 30]);
        // The keys in the last row of the part before.
        assert_eq!(rows(Some(9), None, false), [10, 15, 16]);
        assert_eq!(rows(None, None, true), (10..40).collect::<Vec<_>>());
        assert_eq!(wanted(&(0..3), 3, &(0..0), None, None, false), [0, 2]);
    }
}
