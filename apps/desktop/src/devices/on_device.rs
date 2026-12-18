//! On device, of a device's page: the music Ritornel wrote that is on it,
//! with what the next sync would still do to each row, and in its place the
//! files that are not Ritornel's.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement, Styled,
    div, px,
};
use ritornel_contract::{
    DeviceDetail, DeviceMusicGroupRow, DeviceMusicRow, DeviceMusicTrackRow, DevicePendingChange,
};

use super::changes::{group_button, group_noun, group_sub, group_title};
use super::model::{Devices, Music, Open};
use super::rows::{self, Row};
use super::{DevicesPage, words};
use crate::icons::icon;
use crate::settings::words::{Clock, when};
use crate::theme;

impl DevicesPage {
    pub(super) fn on_device_view(
        &mut self,
        open: &Open,
        detail: &DeviceDetail,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> Div {
        let other = open.other_files;
        let files = open
            .unmanaged
            .as_ref()
            .and_then(|pages| pages.read.as_ref())
            .map(|(total, _)| *total);
        let show = |other: bool| {
            cx.listener(move |page: &mut Self, _: &ClickEvent, _, cx| {
                page.top = 0.;
                page.devices
                    .update(cx, |devices, cx| devices.list_other_files(other, cx));
            })
        };
        let grouped = !other
            && open
                .music
                .data
                .as_ref()
                .is_some_and(|music| music.total > 0);
        let groups = grouped
            .then(|| self.group_select("music-group", open.music.by, Devices::group_music, cx));
        let view = div().flex().flex_col().child(ritornel_ui::reveal_focus(
            rows::bar()
                .child(rows::chip(
                    "Music",
                    Some(detail.facts.tracks),
                    !other,
                    false,
                    show(false),
                ))
                .child(rows::chip("Other files", files, other, false, show(true)))
                .child(div().flex_1())
                .children(groups),
        ));
        if other {
            self.other_files(view, open, clock, cx)
        } else {
            self.music(view, open, detail, cx)
        }
    }

    /// The music on it, a row for each group or track.
    fn music(
        &mut self,
        mut view: Div,
        open: &Open,
        detail: &DeviceDetail,
        cx: &Context<Self>,
    ) -> Div {
        if let Some(problem) = &open.music.problem {
            view = view.child(div().mb(px(8.)).child(self.problem_notice(
                problem,
                "The music on it could not be listed.",
                Devices::read_music,
                cx,
            )));
        }
        let Some(music) = &open.music.data else {
            return view;
        };
        if music.rows.is_empty() {
            return view.child(rows::line("No music yet.").debug_selector(|| "no-music".into()));
        }
        let by = open.music.by;
        let mut list = div().flex().flex_col();
        for row in &music.rows {
            match row {
                DeviceMusicRow::Group(group) => {
                    let expanded = open.music.expanded.contains(&group.group_key);
                    list = list.child(self.music_group(open, detail, group, expanded, cx));
                    if expanded {
                        list = list.children(tracks(music, group));
                    }
                }
                DeviceMusicRow::Track(track) => {
                    let about = track
                        .pending
                        .as_ref()
                        .and_then(|pending| words::pending(pending, 1));
                    let sub: Vec<&str> = [track.artist.as_deref(), track.album.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect();
                    let row = Row::new(title(track))
                        .lead(self.thumbs.cover(track.image_id.map(Into::into)))
                        .sub((!sub.is_empty()).then(|| sub.join(" · ")))
                        .about(about.unwrap_or_default())
                        .size(words::size(track.bytes));
                    list = list.child(pending(row, track.pending.as_ref()).draw());
                }
            }
        }
        let left = music.total.saturating_sub(music.rows.len() as u64);
        view.child(list.when(left > 0, |list| {
            list.child(self.more_button(
                "more-music",
                left,
                group_noun(by),
                Devices::more_music,
                cx,
            ))
        }))
    }

    fn music_group(
        &mut self,
        open: &Open,
        detail: &DeviceDetail,
        group: &DeviceMusicGroupRow,
        expanded: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let by = open.music.by;
        let title = group_title(open, detail, by, &group.group_key, group.title.as_deref());
        let sub = group_sub(
            by,
            group.artist.as_deref(),
            group.tracks,
            group.album_tracks,
        );
        let about = group
            .pending
            .as_ref()
            .and_then(|pending| words::pending(pending, group.tracks));
        let id = group.group_key.clone();
        let label = title.clone();
        let row = Row::new(title)
            .lead(self.thumbs.of_group(by, group.image_id.map(Into::into)))
            .sub(Some(sub))
            .about(about.unwrap_or_default())
            .size(words::size(group.bytes));
        ritornel_ui::reveal_focus(
            group_button(
                pending(row, group.pending.as_ref()),
                format!("music-{id}"),
                label,
                expanded,
                cx.listener(move |page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.toggle_music_group(&id, cx));
                }),
            )
            .debug_selector(|| "music-group".into()),
        )
        .into_any_element()
    }

