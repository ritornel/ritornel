//! The shared album and artist header. The album cover stays beside the songs.
//! The title moves only far enough for Play. The secondary controls
//! fade in place, and the player bar stays independent of the scroll.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ObjectFit, ParentElement,
    RenderImage, Rgba, SharedString, StatefulInteractiveElement, Styled, StyledImage, Window, div,
    img, linear_color_stop, linear_gradient, prelude::FluentBuilder, px,
};
use image::RgbaImage;
use ritornel_ui::InteractiveExt as _;
use unicode_segmentation::UnicodeSegmentation;

use crate::button::{Button, Role};
use crate::frost;
use crate::icons::icon;
use crate::player::Doing;
use crate::theme;
use crate::tracked::{Tracked, tracked};

/// The banner's height, and the strip that is left of it.
pub(crate) const HEIGHT: f32 = 214.;
pub(crate) use crate::library_header::STRIP;
/// How far it slides before only the strip is left.
pub(crate) const SLIDE: f32 = HEIGHT - STRIP;
/// Between the banner and what is under it.
pub(crate) const BELOW: f32 = 36.;
/// Scroll progress where the options half and facts finish fading, before Play
/// begins rounding its right corners into a circle.
const DETAIL_FROM: f32 = 0.13;
const DETAIL_END: f32 = 0.23;
const JOINED_END: f32 = 0.33;

/// What a page's banner shows.
pub(crate) struct Banner {
    pub title: SharedString,
    pub facts: String,
    pub year: Option<i64>,
    pub release: Option<AnyElement>,
    /// The way out: to all the artists, or to the record's artist.
    pub up_label: SharedString,
    /// Whether there is anything to play yet.
    pub playable: bool,
    /// On artist pages the way back leads to the collection.
    pub artist: Option<ritornel_contract::ArtistId>,
    pub choose_pictures: bool,
    /// A wide photograph cut by the hub. The blur fills in until it arrives.
    pub header: Option<Arc<RenderImage>>,
    /// The picture blurred, or a record's soft colour blurred, and when it came.
    pub backdrop: Option<(Arc<RenderImage>, Instant)>,
    /// The deep colour under the picture while it comes.
    pub color: Option<Rgba>,
    /// Reserve the portrait column during a shared picture transition.
    pub expects_portrait: bool,
    /// An artist's portrait, standing clear at the right, and when it came.
    pub portrait: Option<(Arc<RenderImage>, Instant)>,
    /// The picture's opacity and scale, for an artist's entrance.
    pub picture: (f32, f32),
    /// The line at its foot, from the page's margin.
    pub line: Option<AnyElement>,
}

/// What the way out does.
pub(crate) type Up<V> = Rc<dyn Fn(&mut V, &mut Context<V>)>;
/// Play and the adjacent queue and shuffle choices.
pub(crate) type Play<V> = Rc<dyn Fn(&mut V, Doing, &mut Context<V>)>;

/// What the banner's controls do.
pub(crate) struct Actions<V> {
    pub up: Up<V>,
    /// Plays or queues the songs shown by the page.
    pub play: Play<V>,
}

/// Positions relative to the visible top of the header. No clock runs here:
/// scrolling back to the same point always produces the same layout.
struct Layout {
    up: f32,
    title: f32,
    up_height: f32,
    line: f32,
    indent: f32,
    buttons: f32,
    collapse: f32,
    detail: f32,
    joined: f32,
    year_space: f32,
    progress: f32,
}

impl Layout {
    fn at(progress: f32, reduced: bool) -> Self {
        // With reduced motion, change between two fixed arrangements as soon
        // as the full header no longer fits. Keep the strip centred in the gap.
        let (p, offset) = if !reduced {
            (progress, 0.)
        } else if progress * SLIDE <= 16. {
            (0., 0.)
        } else {
            (1., (1. - progress) * SLIDE / 2.)
        };
        let between = |from: f32, to: f32| from + (to - from) * p;
        let stage = |from: f32, to: f32| ((p - from) / (to - from)).clamp(0., 1.);
        // The button gives up its label before it reaches the heading.
        // The title shifts once, by the diameter of Play plus a 12 pt gap.
        let aside = stage(0.06, 0.39);
        Self {
            up: offset + between(96., 30.),
            title: offset + between(28., 8.),
            up_height: between(24., 17.),
            progress: p,
            line: between(62., 19.),
            indent: 48. * aside * aside * (3. - 2. * aside),
            buttons: offset + between(148., 10.),
            collapse: stage(0.08, 0.34),
            detail: 1. - stage(DETAIL_FROM, DETAIL_END),
            joined: 1. - stage(DETAIL_END, JOINED_END),
            year_space: 56. * (1. - stage(JOINED_END, 0.75)),
        }
    }

    fn heading(
        &self,
        text: SharedString,
        column: f32,
        room: f32,
        ink: Rgba,
        window: &Window,
    ) -> Tracked {
        // Pick the opening size against the original column. Re-fitting
        // against the changing width during collapse would jump between sizes.
        let size = [60., 52., 46.]
            .into_iter()
            .find(|&size| {
                tracked(text.clone(), size, 62., FontWeight::BOLD, ink, -0.034).width(window)
                    <= column
            })
            .unwrap_or(40.);
        let set = |name| {
            tracked(name, size, self.line, FontWeight::BOLD, ink, -0.034).toward(
                15.,
                -0.02,
                self.progress,
            )
        };
        fit(&text, room, window, set)
    }
}

