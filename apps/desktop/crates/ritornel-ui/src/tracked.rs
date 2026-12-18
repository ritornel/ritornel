//! One line of text with letter-spacing, which GPUI's text has not got
//! (an upstream pull request adds it: zed-industries/zed#53475, open). The
//! real design tightens every large heading (−0.034em on an album's title,
//! −0.022em on a page's name), and without it they set visibly looser.
//!
//! GPUI's shaped glyphs are public, so the line is shaped as GPUI would,
//! and each glyph is painted where it would be, moved by the tracking times
//! its place in the line. One line only, with no ellipsis: a heading that
//! does not fit is the caller's to cut. A line may be in more than one
//! colour, as Lean back's facts are (`tracked_runs`).

use gpui::{
    App, Bounds, Element, ElementId, FontWeight, GlobalElementId, Hsla, InspectorElementId,
    LayoutId, Pixels, ShapedLine, SharedString, Style, TextRun, Window, point, px, size,
};

#[derive(Debug)]
pub struct Tracked {
    text: SharedString,
    size: f32,
    line_height: f32,
    weight: FontWeight,
    /// The colours, each for so many bytes of the text, in order.
    runs: Vec<(usize, Hsla)>,
    /// Points between letters, added: negative tightens.
    tracking: f32,
    end: Option<End>,
}

#[derive(Debug, Clone, Copy)]
struct End {
    size: f32,
    tracking: f32,
    fraction: f32,
}

impl End {
    fn mix(self, from: f32, to: f32) -> f32 {
        from + (to - from) * self.fraction
    }
}

/// `text` at `size` points, `tracking_em` of the size between letters.
pub fn tracked(
    text: impl Into<SharedString>,
    size: f32,
    line_height: f32,
    weight: FontWeight,
    color: impl Into<Hsla>,
    tracking_em: f32,
) -> Tracked {
    let text = text.into();
    let runs = vec![(text.len(), color.into())];
    Tracked {
        text,
        size,
        line_height,
        weight,
        runs,
        tracking: tracking_em * size,
        end: None,
    }
}

/// The same, in more than one colour: `runs` are each a colour for so many
/// bytes of `text`, in order, and together cover all of it.
pub fn tracked_runs(
    text: impl Into<SharedString>,
    runs: Vec<(usize, Hsla)>,
    size: f32,
    line_height: f32,
    weight: FontWeight,
    tracking_em: f32,
) -> Tracked {
    Tracked {
        text: text.into(),
        size,
        line_height,
        weight,
        runs,
        tracking: tracking_em * size,
        end: None,
    }
}

impl Tracked {
    /// Move glyphs between the two end layouts. Only the raster size is
    /// rounded, so a size change never reflows the whole word by a pixel.
    pub fn toward(mut self, size: f32, tracking_em: f32, fraction: f32) -> Self {
        let tracking = size * tracking_em;
        self.end = None;
        if fraction >= 1. {
            self.size = size;
            self.tracking = tracking;
        } else if fraction > 0. {
            self.end = Some(End {
                size,
                tracking,
                fraction,
            });
        }
        self
    }

    fn shape(&self, window: &Window, size: f32) -> ShapedLine {
        let mut font = window.text_style().font();
        font.weight = self.weight;
        let runs: Vec<TextRun> = self
            .runs
            .iter()
            .map(|(len, color)| TextRun {
                len: *len,
                font: font.clone(),
                color: *color,
                background_color: None,
                underline: None,
                strikethrough: None,
            })
            .collect();
        window
            .text_system()
            .shape_line(self.text.clone(), px(size), &runs, None)
    }

    /// The colour of the glyph from the byte at `index`.
    fn color_at(&self, index: usize) -> Hsla {
        let mut end = 0;
        for (len, color) in &self.runs {
            end += len;
            if index < end {
                return *color;
            }
        }
        self.runs
            .last()
            .map_or_else(Hsla::default, |(_, color)| *color)
    }

    fn glyphs(line: &ShapedLine) -> usize {
        line.runs.iter().map(|run| run.glyphs.len()).sum()
    }

    fn measured(&self, window: &Window) -> (f32, ShapedLine, Option<Box<ShapedLine>>) {
        let width = |line: &ShapedLine, tracking| {
            line.width.as_f32() + tracking * Self::glyphs(line).saturating_sub(1) as f32
        };
        let from = self.shape(window, self.size);
        let start = width(&from, self.tracking);
        let Some(end) = self.end else {
            return (start, from, None);
        };
        let to = self.shape(window, end.size);
        let current = end.mix(start, width(&to, end.tracking));
        (current, from, Some(Box::new(to)))
    }

    /// The width the line takes, tracked.
    pub fn width(&self, window: &Window) -> f32 {
        self.measured(window).0
    }
}

fn letters(line: &ShapedLine) -> impl Iterator<Item = (gpui::FontId, &gpui::ShapedGlyph)> {
    line.runs
        .iter()
        .flat_map(|run| run.glyphs.iter().map(|g| (run.font_id, g)))
}

