//! Who made the album, under everything else on its page ("Album and artist
//! pages" in docs/internals/desktop.md): which album it was matched to, the
//! people under each heading in a grid, and where the credits are from.
//!
//! The server has merged, ordered and worded all of it, so this shows it as it
//! came. What is folded is decided here.

use std::sync::Arc;

use gpui::{
    Context, Div, InteractiveElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Task, div, prelude::FluentBuilder, px,
};
use ritornel_client::Error;
use ritornel_contract::methods::{AlbumsCredits, IdentificationRefuse, IdentificationUndo, Method};
use ritornel_contract::{
    AlbumCredits, AlbumGetParams, CommandId, CreditEntry, CreditState, DecisionId, Identification,
    IdentificationRefuseParams, IdentificationUndoParams, NamedId, ReleaseId,
};
use ritornel_ui::InteractiveExt as _;

use super::Album;
use crate::button::{Button, Role};
use crate::theme;
use crate::words::credits as words;

/// The least width of an entry, and the gaps between entries: three fit across
/// the tracks in a window of 1,100 points, and four from about 1,400.
const ENTRY: f32 = 190.;
const ACROSS: f32 = 24.;
const DOWN: f32 = 16.;
const MOST_ACROSS: usize = 4;
/// How many rows a heading has before it is opened.
const ROWS: usize = 2;
/// A compact button's padding, for its words to line up with the page.
const PAD: f32 = theme::space::LG;

/// The credits of an album's page, and what is open of them.
#[derive(Default)]
pub(super) struct Credits {
    shown: Option<Shown>,
    reading: Option<Task<()>>,
    /// Whether something changed while nothing could be read.
    missed: bool,
    /// The headings that show everybody, by their words.
    open: Vec<&'static str>,
    /// Whether the headings of less interest are open.
    later: bool,
    /// The listener's word about the match, on its way to the server.
    deciding: Option<Task<()>>,
    /// The refusal made here, while no other match has come.
    removed: Option<DecisionId>,
    /// Why the server did not do what was last asked of it.
    trouble: Option<SharedString>,
}

/// An answer of `albums.credits` in the words that the page says it in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Shown {
    matched: Option<Match>,
    sections: Vec<Section>,
    left_out: Option<SharedString>,
    state: Option<SharedString>,
    sources: Vec<Source>,
    /// Whether Discogs is among the sources.
    discogs: bool,
}

