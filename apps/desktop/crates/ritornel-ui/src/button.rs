//! The app's buttons, by what each is for ("Buttons" in
//! docs/internals/desktop.md): a capsule 36 points tall, its label at 14
//! points and 600, or a compact one, 28 and 13. What a page is for wears
//! the accent, and a button is never drawn in a status's colour but to take
//! something away.
//!
//! An icon alone is an `icon_button`. The Settings window's push buttons are
//! AppKit's (`settings/controls.rs`), and the two media roles keep their own
//! contrast over darkened artwork.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    Anchor, AnyView, App, AppContext as _, Bounds, ClickEvent, Context, Element, ElementId,
    GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId, InteractiveElement, IntoElement,
    LayoutId, ParentElement, Pixels, Render, RenderOnce, Rgba, Role as A11yRole, SharedString,
    Stateful, StatefulInteractiveElement, Styled, Window, anchored, div, point,
    prelude::FluentBuilder, px,
};

use crate::InteractiveExt as _;
use crate::icons::icon;
use crate::marks::Mark;
use crate::theme::{self, Status};

/// What a button is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// What the page is for, at most one in view: the accent.
    Primary,
    /// Anything else, as Not now, Stop or Cancel: a neutral ground.
    Secondary,
    /// The main action on darkened artwork.
    MediaPrimary,
    /// The icon-only menu next to Play on darkened artwork.
    MediaOptions,
    /// More of the same thing, at a row's end or in a sentence: the
    /// accent's words alone.
    Quiet,
    /// Takes something away: red words, edged in red, with a little red
    /// under the pointer.
    Destructive,
}

/// How a button of a role is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Look {
    ground: Option<Rgba>,
    words: Rgba,
    edge: Option<Rgba>,
    /// Its working arc's colour: a status's own, but on a solid ground,
    /// where that would not show, its words'.
    arc: Rgba,
}

fn look(role: Role) -> Look {
    match role {
        Role::Primary => Look {
            ground: Some(theme::primary()),
            words: theme::on_primary(),
            edge: None,
            arc: theme::on_primary(),
        },
        Role::Secondary => Look {
            ground: Some(theme::fill()),
            words: theme::ink(),
            edge: None,
            arc: theme::working(),
        },
        Role::MediaPrimary | Role::MediaOptions => Look {
            ground: Some(theme::on_media::ink()),
            words: theme::on_media::dark(),
            edge: None,
            arc: theme::on_media::dark(),
        },
        Role::Quiet => Look {
            ground: None,
            words: theme::acc(),
            edge: None,
            arc: theme::working(),
        },
        // No neutral ground: on a raised surface in the dark, the red words
        // would fall under 4.5:1 on one.
        Role::Destructive => Look {
            ground: None,
            words: theme::fail_text(),
            edge: Some(theme::fail()),
            arc: theme::working(),
        },
    }
}

/// What a button does when it is clicked.
type OnClick = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// How big a button's icon is, and its working arc, in points.
const GLYPH: f32 = 14.;

/// A button for `role`, saying `label`.
#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    /// What it is called where its label alone does not tell it from others.
    name: Option<SharedString>,
    role: Role,
    icon: Option<&'static str>,
    busy: bool,
    disabled: bool,
    compact: bool,
    collapse: f32,
    joined: f32,
    menu_open: bool,
    expanded: Option<bool>,
    on_click: Option<OnClick>,
}

impl std::fmt::Debug for Button {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Button")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Button {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>, role: Role) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            name: None,
            role,
            icon: None,
            busy: false,
            disabled: false,
            compact: false,
            collapse: 0.,
            joined: 0.,
            menu_open: false,
            expanded: None,
            on_click: None,
        }
    }

    /// The accessible name, for a label that others on the page have too. It
    /// begins with the label, for whoever speaks what they see.
    pub fn name(mut self, name: impl Into<SharedString>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// The icon before its label, by name (`icons.rs`).
    pub fn icon(mut self, name: &'static str) -> Self {
        self.icon = Some(name);
        self
    }

    /// Close a labelled button to its icon. At 1 the button is circular.
    /// The same element keeps its accessible name and focus throughout.
    /// Buttons without an icon keep their label at every position.
    pub fn collapse(mut self, fraction: f32) -> Self {
        self.collapse = fraction.clamp(0., 1.);
        self
    }

    /// Straightens the trailing corners toward square against a neighbouring menu button.
    pub fn joined(mut self, fraction: f32) -> Self {
        self.joined = fraction.clamp(0., 1.);
        self
    }

    /// Keeps the playback menu control marked while its menu is open.
    pub fn menu_open(mut self, open: bool) -> Self {
        self.menu_open = open;
        self
    }

    /// Whether what it opens on the page is open (`aria_expanded`).
    pub fn expanded(mut self, open: bool) -> Self {
        self.expanded = Some(open);
        self
    }

    /// Whether what it does is being done: it shows the working arc, in its
    /// icon's place or else its label's, at the width it has at rest, and
    /// cannot be clicked.
    pub fn busy(mut self, busy: bool) -> Self {
        self.busy = busy;
        self
    }

    /// Whether it cannot be used now.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Smaller, for a button in a row or a box.
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub fn on_click(
        mut self,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(on_click));
        self
    }
}

impl RenderOnce for Button {
    fn render(self, window: &mut Window, _: &mut App) -> impl IntoElement {
        let Self { id, role, busy, .. } = self;
        let Look {
            ground,
            words,
            edge,
            arc,
        } = look(role);
        let (height, pad, text) = if self.compact {
            (
                theme::control::COMPACT,
                theme::space::LG,
                theme::text::CONTROL,
            )
        } else {
            (theme::control::REGULAR, 18., theme::text::BODY)
        };
        // Fade the whole word before taking any space from it. Scrolling can
        // stop at any fraction, including halfway through a long label.
        let collapse = if role == Role::MediaOptions {
            1.
        } else if self.icon.is_some() {
            self.collapse
        } else {
            0.
        };
        let shown = (1. - 4. * collapse).max(0.);
        let closed = ((collapse - 0.25) / 0.75).max(0.);
        let inset = (height - GLYPH) / 2. - if edge.is_some() { 1. } else { 0. };
        let pad = pad + closed * (inset - pad);
        // Close from the trailing edge. Centring the icon in the space
        // left by its label would send it right, then back to the left.
        let right = if closed > 0. && closed < 1. {
            let width = crate::tracked::tracked(
                self.label.clone(),
                text,
                text,
                theme::text::WEIGHT_SEMIBOLD,
                words,
                0.,
            )
            .width(window);
            pad + (width + 7.) * (1. - closed)
        } else {
            pad
        };
        let radius = height / 2.;
        let selector = id.to_string();
        let part = |part: &'static str| {
            let selector = selector.clone();
            move || format!("{selector}-{part}")
        };
        let working = || {
            div()
                .debug_selector(part("arc"))
                .flex_none()
                .child(Mark::here(Status::Working).draw_in(GLYPH, arc))
        };
        let glyph = self.icon.map(|name| {
            if busy {
                working()
            } else {
                div()
                    .debug_selector(part("icon"))
                    .flex_none()
                    .child(icon(name, GLYPH, words))
            }
        });
        // With no icon to stand in for, the arc takes the label's place, and
        // the label, unseen, keeps its width.
        let over = (busy && glyph.is_none()).then(|| {
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(working())
        });
        crate::reveal_focus(
            div()
                .id(id)
                .debug_selector(|| selector.clone())
                .relative()
                .h(px(height))
                .pl(px(pad))
                .pr(px(right))
                .rounded_l(px(radius))
                .rounded_r(px(radius * (1. - self.joined)))
                .when(role == Role::MediaOptions, |b| {
                    b.aria_expanded(self.menu_open)
                        .when(self.menu_open, |b| b.opacity(theme::PRESSED))
                        .rounded_l(px(0.))
                        .border_l_1()
                        .border_color(theme::on_media::divider())
                })
                .flex()
                .flex_none()
                .items_center()
                .gap(px(7.))
                .whitespace_nowrap()
                .text_size(px(text))
                .font_weight(theme::text::WEIGHT_SEMIBOLD)
                .text_color(words)
                .when_some(ground, |button, ground| button.bg(ground))
                .when_some(edge, |button, edge| button.border_1().border_color(edge))
                .when(self.disabled, |button| button.opacity(theme::DISABLED))
                .role(A11yRole::Button)
                .aria_label(self.name.unwrap_or_else(|| self.label.clone()))
                .when_some(self.expanded, StatefulInteractiveElement::aria_expanded)
                .when(!busy && !self.disabled, |button| {
                    button
                        .keyboard_focus(match role {
                            Role::Primary | Role::MediaPrimary | Role::MediaOptions => words,
                            _ => theme::focus_ring(),
                        })
                        .hover(move |style| match role {
                            // Darker in both appearances, away from its white
                            // words, rather than fading toward the page.
                            Role::Primary => style.bg(theme::primary_hover()),
                            Role::Secondary => theme::hovered_on_fill(style),
                            Role::MediaPrimary | Role::MediaOptions => theme::hovered_solid(style),
                            Role::Quiet => theme::hovered(style),
                            Role::Destructive => style.bg(theme::fail_hover()),
                        })
                        .active(theme::pressed)
                        .when_some(self.on_click, |button, on_click| button.on_click(on_click))
                })
                .children(glyph)
                .when(closed == 0., |button| {
                    button.child(
                        div()
                            .opacity(shown)
                            .when(over.is_some(), |label| label.invisible())
                            .child(self.label.clone()),
                    )
                })
                .children(over),
        )
    }
}

