//! UUIDv7 IDs and typed prefixed entity IDs.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A UUIDv7: 48 bits of Unix milliseconds, then random bits. IDs made later
/// sort later, to the millisecond.
///
/// It is stored as its 16 bytes. On the wire it is a string, the usual
/// hyphenated form in lower case, in a field named for its kind
/// (`serverId`). A client treats that string as opaque and only compares
/// it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id([u8; 16]);

impl Id {
    /// The ID for the time `unix_ms` with these random bytes. A time before
    /// 1970 counts as 1970. Making an ID is the engine's work, because the
    /// random bytes are: this is only where each bit goes.
    pub fn new_v7(unix_ms: i64, random: [u8; 10]) -> Self {
        let [_, _, t0, t1, t2, t3, t4, t5] = u64::try_from(unix_ms).unwrap_or(0).to_be_bytes();
        let [r0, r1, r2, r3, r4, r5, r6, r7, r8, r9] = random;
        // The 7 is the version, and the top two bits of the ninth byte are
        // the variant.
        let (version, variant) = (0x70 | (r0 & 0x0f), 0x80 | (r2 & 0x3f));
        Self([
            t0, t1, t2, t3, t4, t5, version, r1, variant, r3, r4, r5, r6, r7, r8, r9,
        ])
    }

    /// The ID with these bytes.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The 16 bytes, as they are stored.
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Id({self})")
    }
}

/// Text that is not an ID as [`Id`] writes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotAnId;

impl fmt::Display for NotAnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not an ID: expected 32 lower-case hex digits in the hyphenated form")
    }
}

impl std::error::Error for NotAnId {}

impl FromStr for Id {
    type Err = NotAnId;

    /// Reads exactly what `Display` writes, so an ID has one text.
    fn from_str(text: &str) -> Result<Self, NotAnId> {
        let mut bytes = [0; 16];
        let mut digits = text.bytes().enumerate().filter_map(|(index, character)| {
            // A hyphen where one belongs is skipped. Anywhere else it is not
            // a digit, and fails below.
            let hyphen = matches!(index, 8 | 13 | 18 | 23) && character == b'-';
            (!hyphen).then_some(match character {
                b'0'..=b'9' => Some(character - b'0'),
                b'a'..=b'f' => Some(character - b'a' + 10),
                _ => None,
            })
        });
        if text.len() != 36 {
            return Err(NotAnId);
        }
        for byte in &mut bytes {
            let (Some(Some(high)), Some(Some(low))) = (digits.next(), digits.next()) else {
                return Err(NotAnId);
            };
            *byte = (high << 4) | low;
        }
        match digits.next() {
            None => Ok(Self(bytes)),
            Some(_) => Err(NotAnId),
        }
    }
}

impl Serialize for Id {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// A wire entity kind with a lowercase ASCII prefix token (`[a-z]+`).
pub trait IdKind: 'static {
    /// The prefix written before `_` on the wire (for example `"track"` or `"play"`).
    const PREFIX: &'static str;
}

/// Whether `prefix` is a valid non-empty lowercase ASCII `[a-z]+` token.
const fn is_valid_prefix(prefix: &str) -> bool {
    let mut rest = prefix.as_bytes();
    if rest.is_empty() {
        return false;
    }
    while let Some((&byte, tail)) = rest.split_first() {
        if !byte.is_ascii_lowercase() {
            return false;
        }
        rest = tail;
    }
    true
}

/// Compile-time assertion enforcing `[a-z]+` on every `IdKind::PREFIX`.
const fn assert_valid_prefix(prefix: &str) {
    assert!(
        is_valid_prefix(prefix),
        "IdKind::PREFIX must be a non-empty lowercase ASCII [a-z]+ token"
    );
}

/// A typed, self-describing 16-byte entity ID serialized as `<prefix>_<32 lowercase hex>`.
///
/// Parsing always splits on `_` (`split_once('_')`) so prefixes that share a leading
/// substring (`play`/`player`, `release`/`releasegroup`, `source`/`sourceitem`) never alias.
pub struct EntityId<K: IdKind>([u8; 16], PhantomData<fn() -> K>);

impl<K: IdKind> EntityId<K> {
    /// Builds a time-ordered UUIDv7 entity ID from `unix_ms` and 10 random bytes.
    pub fn new_v7(unix_ms: i64, random: [u8; 10]) -> Self {
        const { assert_valid_prefix(K::PREFIX) };
        Self(*Id::new_v7(unix_ms, random).as_bytes(), PhantomData)
    }

