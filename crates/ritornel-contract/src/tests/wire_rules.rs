//! The structural rules every wire type follows, checked over the generated
//! JSON Schema so that a new field or enum is held to them when it lands:
//!
//! - an instant, a duration and a date say their unit in their name, and a
//!   size in bytes ends in `Bytes`;
//! - an entity ID names its kind with a one-word prefix, is named `id` or
//!   ends in `Id` or `Ids`, and a bare row number never takes an entity
//!   ID's name; a MusicBrainz ID is a string named `mb…Id`, with the
//!   pattern of one;
//! - a tagged enum's tag is `type`, but for an enum of events, whose tag
//!   is their `topic`;
//! - every call's params refuse a field they do not know, as each variant
//!   of params that are an enum does, but for an event a satellite relays,
//!   which stays tolerant as every event does, and `server.hello`'s, read
//!   before either side knows the other's contract version;
//! - so does every object a client sends, however deep, but for those
//!   [`TOLERANT_TO_SERVER`] names;
//! - every enum and tagged union is closed but for one annotated
//!   `x-ritornel-enum-class: "open"`, and its Rust reader agrees: a closed
//!   one refuses a value it does not know, and an open one reads it. Only
//!   [`OPEN_IN_TO_SERVER`] is open in what a server reads;
//! - an open word list takes any string as Draft 2020-12 reads it, and a
//!   closed one only its words.
//!
//! That no plain field is named `type` is read from the source, in
//! `source_audit.rs`. An exception is a named entry in one of the lists
//! below, as `Type.field`, in one of the classes of [`ExceptionClass`], and
//! only what that class admits. A test fails on an entry that no longer
//! matches anything, and on a debt whose contract has come.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use super::{FROM_SERVER, OPEN_IN_ANSWERS, TO_SERVER, document};
use crate::route::HealthStatus;
use crate::transcode::{Mp3, ReplayGain, Target, Vbr};
use crate::*;

/// Why a field may break a rule. Each class admits only what its
/// description says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExceptionClass {
    /// An outside system mints the value, and Ritornel carries it as it
    /// came. `spec` names where the outside system defines it.
    ForeignValue { spec: &'static str },
    /// The field already obeys what the rule is for, the rule misreads its
    /// name, and a name the rule would take reads worse. `actual_kind` says
    /// what the field holds.
    HeuristicFalsePositive { actual_kind: &'static str },
    /// A breach to be mended by `issue`. The test fails once
    /// [`CONTRACT_VERSION`] reaches `remove_by_contract`.
    TemporaryDebt { issue: u32, remove_by_contract: u32 },
}

/// A field, as `Type.field`, that a rule lets through, and why.
#[derive(Debug, Clone, Copy)]
struct Exception {
    path: &'static str,
    class: ExceptionClass,
}

const fn foreign(path: &'static str, spec: &'static str) -> Exception {
    let class = ExceptionClass::ForeignValue { spec };
    Exception { path, class }
}

const fn misread(path: &'static str, actual_kind: &'static str) -> Exception {
    let class = ExceptionClass::HeuristicFalsePositive { actual_kind };
    Exception { path, class }
}

/// Fields that break the unit rule.
const UNIT_EXCEPTIONS: &[Exception] = &[
    misread("OnThisDay.day", "a day of any year, as `MM-DD`"),
    misread("OnThisDayParams.day", "a day of any year, as `MM-DD`"),
    misread(
        "Penalties.duration",
        "a penalty score for the gap in lengths, named like its siblings",
    ),
    foreign(
        "SpotifyStream.offlineTimestamp",
        "Spotify's extended streaming history `offline_timestamp`, in seconds in some rows \
         and milliseconds in others",
    ),
];

/// What a duration in milliseconds may measure, as the end of its name in
/// lower case. Anything else ending in `Ms` reads as an instant, which ends
/// in `AtMs`, or as a reading of a monotonic clock, which ends in `MonoMs`.
const DURATIONS: &[&str] = &[
    "duration",
    "estimated",
    "eta",
    "expiresin",
    "fromstart",
    "length",
    "lengthdelta",
    "pace",
    "played",
    "position",
    "rtt",
    "skew",
    "uptime",
];

/// `*Id` fields that hold no entity ID.
const ID_EXCEPTIONS: &[Exception] = &[
    foreign("AnsweredLayout.discId", MUSICBRAINZ_DISC_ID),
    foreign("AnsweredReply.discId", MUSICBRAINZ_DISC_ID),
    misread("ArtworkChoice.tileId", TILE),
    misread("ArtworkTile.tileId", TILE),
    foreign("Disc.discId", MUSICBRAINZ_DISC_ID),
    foreign("DiscCover.discId", MUSICBRAINZ_DISC_ID),
    foreign("DiscDetail.accurateRipId", "AccurateRip disc identifier"),
    foreign("DiscDetail.cddbId", "CDDB disc identifier"),
    foreign("DiscDetail.discId", MUSICBRAINZ_DISC_ID),
    foreign("DiscDriveSummary.discId", MUSICBRAINZ_DISC_ID),
    misread(
        "DiscEdition.editionId",
        "an opaque selection scoped to the disc",
    ),
    foreign("DiscLookup.discId", MUSICBRAINZ_DISC_ID),
    foreign("DiscRipParams.discId", MUSICBRAINZ_DISC_ID),
    foreign("RecoverableRipSummary.discId", MUSICBRAINZ_DISC_ID),
    misread("DiscCoverParams.ripId", RIP_HANDLE),
    misread("DiscDiscardParams.ripId", RIP_HANDLE),
    misread("DiscDriveSummary.ripId", RIP_HANDLE),
    misread("DiscGetParams.ripId", RIP_HANDLE),
    misread("DiscJobStarted.ripId", RIP_HANDLE),
    misread("DiscKeepParams.ripId", RIP_HANDLE),
    misread("DiscLogParams.ripId", RIP_HANDLE),
    misread("DiscRipParams.ripId", RIP_HANDLE),
    misread("DiscVerifyParams.ripId", RIP_HANDLE),
    misread("RecoverableRipSummary.ripId", RIP_HANDLE),
    misread("LibraryStats.filesWithMusicbrainzId", "a count of files"),
    foreign("ProposalEvidence.discId", MUSICBRAINZ_DISC_ID),
];

const RIP_HANDLE: &str = "a disc workspace or result handle outside the library catalog";
const MUSICBRAINZ_DISC_ID: &str = "MusicBrainz DiscID";
const TILE: &str = "a word that names one tile among those of its album";

/// Enums tagged by something other than `type` that are no event.
const TAG_EXCEPTIONS: &[Exception] = &[];

/// Variants of a call's params that take fields they do not know and relay
/// no event, as `Type.variant`.
const LOOSE_PARAMS: &[Exception] = &[];

/// The one call, and its params, that takes fields it does not know: a
/// hello is read before either side knows the other's contract version, so
/// a peer outside the range hears `unsupported` whatever new field it sends.
const HELLO: (&str, &str) = ("server.hello", "HelloParams");

/// The enums open in what a server reads: the kind of client a hello names,
/// read before either side knows the other's contract version, so that a
/// newer client of a kind this server does not know is greeted. A server
/// refuses a word it does not know of any other.
const OPEN_IN_TO_SERVER: &[&str] = &["ClientKind"];

/// The definitions in `toServer` that take fields they do not know, each
/// read where either side may be of a newer contract: a hello and what it
/// carries, and the events a satellite relays with what they carry. Each
/// of [`RELAYED_TOPICS`] is held tolerant too, as `LinkPlayerEvent.<topic>`.
const TOLERANT_TO_SERVER: &[&str] = &[
    // `server.hello`, read before either side knows the other's version,
    // and the player summary `link.ping` carries as a hello does.
    "HelloParams",
    "OutputInfo",
    "OutputProblem",
    "PlayerSummary",
    "PresenceHello",
    // `link.event`, a satellite's player's events, tolerant as every event.
    "CopyInUse",
    "PlaybackEvent",
    "PlaybackState",
    "ProgressEvent",
    "QueueEvent",
    "TrackSummary",
];

/// The enums of events, which alone are tagged by their `topic`: as the
/// server sends them, and as a satellite relays its player's.
const EVENT_ENUMS: &[&str] = &["Event", "LinkPlayerEvent"];

/// The call a satellite relays its player's events by, and the topics of
/// those events, which stay tolerant as every event does.
const RELAY_METHOD: &str = "link.event";
const RELAYED_TOPICS: &[&str] = &["playback", "progress", "queue"];

/// The params a client sends even as `null`, which clears what each sets:
/// leaving one out must not. A server leaves out what it has not got, so no
/// other field is both required and `null`.
const CLEARED_BY_NULL: &[&str] = &["EditMetadataParams.value", "RatingSetParams.rating"];

/// Why each of `exceptions` is not one its class admits at contract
/// `version`.
fn inadmissible(exceptions: &[Exception], version: u32) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut problems = Vec::new();
    for Exception { path, class } in exceptions {
        if !seen.insert(*path) {
            problems.push(format!("{path}: listed twice"));
        }
        let typed = path.split_once('.').is_some_and(|(owner, field)| {
            !owner.is_empty() && !field.is_empty() && !field.contains('.')
        });
        if !typed {
            problems.push(format!("{path}: not `Type.field`"));
        }
        let problem = match *class {
            ExceptionClass::ForeignValue { spec } if spec.trim().is_empty() => {
                "a foreign value names the spec that defines it".to_owned()
            }
            ExceptionClass::HeuristicFalsePositive { actual_kind }
                if actual_kind.trim().is_empty() =>
            {
                "a misread name says what the field holds".to_owned()
            }
            ExceptionClass::TemporaryDebt { issue: 0, .. } => {
                "a debt names the issue that mends it".to_owned()
            }
            ExceptionClass::TemporaryDebt {
                issue,
                remove_by_contract,
            } if version >= remove_by_contract => format!(
                "the debt of #{issue} was due by contract {remove_by_contract}, and this is \
                 {version}: mend it, or decide again with a later contract"
            ),
            _ => continue,
        };
        problems.push(format!("{path}: {problem}"));
    }
    problems
}