/// Native-feel hover delay before an [`IconButton`]'s tooltip appears.
pub const TOOLTIP_DELAY: Duration = Duration::from_millis(700);

/// Grace period after a tooltip hides during which hovering a sibling [`IconButton`]
/// shows its tooltip immediately instead of waiting [`TOOLTIP_DELAY`] again.
const TOOLTIP_WARM_WINDOW: Duration = Duration::from_millis(500);

/// Clearance in points between a bottom-bar button's top edge and its tooltip.
const TOOLTIP_ABOVE_GAP: f32 = 8.;

/// Shared warm-tooltip state for one GPUI `App`.
///
/// Compares `cx.background_executor().now()` when hover begins, so the warm
/// window needs no background cooldown timer and works with the window idle.
#[derive(Default)]
struct TooltipWarm {
    epoch: u64,
    showing: bool,
    last_hidden: Option<Instant>,
}

impl gpui::Global for TooltipWarm {}

impl TooltipWarm {
    fn is_warm(&self, now: Instant) -> bool {
        self.showing
            || self
                .last_hidden
                .is_some_and(|hidden| now.saturating_duration_since(hidden) < TOOLTIP_WARM_WINDOW)
    }

    fn clear(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.showing = false;
        self.last_hidden = None;
    }

    fn show(&mut self) -> u64 {
        self.epoch = self.epoch.wrapping_add(1);
        self.showing = true;
        self.last_hidden = None;
        self.epoch
    }

    fn hide(&mut self, epoch: u64, now: Instant) {
        if self.epoch == epoch {
            self.showing = false;
            self.last_hidden = Some(now);
        }
    }
}

#[derive(Default)]
enum TriggerPhase {
    #[default]
    Idle,
    Waiting {
        _task: gpui::Task<()>,
    },
    Showing {
        view: AnyView,
        mouse: gpui::Point<Pixels>,
    },
}

#[derive(Clone, Default)]
struct TriggerState {
    phase: Rc<RefCell<TriggerPhase>>,
    mouse_down: Rc<Cell<bool>>,
}

/// Overlay child on [`IconButton`] that manages tooltip show/hide timing directly
/// on mouse events, comparing [`TooltipWarm`] timestamps at hover time rather than
/// freezing a paint-time delay.
struct TooltipTrigger {
    id: ElementId,
    label: SharedString,
    shortcut: Option<SharedString>,
    above: bool,
}

fn build_icon_tooltip(
    label: SharedString,
    shortcut: Option<SharedString>,
    anchor: Option<Bounds<Pixels>>,
    cx: &mut App,
) -> AnyView {
    let epoch = cx.default_global::<TooltipWarm>().show();
    cx.new(|cx| {
        cx.on_release(move |_: &mut IconTooltip, cx| {
            let now = cx.background_executor().now();
            cx.default_global::<TooltipWarm>().hide(epoch, now);
        })
        .detach();
        IconTooltip {
            label,
            shortcut,
            anchor,
        }
    })
    .into()
}

impl Element for TooltipTrigger {
    type RequestLayoutState = ();
    type PrepaintState = (Hitbox, TriggerState);

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = gpui::Style {
            position: gpui::Position::Absolute,
            inset: gpui::Edges::all(gpui::Length::Definite(px(0.).into())),
            ..gpui::Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> (Hitbox, TriggerState) {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let state = global_id.map_or_else(TriggerState::default, |id| {
            window.with_element_state(id, |prev: Option<TriggerState>, _| {
                let state = prev.unwrap_or_default();
                (state.clone(), state)
            })
        });
        let still_hovered = !state.mouse_down.get()
            && !window.last_input_was_keyboard()
            && bounds.contains(&window.mouse_position());
        let active = {
            let mut phase = state.phase.borrow_mut();
            match &*phase {
                TriggerPhase::Showing { view, mouse } if still_hovered => {
                    Some((view.clone(), *mouse))
                }
                TriggerPhase::Showing { .. } => {
                    *phase = TriggerPhase::Idle;
                    None
                }
                TriggerPhase::Idle | TriggerPhase::Waiting { .. } => None,
            }
        };
        if let Some((view, mouse)) = active {
            if self.above
                && let Ok(tip) = view.clone().downcast::<IconTooltip>()
            {
                tip.update(cx, |tip, _| tip.anchor = Some(bounds));
            }
            let phase_ref = Rc::clone(&state.phase);
            let down_ref = Rc::clone(&state.mouse_down);
            window.set_tooltip(gpui::AnyTooltip {
                view,
                mouse_position: mouse,
                check_visible_and_update: Rc::new(move |_, window, _| {
                    let keep = !down_ref.get()
                        && !window.last_input_was_keyboard()
                        && bounds.contains(&window.mouse_position());
                    if !keep {
                        *phase_ref.borrow_mut() = TriggerPhase::Idle;
                    }
                    keep
                }),
            });
        }
        (hitbox, state)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        (hitbox, state): &mut (Hitbox, TriggerState),
        window: &mut Window,
        _: &mut App,
    ) {
        let current_view = window.current_view();
        let anchor = self.above.then_some(bounds);
        let label = self.label.clone();
        let shortcut = self.shortcut.clone();

        // Any click clears warm state and dismisses/cancels tooltips unconditionally.
        {
            let phase_ref = Rc::clone(&state.phase);
            let down_ref = Rc::clone(&state.mouse_down);
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |_: &gpui::MouseDownEvent, phase, window, cx| {
                if !phase.capture() {
                    return;
                }
                if hitbox.is_hovered(window) {
                    down_ref.set(true);
                }
                cx.default_global::<TooltipWarm>().clear();
                let was_showing = matches!(&*phase_ref.borrow(), TriggerPhase::Showing { .. });
                *phase_ref.borrow_mut() = TriggerPhase::Idle;
                if was_showing {
                    cx.notify(current_view);
                    window.refresh();
                }
            });
        }
        {
            let down_ref = Rc::clone(&state.mouse_down);
            window.on_mouse_event(move |_: &gpui::MouseUpEvent, phase, _, cx| {
                if phase.capture() && down_ref.replace(false) {
                    cx.default_global::<TooltipWarm>().clear();
                }
            });
        }
        {
            let phase_ref = Rc::clone(&state.phase);
            window.on_mouse_event(move |_: &gpui::ScrollEvent, phase, window, cx| {
                if !phase.capture() {
                    return;
                }
                let was_showing = matches!(&*phase_ref.borrow(), TriggerPhase::Showing { .. });
                if !matches!(&*phase_ref.borrow(), TriggerPhase::Idle) {
                    *phase_ref.borrow_mut() = TriggerPhase::Idle;
                }
                if was_showing {
                    cx.notify(current_view);
                    window.refresh();
                }
            });
        }
        {
            let phase_ref = Rc::clone(&state.phase);
            let down_ref = Rc::clone(&state.mouse_down);
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |event: &gpui::MouseMoveEvent, phase, window, cx| {
                if !phase.bubble() {
                    return;
                }
                let hovered = !down_ref.get() && hitbox.is_hovered(window);
                if !hovered {
                    let was_showing = matches!(&*phase_ref.borrow(), TriggerPhase::Showing { .. });
                    if !matches!(&*phase_ref.borrow(), TriggerPhase::Idle) {
                        *phase_ref.borrow_mut() = TriggerPhase::Idle;
                    }
                    if was_showing {
                        cx.notify(current_view);
                        window.refresh();
                    }
                    return;
                }
                if !matches!(&*phase_ref.borrow(), TriggerPhase::Idle) {
                    return;
                }
                let now = cx.background_executor().now();
                let warm = cx
                    .try_global::<TooltipWarm>()
                    .is_some_and(|w| w.is_warm(now));
                if warm {
                    let view = build_icon_tooltip(label.clone(), shortcut.clone(), anchor, cx);
                    *phase_ref.borrow_mut() = TriggerPhase::Showing {
                        view,
                        mouse: event.position,
                    };
                    cx.notify(current_view);
                    window.refresh();
                } else {
                    let phase_for_task = Rc::clone(&phase_ref);
                    let down_for_task = Rc::clone(&down_ref);
                    let (label, shortcut) = (label.clone(), shortcut.clone());
                    let task = window.spawn(cx, async move |cx| {
                        cx.background_executor().timer(TOOLTIP_DELAY).await;
                        let _ = cx.update(|window, cx| {
                            if down_for_task.get()
                                || window.last_input_was_keyboard()
                                || !bounds.contains(&window.mouse_position())
                            {
                                *phase_for_task.borrow_mut() = TriggerPhase::Idle;
                                return;
                            }
                            let view = build_icon_tooltip(label, shortcut, anchor, cx);
                            *phase_for_task.borrow_mut() = TriggerPhase::Showing {
                                view,
                                mouse: window.mouse_position(),
                            };
                            cx.notify(current_view);
                            window.refresh();
                        });
                    });
                    *phase_ref.borrow_mut() = TriggerPhase::Waiting { _task: task };
                }
            });
        }
    }
}

