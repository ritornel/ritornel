//! A list of songs: an album's tracks, in disc and track order under a
//! disc's heading when there is more than one, or an artist's songs on no
//! record, in as many columns as fit. A song by someone other than the
//! record's artist says whose it is.
//!
//! A double-click plays from that row, and the rest of the list follows.
//! The + plays the song next, and a row can be carried to Up next. The song playing is marked where its number
//! was. Stars show on a song that has some, and on any while the pointer is
//! on its row.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    Context, Div, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task,
    Window, div, prelude::FluentBuilder, px,
};
use ritornel_contract::{Id, PlayContext, PlaySource, QueuePlace, TrackRow};
use ritornel_ui::{InteractiveExt as _, focus_ring, rows_in_sight};

use crate::button::{IconShape, IconVariant, icon_button};
use crate::icons::icon;
use crate::player::{Player, stars_of};
use crate::theme;
use crate::words;

const ROW: f32 = 40.;
/// Between the columns of a list in several.
const COLUMN_GAP: f32 = 56.;

/// The number that the list has before a song, if it has one.
pub(crate) fn number(song: &TrackRow) -> Option<i64> {
    song.release_id.and(song.track)
}

/// The disc that the list has a song under, when there is more than one.
pub(crate) fn disc(song: &TrackRow) -> i64 {
    song.disc.unwrap_or(1)
}

pub(crate) struct Tracks {
    player: Entity<Player>,
    songs: Vec<TrackRow>,
    revision: u64,
    /// The record's own credit: a song credited otherwise names its artist.
    credit: Option<String>,
    /// Why the songs are played from here: the album, or the artist.
    context: Option<PlayContext>,
    /// How wide the list is, and in how many columns.
    pub width: f32,
    pub columns: usize,
    /// The star the pointer is on, and the song it is of.
    star: Option<(Id, u32)>,
    /// The song whose row has the keys, or had them last.
    keys: Option<Id>,
    /// The songs just queued with their +, for a moment.
    added: HashMap<Id, Task<()>>,
    /// The song search found, marked as a row chosen is, and where it was
    /// last drawn, for the page to bring it into view.
    pub mark: Option<Id>,
    pub marked: Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// The song whose menu is open, or closing, and how strongly it shows.
    menued: Option<(String, f32)>,
    /// The record's cover, for a song carried to Up next to show: an
    /// album's songs have it, an artist's have none.
    pub art: Option<std::sync::Arc<gpui::RenderImage>>,
    /// The discs that have a title of their own, by number.
    pub disc_titles: HashMap<i64, String>,
    _player: Subscription,
}

impl Tracks {
    pub(crate) fn new(player: Entity<Player>, cx: &mut Context<Self>) -> Self {
        // The song playing, and stars set anywhere, show here at once.
        let followed = cx.observe(&player, |_, _, cx| cx.notify());
        Self {
            player,
            songs: Vec::new(),
            revision: 0,
            credit: None,
            context: None,
            width: 0.,
            columns: 1,
            star: None,
            keys: None,
            added: HashMap::new(),
            mark: None,
            marked: Rc::default(),
            menued: None,
            art: None,
            disc_titles: HashMap::new(),
            _player: followed,
        }
    }

    /// The songs listed, the credit they are shown against, and why they play.
    pub(crate) fn set(
        &mut self,
        songs: Vec<TrackRow>,
        revision: u64,
        credit: Option<String>,
        context: PlayContext,
        cx: &mut Context<Self>,
    ) {
        self.songs = songs;
        self.revision = revision;
        self.credit = credit;
        self.context = Some(context);
        cx.notify();
    }

    /// Drops all shown tracks and transient row state (for example when the
    /// owning album or artist no longer exists).
    pub(crate) fn clear(&mut self, cx: &mut Context<Self>) {
        self.songs.clear();
        self.credit = None;
        self.context = None;
        self.star = None;
        self.added.clear();
        self.mark = None;
        self.art = None;
        cx.notify();
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.songs.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Every song in the order shown: what a double-click plays.
    fn ids(&self) -> Vec<Id> {
        self.songs.iter().map(|song| song.track_id.into()).collect()
    }

    /// Plays from the song at `at`, and the rest of the list follows.
    pub(crate) fn play_from(&mut self, at: usize, cx: &mut Context<Self>) {
        let ids = self.ids();
        let context = self.context;
        self.player.update(cx, |player, cx| {
            player
                .play(
                    PlaySource::Tracks {
                        track_ids: ids.into_iter().map(Into::into).collect::<Vec<_>>(),
                    },
                    u32::try_from(at).ok(),
                    context,
                    false,
                    cx,
                )
                .detach();
        });
    }

    /// The + of a song: it plays next, and says so for a moment.
    pub(crate) fn play_next(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(song) = self.songs.get(at) else {
            return;
        };
        let id = song.track_id;
        let name = format!("“{}”", song.title.as_deref().unwrap_or("Untitled"));
        let context = self.context;
        let added = self.player.update(cx, |player, cx| {
            player.add(
                PlaySource::Tracks {
                    track_ids: vec![id],
                },
                QueuePlace::Next,
                name,
                context,
                cx,
            )
        });
        let shown = cx.spawn(async move |this, cx| {
            let done = added.await;
            if done {
                this.update(cx, |_, cx| cx.notify()).ok();
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(1100))
                    .await;
            }
            this.update(cx, |list, cx| {
                list.added.remove(&Id::from(id));
                cx.notify();
            })
            .ok();
        });
        self.added.insert(id.into(), shown);
    }

