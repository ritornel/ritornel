//! Who made the album, under everything else on its page ("Album and artist
//! pages" in docs/internals/desktop.md): which album it was matched to, the
//! people under each heading in a grid, and where the credits are from.
//!
//! The server has merged, ordered and worded all of it, so this shows it as it
//! came. What is folded is decided here.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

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
    AlbumCredits, AlbumGetParams, AlbumPage, ArtworkSource, CommandId, CreditEntry, CreditHeading,
    CreditState, DecisionId, Identification, IdentificationChooseParams,
    IdentificationRefuseParams, IdentificationUndoParams, ImageId, MatchState, NamedId, ReleaseId,
};
use ritornel_ui::InteractiveExt as _;
use unicode_segmentation::UnicodeSegmentation;

use super::Album;
use crate::artwork::credit;
use crate::button::{Button, Role};
use crate::theme;
use crate::words::credits::{self as words, Printed};

/// The least width of an entry, and the gaps between entries: three fit across
/// the page in a window of 1,100 points, and four in one of 1,400.
const ENTRY: f32 = 288.;
const LEAD: f32 = 175.;
const PREVIEW: f32 = 36.;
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
    editions: HashSet<SharedString>,
    expanded: HashSet<SharedString>,
    bounds: Rc<Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    back: Option<Back>,
    travel: Option<Travel>,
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
    lead: Vec<Entry>,
    sections: Vec<Section>,
    details: Vec<(&'static str, String)>,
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
    key: SharedString,
    same_name: bool,
    preview: Option<Priority>,
    source: Option<ArtworkSource>,
    breakdown: Vec<String>,
    image_id: Option<ImageId>,
    initials: SharedString,
    name: SharedString,
    roles: SharedString,
    coverage: Option<SharedString>,
}

struct Source {
    name: SharedString,
    pages: Vec<String>,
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

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Lead,
    Member,
    Guest,
    Producer,
}

fn priority(entry: &CreditEntry, heading: Option<&CreditHeading>) -> Option<Priority> {
    let has = |words: &[&str]| {
        entry.roles.iter().any(|role| {
            words
                .iter()
                .any(|word| role.text.eq_ignore_ascii_case(word))
        })
    };
    match heading {
        None => Some(Priority::Lead),
        _ if entry.band_member => Some(Priority::Member),
        Some(CreditHeading::Performers)
            if has(&[
                "Featured",
                "Featuring",
                "Featured guest",
                "Guest",
                "Lead vocals",
                "Lead vocalist",
                "Soloist",
            ]) =>
        {
            Some(Priority::Guest)
        }
        Some(CreditHeading::ProductionAndSound) if has(&["Producer"]) => Some(Priority::Producer),
        _ => None,
    }
}

fn entries(
    entries: &[CreditEntry],
    printed: &Printed,
    section: Option<(usize, &CreditHeading)>,
) -> Vec<Entry> {
    let group = section.map_or_else(|| "lead".into(), |(index, _)| index.to_string());
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| Entry {
            key: format!("{group}-{index}").into(),
            same_name: entry.same_name,
            preview: priority(entry, section.map(|(_, name)| name)),
            source: entry.portrait_source.clone(),
            image_id: entry.image_id,
            initials: initials(&entry.name).into(),
            name: entry.name.clone().into(),
            roles: words::roles(entry).into(),
            coverage: words::coverage(entry, printed).map(Into::into),
            breakdown: words::breakdown(entry, printed),
        })
        .collect()
}

