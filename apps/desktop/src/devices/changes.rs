//! Changes, of a device's page: what the next sync would do, or while one
//! runs, what is left of it. The header says how the run goes, so the list
//! is only ever rows.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};
use ritornel_contract::{
    Id, SyncDeviceActionError, SyncDeviceActionErrorCode, SyncDeviceActionKind,
    SyncDeviceActionState, SyncDeviceChoice, SyncDeviceConflict, SyncDeviceConflictSide,
    SyncDeviceCounts, SyncDeviceDetail, SyncDeviceGroupBy, SyncDeviceGroupRow, SyncDeviceMode,
    SyncDeviceRow, SyncDeviceTrackRow,
};
use ritornel_ui::InteractiveExt as _;

use super::model::{Devices, Open, Rows, Shown, Whose};
use super::rows::{self, Row};
use super::{DevicesPage, choice, label, more, words};
use crate::button::{Button, Role};
use crate::controls;
use crate::marks::said;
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
        SyncDeviceActionKind::Retag => counts.retag.tracks,
        SyncDeviceActionKind::Remove => counts.remove.tracks,
        SyncDeviceActionKind::Conflict => counts.conflict.tracks,
        SyncDeviceActionKind::Blocked => counts.blocked.tracks,
    }
}

/// How many actions a plan has in all.
pub(super) fn all(counts: &SyncDeviceCounts) -> u64 {
    KINDS.iter().map(|kind| counted(counts, *kind)).sum()
}

/// The kinds of action, in the order their filters are in.
const KINDS: [SyncDeviceActionKind; 6] = [
    SyncDeviceActionKind::Add,
    SyncDeviceActionKind::Remove,
    SyncDeviceActionKind::Replace,
    SyncDeviceActionKind::Retag,
    SyncDeviceActionKind::Conflict,
    SyncDeviceActionKind::Blocked,
];

/// The tracks sent again for their tags or cover alone, and their bytes:
/// what a sync can leave for another day.
pub(super) fn retags(counts: &SyncDeviceCounts) -> (u64, u64) {
    let (tags, cover) = (&counts.replace.tags, &counts.replace.cover);
    (tags.tracks + cover.tracks, tags.bytes + cover.bytes)
}

/// Whether a plan has changes and every single one is a tag or cover retag.
pub(super) fn only_retags(counts: &SyncDeviceCounts) -> bool {
    let total = all(counts);
    total > 0 && total.saturating_sub(retags(counts).0) == 0
}