fn fit(
    text: &SharedString,
    room: f32,
    window: &Window,
    set: impl Fn(SharedString) -> Tracked,
) -> Tracked {
    let full = set(text.clone());
    if full.width(window) <= room {
        return full;
    }
    let ends: Vec<usize> = text.grapheme_indices(true).map(|(at, _)| at).collect();
    let shortened = |end: usize| set(format!("{}…", text[..end].trim_end()).into());
    let fit = ends.partition_point(|&end| shortened(end).width(window) <= room);
    shortened(ends.get(fit.saturating_sub(1)).copied().unwrap_or(0))
}

/// How far along `ms` from `at`, eased out; and whether it is still going.
fn came(at: Instant, ms: f32) -> (f32, bool) {
    let t = (at.elapsed().as_secs_f32() * 1000. / ms).clamp(0., 1.);
    (1. - (1. - t).powi(3), t < 1.)
}

/// The same dark backing for a header and the interval between two headers.
pub(crate) fn on_dark(element: gpui::Div) -> gpui::Div {
    let dark = theme::on_media::dark();
    element
        .bg(dark)
        .children(frost::piece(frost::Fill::Solid(dark), 1.))
}

impl Banner {
    /// The banner drawn with the page scrolled `top` points (below zero
    /// while it stretches past its top): where it is, and its fades.
    /// Whether anything in it is still coming in. It runs `width` across,
    /// to the window's edge; what is written on it keeps to the page's
    /// margins, `gutter` at the left and `right` at the right,
    /// including any room for the album cover and Up next.
    #[allow(clippy::too_many_arguments, reason = "the banner's place on the page")]
    pub(crate) fn render<V: 'static>(
        self,
        top: f32,
        width: f32,
        gutter: f32,
        right: f32,
        actions: &Actions<V>,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> (AnyElement, bool) {
        let mut animating = false;
        let artist = self.artist.is_some();
        let round_portrait = self.header.is_some();
        let p = (top / SLIDE).clamp(0., 1.);
        let layout = Layout::at(p, cx.reduce_motion());
        // Counter the artwork's travel, leaving elastic overscroll alone.
        let offset = p * SLIDE;
        // On the picture the words are light, whatever the palette.
        let ink = theme::on_media::ink();
        let dim = theme::on_media::dim();
        let fill = theme::on_media::fill();

        let mut banner = div()
            .debug_selector(|| "banner".into())
            .absolute()
            .left_0()
            .top(px(-top.min(SLIDE)))
            .w(px(width))
            .h(px(HEIGHT))
            .overflow_hidden()
            .when_some(self.artist, |banner, id| {
                banner.on_mouse_down(gpui::MouseButton::Right, move |event, window, cx| {
                    cx.stop_propagation();
                    crate::menu::artist_pictures(id, event.position, window, cx);
                })
            });
        // Dark album pages carry the same wash through the header and rows.
        // Portraits and the light appearance need a dark ground for the text.
        if artist || !theme::dark() {
            banner = on_dark(banner);
            if let Some(color) = self.color {
                banner = banner
                    .child(div().absolute().size_full().bg(color))
                    .children(frost::piece(frost::Fill::Solid(color), 1.));
            }
            let left = theme::scrim::banner_left();
            if let Some(header) = self.header {
                let opacity = self.picture.0;
                banner = banner
                    .child(
                        img(header.clone())
                            .debug_selector(|| "artist-header".into())
                            .absolute()
                            .size_full()
                            .object_fit(ObjectFit::Cover)
                            .opacity(opacity),
                    )
                    .children(frost::piece(frost::Fill::Picture(header), opacity));
            } else if let Some((picture, at)) = &self.backdrop {
                // The blur's box runs 60 points past each edge; the picture
                // covers it, at the centre across and 30% down. Arriving at an
                // artist it comes up and eases into place from a little larger,
                // about the banner's centre.
                let (opacity, scale) = self.picture;
                let side = (width + 120.).max(HEIGHT + 120.);
                let left = -60. + (width + 120. - side) / 2.;
                let top = -60. + 0.3 * (HEIGHT + 120. - side);
                let grown = side * scale;
                let (centre_x, centre_y) = (width / 2., HEIGHT / 2.);
                let (shown, going) = came(*at, theme::motion::SLOW_MS);
                animating |= going;
                let (x, y) = (
                    centre_x + (left - centre_x) * scale,
                    centre_y + (top - centre_y) * scale,
                );
                banner = banner
                    .child(
                        img(Arc::clone(picture))
                            .debug_selector(|| "banner-blur".into())
                            .absolute()
                            .left(px(x))
                            .top(px(y))
                            .size(px(grown))
                            .object_fit(ObjectFit::Cover)
                            .opacity(shown * opacity),
                    )
                    .children(
                        frost::piece(frost::Fill::Picture(Arc::clone(picture)), shown * opacity)
                            .map(|piece| piece.left(px(x)).top(px(y)).size(px(grown))),
                    );
            }
            let gloom = |toward, (from, to): (Rgba, Rgba), end| {
                frost::piece(
                    frost::Fill::Gradient {
                        toward,
                        from,
                        to,
                        start: 0.,
                        end,
                    },
                    1.,
                )
            };
            let scrim = theme::scrim::dim();
            let bottom = theme::scrim::banner_bottom();
            banner = banner
                .children(frost::piece(frost::Fill::Solid(scrim), 1.))
                .children(gloom(frost::Toward::Right, left, 0.8))
                .children(gloom(frost::Toward::Up, bottom, 0.6))
                // `brightness(0.6)`.
                .child(div().absolute().size_full().bg(scrim))
                // Darker where the words are, so they read on any picture.
                .child(div().absolute().size_full().bg(linear_gradient(
                    90.,
                    linear_color_stop(left.0, 0.),
                    linear_color_stop(left.1, 0.8),
                )))
                .child(div().absolute().size_full().bg(linear_gradient(
                    0.,
                    linear_color_stop(bottom.0, 0.),
                    linear_color_stop(bottom.1, 0.6),
                )));
        }

        // The portrait fades as the strip comes. Its mask travels with it
        // between the wall and the banner.
        if let Some((portrait, at)) = &self.portrait {
            let (shown, going) = came(*at, theme::motion::SLOW_MS);
            animating |= going;
            let opacity = (1. - p * 1.25).max(0.) * shown;
            if opacity > 0. {
                banner = banner.child(
                    div()
                        .absolute()
                        .top_0()
                        .right_0()
                        .debug_selector(|| "banner-portrait".into())
                        .w(px(portrait_wide(width)))
                        .h_full()
                        .opacity(opacity)
                        .child(
                            img(Arc::clone(portrait))
                                .size_full()
                                .object_fit(ObjectFit::Fill),
                        )
                        .when(round_portrait, |box_| {
                            let width = portrait_wide(width);
                            let side = width.min(ROUND_SIDE);
                            box_.child(
                                div()
                                    .absolute()
                                    .left(px((width - side) / 2.))
                                    .top(px((HEIGHT - side) / 2.))
                                    .size(px(side))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(theme::on_media::art_edge()),
                            )
                        })
                        .children(frost::piece(
                            frost::Fill::Picture(Arc::clone(portrait)),
                            opacity,
                        )),
                );
            }
        }

        // Only the artist portrait fades away to make more room for text.
        let full = width - right;
        let column = if self.expects_portrait {
            full.min(width - portrait_wide(width) - 16.)
        } else {
            full
        };
        let words_right = column + (full - column) * ((p - 0.8) / 0.2).max(0.);
        banner = banner.children(
            self.line
                .map(|line| div().absolute().left(px(gutter)).bottom_0().child(line)),
        );

        let left = gutter + layout.indent;
        let room = (words_right - left).max(0.);
        let up = Rc::clone(&actions.up);
        let year = self.year.filter(|_| layout.detail > 0.);
        let reserve = 28.
            + if self.year.is_some() {
                layout.year_space
            } else {
                0.
            };
        let credit = fit(&self.up_label, room - reserve, window, |name| {
            tracked(
                name,
                if artist { 16. } else { 20. },
                layout.up_height,
                FontWeight(550.),
                ink,
                -0.015,
            )
            .toward(13., 0., layout.progress)
        });
        let after_credit = left + credit.width(window) + 14.;
        let up_button = div()
            .id("banner-up")
            .debug_selector(|| "banner-up".into())
            .absolute()
            .left(px(left - if artist { 5. } else { 3. }))
            .top(px(offset + layout.up))
            .h(px(layout.up_height))
            .px(px(3.))
            .rounded(px(5.))
            .flex()
            .items_center()
            .gap(px(2.))
            .hover(|style| style.bg(fill))
            .when(artist, |link| link.child(icon("back", 14., dim)))
            .keyboard_button(self.up_label, ink)
            .child(credit)
            .active(theme::pressed)
            .on_click(cx.listener(move |view, _, _, cx| up(view, cx)));
        let title = div()
            .debug_selector(|| "banner-title".into())
            .absolute()
            .left(px(left))
            .top(px(offset + layout.title))
            .w(px(room))
            .h(px(layout.line))
            .child(layout.heading(self.title, column - gutter, room, ink, window));

        banner = banner.child(title).child(up_button);
        if let Some(year) = year {
            banner = banner.child(
                div()
                    .absolute()
                    .left(px(after_credit))
                    .top(px(offset + layout.up))
                    .text_size(px(17.))
                    .line_height(px(layout.up_height))
                    .text_color(dim)
                    .opacity(layout.detail)
                    .child(format!("·  {year}")),
            );
        }
        let play = Rc::clone(&actions.play);
        let mut controls = div()
            .absolute()
            .left(px(gutter))
            .top(px(offset + layout.buttons))
            .w(px(words_right - gutter))
            .flex()
            .items_center()
            .child(
                Button::new("banner-play", "Play", Role::MediaPrimary)
                    .icon("play")
                    .disabled(!self.playable)
                    .collapse(layout.collapse)
                    .joined(layout.joined)
                    .on_click(cx.listener(move |view, _, _, cx| play(view, Doing::Play, cx))),
            );
        if layout.detail > 0. {
            let run = Rc::clone(&actions.play);
            let options = Button::new("banner-options", "Playback options", Role::MediaOptions)
                .icon("chevron")
                .menu_open(crate::menu::is_open("playback-options", cx))
                .disabled(!self.playable)
                .on_click(cx.listener(move |_, event: &gpui::ClickEvent, window, cx| {
                    let entries = playback_entries(cx.entity().downgrade(), Rc::clone(&run));
                    crate::menu::popup(
                        "playback-options".into(),
                        entries,
                        event.position(),
                        window,
                        cx,
                    );
                }));
            let facts = div()
                .debug_selector(|| "banner-facts".into())
                .min_w_0()
                .truncate()
                .text_size(px(13.))
                .line_height(px(17.))
                .text_color(dim)
                .font_features(crate::bar::tabular())
                .flex()
                .items_center()
                .children(self.release)
                .child(div().min_w_0().truncate().child(self.facts));
            controls = controls.child(
                div()
                    .opacity(layout.detail)
                    .flex()
                    .items_center()
                    .flex_1()
                    .min_w_0()
                    .child(options)
                    .child(div().flex_1().min_w(px(16.)))
                    .child(facts),
            );
        }
        banner = banner.child(controls);
        if self.choose_pictures
            && layout.detail > 0.
            && let Some(artist_id) = self.artist
        {
            use ritornel_contract::ArtworkSubject::{ArtistHeader, ArtistPortrait};
            let group = "artist-pictures";
            banner = banner.group(group).child(
                div()
                    .absolute()
                    .right(px(right))
                    .top(px(offset + theme::space::LG))
                    .flex()
                    .gap(px(theme::space::MD))
                    .child(crate::artwork::chooser_button(
                        ArtistHeader { artist_id },
                        group,
                    ))
                    .child(crate::artwork::chooser_button(
                        ArtistPortrait { artist_id },
                        group,
                    )),
            );
        }
        (banner.into_any_element(), animating)
    }
}

