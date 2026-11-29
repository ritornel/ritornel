//! The Sync view of a device's page: when it last synced, what starts a
//! sync, how the one under way goes, and what the next one would do.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px, relative,
};
use ritornel_contract::{
    Id, SyncDeviceActionKind, SyncDeviceActionState, SyncDeviceChoice, SyncDeviceConflict,
    SyncDeviceConflictSide, SyncDeviceCounts, SyncDeviceDetail, SyncDeviceGroupBy,
    SyncDeviceGroupRow, SyncDeviceMode, SyncDeviceOnConnect, SyncDeviceOnLibraryChange,
    SyncDeviceRow, SyncDeviceRun, SyncDeviceStepState, SyncDeviceTrackRow,
};

use super::model::{Devices, Open, Rows, Shown, Whose};
use super::{DevicesPage, chevron, choice, label, more, words};
use crate::button::{Button, Role};
use crate::controls;
use crate::marks::{Mark, said};
use crate::menu::Entry;
use crate::settings::words::{Clock, when};
use crate::theme::{self, Status};
use crate::words::{plural, thousands};

/// From how much to copy Rockbox's own USB mode is worth leaving for Disk
/// Mode.
const LARGE: u64 = 4_000_000_000;

/// How many actions a plan has in one kind.
fn counted(counts: &SyncDeviceCounts, kind: SyncDeviceActionKind) -> u64 {
    match kind {
        SyncDeviceActionKind::Add => counts.add.tracks,
        SyncDeviceActionKind::Replace => {
            let replace = &counts.replace;
            replace.tags.tracks
                + replace.cover.tracks
                + replace.audio.tracks
                + replace.format.tracks
        }
        SyncDeviceActionKind::Remove => counts.remove.tracks,
        SyncDeviceActionKind::Conflict => counts.conflict.tracks,
        SyncDeviceActionKind::Blocked => counts.blocked.tracks,
    }
}

/// The tracks sent again for their tags or cover alone, and their bytes:
/// what a sync can leave for another day.
pub(super) fn retags(counts: &SyncDeviceCounts) -> (u64, u64) {
    let (tags, cover) = (&counts.replace.tags, &counts.replace.cover);
    (tags.tracks + cover.tracks, tags.bytes + cover.bytes)
}

/// The filters there are, with how many each lists. All and one that is
/// chosen are there however few that is.
pub(super) fn filters(open: &Open, detail: &SyncDeviceDetail) -> Vec<(Shown, &'static str, u64)> {
    let counts = detail
        .plan
        .as_ref()
        .map(|plan| plan.counts)
        .unwrap_or_default();
    let kinds = [
        SyncDeviceActionKind::Add,
        SyncDeviceActionKind::Remove,
        SyncDeviceActionKind::Replace,
        SyncDeviceActionKind::Conflict,
        SyncDeviceActionKind::Blocked,
    ];
    let all = match (&detail.plan, open.running()) {
        (None, Some(run)) => run.actions_total,
        _ => kinds.iter().map(|kind| counted(&counts, *kind)).sum(),
    };
    let only_retags = counts.replace.audio.tracks + counts.replace.format.tracks == 0;
    let mut filters = vec![(Shown::All, "All", all)];
    for kind in kinds {
        let label = match kind {
            SyncDeviceActionKind::Add => "Add",
            SyncDeviceActionKind::Remove => "Remove",
            SyncDeviceActionKind::Replace if only_retags => "Retag",
            SyncDeviceActionKind::Replace => "Replace",
            SyncDeviceActionKind::Conflict => "Conflicts",
            SyncDeviceActionKind::Blocked => "Can’t send",
        };
        filters.push((Shown::Kind(kind), label, counted(&counts, kind)));
    }
    if let Some(left) = open.left {
        filters.push((
            Shown::State(SyncDeviceActionState::Failed),
            "Failed",
            left.failed,
        ));
        filters.push((
            Shown::State(SyncDeviceActionState::InDoubt),
            "To be checked",
            left.in_doubt,
        ));
    }
    filters.retain(|(shown, _, count)| *count > 0 || *shown == Shown::All || *shown == open.shown);
    filters
}

