//! The desktop palettes ("Frame and navigation" in
//! docs/internals/desktop.md): Graphite (dark) and Mist (light). The window
//! follows the system's appearance and accent; there is no switch yet.
//!
//! What the system says comes in through `follow` and `set_accent`, and
//! the tokens are worked out from it there, once, not as each is drawn. A
//! choice made in the app's own settings would come in the same way, in
//! place of the system's.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use gpui::{
    BoxShadow, Div, Hsla, Rgba, StyleRefinement, Styled, WindowAppearance, div, hsla, px, rgba,
};

use crate::accent::{self, Look};

static DARK: AtomicBool = AtomicBool::new(true);

/// Follows the system's appearance.
/// `RITORNEL_GPUI_APPEARANCE=light` or `dark` holds one, for a developer's
/// pictures, without changing the system's.
pub fn follow(appearance: WindowAppearance) {
    let dark = match std::env::var("RITORNEL_GPUI_APPEARANCE").as_deref() {
        Ok("light") => false,
        Ok("dark") => true,
        _ => matches!(
            appearance,
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ),
    };
    DARK.store(dark, Ordering::Relaxed);
}

pub fn dark() -> bool {
    DARK.load(Ordering::Relaxed)
}

/// A token: dark first, light second, as `0xrrggbbaa`.
type Token = (u32, u32);

/// The token for this appearance.
fn pick((dark, light): Token) -> Rgba {
    if self::dark() {
        rgba(dark)
    } else {
        rgba(light)
    }
}

const BG: Token = (0x1b1c1fff, 0xf7f8faff);
const BAR_BG: Token = (0x202125ff, 0xf1f3f6ff);
const SURF: Token = (0x232428ff, 0xedeff3ff);
const RAISED: Token = (0x2d2e33ff, 0xffffffff);
/// The palette's own accent, where no accent is named: an indigo, and in
/// the dark that indigo as `DARK_LOOK` wears any accent, which a test holds
/// it to. The app always names one, the system's or its default, so there
/// this is what `working` wears.
const ACC: Token = (0x9daafdff, 0x5a61d6ff);

pub fn bg() -> Rgba {
    pick(BG)
}
pub fn bar_bg() -> Rgba {
    pick(BAR_BG)
}
/// A surface over the page, as Up next's card is.
pub fn surf() -> Rgba {
    pick(SURF)
}
pub fn raised() -> Rgba {
    pick(RAISED)
}
/// A neutral control's ground, as a secondary button's.
const FILL: Token = (0xffffff12, 0x1c22300f);

pub fn fill() -> Rgba {
    pick(FILL)
}
pub fn fill2() -> Rgba {
    pick((0xffffff26, 0x1c223024))
}
pub fn line() -> Rgba {
    pick((0xffffff17, 0x1c22301a))
}
const INK: Token = (0xe9e9ecff, 0x1c2230ff);
const DIM: Token = (0xa8a9b0ff, 0x5a6273ff);
const FAINT: Token = (0x8d8e97ff, 0x616979ff);

pub fn ink() -> Rgba {
    pick(INK)
}
pub fn dim() -> Rgba {
    pick(DIM)
}
pub fn faint() -> Rgba {
    pick(FAINT)
}

/// Overlay scrollbar palette for the active appearance.
pub fn scrollbar() -> crate::ScrollbarStyle {
    crate::ScrollbarStyle {
        thumb: pick((0xe9e9ec4d, 0x1c223047)),
        thumb_hover: pick((0xe9e9ec80, 0x1c223073)),
        track_hover: pick((0xffffff0a, 0x1c22300a)),
    }
}

// ---- Status ("Status" in docs/internals/desktop.md). A status's colour
// says whether it is fine, being worked on, waiting on you, or wrong; its
// shape says whether it is here (`marks::Mark`), and its words always say
// it too. A mark (a dot, a ring, a badge) is held to 3:1 on the palette's
// grounds and text to 4.5:1 on them and on a neutral button's fill, so each
// colour has a mark and a text form. None of them follows the accent. In
// the dark, what is fine and what waits are no more vivid than the accent
// as that palette wears it, so neither outshines what is lit; what went
// wrong may.

/// Fine: here, and nothing to do.
const OK: Token = (0x61b996ff, 0x1f8f64ff);
const OK_TEXT: Token = (0x61b996ff, 0x17704eff);
const OK_TINT: Token = (0x61b9961f, 0x1f8f641a);
/// Waiting on you, with nothing lost yet. The light tint is as strong as
/// keeps amber's own words at 4.5:1 on it, for a pill that says it.
const NEED: Token = (0xd7b16aff, 0xc2820aff);
const NEED_TEXT: Token = (0xd7b16aff, 0x8f6207ff);
const NEED_TINT: Token = (0xd7b16a1f, 0xc2820a1a);
/// Failed, or losing something until something changes.
const FAIL: Token = (0xe6726bff, 0xd23f32ff);
const FAIL_TEXT: Token = (0xef8a82ff, 0xb52b20ff);
const FAIL_TINT: Token = (0xe6726b1f, 0xd23f3217);
/// Being done now: the palette's own accent, kept when `acc` follows the
/// system's, so that a red or green accent never reads as a status.
const WORKING: Token = ACC;
/// The same in words on its own tint, where the light palette's accent
/// would fall short of 4.5:1.
const WORKING_TEXT: Token = (ACC.0, 0x4a51c8ff);

