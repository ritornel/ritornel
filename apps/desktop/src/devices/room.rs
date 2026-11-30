//! A device's room, as one bar: what is on it, what a sync would add, what
//! is left alone, and how far a sync may fill it. While a sync runs, the
//! same bar is its progress.

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Animation, AnimationExt as _, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Rgba, Styled, div, px, relative,
};
use ritornel_contract::{
    SyncDeviceDetail, SyncDeviceFigures, SyncDeviceRoom, SyncDeviceRun, SyncDeviceRunState,
    SyncDeviceStepName,
};

use super::words::{self, size};
use crate::theme;

/// The bar's stretches, each a share of its length.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Stretches {
    /// On it now and after a sync.
    pub(crate) kept: f32,
    /// What a sync adds.
    pub(crate) adding: f32,
    /// Neither Ritornel's nor free.
    pub(crate) left: f32,
    /// Up to where a sync may fill it.
    pub(crate) line: f32,
}

/// The limit of a folder, where it is one its disk is larger than.
fn limit(room: &SyncDeviceRoom) -> Option<u64> {
    room.limit_bytes
        .filter(|limit| *limit < room.capacity_bytes)
}

/// What the bar is as long as: a folder's limit, where it has one, and
/// otherwise the device's size.
fn whole(room: &SyncDeviceRoom) -> u64 {
    limit(room).unwrap_or(room.capacity_bytes)
}

/// What a sync leaves on a device, and what of it is new.
fn kept_and_adding(room: &SyncDeviceRoom) -> (u64, u64) {
    let after = room.after.map_or(room.now.managed_bytes, |after| {
        // What does not fit is not there after it.
        after.managed_bytes
    });
    let kept = room.now.managed_bytes.min(after);
    (kept, after - kept)
}

/// What is neither Ritornel's nor free: the files that are not its own, and
/// whatever else is on the disk. A folder's limit is on Ritornel's own
/// files, so the rest of its disk is not in it.
fn left_alone(room: &SyncDeviceRoom) -> u64 {
    if limit(room).is_some() {
        return 0;
    }
    room.capacity_bytes
        .saturating_sub(room.now.free_bytes)
        .saturating_sub(room.now.managed_bytes)
        .max(room.now.unmanaged_bytes)
}

pub(crate) fn stretches(room: &SyncDeviceRoom) -> Stretches {
    let whole = whole(room);
    if whole == 0 {
        return Stretches {
            kept: 0.,
            adding: 0.,
            left: 0.,
            line: 1.,
        };
    }
    let share = |bytes: u64| (bytes as f64 / whole as f64) as f32;
    let (kept, adding) = kept_and_adding(room);
    let kept = share(kept).min(1.);
    let adding = share(adding).min(1. - kept);
    let left = share(left_alone(room)).min(1. - kept - adding);
    let most = match limit(room) {
        // A disk with less free than the limit allows stops it sooner.
        Some(limit) => room
            .now
            .managed_bytes
            .saturating_add(room.now.free_bytes)
            .saturating_sub(room.reserve_bytes)
            .min(limit),
        None => whole.saturating_sub(room.reserve_bytes),
    };
    let line = share(most);
    Stretches {
        kept,
        adding,
        left,
        line,
    }
}

/// What is left after a sync, and whether a folder's limit is what keeps it
/// from being more: free on the device, or what is left of the limit.
pub(crate) fn left_after(detail: &SyncDeviceDetail, free_after: u64) -> (u64, bool) {
    let of_limit = detail.room.as_ref().and_then(|room| {
        let held = room.after.unwrap_or(room.now).managed_bytes;
        Some(limit(room)?.saturating_sub(held))
    });
    match of_limit.filter(|left| *left < free_after) {
        Some(left) => (left, true),
        None => (free_after, false),
    }
}

