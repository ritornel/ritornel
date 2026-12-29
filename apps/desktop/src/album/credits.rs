//! Who made the album, under everything else on its page ("Album and artist
//! pages" in docs/internals/desktop.md): which album it was matched to, the
//! people under each heading in a grid, and where the credits are from.
//!
//! The server has merged, ordered and worded all of it, so this shows it as it
//! came. What is folded is decided here.

use std::sync::Arc;

use gpui::{
    Context, Div, InteractiveElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Task, canvas, div, prelude::FluentBuilder, px,
};
use ritornel_client::Error;
use ritornel_contract::methods::{
    AlbumsCredits, IdentificationChoose, IdentificationCompare, IdentificationRefuse,
    IdentificationUndo, Method,
};
use ritornel_contract::{
    AlbumCredits, AlbumGetParams, AlbumPage, ArtworkSource, CommandId, CreditEntry, CreditState,
    DecisionId, Identification, IdentificationChooseParams, IdentificationRefuseParams,
    IdentificationUndoParams, ImageId, MatchState, NamedId, ReleaseId,
};
use ritornel_ui::InteractiveExt as _;
use unicode_segmentation::UnicodeSegmentation;

use super::Album;
use crate::button::{Button, Role};
use crate::theme;
use crate::words::credits::{self as words, Printed};

/// The least width of an entry, and the gaps between entries: three fit across
/// the page in a window of 1,100 points, and four in one of 1,400.
const ENTRY: f32 = 288.;
const PORTRAIT: f32 = 56.;
const ACROSS: f32 = 24.;
const DOWN: f32 = 20.;
const MOST_ACROSS: usize = 4;
/// How many rows a heading has before it is opened.
const ROWS: usize = 2;
/// A compact button's padding, for its words to line up with the page.
const PAD: f32 = theme::space::LG;

/// The credits of an album's page, and what is open of them.
#[derive(Default)]
pub(super) struct Credits {
    /// The last answer. It stays when a later read fails.
    answer: Option<AlbumCredits>,
    /// The answer as it is shown, while it is about the release that the page
    /// shows. A group can be set to show another between two reads.
    shown: Option<Shown>,
    reading: Option<Task<()>>,
    /// Changes during a read share one follow-up after its answer is shown.
    again: bool,
    /// Whether the credits are to be read at the next chance: something changed
    /// while nothing could be read, or the last read failed.
    missed: bool,
    /// The headings that show everybody, by their words.
    open: Vec<&'static str>,
    /// Whether the headings of less interest are open.
    later: bool,
    /// The listener's word about the match, on its way to the server.
    deciding: Option<Task<()>>,
    /// The refusal made here, while it stands and no other match has come.
    removed: Option<Removed>,
    trouble: Option<Trouble>,
}

/// An answer of `albums.credits` in the words that the page says it in.
struct Shown {
    /// Whether it is about other tracks than the page lists. The match may then
    /// be of files that the listener has not been shown, and is not to be refused.
    stale: bool,
    matched: Option<Match>,
    sections: Vec<Section>,
    left_out: Option<SharedString>,
    state: Option<SharedString>,
    sources: Vec<Source>,
    portrait_sources: Vec<ArtworkSource>,
    /// Whether Discogs is among the sources.
    discogs: bool,
}

/// The match that is in force.
struct Match {
    how: &'static str,
    title: SharedString,
    facts: SharedString,
    link: Option<String>,
    /// Which match it is, when the service has an ID for it.
    named: Option<Named>,
    /// The row that the listener was shown.
    seen: String,
}

/// A match of a release: what refusing it names.
#[derive(Clone, PartialEq)]
struct Named {
    release: ReleaseId,
    id: NamedId,
}

/// A match that was refused here.
#[derive(Clone, Copy, PartialEq)]
struct Removed {
    release: ReleaseId,
    decision: DecisionId,
}

/// What the listener last asked for, when the server did not do it.
struct Trouble {
    about: Subject,
    words: SharedString,
}

#[derive(Clone, PartialEq)]
enum Subject {
    Match(Named),
    Refusal(Removed),
    Album(ReleaseId),
}

struct Section {
    heading: &'static str,
    later: bool,
    entries: Vec<Entry>,
}