/// A property of an object somewhere in a definition.
struct Field<'a> {
    owner: &'a str,
    name: &'a str,
    schema: &'a Value,
}

impl Field<'_> {
    fn path(&self) -> String {
        format!("{}.{}", self.owner, self.name)
    }
}

/// What a rule found: its problems, and the exceptions it used.
#[derive(Default)]
struct Found {
    problems: BTreeSet<String>,
    used: BTreeSet<&'static str>,
}

impl Found {
    /// Notes `problem` at `path`, unless `exceptions` names it.
    fn check(&mut self, path: String, exceptions: &'static [Exception], problem: &str) {
        match exceptions.iter().find(|exception| exception.path == path) {
            Some(exception) => {
                self.used.insert(exception.path);
            }
            None => {
                self.problems.insert(format!("{path}: {problem}"));
            }
        }
    }

    /// The exceptions nothing needed.
    fn stale(&self, exceptions: &[Exception]) -> Vec<&'static str> {
        exceptions
            .iter()
            .map(|exception| exception.path)
            .filter(|path| !self.used.contains(path))
            .collect()
    }

    /// Fails with each problem, each exception nothing needed, and each
    /// exception its class does not admit.
    fn holds(self, rule: &str, exceptions: &[Exception]) {
        let stale = self.stale(exceptions);
        let inadmissible = inadmissible(exceptions, CONTRACT_VERSION);
        assert!(
            self.problems.is_empty() && stale.is_empty() && inadmissible.is_empty(),
            "{rule}:\n{}\nexceptions that match nothing: {stale:?}\n\
             exceptions their class does not admit: {inadmissible:?}",
            self.problems.into_iter().collect::<Vec<_>>().join("\n")
        );
    }
}

/// Each definition from both directions, by name.
fn definitions(document: &Value) -> impl Iterator<Item = (&str, &Value)> {
    [TO_SERVER, FROM_SERVER].into_iter().flat_map(move |side| {
        document["$defs"][side]["$defs"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, definition)| (name.as_str(), definition))
    })
}

