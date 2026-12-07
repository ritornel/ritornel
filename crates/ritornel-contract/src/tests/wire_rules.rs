//! The structural rules every wire type follows, checked over the generated
//! JSON Schema so that a new field or enum is held to them when it lands:
//!
//! - an instant, a duration and a date say their unit in their name;
//! - an entity ID names its kind with a one-word prefix, and a bare row
//!   number never takes an entity ID's name;
//! - a tagged enum's tag is `type`, which no plain field uses.
//!
//! An exception is a named entry in one of the lists below, each saying why,
//! and a test fails on an entry that no longer matches anything.

use std::collections::BTreeSet;

use serde_json::Value;

use super::{FROM_SERVER, TO_SERVER, document};

/// Fields that break the unit rule, as `Type.field`, and why.
const UNIT_EXCEPTIONS: &[(&str, &str)] = &[
    (
        "LinkObservationParams.sentMonoMs",
        "a reading of the sender's monotonic clock, not a Unix instant",
    ),
    (
        "LogEntry.ts",
        "the log line's own UTC ISO-8601 text, beside `loggedAtMs`",
    ),
    ("OnThisDay.day", "a day of any year, as `MM-DD`"),
    ("OnThisDayParams.day", "a day of any year, as `MM-DD`"),
    (
        "Penalties.duration",
        "a penalty score for the gap in lengths, named like its siblings",
    ),
    (
        "SpotifyStream.endedAt",
        "a field of Spotify's export, kept as stored",
    ),
    (
        "SpotifyStream.msPlayed",
        "a field of Spotify's export, kept as stored",
    ),
    (
        "SpotifyStream.offlineTimestamp",
        "a field of Spotify's export, kept as stored",
    ),
];

/// What a duration in milliseconds may measure, as the end of its name in
/// lower case. Anything else ending in `Ms` reads as an instant, which ends
/// in `AtMs`.
const DURATIONS: &[&str] = &[
    "duration",
    "estimated",
    "eta",
    "expiresin",
    "fromstart",
    "played",
    "position",
    "rtt",
    "skew",
    "uptime",
];

/// `*Id` fields that hold no entity ID, by field name, and why.
const ID_EXCEPTIONS: &[(&str, &str)] = &[
    (
        "discId",
        "a MusicBrainz disc ID, which Ritornel does not mint",
    ),
    ("filesWithMusicbrainzId", "a count of files"),
    ("groupId", "a key in a device's music tree"),
    ("parentId", "a key in a device's music tree"),
];

/// Enums tagged by something other than `type`, as `Type.tag`, and why. An
/// empty tag is an externally tagged enum.
const TAG_EXCEPTIONS: &[(&str, &str)] = &[
    ("Awake.mode", "stored as a setting"),
    ("DeviceFormat.kind", "stored in a device's settings"),
    ("DeviceLossyTarget.codec", "stored in a device's settings"),
    ("Event.topic", "an event names its topic"),
    ("HandoffResult.step", "stored in a command's receipt"),
    ("LinkPlayerEvent.topic", "an event names its topic"),
    ("Mp3.", "stored in a device's settings"),
    ("Predicate.is", "stored in saved queries and sync rules"),
    ("Target.codec", "stored in transcode plans"),
    ("TranscodeItem.outcome", "stored in transcode results"),
];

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