struct Entry {
    image_id: Option<ImageId>,
    initials: SharedString,
    name: SharedString,
    roles: SharedString,
    coverage: Option<SharedString>,
}

struct Source {
    name: SharedString,
    page: Option<String>,
}

impl Match {
    fn of(answer: &AlbumCredits) -> Option<Self> {
        let row = &answer.identification;
        let how = words::how(&row.outcome)?;
        let matched = row.matched.as_ref()?;
        let named = |id: &ritornel_contract::ExternalId| Named {
            release: answer.release_id,
            id: id.clone().into(),
        };
        Some(Self {
            how,
            title: matched.title.clone().into(),
            facts: words::facts(matched).into(),
            link: matched.link.clone(),
            named: matched.id().map(named),
            seen: row.seen.clone(),
        })
    }
}

impl Entry {
    fn of(entry: &CreditEntry, printed: &Printed) -> Self {
        Self {
            image_id: entry.image_id,
            initials: initials(&entry.name).into(),
            name: entry.name.clone().into(),
            roles: words::roles(entry, printed).into(),
            coverage: words::coverage(entry, printed).map(Into::into),
        }
    }
}

impl Shown {
    fn of(answer: &AlbumCredits, tracks: &[ritornel_contract::TrackRow]) -> Self {
        // Who is on which tracks is no use for other tracks than the page has.
        let printed = Printed::of(&answer.track_ids, tracks);
        let matched = Match::of(answer);
        // An answer without sections names no tracks, and only counts them. Both
        // the count and the page have those whose files are missing.
        let stale = if answer.sections.is_empty() {
            let release = answer.identification.release.as_ref();
            let count = release.map(|of| of.track_count as usize);
            (matched.is_some() || answer.identification.state.is_some())
                && count != Some(tracks.len())
        } else {
            printed.is_none()
        };
        let sections = printed.as_ref().map_or_else(Vec::new, |printed| {
            let section = |of: &ritornel_contract::CreditSection| {
                Some(Section {
                    heading: words::heading(&of.heading)?,
                    later: of.secondary,
                    entries: of.entries.iter().map(|e| Entry::of(e, printed)).collect(),
                })
            };
            answer.sections.iter().filter_map(section).collect()
        });
        let looking = (stale && matched.is_some()).then(|| words::LOOKING.to_owned());
        let fetched = || {
            let providers = answer.providers.iter();
            providers.filter(|of| of.state == CreditState::Fetched)
        };
        Self {
            stale,
            sections,
            left_out: words::left_out(answer.more_entries)
                .filter(|_| !stale)
                .map(Into::into),
            state: words::states(&answer.providers).or(looking).map(Into::into),
            portrait_sources: answer.portrait_sources.clone(),
            sources: fetched()
                .map(|of| Source {
                    name: of.name.clone().into(),
                    page: of.pages.first().map(|page| page.url.clone()),
                })
                .collect(),
            discogs: fetched().any(|of| of.key == "discogs"),
            matched,
        }
    }

    fn has_credits(&self) -> bool {
        !self.sections.is_empty() || self.left_out.is_some()
    }

    fn is_empty(&self) -> bool {
        self.matched.is_none() && !self.has_credits() && self.state.is_none()
    }

    /// Whether the later headings wait behind one link, and how many entries
    /// they have. Alone, they are shown at once.
    fn folded_later(&self) -> Option<usize> {
        let later = self.sections.iter().filter(|section| section.later);
        let count = later.map(|section| section.entries.len()).sum();
        let first = self.sections.iter().any(|section| !section.later);
        (first && count > 0).then_some(count)
    }
}

/// How many entries fit across `width` points.
fn columns(width: f32) -> usize {
    (((width + ACROSS) / (ENTRY + ACROSS)) as usize).clamp(1, MOST_ACROSS)
}

/// How many of a first heading's `count` entries show, and what the button
/// beside it says when there is one.
fn fold(count: usize, columns: usize, open: bool) -> (usize, Option<String>) {
    let limit = ROWS * columns;
    if count <= limit {
        (count, None)
    } else if open {
        (count, Some(words::SHOW_LESS.to_owned()))
    } else {
        (limit, Some(words::show_all(count)))
    }
}

