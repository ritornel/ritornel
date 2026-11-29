//! The Plays view of a player's page: what was played on it, when, and what
//! became of sending each to Last.fm.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement, ParentElement, Styled, div, px,
};
use ritornel_contract::{SyncDeviceDetail, SyncDeviceNotSent, SyncDevicePlay};

use super::model::{Devices, Open};
use super::{DevicesPage, choice, label, more, words};
use crate::controls;
use crate::marks::said;
use crate::settings::words::{Clock, when, when_capital};
use crate::theme::{self, Status};
use crate::words::plural;

/// After how many days away a player can be asked for.
const REMIND: [Option<u32>; 5] = [None, Some(7), Some(10), Some(13), Some(30)];
/// A clock this far from its host's is said to be wrong.
const CLOCK_OFF_MS: i64 = 5 * 60 * 1000;

/// Those, and one that was set otherwise.
pub(super) fn reminders(now: Option<u32>) -> Vec<Option<u32>> {
    let mut days = REMIND.to_vec();
    if !days.contains(&now) {
        days.push(now);
    }
    days
}

pub(super) fn remind(days: Option<u32>) -> String {
    days.map_or_else(
        || "Never".to_owned(),
        |days| format!("After {}", plural(u64::from(days), "day")),
    )
}

/// By when a player is to be connected for its plays to be sent, and what
/// happens after. Where it is connected there is nothing to say.
pub(super) fn connect_by(
    detail: &SyncDeviceDetail,
    clock: &Clock,
) -> Option<(Status, String, String)> {
    let by = detail.device.connect_by_ms?;
    if detail.device.connection.attached || !detail.settings.scrobble_plays {
        return None;
    }
    let name = &detail.device.name;
    Some(if by > clock.now {
        (
            Status::Need,
            format!("Connect {name} by {}.", words::day(by, clock)),
            "Last.fm takes plays for about two weeks. Any made on it since it was last read can be sent until then, and after that they go to your history only.".to_owned(),
        )
    } else {
        (
            Status::Need,
            format!("{name} was due by {}.", words::day(by, clock)),
            "Its oldest plays are now too old for Last.fm, and go to your history only. Connect it so that no more are.".to_owned(),
        )
    })
}

/// What came back, counted.
pub(super) fn summary(detail: &SyncDeviceDetail, clock: &Clock) -> String {
    let Some(plays) = &detail.plays else {
        return "Its plays haven’t been read yet.".to_owned();
    };
    let Some(read) = plays.last_read_ms else {
        return "Its plays haven’t been read yet.".to_owned();
    };
    format!(
        "{} · last read {}",
        plural(plays.count, "play"),
        when(read, clock)
    )
}