/// What the bar says under it: each stretch that is drawn on the bar, and its
/// size, plus any overflow beyond what fits.
pub(crate) fn legend(room: &SyncDeviceRoom) -> Vec<(&'static str, String, Rgba)> {
    let (kept, adding) = kept_and_adding(room);
    let mut said = Vec::new();
    if kept > 0 {
        said.push(("Music", size(kept), theme::acc()));
    }
    if adding > 0 {
        said.push(("Adding", size(adding), theme::room_adding()));
    }
    let left = left_alone(room);
    if left > 0 {
        said.push(("Other files", size(left), theme::room_left()));
    }
    if let Some(over) = room.over_bytes.filter(|over| *over > 0) {
        said.push(("Doesn’t fit", size(over), theme::need()));
    }
    said
}

/// What is free, at the bar's end: its size, and what it is free of. With a
/// plan it is what a sync would leave, and of a folder with a limit, what is
/// left of the limit where that is less than the disk has.
pub(crate) fn free(
    detail: &SyncDeviceDetail,
    room: &SyncDeviceRoom,
    figures: Option<&SyncDeviceFigures>,
) -> (String, String) {
    let free = figures.map_or(room.now.free_bytes, |figures| figures.free_after_bytes);
    let (left, limited) = left_after(detail, free);
    let of = match limit(room).filter(|_| limited) {
        Some(limit) => format!(" left of a {} limit", size(limit)),
        None => format!(" of {} free", size(room.capacity_bytes)),
    };
    let after = figures.is_some_and(|figures| figures.to_copy_bytes > 0)
        || room.after.is_some_and(|after| after != room.now);
    (
        size(left),
        if after {
            format!("{of} after sync")
        } else {
            of
        },
    )
}

/// How tall the bar is, the gap under it, and the one line of words there.
/// A device's room and a run's progress take the same place and the same
/// height, so that nothing under them moves as a sync begins or ends.
const BAR: f32 = 9.;
const GAP: f32 = 8.;
const LINE: f32 = 18.;

/// The one line under the bar: what is said from its left, cut where it
/// does not fit, and what stands whole at its right.
fn line(left: Div, right: Div) -> Div {
    div()
        .debug_selector(|| "room-words".into())
        .mt(px(GAP))
        .h(px(LINE))
        .flex()
        .items_center()
        .gap(px(18.))
        .overflow_hidden()
        .whitespace_nowrap()
        .text_size(px(12.5))
        .line_height(px(LINE))
        .text_color(theme::dim())
        .child(left.flex_1().min_w_0().overflow_hidden())
        .child(right.flex_none())
}

/// The bar and what it says.
pub(crate) fn bar(
    detail: &SyncDeviceDetail,
    room: &SyncDeviceRoom,
    figures: Option<&SyncDeviceFigures>,
) -> Div {
    let Stretches {
        kept,
        adding,
        left,
        line: most,
    } = stretches(room);
    // The stretch at either end is rounded as the bar is: a clip is square.
    let first = [kept, adding, left].iter().position(|share| *share > 0.);
    let full = kept + adding + left >= 0.999;
    let last = [kept, adding, left].iter().rposition(|share| *share > 0.);
    let stretch = |at: usize, name: &'static str, share: f32, color: Rgba| {
        (share > 0.).then(|| {
            div()
                .debug_selector(move || format!("room-{name}"))
                .h_full()
                // A stretch that is there is seen, however little it is.
                .min_w(px(2.))
                .w(relative(share))
                .when(first == Some(at), |stretch| stretch.rounded_l_full())
                .when(full && last == Some(at), |stretch| stretch.rounded_r_full())
                .bg(color)
        })
    };
    let over = room.over_bytes.is_some_and(|over| over > 0);
    let (free, of) = free(detail, room, figures);
    let keys = legend(room).into_iter().map(|(label, said, color)| {
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .child(div().size(px(8.)).rounded(px(2.)).bg(color))
            .child(label)
            .child(
                div()
                    .font_weight(FontWeight(600.))
                    .text_color(theme::ink())
                    .child(said),
            )
    });
    div()
        .debug_selector(|| "room".into())
        .child(
            div()
                .relative()
                .h(px(BAR))
                .w_full()
                .child(
                    div()
                        .size_full()
                        .flex()
                        .rounded_full()
                        .overflow_hidden()
                        .gap(px(1.))
                        .bg(theme::fill())
                        .children(stretch(0, "kept", kept, theme::acc()))
                        .children(stretch(1, "adding", adding, theme::room_adding()))
                        .children(stretch(2, "left", left, theme::room_left())),
                )
                // Up to where a sync may fill it, in amber where what is
                // wanted goes past that.
                .children((most < 1. || over).then(|| {
                    div()
                        .debug_selector(|| "room-line".into())
                        .absolute()
                        .top(px(-3.))
                        .h(px(15.))
                        .w(px(2.))
                        .rounded(px(1.))
                        .left(relative(most.clamp(0., 1.)))
                        .ml(px(-2.))
                        .bg(if over {
                            theme::need_text()
                        } else {
                            theme::ink()
                        })
                })),
        )
        .child(line(
            div().flex().gap(px(18.)).children(keys),
            div()
                .flex()
                .debug_selector(|| "room-free".into())
                .child(
                    div()
                        .font_weight(FontWeight(600.))
                        .text_color(theme::ink())
                        .child(free),
                )
                .child(of),
        ))
}