/// The match that is in force.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Match {
    how: &'static str,
    title: SharedString,
    facts: SharedString,
    link: Option<String>,
    /// What refusing it names, and the row that the listener was shown.
    named: Option<NamedId>,
    release: ReleaseId,
    seen: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Section {
    heading: &'static str,
    later: bool,
    entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: SharedString,
    roles: SharedString,
    coverage: Option<SharedString>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Source {
    name: SharedString,
    page: Option<String>,
}

impl Match {
    fn of(row: Identification) -> Option<Self> {
        let how = words::how(&row.outcome)?;
        let matched = row.matched?;
        Some(Self {
            how,
            facts: words::facts(&matched).into(),
            named: matched.id().cloned().map(Into::into),
            title: matched.title.into(),
            link: matched.link,
            release: row.release_id,
            seen: row.seen,
        })
    }
}

impl Entry {
    fn of(entry: &CreditEntry, tracks: usize) -> Self {
        Self {
            name: entry.name.clone().into(),
            roles: words::roles(entry, tracks).into(),
            coverage: words::coverage(&entry.tracks, tracks).map(Into::into),
        }
    }
}

impl Shown {
    fn of(answer: AlbumCredits) -> Self {
        let tracks = answer.track_ids.len();
        let section = |of: &ritornel_contract::CreditSection| {
            Some(Section {
                heading: words::heading(&of.heading)?,
                later: of.secondary,
                entries: of.entries.iter().map(|e| Entry::of(e, tracks)).collect(),
            })
        };
        let fetched = || {
            let all = answer.providers.iter();
            all.filter(|of| of.state == CreditState::Fetched)
        };
        Self {
            sections: answer.sections.iter().filter_map(section).collect(),
            left_out: words::left_out(answer.more_entries).map(Into::into),
            state: words::states(&answer.providers).map(Into::into),
            sources: fetched()
                .map(|of| Source {
                    name: of.name.clone().into(),
                    page: of.pages.first().map(|page| page.url.clone()),
                })
                .collect(),
            discogs: fetched().any(|of| of.key == "discogs"),
            matched: Match::of(answer.identification),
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

/// Opens a service's page in the browser. The address comes from the service.
fn open_page(url: &str, cx: &gpui::App) {
    if url.starts_with("https://") || url.starts_with("http://") {
        cx.open_url(url);
    }
}

/// A name that opens its page in the browser, or only the name without one.
fn linked(id: impl Into<gpui::ElementId>, name: SharedString, page: Option<String>) -> Div {
    let Some(page) = page else {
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
            .on_click(move |_, _, cx| open_page(&page, cx))
            .child(name),
    ))
}

/// The people under one heading, in rows of `columns`.
fn grid(entries: &[Entry], columns: usize, width: f32) -> Div {
    let gaps = (columns - 1) as f32 * ACROSS;
    let each = ((width - gaps) / columns as f32).floor();
    let rows = entries.chunks(columns).map(|row| {
        div()
            .flex()
            .items_start()
            .gap(px(ACROSS))
            .children(row.iter().map(|entry| person(entry, each)))
    });
    div().flex().flex_col().gap(px(DOWN)).children(rows)
}

fn person(entry: &Entry, width: f32) -> Div {
    let selector = entry.name.clone();
    div()
        .debug_selector(move || format!("credit-{selector}"))
        .w(px(width))
        .flex_none()
        .flex()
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
        .children(entry.coverage.clone().map(|coverage| div().child(coverage)))
}

impl Album {
    /// Reads the credits again. While the page is behind another, or the server
    /// is being told about the match, it is kept for afterwards.
    pub(super) fn read_credits(&mut self, cx: &mut Context<Self>) {
        self.credits.missed = !self.freshness.is_shown() || self.credits.deciding.is_some();
        if self.credits.missed {
            return;
        }
        let client = Arc::clone(&self.net.client);
        // A server that has said what it can do, and is older than the call.
        if client
            .descriptor()
            .is_some_and(|of| !of.can::<AlbumsCredits>())
        {
            self.credits = Credits::default();
            return;
        }
        let params = AlbumGetParams { album: self.album };
        let read = self
            .net
            .rt()
            .spawn(async move { client.call::<AlbumsCredits>(&params).await });
        self.credits.reading = Some(cx.spawn(async move |page, cx| {
            // What could not be read leaves what is shown as it was.
            let Ok(Ok(answer)) = read.await else { return };
            let _ = page.update(cx, |page, cx| {
                page.credits.took(answer);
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

    /// The match is not this album.
    fn refuse_match(&mut self, cx: &mut Context<Self>) {
        let matched = self
            .credits
            .shown
            .as_ref()
            .and_then(|of| of.matched.as_ref());
        let Some((matched, named)) = matched.and_then(|of| of.named.clone().map(|id| (of, id)))
        else {
            return;
        };
        let (release_id, seen) = (matched.release, matched.seen.clone());
        self.decide::<IdentificationRefuse>(
            |command_id| IdentificationRefuseParams {
                command_id,
                release_id,
                seen,
                named,
            },
            |credits, done| {
                credits.removed = Some(done.decision_id);
                credits.shown = None;
            },
            words::not_removed,
            cx,
        );
    }

    /// Takes the refusal back, which has the hub look for the album again.
    fn undo_refusal(&mut self, cx: &mut Context<Self>) {
        let Some(decision_id) = self.credits.removed else {
            return;
        };
        self.decide::<IdentificationUndo>(
            |command_id| IdentificationUndoParams {
                command_id,
                decision_id,
            },
            |credits, _| credits.removed = None,
            words::not_undone,
            cx,
        );
    }

    /// Tells the server about the match, one thing at a time, and then reads
    /// what it has made of it.
    fn decide<M: Method>(
        &mut self,
        params: impl FnOnce(CommandId) -> M::Params,
        done: impl FnOnce(&mut Credits, M::Result) + 'static,
        failed: fn(&Error) -> String,
        cx: &mut Context<Self>,
    ) where
        M::Params: Send + Sync + 'static,
        M::Result: Send + 'static,
    {
        if self.credits.deciding.is_some() {
            return;
        }
        self.credits.trouble = None;
        cx.notify();
        let params = match ritornel_client::idempotency_key() {
            Ok(key) => params(key.into()),
            Err(error) => {
                self.credits.trouble = Some(failed(&error).into());
                return;
            }
        };
        let client = Arc::clone(&self.net.client);
        let told = self
            .net
            .rt()
            .spawn(async move { client.call::<M>(&params).await });
        self.credits.deciding = Some(cx.spawn(async move |page, cx| {
            let answer = told.await;
            let _ = page.update(cx, |page, cx| {
                page.credits.deciding = None;
                match answer {
                    Ok(Ok(answer)) => done(&mut page.credits, answer),
                    Ok(Err(error)) => page.credits.trouble = Some(failed(&error).into()),
                    Err(error) => {
                        let error = Error::Transport(error.to_string());
                        page.credits.trouble = Some(failed(&error).into());
                    }
                }
                page.read_credits(cx);
                cx.notify();
            });
        }));
    }

    /// The section, `width` points across, or nothing for an album without a
    /// match and credits.
    pub(super) fn credits_section(&self, width: f32, cx: &mut Context<Self>) -> Option<Div> {
        let credits = &self.credits;
        let shown = credits.shown.as_ref().filter(|shown| !shown.is_empty());
        if shown.is_none() && credits.removed.is_none() && credits.trouble.is_none() {
            return None;
        }
        Some(
            div()
                .debug_selector(|| "credits".into())
                .mt(px(48.))
                .pt(px(26.))
                .border_t_1()
                .border_color(theme::line())
                .child(theme::text::PANEL_TITLE.tracked(words::TITLE, theme::ink()))
                .child(self.match_line(cx))
                .children(shown.map(|shown| self.credited(shown, width, cx))),
        )
    }

    /// Which album it was matched to, how, and the way to say that it is
    /// another, or to take that back.
    fn match_line(&self, cx: &mut Context<Self>) -> Div {
        let credits = &self.credits;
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
        let line = if let Some(of) = credits.shown.as_ref().and_then(|of| of.matched.as_ref()) {
            let dot = || div().text_color(theme::faint()).child("\u{a0}·\u{a0}");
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
                .when(of.named.is_some(), |line| {
                    let button = button("not-this-album", words::NOT_THIS);
                    line.child(button.on_click(cx.listener(|page, _, _, cx| page.refuse_match(cx))))
                })
        } else if credits.removed.is_some() {
            let button = button("undo-not-this-album", words::UNDO);
            line.child(words::REMOVED)
                .child(button.on_click(cx.listener(|page, _, _, cx| page.undo_refusal(cx))))
        } else {
            line
        };
        line.children(credits.trouble.clone().map(|trouble| {
            div()
                .debug_selector(|| "credits-trouble".into())
                .max_w_full()
                .text_color(theme::fail_text())
                .child(trouble)
        }))
    }

    /// The headings, what is still to come, and where it is all from.
    fn credited(&self, shown: &Shown, width: f32, cx: &mut Context<Self>) -> Div {
        let columns = columns(width);
        let folded = shown.folded_later();
        let first = shown.sections.iter().filter(|section| !section.later);
        let first: Vec<Div> = first
            .map(|section| self.first_heading(section, columns, width, cx))
            .collect();
        let later = shown.sections.iter().filter(|section| section.later);
        let later = later
            .filter(|_| folded.is_none() || self.credits.later)
            .map(|section| {
                heading(section.heading, None).child(grid(&section.entries, columns, width))
            });
        let link = folded.map(|count| {
            let label = if self.credits.later {
                words::SHOW_LESS.to_owned()
            } else {
                words::show_later(count)
            };
            let link = Button::new("later-credits", label, Role::Quiet).compact();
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
            .when(shown.has_credits() && !shown.sources.is_empty(), |all| {
                all.child(sources(shown, quiet("credits-sources")))
            })
    }

    fn first_heading(
        &self,
        section: &Section,
        columns: usize,
        width: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let name = section.heading;
        let is_open = self.credits.open.contains(&name);
        let (count, label) = fold(section.entries.len(), columns, is_open);
        let entries = section.entries.get(..count).unwrap_or_default();
        let button = label.map(|label| {
            Button::new(
                SharedString::from(format!("all-{name}")),
                label,
                Role::Quiet,
            )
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
        heading(name, button).child(grid(entries, columns, width))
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
    let dot = || div().text_color(theme::faint()).child("\u{a0}·\u{a0}");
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
    fn took(&mut self, answer: AlbumCredits) {
        let shown = Shown::of(answer);
        if shown.matched.is_some() {
            self.removed = None;
        }
        self.shown = Some(shown);
    }

    /// A new session, or the hub back with a library that may be another copy.
    pub(super) fn drop_read(&mut self) {
        self.reading = None;
    }
}

#[cfg(test)]
mod tests;