/// What stands between two things on a line.
fn dot() -> Div {
    div().text_color(theme::faint()).child("\u{a0}·\u{a0}")
}

/// A name that opens its page in the browser, or only the name without one. The
/// address comes from a service, and only one of the web is a page.
fn linked(id: impl Into<gpui::ElementId>, name: SharedString, page: Option<String>) -> Div {
    let is_web = |url: &String| url.starts_with("https://") || url.starts_with("http://");
    let Some(page) = page.filter(is_web) else {
        return div().child(name);
    };
    let selector = name.clone();
    div().child(ritornel_ui::reveal_focus(
        div()
            .id(id)
            .debug_selector(move || format!("page-{selector}"))
            .rounded(px(4.))
            .keyboard_button(name.clone(), theme::focus_ring())
            .hover(|style| style.underline())
            .active(theme::pressed)
            .on_click(move |_, _, cx| cx.open_url(&page))
            .child(name),
    ))
}

/// Use the first and last words, keeping combining marks with their letter.
fn initials(name: &str) -> String {
    fn letter(word: &str) -> Option<&str> {
        word.graphemes(true)
            .find(|g| g.chars().any(char::is_alphanumeric))
    }
    let mut words = name.split_whitespace();
    let Some(first) = words.find_map(letter) else {
        return "?".into();
    };
    let upper = |g: &str| {
        let upper = g.to_uppercase();
        if upper.graphemes(true).count() == 1 {
            upper
        } else {
            g.to_owned()
        }
    };
    let mut letters = upper(first);
    // A trailing disambiguator such as "(2)" is not part of the name.
    if let Some(last) = words
        .rev()
        .filter(|word| !word.starts_with('('))
        .find_map(letter)
    {
        letters.push_str(&upper(last));
    }
    letters
}

fn person(entry: &Entry, width: f32, portrait: Div) -> Div {
    let selector = entry.name.clone();
    let words = div()
        .flex_1()
        .min_w_0()
        .min_h(px(PORTRAIT))
        .flex()
        .justify_center()
        .flex_col()
        .gap(px(2.))
        .text_size(px(theme::text::LABEL))
        .line_height(px(17.))
        .text_color(theme::dim())
        .child(
            div()
                .text_size(px(theme::text::ROW_TITLE))
                .line_height(px(19.))
                .font_weight(theme::text::WEIGHT_MEDIUM)
                .text_color(theme::ink())
                .child(entry.name.clone()),
        )
        .when(!entry.roles.is_empty(), |person| {
            person.child(div().child(entry.roles.clone()))
        })
        .children(entry.coverage.clone().map(|coverage| div().child(coverage)));
    div()
        .debug_selector(move || format!("credit-{selector}"))
        .w(px(width))
        .flex_none()
        .flex()
        .items_start()
        .gap(px(theme::space::LG))
        .child(portrait)
        .child(words)
}

/// Start a few rows before the circle scrolls into view, in either direction.
fn load_when_near(id: ImageId, pixels: u32, cx: &Context<Album>) -> gpui::Canvas<()> {
    let page = cx.weak_entity();
    canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| {
            let mut view = window.content_mask().bounds;
            let ahead = px(360.);
            view.origin.y -= ahead;
            view.size.height += ahead * 2.;
            if !bounds.intersects(&view) {
                return;
            }
            let _ = page.update(cx, |page, cx| {
                if page.freshness.is_shown() {
                    page.portraits
                        .fetch(&page.net, id.into(), pixels, cx, |p| &mut p.portraits);
                }
            });
        },
    )
    .absolute()
    .size_full()
}

#[derive(Clone, Copy)]
struct Grid<'a> {
    columns: usize,
    entry_width: f32,
    pixels: u32,
    window: &'a gpui::Window,
    still: bool,
}