/// Calls `visit` with every schema inside `node`, `node` included.
fn each_schema<'a>(node: &'a Value, visit: &mut impl FnMut(&'a Value)) {
    match node {
        Value::Object(members) => {
            visit(node);
            for (key, value) in members {
                match key.as_str() {
                    "const" | "default" | "examples" | "enum" => {}
                    "properties" => value
                        .as_object()
                        .unwrap()
                        .values()
                        .for_each(|schema| each_schema(schema, visit)),
                    _ => each_schema(value, visit),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| each_schema(item, visit)),
        _ => {}
    }
}

fn fields(document: &Value) -> Vec<Field<'_>> {
    let mut fields = Vec::new();
    for (owner, definition) in definitions(document) {
        each_schema(definition, &mut |schema| {
            if let Some(properties) = schema["properties"].as_object() {
                fields.extend(properties.iter().map(|(name, schema)| Field {
                    owner,
                    name,
                    schema,
                }));
            }
        });
    }
    fields
}

/// A schema and the alternatives it is made of, one level down.
fn alternatives(schema: &Value) -> impl Iterator<Item = &Value> {
    let members = ["anyOf", "oneOf"]
        .into_iter()
        .filter_map(|key| schema[key].as_array())
        .flatten();
    std::iter::once(schema).chain(members)
}

/// The JSON types a field may hold, not following references.
fn kinds(schema: &Value) -> BTreeSet<&str> {
    let mut kinds = BTreeSet::new();
    for alternative in alternatives(schema) {
        match &alternative["type"] {
            Value::String(kind) => {
                kinds.insert(kind.as_str());
            }
            Value::Array(each) => kinds.extend(each.iter().filter_map(Value::as_str)),
            _ => {}
        }
    }
    kinds
}

/// Each schema a field's value may be, through its alternatives and into
/// what any list, tuple or map holds, however deep, each with whether it is
/// held in one. A `$ref` is not followed.
fn held(schema: &Value) -> Vec<(&Value, bool)> {
    fn walk<'a>(schema: &'a Value, within: bool, out: &mut Vec<(&'a Value, bool)>) {
        out.push((schema, within));
        for key in ["anyOf", "oneOf", "allOf", "prefixItems"] {
            let inside = within || key == "prefixItems";
            for each in schema[key].as_array().into_iter().flatten() {
                walk(each, inside, out);
            }
        }
        for key in ["items", "additionalProperties"] {
            if schema[key].is_object() {
                walk(&schema[key], true, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(schema, false, &mut out);
    out
}

/// Whether a field holds any entity ID (through its alternatives, lists,
/// tuples or maps).
fn has_entity_id(schema: &Value) -> bool {
    held(schema)
        .iter()
        .any(|(schema, _)| schema["x-ritornel-id-prefix"].is_string())
}

/// Whether `name` names an ID, or IDs when there are `many`: `id`, else
/// ending in `Id`, or in `Ids` for many.
fn names_ids(name: &str, many: bool) -> bool {
    if many {
        name.ends_with("Ids")
    } else {
        name == "id" || name.ends_with("Id")
    }
}

/// Whether `name` is in the `mb…` form a MusicBrainz ID takes.
fn mb_named(name: &str) -> bool {
    name.strip_prefix("mb")
        .is_some_and(|rest| rest.starts_with(char::is_uppercase))
}

/// Whether `name` is `word`, or ends in it as its last camelCase word.
fn ends_in(name: &str, word: &str) -> bool {
    let start = name.len().saturating_sub(word.len());
    name.get(start..).is_some_and(|end| {
        end.eq_ignore_ascii_case(word) && (start == 0 || end.starts_with(char::is_uppercase))
    })
}

/// Whether a name reads as a time without saying its unit.
fn sounds_like_a_time(name: &str) -> bool {
    const WORDS: &[&str] = &[
        "at",
        "day",
        "duration",
        "from",
        "played",
        "since",
        "time",
        "timestamp",
        "ts",
        "until",
        "when",
    ];
    let ms_first = name
        .strip_prefix("ms")
        .is_some_and(|rest| rest.starts_with(char::is_uppercase));
    WORDS.iter().any(|word| ends_in(name, word)) || ms_first
}

/// Whether a number by this name reads as an instant: words that, as a
/// string, may well be something else, such as a cursor.
fn sounds_like_an_instant(name: &str) -> bool {
    const WORDS: &[&str] = &[
        "began", "created", "ended", "expires", "finished", "modified", "next", "started",
        "updated",
    ];
    WORDS.iter().any(|word| ends_in(name, word))
}

/// Whether `name` has `word` as one of its camelCase words.
fn has_word(name: &str, word: &str) -> bool {
    let mut start = 0;
    for (at, c) in name.char_indices().skip(1) {
        if c.is_uppercase() {
            if name[start..at].eq_ignore_ascii_case(word) {
                return true;
            }
            start = at;
        }
    }
    name[start..].eq_ignore_ascii_case(word)
}

fn unit_problem(name: &str, kinds: &BTreeSet<&str>) -> Option<&'static str> {
    let number = kinds.contains("integer") || kinds.contains("number");
    let other = |kind: &&str| !matches!(*kind, "integer" | "number" | "null");
    if has_word(name, "mono") {
        let unit = name.ends_with("MonoMs") || name.ends_with("MonoNs");
        return (!(unit && number) || kinds.iter().any(other))
            .then_some("a monotonic reading is a number ending in `MonoMs` or `MonoNs`");
    }
    if ends_in(name, "bytes") {
        return kinds
            .iter()
            .any(other)
            .then_some("a size in bytes is a number");
    }
    if number && ends_in(name, "size") {
        return Some("a size in bytes ends in `Bytes`");
    }
    let units = ["atMs", "atS"];
    if number && units.iter().any(|unit| ends_in(name, unit)) {
        return None;
    }
    if let Some(stem) = name.strip_suffix("Ms").filter(|_| number) {
        let stem = stem.to_ascii_lowercase();
        return (!DURATIONS.iter().any(|what| stem.ends_with(what))).then_some(
            "an instant ends in `AtMs`, a monotonic reading in `MonoMs`, and a duration in \
             `Ms` names what it measures",
        );
    }
    if kinds.contains("string") && (ends_in(name, "date") || ends_in(name, "month")) {
        return None;
    }
    let time = sounds_like_a_time(name) && (number || kinds.contains("string"));
    (time || number && sounds_like_an_instant(name))
        .then_some("an instant ends in `AtMs` or `AtS`, a duration in `Ms`, a date in `Date`")
}

fn units(document: &Value) -> Found {
    let mut found = Found::default();
    for field in fields(document) {
        if has_entity_id(field.schema) {
            continue;
        }
        if let Some(problem) = unit_problem(field.name, &kinds(field.schema)) {
            found.check(field.path(), UNIT_EXCEPTIONS, problem);
        }
    }
    found
}

fn ids(document: &Value) -> Found {
    let mut found = Found::default();
    each_schema(&document["$defs"], &mut |schema| {
        if let Some(prefix) = schema["x-ritornel-id-prefix"].as_str()
            && (prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_lowercase()))
        {
            let problem = format!("the prefix {prefix:?} is not one lower-case word");
            found.problems.insert(problem);
        }
    });
    let fields = fields(document);
    let entity_ids: BTreeSet<&str> = fields
        .iter()
        .filter(|field| has_entity_id(field.schema))
        .map(|field| field.name)
        .collect();
    for field in &fields {
        let (name, path) = (field.name, field.path());
        let mut had_typed_id = false;
        for (schema, many) in held(field.schema) {
            if schema["x-ritornel-id-prefix"].is_string() {
                had_typed_id = true;
                if !names_ids(name, many) {
                    let problem = if many {
                        "entity IDs are named for them, ending in `Ids`"
                    } else {
                        "an entity ID is named `id` or ends in `Id`"
                    };
                    found.check(path.clone(), ID_EXCEPTIONS, problem);
                }
                if mb_named(name) {
                    found.check(
                        path.clone(),
                        ID_EXCEPTIONS,
                        "an entity ID takes a MusicBrainz ID's name",
                    );
                }
            }
            if schema["pattern"] == crate::corrections::MUSICBRAINZ_ID {
                had_typed_id = true;
                if !(mb_named(name) && name != "mbId" && name != "mbIds" && names_ids(name, many)) {
                    let problem = "a MusicBrainz ID is named `mb…Id`, and MusicBrainz IDs `mb…Ids`";
                    found.check(path.clone(), ID_EXCEPTIONS, problem);
                }
            }
        }
        if had_typed_id {
            continue;
        }
        let row = kinds(field.schema).contains("integer");
        let id = ends_in(name, "id") || ends_in(name, "ids");
        if row && entity_ids.contains(name) {
            let problem = "a row number takes an entity ID's name";
            if id {
                // No exception covers this: a client would read one for the other.
                found.problems.insert(format!("{path}: {problem}"));
            } else {
                // A plain word, such as `before`, may be a count instead.
                found.check(path, ID_EXCEPTIONS, problem);
            }
        } else if row && id && !ends_in(name, "rowId") {
            found.check(path, ID_EXCEPTIONS, "a row number ends in `RowId`");
        } else if !row && id {
            found.check(path, ID_EXCEPTIONS, "an ID without an entity prefix");
        }
    }
    found
}

/// The tag of an enum whose variants have these properties: `type` where
/// every variant carries it as a constant, else the first other constant
/// they all carry, else empty, as for an externally tagged enum.
fn tag<'a>(variants: &[&'a Map<String, Value>]) -> &'a str {
    let carried = |name: &str| {
        variants.iter().all(|variant| {
            variant
                .get(name)
                .is_some_and(|schema| schema.get("const").is_some())
        })
    };
    if carried("type") {
        return "type";
    }
    variants
        .first()
        .into_iter()
        .flat_map(|first| first.iter())
        .filter(|(_, schema)| schema.get("const").is_some())
        .map(|(name, _)| name.as_str())
        .find(|name| carried(name))
        .unwrap_or("")
}

/// The topics events are sent under, from the document's table of them.
fn topics(document: &Value) -> BTreeSet<&str> {
    let topics = document["topics"].as_object().into_iter().flatten();
    topics.map(|(topic, _)| topic.as_str()).collect()
}

/// The `topic` a variant with these properties is tagged by, if any.
fn topic(variant: &Map<String, Value>) -> Option<&str> {
    variant
        .get("topic")
        .and_then(|topic| topic["const"].as_str())
}

fn tags(document: &Value) -> Found {
    let topics = topics(document);
    let mut found = Found::default();
    for (owner, definition) in definitions(document) {
        each_schema(definition, &mut |schema| {
            let Some(variants) = schema["oneOf"].as_array().or(schema["anyOf"].as_array()) else {
                return;
            };
            let variants: Vec<_> = variants
                .iter()
                .filter_map(|variant| variant["properties"].as_object())
                .collect();
            if variants.is_empty() {
                return;
            }
            let tag = tag(&variants);
            // An enum of events, which may carry reports of a link's own
            // beside them, is tagged as each event is sent. Only the enum
            // itself is: an enum inside an event's payload is held to `type`.
            let sent = |each: &&Map<String, Value>| topic(each).is_some_and(|t| topics.contains(t));
            let envelope = EVENT_ENUMS.contains(&owner) && std::ptr::eq(schema, definition);
            let events = tag == "topic" && envelope && variants.iter().any(sent);
            if tag != "type" && !events {
                found.check(
                    format!("{owner}.{tag}"),
                    TAG_EXCEPTIONS,
                    "a tagged enum's tag is `type`, and an event's is its `topic`",
                );
            }
        });
    }
    found
}

/// A value no enum of the contract knows.
const UNKNOWN: &str = "not_a_word_of_this_contract";

/// A value of `T`'s wire shape that no enum of the contract knows: a word
/// for an enum of words, or an object tagged as its variants are.
fn unknown<T: schemars::JsonSchema>() -> Value {
    let schema = serde_json::to_value(schemars::schema_for!(T)).unwrap();
    let variants = schema["oneOf"].as_array().or(schema["anyOf"].as_array());
    let variants: Vec<_> = variants
        .into_iter()
        .flatten()
        .filter_map(|variant| variant["properties"].as_object())
        .collect();
    match tag(&variants) {
        _ if variants.is_empty() => json!(UNKNOWN),
        "" => json!({ UNKNOWN: {} }),
        tag => json!({ tag: UNKNOWN }),
    }
}

/// Every enum and tagged union of the contract, by its name in the schema,
/// and what its Rust reader does with a value of its shape it does not know
/// (see [`unknown`]): refuses it (`closed`), reads
/// it and writes it back exactly as it came (`open`), reads it and cannot
/// write it (`read only`), or reads it as another value of its own.
macro_rules! readers {
    ($($kind:ty),* $(,)?) => {
        BTreeSet::from([$((
            <$kind as schemars::JsonSchema>::schema_name().into_owned(),
            {
                let value = unknown::<$kind>();
                serde_json::from_value::<$kind>(value.clone()).map_or("closed", |read| {
                    match serde_json::to_value(read) {
                        Ok(written) if written == value => "open",
                        Ok(_) => "written as another",
                        Err(_) => "read only",
                    }
                })
            },
        ),)*])
    };
}

