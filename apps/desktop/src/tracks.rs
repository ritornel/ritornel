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

use gpui::{
    Context, Div, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task,
    Window, div, prelude::FluentBuilder, px,
};
use ritornel_contract::{Id, PlayContext, PlaySource, QueuePlace, TrackRow};
use ritornel_ui::{InteractiveExt as _, focus_ring};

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
    /// The star the pointer is on, and the row it is in.
    star: Option<(usize, u32)>,
    /// The songs just queued with their +, for a moment.
    added: HashMap<Id, Task<()>>,
    /// The song search found, marked as a row chosen is, and where it was
    /// last drawn, for the page to bring it into view.
    pub mark: Option<Id>,
    pub marked: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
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
            added: HashMap::new(),
            mark: None,
            marked: std::rc::Rc::default(),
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
        let entries = crate::menu::song_menu(
            crate::menu::Song {
                appearance: song.track_id.into(),
                title: song.title.clone(),
                release: song.release_id.map(Into::into),
                album_title: song.album_title.clone(),
                credit: song.artist_credit.clone(),
                art: None,
                context: self.context,
            },
            Box::new(move |_, cx| {
                let _ = list.update(cx, |list, cx| list.play_from(index, cx));
            }),
        );
        let key = format!("song:{}", song.track_id);
        crate::menu::popup(key, entries, at, window, cx);
    }

    /// One song's row.
    fn row(
        &self,
        at: usize,
        song: &TrackRow,
        playing_id: Option<Id>,
        stars: u32,
        can_rate: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let by = song
            .artist_credit
            .as_ref()
            .map(|credit| credit.text.clone())
            .filter(|text| self.credit.as_ref().is_some_and(|credit| credit != text));
        let number = number(song).map_or_else(|| "·".to_owned(), |number| number.to_string());
        let current = playing_id == Some(song.track_id.into());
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
                .child(self.player.read(cx).equalizer(cx).draw(theme::acc()))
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
                            .filter(|(row, _)| *row == at)
                            .map(|(_, star)| star),
                        can_rate,
                        13.,
                        cx,
                        move |list: &mut Self, star, over, _| {
                            if over {
                                list.star = Some((at, star));
                            } else if list.star == Some((at, star)) {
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
            let marked = std::rc::Rc::clone(&self.marked);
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
}

impl Render for Tracks {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let player = self.player.read(cx);
        let playing_id = player.appearance();
        let can_rate = player.can_rate();
        let stars: Vec<u32> = self
            .songs
            .iter()
            .map(|song| {
                stars_of(
                    player.own(song.recording_id.into(), song.rating, Some(self.revision)),
                    song.loved,
                )
            })
            .collect();
        self.menued = crate::menu::marked(window, cx).filter(|(key, _)| key.starts_with("song:"));
        let mut list = div()
            .id("tracks")
            .role(gpui::Role::List)
            .aria_label("Tracks")
            .w(px(self.width))
            .flex()
            .flex_col();
        let songs = self.songs.clone();
        if self.columns > 1 {
            // In several columns, running down each in turn.
            let rows = songs.len().div_ceil(self.columns);
            let mut columns = div().flex().items_start().gap(px(COLUMN_GAP));
            for column in 0..self.columns {
                let mut each = div().flex_1().min_w_0().flex().flex_col();
                for at in column * rows..((column + 1) * rows).min(songs.len()) {
                    if let Some(song) = songs.get(at) {
                        let row = self.row(
                            at,
                            song,
                            playing_id,
                            stars.get(at).copied().unwrap_or(0),
                            can_rate,
                            cx,
                        );
                        each = each.child(row);
                    }
                }
                columns = columns.child(each);
            }
            list = list.child(columns);
        } else {
            let mut discs: Vec<i64> = Vec::new();
            for song in &songs {
                let disc = disc(song);
                if !discs.contains(&disc) {
                    discs.push(disc);
                }
            }
            let several = discs.len() > 1;
            for (index, disc) in discs.iter().enumerate() {
                if several {
                    let heading = match self.disc_titles.get(disc) {
                        Some(title) => format!("Disc {disc} · {title}"),
                        None => format!("Disc {disc}"),
                    };
                    list = list.child(
                        div()
                            .mt(px(if index == 0 { 14. } else { 30. }))
                            .mb(px(8.))
                            .pl(px(14.))
                            .child(crate::record::heading_sized(heading, 15.)),
                    );
                }
                for (at, song) in songs
                    .iter()
                    .enumerate()
                    .filter(|(_, song)| self::disc(song) == *disc)
                {
                    let row = self.row(
                        at,
                        song,
                        playing_id,
                        stars.get(at).copied().unwrap_or(0),
                        can_rate,
                        cx,
                    );
                    list = list.child(row);
                }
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
}