impl Element for Tracked {
    type RequestLayoutState = (ShapedLine, Option<Box<ShapedLine>>);
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let (width, line, end) = self.measured(window);
        let style = Style {
            size: size(px(width.max(0.)).into(), px(self.line_height).into()),
            flex_shrink: 0.,
            ..Style::default()
        };
        (window.request_layout(style, [], cx), (line, end))
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _line: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (line, target): &mut Self::RequestLayoutState,
        _prepaint: &mut (),
        window: &mut Window,
        _cx: &mut App,
    ) {
        let target = target.as_deref().unwrap_or(line);
        let end = self.end.unwrap_or(End {
            size: self.size,
            tracking: self.tracking,
            fraction: 0.,
        });
        let size = end.mix(self.size, end.size);
        let snap = |n: f32| {
            if self.end.is_some() {
                (n * 2.).round() / 2.
            } else {
                n
            }
        };
        let baseline =
            |l: &ShapedLine| (self.line_height + l.ascent.as_f32() - l.descent.as_f32()) / 2.;
        let base = end.mix(baseline(line), baseline(target));
        // Optical sizes may form different ligatures. In that case
        // scale the nearer layout instead of pairing unrelated letters.
        let paired = self.end.is_some()
            && letters(line)
                .map(|(_, g)| g.index)
                .eq(letters(target).map(|(_, g)| g.index));
        let (near, far, t, tracking, other) = if end.fraction < 0.5 {
            (&*line, target, end.fraction, self.tracking, end.tracking)
        } else {
            (
                target,
                &*line,
                1. - end.fraction,
                end.tracking,
                self.tracking,
            )
        };
        let mut others = letters(far);
        window.paint_layer(|window| {
            for (i, (font, g)) in letters(near).enumerate() {
                let pos = g.position + point(px(tracking * i as f32), px(0.));
                let pos = if self.end.is_none() {
                    pos
                } else if let Some((_, dest)) = others.next().filter(|_| paired) {
                    let to = dest.position + point(px(other * i as f32), px(0.));
                    pos + (to - pos) * t
                } else {
                    pos * (size / near.font_size.as_f32())
                };
                let origin = bounds.origin + point(px(snap(pos.x.as_f32())), px(base) + pos.y);
                let raster = px(snap(size));
                if g.is_emoji {
                    let _ = window.paint_emoji(origin, font, g.id, raster);
                } else {
                    let _ = window.paint_glyph(origin, font, g.id, raster, self.color_at(g.index));
                }
            }
        });
    }
}

fn centred_glyph_origin(
    left: f32,
    baseline: f32,
    position: gpui::Point<Pixels>,
    tracking: f32,
    index: usize,
) -> gpui::Point<Pixels> {
    point(
        px(left + f32::from(position.x) + tracking * index as f32),
        px(baseline) + position.y,
    )
}

/// Paints `text` as `tracked` would, its middle at `centre` and its
/// baseline at `baseline`: a name written on a picture, as SVG's
/// `text-anchor="middle"` sets it.
#[allow(clippy::too_many_arguments)]
pub fn paint_centred(
    text: impl Into<SharedString>,
    size: f32,
    weight: FontWeight,
    color: impl Into<Hsla>,
    tracking_em: f32,
    centre: f32,
    baseline: f32,
    window: &mut Window,
) {
    // One colour: the line's runs are of it alone.
    let color: Hsla = color.into();
    let line = tracked(text, size, size, weight, color, tracking_em);
    let shaped = line.shape(window, size);
    let width =
        f32::from(shaped.width) + line.tracking * Tracked::glyphs(&shaped).saturating_sub(1) as f32;
    let left = centre - width / 2.;
    let raster = px(line.size);
    for (at, (font, glyph)) in letters(&shaped).enumerate() {
        let origin = centred_glyph_origin(left, baseline, glyph.position, line.tracking, at);
        if glyph.is_emoji {
            let _ = window.paint_emoji(origin, font, glyph.id, raster);
        } else {
            let _ = window.paint_glyph(origin, font, glyph.id, raster, color);
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Context, IntoElement, ParentElement, Render, Styled, canvas, div, hsla};

    use super::*;

    #[test]
    fn centred_glyph_origin_preserves_vertical_offset_and_tracking() {
        let origin = centred_glyph_origin(20., 100., point(px(12.5), px(-4.25)), -0.5, 3);
        assert_eq!(origin, point(px(31.), px(95.75)));
    }

    struct Label(SharedString);

    impl Render for Label {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let text = self.0.clone();
            div().size_full().child(
                canvas(
                    |_, _, _| (),
                    move |_, (), window, _| {
                        paint_centred(
                            text.clone(),
                            18.,
                            FontWeight::MEDIUM,
                            hsla(0., 0., 0.1, 1.),
                            -0.02,
                            120.,
                            40.,
                            window,
                        );
                    },
                )
                .size_full(),
            )
        }
    }

    #[gpui::test]
    fn paint_centred_renders_text_and_emoji(cx: &mut gpui::TestAppContext) {
        let (_view, cx) = cx.add_window_view(|_, _| Label("Café 🎵".into()));
        assert!(cx.refresh().is_ok());
    }
}