/// Each definition from both directions, by name.
fn definitions(document: &Value) -> impl Iterator<Item = (&str, &Value)> {
    [TO_SERVER, FROM_SERVER].into_iter().flat_map(move |side| {
        document["$defs"][side]["$defs"]
            .as_object()
            .unwrap()
            .iter()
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

/// The entity prefix of an ID field, or of the IDs in a list of them.
fn prefix(schema: &Value) -> Option<&str> {
    alternatives(schema)
        .flat_map(|alternative| [alternative, &alternative["items"]])
        .find_map(|schema| schema["x-ritornel-id-prefix"].as_str())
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

fn unit_problem(name: &str, kinds: &BTreeSet<&str>) -> Option<&'static str> {
    let number = kinds.contains("integer") || kinds.contains("number");
    if number && (ends_in(name, "atMs") || ends_in(name, "atS")) {
        return None;
    }
    if let Some(stem) = name.strip_suffix("Ms").filter(|_| number) {
        let stem = stem.to_ascii_lowercase();
        return (!DURATIONS.iter().any(|what| stem.ends_with(what)))
            .then_some("an instant ends in `AtMs`, and a duration in `Ms` names what it measures");
    }
    if kinds.contains("string") && (ends_in(name, "date") || ends_in(name, "month")) {
        return None;
    }
    (sounds_like_a_time(name) && (number || kinds.contains("string")))
        .then_some("an instant ends in `AtMs` or `AtS`, a duration in `Ms`, a date in `Date`")
}

/// Fails with each problem, and with each exception nothing needed.
fn holds(
    rule: &str,
    problems: BTreeSet<String>,
    exceptions: &[(&str, &str)],
    used: &BTreeSet<&str>,
) {
    let stale: Vec<_> = exceptions
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| !used.contains(name))
        .collect();
    assert!(
        problems.is_empty() && stale.is_empty(),
        "{rule}:\n{}\nexceptions that match nothing: {stale:?}",
        problems.into_iter().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn every_instant_duration_and_date_says_its_unit() {
    let document = document(false);
    let mut problems = BTreeSet::new();
    let mut used = BTreeSet::new();
    for field in fields(&document) {
        if prefix(field.schema).is_some() {
            continue;
        }
        let Some(problem) = unit_problem(field.name, &kinds(field.schema)) else {
            continue;
        };
        let path = field.path();
        match UNIT_EXCEPTIONS.iter().find(|(name, _)| *name == path) {
            Some((name, _)) => {
                used.insert(*name);
            }
            None => {
                problems.insert(format!("{path}: {problem}"));
            }
        }
    }
    holds(
        "a time field without its unit",
        problems,
        UNIT_EXCEPTIONS,
        &used,
    );
}

#[test]
fn every_entity_id_names_its_kind_and_no_row_number_takes_its_name() {
    let document = document(false);
    let mut problems = BTreeSet::new();
    let mut used = BTreeSet::new();
    each_schema(&document["$defs"], &mut |schema| {
        if let Some(prefix) = schema["x-ritornel-id-prefix"].as_str()
            && (prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_lowercase()))
        {
            problems.insert(format!("the prefix {prefix:?} is not one lower-case word"));
        }
    });
    for field in fields(&document) {
        let name = field.name;
        if !(ends_in(name, "id") || ends_in(name, "ids")) {
            continue;
        }
        if prefix(field.schema).is_some() {
            continue;
        }
        let kinds = kinds(field.schema);
        if kinds.contains("integer") && ends_in(name, "rowId") {
            continue;
        }
        match ID_EXCEPTIONS
            .iter()
            .find(|(exception, _)| *exception == name)
        {
            Some((exception, _)) => {
                used.insert(*exception);
            }
            None if kinds.contains("integer") => {
                problems.insert(format!("{}: a row number ends in `RowId`", field.path()));
            }
            None => {
                problems.insert(format!("{}: an ID without an entity prefix", field.path()));
            }
        }
    }
    holds(
        "an ID that does not say its kind",
        problems,
        ID_EXCEPTIONS,
        &used,
    );
}

#[test]
fn every_tagged_enum_is_tagged_by_type_and_no_plain_field_is_named_type() {
    let document = document(false);
    let mut problems = BTreeSet::new();
    let mut used = BTreeSet::new();
    for (owner, definition) in definitions(&document) {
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
            // The tag is the one constant every variant carries. An
            // externally tagged enum has none, so its tag is empty here.
            let tag = variants[0]
                .iter()
                .filter(|(_, schema)| schema.get("const").is_some())
                .map(|(name, _)| name.as_str())
                .find(|name| {
                    variants
                        .iter()
                        .all(|variant| variant[*name].get("const").is_some())
                })
                .unwrap_or("");
            if tag == "type" {
                return;
            }
            let path = format!("{owner}.{tag}");
            match TAG_EXCEPTIONS.iter().find(|(name, _)| *name == path) {
                Some((name, _)) => {
                    used.insert(*name);
                }
                None => {
                    problems.insert(format!("{path}: a tagged enum's tag is `type`"));
                }
            }
        });
    }
    for field in fields(&document) {
        if field.name == "type" && field.schema.get("const").is_none() {
            problems.insert(format!("{}: `type` is kept for enum tags", field.path()));
        }
    }
    holds(
        "an enum not tagged by `type`",
        problems,
        TAG_EXCEPTIONS,
        &used,
    );
}
