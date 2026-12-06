#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )
)]

//! Playback: the player, its queue and session in `server.db`, the listen
//! recorder, and the audio pipeline under them. See
//! docs/internals/playback.md.
//!
//! - [`Player`] owns the queue, the session and the open listen. It sits on
//!   a [`Renderer`], and never sees the decoder or the output. A server has
//!   one for its own output, and one for each network device it drives.
//! - [`AudioRenderer`] is the renderer that makes sound: Symphonia, rubato
//!   and cpal, with a ring between the decode thread and the output's
//!   callback. Its null output makes none.
//! - The store keeps the queue, the session and each listen until the hub
//!   has it; the outbox delivers it ([`deliver_listens_to`]).

pub(crate) mod arriving;
pub(crate) mod audio;
pub(crate) mod catalog;
pub(crate) mod listen;
mod move_store;
mod outbox;
mod platform;
pub(crate) mod player;
pub(crate) mod queue;
pub(crate) mod renderer;
pub(crate) mod store;
#[cfg(any(test, feature = "test-helpers"))]
#[path = "tests/helpers.rs"]
pub mod test_helpers;
#[cfg(test)]
mod testing;
#[cfg(test)]
pub(crate) mod tests;
mod timekeeping;

pub use arriving::Arriving;
#[cfg(any(test, feature = "test-support"))]
pub use audio::StepDriver;
pub use audio::{
    AudioDiagnostic, AudioRenderer, CallbackGlitches, LocalAudioBackend, Output, OutputOpener,
    Readied, VolumeCurve, ready,
};
pub use catalog::{
    Catalog, Copy, TrackDisplay, folder_tracks, ranked_copies, release_tracks, track_art,
};
use move_store::KeptMovement;
pub use move_store::{
    PendingMove, accepted_load, begin_move, expect_load, forget_move, move_receipt, pending_moves,
};
pub use outbox::{
    Delivered, DeliveryOutcome, Destination, Ingest, MAX_BACKOFF_MS, deliver_listens_to,
    forget_superseded_resumes,
};
pub use platform::current_platform;
pub use player::{
    AddTracks, CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, Direction, Done, Fetch, NowPlaying,
    Order, OutputFailing, Place, PlayTracks, Player, PlayerEvent, PlayerSetup, PlayerState,
    QueuePage, Request, Settings, Status, Summary,
};
pub use queue::Repeat;
pub use renderer::{
    CancelGuard, End, Event, FileFacts, Format, OpenCancel, OpenGate, OpenPoisoned, OpenScope,
    OutputFault, OutputRuntime, PendingAudioGlitches, Played, Progress, RenderError, Renderer,
    ReplayGain, TrackMeta, VolumeAsked,
};
/// Why a track was queued, which every listen of it records.
pub use ritornel_domain::history::ContextKind;
pub use ritornel_store::Id;
pub use ritornel_store::history_record::{
    CaptureHardwareKind, CapturePlayedVia, LISTEN_RECORD_VERSION, ListenRecord,
};
pub(crate) use ritornel_store::{
    Clock, Entropy, Error, Fingerprint, LibraryStore, ServerStore, new_id,
};
pub use store::{
    OutboxDepths, OutboxListen, OutboxSelection, OutboxStatus, QUARANTINED_AT_MS, clear_listener,
    close_crashed_listens, discard_outbox_listens, other_players, outbox_depths, outbox_listens,
    playback_listener, playback_queue_revision, reschedule_transient_deliveries,
    retry_outbox_listens, set_listener, undelivered_listens,
};
pub use timekeeping::{SystemTimekeeper, Timekeeper, clock_boot};
