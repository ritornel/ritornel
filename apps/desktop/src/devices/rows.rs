//! The rows of a device's lists. Every list keeps to the same columns, so
//! that Changes, On device, Rules and History line up as one: what leads a
//! row (a cover, a number, an icon), its title over a second line, what is
//! said of it, a pill for what a sync does to it, its size, and what opens
//! it.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ClickEvent, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Role as A11yRole, SharedString, StatefulInteractiveElement, Styled, Window, div, px, relative,
};
use ritornel_contract::{SyncActionKind, SyncActionReason};
use ritornel_ui::InteractiveExt as _;

use super::words;
use crate::theme;

/// How wide what leads a row is: a cover's side.
pub(super) const LEAD: f32 = super::thumbs::SIDE;
/// The gap between a row's columns.
const GAP: f32 = 12.;
/// How wide the column of pills is, and that of sizes.
const PILL: f32 = 70.;
const SIZE: f32 = 66.;
/// How wide the column at a row's end is, for its chevron.
const END: f32 = 16.;
/// How far a row's ground under the pointer reaches past its words.
pub(super) const REACH: f32 = 10.;

/// What a pill says a sync does: an add in the accent, as what a sync adds
/// is on the bar of room; a remove in the red of taking something away; and
/// anything else quietly. Green and amber stay the words of a status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone {
    Add,
    Remove,
    Quiet,
}

/// The pill for a kind of action, and its tone.
pub(super) fn kind_pill(
    kind: Option<SyncActionKind>,
    reason: Option<&SyncActionReason>,
) -> (&'static str, Tone) {
    match kind {
        // A group whose actions do not all do the same.
        None => ("Several", Tone::Quiet),
        Some(SyncActionKind::Add) => ("Add", Tone::Add),
        Some(SyncActionKind::Remove) => ("Remove", Tone::Remove),
        Some(kind) => (words::kind(kind, reason), Tone::Quiet),
    }
}

fn pill(label: &'static str, tone: Tone) -> Div {
    let (ground, words) = match tone {
        Tone::Add => (theme::lit(), theme::lit_words()),
        Tone::Remove => (theme::fail_tint(), theme::fail_text()),
        Tone::Quiet => (theme::fill(), theme::dim()),
    };
    div()
        .debug_selector(move || format!("pill-{label}"))
        .flex()
        .flex_none()
        .items_center()
        .h(px(20.))
        .px(px(8.))
        .rounded_full()
        .whitespace_nowrap()
        .text_size(px(12.))
        .font_weight(FontWeight(600.))
        .bg(ground)
        .text_color(words)
        .child(label)
}

/// One row of a list, put together a column at a time.
pub(super) struct Row {
    lead: Option<AnyElement>,
    title: SharedString,
    sub: Option<SharedString>,
    about: Option<AnyElement>,
    pill: Option<AnyElement>,
    size: Option<SharedString>,
    end: Option<AnyElement>,
    end_width: f32,
    nested: bool,
}

impl Row {
    pub(super) fn new(title: impl Into<SharedString>) -> Self {
        Self {
            lead: None,
            title: title.into(),
            sub: None,
            about: None,
            pill: None,
            size: None,
            end: None,
            end_width: END,
            nested: false,
        }
    }

    /// A track of an open group: one line, under its group's title.
    pub(super) fn nested(title: impl Into<SharedString>) -> Self {
        Self {
            nested: true,
            ..Self::new(title)
        }
    }

    /// What leads it: a cover, a number, an icon.
    pub(super) fn lead(mut self, lead: impl IntoElement) -> Self {
        self.lead = Some(lead.into_any_element());
        self
    }

    /// Its second line.
    pub(super) fn sub(mut self, sub: Option<impl Into<SharedString>>) -> Self {
        self.sub = sub.map(Into::into);
        self
    }

    /// What is said of it, in a few quiet words.
    pub(super) fn about(self, words: impl Into<SharedString>) -> Self {
        let words: SharedString = words.into();
        if words.is_empty() {
            return self;
        }
        self.about_with(div().truncate().child(words))
    }

    /// The same, drawn by the caller: a status after its mark.
    pub(super) fn about_with(mut self, about: impl IntoElement) -> Self {
        self.about = Some(about.into_any_element());
        self
    }

    pub(super) fn pill(mut self, label: &'static str, tone: Tone) -> Self {
        self.pill = Some(pill(label, tone).into_any_element());
        self
    }

    /// What stands in the pills' column in a pill's place.
    pub(super) fn in_pill_column(mut self, control: impl IntoElement) -> Self {
        self.pill = Some(control.into_any_element());
        self
    }

    pub(super) fn size(mut self, size: impl Into<SharedString>) -> Self {
        self.size = Some(size.into());
        self
    }

    /// A group's chevron, which points at what it opens.
    pub(super) fn chevron(mut self, open: bool) -> Self {
        self.end = Some(crate::icons::disclosure(open).into_any_element());
        self
    }