/// The filters there are, with how many each lists. All and one that is
/// chosen are there however few that is.
pub(super) fn filters(open: &Open, detail: &SyncDeviceDetail) -> Vec<(Shown, &'static str, u64)> {
    let counts = detail
        .plan
        .as_ref()
        .map(|plan| plan.counts)
        .unwrap_or_default();
    let all = match (&detail.plan, open.running()) {
        (None, Some(run)) => run.actions_total,
        _ => all(&counts),
    };
    let only_retags = counts.replace.audio.tracks + counts.replace.format.tracks == 0
        && counts.replace.tags.tracks + counts.replace.cover.tracks > 0;
    let mut filters = vec![(Shown::All, "All", all)];
    for kind in KINDS {
        let label = match kind {
            SyncDeviceActionKind::Add => "Add",
            SyncDeviceActionKind::Remove => "Remove",
            SyncDeviceActionKind::Replace if only_retags => "Retag",
            SyncDeviceActionKind::Replace => "Replace",
            SyncDeviceActionKind::Retag => "Retag",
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
    pub(super) fn changes_view(
        &mut self,
        model: &Devices,
        open: &Open,
        detail: &SyncDeviceDetail,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> Div {
        let mut view = div().flex().flex_col();
        if open.plan_changed || words::plan_had_changed(detail) {
            // Nothing went wrong: it is said, and the new plan is shown.
            view = view.child(
                rows::line(
                    "The plan had changed, so nothing was written. This is how it stands now.",
                )
                .debug_selector(|| "plan-changed".into()),
            );
        }
        let run = open.running();
        let running = run.is_some();
        if detail.plan.is_none() && !running {
            view = view.child(
                rows::line(if detail.device.connection.attached {
                    "The changes are being worked out."
                } else {
                    "The changes are worked out when it’s connected."
                })
                .debug_selector(|| "no-plan".into()),
            );
        }
        // With no plan, what the last run left can be looked through still.
        let left = open
            .left
            .is_some_and(|left| left.failed + left.in_doubt > 0);
        if detail.plan.is_none() && open.whose().is_none() && !left {
            return view;
        }
        let (retags, bytes) = detail
            .plan
            .as_ref()
            .map_or((0, 0), |plan| retags(&plan.counts));
        let may_change = model.may_change();
        // The filters count what a plan would do. A run has done some of
        // that, so while one is under way only what is left is counted. And
        // one filter says no more than the list does.
        let filters = filters(open, detail);
        let all = match run {
            Some(run) => run.actions_total.saturating_sub(run.actions_done),
            None => filters.first().map_or(0, |(_, _, count)| *count),
        };
        let of_a_run = filters
            .iter()
            .any(|(shown, ..)| matches!(shown, Shown::State(_)));
        let several = open.shown != Shown::All || of_a_run || (!running && filters.len() > 2);
        let chips = several.then(|| {
            div()
                .flex()
                .flex_wrap()
                .gap(px(4.))
                .children(filters.into_iter().map(|(shown, label, count)| {
                    rows::chip(label, Some(count), open.shown == shown).on_click(cx.listener(
                        move |page, _, _, cx| {
                            page.top = 0.;
                            page.devices
                                .update(cx, |devices, cx| devices.filter(shown, cx));
                        },
                    ))
                }))
        });
        // There is nothing to group where no plan or run is listed.
        let grouped = matches!(open.shown, Shown::All | Shown::Kind(_))
            && open.shown != Shown::Kind(SyncDeviceActionKind::Conflict)
            && open.whose().is_some();
        let by = open.group_by;
        let groups = grouped.then(|| {
            group_pop_up(
                "device-group",
                by,
                cx.listener(move |page, event: &ClickEvent, window, cx| {
                    let entries = GROUPS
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
        });
        // Leaving retags for another day is a choice about this list: it is
        // made here, as the filters are, and kept no longer than the plan.
        let skip = (retags > 0 && !running).then(|| {
            rows::chip("Skip retags", None, open.skips_retags())
                .debug_selector(|| "skip-retags".into())
                .when(!may_change, |chip| chip.opacity(theme::DISABLED))
                .when(may_change, |chip| {
                    chip.on_click(cx.listener(|page, _, _, cx| {
                        page.devices.update(cx, |devices, cx| {
                            devices.toggle_skip_retags(cx);
                        });
                    }))
                })
                .child(div().text_color(theme::dim()).child(words::size(bytes)))
        });
        let rows = open.rows.as_ref();
        let none = rows.is_none_or(|rows| rows.rows.is_empty());
        if !none || chips.is_some() || skip.is_some() {
            // One kind of change is counted, with nothing to choose between.
            let count = chips.is_none().then(|| {
                let left = if running { " left" } else { "" };
                label(format!("{}{left}", plural(all, "change")))
                    .debug_selector(|| "changes-count".into())
            });
            view = view.child(
                rows::bar()
                    .flex_wrap()
                    .children(chips)
                    .children(count)
                    .child(div().flex_1())
                    .children(skip)
                    .children(groups.filter(|_| !none)),
            );
        }
        if let Some(problem) = &open.rows_problem {
            view = view.child(div().mb(px(8.)).child(problem.notice(
                match open.whose() {
                    Some(Whose::Run(_)) => "What is left of the sync could not be listed.",
                    _ => "The changes could not be listed.",
                },
                cx.listener(|page, _, _, cx| {
                    page.devices.update(cx, |devices, cx| devices.read_rows(cx));
                }),
            )));
        }
        let Some(rows) = rows else {
            return view;
        };
        if rows.rows.is_empty() {
            let empty_rules = model.rules().is_empty();
            return view.child(
                rows::line(match open.shown {
                    Shown::All if running => "All changes are done.",
                    Shown::All if empty_rules => "No changes. Add a rule to choose music.",
                    Shown::All => "No changes.",
                    _ => "None.",
                })
                .debug_selector(|| "no-changes".into()),
            );
        }
        if open.shown == Shown::Kind(SyncDeviceActionKind::Conflict) {
            view = view.child(self.for_all(model, rows, cx));
        }
        view.child(self.rows(model, open, detail, rows, clock, cx))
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
            .mb(px(8.))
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
                        // Where they all do the same, the group has said it.
                        let mixed = group.kind.is_none();
                        for track in &tracks.rows {
                            let within = Some(mixed);
                            list = list
                                .child(self.track_row(track, within, run, may_choose, clock, cx));
                        }
                        let shown = tracks.rows.len() as u64;
                        if tracks.total > shown {
                            list = list.child(rows::under().child(label(format!(
                                "And {}. List by track to see them all.",
                                plural(tracks.total - shown, "more track")
                            ))));
                        }
                    }
                }
                SyncDeviceRow::Track(track) => {
                    list = list.child(self.track_row(track, None, run, may_choose, clock, cx));
                }
            }
        }
        let left = rows.total.saturating_sub(rows.rows.len() as u64);
        let one = group_noun(open.grouped());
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
            SyncDeviceGroupBy::Rule => rule_of(open, detail, &group.group_id),
            _ => group.title.clone(),
        }
        .unwrap_or_else(|| no_group(by).to_owned());
        let tracks = tracks_of(group.tracks, group.album_tracks);
        let sub = match group
            .artist
            .as_ref()
            .filter(|_| by == SyncDeviceGroupBy::Album)
        {
            Some(artist) => format!("{artist} · {tracks}"),
            None => tracks,
        };
        let (pill, tone) = rows::kind_pill(group.kind, group.reason);
        let id = group.group_id.clone();
        let label = title.clone();
        let row = Row::new(title)
            .lead(self.thumbs.of_group(by, group.art_id))
            .sub(Some(sub))
            .pill(pill, tone)
            .chevron(expanded);
        let row = match bytes(group.bytes, group.kind) {
            Some(size) => row.size(size),
            None => row,
        };
        let why = group.reason.and_then(words::reason).unwrap_or_default();
        let state = run.then(|| group_state(group.state)).flatten();
        let row = match state {
            Some(state) => row.about_with(state),
            None => row.about(why),
        };
        row.draw()
            .id(SharedString::from(format!("group-{id}")))
            .keyboard_disclosure(label, expanded, theme::focus_ring())
            .hover(theme::hovered)
            .on_click(cx.listener(move |page, _, _, cx| {
                page.devices
                    .update(cx, |devices, cx| devices.toggle_group(&id, cx));
            }))
            .into_any_element()
    }

    /// A track's row. Within an open group, `within` says whether the
    /// group's tracks do different things, and each then says its own.
    fn track_row(
        &mut self,
        track: &SyncDeviceTrackRow,
        within: Option<bool>,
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
        let title = track.title.clone().unwrap_or_else(|| "Untitled".to_owned());
        let (pill, tone) = rows::kind_pill(Some(track.kind), Some(track.reason));
        let row = match within {
            Some(mixed) => {
                let row = Row::nested(title);
                if mixed { row.pill(pill, tone) } else { row }
            }
            None => Row::new(title)
                .lead(self.thumbs.cover(track.art_id))
                .sub(track.artist.clone())
                .pill(pill, tone),
        };
        let row = match bytes(track.bytes, Some(track.kind)) {
            Some(size) => row.size(size),
            None => row,
        };
        let row = match state(run, track.state, track.bytes_done, track.bytes) {
            Some(state) => row.about_with(state),
            None => row.about(about.join(" · ")),
        };
        let mut whole = div().flex().flex_col().child(row.draw());
        // Why it was not done, in full, under it.
        if let Some(error) = &track.error {
            let why = words::error(error.code);
            let status = words::action_status(track.state);
            whole = whole.child(
                rows::under()
                    .debug_selector(|| "row-error".into())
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
                    .children(error_detail(error).map(|detail| {
                        div()
                            .text_color(theme::dim())
                            .child(crate::settings::words::unbroken_paths(detail))
                    })),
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

/// The wire name of an action error code, to detect details that merely repeat
/// the code without allocating per draw.
fn error_code_id(code: SyncDeviceActionErrorCode) -> &'static str {
    use SyncDeviceActionErrorCode as Code;
    match code {
        Code::Undecided => "undecided",
        Code::Blocked => "blocked",
        Code::SkipRetags => "skip_retags",
        Code::NoSpace => "no_space",
        Code::PathTaken => "path_taken",
        Code::ChangedOnDevice => "changed_on_device",
        Code::MasterGone => "master_gone",
        Code::MasterUnavailable => "master_unavailable",
        Code::NoEncoder => "no_encoder",
        Code::CoverUnavailable => "cover_unavailable",
        Code::PrepareFailed => "prepare_failed",
        Code::ReadFailed => "read_failed",
        Code::WriteFailed => "write_failed",
        Code::DigestMismatch => "digest_mismatch",
        Code::Stopped => "stopped",
        Code::CutOff => "cut_off",
        Code::NotAuthorised => "not_authorised",
        Code::NoTrack => "no_track",
        Code::EpochEnded => "epoch_ended",
    }
}

/// What the server said of why an action was not done, where that says more
/// than its code does. Of a file that changed on the device it is the file's
/// signature, which says nothing to a person.
pub(super) fn error_detail(error: &SyncDeviceActionError) -> Option<&str> {
    let detail = error.detail.trim();
    let said = !detail.is_empty()
        && detail != error_code_id(error.code)
        && error.code != SyncDeviceActionErrorCode::ChangedOnDevice;
    said.then_some(detail)
}

/// What rows can be grouped by, in their menu's order.
pub(super) const GROUPS: [SyncDeviceGroupBy; 4] = [
    SyncDeviceGroupBy::Album,
    SyncDeviceGroupBy::Artist,
    SyncDeviceGroupBy::Track,
    SyncDeviceGroupBy::Rule,
];

/// The pop-up that says what a list is grouped by.
pub(super) fn group_pop_up(
    id: &'static str,
    by: SyncDeviceGroupBy,
    on_click: impl Fn(&ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<Div> {
    controls::pop_up(id, words::group_by(by), 116., on_click).debug_selector(move || id.into())
}

/// One of what a list is grouped by, for its button for more.
pub(super) fn group_noun(by: SyncDeviceGroupBy) -> &'static str {
    match by {
        SyncDeviceGroupBy::Album => "album",
        SyncDeviceGroupBy::Artist => "artist",
        SyncDeviceGroupBy::Rule => "rule",
        SyncDeviceGroupBy::Track => "track",
    }
}

/// What a group with no title of its own is called.
pub(super) fn no_group(by: SyncDeviceGroupBy) -> &'static str {
    match by {
        SyncDeviceGroupBy::Album => "On no album",
        SyncDeviceGroupBy::Artist => "No artist",
        _ => "Not in a rule",
    }
}

/// How many tracks a group holds. An album held in part says so.
pub(super) fn tracks_of(tracks: u64, album: Option<u64>) -> String {
    match album {
        Some(all) if all > tracks => {
            format!("{} of {}", thousands(tracks), plural(all, "track"))
        }
        _ => plural(tracks, "track"),
    }
}

/// Where a run's row is, once it is anywhere: after its mark, and by how
/// much while it is copied.
fn state(run: bool, state: SyncDeviceActionState, done: u64, total: u64) -> Option<Div> {
    if !run || state == SyncDeviceActionState::Waiting {
        return None;
    }
    let words = match state {
        SyncDeviceActionState::Copying if total > 0 => {
            format!("{}%", (done as f64 / total as f64 * 100.).floor() as u64)
        }
        state => words::action_state(state).to_owned(),
    };
    Some(stated(state, words))
}

/// Where a run's group is. Its tracks are each prepared, copied and checked
/// in turn, so a group says only that it is being synced: one word that
/// stays, whatever its tracks do. It says no share of its bytes, since a
/// run's rows leave out what is done, and a group's bytes are then only
/// those of the tracks still to come: the share would fall back with every
/// track that ends.
fn group_state(state: SyncDeviceActionState) -> Option<Div> {
    let words = group_words(state)?;
    Some(stated(state, words.to_owned()))
}

/// The same, in words.
pub(super) fn group_words(state: SyncDeviceActionState) -> Option<&'static str> {
    use SyncDeviceActionState::{Copying, Preparing, Verifying, Waiting};
    match state {
        Waiting => None,
        Preparing | Copying | Verifying => Some("Syncing"),
        state => Some(words::action_state(state)),
    }
}

/// A row's state, after its mark.
fn stated(state: SyncDeviceActionState, words: String) -> Div {
    said(words::action_status(state).into(), words).debug_selector(|| "row-state".into())
}

/// The rule a group of rows is of. Its ID ends in the rule's.
pub(super) fn rule_of(open: &Open, detail: &SyncDeviceDetail, group: &str) -> Option<String> {
    let rule = detail
        .rules
        .iter()
        .find(|rule| group.ends_with(&rule.spec.rule_id.to_string()))?;
    let name = open.names.get(&rule.spec.rule_id).map(String::as_str);
    Some(words::rule(&rule.spec, name))
}

/// Anything the device said of itself that is worth knowing.
pub(super) fn notes(detail: &SyncDeviceDetail) -> Vec<String> {
    let mut lines: Vec<String> = detail
        .probe
        .iter()
        .flat_map(|probe| &probe.notes)
        .copied()
        .map(words::note)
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
    lines
}

/// What a row takes, or gives back. Zero-byte in-place retags show no size.
pub(super) fn bytes(bytes: u64, kind: Option<SyncDeviceActionKind>) -> Option<String> {
    if kind == Some(SyncDeviceActionKind::Retag) && bytes == 0 {
        return None;
    }
    if kind == Some(SyncDeviceActionKind::Remove) {
        Some(format!("−{}", words::size(bytes)))
    } else {
        Some(words::size(bytes))
    }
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
    rows::under()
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
