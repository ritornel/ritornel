//! A Library song opens its album at the track. Only an explicit play action replaces the queue.
use super::*;
use crate::{button::icon_button, menu};
use ritornel_contract::PlaySource;

pub(super) const HEAD: f32 = 32.;
const PLAYS: f32 = 76.;
const TIME: f32 = 58.;
const BUTTON: f32 = 28.;
const GAP: f32 = 16.;

fn play(track: TrackId, cx: &mut gpui::App) {
    if let Some(player) = menu::player(cx) {
        player
            .update(cx, |player, cx| {
                player.play(
                    PlaySource::Tracks {
                        track_ids: vec![track],
                    },
                    None,
                    None,
                    false,
                    cx,
                )
            })
            .detach();
    }
}

fn actions(song: &TrackRow, at: gpui::Point<Pixels>, window: &mut Window, cx: &mut gpui::App) {
    let id = song.track_id;
    let entries = menu::song_menu(
        menu::Song {
            appearance: id.into(),
            title: song.title.clone(),
            release: song.release_id.map(Into::into),
            album_title: song.album_title.clone(),
            credit: song.artist_credit.clone(),
            art: None,
            context: None,
        },
        Box::new(move |_, cx| play(id, cx)),
    );
    menu::popup(format!("song:{id}"), entries, at, window, cx);
}

fn open(song: &TrackRow, at: gpui::Point<Pixels>, window: &mut Window, cx: &mut Context<Wall>) {
    if let Some(release) = song.release_id {
        cx.emit(OpenSong {
            row: menu::release_row(release.into(), song.album_title.clone(), None, None, None),
            track: song.track_id.into(),
        });
    } else {
        actions(song, at, window, cx);
    }
}