/// A fine status's mark.
pub fn ok() -> Rgba {
    pick(OK)
}
/// A fine status in words.
pub fn ok_text() -> Rgba {
    pick(OK_TEXT)
}
/// The ground of a pill that says a fine status (`Status::pill`).
pub fn ok_tint() -> Rgba {
    pick(OK_TINT)
}
/// The mark of what waits on you.
pub fn need() -> Rgba {
    pick(NEED)
}
/// What waits on you, in words.
pub fn need_text() -> Rgba {
    pick(NEED_TEXT)
}
/// The ground of a box that says what waits on you.
pub(crate) fn need_tint() -> Rgba {
    pick(NEED_TINT)
}
/// The mark of what went wrong.
pub fn fail() -> Rgba {
    pick(FAIL)
}
/// What went wrong, in words.
pub fn fail_text() -> Rgba {
    pick(FAIL_TEXT)
}
/// The ground of a box that says what went wrong.
pub fn fail_tint() -> Rgba {
    pick(FAIL_TINT)
}
/// What is being done now: the open arc that turns (`marks::Mark`).
pub fn working() -> Rgba {
    pick(WORKING)
}
/// What is being done now, in words on its tint.
pub(crate) fn working_text() -> Rgba {
    pick(WORKING_TEXT)
}
/// The ground of a pill that says what is being done: the palette's own
/// accent at `LIT_TINT`, whatever the system's.
pub(crate) fn working_tint() -> Rgba {
    Rgba {
        a: LIT_TINT,
        ..working()
    }
}

// ---- Buttons that carry colour (`button.rs`). Each keeps its words at 4.5:1
// under the pointer too, so neither fades as a solid control does.

/// What is drawn on the accent, as a switch's knob is: the page's ground in
/// the dark, where the accent is light, and white in the light, where it is
/// deep. The accent is worked out to 4.5:1 on both (`accent::derive`).
const ON_ACCENT: Token = (BG.0, RAISED.1);
/// A primary button's words: white in both appearances, on `primary`.
const ON_PRIMARY: u32 = RAISED.1;
/// A primary button's ground in the dark, for the palette's own accent:
/// `accent::solid` of it, which a test holds it to.
const PRIMARY_DARK: u32 = 0x616ad2ff;
/// How far a primary button's ground moves toward the light palette's ink
/// under the pointer: away from its words.
const PRIMARY_HOVER: f32 = 0.12;
/// How much red a red thing takes as its ground under the pointer or the
/// keys, a destructive button or a place whose output failed: as much as
/// keeps its words at 4.5:1, and its mark at 3:1, on every ground. The
/// neutral `fill` would not, on a raised surface in the dark.
const FAIL_HOVER: f32 = 0.08;

pub(crate) fn on_accent() -> Rgba {
    pick(ON_ACCENT)
}
/// A primary button's ground, under white words in both appearances. In
/// the light it is the accent. In the dark the accent is light, to be read
/// as words and lines, and a ground of it would be the brightest thing in
/// the window: there it is the accent's hue as deep as white words need
/// (`accent::solid`), which the page, the bar and a surface show at 3:1
/// at rest.
pub(crate) fn primary() -> Rgba {
    if dark() {
        rgba(PRIMARY.load(Ordering::Relaxed))
    } else {
        acc()
    }
}
/// A primary button's words.
pub(crate) fn on_primary() -> Rgba {
    rgba(ON_PRIMARY)
}
/// A primary button's ground under the pointer.
pub(crate) fn primary_hover() -> Rgba {
    mix(primary(), rgba(INK.1), PRIMARY_HOVER)
}
/// The ground of a red thing under the pointer or the keys (`FAIL_HOVER`).
pub fn fail_hover() -> Rgba {
    Rgba {
        a: FAIL_HOVER,
        ..fail()
    }
}

/// What a status says, by its colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Nothing to do: here and not the app's, or away as expected.
    Quiet,
    /// Here, and nothing to do.
    Ok,
    /// Being done now.
    Working,
    /// Waiting on you, and nothing is lost yet.
    Need,
    /// It failed, or is losing something until something changes.
    Fail,
}

impl Status {
    /// Its mark's colour.
    pub fn mark(self) -> Rgba {
        match self {
            Self::Quiet => faint(),
            Self::Ok => ok(),
            Self::Working => working(),
            Self::Need => need(),
            Self::Fail => fail(),
        }
    }

    /// Its words' colour. What is being done is said plainly, beside its
    /// arc.
    pub fn text(self) -> Rgba {
        match self {
            Self::Quiet | Self::Working => dim(),
            Self::Ok => ok_text(),
            Self::Need => need_text(),
            Self::Fail => fail_text(),
        }
    }

    /// The ground of a box that says it (`controls::notice`): only what
    /// waits on you or went wrong has one.
    pub fn tint(self) -> Option<Rgba> {
        match self {
            Self::Quiet | Self::Ok | Self::Working => None,
            Self::Need => Some(need_tint()),
            Self::Fail => Some(fail_tint()),
        }
    }

    /// A pill that says it in a word or two, as a device's state is said
    /// beside its name: its ground and its words. Every status has one, and
    /// what needs nothing is on the neutral `fill`.
    pub fn pill(self) -> (Rgba, Rgba) {
        match self {
            Self::Quiet => (fill(), dim()),
            Self::Ok => (ok_tint(), ok_text()),
            Self::Working => (working_tint(), working_text()),
            Self::Need => (need_tint(), need_text()),
            Self::Fail => (fail_tint(), fail_text()),
        }
    }

    /// Its mark's colour on the ink, the ground of a passing notice. The ink
    /// is about the other appearance's page, so this is its colour there.
    pub(crate) fn mark_on_ink(self) -> Rgba {
        pick(self.on_ink())
    }

    /// The same, as a token: the other appearance's text form, since amber's
    /// mark there shows on the page but not on the ink.
    fn on_ink(self) -> Token {
        let (dark, light) = match self {
            Self::Quiet => FAINT,
            Self::Ok => OK_TEXT,
            Self::Working => WORKING,
            Self::Need => NEED_TEXT,
            Self::Fail => FAIL_TEXT,
        };
        (light, dark)
    }
}
/// What is lit: the accent named, as the palette wears it (`accent.rs`),
/// or the palette's own.
pub fn acc() -> Rgba {
    let [dark, light] = &ACCENT;
    pick((dark.load(Ordering::Relaxed), light.load(Ordering::Relaxed)))
}
/// Under a large cover: `--cover-shadow`.
pub fn cover_shadow() -> Rgba {
    pick((0x00000061, 0x28261e38))
}