impl Album {
    fn portrait(&self, entry: &Entry, grid: Grid<'_>, cx: &Context<Self>) -> Div {
        let mut circle = div()
            .relative()
            .size(px(PORTRAIT))
            .rounded_full()
            .flex_shrink_0();
        let name = entry.name.clone();
        let initials = || {
            div()
                .size_full()
                .rounded_full()
                .bg(theme::surf())
                .border_1()
                .border_color(theme::line())
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(theme::text::SUB_HEADING))
                .font_weight(theme::text::WEIGHT_MEDIUM)
                .text_color(theme::dim())
                .child(entry.initials.clone())
        };
        if let Some(id) = entry.image_id {
            let art = id.into();
            let image = self.portraits.peek(art, grid.pixels);
            if image.is_none() {
                circle = circle.child(load_when_near(id, grid.pixels, cx));
            }
            if let Some(image) = image.or_else(|| self.portraits.get_any(art)) {
                let opacity = self
                    .portraits
                    .arrived(art, grid.pixels)
                    .filter(|_| !grid.still)
                    .map_or(1., super::picture_opacity);
                if opacity < 1. {
                    grid.window.request_animation_frame();
                    circle = circle.child(initials());
                }
                return circle
                    .debug_selector(move || format!("portrait-{name}"))
                    .child(theme::art_image(image, PORTRAIT, PORTRAIT / 2., opacity))
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded_full()
                            .border_1()
                            .border_color(theme::on_media::art_edge()),
                    );
            }
        }
        circle
            .debug_selector(move || format!("initials-{name}"))
            .child(initials())
    }

    /// The people under one heading, in rows across the grid.
    fn grid(&self, entries: &[Entry], grid: Grid<'_>, cx: &Context<Self>) -> Div {
        let rows = entries.chunks(grid.columns).map(|row| {
            let people = row
                .iter()
                .map(|entry| person(entry, grid.entry_width, self.portrait(entry, grid, cx)));
            div().flex().items_start().gap(px(ACROSS)).children(people)
        });
        div().flex().flex_col().gap(px(DOWN)).children(rows)
    }

    /// Reads the credits again. While the page is behind another, or the server
    /// is being told about the match, it is kept for afterwards.
    pub(super) fn read_credits(&mut self, cx: &mut Context<Self>) {
        if self.credits.reading.is_some() {
            self.credits.again = true;
            return;
        }
        self.credits.missed = !self.freshness.is_shown() || self.deciding();
        if self.credits.missed {
            return;
        }
        if self.net.predates::<AlbumsCredits>() {
            self.credits = Credits::default();
            self.portraits.reset(None, cx);
            return;
        }
        let client = Arc::clone(&self.net.client);
        let params = AlbumGetParams { album: self.album };
        let read = self
            .net
            .rt()
            .spawn(async move { client.call::<AlbumsCredits>(&params).await });
        self.credits.reading = Some(cx.spawn(async move |page, cx| {
            let answer = read.await;
            let _ = page.update(cx, |page, cx| {
                page.credits.reading = None;
                let again = std::mem::take(&mut page.credits.again);
                if let Ok(Ok(answer)) = answer {
                    page.credits.answer = Some(answer);
                    page.arrange_credits(cx);
                } else if !again {
                    // What is shown stays as it was, until the next visit.
                    page.credits.missed = true;
                }
                if again {
                    page.read_credits(cx);
                }
                cx.notify();
            });
        }));
    }

    /// The page shown again, or put behind another.
    pub(super) fn credits_seen(&mut self, seen: bool, cx: &mut Context<Self>) {
        if !seen {
            self.credits.trouble = None;
        } else if self.credits.missed {
            self.read_credits(cx);
        }
    }

    /// Works out what is shown, once the album or its credits were read.
    pub(super) fn arrange_credits(&mut self, cx: &mut gpui::App) {
        if let Some(page) = &self.page {
            self.credits.arrange(page);
            let Some(shown) = self.credits.shown.as_ref().filter(|shown| !shown.stale) else {
                return;
            };
            let keep = shown
                .sections
                .iter()
                .flat_map(|section| &section.entries)
                .filter_map(|entry| entry.image_id.map(Into::into))
                .collect();
            self.portraits.set_protected(keep, cx);
        }
    }

    pub(super) fn identification(&self) -> Option<&Identification> {
        let answer = self.credits.answer.as_ref()?;
        let row = &answer.identification;
        (self.page.as_ref()?.release_id == answer.release_id
            && row.release_id == answer.release_id
            && row.state.is_some()
            && !self.net.predates::<IdentificationCompare>())
        .then_some(row)
    }

    pub(super) fn deciding(&self) -> bool {
        self.credits.deciding.is_some()
    }

    pub(super) fn can_pick(&self, release: ReleaseId) -> bool {
        self.net.changes_library
            && !self.deciding()
            && self.credits.shown.as_ref().is_some_and(|of| !of.stale)
            && self
                .identification()
                .is_some_and(|of| of.release_id == release)
    }

    pub(super) fn pick(&mut self, refuse: bool, cx: &mut Context<Self>) {
        let Some(sheet) = &self.identify else { return };
        let release = sheet.release;
        if !self.can_pick(release) {
            return;
        }
        let Some((id, mode, can_refuse)) = sheet.choice() else {
            return;
        };
        let seen = sheet.seen.clone();
        let named = Named { release, id };
        let about = Subject::Album(release);
        if refuse {
            if can_refuse {
                self.refuse(named, seen, about, cx);
            }
        } else {
            self.decide::<IdentificationChoose>(
                about,
                |command_id| IdentificationChooseParams {
                    command_id,
                    release_id: release,
                    named: named.id,
                    seen,
                    mode,
                },
                |credits, _| {
                    credits.answer = None;
                    credits.removed = None;
                },
                words::identify_error,
                cx,
            );
        }
    }

    /// The match is not this album.
    fn refuse_match(&mut self, cx: &mut Context<Self>) {
        let shown = self.credits.shown.as_ref().filter(|of| !of.stale);
        let Some(matched) = shown.and_then(|of| of.matched.as_ref()) else {
            return;
        };
        let Some(named) = matched.named.clone() else {
            return;
        };
        self.refuse(
            named.clone(),
            matched.seen.clone(),
            Subject::Match(named),
            cx,
        );
    }

    fn refuse(&mut self, named: Named, seen: String, about: Subject, cx: &mut Context<Self>) {
        let Named { release, id } = named;
        self.decide::<IdentificationRefuse>(
            about,
            |command_id| IdentificationRefuseParams {
                command_id,
                release_id: release,
                seen,
                named: id,
            },
            move |credits, done| {
                let decision = done.decision_id;
                credits.removed = Some(Removed { release, decision });
                // What is known of the release has the match.
                credits.answer = None;
            },
            words::not_removed,
            cx,
        );
    }

    fn undo_choice(&mut self, release: ReleaseId, decision: DecisionId, cx: &mut Context<Self>) {
        if !self.can_pick(release)
            || self.identification().and_then(|row| row.choice_decision_id) != Some(decision)
        {
            return;
        }
        self.decide::<IdentificationUndo>(
            Subject::Album(release),
            |command_id| IdentificationUndoParams {
                command_id,
                decision_id: decision,
            },
            |credits, _| credits.answer = None,
            words::not_undone,
            cx,
        );
    }

    /// Takes the refusal back. The match does not return with it: the hub looks
    /// for the album again, if it looks albums up.
    fn undo_refusal(&mut self, removed: Removed, cx: &mut Context<Self>) {
        if self.credits.removed != Some(removed)
            || self.page.as_ref().map(|p| p.release_id) != Some(removed.release)
        {
            return;
        }
        self.decide::<IdentificationUndo>(
            Subject::Refusal(removed),
            |command_id| IdentificationUndoParams {
                command_id,
                decision_id: removed.decision,
            },
            |credits, _| credits.removed = None,
            words::not_undone,
            cx,
        );
    }

    /// Tells the server about the match, one thing at a time, and then reads
    /// what it has made of it. A read that is under way may be from before, so
    /// it is let go.
    fn decide<M: Method>(
        &mut self,
        about: Subject,
        params: impl FnOnce(CommandId) -> M::Params,
        done: impl FnOnce(&mut Credits, M::Result) + 'static,
        failed: fn(&Error) -> String,
        cx: &mut Context<Self>,
    ) where
        M::Params: Send + Sync + 'static,
        M::Result: Send + 'static,
    {
        if self.deciding()
            || !self.net.changes_library
            || self.credits.shown.as_ref().is_some_and(|shown| shown.stale)
        {
            return;
        }
        self.credits.trouble = None;
        cx.notify();
        let trouble = move |error: &Error| {
            let words = failed(error).into();
            Some(Trouble { about, words })
        };
        let params = match ritornel_client::idempotency_key() {
            Ok(key) => params(key.into()),
            Err(error) => {
                self.credits.trouble = trouble(&error);
                return;
            }
        };
        self.credits.drop_read();
        let client = Arc::clone(&self.net.client);
        let told = self
            .net
            .rt()
            .spawn(async move { client.call::<M>(&params).await });
        self.credits.deciding = Some(cx.spawn(async move |page, cx| {
            let answer = told.await;
            let answer = answer.unwrap_or_else(|join| Err(Error::Transport(join.to_string())));
            let _ = page.update(cx, |page, cx| {
                page.credits.deciding = None;
                page.drop_identify(cx);
                match answer {
                    Ok(answer) => done(&mut page.credits, answer),
                    Err(error) => page.credits.trouble = trouble(&error),
                }
                page.arrange_credits(cx);
                page.read_credits(cx);
                cx.notify();
            });
        }));
    }

    /// A new hub always has a match line, even while the first read is pending.
    pub(super) fn credits_section(
        &mut self,
        page: &AlbumPage,
        width: f32,
        window: &gpui::Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let pixels = (PORTRAIT * window.scale_factor()).ceil() as u32;
        self.portraits.set_sizes(&[pixels]);
        let shown = self.credits.shown.as_ref();
        let shown = shown.filter(|shown| !shown.is_empty());
        let removed = self.credits.removed;
        let removed = removed.filter(|of| of.release == page.release_id);
        let awaiting =
            self.credits.answer.is_none() && self.net.client.can::<IdentificationCompare>();
        if shown.is_none() && removed.is_none() && self.identification().is_none() && !awaiting {
            return None;
        }
        let columns = columns(width);
        let gaps = (columns - 1) as f32 * ACROSS;
        let grid = Grid {
            columns,
            entry_width: ((width - gaps) / columns as f32).floor(),
            pixels,
            window,
            still: crate::platform::reduce_motion(),
        };
        Some(
            div()
                .debug_selector(|| "credits".into())
                .mt(px(48.))
                .pt(px(26.))
                .border_t_1()
                .border_color(theme::line())
                .child(theme::text::PANEL_TITLE.tracked(words::TITLE, theme::ink()))
                .child(self.match_line(removed, cx))
                .children(shown.map(|shown| self.credited(shown, grid, cx))),
        )
    }

    /// Which album it was matched to, how, and the way to say that it is
    /// another, or to take that back.
    fn match_line(&self, removed: Option<Removed>, cx: &mut Context<Self>) -> Div {
        let credits = &self.credits;
        let may_change = self.net.changes_library;
        let row = self.identification();
        let stale = credits.shown.as_ref().is_some_and(|of| of.stale);
        let line = div()
            .mt(px(2.))
            .flex()
            .flex_wrap()
            .items_center()
            .text_size(px(theme::text::CONTROL))
            .text_color(theme::dim());
        let button = |id: &'static str, label: &'static str| {
            Button::new(id, label, Role::Quiet)
                .compact()
                .busy(credits.deciding.is_some())
        };
        // Its ground under the pointer keeps clear of the words beside it.
        let apart = |button: Button| div().mx(px(theme::space::SM)).child(button);
        let identify = |label: &'static str| {
            apart(
                button("identify-album", label)
                    .expanded(self.identify.is_some())
                    .disabled(stale)
                    .on_click(cx.listener(|page, _, window, cx| page.open_identify(window, cx))),
            )
        };
        let shown = credits.shown.as_ref();
        let attached =
            row.is_none_or(|row| row.outcome == ritornel_contract::IdentificationOutcome::Attached);
        let line = if let Some(of) = shown.and_then(|of| of.matched.as_ref()) {
            line.child(of.how)
                .child(dot())
                .child(
                    linked("credits-match", of.title.clone(), of.link.clone())
                        .max_w_full()
                        .text_color(theme::ink())
                        .font_weight(theme::text::WEIGHT_MEDIUM),
                )
                .when(!of.facts.is_empty(), |line| {
                    line.child(dot())
                        .child(div().max_w_full().child(of.facts.clone()))
                })
                .when(may_change && row.is_some(), |mut line| {
                    if let Some(row) = row
                        && let Some(decision) = row.choice_decision_id
                    {
                        let release = row.release_id;
                        let undo = button("undo-choice", words::UNDO).disabled(stale).on_click(
                            cx.listener(move |page, _, _, cx| {
                                page.undo_choice(release, decision, cx);
                            }),
                        );
                        line = line.child(apart(undo));
                    }
                    line.child(identify("Change"))
                })
                .when(may_change && of.named.is_some() && attached, |line| {
                    let button = button("not-this-album", words::NOT_THIS)
                        .disabled(stale)
                        .on_click(cx.listener(|page, _, _, cx| page.refuse_match(cx)));
                    line.child(apart(button))
                })
        } else {
            let line = if let Some(removed) = removed {
                line.child(words::REMOVED).when(may_change, |line| {
                    let undo = button("undo-not-this-album", words::UNDO).disabled(stale);
                    line.child(apart(undo.on_click(cx.listener(move |page, _, _, cx| {
                        page.undo_refusal(removed, cx);
                    }))))
                })
            } else if let Some(row) = row {
                line.child(div().max_w_full().child(words::match_status(row)))
            } else if credits.answer.is_none() {
                let status = if credits.missed {
                    "Match unavailable"
                } else {
                    "Reading match…"
                };
                line.debug_selector(move || status.into()).child(status)
            } else {
                line
            };
            match row.and_then(|row| row.state.as_ref()) {
                Some(MatchState::Review) => line.child(identify("Review")),
                Some(MatchState::Unmatched) if row.is_some_and(|of| of.near.is_some()) => {
                    line.child(identify("Compare"))
                }
                Some(MatchState::Unmatched) if may_change => line.child(identify("Identify album")),
                _ => line,
            }
        };
        line.children(credits.trouble.as_ref().map(|trouble| {
            div()
                .debug_selector(|| "credits-trouble".into())
                .max_w_full()
                .text_color(theme::fail_text())
                .child(trouble.words.clone())
        }))
    }

    /// The headings, what is still to come, and where it is all from.
    fn credited(&self, shown: &Shown, grid: Grid<'_>, cx: &mut Context<Self>) -> Div {
        let folded = shown.folded_later();
        let first = shown.sections.iter().filter(|section| !section.later);
        let first: Vec<Div> = first
            .map(|section| self.first_heading(section, grid, cx))
            .collect();
        let later = shown.sections.iter().filter(|section| section.later);
        let later = later
            .filter(|_| folded.is_none() || self.credits.later)
            .map(|section| {
                let people = self.grid(&section.entries, grid, cx);
                heading(section.heading, None).child(people)
            });
        let link = folded.map(|count| {
            let label = if self.credits.later {
                words::HIDE_LATER.to_owned()
            } else {
                words::show_later(count)
            };
            let link = Button::new("later-credits", label, Role::Quiet)
                .expanded(self.credits.later)
                .compact();
            let toggle = cx.listener(|page, _, _, cx| {
                page.credits.later = !page.credits.later;
                cx.notify();
            });
            div()
                .mt(px(18.))
                .ml(px(-PAD))
                .flex()
                .child(link.on_click(toggle))
        });
        let quiet = |selector: &'static str| {
            div()
                .debug_selector(move || selector.into())
                .mt(px(20.))
                .text_size(px(theme::text::LABEL))
                .text_color(theme::dim())
        };
        let left_out = shown.left_out.clone();
        let state = shown.state.clone();
        div()
            .children(first)
            .children(link)
            .children(later)
            .children(left_out.map(|words| quiet("credits-left-out").child(words)))
            .children(state.map(|words| quiet("credits-state").child(words)))
            .when(!shown.sources.is_empty(), |all| {
                all.child(sources(shown, quiet("credits-sources")))
            })
            .when(!shown.sections.is_empty(), |all| {
                let line = quiet("credits-portraits").when(!shown.sources.is_empty(), |line| {
                    line.mt(px(theme::space::MD))
                });
                all.children(crate::artwork::credit::portraits(
                    &shown.portrait_sources,
                    line,
                ))
            })
    }

    fn first_heading(&self, section: &Section, grid: Grid<'_>, cx: &mut Context<Self>) -> Div {
        let name = section.heading;
        let is_open = self.credits.open.contains(&name);
        let (count, label) = fold(section.entries.len(), grid.columns, is_open);
        let entries = section.entries.get(..count).unwrap_or_default();
        let button = label.map(|label| {
            let id = SharedString::from(format!("all-{name}"));
            let named = words::of_heading(&label, name);
            Button::new(id, label, Role::Quiet)
                .name(named)
                .expanded(is_open)
                .compact()
                .on_click(cx.listener(move |page, _, _, cx| {
                    let open = &mut page.credits.open;
                    if open.contains(&name) {
                        open.retain(|other| *other != name);
                    } else {
                        open.push(name);
                    }
                    cx.notify();
                }))
        });
        heading(name, button).child(self.grid(entries, grid, cx))
    }
}