/// How far a run's copy has come, as a share of its bytes, or of its actions
/// on a zero-byte run (removals or in-place retags).
pub(crate) fn share(run: &SyncDeviceRun) -> f32 {
    let (done, total) = words::run_progress(run);
    if total == 0 {
        0.
    } else {
        (done as f64 / total as f64).clamp(0., 1.) as f32
    }
}

/// How long the bar of a step with no measure takes to breathe once.
const BREATH: Duration = Duration::from_millis(1600);

/// A run's progress, where the bar of room is while nothing runs: the bar
/// fills as the copy goes, and at a step with no measure of its own
/// breathes whole. Under it, on the one line, what is being done and how
/// far it has come, each in its own place so that neither moves the other.
pub(crate) fn progress(run: &SyncDeviceRun) -> Div {
    let step = words::step(run);
    let copying = step == Some(SyncDeviceStepName::Copy);
    let stopping = run.state == SyncDeviceRunState::Stopping;
    let fill = div()
        .debug_selector(|| "run-bar".into())
        .h_full()
        .rounded_full()
        .bg(theme::working());
    let fill = if copying {
        fill.min_w(px(2.))
            .w(relative(share(run)))
            .into_any_element()
    } else if crate::platform::reduce_motion() {
        fill.w_full().opacity(0.5).into_any_element()
    } else {
        fill.w_full()
            .with_animation("breathing", Animation::new(BREATH).repeat(), |fill, at| {
                fill.opacity(0.3 + 0.3 * (1. - (2. * at - 1.).abs()))
            })
            .into_any_element()
    };
    // What is being done stays put: the step, and after it, while it
    // copies, the track being written. A track is prepared, copied and
    // checked in a moment, so its own state is its row's to say, and between
    // two tracks only the track's name goes.
    let doing = words::step_words(step, stopping);
    let track = run
        .working
        .first()
        .filter(|_| copying && !stopping)
        .map(|track| {
            let title = track.title.clone().unwrap_or_else(|| "Untitled".to_owned());
            match &track.artist {
                Some(artist) => format!("{title} · {artist}"),
                None => title,
            }
        });
    div()
        .debug_selector(|| "run-progress".into())
        .child(
            div()
                .h(px(BAR))
                .w_full()
                .rounded_full()
                .overflow_hidden()
                .bg(theme::fill2())
                .child(fill),
        )
        .child(line(
            div()
                .flex()
                .gap(px(8.))
                .child(
                    div()
                        .debug_selector(|| "run-now".into())
                        .flex_none()
                        .text_color(theme::ink())
                        .child(doing),
                )
                .children(track.map(|track| {
                    div()
                        .debug_selector(|| "run-track".into())
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(track)
                })),
            div()
                .debug_selector(|| "run-figures".into())
                .children(copying.then(|| words::progress(run))),
        ))
}

#[cfg(test)]
mod tests {
    use ritornel_contract::{SyncDeviceBasis, SyncDeviceSpace};

