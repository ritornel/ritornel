//! Reusable GPUI primitives for the Ritornel desktop client.
//!
//! Kept free of application RPC, storage, and domain plumbing so UI primitives
//! stay focused and independently testable.

pub mod a11y;
pub mod elastic;
pub mod scroll;

pub use a11y::{
    InteractiveExt, Slider, focus_ring, handle_tab_navigation, is_activate_key, step_focus,
    step_index, toggled,
};
pub use scroll::{ScrollFrame, ScrollState, ScrollView, ScrollbarStyle};