/// The share of the accent in the ground of what is lit: a button of the
/// player bar (`bar.rs`), the title bar's tab (`frame.rs`).
pub const LIT_TINT: f32 = 0.14;

/// The ground of what is lit: the accent at `LIT_TINT`, over whatever
/// ground it is on.
pub fn lit() -> Rgba {
    Rgba {
        a: LIT_TINT,
        ..acc()
    }
}

/// The words of what is lit among words in `dim`, as the title bar's tab
/// is: the accent, or the ink where the accent is a grey, which would not
/// stand out from them.
pub fn lit_words() -> Rgba {
    let accent = acc();
    if accent::has_hue(accent) {
        accent
    } else {
        ink()
    }
}

/// How each appearance wears the system's accent, and the grounds it is
/// read on. In the dark the chroma is about the most that every hue can
/// show in sRGB at that lightness, so a green keeps as much of itself as a
/// blue and no accent is louder than another.
pub(crate) const DARK_LOOK: Look = Look {
    lightness: 0.76,
    chroma: 0.12,
    toward: 1.,
    grounds: &[BG.0, BAR_BG.0, SURF.0, RAISED.0],
    tint: LIT_TINT,
};
pub(crate) const LIGHT_LOOK: Look = Look {
    lightness: 0.55,
    chroma: 0.18,
    toward: 0.,
    grounds: &[BG.1, BAR_BG.1, SURF.1, RAISED.1],
    tint: LIT_TINT,
};

/// `acc`, worked out for each appearance as the accent changes.
static ACCENT: [AtomicU32; 2] = [AtomicU32::new(ACC.0), AtomicU32::new(ACC.1)];
/// `primary` in the dark, worked out with it.
static PRIMARY: AtomicU32 = AtomicU32::new(PRIMARY_DARK);

/// A primary button's ground in the dark: `system`'s accent made solid, or
/// the palette's own.
fn primary_dark(system: Option<Rgba>) -> u32 {
    match system {
        Some(system) => accent::hex(accent::solid(system, LIGHT_LOOK.chroma)),
        None => PRIMARY_DARK,
    }
}

/// The accent for each appearance, dark first: `system`'s, or the palette's
/// own where none is named.
fn accents(system: Option<Rgba>) -> Token {
    match system {
        Some(system) => (
            accent::hex(accent::derive(system, &DARK_LOOK)),
            accent::hex(accent::derive(system, &LIGHT_LOOK)),
        ),
        None => ACC,
    }
}

/// Updates the palette from the resolved accent, returning whether either appearance changed.
pub fn set_accent(system: Option<Rgba>) -> bool {
    let (dark, light) = accents(system);
    let primary = primary_dark(system);
    let [dark_acc, light_acc] = &ACCENT;
    let changed = [
        dark_acc.swap(dark, Ordering::Relaxed) != dark,
        light_acc.swap(light, Ordering::Relaxed) != light,
        PRIMARY.swap(primary, Ordering::Relaxed) != primary,
    ];
    changed.contains(&true)
}

// ---- How a control answers the pointer ("Frame and navigation" in
// docs/internals/desktop.md). Under the pointer, a control steps up by what
// it is: one with no ground of its own takes `fill` as one (`hovered`), one
// that rests on `fill` takes `fill2` (`hovered_on_fill`), words or an icon
// alone turn to the ink (`hovered_ink`), and one solid with the ink lightens
// a little (`hovered_solid`). Pressed, every control dims (`pressed`), and a
// cover that rose under the pointer settles (`lifted`, `settled`). Each is a
// style, for `.hover(theme::hovered)` and `.active(theme::pressed)` or for
// more than one change at once in a closure of its own.

/// How much a control pressed keeps of itself, its ground and what is on it
/// alike: as AppKit's push button dims, and no further than keeps the
/// faintest words at 3:1 on the palette's grounds (WCAG 2's for what is not
/// text). A control on a tint of its own, as a lit toggle, dips a little
/// below that for as long as the press lasts.
pub(crate) const PRESSED: f32 = 0.8;
/// How much a control solid with the ink keeps of itself under the pointer.
const SOLID_HOVER: f32 = 0.88;
/// How much a control that cannot be used now keeps of itself, its ground
/// and what is on it alike. It takes neither hover nor press.
pub const DISABLED: f32 = 0.35;
// Pressed, a control still reads as one that can be used.
const _: () = assert!(DISABLED < PRESSED);
// A press shows past a hover.
const _: () = assert!(SOLID_HOVER > PRESSED);

/// How much contrast each stretch of a device's bar of room has with the
/// empty bar, `fill` over the page.
const ROOM_CONTRAST: f32 = 3.;

/// `color` as quiet as it may be on `bg` and still show on the empty bar
/// there: part way from the page to it.
fn quieted(bg: Rgba, bar: Rgba, color: Rgba) -> Rgba {
    (60..100)
        .map(|share| mix(bg, color, share as f32 / 100.))
        .find(|quiet| accent::contrast(*quiet, bar) >= ROOM_CONTRAST)
        .unwrap_or(color)
}

/// `fill` as it looks over the page.
fn empty_bar(bg: Rgba, fill: Rgba) -> Rgba {
    Rgba {
        a: 1.,
        ..mix(bg, Rgba { a: 1., ..fill }, fill.a)
    }
}

/// What a sync would add, on a device's bar of room: the accent, quieter
/// than what is on it, which is in the accent itself.
pub fn room_adding() -> Rgba {
    quieted(bg(), empty_bar(bg(), fill()), acc())
}

