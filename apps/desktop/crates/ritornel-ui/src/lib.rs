//! Reusable GPUI primitives for the Ritornel desktop client.
//!
//! Kept free of application RPC, storage, and domain plumbing so UI primitives
//! stay focused and independently testable.

pub mod a11y;
pub mod accent;
pub mod button;
pub mod controls;
pub mod elastic;
pub mod icons;
pub mod marks;
pub mod overlay;
pub mod rows;
pub mod scroll;
pub mod theme;
pub mod tracked;

pub use a11y::{
    InteractiveExt, Slider, SliderChange, autoscroll_on_focus, focus_ring, handle_tab_navigation,
    modal_allows, restore_focus_on_loss, reveal_delta, reveal_focus, set_modal, step_focus,
    step_index, tab_group, within_modal,
};
pub use overlay::{
    AnchorPlacement, DismissHandler, EDGE_MARGIN, OutsideDismiss, OverlayAnchor, OverlayHost,
    OverlayTier, capture_bounds, layer, popover,
};
pub use rows::rows_in_sight;
pub use scroll::{ScrollFrame, ScrollState, ScrollView, ScrollbarStyle};