    /// Wraps raw 16-byte storage form (for example a SQLite `BLOB(16)`).
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        const { assert_valid_prefix(K::PREFIX) };
        Self(bytes, PhantomData)
    }

    /// Returns the raw 16 bytes for storage.
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl<K: IdKind> Clone for EntityId<K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K: IdKind> Copy for EntityId<K> {}

impl<K: IdKind> PartialEq for EntityId<K> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<K: IdKind> Eq for EntityId<K> {}

impl<K: IdKind> Hash for EntityId<K> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl<K: IdKind> PartialOrd for EntityId<K> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: IdKind> Ord for EntityId<K> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl<K: IdKind> fmt::Display for EntityId<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const { assert_valid_prefix(K::PREFIX) };
        write!(f, "{}_{}", K::PREFIX, crate::hex::encode(&self.0))
    }
}

impl<K: IdKind> fmt::Debug for EntityId<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EntityId({self})")
    }
}

impl<K: IdKind> FromStr for EntityId<K> {
    type Err = NotAnId;

    fn from_str(text: &str) -> Result<Self, NotAnId> {
        const { assert_valid_prefix(K::PREFIX) };
        let (prefix, hex_part) = text.split_once('_').ok_or(NotAnId)?;
        if prefix != K::PREFIX
            || hex_part.len() != 32
            || !hex_part
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(NotAnId);
        }
        crate::hex::decode_array::<16>(hex_part)
            .map(Self::from_bytes)
            .ok_or(NotAnId)
    }
}

impl<K: IdKind> Serialize for EntityId<K> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de, K: IdKind> Deserialize<'de> for EntityId<K> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// The bytes of an untyped [`Id`] read as an entity of kind `K`: the step
/// from storage, where IDs carry no kind, to the wire.
impl<K: IdKind> From<Id> for EntityId<K> {
    fn from(id: Id) -> Self {
        Self::from_bytes(*id.as_bytes())
    }
}

/// The bytes of an entity ID as an untyped [`Id`]: the step from the wire
/// to storage.
impl<K: IdKind> From<EntityId<K>> for Id {
    fn from(id: EntityId<K>) -> Self {
        Self::from_bytes(id.0)
    }
}

macro_rules! id_kinds {
    ($($alias:ident = $kind:ident($prefix:literal);)*) => {
        /// The kinds of entity a wire ID names, one per prefix.
        pub mod kind {
            $(
                #[doc = concat!("The kind of `", $prefix, "_` IDs.")]
                #[derive(Debug)]
                pub enum $kind {}

                impl super::IdKind for $kind {
                    const PREFIX: &'static str = $prefix;
                }
            )*
        }

        $(
            #[doc = concat!("An ID on the wire as `", $prefix, "_<32 hex digits>`.")]
            pub type $alias = EntityId<kind::$kind>;
        )*
    };
}

id_kinds! {
    ArtistId = Artist("artist");
    RecordingId = Recording("recording");
    ReleaseGroupId = ReleaseGroup("releasegroup");
    ReleaseId = Release("release");
    TrackId = Track("track");
    LibraryId = Library("library");
    SourceId = Source("source");
    SourceItemId = SourceItem("sourceitem");
    AudioAssetId = AudioAsset("audioasset");
    ImageId = Image("image");
    ServerId = Server("server");
    BootId = Boot("boot");
    PlayerId = Player("player");
    QueueEntryId = QueueEntry("queueentry");
    HandoffId = Handoff("handoff");
    SessionId = Session("session");
    JobId = Job("job");
    CommandId = Command("command");
    ListenerId = Listener("listener");
    EndpointId = Endpoint("endpoint");
    ObservationId = Observation("observation");
    PlayId = Play("play");
    ImportRunId = ImportRun("importrun");
    ServiceAccountId = ServiceAccount("serviceaccount");
    ServiceAuthId = ServiceAuth("serviceauth");
    ProposalId = Proposal("proposal");
    DecisionId = Decision("decision");
    DeviceId = Device("device");
    SyncPlanId = SyncPlan("syncplan");
    SyncRuleId = SyncRule("syncrule");
    SyncRunId = SyncRun("syncrun");
    SyncActionId = SyncAction("syncaction");
}

#[cfg(test)]
mod schema {
    use super::{EntityId, Id, IdKind};