/// A heading and the button at its end. The people go under it.
fn heading(name: &'static str, button: Option<Button>) -> Div {
    div().mt(px(20.)).child(
        div()
            .h(px(theme::control::COMPACT))
            .mb(px(6.))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .debug_selector(|| format!("credits-{name}"))
                    .text_size(px(15.))
                    .font_weight(theme::text::WEIGHT_DEMI)
                    .text_color(theme::ink())
                    .child(name),
            )
            .children(button.map(|button| div().mr(px(-PAD)).child(button))),
    )
}

fn sources(shown: &Shown, line: Div) -> Div {
    let mut line = line
        .flex()
        .flex_wrap()
        .child(format!("{}\u{a0}", words::SOURCES));
    for (at, source) in shown.sources.iter().enumerate() {
        let name = linked(
            ("credits-source", at),
            source.name.clone(),
            source.page.clone(),
        );
        line = line.when(at > 0, |line| line.child(dot())).child(name);
    }
    line.when(shown.discogs, |line| {
        let said = div().debug_selector(|| "from-discogs".into());
        line.child(dot()).child(said.child(words::FROM_DISCOGS))
    })
}

impl Credits {
    /// The event names no album. A portrait may arrive even before the
    /// first credits reply reaches this page.
    pub(super) fn expects_portraits(&self) -> bool {
        self.shown
            .as_ref()
            .is_some_and(|of| of.matched.is_some() || of.has_credits())
            || self.reading.is_some()
    }