/// What is left alone there, neither Ritornel's nor free: quieter than what
/// is Ritornel's, since on a shared disk it is most of the bar.
pub fn room_left() -> Rgba {
    quieted(bg(), empty_bar(bg(), fill()), faint())
}
/// How far a cover rises under the pointer, in points.
const LIFT: f32 = 2.;

/// A control with no ground of its own, under the pointer.
pub fn hovered(style: StyleRefinement) -> StyleRefinement {
    style.bg(fill())
}
/// Keyboard focus ring colour, aligned with the active accent palette.
pub fn focus_ring() -> Rgba {
    acc()
}
/// A control that rests on `fill`, or in a row that does, under the pointer.
pub fn hovered_on_fill(style: StyleRefinement) -> StyleRefinement {
    style.bg(fill2())
}
/// Words or an icon alone, under the pointer.
pub fn hovered_ink(style: StyleRefinement) -> StyleRefinement {
    style.text_color(ink())
}
/// A control solid with the ink, under the pointer.
pub fn hovered_solid(style: StyleRefinement) -> StyleRefinement {
    style.opacity(SOLID_HOVER)
}
/// Any control, pressed.
pub fn pressed(style: StyleRefinement) -> StyleRefinement {
    style.opacity(PRESSED)
}
/// A cover, under the pointer: it rises.
pub fn lifted(style: StyleRefinement) -> StyleRefinement {
    style.top(px(-LIFT))
}
/// A cover, pressed: it settles back.
pub fn settled(style: StyleRefinement) -> StyleRefinement {
    style.top(px(0.))
}

/// `a` and `b` mixed, `t` of the way to `b`.
pub fn mix(a: Rgba, b: Rgba, t: f32) -> Rgba {
    Rgba {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: a.a + (b.a - a.a) * t,
    }
}

/// Deterministic FNV-1a 32-bit hash over UTF-16 code units.
pub fn hash(text: &str) -> u32 {
    let mut value: u32 = 2166136261;
    for unit in text.encode_utf16() {
        value ^= u32::from(unit);
        value = value.wrapping_mul(16777619);
    }
    value
}

/// Soft colour pair (top-to-bottom) derived from a name for a tile whose
/// cover has not been seen.
pub fn soft(name: &str) -> (Hsla, Hsla) {
    let h = hash(name);
    let h1 = (h % 360) as f32;
    let h2 = ((h1 as u32 + 40 + ((h >> 9) % 80)) % 360) as f32;
    (
        hsla(h1 / 360., 0.26, 0.36, 1.),
        hsla(h2 / 360., 0.18, 0.22, 1.),
    )
}

/// A cover's average colour as a tile's ground: kept, a little deeper.
pub fn ground(color: Rgba) -> (Hsla, Hsla) {
    let top: Hsla = color.into();
    let mut bottom = top;
    bottom.l *= 0.7;
    (top, bottom)
}

/// HSL (degrees, 0 to 1, 0 to 1) as RGB, 0 to 1.
pub fn hsl(h: f32, s: f32, l: f32) -> [f32; 3] {
    let c = (1. - (2. * l - 1.).abs()) * s;
    let x = c * (1. - ((h / 60.) % 2. - 1.).abs());
    let m = l - c / 2.;
    let (r, g, b) = match (h / 60.) as u32 {
        0 => (c, x, 0.),
        1 => (x, c, 0.),
        2 => (0., c, x),
        3 => (0., x, c),
        4 => (x, 0., c),
        _ => (c, 0., x),
    };
    [r + m, g + m, b + m]
}

/// A hue the picture of your years borrows, at the palette's lightness
/// (`--tl`: 66% dark, 38% light).
pub fn tinted(hue: u16, saturation: u8) -> Rgba {
    let lightness = if dark() { 0.66 } else { 0.38 };
    let [r, g, b] = hsl(f32::from(hue), f32::from(saturation) / 100., lightness);
    Rgba { r, g, b, a: 1. }
}

/// A box shadow as CSS writes it, `0 <y> <blur> <color>`. CSS blurs a
/// shadow by a Gaussian whose deviation is half its blur radius (CSS
/// Backgrounds and Borders, "Drop Shadows"); GPUI's blur radius is that
/// deviation itself (`sigma` in its shaders), so CSS's number is halved.
pub fn css_shadow(y: f32, blur: f32, color: impl Into<gpui::Hsla>) -> gpui::BoxShadow {
    gpui::BoxShadow::new(gpui::px(0.), gpui::px(y), color.into()).blur_radius(gpui::px(blur / 2.))
}

/// What a raised surface casts below it, in each palette: for one edged
/// with `line` of its own, as the wall's letters and its type-to-find are.
pub fn drop_shadow() -> BoxShadow {
    drop_shadow_in(dark())
}

fn drop_shadow_in(dark: bool) -> BoxShadow {
    if dark {
        css_shadow(14., 40., rgba(0x00000073))
    } else {
        css_shadow(12., 34., rgba(0x1c223029))
    }
}

/// A raised surface's shadow: what it casts, and a hairline round it.
pub fn shadow() -> Vec<BoxShadow> {
    let edge = if dark() { 0xffffff12 } else { 0x1c223012 };
    vec![
        drop_shadow(),
        BoxShadow::new(px(0.), px(0.), Hsla::from(rgba(edge))).spread_radius(px(1.)),
    ]
}

/// A card raised over the page, as a popover, a menu or a hover card is:
/// `raised`, with its corners at `radius` and the raised shadow.
pub fn card(radius: f32) -> Div {
    div().rounded(px(radius)).bg(raised()).shadow(shadow())
}

/// Named typography scale ("Visual scales" in docs/internals/desktop.md).
/// Preserves weight 650 alongside 500, 600, and bold without collapsing it.
pub mod text {
    use gpui::{FontWeight, Hsla, SharedString};

    use crate::tracked::{Tracked, tracked};