fn playback_entries<V: 'static>(
    view: gpui::WeakEntity<V>,
    run: Play<V>,
) -> Vec<Option<crate::menu::Entry>> {
    let item = |label, action| {
        let run = Rc::clone(&run);
        let view = view.clone();
        crate::menu::item(label, move |_, cx| {
            let _ = view.update(cx, |view, cx| run(view, action, cx));
        })
    };
    vec![
        item("Play Next", Doing::Next),
        item("Play Last", Doing::Last),
        crate::menu::SEPARATOR,
        item("Shuffle", Doing::Shuffle),
    ]
}

/// How much of the portrait's width, from its left edge, melts into the
/// blur (`mask-image: linear-gradient(90deg, transparent, #000 52%)`).
const MELT: f32 = 0.52;

/// How wide an artist's portrait stands in a banner `width` points across.
pub(crate) fn portrait_wide(width: f32) -> f32 {
    (width * 0.4).min(380.)
}

/// Where a picture `iw` by `ih` lies in a box `w` by `h`, its left and top
/// and its size: it covers the box, kept at the middle across and 30% down
/// (`object-fit: cover; object-position: center 30%`).
fn placed(iw: f32, ih: f32, w: f32, h: f32) -> (f32, f32, f32, f32) {
    let (iw, ih) = (iw.max(1.), ih.max(1.));
    let scale = (w / iw).max(h / ih);
    let (dw, dh) = (iw * scale, ih * scale);
    ((w - dw) * 0.5, (h - dh) * 0.3, dw, dh)
}