/// Visual style of an [`IconButton`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IconVariant {
    #[default]
    Ghost,
    Subtle,
    Solid,
    Toggle,
}

/// Named square sizes for an [`IconButton`] (`(box, icon)` in points).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IconSize {
    Xs,
    #[default]
    Sm,
    Md,
    Lg,
}

impl IconSize {
    const fn metrics(self) -> (f32, f32) {
        match self {
            Self::Xs => (24., 12.),
            Self::Sm => (theme::control::COMPACT, 14.),
            Self::Md => (32., 15.),
            Self::Lg => (theme::control::REGULAR, 16.),
        }
    }
}

/// Corner shape of an [`IconButton`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IconShape {
    #[default]
    Rounded,
    Circle,
}

/// Renders a standard help-tag tooltip view for text controls using the same
/// styling and pointer clearance as [`IconButton`] tooltips.
pub fn tooltip_view(label: impl Into<SharedString>, cx: &mut App) -> AnyView {
    let label = label.into();
    cx.new(|_| IconTooltip {
        label,
        shortcut: None,
        anchor: None,
    })
    .into()
}

/// Native help-tag tooltip. Anchored cleanly above `anchor` when placed on bottom-bar
/// controls, or given pointer clearance when following the cursor elsewhere.
struct IconTooltip {
    label: SharedString,
    shortcut: Option<SharedString>,
    anchor: Option<Bounds<Pixels>>,
}

impl Render for IconTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let card = div()
            .rounded(px(theme::radius::SM))
            .bg(theme::raised())
            .shadow(theme::elevation::tooltip())
            .debug_selector(|| "icon-tooltip".into())
            .max_w(px(260.))
            .flex()
            .items_center()
            .gap(px(theme::space::MD))
            .px(px(theme::space::MD))
            .py(px(3.))
            .text_size(px(12.))
            .line_height(px(16.))
            .text_color(theme::ink())
            .child(div().min_w_0().child(self.label.clone()))
            .when_some(self.shortcut.clone(), |tip, key| {
                tip.child(
                    div()
                        .flex_none()
                        .text_size(px(11.5))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .text_color(theme::dim())
                        .child(key),
                )
            });
        if let Some(target) = self.anchor {
            anchored()
                .position(point(
                    target.center().x,
                    target.top() - px(TOOLTIP_ABOVE_GAP),
                ))
                .anchor(Anchor::BottomCenter)
                .snap_to_window_with_margin(px(crate::EDGE_MARGIN))
                .child(card)
                .into_any_element()
        } else {
            div()
                .pt(px(18.))
                .pb(px(8.))
                .px(px(8.))
                .child(card)
                .into_any_element()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum IconHover {
    Default,
    Surface(Rgba),
    Fade,
    Still,
}

/// A button that is an icon alone, by name (`icons.rs`), with a required accessible label and a
/// built-in hover tooltip.
pub fn icon_button(
    id: impl Into<ElementId>,
    name: &'static str,
    label: impl Into<SharedString>,
) -> IconButton {
    let (side, glyph) = IconSize::Sm.metrics();
    IconButton {
        id: id.into(),
        name,
        aria_label: label.into(),
        variant: IconVariant::Ghost,
        size: (side, side),
        default_icon: glyph,
        icon_size: None,
        shape: IconShape::Rounded,
        radius: None,
        lit: false,
        expanded: None,
        disabled: false,
        busy: false,
        tooltip: None,
        shortcut: None,
        tooltip_above: false,
        icon_color: None,
        fill: None,
        hover: IconHover::Default,
        on_click: None,
    }
}

#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    name: &'static str,
    aria_label: SharedString,
    variant: IconVariant,
    size: (f32, f32),
    default_icon: f32,
    icon_size: Option<f32>,
    shape: IconShape,
    radius: Option<f32>,
    lit: bool,
    expanded: Option<bool>,
    disabled: bool,
    busy: bool,
    tooltip: Option<SharedString>,
    shortcut: Option<SharedString>,
    tooltip_above: bool,
    icon_color: Option<Rgba>,
    fill: Option<Rgba>,
    hover: IconHover,
    on_click: Option<OnClick>,
}

impl std::fmt::Debug for IconButton {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IconButton")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl IconButton {
    /// Visual variant (`Ghost`, `Subtle`, `Solid`, or `Toggle`).
    pub fn variant(mut self, variant: IconVariant) -> Self {
        self.variant = variant;
        self
    }

    /// Named square size (`Xs`, `Sm`, `Md`, or `Lg`); preserves any explicit [`Self::icon_size`].
    pub fn size(mut self, size: IconSize) -> Self {
        let (side, glyph) = size.metrics();
        self.size = (side, side);
        self.default_icon = glyph;
        self
    }

    /// Custom square size in points; scales the default icon to half the side.
    pub fn square(mut self, side: f32) -> Self {
        self.size = (side, side);
        self.default_icon = (side / 2.).round();
        self
    }

    /// Custom rectangular hit box in points.
    pub fn dimensions(mut self, width: f32, height: f32) -> Self {
        self.size = (width, height);
        self
    }

    /// Explicit icon size in points, independent of builder call order.
    pub fn icon_size(mut self, side: f32) -> Self {
        self.icon_size = Some(side);
        self
    }

    /// Corner shape (`Rounded` or `Circle`).
    pub fn shape(mut self, shape: IconShape) -> Self {
        self.shape = shape;
        self
    }

    /// Corner radius in points for [`IconShape::Rounded`].
    pub fn radius(mut self, radius: f32) -> Self {
        self.radius = Some(radius);
        self
    }

    /// Whether what it turns on is on.
    pub fn lit(mut self, lit: bool) -> Self {
        self.lit = lit;
        self
    }

    /// Disclosure state (`aria_expanded`); suppresses the hover tooltip while open.
    pub fn expanded(mut self, open: bool) -> Self {
        self.expanded = Some(open);
        self
    }

    /// Whether the button cannot be used now: dims it and blocks hover, focus, and clicks.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Whether its work is under way: replaces the icon with a working arc and blocks input.
    pub fn busy(mut self, busy: bool) -> Self {
        self.busy = busy;
        self
    }

    /// Overrides the visible hover tooltip text while keeping the required
    /// accessible label passed to [`icon_button`] for screen readers.
    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }

    /// Keyboard shortcut hint shown quietly beside the tooltip label.
    pub fn shortcut(mut self, shortcut: impl Into<SharedString>) -> Self {
        self.shortcut = Some(shortcut.into());
        self
    }

    /// Anchors the hover tooltip centered above this button's bounds instead of tracking
    /// the pointer, keeping bottom-bar transport tips clear of neighbouring buttons.
    pub fn tooltip_above(mut self) -> Self {
        self.tooltip_above = true;
        self
    }

    /// Resting icon colour override.
    pub fn icon_color(mut self, color: Rgba) -> Self {
        self.icon_color = Some(color);
        self
    }

    /// Background override for `Solid` or `lit` states.
    pub fn fill(mut self, color: Rgba) -> Self {
        self.fill = Some(color);
        self
    }

    /// Hover surface fill override (e.g. `theme::fill2()` on a filled row).
    pub fn hover_bg(mut self, color: Rgba) -> Self {
        self.hover = IconHover::Surface(color);
        self
    }

    /// Lightens the button with `theme::hovered_solid` under the pointer instead of tinting.
    pub fn hover_fade(mut self) -> Self {
        self.hover = IconHover::Fade;
        self
    }

    /// Keeps the resting look unchanged under the pointer.
    pub fn hover_none(mut self) -> Self {
        self.hover = IconHover::Still;
        self
    }

    pub fn on_click(
        mut self,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(on_click));
        self
    }

    /// Builds the configured `Stateful<Div>` for callers that attach extra GPUI hooks (such as
    /// `on_drop`, `capture_bounds`, or row-hover visibility).
    pub fn into_div(self) -> Stateful<gpui::Div> {
        const GROUP: &str = "icon-button";
        let selector = self.id.to_string();
        let active = !self.disabled && !self.busy;
        let is_solid = self.variant == IconVariant::Solid;
        let is_subtle = self.variant == IconVariant::Subtle;
        let glyph_size = self.icon_size.unwrap_or(self.default_icon);
        let color = self.icon_color.unwrap_or_else(|| {
            if is_solid {
                theme::bg()
            } else if self.lit {
                theme::acc()
            } else {
                theme::dim()
            }
        });
        let fade_hover =
            self.hover == IconHover::Fade || (self.hover == IconHover::Default && is_solid);
        let surface_hover = match self.hover {
            IconHover::Surface(bg) => Some(Some(bg)),
            IconHover::Default if is_subtle => Some(None),
            _ => None,
        };
        let ink_hover = active
            && self.hover != IconHover::Still
            && !fade_hover
            && !(surface_hover.is_some() && self.icon_color.is_some());
        let ground = if is_solid {
            Some(self.fill.unwrap_or_else(theme::ink))
        } else if self.lit {
            Some(self.fill.unwrap_or_else(theme::lit))
        } else {
            None
        };
        let tip_label = self.tooltip.unwrap_or_else(|| self.aria_label.clone());
        let tip_key = self.shortcut;
        let arc_color = if is_solid { color } else { theme::working() };
        let glyph = if self.busy {
            let arc = format!("{selector}-arc");
            div()
                .debug_selector(move || arc.clone())
                .child(Mark::here(Status::Working).draw_in(glyph_size, arc_color))
                .into_any_element()
        } else {
            icon(self.name, glyph_size, color)
                .when(ink_hover, |icon| {
                    icon.group_hover(GROUP, theme::hovered_ink)
                })
                .into_any_element()
        };

        let mut button = div()
            .id(self.id)
            .debug_selector(move || selector.clone())
            .group(GROUP)
            .w(px(self.size.0))
            .h(px(self.size.1))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .role(A11yRole::Button)
            .aria_label(self.aria_label)
            .when(self.shape == IconShape::Circle, Styled::rounded_full)
            .when(self.shape == IconShape::Rounded, |b| {
                b.rounded(px(self.radius.unwrap_or(theme::radius::MD)))
            })
            .when(self.variant == IconVariant::Toggle, |b| {
                b.aria_toggled(self.lit.into())
            })
            .when_some(self.expanded, StatefulInteractiveElement::aria_expanded)
            .when_some(ground, Styled::bg)
            .when(self.disabled, |b| b.opacity(theme::DISABLED));

        if active {
            button = button
                .keyboard_focus(theme::focus_ring())
                .active(theme::pressed)
                .when(fade_hover, |b| b.hover(theme::hovered_solid))
                .when_some(surface_hover, |b, custom| match custom {
                    Some(bg) => b.hover(move |style| style.bg(bg)),
                    None => b.hover(theme::hovered),
                })
                .when_some(self.on_click, StatefulInteractiveElement::on_click);
        }
        if self.expanded != Some(true) {
            button = button.relative().child(TooltipTrigger {
                id: ElementId::Name("tip".into()),
                label: tip_label,
                shortcut: tip_key,
                above: self.tooltip_above,
            });
        }
        button.child(glyph)
    }
}