    /// Semi-bold emphasis used on section headings, panel titles, and active rows.
    pub const WEIGHT_DEMI: FontWeight = FontWeight(650.);
    pub const WEIGHT_SEMIBOLD: FontWeight = FontWeight(600.);
    pub const WEIGHT_MEDIUM: FontWeight = FontWeight(500.);
    const _: () = assert!(WEIGHT_DEMI.0 > FontWeight::SEMIBOLD.0);
    const _: () = assert!(WEIGHT_DEMI.0 < FontWeight::BOLD.0);

    /// A tracked heading role: point size, fixed line height, weight, and tracking in ems.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct Role {
        pub size: f32,
        pub line_height: f32,
        pub weight: FontWeight,
        pub tracking: f32,
    }

    impl Role {
        /// Shapes `text` in this role's size, line height, weight, and tracking.
        pub fn tracked(self, text: impl Into<SharedString>, color: impl Into<Hsla>) -> Tracked {
            tracked(
                text,
                self.size,
                self.line_height,
                self.weight,
                color,
                self.tracking,
            )
        }
    }

    /// Page title (History, blank tabs): 30 pt on 42 pt, bold, −0.022 em.
    pub const PAGE_TITLE: Role = Role {
        size: 30.,
        line_height: 42.,
        weight: FontWeight::BOLD,
        tracking: -0.022,
    };
    /// Dated wall group heading: 24 pt on 30 pt, semibold, −0.015 em.
    pub const GROUP_HEADING: Role = Role {
        size: 24.,
        line_height: 30.,
        weight: FontWeight::SEMIBOLD,
        tracking: -0.015,
    };
    /// Panel or shelf heading (Up next, album/artist shelves): 18 pt on 1.4×, weight 650, −0.01 em.
    pub const PANEL_TITLE: Role = Role {
        size: 18.,
        line_height: 18. * 1.4,
        weight: WEIGHT_DEMI,
        tracking: -0.01,
    };

    /// Sub-heading point size (gallery sections, Lean back track title): 17 pt at weight 650.
    pub const SUB_HEADING: f32 = 17.;
    /// Devices section heading: 16 pt on 22 pt at weight 650.
    pub const SECTION_HEADING: f32 = 16.;
    pub const SECTION_HEADING_LINE: f32 = 22.;
    /// Base body text size (14 pt) and relative line-height multiplier (1.4).
    pub const BODY: f32 = 14.;
    pub const BODY_LINE_HEIGHT: f32 = 1.4;
    /// Track and song row title: 14 pt, weight 500.
    pub const ROW_TITLE: f32 = 14.;
    /// Notice box and toast copy: 13.5 pt.
    pub const NOTICE: f32 = 13.5;
    /// Compact control and chip text: 13 pt.
    pub const CONTROL: f32 = 13.;
    /// Secondary line and quiet label: 12.5 pt.
    pub const LABEL: f32 = 12.5;
}

/// Corner radii in points ("Visual scales" in docs/internals/desktop.md).
pub mod radius {
    pub const SM: f32 = 6.;
    pub const MD: f32 = 8.;
    pub const ROW: f32 = 9.;
    pub const CARD_SM: f32 = 10.;
    pub const CARD: f32 = 12.;
    pub const CARD_LG: f32 = 14.;
    pub const SHEET: f32 = 16.;
}

/// Spacing scale in points ("Visual scales" in docs/internals/desktop.md).
pub mod space {
    pub const XXS: f32 = 2.;
    pub const SM: f32 = 6.;
    pub const MD: f32 = 8.;
    pub const LG: f32 = 12.;
    pub const XL: f32 = 16.;
    pub const XXL: f32 = 24.;
    pub const PAGE_X: f32 = 40.;
}

/// Recurring control heights in points ("Visual scales" in docs/internals/desktop.md).
pub mod control {
    pub const COMPACT: f32 = 28.;
    pub const POP_UP: f32 = 30.;
    pub const INPUT: f32 = 32.;
    pub const REGULAR: f32 = 36.;
}

/// Palette-independent ink, fills, and hairlines drawn over artwork.
pub mod on_media {
    use gpui::{Rgba, rgb, rgba};

    /// Dark ground behind artwork banners and dark words on light media buttons.
    pub fn dark() -> Rgba {
        rgb(0x17181b)
    }
    /// Hairline between joined light media buttons.
    pub fn divider() -> Rgba {
        rgba(0x17181b30)
    }
    /// Primary light ink and media button ground over darkened artwork.
    pub fn ink() -> Rgba {
        rgb(0xf5f5f6)
    }
    /// Secondary light text over darkened artwork.
    pub fn dim() -> Rgba {
        rgba(0xffffffc7)
    }
    /// Hover/button fill over darkened artwork.
    pub fn fill() -> Rgba {
        rgba(0xffffff29)
    }
    /// Hairline divider over darkened artwork.
    pub fn line() -> Rgba {
        rgba(0xffffff1f)
    }
    /// Soft-tile artist monogram over placeholder artwork.
    pub fn initial() -> Rgba {
        rgba(0xffffffeb)
    }
    /// Pure white glyph or focus ring over artwork.
    pub fn white() -> Rgba {
        rgb(0xffffff)
    }
    /// Inner 1-pt hairline around artwork so dark covers meet dark pages cleanly.
    pub fn art_edge() -> Rgba {
        rgba(0x80808024)
    }
}

/// Darkening washes and gradient stops over artwork backdrops.
pub mod scrim {
    use gpui::{Rgba, rgba};

    /// Uniform darkening wash (`brightness(0.6)`) over banner artwork.
    pub fn dim() -> Rgba {
        rgba(0x00000066)
    }
    /// Dark veil behind the play glyph on hovered search song artwork.
    pub fn cover_overlay() -> Rgba {
        rgba(0x00000073)
    }
    /// Left-to-right banner gradient stops darkening behind banner text.
    pub fn banner_left() -> (Rgba, Rgba) {
        (rgba(0x0c0c_0e9e), rgba(0x0c0c_0e0a))
    }
    /// Bottom-to-top banner gradient stops darkening behind banner text.
    pub fn banner_bottom() -> (Rgba, Rgba) {
        (rgba(0x0c0c_0e73), rgba(0x0c0c_0e00))
    }
}

