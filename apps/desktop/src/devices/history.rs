//! History, of a player's page: what was played on it, when, and what
//! became of sending each to Last.fm, under the settings for importing and
//! scrobbling its plays.

use gpui::prelude::FluentBuilder as _;
use gpui::{ClickEvent, Context, Div, InteractiveElement, ParentElement, Styled, div, px};
use ritornel_contract::{
    Patch, SyncDeviceAttentionCode, SyncDeviceDelivery, SyncDeviceDetail, SyncDeviceLogClock,
    SyncDeviceLogging, SyncDeviceNotSent, SyncDevicePlay, SyncDeviceSettings,
};

use super::model::{Devices, Open};
use super::rows::{self, Row};
use super::{DevicesPage, choice, label, more, words};
use crate::controls;
use crate::marks::said;
use crate::settings::words::Clock;
use crate::theme::{self, Status};
use crate::words::plural;

/// How wide the column of when a play was made is.
const WHEN: f32 = 148.;

/// After how many days away a player can be asked for.
const REMIND: [Option<u32>; 5] = [None, Some(7), Some(10), Some(13), Some(30)];
/// A clock further than this from its host's is said to be wrong: what the
/// hub allows a play's time to be out by before it keeps the play from
/// being scrobbled, so that a clock that holds plays back is never one that
/// goes unsaid.
pub(super) const CLOCK_OFF_MS: u64 = 60 * 1000;