    /// The files on it that are not Ritornel's, which a sync leaves alone.
    fn other_files(&self, mut view: Div, open: &Open, clock: &Clock, cx: &Context<Self>) -> Div {
        let Some(pages) = &open.unmanaged else {
            return view;
        };
        if let Some(problem) = &pages.problem {
            view = view.child(div().mb(px(8.)).child(self.problem_notice(
                problem,
                "Those files could not be listed.",
                Devices::read_unmanaged,
                cx,
            )));
        }
        let Some((total, files)) = &pages.read else {
            return view;
        };
        if files.is_empty() {
            return view.child(
                rows::line("Nothing but what Ritornel wrote.")
                    .debug_selector(|| "no-other-files".into()),
            );
        }
        view = view.child(rows::line(
            "Not Ritornel’s. A sync leaves them where they are.",
        ));
        for file in files {
            let at = file.modified_at_ms.map(|at| when(at, clock));
            view = view.child(
                Row::new(file.path.clone())
                    .lead(icon("file", 18., theme::faint()))
                    .about(at.unwrap_or_default())
                    .size(words::size(file.bytes))
                    .draw()
                    .debug_selector(|| "unmanaged-file".into()),
            );
        }
        let left = total.saturating_sub(files.len() as u64);
        view.when(left > 0, |view| {
            view.child(self.more_button(
                "more-unmanaged",
                left,
                "file",
                Devices::more_unmanaged,
                cx,
            ))
        })
    }
}

/// A row with the pill of what a sync would still do to it.
fn pending(row: Row, pending: Option<&DevicePendingChange>) -> Row {
    match pending {
        Some(pending) => {
            let (pill, tone) = rows::kind_pill(pending.kind, pending.reason.as_ref());
            row.pill(pill, tone)
        }
        None => row,
    }
}

fn title(track: &DeviceMusicTrackRow) -> String {
    track.title.clone().unwrap_or_else(|| "Untitled".to_owned())
}

/// The tracks of an open group, each under its group's title.
fn tracks(music: &Music, group: &DeviceMusicGroupRow) -> Vec<Div> {
    let Some(tracks) = music.groups.get(&group.group_key) else {
        return Vec::new();
    };
    // Where they all wait for the same, the group has said it.
    let mixed = group
        .pending
        .as_ref()
        .is_some_and(|pending| pending.kind.is_none() || pending.tracks < group.tracks);
    let mut rows: Vec<Div> = tracks
        .rows
        .iter()
        .map(|track| {
            let row = Row::nested(title(track)).size(words::size(track.bytes));
            let row = if mixed {
                pending(row, track.pending.as_ref())
            } else {
                row
            };
            row.draw()
        })
        .collect();
    rows.extend(rows::more_tracks(tracks.total, tracks.rows.len()));
    rows
}
