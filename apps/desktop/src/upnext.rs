//! Up next: a card, not a column, with space all round it, under the search
//! field and exactly as wide ("Queue, context menus, and Settings" in
//! docs/internals/desktop.md). With room it moves the page over; in a
//! narrow window it lies over the page. The shell places and flies it.
//!
//! The song on heads it, set apart and fixed in place. Under it, what plays
//! after, in the order it plays: one plain list. A double-click plays a
//! song now, a drag puts it elsewhere, its × takes it out, and a right-click
//! opens its menu. Songs and records dropped on the card go where they land:
//! at its top they play next, between two songs after the one above, below
//! them at the end.
//!
//! GPUI has no native backdrop blur, so the card uses a translucent fill
//! over the simulated frost layer (`frost.rs`).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Instant;

use gpui::{
    Bounds, BoxShadow, Context, DragMoveEvent, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, MouseButton, MouseDownEvent, ParentElement, Pixels, Point, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, canvas, div,
    prelude::FluentBuilder, px,
};
use ritornel_contract::{Event, Id, QueueEntry, QueuePlace, Repeat, TrackSummary};
use ritornel_ui::InteractiveExt as _;

use crate::button::{IconShape, IconSize, IconVariant, icon_button};
use crate::carry::{self, Carried};
use crate::link::{Link, LinkEvent};
use crate::player::{Player, stars_of};
use crate::theme;
use crate::words::{clock, length, plural};

/// The card's width, and where it stands in the window: clear of the title
/// bar, the window's edge and the player bar.
pub(crate) const WIDTH: f32 = 320.;
pub(crate) const TOP: f32 = 60.;
pub(crate) const RIGHT: f32 = 16.;
pub(crate) const BOTTOM: f32 = 92.;
/// The room the card takes when it moves the page over: its 320 points and
/// the space beside it.
pub(crate) const RAIL: f32 = 328.;
/// The narrowest window the card moves the page over in, rather than lying
/// over it.
pub(crate) const ROOM_FOR_CARD: f32 = 1180.;
/// Its flight in and out: 24 points from the right, fading, in 260 ms and
/// out in 160 ms, eased by [`cubic_out`].
pub(crate) const FLY_X: f32 = 24.;
pub(crate) const FLY_IN_MS: f32 = 260.;
pub(crate) const FLY_OUT_MS: f32 = theme::motion::EXIT_MS;
/// The card's corners.
const RADIUS: f32 = theme::radius::SHEET;
/// A row's height, and how many rows out of sight on either side are built.
const ROW: f32 = 50.;
const AROUND: usize = 2;
/// How long a song just added shows in the accent (`arrived`).
const ARRIVED_MS: f32 = 1400.;
/// Covers kept beyond what the queue currently shows before pruning.
const MAX_PICTURES: usize = 64;

/// The player state `UpNextCard` displays, so 250 ms progress ticks that do
/// not change any visible field do not trigger full card rebuilds or art checks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CardSnapshot {
    entry_id: Option<Id>,
    art_id: Option<Id>,
    advancing: bool,
    repeat: Repeat,
    shuffle: bool,
    queue_revision: Option<u64>,
    up_next_version: u64,
    ratings_revision: Option<u64>,
    ratings_version: u64,
    entries_len: usize,
    total: u64,
    left_minutes: u64,
}

impl CardSnapshot {
    fn of(player: &Player) -> Self {
        let state = player.state.as_ref();
        let entry_id = state.and_then(|s| s.entry_id);
        let art_id = state
            .filter(|s| s.entry_id.is_some())
            .and_then(|s| s.track.as_ref())
            .and_then(|t| t.image_id);
        let up_next = player.up_next.as_ref();
        let ahead: u64 = up_next.map_or(0, |q| {
            q.entries
                .iter()
                .map(|entry| entry.track.duration_ms.unwrap_or(0))
                .sum()
        });
        let here = state
            .and_then(|s| s.duration_ms)
            .unwrap_or(0)
            .saturating_sub(player.position());
        let left_minutes = (ahead + here + 30_000) / 60_000;
        Self {
            entry_id: entry_id.map(Into::into),
            art_id: art_id.map(Into::into),
            advancing: player.advancing(),
            repeat: state.map_or(Repeat::Off, |s| s.repeat),
            shuffle: state.is_some_and(|s| s.shuffle),
            queue_revision: up_next.map(|q| q.revision),
            up_next_version: player.up_next_version(),
            ratings_revision: up_next.map(|q| q.ratings_revision),
            ratings_version: player.ratings_version(),
            entries_len: up_next.map_or(0, |q| q.entries.len()),
            total: up_next.map_or(0, |q| q.total),
            left_minutes,
        }
    }
}

/// The room the page gives Up next's card, as the shell last set it: the
/// rail when the card moves the page over, or nothing.
pub(crate) struct Rail(pub f32);

impl gpui::Global for Rail {}

/// How much narrower the page is laid out for Up next's card.
pub(crate) fn rail(cx: &gpui::App) -> f32 {
    cx.try_global::<Rail>().map_or(0., |rail| rail.0)
}

/// Right-edge inset that keeps overlay scrollbars clear of the docked card.
pub(crate) fn scrollbar_inset(cx: &gpui::App) -> f32 {
    if rail(cx) > 0. { WIDTH + RIGHT } else { 0. }
}

/// Cubic ease-out curve.
pub(crate) fn cubic_out(t: f32) -> f32 {
    1. - (1. - t).powi(3)
}

/// Where something carried would land: before or after a row, or in the
/// card's open space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Row { index: usize, after: bool },
    End,
}

/// Where a drop at `at` puts what is carried, among `entries`.
fn place_of(at: Target, entries: &[QueueEntry]) -> QueuePlace {
    let above = match at {
        Target::End if entries.is_empty() => return QueuePlace::Next,
        Target::End => return QueuePlace::End,
        Target::Row { index, after: true } => entries.get(index),
        Target::Row {
            index,
            after: false,
        } => index.checked_sub(1).and_then(|above| entries.get(above)),
    };
    above.map_or(QueuePlace::Next, |above| QueuePlace::After {
        entry_id: above.entry_id,
    })
}

/// Where the parts of the card that take something carried were last drawn.
#[derive(Default)]
struct Drawn {
    now: Cell<Option<Bounds<Pixels>>>,
    /// All the rows, built or not, and how far they were scrolled.
    rows: Cell<(Bounds<Pixels>, Pixels)>,
    /// The row last brought into view because the keys are in it.
    focused: Cell<Option<usize>>,
}

impl Drawn {
    /// Where the row at `index` is, built or not: put on whole pixels and
    /// then scrolled, in that order, as it is when drawn.
    fn row(&self, index: usize, window: &Window) -> Bounds<Pixels> {
        let (mut row, scrolled) = self.rows.get();
        row.size.height = window.pixel_snap(px(ROW));
        let top = row.top() - scrolled + row.size.height * index as f32;
        row.origin.y = window.pixel_snap(top) + scrolled;
        row
    }