impl Shown {
    fn of(answer: &AlbumCredits, tracks: &[ritornel_contract::TrackRow]) -> Self {
        let printed = Printed::of(&answer.track_ids, tracks);
        let matched = Match::of(answer);
        let row = &answer.identification;
        let count = row.release.as_ref().map(|of| of.track_count as usize);
        let people = !answer.lead.is_empty() || !answer.sections.is_empty();
        let stale = row.release_id != answer.release_id
            || (people || !answer.track_ids.is_empty()) && printed.is_none()
            || (matched.is_some() || row.state.is_some()) && count != Some(tracks.len());
        let mut lead = Vec::new();
        let mut sections = Vec::new();
        if let Some(printed) = printed.as_ref().filter(|_| !stale) {
            lead = entries(&answer.lead, printed, None);
            for (index, of) in answer.sections.iter().enumerate() {
                if let Some(heading) = words::heading(&of.heading)
                    && !of.entries.is_empty()
                {
                    sections.push(Section {
                        heading,
                        later: of.secondary,
                        entries: entries(&of.entries, printed, Some((index, &of.heading))),
                    });
                }
            }
        }
        let looking = (stale && matched.is_some()).then(|| words::LOOKING.to_owned());
        let fetched = || {
            let providers = answer.providers.iter();
            providers.filter(|of| of.state == CreditState::Fetched)
        };
        let details = answer.details.as_ref().filter(|_| !stale);
        // Before contract 28 the reply carries just the aggregate. Check the
        // entire answer, including headings this client cannot display.
        let per_image = answer
            .lead
            .iter()
            .chain(answer.sections.iter().flat_map(|s| &s.entries))
            .any(|entry| entry.portrait_source.is_some());
        Self {
            stale,
            lead,
            sections,
            details: details.map(words::details).unwrap_or_default(),
            left_out: words::left_out(answer.more_entries)
                .filter(|_| !stale)
                .map(Into::into),
            state: words::states(&answer.providers).or(looking).map(Into::into),
            portrait_sources: if per_image {
                Vec::new()
            } else {
                answer.portrait_sources.clone()
            },
            sources: fetched()
                .map(|of| Source {
                    name: of.name.clone().into(),
                    pages: of.pages.iter().map(|page| page.url.clone()).collect(),
                })
                .collect(),
            discogs: fetched().any(|of| of.key == "discogs"),
            matched,
        }
    }

    fn people(&self) -> impl Iterator<Item = &Entry> {
        self.lead
            .iter()
            .chain(self.sections.iter().flat_map(|s| &s.entries))
    }

    fn preview(&self) -> Vec<&Entry> {
        let mut candidates: Vec<_> = self.people().filter(|e| e.preview.is_some()).collect();
        candidates.sort_by_key(|e| e.preview);
        let mut preview: Vec<&Entry> = Vec::new();
        for entry in candidates {
            // A member can recur under Artwork. Without a picture the strip
            // would show the very same initials twice, even for a shared name.
            if preview.iter().any(|other| {
                let member = entry.preview == Some(Priority::Member)
                    && other.preview == Some(Priority::Lead)
                    && entry.image_id.is_none()
                    && other.image_id.is_none();
                entry.image_id.is_some() && entry.image_id == other.image_id
                    || entry.name == other.name && (member || !entry.same_name && !other.same_name)
            }) {
                continue;
            }
            preview.push(entry);
            if preview.len() == 4 || entry.preview == Some(Priority::Producer) {
                break;
            }
        }
        preview
    }

    fn has_credits(&self) -> bool {
        !self.lead.is_empty()
            || !self.sections.is_empty()
            || self.left_out.is_some()
            || !self.details.is_empty()
    }

    fn is_empty(&self) -> bool {
        self.matched.is_none() && !self.has_credits() && self.state.is_none()
    }