    fn arrange(&mut self, page: &AlbumPage) {
        let answer = self.answer.as_ref();
        let answer = answer.filter(|of| of.release_id == page.release_id);
        self.shown = answer.map(|of| Shown::of(of, &page.tracks));
        if answer.is_some_and(|of| self.removed.is_some_and(|removed| !removed.stands(of))) {
            self.removed = None;
        }
        // What went wrong is said for as long as what it was about is there.
        let matched = self.shown.as_ref().and_then(|of| of.matched.as_ref());
        let is_there = |about: &Subject| match about {
            Subject::Album(release) => *release == page.release_id,
            Subject::Match(named) => matched.and_then(|of| of.named.as_ref()) == Some(named),
            Subject::Refusal(removed) => {
                removed.release == page.release_id && self.removed.as_ref() == Some(removed)
            }
        };
        self.trouble = self.trouble.take().filter(|of| is_there(&of.about));
    }

    #[cfg(test)]
    pub(super) fn is_shown(&self) -> bool {
        self.shown.is_some()
    }

    /// A read under way is not to land: it is of an old session, or may be from
    /// before what the listener has decided. Another follows.
    fn drop_read(&mut self) {
        self.reading = None;
        self.again = false;
    }

    /// The server or its hub is back, so that it did not answer is of the past.
    pub(super) fn reconnected(&mut self) {
        self.drop_read();
        self.trouble = None;
    }
}

impl Removed {
    /// Whether the refusal is there to be undone by what the server says now. A
    /// row with many refusals leaves some out, and counts them.
    fn stands(self, answer: &AlbumCredits) -> bool {
        let row = &answer.identification;
        self.release != answer.release_id
            || words::how(&row.outcome).is_none()
                && (row.more_refusals > 0
                    || row
                        .refusals
                        .iter()
                        .any(|of| of.decision_id == self.decision))
    }
}

#[cfg(test)]
mod tests;