    /// The first of `count` rows that has `at` in it.
    fn row_at(&self, at: Point<Pixels>, count: usize, window: &Window) -> Option<usize> {
        (0..count).find(|index| self.row(*index, window).contains(&at))
    }
}

pub(crate) struct UpNextCard {
    link: Entity<Link>,
    player: Entity<Player>,
    /// Covers for now-playing and queued entries.
    covers: crate::covers::ImageCache,
    /// Last displayed player snapshot, to skip redundant progress-only updates.
    snapshot: Option<CardSnapshot>,
    /// The entries of the last read, and its revision: entries that arrive
    /// in a later one show arriving for a moment.
    seen: HashSet<Id>,
    last_revision: Option<u64>,
    fresh: HashSet<Id>,
    fresh_since: Option<Instant>,
    target: Option<Target>,
    drawn: Rc<Drawn>,
    scroll: ScrollHandle,
    revealed: Rc<RefCell<Option<gpui::FocusHandle>>>,
    /// The star the pointer is on, and the row it is in.
    star: Option<(usize, u32)>,
    /// The row the pointer is on: its stars take the place of its time.
    /// Kept here, not as a hover style, so that the two are swapped as the
    /// card is built: GPUI does not prepare a box hidden with `display:
    /// none`, and one shown by a hover that changed after that would be
    /// painted unprepared.
    hovered: Option<usize>,
    /// Lying over the page, in a narrow window: the bigger shadow.
    pub over: bool,
    /// Over a colour the page borrows: a thinner fill.
    pub washed: bool,
    _link: Subscription,
    _player: Subscription,
    _progress: Subscription,
}

impl UpNextCard {
    fn sync_player(&mut self, cx: &mut Context<Self>) {
        let snap = CardSnapshot::of(self.player.read(cx));
        if self.snapshot.as_ref() == Some(&snap) {
            return;
        }
        self.snapshot = Some(snap);
        self.read(cx);
        cx.notify();
    }

    pub(crate) fn new(link: Entity<Link>, player: Entity<Player>, cx: &mut Context<Self>) -> Self {
        let session = cx.subscribe(
            &link,
            |card: &mut Self, _, event: &LinkEvent, cx| match event {
                LinkEvent::Connected(_) => {
                    card.covers.reset_session();
                    card.read(cx);
                    cx.notify();
                }
                LinkEvent::Restated(_) => {
                    card.covers.reset_retries();
                    card.read(cx);
                    cx.notify();
                }
                // The player reads the queue again.
                LinkEvent::Server(Event::Library(event)) if crate::covers::have_changed(event) => {
                    card.covers.retry_missing();
                    card.read(cx);
                    cx.notify();
                }
                _ => {}
            },
        );
        let followed = cx.observe(&player, |card, _, cx| card.sync_player(cx));
        let progress = cx.subscribe(
            &player,
            |card: &mut Self, _, _: &crate::player::PlayerProgress, cx| card.sync_player(cx),
        );
        let mut card = Self {
            link,
            player,
            covers: crate::covers::ImageCache::prune_over(MAX_PICTURES).reject_unkept(),
            snapshot: None,
            seen: HashSet::new(),
            last_revision: None,
            fresh: HashSet::new(),
            fresh_since: None,
            target: None,
            drawn: Rc::default(),
            scroll: ScrollHandle::new(),
            revealed: Rc::default(),
            star: None,
            hovered: None,
            over: false,
            washed: false,
            _link: session,
            _player: followed,
            _progress: progress,
        };
        cx.on_release(|card, cx| {
            card.covers.drain(None, cx);
        })
        .detach();
        card.snapshot = Some(CardSnapshot::of(card.player.read(cx)));
        card.read(cx);
        card
    }

    /// Takes what the player last read of Up next: entries that came in a
    /// newer read than the last are fresh. The song on's cover is read too.
    fn read(&mut self, cx: &mut Context<Self>) {
        let player = self.player.read(cx);
        let now = player
            .state
            .as_ref()
            .filter(|state| state.entry_id.is_some())
            .and_then(|state| state.track.as_ref())
            .and_then(|track| track.image_id.map(Id::from));
        let read = player.up_next.clone();
        let mut arts: Vec<Id> = now.into_iter().collect();
        if let Some(read) = &read {
            arts.extend(
                read.entries
                    .iter()
                    .filter_map(|entry| entry.track.image_id.map(Id::from)),
            );
        }
        self.covers
            .set_protected(arts.iter().copied().collect(), cx);
        // Reconcile queued covers independently of whether the queue revision
        // changed so retry timers and reconnects recover transiently failed art.
        self.want(arts, cx);
        let Some(read) = read else {
            return;
        };
        if self.last_revision == Some(read.revision)
            && read.entries.len() == self.seen.len()
            && read
                .entries
                .iter()
                .all(|entry| self.seen.contains(&Id::from(entry.entry_id)))
        {
            return;
        }
        let ids: HashSet<Id> = read
            .entries
            .iter()
            .map(|entry| entry.entry_id.into())
            .collect();
        if self.last_revision.is_some_and(|last| read.revision > last) {
            self.fresh = ids.difference(&self.seen).copied().collect();
            self.fresh_since = Some(Instant::now());
        }
        self.seen = ids;
        self.last_revision = Some(read.revision);
    }

