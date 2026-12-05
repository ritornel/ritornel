//! Reusable GPUI primitives for the Ritornel desktop client.
//!
//! Kept free of application RPC, storage, and domain plumbing so UI primitives
//! stay focused and independently testable.

pub mod elastic;
pub mod scroll;

pub use scroll::{ScrollFrame, ScrollState, ScrollView, ScrollbarStyle};