/// What two sides of a conflict are told apart by.
fn side(side: &SyncDeviceConflictSide, clock: &Clock) -> String {
    let mut parts = vec![words::size(side.bytes)];
    parts.extend(side.format.as_ref().map(words::codec));
    parts.extend(side.at_ms.map(|at| when(at, clock)));
    parts.join(" · ")
}

/// The choices on a conflict, in words for what each does to it.
pub(super) fn choices(conflict: &SyncDeviceConflict) -> [(SyncDeviceChoice, &'static str); 3] {
    let keep_library = if conflict.library.is_some() {
        "Use the library’s"
    } else {
        // The library has none to put in its place.
        "Remove it"
    };
    [
        (SyncDeviceChoice::KeepLibrary, keep_library),
        (SyncDeviceChoice::KeepDevice, "Keep the device’s"),
        (SyncDeviceChoice::Skip, "Skip"),
    ]
}

impl DevicesPage {
    pub(super) fn sync_view(
        &mut self,
        model: &Devices,
        open: &Open,
        detail: &SyncDeviceDetail,
        clock: &Clock,
        width: f32,
        cx: &Context<Self>,
    ) -> Div {
        let mut view = div().flex().flex_col().gap(px(16.));
        view = view.child(self.when_line(model, open, detail, clock, cx));
        for line in notes(detail) {
            view = view.child(
                div()
                    .max_w(px(680.))
                    .text_size(px(13.))
                    .line_height(px(19.))
                    .text_color(theme::dim())
                    .child(line),
            );
        }
        if let Some(run) = open.running() {
            view = view.child(progress(run, width));
        }
        if detail.plan.is_none() && open.running().is_none() {
            view = view.child(
                div()
                    .debug_selector(|| "no-plan".into())
                    .text_size(px(13.))
                    .text_color(theme::dim())
                    .child(if detail.device.connection.attached {
                        "What a sync would do is being worked out."
                    } else {
                        "What a sync would do is worked out when it’s connected."
                    }),
            );
        }
        // With no plan, what the last run left can be looked through still.
        let left = open
            .left
            .is_some_and(|left| left.failed + left.in_doubt > 0);
        if detail.plan.is_none() && open.whose().is_none() && !left {
            return view;
        }
        let (tracks, bytes) = detail
            .plan
            .as_ref()
            .map_or((0, 0), |plan| retags(&plan.counts));
        let may_change = model.may_change();
        let filters = filters(open, detail);
        let chips = div()
            .flex()
            .flex_wrap()
            .gap(px(4.))
            .children(filters.into_iter().map(|(shown, label, count)| {
                chip(label, count, open.shown == shown).on_click(cx.listener(
                    move |page, _, _, cx| {
                        page.devices
                            .update(cx, |devices, cx| devices.filter(shown, cx));
                    },
                ))
            }));
        // There is nothing to group where no plan or run is listed.
        let grouped = matches!(open.shown, Shown::All | Shown::Kind(_))
            && open.shown != Shown::Kind(SyncDeviceActionKind::Conflict)
            && open.whose().is_some();
        let by = open.group_by;
        let groups = grouped.then(|| {
            controls::pop_up(
                "device-group",
                words::group_by(by),
                116.,
                cx.listener(move |page, event: &ClickEvent, window, cx| {
                    let entries = [
                        SyncDeviceGroupBy::Album,
                        SyncDeviceGroupBy::Artist,
                        SyncDeviceGroupBy::Track,
                        SyncDeviceGroupBy::Source,
                    ]
                    .map(|one| {
                        let devices = page.devices.clone();
                        choice(words::group_by(one), one == by, move |_, cx| {
                            devices.update(cx, |devices, cx| devices.group(one, cx));
                        })
                    })
                    .into();
                    crate::menu::popup(
                        "device-group".to_owned(),
                        entries,
                        event.position(),
                        window,
                        cx,
                    );
                }),
            )
            .debug_selector(|| "device-group".into())
        });
        view = view.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(10.))
                .child(chips)
                .child(div().flex_1())
                .children((tracks > 0 && open.running().is_none()).then(|| {
                    controls::toggle(
                        "skip-retags",
                        format!("Skip retags ({})", words::size(bytes)),
                        open.skip_retags,
                        may_change,
                        cx.listener(|page, _, _, cx| {
                            page.devices.update(cx, |devices, cx| {
                                devices.toggle_skip_retags(cx);
                            });
                        }),
                    )
                    .text_size(px(13.))
                }))
                .children(groups),
        );
        if let Some(problem) = &open.rows_problem {
            view = view.child(problem.notice(
                match open.whose() {
                    Some(Whose::Run(_)) => "What the sync did could not be listed.",
                    _ => "What a sync would do could not be listed.",
                },
                cx.listener(|page, _, _, cx| {
                    page.devices.update(cx, |devices, cx| devices.read_rows(cx));
                }),
            ));
        }
        let Some(rows) = &open.rows else {
            return view;
        };
        if rows.rows.is_empty() {
            return view.child(
                div()
                    .debug_selector(|| "nothing-to-do".into())
                    .text_size(px(13.))
                    .text_color(theme::dim())
                    .child(match open.shown {
                        Shown::All => "Nothing to do. It has everything it should.",
                        _ => "None.",
                    }),
            );
        }
        if open.shown == Shown::Kind(SyncDeviceActionKind::Conflict) {
            view = view.child(self.for_all(model, rows, cx));
        }
        view.child(self.rows(model, open, detail, rows, clock, cx))
    }

    /// When it last synced, and what starts a sync by itself.
    fn when_line(
        &self,
        model: &Devices,
        open: &Open,
        detail: &SyncDeviceDetail,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> Div {
        let failed = open.left.map(|left| left.failed);
        let may_change = model.may_change();
        let settings = model.settings();
        let connect = settings.and_then(|settings| settings.on_connect);
        let change = settings.and_then(|settings| settings.on_library_change);
        let control = match (connect, change) {
            (Some(now), _) => Some((
                "When plugged in",
                words::on_connect(now),
                [
                    SyncDeviceOnConnect::Nothing,
                    SyncDeviceOnConnect::Ask,
                    SyncDeviceOnConnect::Sync,
                ]
                .map(|one| (words::on_connect(one), one == now, Starts::Connect(one)))
                .to_vec(),
            )),
            (None, Some(now)) => Some((
                "When the library changes",
                words::on_library_change(now),
                [
                    SyncDeviceOnLibraryChange::Nothing,
                    SyncDeviceOnLibraryChange::Sync,
                ]
                .map(|one| {
                    (
                        words::on_library_change(one),
                        one == now,
                        Starts::Change(one),
                    )
                })
                .to_vec(),
            )),
            (None, None) => None,
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .debug_selector(|| "last-sync".into())
                    .text_size(px(13.))
                    .text_color(theme::dim())
                    .child(words::last_run(detail, failed, clock)),
            )
            .child(div().flex_1())
            .children(control.map(|(before, now, choices)| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(label(before))
                    .child(
                        controls::pop_up(
                            "device-starts",
                            now,
                            112.,
                            cx.listener(move |page, event: &ClickEvent, window, cx| {
                                if !may_change {
                                    return;
                                }
                                let entries: Vec<Option<Entry>> = choices
                                    .iter()
                                    .map(|(text, checked, starts)| {
                                        let (devices, starts) = (page.devices.clone(), *starts);
                                        choice(*text, *checked, move |_, cx| {
                                            devices.update(cx, |devices, cx| {
                                                starts.set(devices, cx);
                                            });
                                        })
                                    })
                                    .collect();
                                crate::menu::popup(
                                    "device-starts".to_owned(),
                                    entries,
                                    event.position(),
                                    window,
                                    cx,
                                );
                            }),
                        )
                        .when(!may_change, |control| control.opacity(theme::DISABLED)),
                    )
            }))
    }

    /// One choice for every conflict.
    fn for_all(&self, model: &Devices, rows: &Rows, cx: &Context<Self>) -> Div {
        let may = model.may_change() && model.doing().is_none();
        let plan = matches!(rows.whose, Whose::Plan(_));
        let one = |id: &'static str, text: &'static str, made: SyncDeviceChoice| {
            Button::new(id, text, Role::Secondary)
                .compact()
                .disabled(!may || !plan)
                .on_click(cx.listener(move |page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.resolve(None, made, cx));
                }))
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(label(format!("For all {}", thousands(rows.total))))
            .child(one(
                "all-library",
                "Use the library’s",
                SyncDeviceChoice::KeepLibrary,
            ))
            .child(one(
                "all-device",
                "Keep the device’s",
                SyncDeviceChoice::KeepDevice,
            ))
            .child(one("all-skip", "Skip", SyncDeviceChoice::Skip))
    }

    fn rows(
        &mut self,
        model: &Devices,
        open: &Open,
        detail: &SyncDeviceDetail,
        rows: &Rows,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> Div {
        let run = matches!(rows.whose, Whose::Run(_));
        let may_choose =
            model.may_change() && model.doing().is_none() && !run && open.running().is_none();
        let mut list = div().flex().flex_col();
        for row in &rows.rows {
            match row {
                SyncDeviceRow::Group(group) => {
                    let expanded = open.expanded.contains(&group.group_id);
                    list = list.child(self.group_row(open, detail, group, expanded, run, cx));
                    if !expanded {
                        continue;
                    }
                    if let Some(tracks) = rows.groups.get(&group.group_id) {
                        for track in &tracks.rows {
                            list =
                                list.child(self.track_row(track, true, run, may_choose, clock, cx));
                        }
                        let shown = tracks.rows.len() as u64;
                        if tracks.total > shown {
                            list = list.child(
                                div()
                                    .pl(px(108.))
                                    .py(px(6.))
                                    .text_size(px(12.5))
                                    .text_color(theme::dim())
                                    .child(format!(
                                        "And {}. List by track to see them all.",
                                        plural(tracks.total - shown, "more track")
                                    )),
                            );
                        }
                    }
                }
                SyncDeviceRow::Track(track) => {
                    list = list.child(self.track_row(track, false, run, may_choose, clock, cx));
                }
            }
        }
        let left = rows.total.saturating_sub(rows.rows.len() as u64);
        let one = match open.grouped() {
            SyncDeviceGroupBy::Album => "album",
            SyncDeviceGroupBy::Artist => "artist",
            SyncDeviceGroupBy::Source => "rule",
            SyncDeviceGroupBy::Track => "track",
        };
        list.when(left > 0, |list| {
            list.child(
                div()
                    .pt(px(8.))
                    .flex()
                    .child(
                        more("more-rows", left, one).on_click(cx.listener(|page, _, _, cx| {
                            page.devices.update(cx, |devices, cx| devices.more_rows(cx));
                        })),
                    ),
            )
        })
    }

    fn group_row(
        &mut self,
        open: &Open,
        detail: &SyncDeviceDetail,
        group: &SyncDeviceGroupRow,
        expanded: bool,
        run: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let by = open.grouped();
        let title = match by {
            SyncDeviceGroupBy::Source => source_of(open, detail, &group.group_id),
            _ => group.title.clone(),
        }
        .unwrap_or_else(|| {
            match by {
                SyncDeviceGroupBy::Album => "On no album",
                SyncDeviceGroupBy::Artist => "No artist",
                _ => "No rule",
            }
            .to_owned()
        });
        // An album taken in part says so.
        let tracks = match group.album_tracks {
            Some(all) if all > group.tracks => {
                format!("{} of {}", thousands(group.tracks), plural(all, "track"))
            }
            _ => plural(group.tracks, "track"),
        };
        let kind = group
            .kind
            .map_or("Several", |kind| words::kind(kind, group.reason));
        let mut about = vec![tracks];
        about.extend(group.reason.and_then(words::reason).map(str::to_owned));
        let id = group.group_id.clone();
        let cover = (by == SyncDeviceGroupBy::Album).then(|| self.thumbs.cover(group.art_id));
        let artist = group
            .artist
            .clone()
            .filter(|_| by == SyncDeviceGroupBy::Album);
        let removes = group.kind == Some(SyncDeviceActionKind::Remove);
        let state = run.then_some((group.state, group.bytes_done, group.bytes));
        row_of(
            kind,
            cover,
            title,
            artist,
            about.join(" · "),
            bytes(group.bytes, removes),
            state,
            expanded.into(),
        )
        .id(SharedString::from(format!("group-{id}")))
        .rounded(px(8.))
        .hover(theme::hovered)
        .on_click(cx.listener(move |page, _, _, cx| {
            page.devices
                .update(cx, |devices, cx| devices.toggle_group(&id, cx));
        }))
        .into_any_element()
    }

    fn track_row(
        &mut self,
        track: &SyncDeviceTrackRow,
        within: bool,
        run: bool,
        may_choose: bool,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> AnyElement {
        let mut about: Vec<String> = Vec::new();
        about.extend(words::made(
            track.from.as_ref(),
            track.to.as_ref(),
            track.how,
        ));
        about.extend(words::reason(track.reason).map(str::to_owned));
        let removes = track.kind == SyncDeviceActionKind::Remove;
        let cover = (!within).then(|| self.thumbs.cover(track.art_id));
        let row = row_of(
            words::kind(track.kind, Some(track.reason)),
            cover,
            track.title.clone().unwrap_or_else(|| "Untitled".to_owned()),
            track.artist.clone(),
            about.join(" · "),
            bytes(track.bytes, removes),
            run.then_some((track.state, track.bytes_done, track.bytes)),
            None,
        )
        .when(within, |row| row.pl(px(24.)));
        let mut whole = div().flex().flex_col().child(row);
        // Why it was not done, in full, under it.
        if let Some(error) = &track.error {
            let why = words::error(&error.code);
            let detail = error.detail.trim();
            let status = words::action_status(track.state);
            whole = whole.child(
                div()
                    .debug_selector(|| "row-error".into())
                    .pl(px(108.))
                    .pb(px(8.))
                    .text_size(px(12.5))
                    .line_height(px(18.))
                    .child(
                        div()
                            .when(status == Status::Fail, |why| {
                                why.text_color(theme::fail_text())
                            })
                            .when(status != Status::Fail, |why| why.text_color(theme::dim()))
                            .child(why),
                    )
                    .when(!detail.is_empty() && detail != error.code, |lines| {
                        lines.child(
                            div()
                                .text_color(theme::dim())
                                .child(crate::settings::words::unbroken_paths(detail)),
                        )
                    }),
            );
        }
        if let Some(conflict) = &track.conflict {
            whole = whole.child(conflict_row(
                track.action_id,
                conflict,
                may_choose,
                clock,
                cx,
            ));
        }
        whole.into_any_element()
    }
}

/// What starts a sync by itself, chosen in its menu.
#[derive(Clone, Copy)]
enum Starts {
    Connect(SyncDeviceOnConnect),
    Change(SyncDeviceOnLibraryChange),
}

impl Starts {
    fn set(self, devices: &mut Devices, cx: &mut Context<Devices>) {
        match self {
            Self::Connect(choice) => devices.set(
                cx,
                |settings| settings.on_connect = Some(choice),
                |params| params.on_connect = Some(choice),
            ),
            Self::Change(choice) => devices.set(
                cx,
                |settings| settings.on_library_change = Some(choice),
                |params| params.on_library_change = Some(choice),
            ),
        }
    }
}

/// The source a group of rows is of. Its ID ends in the source's.
fn source_of(open: &Open, detail: &SyncDeviceDetail, group: &str) -> Option<String> {
    let source = detail
        .sources
        .iter()
        .find(|source| group.ends_with(&source.spec.source_id.to_string()))?;
    let name = open.names.get(&source.spec.source_id).map(String::as_str);
    Some(words::source(&source.spec, name))
}

/// Anything the device said of itself that is worth knowing here.
pub(super) fn notes(detail: &SyncDeviceDetail) -> Vec<String> {
    let mut lines: Vec<String> = detail
        .probe
        .iter()
        .flat_map(|probe| &probe.notes)
        .filter_map(|note| words::note(note))
        .map(str::to_owned)
        .collect();
    let large = detail
        .plan
        .as_ref()
        .is_some_and(|plan| plan.figures.to_copy_bytes >= LARGE);
    if large && detail.device.connection.mode == Some(SyncDeviceMode::RockboxUsb) {
        lines.push(
            "This is a lot to copy over Rockbox’s own USB. Apple’s Disk Mode is safer for it. Stop playback on the player first, since starting in Disk Mode loses plays Rockbox hasn’t written yet.".to_owned(),
        );
    }
    if let Some(first) = detail.plan.as_ref().and_then(|plan| plan.first_plays) {
        let mut line = format!(
            "{} on it, {} of them of music in your library",
            plural(first.read, "play"),
            thousands(first.matched)
        );
        if first.to_scrobble > 0 {
            line.push_str(&format!(
                ", {} to be scrobbled",
                thousands(first.to_scrobble)
            ));
        }
        line.push('.');
        lines.push(line);
    }
    lines
}

/// How the run under way goes: its steps, how far it has come, and what it
/// is at.
fn progress(run: &SyncDeviceRun, width: f32) -> Div {
    let share = if run.bytes_total == 0 {
        0.
    } else {
        (run.bytes_done as f64 / run.bytes_total as f64).clamp(0., 1.) as f32
    };
    let steps = run.steps.iter().map(|step| {
        let (mark, color) = match step.state {
            SyncDeviceStepState::Done => (Mark::here(Status::Ok), theme::dim()),
            SyncDeviceStepState::Running => (Mark::here(Status::Working), theme::ink()),
            SyncDeviceStepState::ToCome => (Mark::away(Status::Quiet), theme::dim()),
        };
        div()
            .text_color(color)
            .child(said(mark, words::step(step.step)))
    });
    div()
        .debug_selector(|| "run-progress".into())
        .max_w(px(width.min(760.)))
        .p(px(14.))
        .rounded(px(10.))
        .bg(theme::fill())
        .flex()
        .flex_col()
        .gap(px(10.))
        .text_size(px(13.))
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_x(px(18.))
                .gap_y(px(4.))
                .children(steps),
        )
        .child(
            div()
                .h(px(6.))
                .rounded_full()
                .overflow_hidden()
                .bg(theme::fill2())
                .child(
                    div()
                        .h_full()
                        .rounded_full()
                        .w(relative(share))
                        .bg(theme::working()),
                ),
        )
        .child(
            div()
                .flex()
                .justify_between()
                .gap(px(12.))
                .text_color(theme::dim())
                .child(words::progress(run))
                .child(format!(
                    "{} of {}",
                    thousands(run.actions_done),
                    thousands(run.actions_total)
                )),
        )
        .children(run.working.iter().map(|track| {
            div()
                .flex()
                .gap(px(8.))
                .text_size(px(12.5))
                .text_color(theme::dim())
                .child(
                    div()
                        .flex_none()
                        .w(px(76.))
                        .child(words::action_state(track.state)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(track.title.clone().unwrap_or_else(|| "Untitled".to_owned())),
                )
                .child(format!(
                    "{} of {}",
                    words::size(track.bytes_done),
                    words::size(track.bytes)
                ))
        }))
}

/// One filter: its name and how many it lists.
fn chip(label: &'static str, count: u64, on: bool) -> gpui::Stateful<Div> {
    div()
        .id(SharedString::from(format!("filter-{label}")))
        .debug_selector(move || format!("filter-{label}"))
        .flex()
        .items_center()
        .gap(px(6.))
        .h(px(28.))
        .px(px(11.))
        .rounded_full()
        .text_size(px(13.))
        .whitespace_nowrap()
        .when(on, |chip| chip.bg(theme::fill2()).text_color(theme::ink()))
        .when(!on, |chip| {
            chip.text_color(theme::dim())
                .hover(theme::hovered)
                .active(theme::pressed)
        })
        .child(label)
        .child(
            div()
                .font_weight(FontWeight(650.))
                .text_color(theme::ink())
                .child(thousands(count)),
        )
}

/// What a row takes, or gives back.
fn bytes(bytes: u64, removes: bool) -> String {
    if removes {
        format!("−{}", words::size(bytes))
    } else {
        words::size(bytes)
    }
}

/// A row of the list: what it does, to what, how, and what that takes. A
/// group's is led by its chevron, and a run's ends in where it is.
#[allow(clippy::too_many_arguments, reason = "a row's parts, in their order")]
fn row_of(
    kind: &'static str,
    cover: Option<Div>,
    title: String,
    artist: Option<String>,
    about: String,
    bytes: String,
    state: Option<(SyncDeviceActionState, u64, u64)>,
    group: Option<bool>,
) -> Div {
    div()
        .debug_selector(|| "action-row".into())
        .flex()
        .items_center()
        .gap(px(12.))
        .min_h(px(42.))
        .py(px(4.))
        .child(
            div()
                .flex_none()
                .w(px(66.))
                .text_size(px(12.5))
                .text_color(theme::dim())
                .child(kind),
        )
        .child(
            // A track within a group, and one outside, stand where its
            // chevron does.
            div().flex_none().w(px(12.)).children(group.map(chevron)),
        )
        .children(cover)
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
                .children(artist.map(|artist| {
                    div()
                        .truncate()
                        .text_size(px(12.5))
                        .line_height(px(16.))
                        .text_color(theme::dim())
                        .child(artist)
                })),
        )
        .child(
            div()
                .flex_none()
                .max_w(relative(0.36))
                .truncate()
                .text_size(px(12.5))
                .text_color(theme::dim())
                .child(about),
        )
        .children(state.map(|(state, done, total)| {
            let status = words::action_status(state);
            let words = match state {
                SyncDeviceActionState::Copying if total > 0 => {
                    format!("{}%", (done as f64 / total as f64 * 100.).floor() as u64)
                }
                state => words::action_state(state).to_owned(),
            };
            div()
                .flex_none()
                .w(px(126.))
                .text_size(px(12.5))
                .text_color(theme::dim())
                .child(said(status.into(), words))
        }))
        .child(
            div()
                .flex_none()
                .w(px(74.))
                .text_right()
                .text_size(px(13.))
                .font_weight(FontWeight(550.))
                .child(bytes),
        )
}