const ROUND_SIDE: f32 = HEIGHT - 40.;

/// Over a separate photograph the portrait stays round. Keep the transparent
/// margin in the image so the same box and mask travel to and from the wall.
pub(crate) fn round(source: &RgbaImage, w: u32, h: u32) -> RenderImage {
    let side = ((h as f32 * ROUND_SIDE / HEIGHT).round() as u32)
        .min(w)
        .max(1);
    let crop = source.width().min(source.height());
    let square = image::imageops::crop_imm(
        source,
        (source.width() - crop) / 2,
        ((source.height() - crop) as f32 * crate::covers::TILE_DOWN).round() as u32,
        crop,
        crop,
    );
    let mut face =
        image::imageops::resize(&*square, side, side, image::imageops::FilterType::Triangle);
    let radius = side as f32 / 2.;
    for (x, y, pixel) in face.enumerate_pixels_mut() {
        let distance = (x as f32 + 0.5 - radius).hypot(y as f32 + 0.5 - radius);
        pixel.0.swap(0, 2);
        pixel.0[3] = (255. * (radius + 0.5 - distance).clamp(0., 1.)).round() as u8;
    }
    let mut out = RgbaImage::new(w.max(1), h.max(1));
    let left = (w.saturating_sub(side) / 2).into();
    let top = (h.saturating_sub(side) / 2).into();
    image::imageops::replace(&mut out, &face, left, top);
    RenderImage::new(vec![image::Frame::new(out)])
}

