//! Identify one release without leaving its page. Only the two footer
//! actions write. The comparisons and the decision keep the row that opened
//! the sheet, even if a later credits read overtakes a search.

use gpui::{
    AnyElement, AppContext, Context, Div, Entity, FocusHandle, InteractiveElement, ParentElement,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, anchored, div, point,
    prelude::FluentBuilder, px,
};
use ritornel_client::Error;
use ritornel_contract::methods::{
    IdentificationCompare, IdentificationEditions, IdentificationSearch, Method,
};
use ritornel_contract::{
    AlbumCandidates, ChooseMode, Comparison, ExternalId, IdentificationCompareParams,
    IdentificationEditionsParams, IdentificationOutcome, IdentificationSearchParams,
    MatchComparisons, MatchState, NamedId, ReleaseId,
};
use ritornel_ui::{InteractiveExt as _, OverlayHost, OverlayTier, layer};

use super::Album;
use crate::button::{Button, Role};
use crate::input::{Field, FieldEvent};
use crate::{theme, words};

mod tracks;

const ID: &str = "identify-sheet";

#[derive(PartialEq)]
enum View {
    Albums,
    Review,
    Current(ExternalId),
    Editions(ExternalId),
}

pub(super) struct Sheet {
    pub(super) release: ReleaseId,
    pub(super) seen: String,
    listed: Vec<ExternalId>,
    outcome: IdentificationOutcome,
    subtitle: String,
    count: u32,
    focus: FocusHandle,
    artist: Entity<Field>,
    title: Entity<Field>,
    _fields: [Subscription; 2],
    view: View,
    albums: Option<AlbumCandidates>,
    editions: Option<MatchComparisons>,
    earlier_omitted: u32,
    page_omitted: u32,
    selected: usize,
    reading: Option<Task<()>>,
    error: Option<String>,
}

impl Sheet {
    #[cfg(test)]
    pub(super) fn ready(&self) -> bool {
        self.reading.is_none()
    }

    #[cfg(test)]
    pub(super) fn artist(&self) -> Entity<Field> {
        self.artist.clone()
    }

    pub(super) fn remaining_editions(&self) -> u32 {
        self.editions
            .as_ref()
            .map_or(0, |page| self.earlier_omitted.saturating_add(page.more))
    }

    fn selected(&self) -> Option<&Comparison> {
        self.editions.as_ref()?.comparisons.get(self.selected)
    }

    /// A search never offers refusal, even if it found a listed edition.
    pub(super) fn choice(&self) -> Option<(NamedId, ChooseMode, bool)> {
        let candidate = &self.selected()?.candidate;
        let id = candidate.id()?;
        let listed = self.listed.contains(id);
        if listed && self.outcome == IdentificationOutcome::Chosen {
            return None;
        }
        let can_refuse = listed && matches!(self.view, View::Review | View::Current(_));
        let mode = if listed {
            ChooseMode::Accept
        } else if self.view != View::Review && candidate.edition.is_some() {
            ChooseMode::LookUp
        } else {
            return None;
        };
        Some((id.clone().into(), mode, can_refuse))
    }