/// Every enum and union of the schema, in each direction, by name, and its
/// class.
fn enum_classes(document: &Value) -> BTreeSet<(&'static str, String, &'static str)> {
    let mut classes = BTreeSet::new();
    for side in [TO_SERVER, FROM_SERVER] {
        for (name, schema) in document["$defs"][side]["$defs"]
            .as_object()
            .into_iter()
            .flatten()
        {
            // An annotation counts alone: a type read through another, as
            // `ErrorCode` is through a string, has no values of its own.
            if ["enum", "oneOf", "anyOf", "x-ritornel-enum-class"]
                .iter()
                .any(|key| schema.get(key).is_some())
            {
                let open = schema["x-ritornel-enum-class"] == "open";
                classes.insert((side, name.clone(), if open { "open" } else { "closed" }));
            }
        }
    }
    classes
}

/// The enums open in `toServer`: a server reads only what it knows, so only
/// what it writes may be open.
fn open_in_to_server(document: &Value) -> Vec<String> {
    let classes = enum_classes(document).into_iter();
    let open = classes.filter(|(side, _, class)| *side == TO_SERVER && *class == "open");
    open.map(|(_, name, _)| name).collect()
}

/// Whether `schema` refuses a property it does not name.
fn closed(schema: &Value) -> bool {
    schema["additionalProperties"] == Value::Bool(false)
}

fn strict_params(document: &Value) -> Found {
    let mut found = Found::default();
    let methods = document["methods"].as_object().into_iter().flatten();
    for (method, row) in methods {
        let reference = row["params"]["$ref"].as_str().unwrap_or_default();
        let name = reference.rsplit('/').next().unwrap_or_default();
        let params = &document["$defs"][TO_SERVER]["$defs"][name];
        let Some(variants) = params["oneOf"].as_array() else {
            let hello = (method.as_str(), name) == HELLO;
            let problem = match (hello, closed(params)) {
                (false, false) => "params take fields they do not know",
                (true, true) => "hello params refuse fields they do not know",
                _ => continue,
            };
            found
                .problems
                .insert(format!("{method} ({name}): {problem}"));
            continue;
        };
        for variant in variants.iter().filter(|variant| !closed(variant)) {
            let properties = variant["properties"].as_object();
            // An event a satellite relays stays tolerant, as every event
            // does, when it must say which event it is.
            let tagged = variant["required"]
                .as_array()
                .is_some_and(|required| required.contains(&json!("topic")));
            let relayed = tagged
                && properties
                    .and_then(topic)
                    .is_some_and(|topic| RELAYED_TOPICS.contains(&topic));
            if method == RELAY_METHOD && relayed {
                continue;
            }
            let tag = properties
                .into_iter()
                .flatten()
                .find_map(|(_, schema)| schema["const"].as_str())
                .unwrap_or_default();
            found.check(
                format!("{name}.{tag}"),
                LOOSE_PARAMS,
                "a variant of params takes fields it does not know",
            );
        }
    }
    found
}

/// The definitions in `toServer` with an object anywhere within them, as
/// a variant, a member or an item, that takes fields it does not name. A
/// map, whose `additionalProperties` is a schema, names what it takes. An
/// enum of events is read a variant at a time, as `Type.topic`.
fn loose_in_to_server(document: &Value) -> BTreeSet<String> {
    fn open_object(schema: &Value) -> bool {
        let object = match &schema["type"] {
            Value::String(kind) => kind == "object",
            Value::Array(kinds) => kinds.contains(&json!("object")),
            _ => schema.get("properties").is_some(),
        };
        object
            && schema
                .get("additionalProperties")
                .is_none_or(|more| more == true)
    }
    fn loose(schema: &Value) -> bool {
        let mut found = false;
        each_schema(schema, &mut |schema| found |= open_object(schema));
        found
    }
    fn topic_of(event: &Value) -> Option<&str> {
        event["properties"].as_object().and_then(topic)
    }
    let mut found = BTreeSet::new();
    let definitions = document["$defs"][TO_SERVER]["$defs"].as_object();
    for (name, definition) in definitions.into_iter().flatten() {
        let variants = definition["oneOf"].as_array();
        let events = variants.filter(|variants| variants.iter().all(|v| topic_of(v).is_some()));
        let Some(events) = events else {
            if loose(definition) {
                found.insert(name.clone());
            }
            continue;
        };
        for event in events.iter().filter(|event| loose(event)) {
            found.insert(format!("{name}.{}", topic_of(event).unwrap()));
        }
    }
    found
}

/// Each required field of `side` that may be `null`, as `Type.field`.
fn required_and_null(document: &Value, side: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let definitions = document["$defs"][side]["$defs"].as_object();
    for (owner, definition) in definitions.into_iter().flatten() {
        each_schema(definition, &mut |schema| {
            let required = schema["required"].as_array().into_iter().flatten();
            for name in required.filter_map(Value::as_str) {
                if typed_null(document, &schema["properties"][name], &mut BTreeSet::new()) {
                    found.insert(format!("{owner}.{name}"));
                }
            }
        });
    }
    found
}

/// Whether `schema` places no constraint on its JSON value (e.g. `{}` or `true`).
fn unconstrained(schema: &Value) -> bool {
    schema == &Value::Bool(true)
        || schema.as_object().is_some_and(|map| {
            map.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "description" | "title" | "$comment" | "examples"
                )
            })
        })
}

/// Whether a schema node's own `type` keyword admits `"null"` (without
/// descending into child unions).
fn own_type_admits_null(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(kind)) => kind == "null",
        Some(Value::Array(kinds)) => kinds.iter().any(|k| k.as_str() == Some("null")),
        _ => true,
    }
}

/// Whether `schema` accepts JSON `null` under JSON Schema combinator semantics
/// (`allOf` requires every branch, `oneOf` requires exactly one, `anyOf` any).
fn permits_null<'a>(document: &'a Value, schema: &'a Value, seen: &mut BTreeSet<&'a str>) -> bool {
    if schema == &Value::Bool(false) {
        return false;
    }
    if unconstrained(schema) {
        return true;
    }
    if let Some(reference) = schema["$ref"].as_str() {
        if !seen.insert(reference) {
            return false;
        }
        let ok = document
            .pointer(reference.trim_start_matches('#'))
            .is_some_and(|target| permits_null(document, target, seen));
        seen.remove(reference);
        if !ok {
            return false;
        }
    }
    if let Some(value) = schema.get("const")
        && !value.is_null()
    {
        return false;
    }
    if let Some(values) = schema["enum"].as_array()
        && !values.contains(&Value::Null)
    {
        return false;
    }
    if !own_type_admits_null(schema) {
        return false;
    }
    if let Some(parts) = schema["allOf"].as_array()
        && !parts.iter().all(|part| permits_null(document, part, seen))
    {
        return false;
    }
    if let Some(parts) = schema["anyOf"].as_array()
        && !parts.iter().any(|part| permits_null(document, part, seen))
    {
        return false;
    }
    if let Some(parts) = schema["oneOf"].as_array()
        && parts
            .iter()
            .filter(|part| permits_null(document, part, seen))
            .count()
            != 1
    {
        return false;
    }
    true
}

/// Whether `schema` explicitly mentions `null` (via `type`, `const`, or `enum`),
/// distinguishing typed nullables from unconstrained opaque JSON `{}`.
fn mentions_null<'a>(document: &'a Value, schema: &'a Value, seen: &mut BTreeSet<&'a str>) -> bool {
    if let Some(reference) = schema["$ref"].as_str()
        && seen.insert(reference)
    {
        let ok = document
            .pointer(reference.trim_start_matches('#'))
            .is_some_and(|target| mentions_null(document, target, seen));
        seen.remove(reference);
        if ok {
            return true;
        }
    }
    let direct = schema.get("const") == Some(&Value::Null)
        || schema["enum"]
            .as_array()
            .is_some_and(|values| values.contains(&Value::Null))
        || kinds(schema).contains("null");
    direct
        || ["anyOf", "oneOf", "allOf"].iter().any(|key| {
            schema[*key]
                .as_array()
                .into_iter()
                .flatten()
                .any(|part| mentions_null(document, part, seen))
        })
}

/// Whether `schema` names `null` as one of its admitted values, through
/// references, unions and intersections. A schema that constrains nothing, as
/// an opaque payload's `{}` does, takes `null` as any JSON and is no nullable
/// field.
fn typed_null<'a>(document: &'a Value, schema: &'a Value, seen: &mut BTreeSet<&'a str>) -> bool {
    !unconstrained(schema)
        && mentions_null(document, schema, seen)
        && permits_null(document, schema, seen)
}

