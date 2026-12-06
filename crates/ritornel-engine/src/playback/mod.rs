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
//!   has it; the outbox delivers it ([`deliver_listens`]).

pub(crate) mod arriving;
pub(crate) mod audio;
pub(crate) mod catalog;
pub(crate) mod listen;
mod move_store;
mod outbox;
pub(crate) mod player;
pub(crate) mod queue;
pub(crate) mod renderer;
pub(crate) mod store;
#[cfg(test)]
pub(crate) mod tests;

pub use arriving::Arriving;
#[cfg(any(test, feature = "test-support"))]
pub use audio::StepDriver;
pub use audio::{
    AudioDiagnostic, AudioRenderer, CallbackGlitches, LocalAudioBackend, Output, OutputOpener,
    Readied, VolumeCurve, ready,
};
pub use catalog::{Catalog, Copy, TrackDisplay};
use move_store::KeptMovement;
pub use move_store::PendingMove;
pub use outbox::{
    Delivered, Destination, Ingest, MAX_BACKOFF_MS, SendStamps, deliver_listens,
    deliver_listens_to, forget_superseded_resumes,
};
pub use player::{
    AddTracks, CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, Direction, Done, Fetch, NowPlaying,
    Order, OutputFailing, Place, PlayTracks, Player, PlayerEvent, PlayerSetup, PlayerState,
    QueuePage, Request, Settings, Status, Summary,
};
pub use queue::Repeat;
pub use renderer::{
    CancelGuard, End, Event, FileFacts, Format, OpenCancel, OpenGate, OpenScope, OutputFault,
    OutputRuntime, PendingAudioGlitches, Played, Progress, RenderError, Renderer, TrackMeta,
    VolumeAsked,
};
/// Why a track was queued, which every listen of it records.
pub use ritornel_domain::history::ContextKind;
pub use store::{OutboxDepths, OutboxListen, OutboxSelection, OutboxStatus, QUARANTINED_AT_MS};