impl RenderOnce for IconButton {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        crate::reveal_focus(self.into_div())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_taking_away_is_red() {
        let looks = [
            Role::Primary,
            Role::Secondary,
            Role::Quiet,
            Role::Destructive,
        ]
        .map(look);
        let [primary, secondary, quiet, destructive] = looks;
        assert_eq!(primary.ground, Some(theme::primary()));
        assert_eq!(
            (primary.words, primary.arc),
            (theme::on_primary(), theme::on_primary())
        );
        assert_eq!(secondary.ground, Some(theme::fill()));
        assert_eq!((quiet.ground, destructive.ground), (None, None));
        assert_eq!(destructive.words, theme::fail_text());
        for look in [primary, secondary, quiet] {
            assert_eq!(look.edge, None);
            assert!(look.words != theme::fail_text() && look.ground != Some(theme::fail()));
        }
    }

    #[derive(Default)]
    struct Host {
        icon: bool,
        busy: bool,
        disabled: bool,
        compact: bool,
        clicks: usize,
    }

    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let mut button = Button::new("sync", "Sync now", Role::Primary)
                .busy(self.busy)
                .disabled(self.disabled)
                .on_click(cx.listener(|host, _, _, _| host.clicks += 1));
            if self.icon {
                button = button.icon("plus");
            }
            if self.compact {
                button = button.compact();
            }
            div().flex().child(button)
        }
    }

    /// The button drawn as `host` has it, and what a click on it counts.
    fn drawn(
        host: Host,
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Bounds<gpui::Pixels>, [bool; 2], usize) {
        let (host, cx) = cx.add_window_view(|_, _| host);
        assert!(cx.refresh().is_ok());
        let bounds = cx.debug_bounds("sync");
        assert!(bounds.is_some(), "the button is drawn");
        let bounds = bounds.unwrap_or_default();
        let parts = ["sync-icon", "sync-arc"].map(|part| cx.debug_bounds(part).is_some());
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        (bounds, parts, host.read_with(cx, |host, _| host.clicks))
    }

    #[gpui::test]
    fn a_button_at_work_keeps_its_width_shows_the_arc_and_takes_no_click(
        cx: &mut gpui::TestAppContext,
    ) {
        for icon in [false, true] {
            for compact in [false, true] {
                let host = |busy, disabled| Host {
                    icon,
                    busy,
                    disabled,
                    compact,
                    clicks: 0,
                };
                let height = if compact { 28. } else { 36. };
                let (rest, parts, clicks) = drawn(host(false, false), cx);
                assert_eq!(rest.size.height, px(height));
                assert_eq!((parts, clicks), ([icon, false], 1));

                let (busy, parts, clicks) = drawn(host(true, false), cx);
                assert_eq!(busy, rest, "icon {icon}, compact {compact}");
                assert_eq!((parts, clicks), ([false, true], 0));

                let (disabled, parts, clicks) = drawn(host(false, true), cx);
                assert_eq!(disabled, rest);
                assert_eq!((parts, clicks), ([icon, false], 0));

                let (both, _, clicks) = drawn(host(true, true), cx);
                assert_eq!((both, clicks), (rest, 0));
            }
        }
    }

    #[gpui::test]
    fn an_icon_and_a_compact_button_change_its_width(cx: &mut gpui::TestAppContext) {
        let plain = drawn(Host::default(), cx).0.size.width;
        let icon = Host {
            icon: true,
            ..Host::default()
        };
        assert_eq!(
            drawn(icon, cx).0.size.width,
            plain + px(GLYPH) + px(7.),
            "the icon and its gap"
        );
        let compact = Host {
            compact: true,
            ..Host::default()
        };
        assert!(drawn(compact, cx).0.size.width < plain);
    }

    #[gpui::test]
    fn media_buttons_close_without_losing_their_target(cx: &mut gpui::TestAppContext) {
        struct Art {
            closed: f32,
            clicks: usize,
        }
        impl gpui::Render for Art {
            fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
                div().flex().child(
                    Button::new("action", "Play", Role::MediaPrimary)
                        .icon("play")
                        .collapse(self.closed)
                        .on_click(cx.listener(|view, _, _, _| view.clicks += 1)),
                )
            }
        }
        let (view, cx) = cx.add_window_view(|_, _| Art {
            closed: 0.,
            clicks: 0,
        });
        let mut widths = Vec::new();
        let mut centres = Vec::new();
        for tick in (0..=20).chain((0..20).rev()) {
            view.update(cx, |view, cx| {
                view.closed = tick as f32 / 20.;
                cx.notify();
            });
            cx.refresh().unwrap();
            let bounds = cx.debug_bounds("action").unwrap();
            let width = f32::from(bounds.size.width);
            widths.push(width);
            assert_eq!(bounds.size.height, px(36.));
            let glyph = cx.debug_bounds("action-icon").unwrap();
            centres.push(glyph.center().x);
            if tick == 20 {
                assert!((glyph.center().x - bounds.center().x).abs() <= px(1.));
            }
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        }
        assert_eq!(widths[20], 36.);
        assert!(centres[..=20].windows(2).all(|pair| pair[0] >= pair[1]));
        assert!(centres.iter().eq(centres.iter().rev()));
        assert!(
            widths[..=20].windows(2).all(|pair| pair[0] >= pair[1]),
            "{widths:?}"
        );
        assert!(widths.iter().eq(widths.iter().rev()));
        assert_eq!(view.read_with(cx, |view, _| view.clicks), 41);
    }

    #[test]
    fn the_arc_shows_on_a_solid_button_and_keeps_its_own_colour_on_the_others() {
        assert_eq!(look(Role::Primary).arc, look(Role::Primary).words);
        for role in [Role::Secondary, Role::Quiet, Role::Destructive] {
            assert_eq!(look(role).arc, theme::working());
        }
    }

    struct Icons {
        lit: bool,
        enabled: bool,
        clicks: usize,
    }

    impl gpui::Render for Icons {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let click = cx.listener(|icons: &mut Self, _, _, _| icons.clicks += 1);
            div()
                .flex()
                .child(icon_button("plain", "dots", "More"))
                .child(
                    icon_button("close", "close", "Close")
                        .size(IconSize::Md)
                        .lit(self.lit)
                        .disabled(!self.enabled)
                        .on_click(click),
                )
        }
    }

    #[test]
    fn an_icon_button_is_lit_on_its_tint_and_fades_where_it_cannot_be_used() {
        // The icons are drawn, so their colours are the scene's.
        let mut app = gpui::TestApp::with_text_system_and_assets(
            std::sync::Arc::new(gpui::NoopTextSystem::new()),
            std::sync::Arc::new(crate::icons::Icons),
        );
        for (lit, enabled) in [(false, true), (true, true), (false, false), (true, false)] {
            let mut window = app.open_window(|_, _| Icons {
                lit,
                enabled,
                clicks: 0,
            });
            let drawn = |window: &mut gpui::TestAppWindow<Icons>| {
                window.draw();
                window.update(|_, window, _| {
                    let scene = window.rendered_scene();
                    let icons: Vec<_> = scene.monochrome_sprites.iter().map(|s| s.color).collect();
                    let grounds: Vec<_> = scene
                        .quads
                        .iter()
                        .filter_map(|quad| quad.background.as_solid())
                        .collect();
                    (icons, grounds)
                })
            };
            let faded = |color: Rgba| {
                gpui::Hsla::from(color).opacity(if enabled { 1. } else { theme::DISABLED })
            };
            let rest = if lit { theme::acc() } else { theme::dim() };
            // The pointer starts in the window's corner, on the other button.
            window.simulate_mouse_move(gpui::point(px(300.), px(300.)));
            let (shown, grounds) = drawn(&mut window);
            assert_eq!(shown, [theme::dim().into(), faded(rest)]);
            assert_eq!(grounds.contains(&faded(theme::lit())), lit);

            // Under the pointer it alone turns to the ink, where it can be
            // used. It stands after the other, which is 28 points wide.
            let at = gpui::point(px(28. + 16.), px(16.));
            window.simulate_mouse_move(at);
            let (hovered, _) = drawn(&mut window);
            let expected = if enabled {
                theme::ink().into()
            } else {
                faded(rest)
            };
            assert_eq!(hovered, [theme::dim().into(), expected]);

            window.simulate_click(at, gpui::MouseButton::Left);
            assert_eq!(window.read(|icons, _| icons.clicks), usize::from(enabled));
        }
    }

    #[gpui::test]
    fn an_icon_button_is_28_points_square_unless_said(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| Icons {
            lit: false,
            enabled: true,
            clicks: 0,
        });
        assert!(cx.refresh().is_ok());
        let mut sized = |name| cx.debug_bounds(name).map(|bounds| bounds.size);
        assert_eq!(sized("plain"), Some(gpui::size(px(28.), px(28.))));
        assert_eq!(sized("close"), Some(gpui::size(px(32.), px(32.))));
    }

    struct IconVariantsHost {
        lit: bool,
        disabled: bool,
        busy: bool,
        expanded: bool,
        clicks: usize,
    }

    impl gpui::Render for IconVariantsHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let click = cx.listener(|host: &mut Self, _, _, _| host.clicks += 1);
            div()
                .flex()
                .gap(px(8.))
                .child(
                    icon_button("toggle-btn", "shuffle", "Shuffle")
                        .variant(IconVariant::Toggle)
                        .lit(self.lit)
                        .disabled(self.disabled)
                        .busy(self.busy)
                        .shortcut("S")
                        .on_click(click),
                )
                .child(
                    icon_button("disclosure-btn", "speaker", "Playback output")
                        .size(IconSize::Md)
                        .expanded(self.expanded)
                        .lit(self.expanded),
                )
                .child(
                    icon_button("solid-btn", "play", "Play")
                        .variant(IconVariant::Solid)
                        .shape(IconShape::Circle)
                        .size(IconSize::Lg),
                )
        }
    }

    #[gpui::test]
    fn icon_button_disabled_and_busy_block_clicks_and_focus(cx: &mut gpui::TestAppContext) {
        for (disabled, busy) in [(true, false), (false, true), (true, true)] {
            let (host, cx) = cx.add_window_view(|_, _| IconVariantsHost {
                lit: false,
                disabled,
                busy,
                expanded: false,
                clicks: 0,
            });
            assert!(cx.refresh().is_ok());
            let bounds = cx
                .debug_bounds("toggle-btn")
                .unwrap_or_else(|| unreachable!("toggle-btn"));
            assert_eq!(cx.debug_bounds("toggle-btn-arc").is_some(), busy);
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            assert_eq!(host.read_with(cx, |h, _| h.clicks), 0);
            // Disabled/busy toggle is excluded from the tab ring, so cycling focus visits
            // only the two enabled buttons (disclosure + solid) and wraps on the 3rd step.
            let step = |cx: &mut gpui::VisualTestContext| {
                cx.update(|window, cx| window.focus_next(cx));
                assert!(cx.refresh().is_ok());
                cx.update(|window, cx| window.focused(cx))
            };
            let first = step(cx);
            let second = step(cx);
            let third = step(cx);
            assert!(first.is_some());
            assert_ne!(first, second, "both enabled buttons must be focusable");
            assert_eq!(
                third, first,
                "disabled/busy button must not be a third tab stop"
            );
        }
    }

    #[test]
    fn icon_button_exposes_a11y_label_pressed_and_expanded() {
        use gpui::Element as _;

        let shuffle_on = icon_button("shuffle", "shuffle", "Shuffle")
            .variant(IconVariant::Toggle)
            .lit(true)
            .shortcut("S")
            .into_div();
        let mut node = Default::default();
        shuffle_on.write_a11y_info(&mut node);
        assert_eq!(shuffle_on.a11y_role(), Some(A11yRole::Button));
        assert_eq!(node.label(), Some("Shuffle"));
        assert_eq!(node.toggled(), Some(gpui::Toggled::True));

        let shuffle_off = icon_button("shuffle", "shuffle", "Shuffle")
            .variant(IconVariant::Toggle)
            .lit(false)
            .into_div();
        let mut node = Default::default();
        shuffle_off.write_a11y_info(&mut node);
        assert_eq!(node.toggled(), Some(gpui::Toggled::False));

        let output = icon_button("speaker-icon", "speaker", "Playback output")
            .expanded(true)
            .into_div();
        let mut node = Default::default();
        output.write_a11y_info(&mut node);
        assert_eq!(output.a11y_role(), Some(A11yRole::Button));
        assert_eq!(node.label(), Some("Playback output"));
        assert_eq!(node.is_expanded(), Some(true));
    }

    #[gpui::test]
    fn icon_button_shows_tooltip_after_delay_and_suppresses_when_expanded(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::VisualContext as _;

        let (host, cx) = cx.add_window_view(|_, _| IconVariantsHost {
            lit: false,
            disabled: false,
            busy: false,
            expanded: false,
            clicks: 0,
        });
        cx.simulate_window_resize(cx.window_handle(), gpui::size(px(600.), px(400.)));
        assert!(cx.refresh().is_ok());

        let toggle = cx
            .debug_bounds("toggle-btn")
            .unwrap_or_else(|| unreachable!("toggle-btn"));
        cx.simulate_mouse_move(toggle.center(), None, gpui::Modifiers::none());
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("icon-tooltip").is_none(),
            "tooltip must wait for native hover delay before appearing"
        );

        cx.background_executor.advance_clock(TOOLTIP_DELAY);
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("icon-tooltip").is_some(),
            "tooltip must appear after hover delay"
        );

        // Moving away hides the tooltip.
        cx.simulate_mouse_move(
            gpui::point(px(500.), px(300.)),
            None,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("icon-tooltip").is_none(),
            "tooltip must disappear when pointer leaves"
        );

        // An expanded disclosure button suppresses its hover tooltip so it does not compete with
        // its open popover.
        host.update(cx, |h, cx| {
            h.expanded = true;
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        let disclosure = cx
            .debug_bounds("disclosure-btn")
            .unwrap_or_else(|| unreachable!("disclosure-btn"));
        cx.simulate_mouse_move(disclosure.center(), None, gpui::Modifiers::none());
        cx.background_executor.advance_clock(TOOLTIP_DELAY);
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("icon-tooltip").is_none(),
            "expanded disclosure button must suppress its tooltip"
        );
    }

    #[gpui::test]
    fn icon_tooltip_wraps_long_labels_within_max_width(cx: &mut gpui::TestAppContext) {
        use gpui::VisualContext as _;

        struct LongTooltipHost;

        impl gpui::Render for LongTooltipHost {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div()
                    .flex()
                    .gap(px(8.))
                    .child(icon_button("short-btn", "play", "Play").shortcut("Space"))
                    .child(
                        icon_button(
                            "long-btn",
                            "close",
                            "Remove Album artist contains The Very Long Band Name With Many Words",
                        )
                        .shortcut("⌘K"),
                    )
            }
        }

        let (_, cx) = cx.add_window_view(|_, _| LongTooltipHost);
        cx.simulate_window_resize(cx.window_handle(), gpui::size(px(600.), px(400.)));
        assert!(cx.refresh().is_ok());

        let short = cx
            .debug_bounds("short-btn")
            .unwrap_or_else(|| unreachable!("short-btn"));
        cx.simulate_mouse_move(short.center(), None, gpui::Modifiers::none());
        cx.background_executor.advance_clock(TOOLTIP_DELAY);
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        let short_tip = cx
            .debug_bounds("icon-tooltip")
            .unwrap_or_else(|| unreachable!("short tooltip"));
        assert!(
            f32::from(short_tip.size.height) <= 28.,
            "short label should remain single-line, got {:?}",
            short_tip.size
        );

        let long = cx
            .debug_bounds("long-btn")
            .unwrap_or_else(|| unreachable!("long-btn"));
        cx.simulate_mouse_move(long.center(), None, gpui::Modifiers::none());
        cx.background_executor.advance_clock(TOOLTIP_DELAY);
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        let long_tip = cx
            .debug_bounds("icon-tooltip")
            .unwrap_or_else(|| unreachable!("long tooltip"));
        assert!(
            f32::from(long_tip.size.width) <= 261.,
            "long tooltip must stay within 260 pt max width, got {:?}",
            long_tip.size
        );
        assert!(
            f32::from(long_tip.size.height) > 32.,
            "long tooltip must wrap onto multiple lines, got {:?}",
            long_tip.size
        );
    }

    #[gpui::test]
    fn tooltip_above_anchors_consistently_clear_of_button_and_clamps_to_edge(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::VisualContext as _;

        struct BarTooltipHost;

        impl gpui::Render for BarTooltipHost {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .flex()
                    .items_end()
                    .justify_between()
                    .px(px(12.))
                    .pb(px(16.))
                    .child(div().w(px(200.)))
                    .child(
                        icon_button("bar-play", "pause", "Pause")
                            .variant(IconVariant::Solid)
                            .square(34.)
                            .shape(IconShape::Circle)
                            .tooltip_above()
                            .shortcut("Space"),
                    )
                    .child(
                        icon_button("bar-edge", "leanBack", "Lean back")
                            .size(IconSize::Md)
                            .tooltip_above()
                            .shortcut("⇧⌘F"),
                    )
            }
        }

        let (_, cx) = cx.add_window_view(|_, _| BarTooltipHost);
        cx.simulate_window_resize(cx.window_handle(), gpui::size(px(600.), px(200.)));
        assert!(cx.refresh().is_ok());

        let play = cx
            .debug_bounds("bar-play")
            .unwrap_or_else(|| unreachable!("bar-play"));

        // Approach from lower-left of the Pause button.
        let lower_left = gpui::point(play.left() + px(3.), play.bottom() - px(3.));
        cx.simulate_mouse_move(lower_left, None, gpui::Modifiers::none());
        cx.background_executor.advance_clock(TOOLTIP_DELAY);
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        let tip_from_ll = cx
            .debug_bounds("icon-tooltip")
            .unwrap_or_else(|| unreachable!("tooltip from lower-left"));
        assert!(
            f32::from(tip_from_ll.bottom()) <= f32::from(play.top()) - (TOOLTIP_ABOVE_GAP - 1.),
            "tooltip must sit clearly above Pause: tip={tip_from_ll:?} play={play:?}"
        );
        assert!(
            (f32::from(tip_from_ll.center().x) - f32::from(play.center().x)).abs() <= 1.5,
            "tooltip must center over Pause: tip={tip_from_ll:?} play={play:?}"
        );

        // Leave, wait for cooldown, then approach from upper-right: exact same placement.
        cx.simulate_mouse_move(gpui::point(px(20.), px(20.)), None, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        cx.background_executor
            .advance_clock(TOOLTIP_WARM_WINDOW + Duration::from_millis(50));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());

        let upper_right = gpui::point(play.right() - px(3.), play.top() + px(3.));
        cx.simulate_mouse_move(upper_right, None, gpui::Modifiers::none());
        cx.background_executor.advance_clock(TOOLTIP_DELAY);
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        let tip_from_ur = cx
            .debug_bounds("icon-tooltip")
            .unwrap_or_else(|| unreachable!("tooltip from upper-right"));
        assert_eq!(
            tip_from_ll, tip_from_ur,
            "placement must not shift with pointer entry corner"
        );

        // Right-edge button clamps inside EDGE_MARGIN without flipping below the bar.
        let edge = cx
            .debug_bounds("bar-edge")
            .unwrap_or_else(|| unreachable!("bar-edge"));
        cx.simulate_mouse_move(edge.center(), None, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        let edge_tip = cx
            .debug_bounds("icon-tooltip")
            .unwrap_or_else(|| unreachable!("edge tooltip"));
        assert!(
            f32::from(edge_tip.bottom()) <= f32::from(edge.top()) - (TOOLTIP_ABOVE_GAP - 1.),
            "edge tooltip must stay above bar: tip={edge_tip:?} edge={edge:?}"
        );
        assert!(
            f32::from(edge_tip.right()) <= 600. - crate::EDGE_MARGIN + 1.,
            "edge tooltip must clamp within EDGE_MARGIN: tip={edge_tip:?}"
        );
    }

    #[gpui::test]
    fn warm_tooltip_shows_immediately_on_adjacent_button_then_cools_down(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::VisualContext as _;

        struct RowHost;

        impl gpui::Render for RowHost {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .flex()
                    .items_end()
                    .gap(px(8.))
                    .p(px(20.))
                    .child(icon_button("row-prev", "previous", "Previous track").tooltip_above())
                    .child(icon_button("row-play", "play", "Play").tooltip_above())
                    .child(icon_button("row-next", "next", "Next track").tooltip_above())
            }
        }

        let (_, cx) = cx.add_window_view(|_, _| RowHost);
        cx.simulate_window_resize(cx.window_handle(), gpui::size(px(500.), px(200.)));
        assert!(cx.refresh().is_ok());

        let prev = cx
            .debug_bounds("row-prev")
            .unwrap_or_else(|| unreachable!("row-prev"));
        let play = cx
            .debug_bounds("row-play")
            .unwrap_or_else(|| unreachable!("row-play"));
        let next = cx
            .debug_bounds("row-next")
            .unwrap_or_else(|| unreachable!("row-next"));

        // First hover must wait the full TOOLTIP_DELAY.
        cx.simulate_mouse_move(prev.center(), None, gpui::Modifiers::none());
        cx.background_executor
            .advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("icon-tooltip").is_none(),
            "first hover must still respect 700 ms delay"
        );
        cx.background_executor
            .advance_clock(TOOLTIP_DELAY - Duration::from_millis(200));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("icon-tooltip").is_some());

        // Sweeping straight to the adjacent button shows its tooltip immediately.
        cx.simulate_mouse_move(play.center(), None, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        let warm_tip = cx
            .debug_bounds("icon-tooltip")
            .unwrap_or_else(|| unreachable!("adjacent tooltip must appear right away"));
        assert!(
            (f32::from(warm_tip.center().x) - f32::from(play.center().x)).abs() <= 2.,
            "warm tooltip must belong to Play: tip={warm_tip:?} play={play:?}"
        );

        // Moving away for longer than TOOLTIP_WARM_WINDOW resets back to TOOLTIP_DELAY.
        cx.simulate_mouse_move(
            gpui::point(px(450.), px(20.)),
            None,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("icon-tooltip").is_none());

        cx.background_executor
            .advance_clock(TOOLTIP_WARM_WINDOW + Duration::from_millis(50));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());

        cx.simulate_mouse_move(next.center(), None, gpui::Modifiers::none());
        cx.background_executor
            .advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("icon-tooltip").is_none(),
            "after cooldown, hovering another button must wait TOOLTIP_DELAY again"
        );
        cx.background_executor
            .advance_clock(TOOLTIP_DELAY - Duration::from_millis(100));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        // Clicking a button cools the warm window so nudging the pointer after clicking
        // does not flash the tooltip right back before TOOLTIP_DELAY.
        cx.simulate_click(next.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("icon-tooltip").is_none(),
            "clicking must dismiss the tooltip immediately"
        );
        cx.simulate_mouse_move(
            gpui::point(next.center().x + px(1.), next.center().y),
            None,
            gpui::Modifiers::none(),
        );
        cx.background_executor
            .advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("icon-tooltip").is_none(),
            "clicking must reset warm delay so pointer nudge does not flash tooltip back"
        );
    }

    #[gpui::test]
    fn warm_tooltip_clears_on_click_and_after_away_period_when_window_is_idle(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::VisualContext as _;

        struct IdleBarHost;

        impl gpui::Render for IdleBarHost {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .flex()
                    .items_end()
                    .gap(px(8.))
                    .p(px(20.))
                    .child(icon_button("idle-prev", "previous", "Previous track").tooltip_above())
                    .child(icon_button("idle-play", "play", "Play").tooltip_above())
                    .child(icon_button("idle-next", "next", "Next track").tooltip_above())
            }
        }

        let (_, cx) = cx.add_window_view(|_, _| IdleBarHost);
        cx.simulate_window_resize(cx.window_handle(), gpui::size(px(500.), px(200.)));
        assert!(cx.refresh().is_ok());

        let prev = cx
            .debug_bounds("idle-prev")
            .unwrap_or_else(|| unreachable!("idle-prev"));
        let play = cx
            .debug_bounds("idle-play")
            .unwrap_or_else(|| unreachable!("idle-play"));
        let next = cx
            .debug_bounds("idle-next")
            .unwrap_or_else(|| unreachable!("idle-next"));

        let dispatch = |cx: &mut gpui::VisualTestContext, input: gpui::PlatformInput| {
            cx.update(|window, cx| {
                let _ = window.dispatch_event(input, cx);
            });
        };
        let move_to = |cx: &mut gpui::VisualTestContext, position: gpui::Point<Pixels>| {
            dispatch(
                cx,
                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers: gpui::Modifiers::none(),
                }),
            );
        };

        // 1. Warm up tooltips by hovering Play for 700 ms.
        move_to(cx, play.center());
        cx.background_executor.advance_clock(TOOLTIP_DELAY);
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("icon-tooltip").is_some());

        // 2. Click Play and nudge 4 pt before any redraw re-renders the button
        //    (matching paused/idle macOS where no animation frame runs between click and nudge).
        cx.update(|window, cx| {
            let _ = window.dispatch_event(
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    button: gpui::MouseButton::Left,
                    position: play.center(),
                    modifiers: gpui::Modifiers::none(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            let _ = window.dispatch_event(
                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    button: gpui::MouseButton::Left,
                    position: play.center(),
                    modifiers: gpui::Modifiers::none(),
                    click_count: 1,
                }),
                cx,
            );
            let _ = window.dispatch_event(
                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                    position: gpui::point(play.center().x + px(4.), play.center().y),
                    pressed_button: None,
                    modifiers: gpui::Modifiers::none(),
                }),
                cx,
            );
        });
        cx.background_executor
            .advance_clock(Duration::from_millis(30));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("icon-tooltip").is_none(),
            "nudging pointer 30 ms after clicking Play must not flash tooltip back while idle"
        );

        // 3. Re-warm by staying on Play for the rest of TOOLTIP_DELAY, then move away and
        //    wait 2.7 s with ZERO redraws (simulating paused/stopped playback).
        cx.background_executor
            .advance_clock(TOOLTIP_DELAY - Duration::from_millis(30));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("icon-tooltip").is_some());

        move_to(cx, gpui::point(px(450.), px(20.)));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("icon-tooltip").is_none());

        // Advance 2.7 s WITHOUT calling cx.refresh() — window is completely idle.
        cx.background_executor
            .advance_clock(Duration::from_millis(2700));
        move_to(cx, prev.center());
        cx.background_executor
            .advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("icon-tooltip").is_none(),
            "after 2.7 s away with no redraws, hovering Previous must wait full TOOLTIP_DELAY"
        );

        // Full 700 ms shows Previous, and sweeping immediately to Next shows Next right away.
        cx.background_executor
            .advance_clock(TOOLTIP_DELAY - Duration::from_millis(200));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("icon-tooltip").is_some());

        move_to(cx, next.center());
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        let next_tip = cx
            .debug_bounds("icon-tooltip")
            .unwrap_or_else(|| unreachable!("warm sweep from Previous to Next must show at once"));
        assert!(
            (f32::from(next_tip.center().x) - f32::from(next.center().x)).abs() <= 2.,
            "warm tooltip must anchor over Next: tip={next_tip:?} next={next:?}"
        );
    }

    #[gpui::test]
    fn icon_button_tooltip_override_preserves_accessible_label(cx: &mut gpui::TestAppContext) {
        use gpui::{Context, Render, VisualContext as _, size};

        struct TipHost;
        impl Render for TipHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().p(px(20.)).child(
                    icon_button("chip-remove", "close", "Remove Artist: Amber Quartet")
                        .tooltip("Remove filter"),
                )
            }
        }

        // Verify the accessible name stays specific when `.tooltip(...)` overrides the hover text.
        let div_el = icon_button("chip-remove", "close", "Remove Artist: Amber Quartet")
            .tooltip("Remove filter")
            .into_div();
        let mut node = Default::default();
        div_el.write_a11y_info(&mut node);
        assert_eq!(div_el.a11y_role(), Some(A11yRole::Button));
        assert_eq!(node.label(), Some("Remove Artist: Amber Quartet"));

        // Hovering shows the shorter tooltip text rather than the long accessible name.
        let (_host, cx) = cx.add_window_view(|_, _| TipHost);
        cx.simulate_window_resize(cx.window_handle(), size(px(360.), px(160.)));
        assert!(cx.refresh().is_ok());

        let btn = cx
            .debug_bounds("chip-remove")
            .unwrap_or_else(|| unreachable!("chip-remove"));
        cx.update(|window, cx| {
            let _ = window.dispatch_event(
                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                    position: btn.center(),
                    pressed_button: None,
                    modifiers: gpui::Modifiers::none(),
                }),
                cx,
            );
        });
        cx.background_executor.advance_clock(TOOLTIP_DELAY);
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        let short_tip = cx
            .debug_bounds("icon-tooltip")
            .unwrap_or_else(|| unreachable!("icon-tooltip shown"));
        assert!(
            f32::from(short_tip.size.width) < 120.,
            "short tooltip override 'Remove filter' must render compactly (got {short_tip:?})"
        );
    }

    #[gpui::test]
    fn joined_buttons_paint_disjoint_single_shapes_across_states(cx: &mut gpui::TestAppContext) {
        struct JoinedHost {
            focus: gpui::FocusHandle,
            collapse: f32,
            joined: f32,
            menu_open: bool,
            disabled: bool,
            opacity: f32,
        }

        impl JoinedHost {
            fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                Self {
                    focus,
                    collapse: 0.,
                    joined: 1.,
                    menu_open: false,
                    disabled: false,
                    opacity: 1.,
                }
            }
        }

        impl gpui::Render for JoinedHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let options = Button::new("join-options", "Playback options", Role::MediaOptions)
                    .icon("chevron")
                    .menu_open(self.menu_open)
                    .disabled(self.disabled);
                div()
                    .track_focus(&self.focus)
                    .size_full()
                    .flex()
                    .items_start()
                    .p(px(20.))
                    .opacity(self.opacity)
                    .on_key_down(|event, window, cx| {
                        crate::handle_tab_navigation(event, None, window, cx);
                    })
                    .child(
                        div()
                            .debug_selector(|| "joined-pair".into())
                            .flex()
                            .items_center()
                            .child(
                                Button::new("join-play", "Play", Role::MediaPrimary)
                                    .icon("play")
                                    .collapse(self.collapse)
                                    .joined(self.joined)
                                    .disabled(self.disabled),
                            )
                            .child(if self.joined < 1. {
                                div().opacity(self.joined).child(options).into_any_element()
                            } else {
                                options.into_any_element()
                            }),
                    )
            }
        }

        let (host, cx) = cx.add_window_view(JoinedHost::new);

        let assert_clean_join = |label: &str,
                                 scale: f32,
                                 joined: f32,
                                 expected_alpha: (f32, f32),
                                 expect_focus: Option<&'static str>,
                                 cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            });
            let pair = cx
                .debug_bounds("joined-pair")
                .unwrap_or_else(|| unreachable!("{label} @{scale}x: joined-pair missing"));
            let play = cx
                .debug_bounds("join-play")
                .unwrap_or_else(|| unreachable!("{label} @{scale}x: join-play missing"));
            let options = cx
                .debug_bounds("join-options")
                .unwrap_or_else(|| unreachable!("{label} @{scale}x: join-options missing"));

            // Halves meet cleanly with no gap, overlap, or vertical misalignment,
            // and together cover the joined container exactly.
            assert_eq!(play.left(), pair.left(), "{label} @{scale}x: play left");
            assert_eq!(play.right(), options.left(), "{label} @{scale}x: seam");
            assert_eq!(
                options.right(),
                pair.right(),
                "{label} @{scale}x: options right"
            );
            assert_eq!(play.top(), pair.top(), "{label} @{scale}x: play top");
            assert_eq!(options.top(), pair.top(), "{label} @{scale}x: options top");
            assert_eq!(
                play.bottom(),
                pair.bottom(),
                "{label} @{scale}x: play bottom"
            );
            assert_eq!(
                options.bottom(),
                pair.bottom(),
                "{label} @{scale}x: options bottom"
            );
            assert_eq!(
                play.size.height,
                px(theme::control::REGULAR),
                "{label} @{scale}x: height"
            );

            cx.update(|window, _| {
                let scene = window.rendered_scene();
                let pair_s = pair.scale(scale);
                let play_s = play.scale(scale);
                let options_s = options.scale(scale);
                let radius = (theme::control::REGULAR / 2.) * scale;
                let right_r = (theme::control::REGULAR / 2.) * (1. - joined) * scale;

                // Collect every filled quad inside the joined pair's bounds. GPUI splits
                // asymmetric-radius quads into disjoint content-masked slices with the
                // parent element's bounds, so check actual painted regions (bounds ∩ mask).
                let fills: Vec<_> = scene
                    .quads
                    .iter()
                    .filter(|q| {
                        !q.background.is_transparent() && !q.bounds.intersect(&pair_s).is_empty()
                    })
                    .collect();
                assert!(
                    !fills.is_empty(),
                    "{label} @{scale}x: no filled quads inside joined-pair"
                );
                for (i, a) in fills.iter().enumerate() {
                    let pa = a.bounds.intersect(&a.content_mask.bounds);
                    for b in fills.iter().skip(i + 1) {
                        let pb = b.bounds.intersect(&b.content_mask.bounds);
                        let overlap = pa.intersect(&pb);
                        assert!(
                            overlap.is_empty(),
                            "{label} @{scale}x: overlapping fill pixels {overlap:?} between \
                             {pa:?} and {pb:?}",
                        );
                    }
                    assert!(
                        a.bounds == play_s || a.bounds == options_s,
                        "{label} @{scale}x: unexpected extra fill quad {:?} (play={play_s:?}, \
                         options={options_s:?})",
                        a.bounds,
                    );
                }
                let corner_quad = |bounds: gpui::Bounds<gpui::ScaledPixels>,
                                   pt: gpui::Point<gpui::ScaledPixels>,
                                   which: &str| {
                    fills
                        .iter()
                        .copied()
                        .find(|q| {
                            q.bounds == bounds
                                && q.bounds.intersect(&q.content_mask.bounds).contains(&pt)
                        })
                        .unwrap_or_else(|| {
                            unreachable!("{label} @{scale}x: {which} fill slice missing")
                        })
                };
                let eps = gpui::ScaledPixels(1.);
                let play_tl = corner_quad(
                    play_s,
                    point(play_s.left() + eps, play_s.top() + eps),
                    "play-tl",
                );
                let play_bl = corner_quad(
                    play_s,
                    point(play_s.left() + eps, play_s.bottom() - eps),
                    "play-bl",
                );
                let play_tr = corner_quad(
                    play_s,
                    point(play_s.right() - eps, play_s.top() + eps),
                    "play-tr",
                );
                let play_br = corner_quad(
                    play_s,
                    point(play_s.right() - eps, play_s.bottom() - eps),
                    "play-br",
                );
                let opt_tl = corner_quad(
                    options_s,
                    point(options_s.left() + eps, options_s.top() + eps),
                    "opt-tl",
                );
                let opt_bl = corner_quad(
                    options_s,
                    point(options_s.left() + eps, options_s.bottom() - eps),
                    "opt-bl",
                );
                let opt_tr = corner_quad(
                    options_s,
                    point(options_s.right() - eps, options_s.top() + eps),
                    "opt-tr",
                );
                let opt_br = corner_quad(
                    options_s,
                    point(options_s.right() - eps, options_s.bottom() - eps),
                    "opt-br",
                );

                assert!((play_tl.corner_radii.top_left.0 - radius).abs() < 0.5);
                assert!((play_bl.corner_radii.bottom_left.0 - radius).abs() < 0.5);
                assert!(
                    (play_tr.corner_radii.top_right.0 - right_r).abs() < 0.5,
                    "{label} @{scale}x: play top_right {:?} != {right_r}",
                    play_tr.corner_radii.top_right
                );
                assert!(
                    (play_br.corner_radii.bottom_right.0 - right_r).abs() < 0.5,
                    "{label} @{scale}x: play bottom_right {:?} != {right_r}",
                    play_br.corner_radii.bottom_right
                );
                assert_eq!(opt_tl.corner_radii.top_left.0, 0.);
                assert_eq!(opt_bl.corner_radii.bottom_left.0, 0.);
                assert!((opt_tr.corner_radii.top_right.0 - radius).abs() < 0.5);
                assert!((opt_br.corner_radii.bottom_right.0 - radius).abs() < 0.5);

                // Verify the painted fill opacity of each half matches the active state
                // (so hover, press, menu-open, disabled, and fade legs cannot pass vacuously
                // and never spill into the neighbouring half).
                let play_alpha = play_tl
                    .background
                    .as_solid()
                    .unwrap_or_else(|| unreachable!("{label} @{scale}x: play solid bg"))
                    .a;
                let opt_alpha = opt_tl
                    .background
                    .as_solid()
                    .unwrap_or_else(|| unreachable!("{label} @{scale}x: options solid bg"))
                    .a;
                assert!(
                    (play_alpha - expected_alpha.0).abs() < 0.02,
                    "{label} @{scale}x: play alpha {play_alpha:.3} != {:.3}",
                    expected_alpha.0,
                );
                assert!(
                    (opt_alpha - expected_alpha.1).abs() < 0.02,
                    "{label} @{scale}x: options alpha {opt_alpha:.3} != {:.3}",
                    expected_alpha.1,
                );

                // GPUI snaps a 1 pt border with `round_half_toward_zero(scale).max(1.)`,
                // i.e. `(scale - 0.5).ceil().max(1.)` device pixels.
                let divider_dp = (scale - 0.5).ceil().max(1.);
                let has_divider = scene.quads.iter().any(|q| {
                    q.bounds == options_s
                        && !q.border_color.is_transparent()
                        && (q.border_widths.left.0 - divider_dp).abs() < 0.5
                });
                assert!(
                    has_divider,
                    "{label} @{scale}x: options 1 pt left divider ({divider_dp} dp) missing"
                );

                if let Some(target) = expect_focus {
                    let expected_bounds = if target == "join-play" {
                        play_s
                    } else {
                        options_s
                    };
                    let ring = scene
                        .shadows
                        .iter()
                        .find(|s| s.bounds == expected_bounds)
                        .unwrap_or_else(|| {
                            unreachable!("{label} @{scale}x: focus ring missing on {target}")
                        });
                    assert!(
                        ring.inset.as_bool(),
                        "{label} @{scale}x: {target} focus ring must be inset"
                    );
                    assert!(
                        !ring.color.is_transparent(),
                        "{label} @{scale}x: {target} focus ring must be visible"
                    );
                    let expected_spread = 2. * scale;
                    for (side, spread) in [
                        ("left", ring.shape_bounds.left().0 - ring.bounds.left().0),
                        ("right", ring.bounds.right().0 - ring.shape_bounds.right().0),
                        ("top", ring.shape_bounds.top().0 - ring.bounds.top().0),
                        (
                            "bottom",
                            ring.bounds.bottom().0 - ring.shape_bounds.bottom().0,
                        ),
                    ] {
                        assert!(
                            (spread - expected_spread).abs() <= 1.,
                            "{label} @{scale}x: {target} focus ring {side} spread \
                             {spread:.2} != ~{expected_spread:.2}",
                        );
                    }
                    if target == "join-play" {
                        assert!(
                            (ring.corner_radii.top_right.0 - right_r).abs() < 0.5,
                            "{label} @{scale}x: play focus ring top_right {:?} != {right_r}",
                            ring.corner_radii.top_right
                        );
                    } else {
                        assert_eq!(ring.corner_radii.top_left.0, 0.);
                        assert_eq!(ring.corner_radii.bottom_left.0, 0.);
                    }
                }
            });
        };

        let hover_alpha = theme::hovered_solid(gpui::StyleRefinement::default())
            .opacity
            .unwrap_or_else(|| unreachable!("hovered_solid sets opacity"));

        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            cx.simulate_scale_factor_change(scale);
            host.update(cx, |h, cx| {
                h.collapse = 0.;
                h.joined = 1.;
                h.menu_open = false;
                h.disabled = false;
                h.opacity = 1.;
                cx.notify();
            });
            cx.update(|window, cx| {
                let focus = host.read(cx).focus.clone();
                window.focus(&focus, cx);
            });
            // Clear pointer away from the pair for rest.
            cx.simulate_mouse_move(point(px(2.), px(2.)), None, gpui::Modifiers::none());
            assert_clean_join("rest", scale, 1., (1., 1.), None, cx);

            let play_center = cx
                .debug_bounds("join-play")
                .unwrap_or_else(|| unreachable!("join-play"))
                .center();
            let options_center = cx
                .debug_bounds("join-options")
                .unwrap_or_else(|| unreachable!("join-options"))
                .center();

            // Hover & press Play.
            cx.simulate_mouse_move(play_center, None, gpui::Modifiers::none());
            assert_clean_join("hover-play", scale, 1., (hover_alpha, 1.), None, cx);
            cx.simulate_mouse_down(
                play_center,
                gpui::MouseButton::Left,
                gpui::Modifiers::none(),
            );
            assert_clean_join("press-play", scale, 1., (theme::PRESSED, 1.), None, cx);
            cx.simulate_mouse_up(
                play_center,
                gpui::MouseButton::Left,
                gpui::Modifiers::none(),
            );

            // Hover & press Options.
            cx.simulate_mouse_move(options_center, None, gpui::Modifiers::none());
            assert_clean_join("hover-options", scale, 1., (1., hover_alpha), None, cx);
            cx.simulate_mouse_down(
                options_center,
                gpui::MouseButton::Left,
                gpui::Modifiers::none(),
            );
            assert_clean_join("press-options", scale, 1., (1., theme::PRESSED), None, cx);
            cx.simulate_mouse_up(
                options_center,
                gpui::MouseButton::Left,
                gpui::Modifiers::none(),
            );
            cx.simulate_mouse_move(point(px(2.), px(2.)), None, gpui::Modifiers::none());

            // Keyboard focus on Play and Options.
            cx.simulate_keystrokes("tab");
            assert_clean_join("focus-play", scale, 1., (1., 1.), Some("join-play"), cx);
            cx.simulate_keystrokes("tab");
            assert_clean_join(
                "focus-options",
                scale,
                1.,
                (1., 1.),
                Some("join-options"),
                cx,
            );

            // Menu open.
            host.update(cx, |h, cx| {
                h.menu_open = true;
                cx.notify();
            });
            assert_clean_join("menu-open", scale, 1., (1., theme::PRESSED), None, cx);

            // Disabled.
            host.update(cx, |h, cx| {
                h.menu_open = false;
                h.disabled = true;
                cx.notify();
            });
            assert_clean_join(
                "disabled",
                scale,
                1.,
                (theme::DISABLED, theme::DISABLED),
                None,
                cx,
            );

            // Partial joined fraction (exercises the button's corner interpolation directly).
            host.update(cx, |h, cx| {
                h.disabled = false;
                h.collapse = 0.6;
                h.joined = 0.5;
                cx.notify();
            });
            assert_clean_join("mid-collapse", scale, 0.5, (1., 0.5), None, cx);

            // Mid-fade (translucent page container).
            host.update(cx, |h, cx| {
                h.collapse = 0.;
                h.joined = 1.;
                h.opacity = 0.5;
                cx.notify();
            });
            assert_clean_join("mid-fade", scale, 1., (0.5, 0.5), None, cx);
        }
    }
}