impl DevicesPage {
    pub(super) fn plays_view(
        &mut self,
        model: &Devices,
        open: &Open,
        detail: &SyncDeviceDetail,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> Div {
        let mut view = div().flex().flex_col().gap(px(16.));
        if let Some((status, what, then)) = connect_by(detail, clock) {
            view = view.child(
                controls::notice(status, what, then, None).debug_selector(|| "connect-by".into()),
            );
        }
        let may_change = model.may_change();
        let Some(settings) = model.settings() else {
            return view;
        };
        let (read_plays, scrobble, remind_after) = (
            settings.read_plays,
            settings.scrobble_plays,
            settings.remind_after_days,
        );
        view = view.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x(px(24.))
                .gap_y(px(10.))
                .text_size(px(13.))
                .child(controls::toggle(
                    "read-plays",
                    "Read plays",
                    read_plays,
                    may_change,
                    cx.listener(move |page, _, _, cx| {
                        page.devices.update(cx, |devices, cx| {
                            devices.set(
                                cx,
                                |settings| settings.read_plays = !read_plays,
                                |params| params.read_plays = Some(!read_plays),
                            );
                        });
                    }),
                ))
                .child(controls::toggle(
                    "scrobble-plays",
                    "Scrobble plays",
                    scrobble,
                    // There are none to send where none are read.
                    may_change && read_plays,
                    cx.listener(move |page, _, _, cx| {
                        page.devices.update(cx, |devices, cx| {
                            devices.set(
                                cx,
                                |settings| settings.scrobble_plays = !scrobble,
                                |params| params.scrobble_plays = Some(!scrobble),
                            );
                        });
                    }),
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(label("Remind me to connect it"))
                        .child(
                            controls::pop_up(
                                "device-remind",
                                remind(remind_after),
                                138.,
                                cx.listener(move |page, event: &ClickEvent, window, cx| {
                                    if !may_change {
                                        return;
                                    }
                                    let entries = reminders(remind_after)
                                        .into_iter()
                                        .map(|days| {
                                            let devices = page.devices.clone();
                                            choice(
                                                remind(days),
                                                days == remind_after,
                                                move |_, cx| {
                                                    devices.update(cx, |devices, cx| {
                                                        devices.set(
                                                            cx,
                                                            |settings| {
                                                                settings.remind_after_days = days
                                                            },
                                                            |params| {
                                                                params.remind_after_days =
                                                                    Some(days)
                                                            },
                                                        );
                                                    });
                                                },
                                            )
                                        })
                                        .collect();
                                    crate::menu::popup(
                                        "device-remind".to_owned(),
                                        entries,
                                        event.position(),
                                        window,
                                        cx,
                                    );
                                }),
                            )
                            .when(!may_change, |control| control.opacity(theme::DISABLED)),
                        ),
                ),
        );
        view = view.child(
            div()
                .text_size(px(13.))
                .text_color(theme::dim())
                .child(summary(detail, clock)),
        );
        if let Some(line) = clock_line(detail) {
            view = view.child(
                div()
                    .debug_selector(|| "clock-off".into())
                    .max_w(px(680.))
                    .text_size(px(13.))
                    .child(said(Status::Need.into(), line)),
            );
        }
        if let Some(plays) = &detail.plays {
            view = view.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_x(px(18.))
                    .gap_y(px(4.))
                    .text_size(px(12.5))
                    .text_color(theme::dim())
                    .children(
                        plays
                            .deliveries
                            .iter()
                            .filter(|one| one.count > 0)
                            .map(|one| {
                                let (_, status) = words::delivery(one.delivery);
                                said(status.into(), words::delivered(one.delivery, one.count))
                            }),
                    ),
            );
        }
        if let Some(problem) = &open.plays.problem {
            view = view.child(problem.notice(
                "Its plays could not be read.",
                cx.listener(|page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.read_plays(cx));
                }),
            ));
        }
        let Some((total, plays)) = &open.plays.read else {
            return view;
        };
        if plays.is_empty() {
            return view.child(
                div()
                    .debug_selector(|| "no-plays".into())
                    .text_size(px(13.))
                    .text_color(theme::dim())
                    .child("No plays have come from it yet."),
            );
        }
        let mut list = div().flex().flex_col();
        for play in plays {
            list = list.child(self.play_row(play, clock));
        }
        let left = total.saturating_sub(plays.len() as u64);
        if left > 0 {
            list = list.child(div().pt(px(8.)).flex().child(
                more("more-plays", left, "play").on_click(cx.listener(|page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.more_plays(cx));
                })),
            ));
        }
        view.child(list)
    }

    fn play_row(&mut self, play: &SyncDevicePlay, clock: &Clock) -> Div {
        let title = play
            .title
            .clone()
            .or_else(|| {
                play.path
                    .as_deref()
                    .map(|path| words::file_name(path).to_owned())
            })
            .unwrap_or_else(|| "Unknown".to_owned());
        // One that matched nothing is told by where it was on the device.
        let under = play.artist.clone().or_else(|| {
            play.path
                .as_deref()
                .filter(|_| play.title.is_none())
                .map(str::to_owned)
        });
        let at = play
            .at_ms
            .map_or_else(|| "No time".to_owned(), |at| when_capital(at, clock));
        let (delivery, status) = words::delivery(play.delivery);
        div()
            .debug_selector(|| "play-row".into())
            .flex()
            .items_center()
            .gap(px(12.))
            .min_h(px(42.))
            .py(px(4.))
            .child(self.thumbs.cover(play.art_id))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.5))
                            .line_height(px(18.))
                            .font_weight(FontWeight(550.))
                            .child(title),
                    )
                    .children(under.map(|under| {
                        div()
                            .truncate()
                            .text_size(px(12.5))
                            .line_height(px(16.))
                            .text_color(theme::dim())
                            .child(under)
                    })),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(170.))
                    .text_size(px(12.5))
                    .text_color(theme::dim())
                    .child(at),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(230.))
                    .text_size(px(12.5))
                    .text_color(theme::dim())
                    .child(said(status.into(), delivery)),
            )
    }
}

/// Whether a player's clock was wrong when it was read, or could not be
/// checked while that keeps plays from being sent.
fn clock_line(detail: &SyncDeviceDetail) -> Option<String> {
    let probe = detail.probe.as_ref()?;
    if let Some(clock) = probe.clock {
        let off = clock.device_ms - clock.host_ms;
        if off.abs() < CLOCK_OFF_MS {
            return None;
        }
        let by = words::span(off.unsigned_abs());
        let way = if off > 0 { "ahead" } else { "behind" };
        return Some(format!(
            "Its clock is {by} {way}. Set it on the player, so that plays have the right time."
        ));
    }
    let held = detail.plays.as_ref().is_some_and(|plays| {
        plays.deliveries.iter().any(|one| {
            one.count > 0
                && one.delivery
                    == ritornel_contract::SyncDeviceDelivery::NotSent {
                        why: SyncDeviceNotSent::ClockUnchecked,
                    }
        })
    });
    held.then(|| {
        "Its clock couldn’t be checked, so plays are kept in your history and not sent.".to_owned()
    })
}