    use super::*;

    fn space(managed: u64, unmanaged: u64, free: u64) -> SyncDeviceSpace {
        SyncDeviceSpace {
            managed_bytes: managed,
            unmanaged_bytes: unmanaged,
            free_bytes: free,
        }
    }

    fn room(now: SyncDeviceSpace, after: Option<SyncDeviceSpace>) -> SyncDeviceRoom {
        SyncDeviceRoom {
            capacity_bytes: 1_000,
            limit_bytes: None,
            reserve_bytes: 100,
            now,
            after,
            over_bytes: None,
            basis: SyncDeviceBasis::Live,
        }
    }

    #[test]
    fn the_bar_splits_what_stays_from_what_is_added_and_what_is_left_alone() {
        let room_now = room(space(400, 100, 500), Some(space(600, 100, 300)));
        let bar = stretches(&room_now);
        assert_eq!(bar.kept, 0.4);
        assert!((bar.adding - 0.2).abs() < 1e-6);
        assert_eq!(bar.left, 0.1);
        assert_eq!(bar.line, 0.9);

        // A sync that removes adds nothing to what stays.
        let less = stretches(&room(space(400, 0, 600), Some(space(250, 0, 750))));
        assert_eq!((less.kept, less.adding), (0.25, 0.));

        // With no plan, it is what is on it.
        let bare = stretches(&room(space(400, 0, 600), None));
        assert_eq!((bare.kept, bare.adding), (0.4, 0.));

        // What the system keeps on a disk is not free either.
        let shared = stretches(&room(space(400, 100, 200), None));
        assert!((shared.left - 0.4).abs() < 1e-6);
    }

    #[test]
    fn a_plan_that_does_not_fit_never_runs_past_the_bar_and_says_by_how_much() {
        let mut over = room(space(400, 300, 300), Some(space(1_400, 300, 0)));
        over.over_bytes = Some(800);
        let bar = stretches(&over);
        assert!(bar.kept + bar.adding + bar.left <= 1.0001, "{bar:?}");
        assert!(
            legend(&over)
                .iter()
                .any(|(label, said, _)| *label == "Doesn’t fit" && said == "800 bytes")
        );
        // The legend matches the bar's stretches rather than showing a phantom
        // adding swatch when a sync only shrinks or replaces in place.
        let shrink = room(space(400, 0, 600), Some(space(250, 0, 750)));
        let shrink_legend = legend(&shrink);
        assert_eq!(shrink_legend.len(), 1);
        assert_eq!(
            shrink_legend
                .first()
                .map(|(label, said, _)| (*label, said.as_str())),
            Some(("Music", "250 bytes"))
        );
    }

    #[test]
    fn a_limit_is_what_the_bar_is_as_long_as_and_leaves_the_rest_of_the_disk_out() {
        let mut limited = room(space(100, 0, 500), None);
        limited.limit_bytes = Some(200);
        let bar = stretches(&limited);
        assert_eq!((bar.kept, bar.left, bar.line), (0.5, 0., 1.));
        assert!(
            legend(&limited)
                .iter()
                .all(|(label, ..)| *label != "Other files")
        );

        // What is left of it is what it has room for, not the whole disk's.
        let detail = super::super::tests::folder_with(limited);
        assert_eq!(left_after(&detail, 500), (100, true));
        // Unless the disk has less.
        assert_eq!(left_after(&detail, 60), (60, false));
        let mut tight = limited;
        tight.now.free_bytes = 150;
        tight.limit_bytes = Some(500);
        let bar = stretches(&tight);
        assert!((bar.line - 0.3).abs() < 1e-6, "{bar:?}");
        // One larger than its disk is no limit.
        let mut loose = room(space(100, 0, 500), None);
        loose.limit_bytes = Some(5_000);
        assert_eq!(
            stretches(&loose),
            stretches(&room(space(100, 0, 500), None))
        );

        let none = SyncDeviceRoom {
            capacity_bytes: 0,
            ..room(space(0, 0, 0), None)
        };
        assert_eq!(stretches(&none).kept, 0.);
    }
}