/// Named elevation shadows ("Visual scales" in docs/internals/desktop.md).
pub mod elevation {
    use gpui::{BoxShadow, Hsla, Rgba, px, rgba};

    use super::{acc, cover_shadow, css_shadow, dark};

    /// Shadow under a toast pill over the player bar.
    pub fn toast() -> Vec<BoxShadow> {
        vec![css_shadow(10., 30., rgba(0x00000059))]
    }

    /// Subtle help-tag shadow and hairline under a hover tooltip.
    pub fn tooltip() -> Vec<BoxShadow> {
        let (cast, edge) = if dark() {
            (css_shadow(3., 10., rgba(0x00000059)), rgba(0xffffff16))
        } else {
            (css_shadow(2., 8., rgba(0x1c223018)), rgba(0x1c22301a))
        };
        vec![
            cast,
            BoxShadow::new(px(0.), px(0.), Hsla::from(edge)).spread_radius(px(1.)),
        ]
    }

    /// Outer shadow for a docked side sheet (Up next when shifting the page).
    pub fn sheet_docked() -> BoxShadow {
        css_shadow(10., 30., rgba(0x00000033))
    }

    /// Outer shadow for a floating side sheet (Up next overlaying the page).
    pub fn sheet_floating() -> BoxShadow {
        css_shadow(24., 70., rgba(0x0000006b))
    }

    /// Shadow under an album cover on a detail page.
    pub fn cover() -> Vec<BoxShadow> {
        vec![if dark() {
            css_shadow(22., 54., cover_shadow())
        } else {
            css_shadow(16., 40., cover_shadow())
        }]
    }

    /// Scaled shadow under Lean back's stage artwork and cover flight.
    pub fn stage_cover(opacity: f32, scale: f32) -> BoxShadow {
        let (y, blur, color) = if dark() {
            (30., 80., rgba(0x00000073))
        } else {
            (18., 44., rgba(0x28261e38))
        };
        let color = Rgba {
            a: color.a * opacity,
            ..color
        };
        css_shadow(y * scale, blur * scale, color)
    }

    /// Focused search field accent glow.
    pub fn field_focus() -> Vec<BoxShadow> {
        vec![
            BoxShadow::new(px(0.), px(0.), Hsla::from(Rgba { a: 0.55, ..acc() }))
                .spread_radius(px(2.)),
        ]
    }
}

/// Named UI transition durations in milliseconds. Readiness waits, choreography,
/// and debounce timers (`TINT_MS`, `EQ_PERIOD`, `FACT_MS`, `DRIFT_MS`, etc.)
/// stay local to their subsystems.
pub mod motion {
    use std::time::Duration;

    /// Fast fade or drop (120 ms): cover reveal, dropped cover flight.
    pub const FAST_MS: f32 = 120.;
    /// Popover entrance (140 ms): Search results rise.
    pub const POPOVER_MS: f32 = 140.;
    /// Crisp exit (160 ms): Up next slide-out, Play on dim-out.
    pub const EXIT_MS: f32 = 160.;
    /// Standard UI transition (200 ms): cover flight, banner hold, menu mark-in.
    pub const MEDIUM_MS: f32 = 200.;
    /// Emphasized entrance (240 ms): Play on light-up, Lean back fade.
    pub const EMPHASIS_MS: f32 = 240.;
    /// Mark-out settle (250 ms): menu mark-out.
    pub const SETTLE_MS: f32 = 250.;
    /// Deliberate UI transition (300 ms): page arrival, backdrop fade, scrollbar fade.
    pub const SLOW_MS: f32 = 300.;