    fn read<M: Method>(
        &mut self,
        net: &crate::net::Net,
        params: M::Params,
        apply: impl FnOnce(&mut Sheet, M::Result) + 'static,
        cx: &mut Context<Album>,
    ) where
        M::Params: Send + Sync + 'static,
        M::Result: Send + 'static,
    {
        self.error = None;
        let client = net.client.clone();
        let read = net
            .rt()
            .spawn(async move { client.call::<M>(&params).await });
        // Back, another query, or closing the sheet drops the previous delivery.
        self.reading = Some(cx.spawn(async move |page, cx| {
            let result = read
                .await
                .unwrap_or_else(|join| Err(Error::Transport(join.to_string())));
            let _ = page.update(cx, |page, cx| {
                let Some(sheet) = &mut page.identify else {
                    return;
                };
                sheet.reading = None;
                match result {
                    Ok(answer) => apply(sheet, answer),
                    Err(error) => {
                        sheet.error = Some(if sheet.view == View::Albums {
                            words::credits::search_error(&error)
                        } else {
                            words::credits::identify_error(&error)
                        });
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn compared(&mut self, result: MatchComparisons) {
        // The latest page's more already includes its own omissions. Carry them
        // forward only when another page succeeds, before deduplicating editions.
        let offset = self.editions.as_ref().and_then(|page| page.next_offset);
        self.earlier_omitted = match offset {
            Some(_) => self.earlier_omitted.saturating_add(self.page_omitted),
            None => 0,
        };
        self.page_omitted = result.next_offset.map_or(0, |next| {
            let span = next.saturating_sub(offset.unwrap_or_default());
            result
                .comparisons
                .iter()
                .fold(span, |left, of| left.saturating_sub(of.pressings))
        });
        if let Some(loaded) = &mut self.editions {
            // The hub groups pressings within each page. Keep the first occurrence
            // of each edition across pages so the selected row never moves.
            for next in result.comparisons {
                if let Some(id) = &next.candidate.edition
                    && loaded
                        .comparisons
                        .iter()
                        .any(|of| of.candidate.edition.as_ref() == Some(id))
                {
                    continue;
                }
                loaded.comparisons.push(next);
            }
            loaded.more = result.more;
            loaded.next_offset = result.next_offset;
            return;
        }
        self.selected = if matches!(self.view, View::Current(_)) {
            result
                .comparisons
                .iter()
                .position(|of| of.candidate.id().is_some_and(|id| self.listed.contains(id)))
                .unwrap_or_default()
        } else {
            0
        };
        self.editions = Some(result);
    }
}

impl Album {
    pub(super) fn open_identify(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.identification() else {
            return;
        };
        let release = row.release_id;
        if self.identify.is_some() || self.deciding() {
            return;
        }
        let group = row.matched.as_ref().and_then(|of| of.album.clone());
        let view = match row.state {
            Some(MatchState::Review) => View::Review,
            _ if !self.can_pick(release) => return,
            Some(MatchState::Matched) => group.map_or(View::Albums, View::Current),
            Some(MatchState::Unmatched) => View::Albums,
            _ => return,
        };
        let Some(local) = &row.release else { return };
        let name = local
            .artist
            .clone()
            .unwrap_or_else(|| self.row.artist.to_string());
        let album = local
            .title
            .clone()
            .unwrap_or_else(|| self.row.title.to_string());
        let count = local.track_count;
        let subtitle = format!(
            "{name} · {album} · {}",
            words::plural(count.into(), "track")
        );
        let mut input = |label: &'static str, value| {
            cx.new(|cx| {
                let mut field = Field::new(label, cx);
                field.fill(value, cx);
                field
            })
        };
        let artist = input("Artist", name);
        let title = input("Album", album);
        let fields = [&artist, &title].map(|field| {
            cx.subscribe_in(
                field,
                window,
                |page, _, event: &FieldEvent, window, cx| match event {
                    FieldEvent::Entered => page.search_albums(true, cx),
                    FieldEvent::Escaped => page.close_identify(window, cx),
                    _ => {}
                },
            )
        });
        let focus = cx.focus_handle();
        let page = cx.weak_entity();
        ritornel_ui::set_modal(Some(focus.clone()), window, cx);
        OverlayHost::open(
            ID,
            Some(focus.clone()),
            move |cx| {
                let _ = page.update(cx, |page, cx| {
                    page.drop_identify(cx);
                    cx.notify();
                });
            },
            window,
            cx,
        );
        self.identify = Some(Sheet {
            release,
            seen: row.seen.clone(),
            listed: row
                .matched
                .iter()
                .chain(&row.tied)
                .filter_map(|of| of.id().cloned())
                .collect(),
            outcome: row.outcome.clone(),
            subtitle,
            count,
            focus,
            artist,
            title,
            _fields: fields,
            view,
            albums: None,
            editions: None,
            earlier_omitted: 0,
            page_omitted: 0,
            selected: 0,
            reading: None,
            error: None,
        });
        self.load_view(window, cx);
    }

    pub(crate) fn identify_typing(&self, window: &Window, cx: &gpui::App) -> bool {
        self.identify.as_ref().is_some_and(|sheet| {
            sheet.view == View::Albums
                && (sheet.artist.read(cx).focused(window) || sheet.title.read(cx).focused(window))
        })
    }

    pub(super) fn drop_identify(&mut self, cx: &mut gpui::App) {
        if let Some(sheet) = self.identify.take() {
            ritornel_ui::a11y::clear_modal(&sheet.focus, cx);
            for field in [sheet.artist, sheet.title] {
                field.update(cx, Field::clear_quiet);
            }
        }
    }

    fn close_identify(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.drop_identify(cx);
        OverlayHost::close(ID, true, window, cx);
        cx.notify();
    }

    fn search_albums(&mut self, edited: bool, cx: &mut Context<Self>) {
        let Some(sheet) = &mut self.identify else {
            return;
        };
        if sheet.view != View::Albums || !self.net.changes_library {
            return;
        }
        let text =
            |field: &Entity<Field>| edited.then(|| field.read(cx).committed_text().to_string());
        let params = IdentificationSearchParams {
            release_id: sheet.release,
            artist: text(&sheet.artist),
            title: text(&sheet.title),
        };
        sheet.albums = None;
        sheet.read::<IdentificationSearch>(
            &self.net,
            params,
            |sheet, found| sheet.albums = Some(found),
            cx,
        );
    }

    fn load_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sheet) = &mut self.identify else {
            return;
        };
        let release_id = sheet.release;
        window.focus(&sheet.focus, cx);
        match &sheet.view {
            View::Albums => {
                sheet
                    .artist
                    .update(cx, |field, cx| field.focus_all(window, cx));
                self.search_albums(false, cx);
            }
            View::Review => {
                let params = IdentificationCompareParams { release_id };
                sheet.read::<IdentificationCompare>(&self.net, params, Sheet::compared, cx);
            }
            View::Current(_) | View::Editions(_) => self.load_editions(cx),
        }
    }

    fn load_editions(&mut self, cx: &mut Context<Self>) {
        if self.deciding() || !self.net.changes_library {
            return;
        }
        let Some(sheet) = &mut self.identify else {
            return;
        };
        let (View::Current(album) | View::Editions(album)) = &sheet.view else {
            return;
        };
        if sheet.reading.is_some() {
            return;
        }
        let offset = match &sheet.editions {
            None => None, // Older hubs reject even an explicit zero.
            Some(loaded) if loaded.next_offset.is_some() => loaded.next_offset,
            Some(_) => return,
        };
        let params = IdentificationEditionsParams {
            release_id: sheet.release,
            album: album.clone().into(),
            offset,
        };
        sheet.read::<IdentificationEditions>(&self.net, params, Sheet::compared, cx);
    }

    fn back_to_albums(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.deciding() || !self.net.changes_library {
            return;
        }
        let Some(sheet) = &mut self.identify else {
            return;
        };
        sheet.reading = None;
        sheet.error = None;
        sheet.view = View::Albums;
        sheet.editions = None;
        sheet.earlier_omitted = 0;
        sheet.page_omitted = 0;
        sheet
            .artist
            .update(cx, |field, cx| field.focus_all(window, cx));
        cx.notify();
    }

    pub(super) fn identify_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Some(sheet) = &self.identify else {
            OverlayHost::close(ID, true, window, cx);
            return None;
        };
        if self
            .identification()
            .is_none_or(|row| row.release_id != sheet.release)
            || (!self.net.changes_library && sheet.view != View::Review)
        {
            self.close_identify(window, cx);
            return None;
        }
        let size = window.viewport_size();
        let card = ritornel_ui::within_modal(&sheet.focus, || {
            theme::card(theme::radius::CARD_LG)
                .id(ID)
                .debug_selector(|| ID.into())
                .role(gpui::Role::Dialog)
                .aria_label("Identify album")
                .track_focus(&sheet.focus)
                .on_key_down(cx.listener(|page, key: &gpui::KeyDownEvent, window, cx| {
                    if key.keystroke.key == "escape"
                        && !key.keystroke.modifiers.modified()
                        && !page.identify_typing(window, cx)
                    {
                        page.close_identify(window, cx);
                        cx.stop_propagation();
                    }
                }))
                .w((size.width - px(48.)).min(px(880.)))
                .max_h((size.height - px(64.)).min(px(760.)))
                .flex()
                .flex_col()
                .gap(px(16.))
                .p(px(24.))
                .text_color(theme::dim())
                .text_size(px(theme::text::CONTROL))
                .child(sheet.header(cx))
                .children(sheet.controls(self, window, cx))
                .children(sheet.results(self, cx))
                .children(sheet.footer(self, cx))
        });
        let backdrop = div()
            .id("identify-backdrop")
            .w(size.width)
            .h(size.height)
            .occlude()
            .bg(gpui::black().opacity(0.38))
            .flex()
            .items_center()
            .justify_center()
            .child(card);
        let overlay = anchored().position(point(px(0.), px(0.))).child(backdrop);
        Some(layer(OverlayTier::Modal, overlay))
    }
}

impl Sheet {
    fn header(&self, cx: &mut Context<Album>) -> Div {
        div()
            .flex()
            .items_center()
            .gap(px(12.))
            .flex_none()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(theme::text::PANEL_TITLE.tracked("Identify album", theme::ink()))
                    .child(div().truncate().child(self.subtitle.clone())),
            )
            .child(
                Button::new("close-identify", "Close", Role::Quiet)
                    .name("Close Identify album")
                    .on_click(cx.listener(|page, _, window, cx| page.close_identify(window, cx))),
            )
    }

    fn controls(&self, page: &Album, window: &Window, cx: &mut Context<Album>) -> Option<Div> {
        let row = div().flex_none().flex().items_end().gap(px(12.));
        if self.view != View::Albums {
            return page.net.changes_library.then(|| {
                row.child(
                    Button::new("back-albums", "‹ Albums", Role::Quiet)
                        .compact()
                        .name("Back to album search")
                        .disabled(page.deciding())
                        .on_click(
                            cx.listener(|page, _, window, cx| page.back_to_albums(window, cx)),
                        ),
                )
            });
        }
        let input = |label, field: &Entity<Field>| {
            let focused = field.read(cx).focused(window);
            div().flex_1().min_w_0().child(label).child(
                div()
                    .mt(px(4.))
                    .h(px(34.))
                    .flex()
                    .items_center()
                    .px(px(10.))
                    .rounded(px(8.))
                    .bg(theme::fill())
                    .border_1()
                    .border_color(if focused {
                        theme::focus_ring()
                    } else {
                        theme::line()
                    })
                    .text_color(theme::ink())
                    .child(field.clone()),
            )
        };
        Some(
            row.child(input("Artist", &self.artist))
                .child(input("Album", &self.title))
                .child(
                    Button::new("search-albums", "Search", Role::Primary)
                        .on_click(cx.listener(|page, _, _, cx| page.search_albums(true, cx))),
                ),
        )
    }

    fn results(&self, page: &Album, cx: &mut Context<Album>) -> Option<Div> {
        if let Some(editions) = &self.editions {
            return Some(self.edition_list(editions, page.deciding(), cx));
        }
        if let Some(error) = &self.error {
            return Some(
                div()
                    .debug_selector(|| "identify-error".into())
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(div().text_color(theme::fail_text()).child(error.clone()))
                    .when(self.view != View::Albums, |row| {
                        row.child(
                            Button::new("retry-identify", "Try again", Role::Secondary)
                                .compact()
                                .on_click(
                                    cx.listener(|page, _, window, cx| page.load_view(window, cx)),
                                ),
                        )
                    }),
            );
        }
        if self.reading.is_some() {
            return Some(div().child(match self.view {
                View::Albums => "Searching MusicBrainz…",
                View::Review => "Comparing tracks…",
                _ => "Looking up editions…",
            }));
        }
        if self.view == View::Albums {
            let results = self.albums.as_ref()?;
            if results.albums.is_empty() {
                return Some(div().child("No albums found"));
            }
            let rows = results.albums.iter().enumerate().map(|(i, album)| {
                let group = album.album.clone();
                let label = format!("Show editions of {} by {}", album.title, album.artist);
                ritornel_ui::reveal_focus(
                    div()
                        .id(("album-result", i))
                        .debug_selector(move || format!("album-result-{i}"))
                        .keyboard_button(label, theme::focus_ring())
                        .p(px(10.))
                        .rounded(px(8.))
                        .hover(theme::hovered)
                        .active(theme::pressed)
                        .child(
                            div()
                                .truncate()
                                .text_color(theme::ink())
                                .font_weight(theme::text::WEIGHT_MEDIUM)
                                .child(album.title.clone()),
                        )
                        .child(tracks::album_facts(album, self.count))
                        .on_click(cx.listener(move |page, _, window, cx| {
                            if let Some(sheet) = &mut page.identify
                                && page.net.changes_library
                                && sheet.albums.is_some()
                                && sheet.view == View::Albums
                            {
                                for field in [&sheet.artist, &sheet.title] {
                                    field.update(cx, |field, cx| {
                                        field.fill(field.committed_text().clone(), cx);
                                    });
                                }
                                sheet.view = View::Editions(group.clone());
                                page.load_view(window, cx);
                            }
                        })),
                )
            });
            return Some(
                div().flex().flex_col().min_h_0().child(
                    div()
                        .id("album-results")
                        .debug_selector(|| "album-results".into())
                        .max_h(px(480.))
                        .overflow_y_scroll()
                        .children(rows),
                ),
            );
        }
        None
    }

    fn edition_list(
        &self,
        editions: &MatchComparisons,
        deciding: bool,
        cx: &mut Context<Album>,
    ) -> Div {
        let rows = editions.comparisons.iter().enumerate().map(|(i, of)| {
            let current = matches!(
                self.outcome,
                IdentificationOutcome::Chosen | IdentificationOutcome::Attached
            ) && of.candidate.id().is_some_and(|id| self.listed.contains(id));
            let facts = tracks::edition(of, current);
            let active = i == self.selected;
            ritornel_ui::reveal_focus(
                div()
                    .id(("edition", i))
                    .debug_selector(move || format!("edition-{i}"))
                    .keyboard_button(facts.clone(), theme::focus_ring())
                    .aria_toggled(active.into())
                    .rounded(px(8.))
                    .px(px(10.))
                    .py(px(6.))
                    .truncate()
                    .when(active, |row| row.bg(theme::fill()).text_color(theme::ink()))
                    .hover(theme::hovered_on_fill)
                    .active(theme::pressed)
                    .child(facts)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        if !page.deciding()
                            && let Some(sheet) = &mut page.identify
                        {
                            sheet.selected = i;
                            cx.notify();
                        }
                    })),
            )
        });
        let remaining = self.remaining_editions();
        let more = (remaining > 0).then(|| {
            let count = words::plural(remaining.into(), "more edition");
            div()
                .debug_selector(|| "remaining-editions".into())
                .child(format!("{count} on MusicBrainz"))
        });
        let paged = editions.next_offset.is_some() && self.view != View::Review;
        let mut list = div()
            .id("edition-list")
            .debug_selector(|| "edition-list".into())
            .flex_none()
            .max_h(px(132.))
            .overflow_y_scroll()
            .children(rows);
        let mut body = div().flex().flex_col().min_h_0().gap(px(12.));
        if paged {
            let label = if self.error.is_some() {
                "Try again"
            } else {
                "Load more editions"
            };
            let button = Button::new("more-editions", label, Role::Quiet)
                .compact()
                .busy(self.reading.is_some())
                .disabled(deciding)
                .on_click(cx.listener(|page, _, _, cx| page.load_editions(cx)));
            let note = self.error.as_ref().map(|why| {
                div()
                    .debug_selector(|| "edition-error".into())
                    .text_color(theme::fail_text())
                    .child(why.clone())
            });
            let controls = div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(button)
                .children(note.or(more).map(|text| text.flex_1().min_w_0()));
            body = body.child(list).child(controls);
        } else {
            list = list.children(more.map(|text| text.px(px(10.))));
            body = body.child(list);
        }
        let lookup = words::credits::lookup(editions);
        if let Some(note) = lookup {
            body = body.child(
                div()
                    .flex_none()
                    .debug_selector(|| "lookup-note".into())
                    .child(note),
            );
        }
        match self.selected() {
            Some(selected) => body.child(tracks::table(selected, self.selected, editions)),
            None if !paged => body.child("No editions found"),
            None => body,
        }
    }

    fn footer(&self, page: &Album, cx: &mut Context<Album>) -> Option<Div> {
        let (_, _, refuse) = self.choice()?;
        if !page.net.changes_library {
            return None;
        }
        let action = |id: &'static str, label: &'static str, role, refuse| {
            Button::new(id, label, role)
                .busy(page.deciding())
                .disabled(!page.can_pick(self.release))
                .on_click(cx.listener(move |page, _, _, cx| page.pick(refuse, cx)))
        };
        Some(
            div()
                .flex_none()
                .flex()
                .justify_end()
                .items_center()
                .gap(px(12.))
                .when(refuse, |row| {
                    row.child(action(
                        "refuse-edition",
                        words::credits::NOT_THIS,
                        Role::Quiet,
                        true,
                    ))
                })
                .child(action(
                    "confirm-match",
                    "Confirm match",
                    Role::Primary,
                    false,
                )),
        )
    }
}