impl Wall {
    pub(super) fn song_selected(
        &mut self,
        menu: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selected) = self.selected.clone() else {
            return;
        };
        let Some(Row::Song(song)) = self.entry(selected.index) else {
            return;
        };
        if selected.epoch != self.epoch
            || selected.revision != self.revision
            || selected.subject != Subject::Song(song.track_id)
        {
            return;
        }
        self.keep_in_view(selected.index, self.viewport);
        let Some(row) = self.art_bounds(selected.index) else {
            return;
        };
        let at = point(row.origin.x + px(32.), row.origin.y + px(32.));
        if menu {
            actions(&song, at, window, cx)
        } else {
            open(&song, at, window, cx)
        }
    }

    pub(super) fn columns(&self, width: f32, cx: &Context<Self>) -> AnyElement {
        let column = |label: &'static str, key: SortKey| {
            let order = SONG_ORDERS.iter().find(|o| o.key == key).cloned();
            div()
                .id(label)
                .keyboard_button(format!("Sort by {label}"), theme::focus_ring())
                .hover(theme::hovered_ink)
                .when(self.order.key == key, |c| {
                    c.text_color(theme::ink()).font_weight(FontWeight::SEMIBOLD)
                })
                .on_click(cx.listener(move |wall, _, _, cx| {
                    if wall.is_stale() {
                        return;
                    }
                    if let Some(order) = order.clone() {
                        cx.emit(Choice::Order(order));
                    }
                }))
                .child(label)
        };
        div()
            .px(px(gutter(width)))
            .flex()
            .h(px(HEAD))
            .items_center()
            .gap(px(GAP))
            .text_size(px(12.))
            .text_color(theme::dim())
            .child(div().w(px(BUTTON)))
            .child(column("Song", SortKey::Title).flex_1())
            .child(column("Album", SortKey::Album).flex_1())
            .child(column("Plays", SortKey::Plays).w(px(PLAYS)).text_right())
            .child(div().w(px(TIME)).text_right().child("Time"))
            .child(div().w(px(BUTTON)))
            .into_any_element()
    }

    pub(super) fn song_row(
        &self,
        song: Arc<TrackRow>,
        index: usize,
        width: f32,
        y: f32,
        marked: Option<&(String, f32)>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let track = song.track_id;
        let strength = menu::strength(marked, &format!("song:{track}"));
        let current = self.player.read(cx).appearance() == Some(track.into());
        let selected = self
            .selected
            .as_ref()
            .is_some_and(|s| s.subject == Subject::Song(track));
        let title = song.title.clone().unwrap_or_else(|| "Untitled".into());
        let artist = song
            .artist_credit
            .as_ref()
            .map(|c| c.text.clone())
            .unwrap_or_else(|| "Unknown artist".into());
        let album = song.album_title.clone().unwrap_or_else(|| "—".into());
        let time = song
            .duration_ms
            .and_then(|n| u64::try_from(n).ok())
            .map(words::clock)
            .unwrap_or_else(|| "—".into());
        let plays = if song.play_count > 0 {
            words::thousands(song.play_count)
        } else {
            "—".into()
        };
        let context = song.clone();
        let more = song.clone();
        let hit = song.clone();
        let live = self.open && !self.is_stale();
        let row = div()
            .id(("song", index))
            .debug_selector(move || format!("song-{index}"))
            .absolute()
            .left(px(self.gutter))
            .top(px(y))
            .w(px(width))
            .h(px(self.style.row_height()))
            .flex()
            .gap(px(GAP))
            .items_center()
            .text_size(px(theme::text::ROW_TITLE))
            .text_color(theme::ink())
            .rounded(px(7.))
            .hover(theme::hovered)
            .when(current, |r| r.bg(theme::fill()))
            .when(selected, |r| {
                r.bg(theme::fill2()).child(
                    div()
                        .absolute()
                        .inset_0()
                        .border_2()
                        .rounded(px(7.))
                        .border_color(theme::focus_ring()),
                )
            })
            .when(strength > 0., |row| row.bg(menu::fill(strength)))
            .when(live, |row| {
                row.on_mouse_down(MouseButton::Right, move |event, window, cx| {
                    actions(&context, event.position, window, cx)
                })
                .on_drag(
                    crate::carry::Carried::Songs {
                        ids: vec![track.into()],
                        name: title.clone(),
                        context: None,
                        art: None,
                    },
                    crate::carry::lift,
                )
            })
            .child(
                icon_button(("song-play", index), "play", format!("Play {title}"))
                    .disabled(!live)
                    .on_click(move |_, _, cx| play(track, cx)),
            )
            .child(
                div()
                    .id(("song-name", index))
                    .flex_1()
                    .min_w_0()
                    .when(live, |b| {
                        b.keyboard_button(format!("Open {title} by {artist}"), theme::focus_ring())
                    })
                    .child(
                        div()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(title),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .text_color(theme::dim())
                            .child(artist),
                    )
                    .on_click(
                        cx.listener(move |wall, event: &gpui::ClickEvent, window, cx| {
                            if wall.is_stale() {
                                return;
                            }
                            open(&hit, event.position(), window, cx)
                        }),
                    ),
            )
            .child(
                div()
                    .id(("song-album", index))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme::dim())
                    .when(live && song.release_id.is_some(), |cell| {
                        cell.hover(theme::hovered_ink)
                            .cursor_pointer()
                            .on_click(cx.listener(
                                move |_, event: &gpui::ClickEvent, window, cx| {
                                    open(&song, event.position(), window, cx)
                                },
                            ))
                    })
                    .child(album),
            )
            .child(
                div()
                    .w(px(PLAYS))
                    .text_right()
                    .font_features(crate::bar::tabular())
                    .child(plays),
            )
            .child(
                div()
                    .w(px(TIME))
                    .text_right()
                    .font_features(crate::bar::tabular())
                    .text_color(theme::dim())
                    .child(time),
            )
            .child(
                icon_button(("song-more", index), "dots", "Song actions")
                    .disabled(!live)
                    .on_click(move |event, window, cx| {
                        actions(&more, event.position(), window, cx)
                    }),
            );
        row.into_any_element()
    }
}

pub(super) fn unread(index: usize, width: f32, style: Style) -> AnyElement {
    div()
        .w(px(width))
        .h(px(style.row_height()))
        .flex()
        .items_center()
        .gap(px(12.))
        .child(div().size(px(28.)).rounded(px(6.)).bg(theme::fill()))
        .child(
            div()
                .w(px(110. + (index % 5) as f32 * 22.))
                .h(px(10.))
                .rounded(px(5.))
                .bg(theme::fill()),
        )
        .into_any_element()
}