#[test]
fn only_a_param_null_clears_is_both_required_and_null() {
    let document = document(false);
    let listed: BTreeSet<_> = CLEARED_BY_NULL.iter().map(ToString::to_string).collect();
    assert_eq!(required_and_null(&document, TO_SERVER), listed);
    assert_eq!(required_and_null(&document, FROM_SERVER), BTreeSet::new());
}

#[test]
fn required_and_null_rule_follows_references_and_unions_but_not_opaque_json() {
    let refer = |name: &str| json!({ "$ref": format!("#/$defs/{FROM_SERVER}/$defs/{name}") });
    let properties = json!({
        "referred": refer("Maybe"),
        "nested": { "anyOf": [{ "type": "string" }, { "anyOf": [{ "type": "null" }] }] },
        "within": { "allOf": [{ "oneOf": [{ "const": null }] }] },
        "narrowed": { "allOf": [{ "type": ["string", "null"] }, { "type": "string" }] },
        "outerType": { "type": "string", "oneOf": [{ "type": "null" }] },
        "refSibling": { "$ref": format!("#/$defs/{FROM_SERVER}/$defs/Maybe"), "type": "string" },
        "refSiblingNull": { "$ref": format!("#/$defs/{FROM_SERVER}/$defs/Any"), "type": "null" },
        "bothNull": { "oneOf": [{ "type": "null" }, { "type": ["string", "null"] }] },
        "listed": { "enum": ["a", null] },
        "looped": refer("Loop"),
        "payload": {},
        "anything": true,
        "plain": { "type": "string" },
        "omitted": { "type": ["string", "null"] },
    });
    let required: Vec<_> = properties
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| *k != "omitted")
        .collect();
    let document = json!({ "$defs": { FROM_SERVER: { "$defs": {
        "Any": {},
        "Maybe": { "type": ["string", "null"] },
        "Loop": { "anyOf": [refer("Loop"), { "type": "string" }] },
        "Row": { "properties": properties, "required": required },
    } } } });
    let found = [
        "Row.listed",
        "Row.nested",
        "Row.refSiblingNull",
        "Row.referred",
        "Row.within",
    ];
    assert_eq!(
        required_and_null(&document, FROM_SERVER),
        found.map(String::from).into()
    );
}

#[test]
fn every_instant_duration_date_and_size_says_its_unit() {
    units(&document(false)).holds("a time or size without its unit", UNIT_EXCEPTIONS);
}

#[test]
fn every_entity_id_names_its_kind_and_no_row_number_takes_its_name() {
    ids(&document(false)).holds("an ID that does not say its kind", ID_EXCEPTIONS);
}

#[test]
fn every_tagged_enum_is_tagged_by_type() {
    tags(&document(false)).holds("an enum not tagged by `type`", TAG_EXCEPTIONS);
}

#[test]
fn every_calls_params_refuse_unknown_fields() {
    let document = document(false);
    let methods = document["methods"].as_object().unwrap();
    assert_eq!(methods.len(), crate::methods::METHODS.len());
    strict_params(&document).holds("params that take unknown fields", LOOSE_PARAMS);
}

#[test]
fn every_object_a_client_sends_refuses_unknown_fields() {
    let relayed = RELAYED_TOPICS
        .iter()
        .map(|topic| format!("LinkPlayerEvent.{topic}"));
    let tolerant = TOLERANT_TO_SERVER.iter().map(ToString::to_string);
    let tolerant = tolerant.chain(relayed).collect();
    assert_eq!(loose_in_to_server(&document(false)), tolerant);
}

#[test]
fn loose_in_to_server_rule_finds_objects_however_deep() {
    let closed = json!({ "type": "object", "additionalProperties": false });
    let defs = json!({
        "Closed": closed,
        "Map": { "type": "object", "additionalProperties": { "type": "string" } },
        "Open": { "type": "object", "additionalProperties": true },
        "Variant": { "oneOf": [closed, { "properties": {} }] },
        "Member": {
            "type": "object",
            "additionalProperties": false,
            "properties": { "inner": { "type": "object" } },
        },
        "Item": { "type": "array", "items": { "type": "object" } },
        "Constant": { "const": { "type": "object" } },
        "Nullable": { "type": ["object", "null"] },
        // Fields named as keywords are fields all the same.
        "Defaulted": {
            "type": "object",
            "additionalProperties": false,
            "properties": { "default": { "type": "object" } },
        },
        "Named": {
            "type": "object",
            "additionalProperties": false,
            "properties": { "properties": { "type": "string" } },
        },
        // An enum of events, read a variant at a time.
        "Relayed": { "oneOf": [
            { "properties": { "topic": { "const": "playback" } } },
            {
                "type": "object",
                "additionalProperties": false,
                "properties": { "topic": { "const": "began" } },
            },
        ] },
    });
    let document = json!({ "$defs": { TO_SERVER: { "$defs": defs } } });
    let found = [
        "Defaulted",
        "Item",
        "Member",
        "Nullable",
        "Open",
        "Relayed.playback",
        "Variant",
    ];
    assert_eq!(
        loose_in_to_server(&document),
        found.map(String::from).into()
    );
}

#[test]
fn every_enums_class_is_what_its_rust_reader_does() {
    // A new enum is listed here, and an open one reads what it does not know.
    let mut rust = readers![
        ActorKind,
        AlbumLocateTarget,
        AlbumRef,
        AnswerVerb,
        ArtistLocateTarget,
        ArtworkChoice,
        ArtworkInForce,
        ArtworkKeyState,
        ArtworkSubject,
        ArtworkTarget,
        ArtworkTileKind,
        AutoTrigger,
        Awake,
        BackupReason,
        ChooseMode,
        ClientKind,
        CopyRole,
        CoverageMeasure,
        CoverageState,
        CoverageUnit,
        CreditHeading,
        CreditState,
        CredentialState,
        CurationApplyParams,
        DecisionOrigin,
        DeviceActivity,
        DeviceAttentionCode,
        DeviceAttentionLevel,
        DeviceBasis,
        DeviceChange,
        DeviceChoice,
        DeviceDelivery,
        DeviceFamily,
        DeviceFormat,
        DeviceGroupBy,
        DeviceHiRes,
        DeviceHow,
        DeviceKind,
        DeviceLogClock,
        DeviceLogging,
        DeviceLossyTarget,
        DeviceMode,
        DeviceMusicRow,
        DeviceNotSent,
        DeviceOnConnect,
        DeviceOnLibraryChange,
        DeviceOutcome,
        DeviceProbeNote,
        DeviceProblemReason,
        DevicePurpose,
        DeviceRole,
        DeviceRow,
        DeviceSetup,
        DeviceSpeed,
        DeviceUnit,
        DeviceWhenFull,
        DiscC2Mode,
        DiscCalibrateCheck,
        DiscDriveState,
        DiscFlacCompression,
        DiscFlagSource,
        DiscGapMode,
        DiscKeepExpectedState,
        DiscLogIntegrity,
        DiscLookupAction,
        DiscLookupSource,
        DiscLookupState,
        DiscMetadataSource,
        DiscOutputFormat,
        DiscPhase,
        DiscRipMode,
        DiscTrackState,
        ErrorCode,
        ErrorReason,
        Event,
        FactKind,
        HandoffResult,
        HardwareKind,
        HealthProblemKind,
        HealthStatus,
        HeardFilter,
        HeardOrder,
        HistorySubject,
        IdentificationOutcome,
        ImportAction,
        ImportProblem,
        InspectedEntity,
        JobState,
        JobTarget,
        LayoutMethod,
        LibraryChange,
        LibrarySubject,
        LinkHandoffParams,
        LinkManageParams,
        LinkPlayerEvent,
        ListKind,
        ListenNetwork,
        LoadTracksAction,
        LogLevel,
        LookupOutcome,
        MatchState,
        MetadataField,
        MetadataTarget,
        Mp3,
        NeighborDirection,
        NeighborOrder,
        ObservationTaken,
        OpsDb,
        OpsEntityParams,
        OpsOrder,
        OutputMode,
        OutputProblemReason,
        Permission,
        Platform,
        PlayContext,
        PlayOutcome,
        PlaySource,
        PlaybackStatus,
        PlayedVia,
        PlayerKind,
        Predicate,
        PredicateName,
        ProposalChange,
        ProviderCapability,
        ProviderWaitCause,
        QueryCollection,
        QueueEditParams,
        QueueOrder,
        QueuePlace,
        ReceiptStatus,
        RecordType,
        Repeat,
        ReplayGain,
        RequestPriority,
        ReviewCause,
        ServerRole,
        SetBy,
        Shelf,
        SkipDirection,
        SortKey,
        SourceKind,
        SpanGranularity,
        SpanLayers,
        SpanTopKind,
        StreamTier,
        SyncActionErrorCode,
        SyncActionKind,
        SyncActionReason,
        SyncActionState,
        SyncRunErrorCode,
        SyncRunState,
        SyncStepName,
        SyncStepState,
        TableLayer,
        TableObjectKind,
        Target,
        TokenRole,
        Topic,
        TrackLocateTarget,
        TranscodeBlocked,
        TranscodeItem,
        TranscodeRunParams,
        Vbr,
        WatchState,
        WatchedKind,
        Weekday
    ];
    // An open enum params take is closed in `toServer`: a server refuses a
    // word it does not know there, as `open_params.rs` proves of each.
    let document = document(false);
    for name in OPEN_IN_ANSWERS {
        let in_params = document["$defs"][TO_SERVER]["$defs"].get(*name).is_some();
        assert!(
            in_params,
            "{name} is in OPEN_IN_ANSWERS but no params take it"
        );
        rust.insert(((*name).into(), "closed"));
    }
    // An event on a topic this side does not know is passed over, not relayed.
    assert!(rust.remove(&("Event".into(), "read only")));
    rust.insert(("Event".into(), "open"));
    let read_open = open_in_to_server(&document);
    assert_eq!(read_open, OPEN_IN_TO_SERVER, "open in toServer");
    let classes = enum_classes(&document);
    // A type whose two directions differ in class is listed twice.
    let schema: BTreeSet<_> = classes
        .into_iter()
        .map(|(_, name, class)| (name, class))
        .collect();
    let drift: Vec<_> = schema.symmetric_difference(&rust).collect();
    assert!(
        drift.is_empty(),
        "unlisted, or the schema and Rust disagree: {drift:?}"
    );
}