    /// Plays from the song matching `appearance`, ignoring stale closures after refresh.
    pub(crate) fn play_appearance(&mut self, appearance: Id, cx: &mut Context<Self>) {
        if let Some(at) = self
            .songs
            .iter()
            .position(|s| s.track_id == appearance.into())
        {
            self.play_from(at, cx);
        }
    }

    /// Scripted click on star `star` of the song at `at`.
    #[cfg(feature = "dev-tools")]
    pub(crate) fn rate(&mut self, at: usize, star: u32, cx: &mut Context<Self>) {
        if let Some(appearance) = self.songs.get(at).map(|s| s.track_id) {
            self.rate_song(appearance.into(), crate::marks::StarAction::Click(star), cx);
        }
    }

    /// Applies a star click or keyboard/AccessKit adjustment to the song
    /// matching `appearance`, ignoring stale closures if the list refreshed.
    pub(crate) fn rate_song(
        &mut self,
        appearance: Id,
        action: crate::marks::StarAction,
        cx: &mut Context<Self>,
    ) {
        let Some(song) = self.songs.iter().find(|s| s.track_id == appearance.into()) else {
            return;
        };
        let (recording, said, loved) = (song.recording_id, song.rating, song.loved);
        self.player.update(cx, |player, cx| {
            player.star(
                recording.into(),
                said,
                Some(self.revision),
                loved,
                action,
                cx,
            );
        });
    }

    /// A song's menu, at `at` in the window.
    pub(crate) fn menu(
        &mut self,
        index: usize,
        at: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(song) = self.songs.get(index) else {
            return;
        };
        let list = cx.entity().downgrade();
        let appearance = song.track_id.into();
        let entries = crate::menu::song_menu(
            crate::menu::Song {
                appearance,
                title: song.title.clone(),
                release: song.release_id.map(Into::into),
                album_title: song.album_title.clone(),
                credit: song.artist_credit.clone(),
                art: None,
                context: self.context,
            },
            Box::new(move |_, cx| {
                let _ = list.update(cx, |list, cx| list.play_appearance(appearance, cx));
            }),
        );
        let key = format!("song:{}", song.track_id);
        crate::menu::popup(key, entries, at, window, cx);
    }

