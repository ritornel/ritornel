//! Pure logic: no I/O, no clock and no SQLite.
//!
//! - [`payload`] is what reading one file gives, stored verbatim.
//! - [`extract`](mod@extract) turns a payload into claims.
//! - [`resolve`](mod@resolve) decides which recording each source item is,
//!   using the supplied file policy.
//! - [`catalog`] forms releases, appearances, release groups and artists
//!   from the same claims and projects what each shows. The disc numbers
//!   the policy's two release rules imply are in `discs`.
//! - [`identify`] tells whether a release that an online service describes is
//!   the album some files hold (docs/internals/identification.md).
//! - [`credits`] merges what online sources say about who made an album
//!   (docs/internals/album-credits.md).
//! - [`artwork`] tells which cover an album without art of its own, or with only a small
//!   one, shows, and where to look for it next (docs/internals/plugins.md, "Pictures").
//! - [`needs`](mod@needs) says what is still to be asked of online services
//!   (docs/internals/plugins.md, "What is still needed").
//! - [`reconcile`] tells which names are one artist and which copies one album
//!   (docs/internals/identity.md, "Reconciliation").
//! - [`library`] is what those are given and what they return.
//! - [`history`] derives plays from listens and judges them by the play
//!   rule (docs/internals/history.md).
//! - [`scrobble`] matches a play another service reported by its text to
//!   the library, or leaves it unbound.
//! - [`selection`] orders the copies of a track for the player
//!   (docs/internals/playback.md).
//! - [`streams`] tells which of Spotify's streams and Last.fm's scrobbles
//!   are one listen, and whether a stream with no scrobble counts.
//!
//! See docs/internals/identity.md.

pub mod artwork;
pub mod catalog;
pub mod credits;
mod discs;
pub mod extract;
pub mod history;
#[cfg(test)]
mod history_tests;
pub mod identify;
pub mod key;
pub mod layout;
pub mod library;
pub mod needs;
pub mod normalize;
pub mod payload;
pub mod propose;
pub mod reconcile;
#[cfg(test)]
mod reconcile_tests;
pub mod reply;
pub mod resolve;
pub mod scrobble;
pub mod selection;
pub mod stream_report;
pub mod streams;
#[cfg(test)]
mod tests;
pub mod values;

pub use catalog::{CATALOG_VERSION, resolve, resolve_unless};
pub use discs::{disc_in_title, disc_of_folder, file_numbers, marker as disc_marker};
pub use extract::{Claim, EXTRACTOR_VERSION, Facts, Scope, Source, extract};
pub use key::{
    ArtistIdKey, AudioAssetKey, CreditKey, DecisionKey, EndpointKey, EntityKey, ImageKey, Key,
    ListenerKey, LookupReplyKey, ObservationKey, RecordingKey, ReleaseGroupKey, ReleaseKey,
    SidecarRevisionKey, SourceItemKey, TrackKey,
};
pub use library::{Library, Resolution};
pub use normalize::NORMALIZER_VERSION;
pub use resolve::{Policy, RESOLVER_VERSION, Replacement, judge_replacements};