/// Whether `schema` holds `value` as Draft 2020-12 reads it, for the
/// keywords a word list's schema uses; any other fails the test.
fn holds(document: &Value, schema: &Value, value: &Value) -> bool {
    const READ: &[&str] = &["$ref", "anyOf", "const", "enum", "oneOf", "type"];
    const SAID: &[&str] = &["description", "x-ritornel-enum-class", "x-ritornel-since"];
    for key in schema.as_object().unwrap().keys() {
        assert!(
            READ.contains(&key.as_str()) || SAID.contains(&key.as_str()),
            "{key}"
        );
    }
    let target = schema["$ref"].as_str().map(|reference| {
        let pointer = reference.strip_prefix('#').unwrap();
        document.pointer(pointer).unwrap()
    });
    let held = |arm: &&Value| holds(document, arm, value);
    let arms = |key: &str| {
        schema[key]
            .as_array()
            .map(|arms| arms.iter().filter(held).count())
    };
    target.is_none_or(|target| holds(document, target, value))
        && match &schema["type"] {
            Value::Null => true,
            Value::String(kind) if kind == "string" => value.is_string(),
            kind => panic!("unread type {kind}"),
        }
        && schema.get("const").is_none_or(|word| word == value)
        && schema["enum"]
            .as_array()
            .is_none_or(|words| words.contains(value))
        && arms("oneOf").is_none_or(|held| held == 1)
        && arms("anyOf").is_none_or(|held| held > 0)
}

/// The open enums that are not word lists: an event on a topic a client
/// does not know is passed over, and no schema of words says so.
const OPEN_UNIONS: &[&str] = &["Event"];

/// The words of a list of string words and nothing else, a plain `enum` or
/// a `oneOf` whose every arm is one string `const`, with its description;
/// `None` for any other schema.
fn string_words(schema: &Value) -> Option<Vec<Value>> {
    let fields = schema.as_object()?;
    let listed = ["type", "enum", "oneOf", "description"];
    if !fields.keys().all(|key| listed.contains(&key.as_str()))
        || fields.get("type").is_some_and(|kind| kind != "string")
    {
        return None;
    }
    let words: Vec<Value> = match (&schema["enum"], &schema["oneOf"]) {
        (Value::Array(words), Value::Null) => words.clone(),
        (Value::Null, Value::Array(arms)) => arms.iter().map(|arm| arm["const"].clone()).collect(),
        _ => return None,
    };
    words.iter().all(Value::is_string).then_some(words)
}

/// Whether `schema` names a string word anywhere among its values, as every
/// word list does: a plain `enum`, or a `oneOf` with an arm that is one.
fn names_a_word(schema: &Value) -> bool {
    let word = |value: &Value| value["const"].is_string() || value["enum"].is_array();
    schema["enum"].is_array()
        || schema["oneOf"]
            .as_array()
            .is_some_and(|arms| arms.iter().any(word))
}

/// The words of `name`'s definition on `side` and whether it is open; `None`
/// for a definition that is no word list. A word list in any other shape
/// fails the test: an open one is exactly its words and any other string,
/// and a closed one exactly its words.
fn word_list(side: &str, name: &str, schema: &Value) -> Option<(Vec<Value>, bool)> {
    let open = schema["x-ritornel-enum-class"] == "open";
    if open && OPEN_UNIONS.contains(&name) {
        assert!(schema.get("anyOf").is_none(), "{side}.{name} is wrapped");
        return None;
    }
    if !open {
        return names_a_word(schema).then(|| {
            let words = string_words(schema);
            (
                words.unwrap_or_else(|| panic!("{side}.{name} has other values")),
                false,
            )
        });
    }
    let said = ["anyOf", "description", "x-ritornel-enum-class"];
    let keys = schema.as_object().unwrap().keys();
    assert!(
        keys.into_iter().all(|key| said.contains(&key.as_str())),
        "{side}.{name}"
    );
    let Some([named, other]) = schema["anyOf"].as_array().map(Vec::as_slice) else {
        panic!("{side}.{name} is open, and not its words or any other string");
    };
    assert_eq!(
        *other,
        json!({ "type": "string" }),
        "{side}.{name} takes another kind of value"
    );
    let words = string_words(named);
    Some((
        words.unwrap_or_else(|| panic!("{side}.{name} has other values")),
        true,
    ))
}

#[test]
fn every_open_word_list_takes_any_word_and_a_closed_one_only_its_own() {
    let document = document(false);
    let future = json!("future_word");
    for side in [TO_SERVER, FROM_SERVER] {
        let definitions = document["$defs"][side]["$defs"].as_object().unwrap();
        for (name, schema) in definitions {
            let Some((words, open)) = word_list(side, name, schema) else {
                continue;
            };
            for word in &words {
                let held = holds(&document, schema, word);
                assert!(held, "{side}.{name} refuses {word}");
            }
            assert_eq!(holds(&document, schema, &future), open, "{side}.{name}");
            let number = holds(&document, schema, &json!(1));
            assert!(!number, "{side}.{name} takes a number");
        }
    }
}

#[test]
#[should_panic(expected = "toServer.TokenRole has other values")]
fn a_closed_word_list_with_another_kind_of_value_fails() {
    let document = document(false);
    let mut role = document["$defs"][TO_SERVER]["$defs"]["TokenRole"].clone();
    role["oneOf"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "type": "integer" }));
    word_list(TO_SERVER, "TokenRole", &role);
}

#[test]
fn error_reason_is_open_in_every_emitter_and_typed_under_details() {
    let document = document(false);
    let errors = &document["$defs"][FROM_SERVER]["$defs"];
    assert_eq!(errors["ErrorReason"]["x-ritornel-enum-class"], "open");
    let details = &errors["ErrorData"]["properties"]["details"];
    let reason = "#/$defs/fromServer/$defs/ErrorReason";
    assert_eq!(details["properties"]["reason"]["$ref"], reason);
    assert_eq!(details["additionalProperties"], true);
    let typescript = crate::typescript::generate();
    assert!(typescript.contains("details: { reason?: ErrorReason, [key: string]: JsonValue"));
    let union = typescript
        .lines()
        .find_map(|l| l.strip_prefix("export type ErrorReason = "));
    let union = union.unwrap();
    assert!(union.contains("\"malformed_record\" |") && union.ends_with(" | (string & {});"));
    let swift = crate::swift::generate();
    assert!(swift.contains("public enum ErrorReason: RawRepresentable"));
    assert!(swift.contains("    case malformedRecord\n"));
}