    /// One song's row.
    fn row(&self, at: usize, song: &TrackRow, cx: &mut Context<Self>) -> Div {
        let by = song
            .artist_credit
            .as_ref()
            .map(|credit| credit.text.clone())
            .filter(|text| self.credit.as_ref().is_some_and(|credit| credit != text));
        let number = number(song).map_or_else(|| "·".to_owned(), |number| number.to_string());
        let player = self.player.read(cx);
        let current = player.appearance() == Some(song.track_id.into());
        let can_rate = player.can_rate();
        let stars = stars_of(
            player.own(song.recording_id.into(), song.rating, Some(self.revision)),
            song.loved,
        );
        let added = self.added.contains_key(&Id::from(song.track_id));
        let group: SharedString = format!("track-{at}").into();
        // The song playing is marked where its number was; on the pointer,
        // Play takes the number's place, its target running from the row's
        // edge to the title, the whole height.
        let number_cell = if current {
            div()
                .w(px(26.))
                .h_full()
                .flex()
                .items_center()
                .justify_end()
                .child(player.equalizer(cx).draw(theme::acc()))
        } else {
            div()
                .relative()
                .w(px(26.))
                .h_full()
                .flex()
                .items_center()
                .justify_end()
                .child(
                    div()
                        .text_color(theme::faint())
                        .font_features(crate::bar::tabular())
                        .group_hover(group.clone(), |style| style.invisible())
                        .child(number),
                )
                .child(
                    div()
                        .id(("play", at))
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right(px(-9.))
                        .w(px(49.))
                        .pr(px(9.))
                        .flex()
                        .items_center()
                        .justify_end()
                        .invisible()
                        .group_hover(group.clone(), |style| style.visible())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |list, _, _, cx| {
                                cx.stop_propagation();
                                list.play_from(at, cx);
                            }),
                        )
                        .child(icon("play", 13., theme::ink())),
                )
        };
        let appearance = song.track_id;
        let stars_cell =
            div()
                .w(px(80.))
                .h_full()
                .flex()
                .items_center()
                .when(stars > 0 || can_rate, |cell| {
                    let star_row = crate::marks::stars(
                        format!("track-{appearance}").into(),
                        stars,
                        self.star
                            .filter(|(song, _)| *song == appearance.into())
                            .map(|(_, star)| star),
                        can_rate,
                        13.,
                        cx,
                        move |list: &mut Self, star, over, _| {
                            if over {
                                list.star = Some((appearance.into(), star));
                            } else if list.star == Some((appearance.into(), star)) {
                                list.star = None;
                            }
                        },
                        move |list: &mut Self, action, cx| {
                            list.rate_song(appearance.into(), action, cx)
                        },
                    );
                    cell.child(if stars > 0 {
                        star_row
                    } else {
                        star_row
                            .opacity(0.)
                            .group_hover(group.clone(), |style| style.opacity(1.))
                            .focus_visible(|s| focus_ring(theme::focus_ring(), s).opacity(1.))
                    })
                });
        // The + takes the place of the song's time while the pointer is on
        // the row, and says it worked for a moment.
        let mut plus = icon_button(
            ("next", at),
            if added { "check" } else { "plus" },
            "Play next",
        )
        .variant(if added {
            IconVariant::Ghost
        } else {
            IconVariant::Subtle
        })
        .square(26.)
        .icon_size(11.)
        .shape(IconShape::Circle)
        .on_click(cx.listener(move |list, _, _, cx| list.play_next(at, cx)));
        if added {
            plus = plus.icon_color(theme::acc()).hover_none();
        } else {
            plus = plus.hover_bg(theme::fill2());
        }
        let plus = plus
            .into_div()
            .absolute()
            .top(px(9.))
            .right(px(-4.))
            .when(!added, |plus| {
                let plus_bg = if current { theme::fill() } else { theme::bg() };
                plus.opacity(0.)
                    .group_hover(group.clone(), |style| style.opacity(1.))
                    .focus_visible(move |s| {
                        focus_ring(theme::focus_ring(), s).opacity(1.).bg(plus_bg)
                    })
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let time = div()
            .text_color(theme::dim())
            .font_features(crate::bar::tabular())
            .when(added, |time| time.invisible())
            .group_hover(group.clone(), |style| style.invisible())
            .child(
                song.duration_ms
                    .map(|ms| words::clock(ms.max(0) as u64))
                    .unwrap_or_default(),
            );
        let title = song.title.clone().unwrap_or_else(|| "Untitled".to_owned());
        let activate_list = cx.entity().downgrade();
        let mut row = div()
            .id(SharedString::from(format!("track-row-{appearance}")))
            .debug_selector(|| format!("track-{at}"))
            .keyboard_button(title.clone(), theme::focus_ring())
            .focus_visible(|s| {
                focus_ring(theme::focus_ring(), s)
                    .rounded(px(theme::radius::ROW))
                    .border_color(gpui::transparent_white())
            })
            .keyboard_activate(move |_, cx| {
                let _ = activate_list
                    .update(cx, |list, cx| list.play_appearance(appearance.into(), cx));
            })
            .px(px(14.))
            .flex()
            .items_center()
            .gap(px(18.))
            .group(group)
            .h(px(ROW))
            .flex_none()
            .text_size(px(theme::text::ROW_TITLE))
            .font_weight(theme::text::WEIGHT_MEDIUM)
            .border_b_1()
            .border_color(theme::mix(
                theme::line(),
                gpui::Rgba::from(gpui::transparent_white()),
                0.3,
            ))
            .hover(|style| {
                theme::hovered(style)
                    .rounded(px(theme::radius::ROW))
                    .border_color(gpui::transparent_white())
            })
            // A double-click plays from this row, and the rest of the list follows.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |list, event: &MouseDownEvent, _, cx| {
                    if event.click_count == 2 {
                        list.play_from(at, cx);
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |list, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    list.menu(at, event.position, window, cx);
                }),
            );
        if current {
            row = row
                .bg(theme::fill())
                .rounded(px(theme::radius::ROW))
                .border_color(gpui::transparent_white());
        }
        // The row can be carried to Up next.
        row = row.on_drag(
            crate::carry::Carried::Songs {
                ids: vec![song.track_id.into()],
                name: song.title.clone().unwrap_or_else(|| "Untitled".to_owned()),
                context: self.context,
                art: self.art.clone(),
            },
            crate::carry::lift,
        );
        let key = format!("song:{}", song.track_id);
        if let Some((_, shown)) = self.menued.as_ref().filter(|(menued, _)| *menued == key) {
            row = row
                .bg(crate::menu::fill(*shown))
                .rounded(px(theme::radius::ROW))
                .border_color(gpui::transparent_white());
        }
        if self.mark == Some(song.track_id.into()) {
            let marked = Rc::clone(&self.marked);
            row = row
                .relative()
                .bg(theme::fill2())
                .rounded(px(theme::radius::ROW))
                .border_color(gpui::transparent_white())
                .child(
                    gpui::canvas(
                        move |bounds, _, _| marked.set(Some(bounds)),
                        |_, (), _, _| {},
                    )
                    .absolute()
                    .size_full(),
                );
        }
        let row = row
            .child(number_cell)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme::ink())
                    .when(current, |title| title.font_weight(theme::text::WEIGHT_DEMI))
                    // A song credited otherwise runs on in the same line,
                    // its credit dim, the whole cut short as one.
                    .child(match by {
                        None => gpui::StyledText::new(title),
                        Some(by) => {
                            let from = title.len();
                            let text = format!("{title} · {by}");
                            let to = text.len();
                            gpui::StyledText::new(text).with_highlights([(
                                from..to,
                                gpui::HighlightStyle {
                                    color: Some(theme::dim().into()),
                                    font_weight: Some(FontWeight::NORMAL),
                                    ..Default::default()
                                },
                            )])
                        }
                    }),
            )
            .child(stars_cell)
            .child(div().w(px(52.)))
            .child(
                div()
                    .relative()
                    .w(px(44.))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_end()
                    .child(time)
                    .child(plus),
            );
        div().child(ritornel_ui::reveal_focus(row))
    }

    /// Where `song` is among the songs in `order`.
    fn place(&self, order: &[usize], song: Option<Id>) -> Option<usize> {
        let is = |at: &usize| self.songs.get(*at).map(|song| song.track_id.into()) == song;
        song.and_then(|_| order.iter().position(is))
    }

    /// The rows `part` of the songs in `order`, built as they come into sight.
    /// The places of the song with the keys and of the one search found are
    /// worked out for each render, as songs come and go above them.
    fn rows(
        &self,
        order: &Rc<[usize]>,
        (keys, found): (Option<usize>, Option<usize>),
        part: Range<usize>,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let (count, tall) = (order.len(), window.pixel_snap(px(ROW)));
        let (tracks, order, here) = (cx.entity(), Rc::clone(order), part.clone());
        let build = {
            let (tracks, order) = (tracks.clone(), Rc::clone(&order));
            move |rows: &[usize], _: &mut Window, cx: &mut gpui::App| {
                tracks.update(cx, |list, cx| {
                    // A row that goes is not told that the pointer has left its stars.
                    let star = list.place(&order, list.star.map(|(song, _)| song));
                    if star.is_none_or(|row| here.contains(&row) && !rows.contains(&row)) {
                        list.star = None;
                    }
                    let songs = rows.iter().filter_map(|row| order.get(*row).copied());
                    let row = |at: usize| Some(list.row(at, list.songs.get(at)?, cx).w_full());
                    let rows = songs.filter_map(row);
                    rows.map(IntoElement::into_any_element).collect()
                })
            }
        };
        let keys_in = move |row: usize, cx: &mut gpui::App| {
            tracks.update(cx, |list, _| {
                let song = order.get(row).and_then(|at| list.songs.get(*at));
                list.keys = song.map(|song| song.track_id.into());
            });
        };
        rows_in_sight(part, count, tall, keys, found, build, keys_in)
    }
}

