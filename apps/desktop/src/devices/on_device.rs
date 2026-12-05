//! On device, of a device's page: the music Ritornel wrote that is on it,
//! with what the next sync would still do to each row, and in its place the
//! files that are not Ritornel's.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};
use ritornel_contract::{
    SyncDeviceDetail, SyncDeviceGroupBy, SyncDeviceMusicGroupRow, SyncDeviceMusicRow,
    SyncDeviceMusicTrackRow, SyncDevicePendingChange,
};
use ritornel_ui::InteractiveExt as _;

use super::changes::{GROUPS, group_noun, group_pop_up, no_group, rule_of, tracks_of};
use super::model::{Music, Open};
use super::rows::{self, Row};
use super::{DevicesPage, choice, label, more, words};
use crate::icons::icon;
use crate::settings::words::{Clock, when};
use crate::theme;

impl DevicesPage {
    pub(super) fn on_device_view(
        &mut self,
        open: &Open,
        detail: &SyncDeviceDetail,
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
        let by = open.music.by;
        let grouped = !other
            && open
                .music
                .read
                .as_ref()
                .is_some_and(|music| music.total > 0);
        let groups = grouped.then(|| {
            group_pop_up(
                "music-group",
                by,
                cx.listener(move |page, event: &ClickEvent, window, cx| {
                    let entries = GROUPS
                        .map(|one| {
                            let devices = page.devices.clone();
                            choice(words::group_by(one), one == by, move |_, cx| {
                                devices.update(cx, |devices, cx| devices.group_music(one, cx));
                            })
                        })
                        .into();
                    crate::menu::popup(
                        "music-group".to_owned(),
                        entries,
                        event.position(),
                        window,
                        cx,
                    );
                }),
            )
        });
        let view = div().flex().flex_col().child(
            rows::bar()
                .child(rows::chip("Music", Some(detail.facts.tracks), !other).on_click(show(false)))
                .child(rows::chip("Other files", files, other).on_click(show(true)))
                .child(div().flex_1())
                .children(groups),
        );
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
        detail: &SyncDeviceDetail,
        cx: &Context<Self>,
    ) -> Div {
        if let Some(problem) = &open.music.problem {
            view = view.child(div().mb(px(8.)).child(problem.notice(
                "The music on it could not be listed.",
                cx.listener(|page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.read_music(cx));
                }),
            )));
        }
        let Some(music) = &open.music.read else {
            return view;
        };
        if music.rows.is_empty() {
            return view.child(rows::line("No music yet.").debug_selector(|| "no-music".into()));
        }
        let by = open.music.by;
        let mut list = div().flex().flex_col();
        for row in &music.rows {
            match row {
                SyncDeviceMusicRow::Group(group) => {
                    let expanded = open.music.expanded.contains(&group.group_id);
                    list = list.child(self.music_group(open, detail, group, expanded, cx));
                    if expanded {
                        list = list.children(tracks(music, group));
                    }
                }
                SyncDeviceMusicRow::Track(track) => {
                    let about = track
                        .pending
                        .as_ref()
                        .and_then(|pending| words::pending(pending, 1));
                    let sub: Vec<&str> = [track.artist.as_deref(), track.album.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect();
                    let row = Row::new(title(track))
                        .lead(self.thumbs.cover(track.art_id))
                        .sub((!sub.is_empty()).then(|| sub.join(" · ")))
                        .about(about.unwrap_or_default())
                        .size(words::size(track.bytes));
                    list = list.child(pending(row, track.pending.as_ref()).draw());
                }
            }
        }
        let left = music.total.saturating_sub(music.rows.len() as u64);
        view.child(list.when(left > 0, |list| {
            list.child(div().pt(px(8.)).flex().child(
                more("more-music", left, group_noun(by)).on_click(cx.listener(|page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.more_music(cx));
                })),
            ))
        }))
    }

    fn music_group(
        &mut self,
        open: &Open,
        detail: &SyncDeviceDetail,
        group: &SyncDeviceMusicGroupRow,
        expanded: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let by = open.music.by;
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
        let about = group
            .pending
            .as_ref()
            .and_then(|pending| words::pending(pending, group.tracks));
        let id = group.group_id.clone();
        let label = title.clone();
        let row = Row::new(title)
            .lead(self.thumbs.of_group(by, group.art_id))
            .sub(Some(sub))
            .about(about.unwrap_or_default())
            .size(words::size(group.bytes))
            .chevron(expanded);
        pending(row, group.pending.as_ref())
            .draw()
            .debug_selector(|| "music-group".into())
            .id(SharedString::from(format!("music-{id}")))
            .keyboard_disclosure(label, expanded, theme::focus_ring())
            .hover(theme::hovered)
            .on_click(cx.listener(move |page, _, _, cx| {
                page.devices
                    .update(cx, |devices, cx| devices.toggle_music_group(&id, cx));
            }))
            .into_any_element()
    }

    /// The files on it that are not Ritornel's, which a sync leaves alone.
    fn other_files(&self, mut view: Div, open: &Open, clock: &Clock, cx: &Context<Self>) -> Div {
        let Some(pages) = &open.unmanaged else {
            return view;
        };
        if let Some(problem) = &pages.problem {
            view = view.child(div().mb(px(8.)).child(problem.notice(
                "Those files could not be listed.",
                cx.listener(|page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.read_unmanaged(cx));
                }),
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
            let at = file.modified_ms.map(|at| when(at, clock));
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
            view.child(div().pt(px(8.)).flex().child(
                more("more-unmanaged", left, "file").on_click(cx.listener(|page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.more_unmanaged(cx));
                })),
            ))
        })
    }
}

/// A row with the pill of what a sync would still do to it.
fn pending(row: Row, pending: Option<&SyncDevicePendingChange>) -> Row {
    match pending {
        Some(pending) => {
            let (pill, tone) = rows::kind_pill(pending.kind, pending.reason);
            row.pill(pill, tone)
        }
        None => row,
    }
}

fn title(track: &SyncDeviceMusicTrackRow) -> String {
    track.title.clone().unwrap_or_else(|| "Untitled".to_owned())
}

/// The tracks of an open group, each under its group's title.
fn tracks(music: &Music, group: &SyncDeviceMusicGroupRow) -> Vec<Div> {
    let Some(tracks) = music.groups.get(&group.group_id) else {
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
    let shown = tracks.rows.len() as u64;
    if tracks.total > shown {
        rows.push(rows::under().child(label(format!(
            "And {}. List by track to see them all.",
            crate::words::plural(tracks.total - shown, "more track")
        ))));
    }
    rows
}