/// Both sides of a conflict, and the choices on it.
fn conflict_row(
    action: Id,
    conflict: &SyncDeviceConflict,
    may_choose: bool,
    clock: &Clock,
    cx: &Context<DevicesPage>,
) -> Div {
    let library = conflict
        .library
        .as_ref()
        .map_or_else(|| "nothing".to_owned(), |library| side(library, clock));
    let device = side(&conflict.device, clock);
    let chosen = conflict.choice;
    // One with no signature is not one a choice can be made on.
    let may_choose = may_choose && !conflict.signature.is_empty();
    let buttons = choices(conflict).map(|(made, text)| {
        let signature = conflict.signature.clone();
        let name = match made {
            SyncDeviceChoice::KeepLibrary => "library",
            SyncDeviceChoice::KeepDevice => "device",
            SyncDeviceChoice::Skip => "skip",
        };
        let button = Button::new(
            SharedString::from(format!("choose-{name}-{action}")),
            text,
            Role::Secondary,
        )
        .compact()
        .disabled(!may_choose || chosen == Some(made));
        let button = if chosen == Some(made) {
            button.icon("check")
        } else {
            button
        };
        button.on_click(cx.listener(move |page, _, _, cx| {
            let one = Some((action, signature.clone()));
            page.devices
                .update(cx, |devices, cx| devices.resolve(one, made, cx));
        }))
    });
    div()
        .pl(px(90.))
        .pb(px(12.))
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(px(20.))
        .gap_y(px(8.))
        .text_size(px(12.5))
        .text_color(theme::dim())
        .child(
            div()
                .child(format!("In the library: {library}"))
                .child(div().child(format!("On the device: {device}"))),
        )
        .child(div().flex().gap(px(8.)).children(buttons))
}