    /// Reads the covers not yet read, at the pixels the song on is drawn at.
    fn want(&mut self, arts: Vec<Id>, cx: &mut Context<Self>) {
        let Some(net) = self.link.read(cx).net() else {
            return;
        };
        for art in arts {
            self.covers.fetch_with_retry(
                &net,
                art,
                88,
                cx,
                |card| &mut card.covers,
                |_, wait, cx| {
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(wait).await;
                        this.update(cx, |card, cx| {
                            card.read(cx);
                            cx.notify();
                        })
                        .ok();
                    })
                    .detach();
                },
            );
        }
    }

    /// Where the pointer, carrying something, would put it.
    fn aim(&mut self, at: Point<Pixels>, window: &Window, cx: &mut Context<Self>) {
        let entries = self
            .player
            .read(cx)
            .up_next
            .as_ref()
            .map_or(0, |up_next| up_next.entries.len());
        let drawn = &self.drawn;
        let target = if drawn.now.get().is_some_and(|now| now.contains(&at)) {
            // Something carried over the song on goes before everything after it.
            Some(if entries == 0 {
                Target::End
            } else {
                Target::Row {
                    index: 0,
                    after: false,
                }
            })
        } else if self.scroll.bounds().contains(&at) {
            let over = drawn.row_at(at, entries, window);
            Some(over.map_or(Target::End, |index| Target::Row {
                index,
                after: at.y > drawn.row(index, window).center().y,
            }))
        } else {
            None
        };
        if target != self.target {
            self.target = target;
            cx.notify();
        }
    }

    fn dropped(&mut self, carried: &Carried, cx: &mut Context<Self>) {
        let Some(at) = self.target.take() else {
            return;
        };
        let place = {
            let player = self.player.read(cx);
            let entries = player
                .up_next
                .as_ref()
                .map_or(&[][..], |up_next| &up_next.entries[..]);
            place_of(at, entries)
        };
        carry::drop(carried, place, &self.player, cx);
        cx.notify();
    }

    /// A cover, or its soft colours for a song with none, `side` points square.
    fn art(&self, track: &TrackSummary, side: f32, radius: f32) -> gpui::Div {
        let picture = match track.image_id {
            Some(art) => self.covers.peek(art.into(), 88),
            None => Some(theme::soft_cached(
                track
                    .album
                    .as_deref()
                    .or(track.title.as_deref())
                    .unwrap_or(""),
            )),
        };
        div()
            .relative()
            .size(px(side))
            .flex_none()
            .rounded(px(radius))
            .overflow_hidden()
            .bg(theme::fill())
            .children(picture.map(|picture| theme::art_image(picture, side, radius, 1.)))
    }

    /// The song on, at the card's head: its menu is the player bar's.
    fn now_row(
        &self,
        track: &TrackSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let drawn = Rc::clone(&self.drawn);
        let menu = crate::menu::mark("card-now", window, cx);
        let summary = track.clone();
        div()
            .id("card-now")
            .relative()
            .flex_none()
            .h(px(60.))
            .mx(px(10.))
            .mb(px(2.))
            .pl(px(8.))
            .pr(px(4.))
            .flex()
            .items_center()
            .gap(px(10.))
            .rounded(px(9.))
            .bg(theme::fill())
            .when(menu > 0., |row| row.bg(crate::menu::fill(menu)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |_, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let entries = crate::menu::now_menu(&summary, cx);
                    crate::menu::popup("card-now".to_owned(), entries, event.position, window, cx);
                }),
            )
            .child(
                canvas(
                    move |bounds, _, _| drawn.now.set(Some(bounds)),
                    |_, (), _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(self.art(track, 44., 7.))
            .child(words(track, theme::text::WEIGHT_DEMI))
            .child(
                div()
                    .w(px(24.))
                    .flex_none()
                    .flex()
                    .justify_center()
                    .child(self.player.read(cx).equalizer(cx).draw(theme::acc())),
            )
    }

    /// One entry of the list.
    #[allow(
        clippy::too_many_arguments,
        reason = "a row's parts, as the card has them"
    )]
    fn row(
        &self,
        index: usize,
        entry: &QueueEntry,
        last: bool,
        total: u64,
        own: Option<u32>,
        ratings_revision: u64,
        arrived: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let group: SharedString = format!("entry-{index}").into();
        let id = entry.entry_id;
        let track = entry.track.clone();
        let title = track.title.clone().unwrap_or_else(|| "Untitled".to_owned());
        let lined =
            |side: f32| vec![BoxShadow::new(px(0.), px(side), Hsla::from(theme::acc())).inset()];
        let line = match self.target {
            Some(Target::Row { index: at, after }) if at == index => {
                Some(lined(if after { -2. } else { 2. }))
            }
            Some(Target::End) if last => Some(lined(-2.)),
            _ => None,
        };
        let menu_key = format!("entry:{id}");
        let menu = crate::menu::mark(&menu_key, window, cx);
        let recording = track.recording_id;
        let said = track.rating;
        let loved = track.loved;
        let can_rate = self.player.read(cx).can_rate();
        let shown_stars = stars_of(own, loved);
        let stars = crate::marks::stars(
            format!("entry-{id}").into(),
            shown_stars,
            self.star
                .filter(|(row, _)| *row == index)
                .map(|(_, star)| star),
            recording.is_some() && can_rate,
            12.,
            cx,
            move |card: &mut Self, star, over, _| {
                if over {
                    card.star = Some((index, star));
                } else if card.star == Some((index, star)) {
                    card.star = None;
                }
            },
            move |card: &mut Self, action, cx| {
                let Some(recording) = recording else { return };
                card.player.update(cx, |player, cx| {
                    player.star(
                        recording.into(),
                        said,
                        Some(ratings_revision),
                        loved,
                        action,
                        cx,
                    );
                });
            },
        );
        let summary = track.clone();
        let carried = Carried::Entries {
            ids: vec![id.into()],
            name: title.clone(),
        };
        let hovered = self.hovered == Some(index);
        let show_stars = hovered && (can_rate || shown_stars > 0);
        div()
            .id(("entry", index))
            .debug_selector(|| format!("entry-{index}"))
            .group(group.clone())
            .on_hover(cx.listener(move |card, over: &bool, _, cx| {
                let now = if *over {
                    Some(index)
                } else if card.hovered == Some(index) {
                    None
                } else {
                    return;
                };
                if card.hovered != now {
                    card.hovered = now;
                    cx.notify();
                }
            }))
            .relative()
            .h(px(ROW))
            .mx(px(-8.))
            .pl(px(8.))
            .pr(px(4.))
            .flex()
            .items_center()
            .gap(px(10.))
            .rounded(px(9.))
            .keyboard_button(title, theme::focus_ring())
            .keyboard_activate({
                let player = self.player.clone();
                move |_, cx| player.update(cx, |p, cx| p.jump(id.into(), cx))
            })
            .hover(theme::hovered)
            .when(menu > 0., |row| row.bg(crate::menu::fill(menu)))
            .when_some(line, |row, line| row.shadow(line))
            .on_drag(carried, carry::lift)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |card, event: &MouseDownEvent, _, cx| {
                    if event.click_count == 2 {
                        card.player
                            .update(cx, |player, cx| player.jump(id.into(), cx));
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |_, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let entries = crate::menu::entry_menu(
                        id.into(),
                        &summary,
                        index == 0,
                        index as u64 + 1 == total,
                        cx,
                    );
                    crate::menu::popup(menu_key.clone(), entries, event.position, window, cx);
                }),
            )
            // A song just added comes up in the accent, and fades into place.
            .when(arrived > 0., |row| {
                row.child(div().absolute().size_full().rounded(px(9.)).bg(gpui::Rgba {
                    a: 0.3 * arrived,
                    ..theme::acc()
                }))
            })
            .child(self.art(&track, 36., 6.))
            .child(
                words(&track, FontWeight(500.))
                    .when(entry.failed_reason.is_some(), |words| words.opacity(0.5)),
            )
            // The stars take the place of the time while the pointer is on the row.
            .when(show_stars, |row| row.child(div().flex_none().child(stars)))
            .when(!show_stars, |row| {
                row.child(
                    div()
                        .flex_none()
                        .text_size(px(12.5))
                        .text_color(theme::dim())
                        .font_features(crate::bar::tabular())
                        .child(track.duration_ms.map(clock).unwrap_or_default()),
                )
            })
            .child(
                icon_button(("entry-rm", index), "close", "Remove from queue")
                    .variant(IconVariant::Subtle)
                    .size(IconSize::Xs)
                    .icon_size(9.)
                    .shape(IconShape::Circle)
                    .hover_bg(theme::fill2())
                    .on_click(cx.listener(move |card, _, _, cx| {
                        card.player
                            .update(cx, |player, cx| player.remove(id.into(), cx));
                    }))
                    .into_div()
                    .opacity(0.)
                    .group_hover(group, |style| style.opacity(1.))
                    .focus_visible(|s| ritornel_ui::focus_ring(theme::focus_ring(), s).opacity(1.))
                    // Not a double-click on the row, nor a drag of it.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()),
            )
    }
}