    /// Whether the later headings wait behind one link, and how many entries
    /// they have. Alone, they are shown at once.
    fn folded_later(&self) -> Option<usize> {
        let later = self.sections.iter().filter(|section| section.later);
        let count = later.map(|section| section.entries.len()).sum();
        let first = !self.lead.is_empty() || self.sections.iter().any(|section| !section.later);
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

/// Keep the rows balanced when the last person would otherwise be alone.
fn lineup(width: f32, count: usize) -> (usize, f32) {
    let capacity = (((width + ACROSS) / (144. + ACROSS)) as usize).max(1);
    let columns = count.div_ceil(count.div_ceil(capacity).max(1)).max(1);
    let side = ((width + ACROSS) / columns as f32 - ACROSS)
        .floor()
        .min(LEAD);
    (columns, side)
}

/// The way back from Credits.
struct Back {
    /// Where the listener was.
    from: f32,
    /// Where the jump ended, which is short of the heading at the end of a page.
    landed: f32,
}

struct Travel {
    start: Instant,
    from: f32,
    to: f32,
    last: f32,
}

impl Credits {
    /// Whether the listener scrolled back above Credits by more than a slip of the hand.
    /// The heading can come nearer to the top once the page has grown, so they are not
    /// above it before they are above where they landed.
    fn is_left(&self, scroll: &ritornel_ui::ScrollState) -> bool {
        const SLIP: f32 = 8.;
        let back = self.back.as_ref().zip(self.destination(scroll));
        back.is_some_and(|(back, heading)| scroll.top() + SLIP < heading.min(back.landed))
    }

    fn destination(&self, scroll: &ritornel_ui::ScrollState) -> Option<f32> {
        let top = f32::from(self.bounds.get()?.top()) - scroll.head()?;
        Some((top - crate::banner::STRIP - theme::space::XL).clamp(0., scroll.max()))
    }

    /// A wheel, key or scrollbar move takes over at once.
    pub(super) fn advance(&mut self, scroll: &mut ritornel_ui::ScrollState, now: Instant) -> bool {
        if self.travel.as_ref().is_some_and(|t| t.last != scroll.top()) {
            self.travel = None;
        }
        let Some(travel) = &mut self.travel else {
            if self.is_left(scroll) {
                self.back = None;
            }
            return false;
        };
        let elapsed = now.duration_since(travel.start).as_secs_f32() * 1000.;
        let t = (elapsed / theme::motion::SETTLE_MS).min(1.);
        let next = travel.to + (travel.from - travel.to) * (1. - t).powi(3);
        scroll.shift(next - scroll.top());
        travel.last = scroll.top();
        if t == 1. {
            self.travel = None;
        }
        t < 1.
    }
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
enum PortraitSize {
    Preview,
    Card,
    Lineup(f32),
}

#[derive(Clone, Copy)]
struct Grid<'a> {
    columns: usize,
    entry_width: f32,
    size: PortraitSize,
    window: &'a gpui::Window,
}

impl Album {
    fn portrait(
        &self,
        entry: &Entry,
        size: PortraitSize,
        window: &gpui::Window,
        cx: &Context<Self>,
    ) -> Div {
        let side = match size {
            PortraitSize::Preview => PREVIEW,
            PortraitSize::Card => PORTRAIT,
            PortraitSize::Lineup(side) => side,
        };
        let large = entry.preview == Some(Priority::Lead);
        let pixels = ((if large { LEAD } else { PORTRAIT }) * window.scale_factor()).ceil() as u32;
        let mut circle = div()
            .relative()
            .size(px(side))
            .rounded_full()
            .flex_shrink_0();
        let name = if matches!(size, PortraitSize::Preview) {
            SharedString::from(format!("preview-{}", entry.key))
        } else {
            entry.key.clone()
        };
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
                .text_size(px((side * 0.30).clamp(theme::text::LABEL, 42.)))
                .font_weight(theme::text::WEIGHT_MEDIUM)
                .text_color(theme::dim())
                .child(entry.initials.clone())
        };
        if let Some(id) = entry.image_id {
            let art = id.into();
            let image = self.portraits.peek(art, pixels);
            if image.is_none() {
                circle = circle.child(load_when_near(id, pixels, cx));
            }
            if let Some(image) = image.or_else(|| self.portraits.get_any(art)) {
                let opacity = self
                    .portraits
                    .arrived(art, pixels)
                    .filter(|_| !crate::platform::reduce_motion())
                    .map_or(1., super::picture_opacity);
                if opacity < 1. {
                    window.request_animation_frame();
                    circle = circle.child(initials());
                }
                return circle
                    .debug_selector(move || format!("portrait-{name}"))
                    .child(theme::art_image(image, side, side / 2., opacity))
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

    fn person(&self, entry: &Entry, grid: Grid<'_>, cx: &Context<Self>) -> Div {
        let key = entry.key.clone();
        let selector = key.clone();
        let lead = matches!(grid.size, PortraitSize::Lineup(_));
        let open = self.credits.expanded.contains(&key);
        let expandable = !entry.breakdown.is_empty();
        let name = div()
            .text_size(px(theme::text::ROW_TITLE))
            .line_height(px(19.))
            .font_weight(theme::text::WEIGHT_MEDIUM)
            .text_color(theme::ink())
            .flex()
            .items_center()
            .gap(px(theme::space::SM))
            .when(lead, |name| name.justify_center())
            .child(div().min_w_0().child(entry.name.clone()))
            .when(expandable, |name| {
                name.child(crate::icons::disclosure(open))
            });
        let words = div()
            .min_w_0()
            .flex()
            .flex_col()
            .when(lead, |w| w.w_full().text_center())
            .when(!lead, |w| w.flex_1().min_h(px(PORTRAIT)).justify_center())
            .gap(px(2.))
            .text_size(px(theme::text::LABEL))
            .line_height(px(17.))
            .text_color(theme::dim())
            .child(name)
            .when(!entry.roles.is_empty(), |w| {
                w.child(div().child(entry.roles.clone()))
            })
            .children(entry.coverage.clone().map(|coverage| div().child(coverage)))
            .when(open, |words| {
                let id = key.clone();
                words.child(
                    div()
                        .mt(px(theme::space::SM))
                        .debug_selector(move || format!("tracks-{id}"))
                        .children(
                            entry
                                .breakdown
                                .iter()
                                .cloned()
                                .map(|line| div().child(line)),
                        ),
                )
            });
        let card = div()
            .id(SharedString::from(format!("credit-{key}")))
            .debug_selector(move || format!("credit-{selector}"))
            .w(px(grid.entry_width))
            .flex_none()
            .flex()
            .items_start()
            .when(lead, |card| card.flex_col().items_center())
            .gap(px(theme::space::LG))
            .child(self.portrait(entry, grid.size, grid.window, cx))
            .child(words);
        let card = card.when(expandable, |card| {
            let label = format!("{} · {} · Tracks", entry.name, entry.roles);
            card.cursor_pointer()
                .rounded(px(theme::radius::SM))
                .keyboard_disclosure(label, open, theme::focus_ring())
                .hover(theme::hovered)
                .active(theme::pressed)
                .on_click(cx.listener(move |page, _, _, cx| {
                    let expanded = &mut page.credits.expanded;
                    if !expanded.remove(&key) {
                        expanded.insert(key.clone());
                    }
                    cx.notify();
                }))
        });
        div()
            .flex_none()
            .w(px(grid.entry_width))
            .child(ritornel_ui::reveal_focus(card))
    }

    fn grid(&self, entries: &[Entry], grid: Grid<'_>, cx: &Context<Self>) -> Div {
        let rows = entries.chunks(grid.columns).map(|row| {
            let people = row.iter().map(|entry| self.person(entry, grid, cx));
            div().flex().items_start().gap(px(ACROSS)).children(people)
        });
        div().flex().flex_col().gap(px(DOWN)).children(rows)
    }

    pub(super) fn credits_preview(&self, window: &gpui::Window, cx: &Context<Self>) -> Option<Div> {
        if self.net.predates::<AlbumsCredits>() {
            return None;
        }
        // The tracks keep their place as credits arrive or change.
        let row = div().flex().h(px(PREVIEW + theme::space::LG));
        let Some(shown) = self.credits.shown.as_ref().filter(|of| of.has_credits()) else {
            return Some(row);
        };
        let preview = shown
            .preview()
            .into_iter()
            .map(|entry| self.portrait(entry, PortraitSize::Preview, window, cx));
        let button = div()
            .id("credits-preview")
            .debug_selector(|| "credits-preview".into())
            .cursor_pointer()
            .keyboard_button(words::TITLE, theme::focus_ring())
            .rounded(px(theme::radius::SM))
            .flex()
            .items_center()
            .gap(px(theme::space::SM))
            .min_h(px(PREVIEW))
            .text_color(theme::dim())
            .text_size(px(theme::text::ROW_TITLE))
            .font_weight(theme::text::WEIGHT_MEDIUM)
            .hover(theme::hovered_ink)
            .active(theme::pressed)
            .children(preview)
            .child(div().mx(px(theme::space::SM)).child("Credits ↓"))
            .on_click(cx.listener(|page, _, _, cx| {
                let scroll = page.scroll.read(cx);
                if let Some(target) = page.credits.destination(scroll)
                    && target > scroll.top()
                {
                    page.credits.back = Some(Back {
                        from: scroll.top(),
                        landed: target,
                    });
                    page.move_to(target, cx);
                }
            }));
        Some(row.items_start().child(ritornel_ui::reveal_focus(button)))
    }

    fn move_to(&mut self, to: f32, cx: &mut Context<Self>) {
        let scroll = self.scroll.read(cx);
        let from = scroll.top();
        let to = to.clamp(0., scroll.max());
        self.credits.travel = None;
        if cx.reduce_motion() || from == to {
            self.scroll.update(cx, |scroll, _| scroll.shift(to - from));
        } else {
            self.credits.travel = Some(Travel {
                start: cx.background_executor().now(),
                from,
                to,
                last: from,
            });
        }
        cx.notify();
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
                    if page.credits.answer.as_ref().is_none_or(|old| {
                        old.release_id != answer.release_id
                            || old.identification.seen != answer.identification.seen
                    }) {
                        page.credits.back = None;
                        page.credits.travel = None;
                        page.credits.expanded.clear();
                        page.credits.editions.clear();
                    }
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
                .people()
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

    pub(super) fn current_credits(&self) -> bool {
        self.credits.shown.as_ref().is_some_and(|of| !of.stale)
    }

    pub(super) fn can_pick(&self, release: ReleaseId) -> bool {
        self.net.changes_library
            && !self.deciding()
            && self.current_credits()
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
        let large = (LEAD * window.scale_factor()).ceil() as u32;
        self.portraits.set_sizes(&[pixels, large]);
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
            size: PortraitSize::Card,
            window,
        };
        Some(
            div()
                .debug_selector(|| "credits".into())
                .mt(px(48.))
                .pt(px(26.))
                .border_t_1()
                .border_color(theme::line())
                .child(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .justify_between()
                        .min_h(px(theme::control::COMPACT))
                        .child(ritornel_ui::capture_bounds(self.credits.bounds.clone()))
                        .child(theme::text::PANEL_TITLE.tracked(words::TITLE, theme::ink()))
                        .children(self.credits.back.as_ref().map(|_| {
                            Button::new("back-to-tracks", "Back to tracks", Role::Quiet)
                                .compact()
                                .on_click(cx.listener(|page, _, _, cx| {
                                    if let Some(back) = page.credits.back.take() {
                                        page.move_to(back.from, cx);
                                    }
                                }))
                        })),
                )
                .child(self.match_line(removed, cx))
                .children(shown.map(|shown| self.credited(shown, width, grid, cx))),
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
            .mt(px(theme::space::SM))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(theme::space::SM))
            .text_size(px(theme::text::CONTROL))
            .text_color(theme::dim());
        let button = |id: &'static str, label: &'static str| {
            Button::new(id, label, Role::Quiet)
                .compact()
                .busy(credits.deciding.is_some())
        };
        // Its ground under the pointer keeps clear of the words beside it.
        let apart = |button: Button| div().flex_none().child(button);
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
                .child(
                    div().flex().max_w_full().items_center().child(dot()).child(
                        credit::link("credits-match", of.title.clone(), of.link.clone())
                            .max_w_full()
                            .text_color(theme::ink())
                            .min_w_0()
                            .font_weight(theme::text::WEIGHT_MEDIUM),
                    ),
                )
                .when(!of.facts.is_empty(), |line| {
                    line.child(
                        div()
                            .flex()
                            .max_w_full()
                            .items_center()
                            .child(dot())
                            .child(div().min_w_0().child(of.facts.clone())),
                    )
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
    fn credited(&self, shown: &Shown, width: f32, grid: Grid<'_>, cx: &mut Context<Self>) -> Div {
        let folded = shown.folded_later();
        let mut portraits: Vec<_> = shown
            .lead
            .iter()
            .chain(shown.preview())
            .filter_map(|e| e.source.as_ref())
            .collect();
        let first = shown.sections.iter().filter(|section| !section.later);
        let first: Vec<Div> = first
            .map(|section| {
                let open = self.credits.open.contains(&section.heading);
                let (count, label) = fold(section.entries.len(), grid.columns, open);
                let entries = section.entries.get(..count).unwrap_or_default();
                portraits.extend(entries.iter().filter_map(|e| e.source.as_ref()));
                let button = label.map(|label| self.fold_button(section.heading, open, label, cx));
                heading(section.heading, button).child(self.grid(entries, grid, cx))
            })
            .collect();
        let later = shown.sections.iter().filter(|section| section.later);
        let later = later
            .filter(|_| folded.is_none() || self.credits.later)
            .map(|section| {
                portraits.extend(section.entries.iter().filter_map(|e| e.source.as_ref()));
                let people = self.grid(&section.entries, grid, cx);
                heading(section.heading, None).child(people)
            })
            .collect::<Vec<_>>();
        portraits.extend(&shown.portrait_sources);
        let portrait_discogs = portraits.iter().any(|source| {
            source.source == "discogs"
                && source.credit.as_ref().is_some_and(|s| !s.trim().is_empty())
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
            .when(!shown.lead.is_empty(), |body| {
                let (columns, side) = lineup(width, shown.lead.len());
                let lead = Grid {
                    columns,
                    size: PortraitSize::Lineup(side),
                    entry_width: side,
                    ..grid
                };
                body.child(self.grid(&shown.lead, lead, cx).mt(px(DOWN)))
            })
            .children(first)
            .children(link)
            .children(later)
            .when(!shown.details.is_empty(), |body| {
                let rows = shown.details.iter().map(|(label, value)| {
                    div()
                        .flex()
                        .mt(px(theme::space::SM))
                        .text_size(px(theme::text::ROW_TITLE))
                        .child(
                            div()
                                .flex_none()
                                .w(px(88.))
                                .text_color(theme::dim())
                                .child(*label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(theme::ink())
                                .child(value.clone()),
                        )
                });
                body.child(heading("Album details", None).children(rows))
            })
            .children(left_out.map(|words| quiet("credits-left-out").child(words)))
            .children(state.map(|words| quiet("credits-state").child(words)))
            .when(!shown.sources.is_empty(), |all| {
                all.child(sources(
                    shown,
                    quiet("credits-sources"),
                    portrait_discogs,
                    &self.credits.editions,
                    cx,
                ))
            })
            .when(shown.people().next().is_some(), |all| {
                let line = quiet("credits-portraits").when(!shown.sources.is_empty(), |line| {
                    line.mt(px(theme::space::MD))
                });
                all.children(credit::portraits(portraits, line))
            })
    }

    fn fold_button(
        &self,
        name: &'static str,
        is_open: bool,
        label: String,
        cx: &Context<Self>,
    ) -> Button {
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

fn sources(
    shown: &Shown,
    line: Div,
    portrait_discogs: bool,
    editions: &HashSet<SharedString>,
    cx: &Context<Album>,
) -> Div {
    let mut line = line
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(theme::space::MD))
        .child(words::SOURCES);
    for (at, source) in shown.sources.iter().enumerate() {
        line = line.child(credit::link(
            format!("credits-source-{at}"),
            source.name.clone(),
            source.pages.first().cloned(),
        ));
        if source.pages.len() > 3 {
            let name = source.name.clone();
            let open = editions.contains(&name);
            let label = if open {
                "Hide editions".to_owned()
            } else {
                format!("{} more editions", source.pages.len() - 1)
            };
            let id = SharedString::from(format!("editions-{at}"));
            line = line.child(
                Button::new(id, label, Role::Quiet)
                    .compact()
                    .expanded(open)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        let editions = &mut page.credits.editions;
                        if !editions.remove(&name) {
                            editions.insert(name.clone());
                        }
                        cx.notify();
                    })),
            );
            if !open {
                continue;
            }
        }
        for (index, url) in source.pages.iter().enumerate().skip(1) {
            line = line.child(credit::link(
                format!("edition-{at}-{index}"),
                format!("Edition {}", index + 1),
                Some(url.clone()),
            ));
        }
    }
    line.when(shown.discogs && !portrait_discogs, |line| {
        line.child(
            div()
                .debug_selector(|| "from-discogs".into())
                .child(words::FROM_DISCOGS),
        )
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
        let next = answer.map(|of| Shown::of(of, &page.tracks));
        // A new portrait can arrive while a breakdown is open. Keep it open
        // only if the very same credit is still in that slot.
        if !self.expanded.is_empty() {
            let old = self.shown.iter().flat_map(Shown::people);
            let new = next.iter().flat_map(Shown::people);
            self.expanded = old
                .zip(new)
                .filter(|(a, b)| {
                    self.expanded.contains(&a.key)
                        && a.key == b.key
                        && a.name == b.name
                        && a.roles == b.roles
                        && a.breakdown == b.breakdown
                })
                .map(|(_, entry)| entry.key.clone())
                .collect();
        }
        self.shown = next;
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