/// The clocks a play log may be written in, in their menu's order.
pub(super) const LOG_CLOCKS: [SyncDeviceLogClock; 2] =
    [SyncDeviceLogClock::Local, SyncDeviceLogClock::Utc];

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
    if !detail.capabilities.scrobble
        || detail.device.connection.attached
        || !detail.settings.scrobble_plays
    {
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

impl DevicesPage {
    pub(super) fn history_view(
        &mut self,
        model: &Devices,
        open: &Open,
        detail: &SyncDeviceDetail,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> Div {
        let mut view = div().flex().flex_col();
        let may_change = model.may_change();
        let Some(settings) = model.settings() else {
            return view;
        };
        // A menu stays open while the device chosen may become another, and
        // its choice is this one's alone.
        let id = open.id;
        let (import, scrobble, remind_after) = (
            settings.read_plays,
            settings.scrobble_plays,
            settings.remind_after_days,
        );
        view = view.child(
            div()
                .debug_selector(|| "play-settings".into())
                .mb(px(14.))
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x(px(24.))
                .gap_y(px(10.))
                .text_size(px(13.))
                .child(controls::toggle(
                    "read-plays",
                    "Import plays",
                    import,
                    may_change,
                    cx.listener(move |page, _, _, cx| {
                        page.devices.update(cx, |devices, cx| {
                            devices.set(
                                cx,
                                |settings| settings.read_plays = !import,
                                |params| params.read_plays = Some(!import),
                            );
                        });
                    }),
                ))
                .children(detail.capabilities.scrobble.then(|| {
                    controls::toggle(
                        "scrobble-plays",
                        "Scrobble to Last.fm",
                        scrobble,
                        // There are none to send where none are imported.
                        may_change && import,
                        cx.listener(move |page, _, _, cx| {
                            page.devices.update(cx, |devices, cx| {
                                devices.set(
                                    cx,
                                    |settings| settings.scrobble_plays = !scrobble,
                                    |params| params.scrobble_plays = Some(!scrobble),
                                );
                            });
                        }),
                    )
                }))
                .child(setting(
                    "Remind to connect",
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
                                    choice(remind(days), days == remind_after, move |_, cx| {
                                        devices.update(cx, |devices, cx| {
                                            devices.set_on(
                                                id,
                                                cx,
                                                |settings| settings.remind_after_days = days,
                                                |params| {
                                                    params.remind_after_days =
                                                        Patch::from_option(days)
                                                },
                                            );
                                        });
                                    })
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
                    ),
                    may_change,
                )),
        );
        let scrobble_capable = detail.capabilities.scrobble;
        if !scrobble_capable && import {
            view = view.child(
                rows::line(
                    "This player keeps play counts without times, so its plays go to your history and aren’t scrobbled.",
                )
                .debug_selector(|| "counter-plays-note".into()),
            );
        }
        let counts: Vec<Div> = detail
            .plays
            .iter()
            .flat_map(|plays| &plays.deliveries)
            .filter(|one| {
                one.count > 0
                    && (scrobble_capable
                        || one.delivery
                            != SyncDeviceDelivery::NotSent {
                                why: SyncDeviceNotSent::Undated,
                            })
            })
            .map(|one| {
                let (_, status) = words::delivery(one.delivery);
                said(status.into(), words::delivered(one.delivery, one.count)).flex_none()
            })
            .collect();
        if !counts.is_empty() {
            view = view.child(
                rows::bar()
                    .debug_selector(|| "play-counts".into())
                    .flex_wrap()
                    .gap_x(px(18.))
                    .text_size(px(13.))
                    .text_color(theme::dim())
                    .children(counts),
            );
        }
        if let Some(problem) = &open.plays.problem {
            view = view.child(div().mb(px(8.)).child(problem.notice(
                "Its plays could not be read.",
                cx.listener(|page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.read_plays(cx));
                }),
            )));
        }
        let Some((total, plays)) = &open.plays.read else {
            return view;
        };
        if plays.is_empty() {
            let imported = detail
                .plays
                .as_ref()
                .is_some_and(|plays| plays.last_read_ms.is_some());
            return view.child(
                rows::line(if !import {
                    "Importing plays is off."
                } else if imported {
                    "No plays yet."
                } else {
                    "Its plays haven’t been imported yet."
                })
                .debug_selector(|| "no-plays".into()),
            );
        }
        let mut list = div().flex().flex_col();
        for play in plays {
            list = list.child(self.play_row(play, scrobble_capable, clock));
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

    fn play_row(&mut self, play: &SyncDevicePlay, scrobble_capable: bool, clock: &Clock) -> Div {
        let title = play
            .title
            .clone()
            .or_else(|| {
                play.path
                    .as_deref()
                    .map(|path| words::file_name(path).to_owned())
            })
            .unwrap_or_else(|| "Unknown".to_owned());
        // One that matched nothing is told by where it was on the device,
        // unless its path has no folder to add past the title.
        let under = play.artist.clone().or_else(|| {
            play.path
                .as_deref()
                .filter(|path| play.title.is_none() && words::file_name(path) != *path)
                .map(str::to_owned)
        });
        let at = words::play_when(play, clock);
        let (delivery, status) = words::delivery(play.delivery);
        let row = Row::new(title)
            .lead(self.thumbs.cover(play.art_id))
            .sub(under);
        // Only exceptions are said on a row: undated plays are normal on a
        // counter player, and accepted plays are counted above the list.
        let expected = play.delivery == SyncDeviceDelivery::Accepted
            || (!scrobble_capable
                && play.delivery
                    == SyncDeviceDelivery::NotSent {
                        why: SyncDeviceNotSent::Undated,
                    });
        let row = if expected {
            row
        } else {
            row.about_with(said(status.into(), delivery))
        };
        row.end(
            div()
                .w_full()
                .text_right()
                .whitespace_nowrap()
                .text_size(px(12.5))
                .text_color(theme::dim())
                .child(at),
            WHEN,
        )
        .draw()
        .debug_selector(|| "play-row".into())
    }
}

/// A setting that is one of several: its label, then the pop-up that says
/// which, faded where the session may not change it.
fn setting(text: &'static str, control: gpui::Stateful<Div>, may_change: bool) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(10.))
        .child(label(text))
        .child(control.when(!may_change, |control| control.opacity(theme::DISABLED)))
}

/// What a player's own state keeps from its history, each as a warning for
/// the state's card: plays being lost, a date to connect it by, a clock that
/// is wrong.
pub(super) fn warnings(
    detail: &SyncDeviceDetail,
    settings: Option<&SyncDeviceSettings>,
    clock: &Clock,
) -> Vec<(&'static str, Status, String, String)> {
    let mut warnings = Vec::new();
    // A player that logs nothing says so even where it is ignored, as long
    // as its plays are wanted.
    let wanted = settings.is_some_and(|settings| settings.read_plays);
    let logging_off = wanted
        && detail
            .probe
            .as_ref()
            .is_some_and(|probe| probe.logging == SyncDeviceLogging::Off);
    let said_so = detail
        .device
        .attention
        .reasons
        .iter()
        .any(|one| one.reason == SyncDeviceAttentionCode::LoggingOff);
    if logging_off && !said_so {
        let (what, then) = words::attention(SyncDeviceAttentionCode::LoggingOff);
        warnings.push((
            "logging_off",
            Status::Need,
            what.to_owned(),
            then.to_owned(),
        ));
    }
    if let Some((status, what, then)) = connect_by(detail, clock) {
        warnings.push(("connect-by", status, what, then));
    }
    if let Some((status, what, then)) = clock_off(detail) {
        warnings.push(("clock-off", status, what, then));
    }
    warnings
}

/// Whether a player's clock is wrong, by as much as the hub worked out from
/// the clock its play log is written in, or was when plays were read: what
/// is wrong, and what to do about it. A clock the hub could not compare says
/// nothing.
fn clock_off(detail: &SyncDeviceDetail) -> Option<(Status, String, String)> {
    let skew = detail
        .probe
        .as_ref()
        .and_then(|probe| probe.clock)
        .and_then(|clock| clock.skew_ms);
    if let Some(off) = skew.filter(|off| off.unsigned_abs() > CLOCK_OFF_MS) {
        let by = words::span(off.unsigned_abs());
        let way = if off > 0 { "ahead" } else { "behind" };
        return Some((
            Status::Need,
            format!("Its clock is {by} {way}."),
            "Set it on the player, so that plays have the right time. If it’s out by whole hours, check Play Log Clock in the ··· menu.".to_owned(),
        ));
    }
    let held = detail.plays.as_ref().is_some_and(|plays| {
        plays.deliveries.iter().any(|one| {
            one.count > 0
                && one.delivery
                    == SyncDeviceDelivery::NotSent {
                        why: SyncDeviceNotSent::ClockWrong,
                    }
        })
    });
    // Nothing can be done about those now, so it is a note and no warning.
    held.then(|| {
        (
            Status::Quiet,
            "Its clock was wrong when some plays were read.".to_owned(),
            "Those plays are in your history and aren’t scrobbled.".to_owned(),
        )
    })
}