/// A song's title over its artist, each cut short to fit.
fn words(track: &TrackSummary, weight: FontWeight) -> gpui::Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .child(
            div()
                .truncate()
                .font_weight(weight)
                .child(track.title.clone().unwrap_or_else(|| "Untitled".to_owned())),
        )
        .child(
            div()
                .truncate()
                .text_size(px(12.5))
                .text_color(theme::dim())
                .child(
                    track
                        .artist
                        .clone()
                        .unwrap_or_else(|| "Unknown artist".to_owned()),
                ),
        )
}

/// A quiet two lines in the middle of the card, the second's `+` stronger.
fn empty(first: &str, second: &str) -> gpui::Div {
    let mut highlights = Vec::new();
    if let Some(at) = second.find('+') {
        highlights.push((
            at..at + 1,
            gpui::HighlightStyle {
                color: Some(theme::dim().into()),
                font_weight: Some(FontWeight::BOLD),
                ..Default::default()
            },
        ));
    }
    div()
        .my(px(48.))
        .flex()
        .flex_col()
        .items_center()
        .text_center()
        .line_height(gpui::relative(1.6))
        .text_color(theme::faint())
        .child(first.to_owned())
        .child(gpui::StyledText::new(second.to_owned()).with_highlights(highlights))
}

impl Render for UpNextCard {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let player = self.player.read(cx);
        let state = player.state.clone();
        let now = state
            .as_ref()
            .filter(|state| state.entry_id.is_some())
            .and_then(|state| state.track.clone());
        let up_next = player.up_next.clone();
        let ratings_revision = up_next.as_ref().map_or(0, |queue| queue.ratings_revision);
        let entries = up_next
            .as_ref()
            .map_or_else(Vec::new, |up_next| up_next.entries.clone());
        let total = up_next.as_ref().map_or(0, |up_next| up_next.total);
        let more = total.saturating_sub(entries.len() as u64);
        let repeat = state.as_ref().map_or(Repeat::Off, |state| state.repeat);
        let shuffle = state.as_ref().is_some_and(|state| state.shuffle);
        // How long what is listed has left to play, with the rest of the song on.
        let ahead: u64 = entries
            .iter()
            .map(|entry| entry.track.duration_ms.unwrap_or(0))
            .sum();
        let here = state
            .as_ref()
            .and_then(|state| state.duration_ms)
            .unwrap_or(0)
            .saturating_sub(player.position());
        let left = ahead + here;
        let owns: Vec<Option<u32>> = entries
            .iter()
            .map(|entry| {
                entry
                    .track
                    .recording_id
                    .map_or(entry.track.rating, |recording| {
                        player.own(recording.into(), entry.track.rating, Some(ratings_revision))
                    })
            })
            .collect();
        let carrying = carry::carried(cx).is_some();
        if carrying {
            // The list may have moved under a pointer that kept still.
            cx.on_next_frame(window, |card, window, cx| {
                card.aim(window.mouse_position(), window, cx);
            });
        } else {
            self.target = None;
        }

        // Songs just added, in the accent for a moment.
        let arrived = match self.fresh_since {
            Some(since) if !crate::platform::reduce_motion() => {
                let t =
                    crate::moves::progress(crate::moves::since(since, Instant::now()), ARRIVED_MS);
                if t >= 1. {
                    self.fresh.clear();
                    self.fresh_since = None;
                    0.
                } else {
                    window.request_animation_frame();
                    1. - crate::shell::bezier(0., 0., 0.58, 1., t)
                }
            }
            _ => {
                self.fresh.clear();
                self.fresh_since = None;
                0.
            }
        };