impl Render for Tracks {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.menued = crate::menu::marked(window, cx).filter(|(key, _)| key.starts_with("song:"));
        let mut list = div()
            .id("tracks")
            .role(gpui::Role::List)
            .aria_label("Tracks")
            .w(px(self.width))
            .flex()
            .flex_col();
        let songs = &self.songs;
        if self.columns > 1 {
            // In several columns, running down each in turn.
            let rows = songs.len().div_ceil(self.columns);
            let mut columns = div().flex().items_start().gap(px(COLUMN_GAP));
            let order: Rc<[usize]> = (0..songs.len()).collect();
            let kept = (self.place(&order, self.keys), self.place(&order, self.mark));
            for column in 0..self.columns {
                let part = column * rows..((column + 1) * rows).min(songs.len());
                let each = div().flex_1().min_w_0().flex().flex_col();
                columns = columns.child(each.child(self.rows(&order, kept, part, window, cx)));
            }
            list = list.child(columns);
        } else {
            // The discs in the order they come, and the places of their songs.
            let mut discs: Vec<(i64, Vec<usize>)> = Vec::new();
            for (at, song) in songs.iter().enumerate() {
                let disc = disc(song);
                match discs.iter_mut().find(|(known, _)| *known == disc) {
                    Some((_, songs)) => songs.push(at),
                    None => discs.push((disc, vec![at])),
                }
            }
            let several = discs.len() > 1;
            let order: Rc<[usize]> = discs.iter().flat_map(|(_, songs)| songs).copied().collect();
            let kept = (self.place(&order, self.keys), self.place(&order, self.mark));
            let mut from = 0;
            for (index, (disc, songs)) in discs.iter().enumerate() {
                if several {
                    let title = self.disc_titles.get(disc).map(String::as_str);
                    let heading = crate::words::disc_heading(*disc, title);
                    list = list.child(
                        div()
                            .mt(px(if index == 0 { 14. } else { 30. }))
                            .mb(px(8.))
                            .pl(px(14.))
                            .child(crate::record::heading_sized(heading, 15.)),
                    );
                }
                let part = from..from + songs.len();
                from = part.end;
                list = list.child(self.rows(&order, kept, part, window, cx));
            }
        }
        list
    }
}