    /// A control at its end, `width` wide.
    pub(super) fn end(mut self, control: impl IntoElement, width: f32) -> Self {
        self.end = Some(control.into_any_element());
        self.end_width = width;
        self
    }

    /// Keeps the end column `width` wide with nothing in it, so that a row
    /// lines up with those that have a control there.
    pub(super) fn end_width(mut self, width: f32) -> Self {
        self.end_width = width;
        self
    }

    pub(super) fn draw(self) -> Div {
        let nested = self.nested;
        let title = div()
            .truncate()
            .text_size(px(if nested { 13. } else { 13.5 }))
            .line_height(px(18.))
            .when(!nested, |title| title.font_weight(FontWeight(550.)))
            .child(self.title);
        div()
            .debug_selector(move || if nested { "nested-row" } else { "row" }.into())
            .flex()
            .items_center()
            .gap(px(GAP))
            .min_h(px(if nested { 28. } else { 42. }))
            // Its ground under the pointer reaches past its words.
            .mx(px(-REACH))
            .px(px(REACH))
            .rounded(px(8.))
            // A track stands under its group's title, past the cover.
            .when(nested, |row| row.pl(px(REACH + LEAD + GAP)))
            .when(!nested, |row| {
                row.child(
                    div()
                        .flex()
                        .flex_none()
                        .w(px(LEAD))
                        .justify_center()
                        .children(self.lead),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(title)
                    .children(self.sub.map(|sub| {
                        div()
                            .truncate()
                            .text_size(px(12.5))
                            .line_height(px(16.))
                            .text_color(theme::dim())
                            .child(sub)
                    })),
            )
            .children(self.about.map(|about| {
                div()
                    .debug_selector(|| "row-about".into())
                    .flex()
                    .justify_end()
                    .min_w_0()
                    .max_w(relative(0.46))
                    .text_size(px(12.5))
                    .text_color(theme::dim())
                    .child(about)
            }))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(px(PILL))
                    .justify_end()
                    .children(self.pill),
            )
            .child(
                div()
                    .when(self.size.is_some(), |size| {
                        size.debug_selector(|| "row-size".into())
                    })
                    .flex_none()
                    .w(px(SIZE))
                    .text_right()
                    .whitespace_nowrap()
                    .text_size(px(13.))
                    .when(nested, |size| size.text_color(theme::dim()))
                    .when(!nested, |size| size.font_weight(FontWeight(550.)))
                    .children(self.size),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(px(self.end_width))
                    .justify_end()
                    .children(self.end),
            )
    }
}

/// What is said under a row, in line with its title: why an action was not
/// done, or the two sides of a conflict.
pub(super) fn under() -> Div {
    div().pl(px(LEAD + GAP)).pb(px(8.))
}

/// Quiet overflow note under an expanded group when more tracks exist than shown.
pub(super) fn more_tracks(total: u64, shown: usize) -> Option<Div> {
    let shown = shown as u64;
    (total > shown).then(|| {
        under().child(super::label(format!(
            "And {}. List by track to see them all.",
            crate::words::plural(total - shown, "more track")
        )))
    })
}

/// The line at the head of a list: what can be chosen in it at its left,
/// and how it is put together at its right.
pub(super) fn bar() -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(4.))
        .min_h(px(30.))
        .mb(px(6.))
}

/// A quiet line in a list: what it has none of, or what is worth knowing of
/// what it lists.
pub(super) fn line(words: impl Into<SharedString>) -> Div {
    div()
        .max_w(px(760.))
        .mb(px(8.))
        .text_size(px(13.))
        .line_height(px(19.))
        .text_color(theme::dim())
        .child(words.into())
}

/// One choice at the head of a list: its name and how many it lists.
/// When `disabled`, it dims to `theme::DISABLED` and omits focus, hover,
/// press, and click handling.
pub(super) fn chip(
    label: &'static str,
    count: Option<u64>,
    on: bool,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<Div> {
    div()
        .id(SharedString::from(format!("filter-{label}")))
        .debug_selector(move || format!("filter-{label}"))
        .flex()
        .flex_none()
        .items_center()
        .gap(px(6.))
        .h(px(28.))
        .px(px(11.))
        .rounded_full()
        .role(A11yRole::Button)
        .aria_label(label)
        .aria_toggled(on.into())
        .text_size(px(13.))
        .whitespace_nowrap()
        .when(on, |chip| chip.bg(theme::fill2()).text_color(theme::ink()))
        .when(!on, |chip| chip.text_color(theme::dim()))
        .when(disabled, |chip| chip.opacity(theme::DISABLED))
        .when(!disabled, |chip| {
            chip.keyboard_focus(theme::focus_ring())
                .when(!on, |chip| {
                    chip.hover(theme::hovered).active(theme::pressed)
                })
                .on_click(on_click)
        })
        .child(label)
        .children(count.map(|count| {
            div()
                .font_weight(theme::text::WEIGHT_DEMI)
                .text_color(theme::ink())
                .child(crate::words::thousands(count))
        }))
}