/// An artist's portrait as its box in the banner shows it, `w` by `h`
/// device pixels: cropped as [`placed`] places it, and its left edge melting
/// to nothing, the mask's ramp made its alpha. GPUI has no mask, so the
/// ramp is in the picture, which is drawn whole and exact at any scale. In
/// BGRA, as GPUI takes it.
pub(crate) fn melted(source: &RgbaImage, w: u32, h: u32) -> RenderImage {
    let (w, h) = (w.max(1), h.max(1));
    let (sw, sh) = (source.width().max(1), source.height().max(1));
    let (x, y, dw, _) = placed(sw as f32, sh as f32, w as f32, h as f32);
    // The part of the picture the box shows, in the picture's own pixels,
    // with a margin for the resampling filter to read past its edge; it is
    // drawn at its size and the box cut from that, so that where it is cut
    // is off by half a device pixel at most, and a picture of any shape
    // costs no more than its box.
    let scale = dw / sw as f32;
    let (from_x, from_y) = (-x / scale, -y / scale);
    let (to_x, to_y) = (from_x + w as f32 / scale, from_y + h as f32 / scale);
    let margin = 2.;
    let (left, top) = (
        ((from_x - margin).floor().max(0.) as u32).min(sw - 1),
        ((from_y - margin).floor().max(0.) as u32).min(sh - 1),
    );
    let (right, bottom) = (
        ((to_x + margin).ceil() as u32).clamp(left + 1, sw),
        ((to_y + margin).ceil() as u32).clamp(top + 1, sh),
    );
    let part = image::imageops::crop_imm(source, left, top, right - left, bottom - top);
    let (pw, ph) = (
        (((right - left) as f32 * scale).round() as u32).max(w),
        (((bottom - top) as f32 * scale).round() as u32).max(h),
    );
    let drawn = image::imageops::resize(&*part, pw, ph, image::imageops::FilterType::Triangle);
    let (cut_x, cut_y) = (
        (((from_x - left as f32) * scale).round().max(0.) as u32).min(pw - w),
        (((from_y - top as f32) * scale).round().max(0.) as u32).min(ph - h),
    );
    let mut out = image::imageops::crop_imm(&drawn, cut_x, cut_y, w, h).to_image();
    let melt = w as f32 * MELT;
    for (column, _, pixel) in out.enumerate_pixels_mut() {
        let [r, g, b, a] = pixel.0;
        let shown = ((column as f32 + 0.5) / melt).min(1.);
        pixel.0 = [b, g, r, (f32::from(a) * shown).round() as u8];
    }
    RenderImage::new(vec![image::Frame::new(out)])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A banner alone, scrolled `top` points, and what its pills played.
    #[derive(Default)]
    pub(crate) struct Scrolled {
        top: f32,
        played: Vec<Doing>,
        rail: f32,
        header: Option<Arc<RenderImage>>,
        disabled: bool,
    }

    impl gpui::Render for Scrolled {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let banner = Banner {
                choose_pictures: self.header.is_some(),
                title: "Invented Album".into(),
                release: None,
                year: None,
                facts: "31 albums and 9 other records · 413 songs".into(),
                up_label: "Invented Artist".into(),
                playable: !self.disabled,
                artist: Some(ritornel_contract::Id::from_bytes([1; 16]).into()),
                header: self.header.clone(),
                backdrop: None,
                color: None,
                expects_portrait: true,
                portrait: None,
                picture: (1., 1.),
                line: None,
            };
            let actions = Actions {
                up: Rc::new(|_: &mut Self, _: &mut Context<Self>| {}),
                play: Rc::new(|view: &mut Self, action, _: &mut Context<Self>| {
                    view.played.push(action);
                }),
            };
            let width = f32::from(window.viewport_size().width);
            let (banner, _) =
                banner.render(self.top, width, 40., 40. + self.rail, &actions, window, cx);
            div().relative().size_full().child(banner)
        }
    }

    #[test]
    fn banner_ink_reads_even_over_white_artwork() {
        use ritornel_ui::accent::contrast;
        use theme::{on_media, scrim};
        let over = |ground, color: Rgba| theme::mix(ground, color, color.a);
        let brightest = over(
            over(on_media::white(), scrim::dim()),
            scrim::banner_left().1,
        );
        for color in [on_media::ink(), on_media::dim(), on_media::white()] {
            assert!(contrast(brightest, over(brightest, color)) >= 4.5);
        }
        assert!(contrast(on_media::dark(), on_media::ink()) >= 4.5);
    }

    #[gpui::test]
    fn picture_choices_clear_docked_up_next(cx: &mut gpui::TestAppContext) {
        let rail = 340.;
        let (_, cx) = cx.add_window_view(|_, _| Scrolled {
            rail,
            header: Some(Arc::new(RenderImage::new(vec![image::Frame::new(
                RgbaImage::new(300, 100),
            )]))),
            ..Default::default()
        });
        cx.simulate_resize(gpui::size(px(1400.), px(640.)));
        assert!(cx.refresh().is_ok());
        for id in ["Choose Header", "Choose Portrait"] {
            let button = cx.debug_bounds(id).unwrap_or_else(|| unreachable!());
            assert!(button.right() <= px(1400. - rail));
        }
    }

    #[gpui::test]
    fn photograph_stays_flush_through_collapse(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| Scrolled {
            header: Some(Arc::new(RenderImage::new(vec![image::Frame::new(
                RgbaImage::from_pixel(300, 100, image::Rgba([255; 4])),
            )]))),
            ..Default::default()
        });
        for width in [600., 1100., 2000., 2600., 3400.] {
            cx.simulate_resize(gpui::size(px(width), px(640.)));
            for top in [0., 22.5, 101.25, SLIDE, SLIDE + 100., 0.] {
                view.update(cx, |v, cx| {
                    v.top = top;
                    cx.notify();
                });
                assert!(cx.refresh().is_ok());
                let banner = cx.debug_bounds("banner").unwrap_or_default();
                assert_eq!(cx.debug_bounds("artist-header"), Some(banner));
                let header = cx.debug_bounds("Choose Header");
                let portrait = cx.debug_bounds("Choose Portrait");
                if top == 0. {
                    let header = header.unwrap_or_else(|| unreachable!());
                    let portrait = portrait.unwrap_or_else(|| unreachable!());
                    assert!(header.right() < portrait.left() && portrait.right() <= banner.right());
                    assert!(
                        header.left() > cx.debug_bounds("banner-up").unwrap_or_default().right()
                    );
                } else if top >= SLIDE {
                    assert!(header.is_none() && portrait.is_none());
                }
                assert_eq!(banner.size.width, px(width));
                let bottom = HEIGHT - top.min(SLIDE);
                assert!((f32::from(banner.bottom()) - bottom).abs() <= 0.5);
                for id in ["banner-play", "banner-title", "banner-up"] {
                    let bounds = cx.debug_bounds(id).unwrap_or_else(|| unreachable!());
                    assert!(bounds.top() >= px(0.) && bounds.bottom() <= banner.bottom());
                }
            }
        }
    }

    #[test]
    fn tall_portrait_matches_the_wall_crop() {
        let source = RgbaImage::from_fn(100, 200, |_, y| image::Rgba([0, y as u8, 0, 255]));
        let image = round(&source, 100, 214);
        let bytes = image.as_bytes(0).unwrap_or_default();
        // The 100-pixel crop starts at row 30, so its centre is row 80.
        assert_eq!(bytes.get((107 * 100 + 50) * 4 + 1), Some(&80));
    }

    #[test]
    fn round_portrait_keeps_its_margin_in_the_travelling_image() {
        let source = RgbaImage::from_pixel(128, 128, image::Rgba([255, 0, 0, 255]));
        let image = round(&source, 380, 214);
        let bytes = image.as_bytes(0).unwrap_or_default();
        let pixel = |x: usize, y: usize| {
            let start = (380 * y + x) * 4;
            bytes.get(start..start + 4).unwrap_or_default()
        };
        assert_eq!(pixel(190, 107), [0, 0, 255, 255]);
        for (x, y) in [(190, 19), (190, 194), (102, 107), (277, 107), (120, 40)] {
            assert_eq!(pixel(x, y).last(), Some(&0));
        }
    }

    #[test]
    fn controls_clear_the_heading_throughout_the_scroll() {
        for reduced in [false, true] {
            for tick in 0..=648 {
                let progress = tick as f32 / 648.;
                let layout = Layout::at(progress, reduced);
                assert!(layout.buttons + 36. <= HEIGHT - progress * SLIDE);
                assert!(layout.title + layout.line <= layout.up);
                let bottom = layout.up + layout.up_height;
                if layout.detail > 0. {
                    assert_eq!(layout.year_space, 56.);
                    assert!(bottom <= layout.buttons);
                    assert_eq!(
                        layout.joined, 1.,
                        "Play must stay square while options are visible (p={progress})"
                    );
                }
                if reduced {
                    assert!(matches!(layout.detail, 0. | 1.));
                    assert!(matches!(layout.joined, 0. | 1.));
                }
                assert!((0.0..=48.0).contains(&layout.indent));
                if layout.buttons < bottom {
                    assert_eq!(layout.collapse, 1.);
                    assert!(layout.indent >= 45.);
                }
            }
        }
    }

    #[gpui::test]
    fn mid_collapse_clicks_reach_only_the_pills_shown(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| Scrolled::default());
        for top in (0..=162).step_by(3).chain([350, 128, 54, 0]) {
            view.update(cx, |view, cx| {
                view.top = top as f32;
                cx.notify();
            });
            assert!(cx.refresh().is_ok());
            for id in ["banner-play", "banner-options"] {
                if id == "banner-options" && top as f32 >= SLIDE * DETAIL_END {
                    assert!(cx.debug_bounds(id).is_none());
                    continue;
                }
                let at = cx
                    .debug_bounds(id)
                    .unwrap_or_else(|| unreachable!("{id} missing at {top}"));
                assert!(at.top() >= px(0.) && at.bottom() <= px(HEIGHT - (top as f32).min(SLIDE)));
                if id == "banner-options" {
                    assert!(
                        at.left() >= cx.debug_bounds("banner-play").unwrap_or_default().right()
                    );
                    continue;
                }
                view.update(cx, |view, _| view.played.clear());
                cx.simulate_click(at.center(), gpui::Modifiers::none());
                assert_eq!(
                    view.read_with(cx, |v, _| v.played.clone()),
                    [Doing::Play],
                    "{id} at {top}"
                );
            }
        }
    }

    #[gpui::test]
    fn facts_clear_both_controls_at_every_width(cx: &mut gpui::TestAppContext) {
        use gpui::VisualContext as _;
        let (view, cx) = cx.add_window_view(|_, _| Scrolled::default());
        for width in [860., 1160., 2000., 3400.] {
            cx.simulate_window_resize(cx.window_handle(), gpui::size(px(width), px(560.)));
            for top in [0., 24., 34.] {
                view.update(cx, |view, cx| {
                    view.top = top;
                    cx.notify();
                });
                assert!(cx.refresh().is_ok());
                let mut bounds = |id| {
                    cx.debug_bounds(id)
                        .unwrap_or_else(|| unreachable!("missing {id}"))
                };
                let facts = bounds("banner-facts");
                assert!(facts.size.width >= px(180.), "room for the counts");
                assert!(facts.left() >= bounds("banner-options").right() + px(15.));
                assert!(facts.top() >= bounds("banner-up").bottom());
                assert!(facts.right() <= px(width - 40.));
            }
        }
    }

    #[gpui::test]
    fn options_dispatch_the_chosen_action(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| Scrolled::default());
        let actions = playback_entries(view.downgrade(), Rc::new(|v, a, _| v.played.push(a)));
        let mut seen = Vec::new();
        for action in actions.into_iter().flatten() {
            if let crate::menu::Entry::Action { text, run, .. } = action {
                cx.update(|window, cx| run(window, cx));
                let played = view
                    .update(cx, |view, _| view.played.pop())
                    .unwrap_or_else(|| unreachable!("action did not run"));
                seen.push((text, played));
            }
        }
        assert_eq!(
            seen,
            [
                ("Play Next".into(), Doing::Next),
                ("Play Last".into(), Doing::Last),
                ("Shuffle".into(), Doing::Shuffle)
            ]
        );
    }

    #[gpui::test]
    fn title_uses_the_portrait_column_as_it_clears(cx: &mut gpui::TestAppContext) {
        use gpui::VisualContext as _;
        let (view, cx) = cx.add_window_view(|_, _| Scrolled::default());
        cx.simulate_window_resize(cx.window_handle(), gpui::size(px(900.), px(590.)));
        let mut edge = |top: f32| {
            view.update(cx, |view, cx| {
                view.top = top;
                cx.notify();
            });
            assert!(cx.refresh().is_ok());
            cx.debug_bounds("banner-title")
                .unwrap_or_else(|| unreachable!("title missing at {top}"))
                .right()
        };
        assert_eq!(edge(120.), px(524.));
        let partial = edge(156.);
        assert!(partial > px(524.) && partial < px(860.));
        assert_eq!(edge(SLIDE), px(860.));
        assert_eq!(edge(156.), partial);
    }

    #[gpui::test]
    fn play_keeps_focus_through_collapse(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| Scrolled::default());
        assert!(cx.refresh().is_ok());
        let play = cx.update(|window, cx| {
            window.focus_next(cx); // Up
            window.focus_next(cx); // Play
            window
                .focused(cx)
                .unwrap_or_else(|| unreachable!("Play has focus"))
        });
        for top in [80., SLIDE, 24., 0.] {
            view.update(cx, |view, cx| {
                view.top = top;
                cx.notify();
            });
            assert!(cx.refresh().is_ok());
            cx.update(|window, cx| {
                assert!(play.is_focused(window));
                let keystroke =
                    gpui::Keystroke::parse("enter").unwrap_or_else(|e| unreachable!("{e}"));
                window.dispatch_keystroke(keystroke.clone(), cx);
                window.dispatch_event(
                    gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
                    cx,
                );
            });
            assert_eq!(
                view.update(cx, |view, _| std::mem::take(&mut view.played)),
                [Doing::Play]
            );
        }
    }

    #[gpui::test]
    fn unavailable_music_disables_both_actions(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| Scrolled {
            disabled: true,
            ..Default::default()
        });
        for top in [0., 84., SLIDE] {
            view.update(cx, |view, cx| {
                view.top = top;
                cx.notify();
            });
            assert!(cx.refresh().is_ok());
            for id in ["banner-play", "banner-options"] {
                if id == "banner-options" && top >= SLIDE * 0.33 {
                    assert!(cx.debug_bounds(id).is_none());
                    continue;
                }
                let at = cx
                    .debug_bounds(id)
                    .unwrap_or_else(|| unreachable!("{id} missing at {top}"))
                    .center();
                cx.simulate_click(at, gpui::Modifiers::none());
            }
            assert!(view.read_with(cx, |v, _| v.played.is_empty()));
        }
    }

    #[test]
    fn a_portrait_covers_its_box_kept_30_percent_down() {
        let near = |a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)| {
            (a.0 - b.0).abs() < 1e-3
                && (a.1 - b.1).abs() < 1e-3
                && (a.2 - b.2).abs() < 1e-3
                && (a.3 - b.3).abs() < 1e-3
        };
        // Square, and tall: as wide as the box, cut 30% of the way down.
        let square = placed(1000., 1000., 380., HEIGHT);
        assert!(
            near(square, (0., 0.3 * (HEIGHT - 380.), 380., 380.)),
            "{square:?}"
        );
        let tall = placed(600., 1200., 380., HEIGHT);
        assert!(
            near(tall, (0., 0.3 * (HEIGHT - 760.), 380., 760.)),
            "{tall:?}"
        );
        // Wide: as tall as the box, kept at the middle across.
        let wide = placed(1200., 600., 380., HEIGHT);
        let across = 2. * HEIGHT;
        assert!(
            near(wide, ((380. - across) / 2., 0., across, HEIGHT)),
            "{wide:?}"
        );
    }

    #[test]
    fn the_melt_is_the_pictures_alpha_from_clear_to_whole() {
        // Red over blue, its rows cut where CSS cuts them: a square drawn
        // 760 square, cut from row 100 of 760 (30% of 760 - 428), so the
        // box's first 280 rows are red and the rest blue. Squashed, or cut
        // from the top, more of it would be red.
        let source = RgbaImage::from_fn(380, 380, |_, y| {
            if y < 190 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 255, 255])
            }
        });
        let made = melted(&source, 760, 428);
        let size = made.size(0);
        assert_eq!((size.width.0, size.height.0), (760, 428));
        let bytes = made.as_bytes(0).unwrap_or_default();
        // A pixel missing reads as black, and fails below.
        let at = |x: usize, y: usize| -> [u8; 4] {
            bytes
                .get((y * 760 + x) * 4..(y * 760 + x) * 4 + 4)
                .and_then(|pixel| <[u8; 4]>::try_from(pixel).ok())
                .unwrap_or_default()
        };
        // In BGRA, red near the top and blue near the foot, either side of
        // row 280 (blended a little across it).
        let [b, _, r, _] = at(700, 250);
        assert!(r > 240 && b < 15, "{r} {b}");
        let [b, _, r, _] = at(700, 310);
        assert!(b > 240 && r < 15, "{r} {b}");
        // The ramp: clear at the left edge, half way at a quarter of the
        // width (half of 52%), whole from 52% on, and never falling.
        let alpha = |x: usize| at(x, 0)[3];
        assert!(alpha(0) <= 1, "{}", alpha(0));
        let half = (760. * MELT / 2.) as usize;
        assert!((i32::from(alpha(half)) - 128).abs() <= 2, "{}", alpha(half));
        let whole = (760. * MELT).ceil() as usize;
        assert!((whole..760).all(|x| alpha(x) == 255));
        assert!((1..760).all(|x| alpha(x) >= alpha(x - 1)));
        // The colour is the picture's, not darkened with the alpha.
        let [b, _, r, _] = at(half, 250);
        assert!(r > 240 && b < 15, "{r} {b}");
    }

    #[test]
    fn a_picture_of_any_shape_is_made_at_its_box_size() {
        // A line of a picture either way, and one pixel: made from the part
        // the box shows, not from the whole picture drawn at its size.
        for (pw, ph) in [(1, 1024), (1024, 1), (1, 1), (3, 2)] {
            let made = melted(&RgbaImage::new(pw, ph), 761, 427);
            let size = made.size(0);
            assert_eq!((size.width.0, size.height.0), (761, 427), "{pw}x{ph}");
        }
    }

    #[test]
    fn a_wide_portrait_is_cut_at_its_middle_across() {
        // Three bands across, red, green and blue, 1200 by 400: drawn 428
        // tall it is 1284 wide, cut 262 in from each side, so the box shows
        // green between red and blue at its two ends.
        let source = RgbaImage::from_fn(1200, 400, |x, _| match x {
            0..400 => image::Rgba([255, 0, 0, 255]),
            400..800 => image::Rgba([0, 255, 0, 255]),
            _ => image::Rgba([0, 0, 255, 255]),
        });
        let made = melted(&source, 760, 428);
        let bytes = made.as_bytes(0).unwrap_or_default();
        let at = |x: usize| -> [u8; 4] {
            bytes
                .get((200 * 760 + x) * 4..(200 * 760 + x) * 4 + 4)
                .and_then(|pixel| <[u8; 4]>::try_from(pixel).ok())
                .unwrap_or_default()
        };
        // In BGRA: red up to 166 (428 - 262), green to 594, then blue.
        let [b, g, r, _] = at(150);
        assert!(r > 240 && g < 15 && b < 15, "{r} {g} {b}");
        let [b, g, r, _] = at(380);
        assert!(g > 240 && r < 15 && b < 15, "{r} {g} {b}");
        let [b, g, r, _] = at(620);
        assert!(b > 240 && r < 15 && g < 15, "{r} {g} {b}");
    }
}