#[test]
fn enum_class_rule_holds_an_open_string_read_in_to_server() {
    // `ErrorCode` in params would be read through a string, with no values.
    let code = json!({ "type": "string", "x-ritornel-enum-class": "open" });
    let document = json!({ "$defs": { TO_SERVER: { "$defs": { "Code": code } } } });
    assert_eq!(open_in_to_server(&document), ["Code"]);
}

#[test]
fn strict_params_rule_reads_plain_and_tagged_params() {
    let closed = json!({ "type": "object", "additionalProperties": false });
    let open = json!({ "type": "object" });
    let variant = |key: &str, tag: &str, closed: bool| {
        let mut variant = json!({ "properties": { key: { "const": tag } } });
        if closed {
            variant["additionalProperties"] = json!(false);
        }
        variant
    };
    let required = |mut variant: Value| {
        variant["required"] = json!(["topic"]);
        variant
    };
    let params =
        |name: &str| json!({ "params": { "$ref": format!("#/$defs/{TO_SERVER}/$defs/{name}") } });
    let document = json!({
        "methods": {
            "a.closed": params("Closed"),
            "a.open": params("Open"),
            "a.tagged": params("Tagged"),
            "link.event": params("Relayed"),
            "ordinary.edit": params("OrdinaryEdit"),
            "server.hello": params("HelloParams"),
            "other.hello": params("HelloParams"),
        },
        "$defs": { TO_SERVER: { "$defs": {
            "Closed": closed,
            "Open": open,
            "Tagged": { "oneOf": [variant("type", "shut", true), variant("type", "ajar", false)] },
            "Relayed": { "oneOf": [
                required(variant("topic", "playback", false)),
                required(variant("topic", "rumour", false)),
            ] },
            // A call that is no relay, though a variant is named as a topic.
            "OrdinaryEdit": { "oneOf": [variant("topic", "queue", false)] },
            "HelloParams": open,
        } } },
    });
    let found = strict_params(&document);
    assert_eq!(
        found.problems,
        BTreeSet::from([
            "OrdinaryEdit.queue: a variant of params takes fields it does not know".to_owned(),
            "Relayed.rumour: a variant of params takes fields it does not know".to_owned(),
            "Tagged.ajar: a variant of params takes fields it does not know".to_owned(),
            "a.open (Open): params take fields they do not know".to_owned(),
            "other.hello (HelloParams): params take fields they do not know".to_owned(),
        ])
    );
    assert!(found.used.is_empty(), "{:?}", found.used);
}

#[test]
fn strict_params_rule_holds_hello_params_tolerant() {
    let params = json!({ "$ref": format!("#/$defs/{TO_SERVER}/$defs/HelloParams") });
    let document = |hello: Value| {
        json!({
            "methods": { "server.hello": { "params": params } },
            "$defs": { TO_SERVER: { "$defs": { "HelloParams": hello } } },
        })
    };
    let open = strict_params(&document(json!({ "type": "object" })));
    assert!(open.problems.is_empty(), "{:?}", open.problems);
    let closed = json!({ "type": "object", "additionalProperties": false });
    let closed = strict_params(&document(closed));
    assert_eq!(
        closed.problems,
        BTreeSet::from([
            "server.hello (HelloParams): hello params refuse fields they do not know".to_owned()
        ])
    );
}

#[test]
fn strict_params_rule_holds_relayed_variant_without_required_topic() {
    let document = json!({
        "methods": { "link.event": {
            "params": { "$ref": format!("#/$defs/{TO_SERVER}/$defs/Relayed") },
        } },
        "$defs": { TO_SERVER: { "$defs": {
            "Relayed": { "oneOf": [{ "properties": { "topic": { "const": "playback" } } }] },
        } } },
    });
    assert_eq!(
        strict_params(&document).problems,
        BTreeSet::from([
            "Relayed.playback: a variant of params takes fields it does not know".to_owned()
        ])
    );
}

#[test]
fn exceptions_hold_to_their_class_and_debt_falls_due() {
    let debt = |issue, remove_by_contract| Exception {
        path: "Wire.lastPlayed",
        class: ExceptionClass::TemporaryDebt {
            issue,
            remove_by_contract,
        },
    };
    assert_eq!(inadmissible(&[debt(7, 19)], 18), Vec::<String>::new());
    assert_eq!(
        inadmissible(&[debt(7, 19)], 19),
        [
            "Wire.lastPlayed: the debt of #7 was due by contract 19, and this is 19: mend it, or \
          decide again with a later contract"
        ]
    );
    let listed = [
        foreign("Wire.discId", " "),
        misread("Wire.before", ""),
        misread("Wire", "a count"),
        misread("Wire..after", "a count"),
        misread(".Wire.after", "a count"),
        misread("Wire.after.", "a count"),
        debt(0, 99),
        misread("Wire.after", "a count"),
        misread("Wire.after", "a count"),
    ];
    assert_eq!(
        inadmissible(&listed, 18),
        [
            "Wire.discId: a foreign value names the spec that defines it",
            "Wire.before: a misread name says what the field holds",
            "Wire: not `Type.field`",
            "Wire..after: not `Type.field`",
            ".Wire.after: not `Type.field`",
            "Wire.after.: not `Type.field`",
            "Wire.lastPlayed: a debt names the issue that mends it",
            "Wire.after: listed twice",
        ]
    );
}

#[test]
fn exception_nothing_needs_is_stale() {
    const LISTED: &[Exception] = &[
        misread("Wire.before", "a count"),
        misread("Wire.after", "a count"),
    ];
    let mut found = Found::default();
    found.check("Wire.before".to_owned(), LISTED, "a row number");
    found.check("Wire.next".to_owned(), LISTED, "an instant");
    assert_eq!(found.used, BTreeSet::from(["Wire.before"]));
    assert_eq!(
        found.problems,
        BTreeSet::from(["Wire.next: an instant".to_owned()])
    );
    assert_eq!(found.stale(LISTED), ["Wire.after"]);
}

/// A document of one definition to the server, `Wire`, with these
/// properties.
fn wire(properties: Value) -> Value {
    json!({ "$defs": { TO_SERVER: { "$defs": { "Wire": { "properties": properties } } } } })
}

#[test]
fn unit_rule_rejects_missing_unit_and_non_numeric_bytes() {
    let integer = BTreeSet::from(["integer"]);
    let string = BTreeSet::from(["string"]);
    for name in [
        "next",
        "ended",
        "began",
        "startedAt",
        "since",
        "sinceMs",
        "msPlayed",
        "pageSize",
        "fileSize",
    ] {
        assert!(unit_problem(name, &integer).is_some(), "{name}");
    }
    for name in ["from", "until", "day", "fileBytes"] {
        assert!(unit_problem(name, &string).is_some(), "{name}");
    }
    for kind in ["boolean", "object", "array"] {
        let kinds = BTreeSet::from([kind]);
        assert!(unit_problem("fileBytes", &kinds).is_some(), "{kind}");
    }
    let nullable = BTreeSet::from(["integer", "null"]);
    assert_eq!(unit_problem("fileBytes", &nullable), None);
    // A monotonic reading says a unit the rule knows, as a number.
    let number = BTreeSet::from(["number"]);
    for (name, kinds) in [("sentMonoMs", &integer), ("beganMonoNs", &nullable)] {
        assert_eq!(unit_problem(name, kinds), None, "{name}");
    }
    assert_eq!(unit_problem("sentMonoMs", &number), None);
    let boolean = BTreeSet::from(["boolean"]);
    let mixed = BTreeSet::from(["integer", "string"]);
    for (name, kinds) in [
        ("sentMonoUs", &integer),
        ("sentMonoMs", &string),
        ("sentMonoMs", &mixed),
        ("sentMonoMS", &integer),
        ("beganMonoNs", &boolean),
    ] {
        assert!(unit_problem(name, kinds).is_some(), "{name}");
    }
    for name in [
        "nextAtMs",
        "endedAtMs",
        "sentAtS",
        "playedMs",
        "durationMs",
        "pageSizeBytes",
        "count",
    ] {
        assert_eq!(unit_problem(name, &integer), None, "{name}");
    }
    // A cursor named `next` is no time, nor is a date that says it is one.
    for name in ["next", "fromDate", "fromMonth", "imageSize"] {
        assert_eq!(unit_problem(name, &string), None, "{name}");
    }
    let found = units(&wire(json!({ "pageSize": { "type": "integer" } })));
    assert_eq!(
        found.problems,
        BTreeSet::from(["Wire.pageSize: a size in bytes ends in `Bytes`".to_owned()])
    );
}