#[cfg(test)]
mod tests {
    use ritornel_contract::{RecordingId, TrackId};
    use std::sync::Arc;

    use gpui::{
        AppContext, Context, Entity, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
        KeyUpEvent, Keystroke, ParentElement, PlatformInput, Render, Styled, VisualContext, Window,
        div, px, size,
    };
    use ritornel_contract::{ContextKind, Id, PlayContext};
    use tokio::sync::mpsc;

    use super::Tracks;
    use crate::link::LinkEvent;
    use crate::net::Net;
    use crate::notices::Notices;
    use crate::player::Player;

    #[gpui::test]
    fn enter_on_row_child_buttons_does_not_play_row(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let _runtime = crate::net::rt().enter();
        let (send, mut calls) = mpsc::channel::<String>(8);
        let (_answers, receive) = mpsc::channel::<String>(8);
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let net = Arc::new(Net::satellite(client, true));
        let link = cx.update(crate::link::unlinked);
        let notices = AppContext::new(cx, |_| Notices::default());
        let player = AppContext::new(cx, |cx| Player::new(&link, notices, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Restated(net)));

        let song = Id::from_bytes([7; 16]);
        let row = serde_json::from_value(serde_json::json!({
            "trackId": TrackId::from(song), "recordingId": RecordingId::from(song), "title": "Song",
            "playCount": 0, "copies": [], "loved": false
        }))
        .unwrap_or_else(|e| unreachable!("row parses: {e}"));
        let tracks = AppContext::new(cx, |cx| Tracks::new(player, cx));
        tracks.update(cx, |t, cx| {
            t.width = 500.;
            let ctx = PlayContext::of(ContextKind::Album, None);
            t.set(vec![row], 1, None, ctx, cx);
        });

        struct Host {
            focus: FocusHandle,
            tracks: Entity<Tracks>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("tracks-host")
                    .track_focus(&self.focus)
                    .size_full()
                    .on_key_down(|event: &KeyDownEvent, window, cx| {
                        if ritornel_ui::handle_tab_navigation(event, None, window, cx) {
                            cx.stop_propagation();
                        }
                    })
                    .child(self.tracks.clone())
            }
        }
        let tracks_ref = tracks.clone();
        let (_host, cx) = cx.add_window_view(|window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            Host { focus, tracks }
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(600.), px(200.)));
        assert!(cx.refresh().is_ok());

        let press = |cx: &mut gpui::VisualTestContext, spec: &'static str| {
            let keystroke =
                Keystroke::parse(spec).unwrap_or_else(|e| unreachable!("bad key {spec}: {e}"));
            cx.update(|window, cx| {
                let _ = window.dispatch_event(
                    PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: keystroke.clone(),
                        is_held: false,
                        prefer_character_input: false,
                    }),
                    cx,
                );
                let _ = window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
            });
            assert!(cx.refresh().is_ok());
            cx.run_until_parked();
        };

        let recv_rpc = |calls: &mut mpsc::Receiver<String>| {
            crate::net::rt()
                .block_on(tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    calls.recv(),
                ))
                .unwrap_or_else(|_| unreachable!("timed out waiting for RPC"))
                .unwrap_or_else(|| unreachable!("RPC channel closed"))
        };

        // Tab #1: track row, #2: Rating slider, #3: Play next button.
        press(cx, "tab");
        press(cx, "tab");
        // Enter/Space on Rating slider must not start playing the row.
        press(cx, "space");
        assert!(
            calls.try_recv().is_err(),
            "Space on stars must not play row"
        );

        // Tab #3: Play next button — Enter queues next and must NOT replace queue.
        press(cx, "tab");
        press(cx, "enter");
        let first = recv_rpc(&mut calls);
        assert!(
            first.contains("queue.edit") && first.contains(r#""type":"add""#),
            "got {first}"
        );
        assert!(
            calls.try_recv().is_err(),
            "Enter on Play next must not also trigger row playback"
        );

        // Shift+Tab twice back to track row — Enter starts playback.
        press(cx, "shift-tab");
        press(cx, "shift-tab");
        press(cx, "enter");
        let play_rpc = recv_rpc(&mut calls);
        assert!(play_rpc.contains("playback.play"), "got {play_rpc}");

        // Stale rating after track refresh replacing Song A with Song B at index 0
        // must NOT write Song B's rating.
        let song_b = Id::from_bytes([8; 16]);
        let row_b = serde_json::from_value(serde_json::json!({
            "trackId": TrackId::from(song_b), "recordingId": RecordingId::from(song_b),
            "title": "Song B",
            "playCount": 0, "copies": [], "loved": false
        }))
        .unwrap_or_else(|e| unreachable!("row B parses: {e}"));
        tracks_ref.update(cx, |t, cx| {
            let ctx = PlayContext::of(ContextKind::Album, None);
            t.set(vec![row_b], 2, None, ctx, cx);
            t.rate_song(
                song,
                crate::marks::StarAction::Adjust(ritornel_ui::SliderChange::Step(1.)),
                cx,
            );
        });
        cx.run_until_parked();
        assert!(
            calls.try_recv().is_err(),
            "stale appearance rating must not write to replacement song at index 0"
        );
    }

    #[gpui::test]
    fn read_only_session_disables_track_star_rating(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let _runtime = crate::net::rt().enter();
        let (send, mut calls) = mpsc::channel::<String>(8);
        let (_answers, receive) = mpsc::channel::<String>(8);
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let mut net = Net::satellite(client, true);
        net.changes_library = false;
        let link = cx.update(crate::link::unlinked);
        let notices = AppContext::new(cx, |_| Notices::default());
        let player = AppContext::new(cx, |cx| Player::new(&link, notices, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Restated(Arc::new(net))));

        let song = Id::from_bytes([9; 16]);
        let row = serde_json::from_value(serde_json::json!({
            "trackId": TrackId::from(song), "recordingId": RecordingId::from(song),
            "title": "Read Only Song", "rating": 60,
            "playCount": 0, "copies": [], "loved": false
        }))
        .unwrap_or_else(|e| unreachable!("row parses: {e}"));
        let tracks = AppContext::new(cx, |cx| Tracks::new(player, cx));
        tracks.update(cx, |t, cx| {
            t.width = 500.;
            t.set(
                vec![row],
                1,
                None,
                PlayContext::of(ContextKind::Album, None),
                cx,
            );
        });

        struct Host {
            focus: FocusHandle,
            tracks: Entity<Tracks>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("tracks-ro-host")
                    .track_focus(&self.focus)
                    .size_full()
                    .on_key_down(|event: &KeyDownEvent, window, cx| {
                        if ritornel_ui::handle_tab_navigation(event, None, window, cx) {
                            cx.stop_propagation();
                        }
                    })
                    .child(self.tracks.clone())
            }
        }
        let tracks_ref = tracks.clone();
        let (_host, cx) = cx.add_window_view(|window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            Host { focus, tracks }
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(600.), px(200.)));
        assert!(cx.refresh().is_ok());

        let press = |cx: &mut gpui::VisualTestContext, spec: &'static str| {
            let keystroke =
                Keystroke::parse(spec).unwrap_or_else(|e| unreachable!("bad key {spec}: {e}"));
            cx.update(|window, cx| {
                let _ = window.dispatch_event(
                    PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: keystroke.clone(),
                        is_held: false,
                        prefer_character_input: false,
                    }),
                    cx,
                );
                let _ = window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
            });
            assert!(cx.refresh().is_ok());
            cx.run_until_parked();
        };

        // Tab #1: track row, Tab #2: skips disabled Rating slider straight to Play next!
        press(cx, "tab");
        press(cx, "tab");
        press(cx, "enter");
        let queued = crate::net::rt()
            .block_on(tokio::time::timeout(
                std::time::Duration::from_secs(2),
                calls.recv(),
            ))
            .unwrap_or_else(|_| unreachable!("timed out waiting for queue.edit"))
            .unwrap_or_else(|| unreachable!("RPC channel closed"));
        assert!(queued.contains("queue.edit"), "got {queued}");

        // Direct rate_song call also sends nothing without library:write.
        tracks_ref.update(cx, |t, cx| {
            t.rate_song(song, crate::marks::StarAction::Click(5), cx);
        });
        cx.run_until_parked();
        assert!(calls.try_recv().is_err());
    }

    /// A page that scrolls the list, and takes a song carried to its foot.
    struct Page {
        tracks: Entity<Tracks>,
        top: f32,
        /// Whether the list is on the page, as after Back.
        shown: bool,
        dropped: Option<String>,
    }

    impl Render for Page {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let list = div().absolute().top(px(-self.top)).left_0();
            let foot = div().absolute().bottom_0().left_0().w(px(500.)).h(px(40.));
            div()
                .relative()
                .size_full()
                .overflow_hidden()
                .children(self.shown.then(|| list.child(self.tracks.clone())))
                .child(foot.on_drop(cx.listener(|page, carried, _, _| {
                    if let crate::carry::Carried::Songs { name, .. } = carried {
                        page.dropped = Some(name.clone());
                    }
                })))
        }
    }

    fn id(at: u8) -> Id {
        Id::from_bytes([at + 1; 16])
    }

    fn song(at: u8) -> super::TrackRow {
        serde_json::from_value(serde_json::json!({
            "trackId": TrackId::from(id(at)), "recordingId": RecordingId::from(id(at)),
            "title": format!("Song {at}"), "disc": at % 200 / 50 + 1, "rating": 40,
            "playCount": 0, "copies": [], "loved": false
        }))
        .unwrap_or_else(|e| unreachable!("song parses: {e}"))
    }

    /// Reads the songs again after `change`, as when a scan has found others.
    fn refresh(
        tracks: &Entity<Tracks>,
        cx: &mut gpui::VisualTestContext,
        change: impl FnOnce(&mut Vec<super::TrackRow>),
    ) {
        tracks.update(cx, |tracks, cx| {
            let mut songs = tracks.songs.clone();
            change(&mut songs);
            let context = PlayContext::of(ContextKind::Album, None);
            tracks.set(songs, 2, None, context, cx);
        });
        cx.run_until_parked();
    }

    /// Three songs come first that were not there.
    fn three_more(songs: &mut Vec<super::TrackRow>) {
        songs.splice(0..0, (200..203).map(song));
    }

    /// `count` songs on discs of 50, on a page 400 points high.
    fn long_list(
        count: u8,
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<Page>, Entity<Tracks>, &mut gpui::VisualTestContext) {
        let link = cx.update(crate::link::unlinked);
        let notices = AppContext::new(cx, |_| Notices::default());
        let player = AppContext::new(cx, |cx| Player::new(&link, notices, cx));
        let (send, _calls) = mpsc::channel::<String>(8);
        let (_answers, receive) = mpsc::channel::<String>(8);
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let net = Arc::new(Net::satellite(client, true));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Restated(net)));
        let tracks = AppContext::new(cx, |cx| Tracks::new(player, cx));
        tracks.update(cx, |tracks, cx| {
            tracks.width = 500.;
            let context = PlayContext::of(ContextKind::Album, None);
            tracks.set((0..count).map(song).collect(), 1, None, context, cx);
        });
        let list = tracks.clone();
        let (page, cx) = cx.add_window_view(|_, _| Page {
            tracks: list,
            top: 0.,
            shown: true,
            dropped: None,
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(500.), px(400.)));
        cx.run_until_parked();
        (page, tracks, cx)
    }

    /// Changes the page, and draws it once.
    fn turn(page: &Entity<Page>, cx: &mut gpui::VisualTestContext, change: impl FnOnce(&mut Page)) {
        page.update(cx, |page, cx| {
            change(page);
            cx.notify();
        });
        cx.run_until_parked();
    }

    fn built(count: u8, cx: &mut gpui::VisualTestContext) -> Vec<u8> {
        let name = |at| -> &'static str { Box::leak(format!("track-{at}").into_boxed_str()) };
        (0..count)
            .filter(|at| cx.debug_bounds(name(*at)).is_some())
            .collect()
    }

    #[gpui::test]
    fn long_album_builds_the_songs_in_sight_at_once(cx: &mut gpui::TestAppContext) {
        let _runtime = crate::net::rt().enter();
        let (page, tracks, cx) = long_list(200, cx);
        let top = built(200, cx);
        assert!(top.len() < 20 && top.starts_with(&[0, 1, 2, 3, 4, 5, 6, 7, 8]));
        // Gone and back, as an album is after Back: its first frame has them.
        turn(&page, cx, |page| page.top = 4000.);
        let down = built(200, cx);
        assert!(down.len() < 20 && down.contains(&95) && down.contains(&100));
        turn(&page, cx, |page| page.shown = false);
        assert!(built(200, cx).is_empty());
        turn(&page, cx, |page| page.shown = true);
        assert_eq!(built(200, cx), down);
        // In columns, those in sight of each.
        tracks.update(cx, |tracks, _| tracks.columns = 2);
        turn(&page, cx, |page| page.top = 0.);
        let columns = built(200, cx);
        assert!(columns.len() < 40 && columns.contains(&5) && columns.contains(&105));
    }

    /// With the keys in song 30 and the page scrolled `top` down, whether
    /// they are where they were once the songs were read again, and the songs
    /// they are in after each of four more Tabs.
    fn keys_after(
        change: fn(&mut Vec<super::TrackRow>),
        (tall, top): (f32, f32),
        cx: &mut gpui::TestAppContext,
    ) -> (bool, Vec<Option<Id>>) {
        let (page, tracks, cx) = long_list(100, cx);
        cx.simulate_window_resize(cx.window_handle(), size(px(500.), px(tall)));
        let tab = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.focus_next(cx));
            cx.run_until_parked();
            tracks.read_with(cx, |tracks, _| tracks.keys)
        };
        let reached = (0..200).any(|_| tab(cx) == Some(id(30)));
        assert!(reached);
        let held = cx.update(|window, cx| window.focused(cx));
        assert!(held.is_some());
        turn(&page, cx, |page| page.top = top);
        refresh(&tracks, cx, change);
        let same = cx.update(|window, cx| window.focused(cx)) == held;
        (same, (0..4).map(|_| tab(cx)).collect())
    }

    #[gpui::test]
    fn keys_stay_with_their_song_as_others_come_and_go(cx: &mut gpui::TestAppContext) {
        let _runtime = crate::net::rt().enter();
        let changes: [fn(&mut Vec<super::TrackRow>); 5] = [
            three_more,
            |songs| drop(songs.drain(4..9)),
            |songs| drop(songs.remove(30)),
            |songs| songs.reverse(),
            |songs| songs.truncate(20),
        ];
        for (n, change) in changes.into_iter().enumerate() {
            let away = keys_after(change, (400., 3900.), cx);
            // A window that has every row in sight, so all are built.
            let all = keys_after(change, (4400., 0.), cx);
            assert_eq!(away, all, "change {n}");
        }
        let (same, songs) = keys_after(three_more, (400., 3900.), cx);
        let on = |at| Some(id(at));
        // Its stars, its +, and the next song with its stars.
        assert!(same);
        assert_eq!(songs, [on(30), on(30), on(31), on(31)]);
    }

    #[gpui::test]
    fn song_that_search_found_is_built_out_of_sight(cx: &mut gpui::TestAppContext) {
        let _runtime = crate::net::rt().enter();
        let (page, tracks, cx) = long_list(200, cx);
        tracks.update(cx, |tracks, _| {
            tracks.mark = Some(id(30));
        });
        turn(&page, cx, |_| {});
        let marked = tracks.read_with(cx, |tracks, _| tracks.marked.get());
        let song = cx.debug_bounds("track-30");
        assert!(song.is_some_and(|song| song.top() > px(1200.)));
        // The border of a row is outside what marks it.
        assert_eq!(marked.map(|at| at.top()), song.map(|at| at.top()));
        refresh(&tracks, cx, three_more);
        let moved = tracks.read_with(cx, |tracks, _| tracks.marked.get());
        assert_eq!(
            moved.map(|at| at.top() - px(120.)),
            marked.map(|at| at.top())
        );
    }

    #[gpui::test]
    fn star_pointed_at_goes_with_its_song(cx: &mut gpui::TestAppContext) {
        let _runtime = crate::net::rt().enter();
        let (page, tracks, cx) = long_list(200, cx);
        let none = gpui::Modifiers::none();
        let star = |cx: &gpui::VisualTestContext| tracks.read_with(cx, |tracks, _| tracks.star);
        let Some(row) = cx.debug_bounds("track-3") else {
            unreachable!("song 3 is in sight");
        };
        let mut at = row.center();
        while star(cx).is_none_or(|(_, star)| star != 4) && at.x < row.right() {
            at.x += px(2.);
            cx.simulate_mouse_move(at, None, none);
            cx.run_until_parked();
        }
        assert_eq!(star(cx), Some((id(3), 4)));
        // Another song comes under the pointer, and goes again.
        refresh(&tracks, cx, three_more);
        assert_eq!(star(cx), Some((id(0), 4)));
        refresh(&tracks, cx, |songs| drop(songs.drain(..3)));
        assert_eq!(star(cx), Some((id(3), 4)));
        // Past the end, where no other song comes under the pointer.
        turn(&page, cx, |page| page.top = 99999.);
        assert_eq!(star(cx), None);
    }

    #[gpui::test]
    fn drag_and_menu_outlive_their_row(cx: &mut gpui::TestAppContext) {
        let _runtime = crate::net::rt().enter();
        let (page, tracks, cx) = long_list(200, cx);
        let none = gpui::Modifiers::none();
        let Some(row) = cx.debug_bounds("track-3") else {
            unreachable!("song 3 is in sight");
        };
        let from = gpui::point(px(120.), row.center().y);
        cx.simulate_mouse_down(from, gpui::MouseButton::Right, none);
        turn(&page, cx, |page| page.top = 4000.);
        assert!(!built(200, cx).contains(&3));
        refresh(&tracks, cx, three_more);
        let menued = tracks.read_with(cx, |tracks, _| tracks.menued.clone());
        let song = format!("song:{}", TrackId::from(id(3)));
        assert_eq!(menued.map(|(key, _)| key), Some(song));
        refresh(&tracks, cx, |songs| drop(songs.drain(..3)));
        cx.update(|_, cx| {
            assert!(cx.has_global::<crate::menu::Marked>());
            cx.remove_global::<crate::menu::Marked>();
        });

        turn(&page, cx, |page| page.top = 0.);
        cx.simulate_mouse_down(from, gpui::MouseButton::Left, none);
        let near = from + gpui::point(px(0.), px(12.));
        cx.simulate_mouse_move(near, gpui::MouseButton::Left, none);
        turn(&page, cx, |page| page.top = 4000.);
        assert!(!built(200, cx).contains(&3));
        refresh(&tracks, cx, three_more);
        let foot = gpui::point(px(120.), px(380.));
        cx.simulate_mouse_move(foot, gpui::MouseButton::Left, none);
        cx.simulate_mouse_up(foot, gpui::MouseButton::Left, none);
        let dropped = page.read_with(cx, |page, _| page.dropped.clone());
        assert_eq!(dropped.as_deref(), Some("Song 3"));
    }
}