    /// Converts a millisecond token into a [`Duration`].
    pub const fn dur(ms: f32) -> Duration {
        Duration::from_millis(ms as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_light_palette_casts_its_own_shadow_and_a_raised_card_wears_it() {
        let (dark, light) = (drop_shadow_in(true), drop_shadow_in(false));
        assert_ne!(
            dark.color, light.color,
            "the light palette's is not the dark's"
        );
        assert!(
            light.color.a < dark.color.a,
            "a light window's shadow is the softer"
        );
        let shadow = shadow();
        assert_eq!(shadow.len(), 2);
        assert_eq!(
            shadow.first().map(|cast| cast.color),
            Some(drop_shadow().color)
        );
    }

    #[test]
    fn a_pressed_control_s_words_still_show_on_the_palette_s_grounds() {
        for dark in [true, false] {
            for words in [INK, DIM, FAINT] {
                for ground in [BG, BAR_BG, SURF, RAISED] {
                    let ground = side(ground, dark);
                    let pressed = mix(ground, side(words, dark), PRESSED);
                    let ratio = accent::contrast(pressed, ground);
                    assert!(ratio >= 3., "dark {dark}: {words:08x?} pressed: {ratio:.2}");
                }
            }
        }
    }

    #[test]
    fn a_device_s_bar_of_room_shows_each_stretch_on_the_empty_bar_whatever_the_accent() {
        for (dark, look) in [(true, DARK_LOOK), (false, LIGHT_LOOK)] {
            let bg = side(BG, dark);
            let bar = empty_bar(bg, side(FILL, dark));
            let system = [
                0x007affff, 0xff5257ff, 0xffc600ff, 0x62ba46ff, 0x8c8c8cff, 0xffff00ff, 0xffffffff,
                0x000000ff,
            ];
            let accents = system
                .map(|accent| accent::derive(rgba(accent), &look))
                .into_iter()
                .chain([side(ACC, dark)]);
            for acc in accents {
                let adding = quieted(bg, bar, acc);
                for color in [acc, adding] {
                    let ratio = accent::contrast(color, bar);
                    assert!(ratio >= ROOM_CONTRAST, "dark {dark}, {acc:?}: {ratio:.2}");
                }
                // Beside one another, they are told apart without the hue.
                let ratio = accent::contrast(acc, adding);
                assert!(ratio >= 1.25, "dark {dark}, {acc:?}: {ratio:.2}");
            }
            for other in [quieted(bg, bar, side(FAINT, dark)), side(NEED_TEXT, dark)] {
                let ratio = accent::contrast(other, bar);
                assert!(ratio >= ROOM_CONTRAST, "dark {dark}, {other:?}: {ratio:.2}");
            }
        }
    }

    /// A token's colour in one appearance.
    fn side(token: Token, dark: bool) -> Rgba {
        rgba(if dark { token.0 } else { token.1 })
    }

    #[test]
    fn a_status_s_mark_shows_on_the_page_and_its_words_read_on_every_ground() {
        for dark in [true, false] {
            for mark in [OK, NEED, FAIL] {
                for ground in [BG, RAISED] {
                    let ratio = accent::contrast(side(mark, dark), side(ground, dark));
                    assert!(ratio >= 3., "dark {dark}: {mark:08x?}: {ratio:.2}");
                }
            }
            for words in [OK_TEXT, NEED_TEXT, FAIL_TEXT] {
                for ground in [BG, BAR_BG, SURF, RAISED] {
                    let ratio = accent::contrast(side(words, dark), side(ground, dark));
                    assert!(ratio >= 4.5, "dark {dark}: {words:08x?}: {ratio:.2}");
                }
                // And on a neutral button on the page.
                let page = side(BG, dark);
                let button = mix(
                    page,
                    Rgba {
                        a: 1.,
                        ..side(FILL, dark)
                    },
                    side(FILL, dark).a,
                );
                let ratio = accent::contrast(side(words, dark), button);
                assert!(
                    ratio >= 4.5,
                    "dark {dark}: {words:08x?} on fill: {ratio:.2}"
                );
            }
        }
    }

    #[test]
    fn only_what_waits_or_went_wrong_has_a_box_and_its_words_and_mark_read_on_it() {
        for status in [Status::Quiet, Status::Ok, Status::Working] {
            assert_eq!(status.tint(), None);
        }
        assert_eq!(Status::Need.tint(), Some(need_tint()));
        assert_eq!(Status::Fail.tint(), Some(fail_tint()));
        for dark in [true, false] {
            for (mark, tint) in [(NEED_TEXT, NEED_TINT), (FAIL_TEXT, FAIL_TINT)] {
                let tint = side(tint, dark);
                let on = mix(side(BG, dark), Rgba { a: 1., ..tint }, tint.a);
                for words in [INK, DIM] {
                    let ratio = accent::contrast(side(words, dark), on);
                    assert!(ratio >= 4.5, "dark {dark}: {words:08x?}: {ratio:.2}");
                }
                let ratio = accent::contrast(side(mark, dark), on);
                assert!(ratio >= 3., "dark {dark}: {mark:08x?}: {ratio:.2}");
            }
        }
    }

    #[test]
    fn a_pill_s_words_read_on_its_ground_over_the_page() {
        // A pill lies on the page, beside a name or in a row of a list.
        for dark in [true, false] {
            let page = side(BG, dark);
            let working = Rgba {
                a: LIT_TINT,
                ..side(WORKING, dark)
            };
            for (name, words, tint) in [
                ("quiet", DIM, side(FILL, dark)),
                ("ok", OK_TEXT, side(OK_TINT, dark)),
                ("working", WORKING_TEXT, working),
                ("need", NEED_TEXT, side(NEED_TINT, dark)),
                ("fail", FAIL_TEXT, side(FAIL_TINT, dark)),
            ] {
                let on = mix(page, Rgba { a: 1., ..tint }, tint.a);
                let ratio = accent::contrast(side(words, dark), on);
                assert!(ratio >= 4.5, "dark {dark}, {name}: {ratio:.2}");
            }
        }
    }

    #[test]
    fn a_notice_s_mark_shows_on_the_ink() {
        for dark in [true, false] {
            for status in [
                Status::Quiet,
                Status::Ok,
                Status::Working,
                Status::Need,
                Status::Fail,
            ] {
                let ratio = accent::contrast(side(status.on_ink(), dark), side(INK, dark));
                assert!(ratio >= 3., "dark {dark}: {status:?}: {ratio:.2}");
            }
        }
    }

    #[test]
    fn red_words_and_marks_read_on_every_ground_at_rest_and_under_the_pointer() {
        // A destructive button, and a place whose output failed in the Play
        // on picker, which lies on `raised`.
        for dark in [true, false] {
            for ground in [BG, BAR_BG, SURF, RAISED] {
                let ground = side(ground, dark);
                let hovered = mix(ground, side(FAIL, dark), FAIL_HOVER);
                for (state, under) in [("rest", ground), ("hover", hovered)] {
                    let words = accent::contrast(side(FAIL_TEXT, dark), under);
                    assert!(words >= 4.5, "dark {dark}, {state}: words {words:.2}");
                    let mark = accent::contrast(side(FAIL, dark), under);
                    assert!(mark >= 3., "dark {dark}, {state}: mark {mark:.2}");
                }
            }
        }
    }

    #[test]
    fn a_place_out_of_reach_reads_in_the_picker() {
        // It cannot be chosen, so neither the pointer nor the keys light
        // it: its ring and line lie on the picker's `raised` alone.
        for dark in [true, false] {
            let ground = side(RAISED, dark);
            let mark = accent::contrast(side(NEED, dark), ground);
            assert!(mark >= 3., "dark {dark}: mark {mark:.2}");
            let words = accent::contrast(side(NEED_TEXT, dark), ground);
            assert!(words >= 4.5, "dark {dark}: words {words:.2}");
        }
    }

    #[test]
    fn a_place_taken_over_reads_in_the_picker_at_rest_and_lit() {
        for dark in [true, false] {
            let ground = side(RAISED, dark);
            let fill = side(FILL, dark);
            let lit = mix(ground, Rgba { a: 1., ..fill }, fill.a);
            // Lit, its words stand beside its mark and say it whole.
            let mark = accent::contrast(side(NEED, dark), ground);
            assert!(mark >= 3., "dark {dark}: mark {mark:.2}");
            for (state, under) in [("rest", ground), ("lit", lit)] {
                let words = accent::contrast(side(NEED_TEXT, dark), under);
                assert!(words >= 4.5, "dark {dark}, {state}: words {words:.2}");
            }
        }
    }

    #[test]
    fn primary_words_read_and_its_ground_shows() {
        for system in SYSTEMS.map(|system| system.map(rgba)) {
            let grounds = [
                (true, rgba(primary_dark(system))),
                (false, rgba(accents(system).1)),
            ];
            for (dark, ground) in grounds {
                let hovered = mix(ground, rgba(INK.1), PRIMARY_HOVER);
                for (state, under) in [("rest", ground), ("hover", hovered)] {
                    let ratio = accent::contrast(rgba(ON_PRIMARY), under);
                    assert!(ratio >= 4.5, "{system:?} dark {dark}, {state}: {ratio:.2}");
                }
                // At rest, where a primary button is drawn: never on `raised`,
                // where the dark's falls just short.
                for on in [BG, BAR_BG, SURF] {
                    let ratio = accent::contrast(ground, side(on, dark));
                    assert!(
                        ratio >= 3.,
                        "{system:?} dark {dark} on {on:08x?}: {ratio:.2}"
                    );
                }
            }
        }
    }

    /// The palette's own accent, each system's default, then some a system
    /// names.
    const SYSTEMS: [Option<u32>; 9] = [
        None,
        Some(0x027affff),
        Some(0x0078d4ff),
        Some(0x3584e4ff),
        Some(0x007affff),
        Some(0xffc600ff),
        Some(0xff3b30ff),
        Some(0x28cd41ff),
        Some(0x8c8c8cff),
    ];

    #[test]
    fn switch_knob_reads_on_every_accent() {
        for system in SYSTEMS.map(|system| system.map(rgba)) {
            let accent = accents(system);
            for dark in [true, false] {
                let ratio = accent::contrast(side(ON_ACCENT, dark), side(accent, dark));
                assert!(ratio >= 4.5, "{system:?} dark {dark}: {ratio:.2}");
            }
        }
    }

    #[test]
    fn dark_accent_and_primary_are_worked_out_from_the_light_accent() {
        let worn = accent::hex(accent::derive(rgba(ACC.1), &DARK_LOOK));
        assert_eq!(ACC.0, worn, "{:08x} is not {worn:08x}", ACC.0);
        let solid = accent::hex(accent::solid(rgba(ACC.1), LIGHT_LOOK.chroma));
        assert_eq!(PRIMARY_DARK, solid, "{PRIMARY_DARK:08x} is not {solid:08x}");
    }

    #[test]
    fn dark_ok_and_need_are_no_more_vivid_than_the_accent() {
        let [_, accent, _] = accent::oklch(rgba(ACC.0));
        for status in [OK, OK_TEXT, NEED, NEED_TEXT] {
            let [_, chroma, _] = accent::oklch(rgba(status.0));
            assert!(
                chroma <= accent,
                "{:08x}: {chroma:.3} over {accent:.3}",
                status.0
            );
        }
    }

    #[test]
    fn amber_and_red_differ_in_lightness_where_a_badge_has_no_words() {
        for dark in [true, false] {
            let ratio = accent::contrast(side(NEED, dark), side(FAIL, dark));
            assert!(ratio >= 1.4, "dark {dark}: {ratio:.2}");
        }
    }

    #[test]
    fn working_keeps_the_app_s_own_colour_whatever_the_system_s_accent() {
        for system in [0xff3b30ff, 0x28cd41ff] {
            let (dark, light) = accents(Some(rgba(system)));
            assert_ne!((dark, light), WORKING, "{system:08x}");
        }
        assert_eq!(WORKING, ACC);
    }

    #[test]
    fn hover_and_press_are_the_palette_s_own() {
        let style =
            |refine: fn(StyleRefinement) -> StyleRefinement| refine(StyleRefinement::default());
        assert_eq!(style(pressed).opacity, Some(PRESSED));
        assert_eq!(style(hovered_solid).opacity, Some(SOLID_HOVER));
        assert_eq!(style(lifted).inset.top, Some(px(-LIFT).into()));
        assert_eq!(style(settled).inset.top, Some(px(0.).into()));
    }

    #[test]
    fn with_no_system_accent_the_palette_keeps_its_own() {
        assert_eq!(accents(None), ACC);
        // And its own has a hue for what is lit to wear.
        assert!(accent::has_hue(rgba(ACC.0)) && accent::has_hue(rgba(ACC.1)));
    }

    #[test]
    fn a_system_accent_reads_on_every_ground_of_its_appearance() {
        for system in [0xffc600ff, 0x007affff, 0xffffffff, 0x101010ff] {
            let (dark, light) = accents(Some(rgba(system)));
            for (accent, look) in [(dark, DARK_LOOK), (light, LIGHT_LOOK)] {
                for ground in look.grounds {
                    let ratio = accent::contrast(rgba(accent), rgba(*ground));
                    assert!(ratio >= accent::CONTRAST, "{system:08x}: {ratio:.2}");
                    let lit = mix(rgba(*ground), rgba(accent), LIT_TINT);
                    let ratio = accent::contrast(rgba(accent), lit);
                    assert!(ratio >= accent::CONTRAST, "{system:08x} lit: {ratio:.2}");
                }
            }
        }
    }
}