        let mut body = div()
            .id("card-body")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .pt(px(12.))
            .px(px(18.))
            .pb(px(18.));
        if now.is_none() {
            body = body.child(empty(
                "Nothing is playing.",
                "Double-click a song, or press Play on anything.",
            ));
        } else if entries.is_empty() {
            body = body.child(empty(
                "Nothing after this song.",
                "Press + on any song, or drag songs and records here.",
            ));
            if carrying {
                let on = self.target == Some(Target::End);
                let acc = theme::acc();
                body = body.child(
                    div()
                        .h(px(50.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(10.))
                        .text_size(px(13.))
                        .font_weight(FontWeight(600.))
                        .text_color(if on { theme::ink() } else { theme::dim() })
                        .when(on, |slot| slot.bg(gpui::Rgba { a: 0.22, ..acc }))
                        .shadow(vec![
                            BoxShadow::new(
                                px(0.),
                                px(0.),
                                Hsla::from(if on {
                                    acc
                                } else {
                                    gpui::Rgba { a: 0.5, ..acc }
                                }),
                            )
                            .spread_radius(px(1.5))
                            .inset(),
                        ])
                        .child("Drop here to play next"),
                );
            }
        } else {
            body = body.child(
                div()
                    .mb(px(6.))
                    .text_size(px(12.5))
                    .text_color(theme::faint())
                    .child(if shuffle {
                        "Next, in shuffled order"
                    } else {
                        "Next"
                    }),
            );
            // Only the rows in sight, and what the keys can reach from where
            // they are, are built; the rest is empty space as tall. A screen
            // reader reads what is built, so for one every row is.
            let tall = window.pixel_snap(px(ROW));
            let room = window.viewport_size().height - px(TOP + BOTTOM);
            let last_top = (tall * entries.len() as f32 - room).max(px(0.));
            let top = (-self.scroll.offset().y).clamp(px(0.), last_top);
            let near = ((top / tall) as usize).saturating_sub(AROUND)
                ..((top + room) / tall).ceil() as usize + AROUND;
            let ends = [0, entries.len() - 1];
            let focused = self
                .revealed
                .borrow()
                .as_ref()
                .and(self.drawn.focused.get());
            let every = window.is_a11y_active();
            let built = |index: usize| {
                every
                    || near.contains(&index)
                    || ends.contains(&index)
                    || focused.is_some_and(|at| at.abs_diff(index) <= 1)
            };
            // A row that goes is not told that the pointer has left it.
            self.hovered = self.hovered.filter(|at| built(*at));
            self.star = self.star.filter(|(at, _)| built(*at));
            let drawn = Rc::clone(&self.drawn);
            let mut list = div().relative().flex().flex_col().child(
                canvas(
                    move |bounds, window, _| {
                        let scrolled = window.pixel_snap(window.element_offset().y);
                        drawn.rows.set((bounds, scrolled));
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0()
                .mx(px(-8.)),
            );
            let mut skipped = 0;
            for (index, entry) in entries.iter().enumerate() {
                if !built(index) {
                    skipped += 1;
                    continue;
                }
                if skipped > 0 {
                    list = list.child(div().h(tall * skipped as f32));
                    skipped = 0;
                }
                let shown = if self.fresh.contains(&Id::from(entry.entry_id)) {
                    arrived
                } else {
                    0.
                };
                let own = owns.get(index).copied().flatten();
                let last = index + 1 == entries.len();
                list = list.child(ritornel_ui::reveal_focus(self.row(
                    index,
                    entry,
                    last,
                    total,
                    own,
                    ratings_revision,
                    shown,
                    window,
                    cx,
                )));
            }
            body = body.child(list);
            if more > 0 {
                body = body.child(
                    div()
                        .mt(px(10.))
                        .text_size(px(13.))
                        .text_color(theme::faint())
                        .child(format!("and {}", plural(more, "more song"))),
                );
            }
        }

        let foot = (now.is_some() && total > 0).then(|| {
            let after = match repeat {
                Repeat::All => " · then round again".to_owned(),
                Repeat::One => " · after this song stops repeating".to_owned(),
                Repeat::Off if more == 0 => format!(" · {} left", length(left)),
                Repeat::Off => String::new(),
            };
            div()
                .relative()
                .flex_none()
                .pt(px(12.))
                .px(px(18.))
                .pb(px(14.))
                .text_size(px(13.))
                .text_color(theme::dim())
                .font_features(crate::bar::tabular())
                .child(
                    div()
                        .absolute()
                        .top(px(-1.))
                        .left_0()
                        .right_0()
                        .h(px(1.))
                        .bg(theme::line()),
                )
                .child(format!("{} to come{after}", plural(total, "song")))
        });

        // Its edge: a hairline, or carrying something, the accent, showing
        // it can take it; and its shadow, bigger lying over the page.
        let (ring, ring_color) = if carrying {
            (
                1.5,
                gpui::Rgba {
                    a: 0.6,
                    ..theme::acc()
                },
            )
        } else {
            (1., theme::line())
        };
        let shadow = if self.over && !carrying {
            theme::elevation::sheet_floating()
        } else {
            theme::elevation::sheet_docked()
        };
        let height = f32::from(window.viewport_size().height) - TOP - BOTTOM;

        div()
            .id("up-next")
            .occlude()
            .relative()
            .size_full()
            .child(outside(shadow, RADIUS))
            .child(
                div()
                    .absolute()
                    .top(px(-ring))
                    .left(px(-ring))
                    .w(px(WIDTH + 2. * ring))
                    .h(px(height + 2. * ring))
                    .rounded(px(RADIUS + ring))
                    .border(px(ring))
                    .border_color(ring_color),
            )
            .on_drag_move(
                cx.listener(|card, event: &DragMoveEvent<Carried>, window, cx| {
                    card.aim(event.event.position, window, cx);
                }),
            )
            .on_drop(cx.listener(|card, carried: &Carried, _, cx| card.dropped(carried, cx)))
            // What is behind the card, blurred, under its fill (`frost.rs`).
            .child(
                gpui::canvas(
                    |_, _, _| {},
                    |bounds, (), window, _| crate::frost::paint(bounds, RADIUS, window),
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .child(ritornel_ui::tab_group(
                3,
                div()
                    .id("up-next-card")
                    .role(gpui::Role::Region)
                    .aria_label("Up next")
                    .size_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .rounded(px(RADIUS))
                    .bg(gpui::Rgba {
                        a: if self.washed { 0.66 } else { 0.86 },
                        ..theme::surf()
                    })
                    .child(self.head(cx))
                    .when_some(now.clone(), |card, now| {
                        card.child(
                            div()
                                .flex_none()
                                .pt(px(10.))
                                .px(px(18.))
                                .pb(px(6.))
                                .text_size(px(theme::text::LABEL))
                                .text_color(theme::faint())
                                .child("Now playing"),
                        )
                        .child(self.now_row(&now, window, cx))
                    })
                    .child(ritornel_ui::autoscroll_on_focus(
                        Rc::clone(&self.revealed),
                        body,
                        {
                            let scroll = self.scroll.clone();
                            let drawn = Rc::clone(&self.drawn);
                            let count = entries.len();
                            move |viewport, target, window, _| {
                                let row = drawn.row_at(target.center(), count, window);
                                drawn.focused.set(row);
                                let delta = ritornel_ui::reveal_delta(viewport, target, 0., 8.);
                                if delta != 0. {
                                    let offset = scroll.offset();
                                    let max_y = scroll.max_offset().y.max(px(0.));
                                    let next_y = (offset.y - px(delta)).clamp(-max_y, px(0.));
                                    if next_y != offset.y {
                                        scroll.set_offset(gpui::point(offset.x, next_y));
                                        window.request_animation_frame();
                                    }
                                }
                            }
                        },
                    ))
                    .children(foot),
            ))
    }
}

impl UpNextCard {
    /// The card's head: its name, and the button that puts it away.
    fn head(&self, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .pt(px(14.))
            .pr(px(12.))
            .pb(px(4.))
            .pl(px(18.))
            .child(
                div()
                    .flex_1()
                    .child(theme::text::PANEL_TITLE.tracked("Up next", theme::ink())),
            )
            .child(
                icon_button("up-next-close", "close", "Close Up next")
                    .variant(IconVariant::Subtle)
                    .icon_size(10.)
                    .shape(IconShape::Circle)
                    .on_click(cx.listener(|card, _, _, cx| {
                        card.player
                            .update(cx, |player, cx| player.toggle_card(Some(false), cx));
                    })),
            )
    }
}

/// A box's outer shadow, approximately as CSS draws one, outside the box:
/// GPUI draws a shadow under the box too, which would darken a see-through
/// card from within. The shadow is painted into eight clips: four strips
/// round the box, as far as GPUI draws it (three deviations of its blur past
/// its shape), and a square at each rounded corner. A square only
/// approximates its corner's curve: what of it lies inside is under the
/// card's opaque frost, except partly along the curve's antialiased edge,
/// and faintly while the card fades in or out. The clips lie on device
/// pixels, each drawn in by a quarter of one, so that GPUI, rounding a clip
/// out to whole pixels, sets neighbours edge to edge and never one over the
/// other.
fn outside(shadow: BoxShadow, radius: f32) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            if bounds.is_empty() {
                return;
            }
            let scale = window.scale_factor();
            let device_px = |length: f32| (length * scale).round();
            let reach = device_px(
                3. * f32::from(shadow.blur_radius)
                    + f32::from(shadow.spread_radius)
                    + f32::from(shadow.offset.x)
                        .abs()
                        .max(f32::from(shadow.offset.y).abs()),
            );
            let (left, top) = (
                device_px(bounds.left().into()),
                device_px(bounds.top().into()),
            );
            let (right, bottom) = (
                device_px(bounds.right().into()),
                device_px(bounds.bottom().into()),
            );
            // Never past half a side, as a div's corners are, so that a
            // short card's squares never overlap.
            let corners = gpui::Corners::all(px(radius)).clamp_radii_for_quad_size(bounds.size);
            let corner = device_px(corners.top_left.into())
                .min(((right - left) / 2.).floor())
                .min(((bottom - top) / 2.).floor());
            let clips = [
                (left - reach, top - reach, right + reach, top),
                (left - reach, bottom, right + reach, bottom + reach),
                (left - reach, top, left, bottom),
                (right, top, right + reach, bottom),
                (left, top, left + corner, top + corner),
                (right - corner, top, right, top + corner),
                (left, bottom - corner, left + corner, bottom),
                (right - corner, bottom - corner, right, bottom),
            ];
            for (l, t, r, b) in clips.into_iter().filter(|&(l, t, r, b)| l < r && t < b) {
                let clip = Bounds::from_corners(
                    gpui::point(px((l + 0.25) / scale), px((t + 0.25) / scale)),
                    gpui::point(px((r - 0.25) / scale), px((b - 0.25) / scale)),
                );
                window.with_content_mask(Some(gpui::ContentMask { bounds: clip }), |window| {
                    window.paint_drop_shadows(bounds, corners, std::slice::from_ref(&shadow));
                });
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use gpui::AppContext;

    use super::*;

    fn entry(id: u8) -> QueueEntry {
        QueueEntry {
            entry_id: (Id::from_bytes([id; 16])).into(),
            track: TrackSummary {
                track_id: (Id::from_bytes([id.wrapping_add(100); 16])).into(),
                recording_id: None,
                release_id: None,
                title: None,
                artist: None,
                album: None,
                disc_number: None,
                track_number: None,
                duration_ms: None,
                image_id: None,
                rating: None,
                loved: false,
            },
            failed_reason: None,
        }
    }

    #[test]
    fn a_drop_goes_after_the_row_above_it_or_next_at_the_top() {
        let entries: Vec<QueueEntry> = (1..=3).map(entry).collect();
        let after = |id: u8| QueuePlace::After {
            entry_id: (Id::from_bytes([id; 16])).into(),
        };
        let row = |index, after| Target::Row { index, after };
        assert_eq!(place_of(row(0, false), &entries), QueuePlace::Next);
        assert_eq!(place_of(row(0, true), &entries), after(1));
        assert_eq!(place_of(row(2, false), &entries), after(2));
        assert_eq!(place_of(Target::End, &entries), QueuePlace::End);
        // With nothing after the song on, the open space plays it next.
        assert_eq!(place_of(Target::End, &[]), QueuePlace::Next);
    }

    /// The songs the card lists at most.
    const SONGS: u8 = 150;

    /// The card over them, of which the first few are in sight.
    fn long_card(
        cx: &mut gpui::TestAppContext,
    ) -> (
        Entity<Player>,
        Entity<UpNextCard>,
        &mut gpui::VisualTestContext,
    ) {
        use gpui::VisualContext as _;

        let link = cx.update(crate::link::unlinked);
        let player = cx.new(|cx| Player::unheard(&link, cx));
        player.update(cx, |player, _| {
            player.state = serde_json::from_value(serde_json::json!({
                "revision": 1, "status": "paused", "positionMs": 0, "durationMs": 120_000,
                "volume": 1.0, "muted": false, "shuffle": false, "repeat": "off",
                "queueRevision": 1, "queueLength": SONGS + 1,
                "entryId": ritornel_contract::QueueEntryId::from(Id::from_bytes([200; 16])),
                "track": entry(200).track,
                "output": {"name": "null", "mode": "shared", "sampleRateHz": 44100, "channels": 2}
            }))
            .ok();
            player.up_next = Some(crate::player::UpNext {
                revision: 4,
                ratings_revision: 1,
                total: SONGS.into(),
                entries: (1..=SONGS).map(entry).collect(),
            });
        });
        let shown = player.clone();
        let (card, cx) = cx.add_window_view(|_, cx| UpNextCard::new(link, shown, cx));
        cx.simulate_window_resize(cx.window_handle(), gpui::size(px(WIDTH), px(600.)));
        cx.run_until_parked();
        (player, card, cx)
    }

    /// Draws what is shown next, and what drawing that asked for.
    fn settle(cx: &mut gpui::VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
    }

    /// Scrolls to `share` of the way down.
    fn scroll_to(card: &Entity<UpNextCard>, share: f32, cx: &mut gpui::VisualTestContext) {
        card.update(cx, |card, cx| {
            let y = -card.scroll.max_offset().y * share;
            card.scroll.set_offset(gpui::point(px(0.), y));
            cx.notify();
        });
        cx.run_until_parked();
    }

    /// Where a row is, built or not.
    fn place(card: &Entity<UpNextCard>, index: usize, cx: &gpui::VisualTestContext) -> Pixels {
        let (rows, _) = card.read_with(cx, |card, _| card.drawn.rows.get());
        rows.top() + rows.size.height * index as f32 / f32::from(SONGS)
    }

    /// Where a row is drawn, which must be in sight.
    fn row(card: &Entity<UpNextCard>, index: usize, cx: &gpui::VisualTestContext) -> Point<Pixels> {
        let y = place(card, index, cx) + px(ROW / 2.);
        card.read_with(cx, |card, _| {
            let at = gpui::point(card.scroll.bounds().center().x, y);
            assert!(card.scroll.bounds().contains(&at), "row {index} is hidden");
            at
        })
    }

    /// The rows built, and where each is.
    fn built(cx: &mut gpui::VisualTestContext) -> Vec<(usize, Bounds<Pixels>)> {
        (0..SONGS.into())
            .filter_map(|index| {
                let name: &'static str = Box::leak(format!("entry-{index}").into_boxed_str());
                cx.debug_bounds(name).map(|bounds| (index, bounds))
            })
            .collect()
    }

    /// The row the keys are in.
    fn focused(card: &Entity<UpNextCard>, cx: &gpui::VisualTestContext) -> Option<usize> {
        card.read_with(cx, |card, _| {
            let held = card.revealed.borrow();
            held.as_ref().and(card.drawn.focused.get())
        })
    }

    /// Presses Tab, or Shift-Tab, until the keys are in another row.
    fn step(
        card: &Entity<UpNextCard>,
        back: bool,
        cx: &mut gpui::VisualTestContext,
    ) -> Option<usize> {
        let from = focused(card, cx);
        for _ in 0..10 {
            cx.update(|window, cx| match back {
                true => window.focus_prev(cx),
                false => window.focus_next(cx),
            });
            settle(cx);
            if focused(card, cx) != from {
                break;
            }
        }
        focused(card, cx)
    }

    /// Picks up what is at `from` and carries it to `to`.
    fn carry_to(from: Point<Pixels>, to: Point<Pixels>, cx: &mut gpui::VisualTestContext) {
        let none = gpui::Modifiers::none();
        cx.simulate_mouse_down(from, MouseButton::Left, none);
        for at in [from + gpui::point(px(0.), px(12.)), to] {
            cx.simulate_mouse_move(at, MouseButton::Left, none);
            cx.run_until_parked();
        }
    }

    fn order(player: &Entity<Player>, cx: &gpui::VisualTestContext) -> Vec<QueueEntry> {
        player.read_with(cx, |player, _| {
            let up_next = player.up_next.as_ref();
            up_next.map_or_else(Vec::new, |up_next| up_next.entries.clone())
        })
    }

    #[gpui::test]
    fn scrolled_list_takes_a_drop_down_to_its_end(cx: &mut gpui::TestAppContext) {
        let (player, card, cx) = long_card(cx);
        scroll_to(&card, 1., cx);
        let below_last = row(&card, 149, cx) + gpui::point(px(0.), px(8.));
        carry_to(row(&card, 144, cx), below_last, cx);
        cx.simulate_mouse_up(below_last, MouseButton::Left, gpui::Modifiers::none());
        assert_eq!(
            order(&player, cx).last().map(|last| last.entry_id),
            Some(entry(145).entry_id)
        );
    }

    #[gpui::test]
    fn drop_goes_to_the_row_scrolled_under_a_still_pointer(cx: &mut gpui::TestAppContext) {
        let (player, card, cx) = long_card(cx);
        let at = row(&card, 4, cx);
        carry_to(row(&card, 1, cx), at, cx);
        scroll_to(&card, 1., cx);
        settle(cx);
        // The line shows where it goes before it is let go.
        let shown = card.read_with(cx, |card, _| card.target);
        let under = built(cx).into_iter().find(|(_, row)| row.contains(&at));
        let there = under.map(|(index, row)| Target::Row {
            index,
            after: at.y > row.center().y,
        });
        assert!(
            there.is_some() && shown == there,
            "{shown:?}, not {there:?}"
        );
        cx.simulate_mouse_up(at, MouseButton::Left, gpui::Modifiers::none());
        let moved = order(&player, cx)
            .iter()
            .position(|one| one.entry_id == entry(2).entry_id);
        // It was above, so the rows down to where it goes have moved up one.
        let landed = there.map(|to| match to {
            Target::Row { index, after } => index - usize::from(!after),
            Target::End => usize::from(SONGS) - 1,
        });
        assert_eq!(moved, landed);
    }

    #[gpui::test]
    fn drop_goes_before_or_after_the_middle_of_a_row(cx: &mut gpui::TestAppContext) {
        let (_, card, cx) = long_card(cx);
        for scale in [1., 1.25, 1.5, 2.] {
            cx.simulate_scale_factor_change(scale);
            let pixel = px(1. / scale);
            // Down pixel by pixel, for every fraction the list's top can have.
            for down in (0..12).chain(4_000..4_008) {
                card.update(cx, |card, cx| {
                    let y = -pixel * down as f32;
                    card.scroll.set_offset(gpui::point(px(0.), y));
                    cx.notify();
                });
                cx.run_until_parked();
                let sight = card.read_with(cx, |card, _| card.scroll.bounds());
                let rows = built(cx);
                for (_, row) in &rows {
                    let middle = row.center().y;
                    let edges = [row.top(), row.bottom() - pixel];
                    let about = [middle - pixel, middle, middle + pixel];
                    for y in edges.into_iter().chain(about) {
                        let at = gpui::point(row.center().x, y);
                        if !sight.contains(&at) {
                            continue;
                        }
                        // By the rows as they are drawn.
                        let under = rows.iter().find(|(_, row)| row.contains(&at));
                        let there = under.map(|(index, row)| Target::Row {
                            index: *index,
                            after: y > row.center().y,
                        });
                        let target = cx.update(|window, cx| {
                            card.update(cx, |card, cx| {
                                card.aim(at, window, cx);
                                card.target
                            })
                        });
                        assert!(there.is_some(), "no row at {y}");
                        assert_eq!(target, there, "scale {scale}, {down} down, at {y}");
                    }
                }
            }
        }
    }

    #[gpui::test]
    fn rows_out_of_sight_leave_their_space(cx: &mut gpui::TestAppContext) {
        let (_, card, cx) = long_card(cx);
        for scale in [1., 1.25, 1.5, 2.] {
            cx.simulate_scale_factor_change(scale);
            let tall = cx.update(|window, _| window.pixel_snap(px(ROW)));
            for share in [0., 0.37, 1.] {
                scroll_to(&card, share, cx);
                settle(cx);
                let sight = card.read_with(cx, |card, _| card.scroll.bounds());
                let shown = built(cx);
                assert!(shown.len() < 30, "{} rows built", shown.len());
                for index in 0..usize::from(SONGS) {
                    let top = place(&card, index, cx);
                    let drawn = shown.iter().find(|(at, _)| *at == index);
                    let hidden = top + tall <= sight.top() || top >= sight.bottom();
                    assert!(
                        drawn.is_some() || hidden,
                        "{scale}, {share}: no row {index}"
                    );
                    if let Some((_, row)) = drawn {
                        let off = f32::from(row.top() - top).abs();
                        assert!(off < 0.01, "{scale}, {share}: row {index} is {off} off");
                        assert_eq!(row.size.height, tall);
                    }
                }
            }
        }
    }

    #[gpui::test]
    fn keys_reach_every_row_in_order(cx: &mut gpui::TestAppContext) {
        let (_, card, cx) = long_card(cx);
        let songs = usize::from(SONGS);
        for index in 0..songs {
            assert_eq!(step(&card, false, cx), Some(index));
            row(&card, index, cx);
        }
        // Past the last row the keys leave the list, and come back to it.
        assert_eq!(step(&card, false, cx), None);
        for index in (0..songs).rev() {
            assert_eq!(step(&card, true, cx), Some(index));
            row(&card, index, cx);
        }
    }

    #[gpui::test]
    fn keys_go_on_from_a_row_scrolled_away(cx: &mut gpui::TestAppContext) {
        let (_, card, cx) = long_card(cx);
        for index in 0..=5 {
            assert_eq!(step(&card, false, cx), Some(index));
        }
        for (back, next) in [(false, 6), (true, 5)] {
            scroll_to(&card, 1., cx);
            settle(cx);
            assert_eq!(step(&card, back, cx), Some(next));
            row(&card, next, cx);
        }
    }

    #[gpui::test]
    fn list_cut_short_shows_what_is_left_at_once(cx: &mut gpui::TestAppContext) {
        let (player, card, cx) = long_card(cx);
        scroll_to(&card, 1., cx);
        player.update(cx, |player, cx| {
            if let Some(up_next) = &mut player.up_next {
                up_next.entries.truncate(6);
                up_next.total = 6;
            }
            cx.notify();
        });
        // In the one frame that draws it: a second would hide a gap in the first.
        cx.run_until_parked();
        let shown: Vec<usize> = built(cx).into_iter().map(|(index, _)| index).collect();
        assert_eq!(shown, [0, 1, 2, 3, 4, 5]);
    }

    #[gpui::test]
    fn star_pointed_at_in_a_row_that_went_is_let_go(cx: &mut gpui::TestAppContext) {
        let _runtime = crate::net::rt().enter();
        let (player, card, cx) = long_card(cx);
        let (send, _calls) = tokio::sync::mpsc::channel(8);
        let (_answers, receive) = tokio::sync::mpsc::channel(8);
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let net = Arc::new(crate::net::Net::satellite(client, true));
        let link = card.read_with(cx, |card, _| card.link.clone());
        link.update(cx, |_, cx| cx.emit(LinkEvent::Restated(net)));
        let songs = (1..=SONGS).map(|id| {
            let mut song = entry(id);
            song.track.recording_id = Some(Id::from_bytes([id; 16]).into());
            song.track.rating = Some(40);
            song
        });
        player.update(cx, |player, cx| {
            player.up_next = Some(crate::player::UpNext {
                revision: 5,
                ratings_revision: 1,
                total: SONGS.into(),
                entries: songs.collect(),
            });
            cx.notify();
        });
        cx.run_until_parked();
        assert!(player.read_with(cx, |player, _| player.can_rate()));

        // A row whose middle is where the space under the last one comes, and
        // along it to its fourth star.
        let none = gpui::Modifiers::none();
        let sight = card.read_with(cx, |card, _| card.scroll.bounds());
        let y = sight.bottom() - px(6.);
        let below = built(cx).into_iter().map(|(_, row)| row.center().y - y);
        let down = below
            .filter(|down| *down >= px(0.))
            .fold(px(ROW), Pixels::min);
        let lined_up = |cx: &mut gpui::VisualTestContext| {
            card.update(cx, |card, cx| {
                card.scroll.set_offset(gpui::point(px(0.), -down));
                cx.notify();
            });
            cx.run_until_parked();
        };
        lined_up(cx);
        let star = |cx: &gpui::VisualTestContext| card.read_with(cx, |card, _| card.star);
        let mut at = gpui::point(sight.left() + px(20.), y);
        while star(cx).is_none_or(|(_, star)| star != 4) && at.x < sight.right() {
            at.x += px(2.);
            cx.simulate_mouse_move(at, None, none);
            cx.run_until_parked();
        }
        assert!(matches!(star(cx), Some((_, 4))), "{:?}", star(cx));
        scroll_to(&card, 1., cx);
        cx.simulate_mouse_move(gpui::point(px(5.), px(5.)), None, none);
        lined_up(cx);
        cx.simulate_mouse_move(gpui::point(sight.left() + px(80.), y), None, none);
        cx.run_until_parked();
        let (hovered, star) = card.read_with(cx, |card, _| (card.hovered, card.star));
        assert!(hovered.is_some(), "the pointer is back on the row");
        assert_eq!(star, None);
    }

    #[gpui::test]
    fn row_scrolled_from_under_the_pointer_is_let_go(cx: &mut gpui::TestAppContext) {
        let (_, card, cx) = long_card(cx);
        let none = gpui::Modifiers::none();
        // Where the space under the last row comes, so no other row takes over.
        let sight = card.read_with(cx, |card, _| card.scroll.bounds());
        let at = gpui::point(sight.center().x, sight.bottom() - px(6.));
        cx.simulate_mouse_move(at, None, none);
        assert!(card.read_with(cx, |card, _| card.hovered.is_some()));
        scroll_to(&card, 1., cx);
        cx.simulate_mouse_move(gpui::point(px(5.), px(5.)), None, none);
        scroll_to(&card, 0., cx);
        assert_eq!(card.read_with(cx, |card, _| card.hovered), None);
    }

    #[gpui::test]
    fn snapshot_changes_on_optimistic_queue_move(cx: &mut gpui::TestAppContext) {
        let link = cx.update(crate::link::unlinked);
        let player = cx.new(|cx| Player::unheard(&link, cx));
        let mut e1 = entry(1);
        let mut e2 = entry(2);
        e1.track.duration_ms = Some(180_000);
        e2.track.duration_ms = Some(180_000);
        let e2_id = e2.entry_id;
        let before = player.update(cx, |player, _| {
            player.up_next = Some(crate::player::UpNext {
                revision: 4,
                ratings_revision: 1,
                total: 2,
                entries: vec![e1, e2],
            });
            CardSnapshot::of(player)
        });
        let after = player.update(cx, |player, cx| {
            player.move_entries(vec![e2_id.into()], QueuePlace::Next, cx);
            CardSnapshot::of(player)
        });
        assert_ne!(before, after);
    }

    #[gpui::test]
    fn read_retries_queued_art_when_queue_revision_is_unchanged(cx: &mut gpui::TestAppContext) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        cx.executor().allow_parking();
        let rt = crate::net::rt();
        let requests = Arc::new(AtomicUsize::new(0));
        let server_requests = Arc::clone(&requests);
        let address = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.ok()?;
            let addr = listener.local_addr().ok()?;
            tokio::spawn(async move {
                let mut body = Vec::new();
                let img = image::RgbImage::from_pixel(32, 32, image::Rgb([40, 80, 120]));
                let _ = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut body, 90)
                    .encode_image(&img);
                while let Ok((mut stream, _)) = listener.accept().await {
                    let reqs = Arc::clone(&server_requests);
                    let body = body.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        let attempt = reqs.fetch_add(1, Ordering::SeqCst);
                        let reply = if attempt == 0 {
                            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n"
                                .to_owned()
                        } else {
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                        };
                        let _ = stream.write_all(reply.as_bytes()).await;
                        if attempt > 0 {
                            let _ = stream.write_all(&body).await;
                        }
                    });
                }
            });
            Some(addr)
        });
        assert!(address.is_some(), "art test server failed to bind");
        let Some(address) = address else { return };

        let art = Id::from_bytes([77; 16]);
        let mut queued = entry(1);
        queued.track.image_id = Some(art.into());

        let (send, _calls) = tokio::sync::mpsc::channel::<String>(16);
        let (_answer, receive) = tokio::sync::mpsc::channel(16);
        let _guard = rt.enter();
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let net = Arc::new(crate::net::Net::satellite(client, true).with_art(address, vec![88]));
        let link = cx.update(crate::link::unlinked);
        link.update(cx, |link, cx| {
            link.state = crate::link::State::Connected(Arc::clone(&net));
            cx.notify();
        });
        let player = cx.new(|cx| Player::unheard(&link, cx));
        player.update(cx, |player, _| {
            player.up_next = Some(crate::player::UpNext {
                revision: 9,
                ratings_revision: 1,
                total: 1,
                entries: vec![queued],
            });
        });
        let card = cx.new(|cx| UpNextCard::new(link.clone(), player.clone(), cx));
        // Wait for the initial 503 failure to finish.
        let deadline = Instant::now() + Duration::from_secs(10);
        while card.read_with(cx, |card, _| {
            requests.load(Ordering::SeqCst) < 1 || card.covers.has_in_flight()
        }) {
            assert!(Instant::now() < deadline, "initial fetch did not finish");
            cx.run_until_parked();
            // sleep: yield to Tokio background server for the 503 response.
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!card.read_with(cx, |card, _| card.covers.contains(art, 88)));

        // Simulate retry timer firing with an unchanged queue revision/entries.
        card.update(cx, |card, cx| {
            card.covers.reset_retries();
            card.read(cx);
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !card.read_with(cx, |card, _| card.covers.contains(art, 88)) {
            assert!(
                Instant::now() < deadline,
                "queued cover was not retried on unchanged queue"
            );
            cx.run_until_parked();
            // sleep: yield to Tokio background server for the 200 retry response.
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }
}
