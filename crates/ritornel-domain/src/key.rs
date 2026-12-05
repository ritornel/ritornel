//! Opaque typed keys decoupling pure domain logic from SQLite integer row IDs.

use std::fmt;
use std::marker::PhantomData;

use serde::{Deserialize, Serialize};

/// Marker trait identifying a domain key's entity kind.
pub trait KeyTag: Copy + Eq + Ord + std::hash::Hash + 'static {
    /// Human-readable name used in `Debug` output.
    const NAME: &'static str;
}

/// An opaque, strongly typed identifier for a storage-backed domain entity.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Key<Tag: KeyTag>(i64, #[serde(skip)] PhantomData<fn() -> Tag>);

impl<Tag: KeyTag> Key<Tag> {
    /// Wraps a storage key at the persistence boundary.
    #[must_use]
    pub const fn from_raw(raw: i64) -> Self {
        Self(raw, PhantomData)
    }

    /// Unwraps the underlying integer at the persistence boundary.
    #[must_use]
    pub const fn raw(self) -> i64 {
        self.0
    }
}

impl<Tag: KeyTag> fmt::Debug for Key<Tag> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", Tag::NAME, self.0)
    }
}

impl<Tag: KeyTag> fmt::Display for Key<Tag> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

macro_rules! define_keys {
    ($($(#[$doc:meta])* $tag:ident => $alias:ident),* $(,)?) => {
        $(
            #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
            pub struct $tag;
            impl KeyTag for $tag {
                const NAME: &'static str = stringify!($alias);
            }
            $(#[$doc])*
            pub type $alias = Key<$tag>;
        )*
    };
}

define_keys!(
    /// Opaque key for a `source_item`.
    SourceItemTag => SourceItemKey,
    /// Opaque key for an `audio_asset`.
    AudioAssetTag => AudioAssetKey,
    /// Opaque key for a cover or portrait image.
    ImageTag => ImageKey,
    /// Opaque unified key for any catalog entity (`entity.id`).
    EntityTag => EntityKey,
    /// Opaque key for an `artist` entity.
    ArtistTag => ArtistIdKey,
    /// Opaque key for an `artist_credit`.
    CreditTag => CreditKey,
    /// Opaque key for a `recording` entity.
    RecordingTag => RecordingKey,
    /// Opaque key for a `release_group` entity.
    ReleaseGroupTag => ReleaseGroupKey,
    /// Opaque key for a `release` entity.
    ReleaseTag => ReleaseKey,
    /// Opaque key for a `track_appearance` entity.
    TrackTag => TrackKey,
    /// Opaque key for a `history_observation`.
    ObservationTag => ObservationKey,
    /// Opaque key for a `history_endpoint`.
    EndpointTag => EndpointKey,
    /// Opaque key for a `listener`.
    ListenerTag => ListenerKey,
    /// Opaque key for one version of a `sidecar`.
    SidecarRevisionTag => SidecarRevisionKey,
    /// Opaque key for a `lookup_response`.
    LookupReplyTag => LookupReplyKey,
    /// Opaque key for a `curation_decision`.
    DecisionTag => DecisionKey,
);

macro_rules! impl_into_entity_key {
    ($($key:ty),* $(,)?) => {
        $(
            impl From<$key> for EntityKey {
                fn from(key: $key) -> Self {
                    Self::from_raw(key.raw())
                }
            }
        )*
    };
}

impl_into_entity_key!(
    ArtistIdKey,
    RecordingKey,
    ReleaseGroupKey,
    ReleaseKey,
    TrackKey
);

impl SourceItemKey {
    /// Synthetic key used for an unsaved probe item during replacement checks.
    pub const SYNTHETIC: Self = Self::from_raw(i64::MIN);
}

impl AudioAssetKey {
    /// Synthetic key used for unseen audio during replacement checks.
    pub const UNSEEN: Self = Self::from_raw(i64::MIN);
}