#[test]
fn id_rule_rejects_unscoped_exceptions_and_collisions() {
    let document = json!({ "$defs": {
        TO_SERVER: { "$defs": {
            "Wire": { "properties": {
                "groupId": { "type": "integer" },
                "discId": { "type": "string" },
                "trackId": { "type": "string", "x-ritornel-id-prefix": "track" },
                "decisionRowId": { "type": "integer" },
                "mixId": { "type": "string", "x-ritornel-id-prefix": "Mix" },
            } },
            // Named as an exception, but a row number by an entity ID's name.
            "Disc": { "properties": { "discId": { "type": "integer" } } },
            // A row number by an entity ID's name that does not end in `Id`.
            "Other": { "properties": { "undoes": { "type": "integer" } } },
        } },
        FROM_SERVER: { "$defs": {
            "Answer": { "properties": {
                "undoes": { "type": "string", "x-ritornel-id-prefix": "answer" },
            } },
            "Proposal": { "properties": {
                "groupId": { "type": "string", "x-ritornel-id-prefix": "proposal" },
                "discId": { "type": "string", "x-ritornel-id-prefix": "disc" },
            } },
        } },
    } });
    let found = ids(&document);
    assert_eq!(
        found.problems,
        BTreeSet::from([
            "Answer.undoes: an entity ID is named `id` or ends in `Id`".to_owned(),
            "Disc.discId: a row number takes an entity ID's name".to_owned(),
            "Other.undoes: a row number takes an entity ID's name".to_owned(),
            "Wire.discId: an ID without an entity prefix".to_owned(),
            "Wire.groupId: a row number takes an entity ID's name".to_owned(),
            "the prefix \"Mix\" is not one lower-case word".to_owned(),
        ])
    );
    assert!(found.used.is_empty(), "{:?}", found.used);
}

#[test]
fn id_rule_names_every_entity_id_and_musicbrainz_id_by_its_kind() {
    let id = |prefix: &str| json!({ "type": "string", "x-ritornel-id-prefix": prefix });
    let list = |of: Value| json!({ "type": "array", "items": of });
    let mb = json!({ "type": "string", "pattern": crate::corrections::MUSICBRAINZ_ID });
    let nullable_mb =
        json!({ "type": ["string", "null"], "pattern": crate::corrections::MUSICBRAINZ_ID });
    let document = json!({ "$defs": { FROM_SERVER: { "$defs": {
        "Wire": { "properties": {
            // Named as they should be.
            "id": id("track"),
            "fromPlayerId": id("player"),
            "nextDecisionId": { "anyOf": [id("decision"), { "type": "null" }] },
            "trackIds": list(id("track")),
            "byNameTrackIds": { "type": "object", "additionalProperties": list(id("track")) },
            "editionReleaseIds": { "type": "array", "prefixItems": [id("release"), id("release")] },
            "mbReleaseGroupId": nullable_mb,
            "mbRecordingIds": list(mb.clone()),
            // Named wrong.
            "from": id("player"),
            "ids": id("track"),
            "barePluralIds": { "anyOf": [list(id("track")), id("track")] },
            "mixedTrackId": { "anyOf": [id("track"), mb.clone()] },
            "trackId": list(id("track")),
            "trackIdsOne": id("track"),
            "byName": { "type": "object", "additionalProperties": list(id("track")) },
            "tracks": list(list(id("track"))),
            "pair": { "type": "array", "prefixItems": [id("release"), id("release")] },
            "mbReleaseId": id("track"),
            "mbReleaseIdList": list(mb.clone()),
            "mbRecordingId": list(mb.clone()),
            "release": mb.clone(),
            "mbfooId": mb.clone(),
            "mbId": mb.clone(),
            "mbIds": list(mb),
        } },
        "PluralBare": { "properties": {
            "ids": list(id("track")),
        } },
    } } } });
    let found = ids(&document);
    let one = "an entity ID is named `id` or ends in `Id`";
    let many = "entity IDs are named for them, ending in `Ids`";
    let mb = "a MusicBrainz ID is named `mb…Id`, and MusicBrainz IDs `mb…Ids`";
    assert_eq!(
        found.problems,
        BTreeSet::from([
            format!("PluralBare.ids: {many}"),
            format!("Wire.barePluralIds: {one}"),
            format!("Wire.byName: {many}"),
            format!("Wire.from: {one}"),
            format!("Wire.ids: {one}"),
            format!("Wire.mbId: {mb}"),
            format!("Wire.mbIds: {mb}"),
            format!("Wire.mbRecordingId: {mb}"),
            "Wire.mbReleaseId: an entity ID takes a MusicBrainz ID's name".to_owned(),
            format!("Wire.mbReleaseIdList: {mb}"),
            format!("Wire.mbfooId: {mb}"),
            format!("Wire.mixedTrackId: {mb}"),
            format!("Wire.pair: {many}"),
            format!("Wire.release: {mb}"),
            format!("Wire.trackId: {many}"),
            format!("Wire.trackIdsOne: {one}"),
            format!("Wire.tracks: {many}"),
        ])
    );
}

#[test]
fn tag_rule_takes_type_and_an_events_topic_alone() {
    let document = json!({
        "topics": { "playback": {}, "queue": {} },
        "$defs": { FROM_SERVER: { "$defs": {
            "Typed": { "oneOf": [
                { "properties": { "type": { "const": "a" } } },
                { "properties": { "type": { "const": "b" } } },
            ] },
            "Event": { "oneOf": [
                { "properties": { "topic": { "const": "playback" } } },
                { "properties": { "topic": { "const": "queue" } } },
                { "properties": { "topic": { "const": "began" } } },
            ] },
            "Posing": { "oneOf": [
                { "properties": { "topic": { "const": "rumour" } } },
                { "properties": { "topic": { "const": "gossip" } } },
            ] },
            // A command enum is no event, though it is tagged by a topic.
            "OrdinaryEdit": { "oneOf": [
                { "properties": { "topic": { "const": "queue" } } },
                { "properties": { "topic": { "const": "playback" } } },
            ] },
            "Stepped": { "oneOf": [{ "properties": { "step": { "const": "one" } } }] },
            "External": { "oneOf": [{ "properties": { "one": { "type": "string" } } }] },
        } } },
    });
    let problem = "a tagged enum's tag is `type`, and an event's is its `topic`";
    let found = tags(&document);
    assert_eq!(
        found.problems,
        [
            "External.",
            "OrdinaryEdit.topic",
            "Posing.topic",
            "Stepped.step"
        ]
        .map(|path| format!("{path}: {problem}"))
        .into()
    );
}

#[test]
fn tag_rule_holds_enum_inside_event_to_type() {
    let document = json!({
        "topics": { "playback": {}, "queue": {} },
        "$defs": { FROM_SERVER: { "$defs": {
            "Event": { "oneOf": [
                { "properties": {
                    "topic": { "const": "playback" },
                    "change": { "oneOf": [
                        { "properties": { "topic": { "const": "queue" } } },
                        { "properties": { "topic": { "const": "playback" } } },
                    ] },
                } },
            ] },
        } } },
    });
    assert_eq!(
        tags(&document).problems,
        BTreeSet::from([
            "Event.topic: a tagged enum's tag is `type`, and an event's is its `topic`".to_owned()
        ])
    );
}

#[test]
fn tag_rule_prefers_type_and_handles_uneven_variants() {
    let variants = |each: Value| -> Vec<Map<String, Value>> {
        let each = each.as_array().unwrap();
        each.iter()
            .map(|v| v.as_object().unwrap().clone())
            .collect()
    };
    let read = |each: &[Map<String, Value>]| tag(&each.iter().collect::<Vec<_>>()).to_owned();
    let both = variants(json!([
        { "kind": { "const": "a" }, "type": { "const": "one" } },
        { "kind": { "const": "b" }, "type": { "const": "two" } },
    ]));
    assert_eq!(read(&both), "type");
    let uneven = variants(json!([
        { "only": { "const": "a" }, "step": { "const": "one" } },
        { "step": { "const": "two" }, "value": { "type": "string" } },
    ]));
    assert_eq!(read(&uneven), "step");
    let external = variants(json!([{ "one": { "type": "string" } }, {}]));
    assert_eq!(read(&external), "");
}
