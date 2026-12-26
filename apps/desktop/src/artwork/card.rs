//! The centred card. Only the rows of pictures scroll.

use gpui::{
    Context, InteractiveElement, IntoElement, ObjectFit, ParentElement, Render,
    StatefulInteractiveElement, Styled, StyledImage, Window, div, img, prelude::FluentBuilder, px,
};
use ritornel_ui::InteractiveExt as _;

use super::*;
use crate::button::{IconShape, IconVariant, icon_button};
use crate::theme::{self, radius, space, text};

const GAP: f32 = space::XXL;

struct Grid {
    columns: usize,
    width: f32,
    side: f32,
}

impl Grid {
    fn new(width: f32, count: usize) -> Self {
        let (columns, card) = if count <= 1 || width < 640. {
            (1, 400_f32)
        } else if count == 2 || width < 968. {
            (2, 744.)
        } else {
            (3, 936.)
        };
        let width = card.min(width - 2. * space::XL);
        let side = (width - (columns + 1) as f32 * GAP) / columns as f32;
        Self {
            columns,
            width,
            side,
        }
    }
}

fn sources(tile: &ArtworkTile) -> String {
    if tile.kind == ArtworkTileKind::Own {
        return "Files".into();
    }
    tile.sources
        .iter()
        .map(|source| source.name.as_str())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn details(tile: &ArtworkTile) -> String {
    let mut parts = Vec::new();
    if let Some((w, h)) = tile.width.zip(tile.height) {
        parts.push(format!("{w} × {h}"));
    }
    if tile.cassette_only {
        parts.push("Cassette".into());
    }
    if !tile.sources.is_empty() && tile.sources.iter().all(|s| s.edition_unsure) {
        parts.push("Possibly another edition".into());
    }
    parts.join(" · ")
}

fn progress(offers: &ArtworkOffers, looking: bool) -> String {
    use ArtworkKeyState::*;
    let mut words = Vec::new();
    if let Some(state) = &offers.pick_state {
        words.push(match state {
            Asking => "Fetching selection…",
            Off => "Lookups off",
            NoToken => "Token missing",
            TokenRefused => "Token refused",
            NotThere => "Selection no longer at source",
            NotNow | NotAsked | There => "Selection unavailable",
            Unrecognized(word) => word,
        });
    }
    if (looking || offers.keys.iter().any(|key| key.state == Asking))
        && offers.pick_state != Some(Asking)
    {
        words.push("Looking…");
    }
    if words.is_empty() && offers.tiles.is_empty() {
        words.push("No pictures found");
    }
    words.join(" · ")
}

impl Chooser {
    fn tile(
        &self,
        tile: &ArtworkTile,
        manual: bool,
        side: f32,
        pixels: u32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let selected = if manual {
            tile.is_chosen
        } else {
            tile.is_automatic
        };
        let automatic = manual && tile.is_automatic;
        let source = sources(tile);
        let caption = details(tile);
        let picture = tile
            .image_id
            .and_then(|id| self.pictures.peek(id.into(), pixels));
        let edge = if selected {
            theme::acc()
        } else {
            theme::on_media::art_edge()
        };
        let well = div()
            .relative()
            .size(px(side))
            .rounded(px(radius::CARD_SM))
            .overflow_hidden()
            .bg(theme::fill())
            .children(picture.map(|image| img(image).size_full().object_fit(ObjectFit::Contain)))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(radius::CARD_SM))
                    .border(px(if selected { 2. } else { 1. }))
                    .border_color(edge)
                    .when(!selected, |ring| {
                        ring.hover(|s| s.border_color(theme::acc()))
                    }),
            )
            .when(selected, |well| {
                well.child(
                    div()
                        .absolute()
                        .top(px(12.))
                        .right(px(12.))
                        .size(px(22.))
                        .rounded_full()
                        .bg(theme::acc())
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(crate::icons::icon("check", 13., theme::bg())),
                )
            });
        let id = tile.tile_id.clone();
        let own = tile.kind == ArtworkTileKind::Own;
        let no_change = tile.is_chosen || (own && !manual);
        let (choice, message) = if own {
            (ArtworkChoice::Automatic {}, self.labels.restored.into())
        } else {
            let choice = ArtworkChoice::Tile {
                tile_id: id.clone(),
            };
            (choice, format!("{} {source}", self.labels.picked))
        };
        let tile = div()
            .id(gpui::SharedString::from(format!("picture-{id}")))
            .debug_selector(move || format!("picture-{id}"))
            .w(px(side))
            .flex_none()
            .flex()
            .flex_col()
            .rounded(px(radius::CARD_SM))
            .keyboard_button(format!("{source} {caption}"), theme::focus_ring())
            .aria_toggled(selected.into())
            .cursor_pointer()
            .child(well)
            .child(
                div()
                    .mt(px(space::MD))
                    .flex()
                    .gap(px(space::SM))
                    .items_center()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(px(text::ROW_TITLE))
                            .font_weight(text::WEIGHT_MEDIUM)
                            .child(source),
                    )
                    .when(automatic, |line| {
                        line.child(
                            div()
                                .debug_selector(|| "automatic-badge".into())
                                .flex_none()
                                .text_size(px(text::LABEL))
                                .text_color(theme::dim())
                                .child("Automatic"),
                        )
                    }),
            )
            .child(
                div()
                    .min_h(px(18.))
                    .text_size(px(text::LABEL))
                    .text_color(theme::dim())
                    .child(caption),
            );
        ritornel_ui::reveal_focus(if no_change {
            tile.on_click(cx.listener(|_, _, _, cx| cx.emit(Done(None))))
        } else {
            tile.on_click(cx.listener(self.select(choice, message)))
        })
    }

    fn action(
        &self,
        label: &'static str,
        choice: ArtworkChoice,
        message: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        div()
            .id(label)
            .debug_selector(move || label.into())
            .h(px(30.))
            .flex()
            .items_center()
            .font_weight(text::WEIGHT_MEDIUM)
            .map(|button| {
                if matches!(choice, ArtworkChoice::None {})
                    && self
                        .offers
                        .as_ref()
                        .is_some_and(|o| o.in_force == ArtworkInForce::None)
                {
                    button.text_color(theme::faint())
                } else {
                    button
                        .cursor_pointer()
                        .keyboard_button(label, theme::focus_ring())
                        .hover(|style| style.text_color(theme::acc()))
                        .on_click(cx.listener(self.select(choice, message.into())))
                }
            })
            .child(label)
    }

    fn card(&mut self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let size = window.viewport_size();
        let offers = self.offers.as_ref();
        let tiles = offers.map_or(&[][..], |o| o.tiles.as_slice());
        let manual = offers.is_some_and(chosen);
        let layout = Grid::new(size.width.into(), tiles.len());
        let pixels = self
            .net
            .bucket((layout.side * window.scale_factor()).ceil() as u32);
        self.pictures.set_sizes(&[pixels]);
        for id in tiles.iter().filter_map(|t| t.image_id) {
            self.pictures
                .fetch(&self.net, id.into(), pixels, cx, |card| &mut card.pictures);
        }
        let status = self.problem.map_or_else(
            || offers.map_or_else(|| "Loading…".into(), |o| progress(o, self.looking)),
            str::to_owned,
        );
        let labels = self.labels;
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(space::LG))
            .pt(px(14.))
            .pr(px(space::XL))
            .pb(px(space::XL))
            .pl(px(GAP))
            .child(text::PANEL_TITLE.tracked(labels.heading, theme::ink()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(text::LABEL))
                    .text_color(theme::dim())
                    .child(status),
            )
            .child(
                icon_button("close-chooser", "close", "Close")
                    .variant(IconVariant::Subtle)
                    .icon_size(10.)
                    .shape(IconShape::Circle)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Done(None)))),
            );
        let grid = div()
            .id("artwork-grid")
            .debug_selector(|| "artwork-grid".into())
            .min_h_0()
            .overflow_y_scroll()
            .px(px(GAP))
            .flex()
            .flex_col()
            .gap(px(GAP))
            .children(tiles.chunks(layout.columns).map(|row| {
                div().flex().flex_none().gap(px(GAP)).children(
                    row.iter()
                        .map(|t| self.tile(t, manual, layout.side, pixels, cx)),
                )
            }));
        let footer = div()
            .debug_selector(|| "artwork-footer".into())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(GAP))
            .mt(px(space::XL))
            .border_t_1()
            .border_color(theme::line())
            .pt(px(space::LG))
            .pb(px(14.))
            .px(px(GAP))
            .child(self.action(labels.empty, ArtworkChoice::None {}, labels.removed, cx))
            .when(manual, |foot| {
                foot.child(self.action(
                    labels.automatic,
                    ArtworkChoice::Automatic {},
                    labels.restored,
                    cx,
                ))
            });
        theme::card(radius::SHEET)
            .debug_selector(|| "artwork-card".into())
            .w(px(layout.width))
            .max_h(size.height - px(2. * crate::upnext::BOTTOM))
            .flex()
            .flex_col()
            .overflow_hidden()
            .occlude()
            .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
            .child(header)
            .child(grid)
            .when(offers.is_some(), |card| card.child(footer))
    }
}

impl Render for Chooser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let card = ritornel_ui::within_modal(&self.focus.clone(), || self.card(window, cx));
        let backdrop = div()
            .id("artwork-chooser")
            .track_focus(&self.focus)
            .role(gpui::Role::Dialog)
            .aria_label(self.labels.heading)
            .absolute()
            .inset_0()
            .size_full()
            .occlude()
            .font_family(crate::platform::UI_FONT)
            .text_color(theme::ink())
            .text_size(px(text::BODY))
            .line_height(gpui::relative(text::BODY_LINE_HEIGHT))
            .bg(theme::scrim::dim())
            .flex()
            .items_center()
            .justify_center()
            .on_any_mouse_down(cx.listener(|_, _, _, cx| {
                cx.stop_propagation();
                cx.emit(Done(None));
            }))
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_key_down(cx.listener(|card, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.emit(Done(None));
                } else {
                    ritornel_ui::handle_tab_navigation(event, Some(&card.focus), window, cx);
                }
                cx.stop_propagation();
            }))
            .child(card);
        ritornel_ui::layer(ritornel_ui::OverlayTier::Modal, backdrop)
    }
}

#[cfg(test)]
mod tests;