    /// In TypeScript an ID is a `string`, as it is on the wire, wherever a
    /// field holds one.
    impl ts_rs::TS for Id {
        type WithoutGenerics = Self;
        type OptionInnerType = Self;

        fn name(_: &ts_rs::Config) -> String {
            "string".to_owned()
        }

        fn inline(config: &ts_rs::Config) -> String {
            Self::name(config)
        }
    }

    /// In JSON Schema an ID is one definition, a string, that every field
    /// holding one refers to.
    impl schemars::JsonSchema for Id {
        fn schema_name() -> std::borrow::Cow<'static, str> {
            "Id".into()
        }

        fn schema_id() -> std::borrow::Cow<'static, str> {
            concat!(module_path!(), "::Id").into()
        }

        fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
            schemars::json_schema!({
                "description": "An ID: a UUIDv7 as a string, the usual hyphenated form in lower case. \
                                A client treats it as opaque and only compares it.",
                "type": "string",
            })
        }
    }

    impl<K: IdKind> ts_rs::TS for EntityId<K> {
        type WithoutGenerics = Self;
        type OptionInnerType = Self;

        fn name(_: &ts_rs::Config) -> String {
            format!("`{}_${{string}}`", K::PREFIX)
        }

        fn inline(config: &ts_rs::Config) -> String {
            Self::name(config)
        }
    }

    impl<K: IdKind> schemars::JsonSchema for EntityId<K> {
        fn inline_schema() -> bool {
            true
        }

        fn schema_name() -> std::borrow::Cow<'static, str> {
            format!("EntityId_{}", K::PREFIX).into()
        }

        fn schema_id() -> std::borrow::Cow<'static, str> {
            format!("{}::EntityId<{}>", module_path!(), K::PREFIX).into()
        }

        fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
            const { super::assert_valid_prefix(K::PREFIX) };
            let pattern = format!("^{}_[0-9a-f]{{32}}$", K::PREFIX);
            schemars::json_schema!({
                "type": "string",
                "pattern": pattern,
                "x-ritornel-id-prefix": K::PREFIX,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RANDOM: [u8; 10] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];

    #[test]
    fn an_id_holds_its_time_then_the_version_and_variant_bits() {
        let id = Id::new_v7(0x0123_4567_89ab, RANDOM);
        assert_eq!(id.to_string(), "01234567-89ab-7001-8203-040506070809");
        // Whatever the random bytes are, the version and the variant stay.
        let id = Id::new_v7(0x0123_4567_89ab, [0xff; 10]);
        assert_eq!(id.to_string(), "01234567-89ab-7fff-bfff-ffffffffffff");
    }

    #[test]
    fn a_later_id_sorts_later() {
        assert!(Id::new_v7(1_000, [0xff; 10]) < Id::new_v7(2_000, [0; 10]));
    }

    #[test]
    fn a_time_before_1970_counts_as_1970() {
        let id = Id::new_v7(-5, RANDOM);
        assert!(id.to_string().starts_with("00000000-0000-7"));
    }

    #[test]
    fn bytes_round_trip_and_debug_shows_the_text() {
        let id = Id::from_bytes([0xab; 16]);
        assert_eq!(id.as_bytes(), &[0xab; 16]);
        assert_eq!(
            format!("{id:?}"),
            "Id(abababab-abab-abab-abab-abababababab)"
        );
    }

    #[test]
    fn the_text_reads_back_as_the_same_id() {
        let id = Id::new_v7(0x0123_4567_89ab, RANDOM);
        assert_eq!(id.to_string().parse(), Ok(id));
        assert_eq!(
            "abababab-abab-abab-abab-abababababab".parse(),
            Ok(Id::from_bytes([0xab; 16]))
        );
    }

    #[test]
    fn anything_but_the_one_text_of_an_id_is_refused() {
        for wrong in [
            "",
            "abababab-abab-abab-abab-ababababababab",
            "abababab-abab-abab-abab-ababababab",
            "ABABABAB-ABAB-ABAB-ABAB-ABABABABABAB",
            "abababababababababababababababababab",
            "abababab-abab-abab-abab-abababababag",
            "abababab-abab-abab-abab+abababababab",
            "abababa-babab-abab-abab-abababababab",
            "abababab-abab-abab-abab-ababababab\u{e9}",
        ] {
            assert_eq!(wrong.parse::<Id>(), Err(NotAnId), "{wrong:?}");
        }
    }

    #[test]
    fn on_the_wire_an_id_is_its_text() {
        let id = Id::from_bytes([0x11; 16]);
        let text = "\"11111111-1111-1111-1111-111111111111\"";
        assert_eq!(serde_json::to_string(&id).unwrap(), text);
        assert_eq!(serde_json::from_str::<Id>(text).unwrap(), id);
        assert!(serde_json::from_str::<Id>("\"not an id\"").is_err());
        assert!(serde_json::from_str::<Id>("17").is_err());
    }

    enum PlayKind {}
    impl IdKind for PlayKind {
        const PREFIX: &'static str = "play";
    }

    enum PlayerKind {}
    impl IdKind for PlayerKind {
        const PREFIX: &'static str = "player";
    }

    enum ReleaseKind {}
    impl IdKind for ReleaseKind {
        const PREFIX: &'static str = "release";
    }

    enum ReleaseGroupKind {}
    impl IdKind for ReleaseGroupKind {
        const PREFIX: &'static str = "releasegroup";
    }

    enum SourceKindId {}
    impl IdKind for SourceKindId {
        const PREFIX: &'static str = "source";
    }

    enum SourceItemKind {}
    impl IdKind for SourceItemKind {
        const PREFIX: &'static str = "sourceitem";
    }

    #[test]
    fn entity_id_splits_strictly_on_underscore_and_round_trips() {
        let play = EntityId::<PlayKind>::new_v7(0x0123_4567_89ab, RANDOM);
        let text = play.to_string();
        assert_eq!(text, "play_0123456789ab70018203040506070809");
        assert_eq!(text.parse::<EntityId<PlayKind>>(), Ok(play));
        assert_eq!(format!("{play:?}"), format!("EntityId({text})"));
        assert_eq!(serde_json::to_string(&play).unwrap(), format!("\"{text}\""));
        assert_eq!(
            serde_json::from_str::<EntityId<PlayKind>>(&format!("\"{text}\"")).unwrap(),
            play
        );

        let hex = "0123456789abcdef0123456789abcdef";
        // Shared prefix pairs never alias.
        assert!(
            format!("player_{hex}")
                .parse::<EntityId<PlayKind>>()
                .is_err()
        );
        assert!(
            format!("play_{hex}")
                .parse::<EntityId<PlayerKind>>()
                .is_err()
        );
        assert!(
            format!("releasegroup_{hex}")
                .parse::<EntityId<ReleaseKind>>()
                .is_err()
        );
        assert!(
            format!("release_{hex}")
                .parse::<EntityId<ReleaseGroupKind>>()
                .is_err()
        );
        assert!(
            format!("sourceitem_{hex}")
                .parse::<EntityId<SourceKindId>>()
                .is_err()
        );
        assert!(
            format!("source_{hex}")
                .parse::<EntityId<SourceItemKind>>()
                .is_err()
        );

        for bad in [
            String::new(),
            hex.to_owned(),
            format!("play_{}", hex.to_ascii_uppercase()),
            format!("play__{hex}"),
            format!("play_{hex}0"),
            format!("play_{}", &hex[..31]),
            format!("play_{}g", &hex[..31]),
            "play_01234567-89ab-cdef-0123-456789abcdef".to_owned(),
            format!("PLAY_{hex}"),
        ] {
            assert_eq!(bad.parse::<EntityId<PlayKind>>(), Err(NotAnId), "{bad:?}");
        }

        assert_eq!(
            <EntityId<PlayKind> as ts_rs::TS>::name(&ts_rs::Config::new()),
            "`play_${string}`"
        );
        let mut generator = schemars::SchemaGenerator::default();
        let schema = <EntityId<PlayKind> as schemars::JsonSchema>::json_schema(&mut generator);
        assert_eq!(schema.get("type").and_then(|v| v.as_str()), Some("string"));
        assert_eq!(
            schema.get("x-ritornel-id-prefix").and_then(|v| v.as_str()),
            Some("play")
        );
        assert_eq!(
            schema.get("pattern").and_then(|v| v.as_str()),
            Some("^play_[0-9a-f]{32}$")
        );
        assert!(is_valid_prefix("track"));
        assert!(is_valid_prefix("releasegroup"));
        for invalid in ["", "Play", "release_group", "track1", "track-id"] {
            assert!(!is_valid_prefix(invalid), "{invalid}");
        }
    }
}
