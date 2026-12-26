//! What an answer holds at an `OpenValue` position is closed as a type and
//! open only there: no answer reaches it any other way, so a newer server
//! may add to it without breaking an older client.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::{FROM_SERVER, SUPPORT_ROOTS, TO_SERVER, document};

/// The types an answer holds only through an `OpenValue`, and what they are
/// made of that nothing else in an answer holds.
const WRAPPED: &[&str] = &[
    "ArtworkTarget",
    "DeviceFormat",
    "DeviceHiRes",
    "DeviceLossyTarget",
    "DeviceRole",
    "DeviceUnit",
    "Filter",
    "JobTarget",
    "Mp3",
    "Predicate",
    "Query",
    "Sort",
    "SyncRule",
    "Target",
    "Vbr",
];

/// The definition an `OpenValue` position holds, if `node` is one.
fn open_value(node: &Value) -> Option<&str> {
    super::open_value(node)?["$ref"]
        .as_str()?
        .rsplit('/')
        .next()
}

/// Every schema within `node`, `node` included, as each holds what it
/// holds: data such as a `const` or a `default` is no schema.
fn schemas<'a>(node: &'a Value, visit: &mut impl FnMut(&'a Value) -> bool) {
    if !node.is_object() || !visit(node) {
        return;
    }
    for (key, value) in node.as_object().into_iter().flatten() {
        match (key.as_str(), value) {
            ("properties" | "$defs" | "patternProperties", Value::Object(members)) => {
                members.values().for_each(|member| schemas(member, visit));
            }
            ("const" | "default" | "examples" | "enum", _) => {}
            (_, Value::Array(items)) => items.iter().for_each(|item| schemas(item, visit)),
            (_, item) => schemas(item, visit),
        }
    }
}

/// The `fromServer` definitions an answer reaches, through `OpenValue`
/// positions (`through`) and otherwise.
struct Reached {
    outside: BTreeSet<String>,
    through: BTreeSet<String>,
}

fn reached(document: &Value) -> Reached {
    let defs = document["$defs"][FROM_SERVER]["$defs"].as_object().unwrap();
    let named = |reference: &str| reference.rsplit('/').next().unwrap().to_owned();
    // What a call answers, an event and an error; and as definitions of their
    // own, what is defined apart from any call and every definition nothing
    // names.
    let methods = document["methods"].as_object().unwrap().values();
    let answers: Vec<&Value> = methods
        .map(|row| &row["result"])
        .chain([&document["event"], &document["error"]])
        .collect();
    let mut referenced = BTreeSet::new();
    for node in defs.values().chain(answers.iter().copied()) {
        schemas(node, &mut |node| {
            referenced.extend(node["$ref"].as_str().map(named));
            true
        });
    }
    let roots: Vec<Value> = defs
        .keys()
        .filter(|name| SUPPORT_ROOTS.contains(&name.as_str()) || !referenced.contains(*name))
        .map(|name| json!({ "$ref": format!("#/$defs/{FROM_SERVER}/$defs/{name}") }))
        .collect();
    let mut pending: Vec<(&Value, bool)> = answers
        .into_iter()
        .chain(&roots)
        .map(|root| (root, false))
        .collect();
    let mut found = Reached {
        outside: BTreeSet::new(),
        through: BTreeSet::new(),
    };
    while let Some((root, open)) = pending.pop() {
        schemas(root, &mut |node| {
            if let Some(known) = open_value(node) {
                if found.through.insert(known.to_owned()) {
                    pending.push((&defs[known], true));
                }
                return false;
            }
            if let Some(reference) = node["$ref"].as_str() {
                let name = named(reference);
                let seen = if open {
                    &mut found.through
                } else {
                    &mut found.outside
                };
                if seen.insert(name.clone()) {
                    pending.push((&defs[&name], open));
                }
            }
            true
        });
    }
    found
}

/// Every `OpenValue` position, as `Owner.member`, in `side`'s definitions.
fn positions(document: &Value, side: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for (owner, definition) in document["$defs"][side]["$defs"].as_object().unwrap() {
        schemas(definition, &mut |node| {
            for (member, schema) in node["properties"].as_object().into_iter().flatten() {
                let held = if schema["type"] == "array" {
                    &schema["items"]
                } else {
                    schema
                };
                if open_value(held).is_some() {
                    found.insert(format!("{owner}.{member}"));
                }
            }
            true
        });
    }
    found
}

#[test]
fn every_wrapped_type_is_reached_only_through_an_open_value() {
    let document = document(false);
    let Reached { outside, through } = reached(&document);
    for name in WRAPPED {
        assert!(
            through.contains(*name),
            "{name} is not reached through an OpenValue"
        );
        assert!(
            !outside.contains(*name),
            "an answer reaches {name} outside an OpenValue"
        );
    }
    // What the generic rule in scripts/contract_schema.py opens is this list.
    let only: BTreeSet<_> = through.difference(&outside).map(String::as_str).collect();
    assert_eq!(only, WRAPPED.iter().copied().collect());
    // Shared with answers that are not open, these stay closed.
    for name in ["AlbumRef", "RecordType", "ListKind", "SortKey", "Dsp"] {
        assert!(outside.contains(name), "{name}");
    }
}

#[test]
fn open_values_sit_at_the_outermost_answer_positions_only() {
    let document = document(false);
    let expected = [
        "ArtworkOffers.target",
        "DeviceDetail.rules",
        "DeviceFormatOffer.format",
        "DeviceSettings.format",
        "Job.target",
        "Profile.target",
    ];
    let expected: BTreeSet<_> = expected.into_iter().map(str::to_owned).collect();
    assert_eq!(positions(&document, FROM_SERVER), expected);
    assert!(positions(&document, TO_SERVER).is_empty());
    // An inline open node is an `OpenValue` and nothing else.
    for side in [TO_SERVER, FROM_SERVER] {
        for definition in document["$defs"][side]["$defs"]
            .as_object()
            .unwrap()
            .values()
        {
            schemas(definition, &mut |node| {
                let inline = !std::ptr::eq(node, definition);
                if inline && node["x-ritornel-enum-class"] == "open" {
                    assert!(side == FROM_SERVER && open_value(node).is_some(), "{node}");
                }
                true
            });
        }
    }
}

#[test]
fn reach_rule_stops_at_open_values_and_follows_everything_else() {
    let refer = |name: &str| json!({ "$ref": format!("#/$defs/fromServer/$defs/{name}") });
    let open = |name: &str| {
        let either = [refer(name), json!({ "type": "object" })];
        json!({ "anyOf": either, "x-ritornel-enum-class": "open" })
    };
    let object = |members: Value| json!({ "type": "object", "properties": members });
    let inner =
        json!({ "shared": refer("Shared"), "deep": refer("Deep"), "health": refer("Health") });
    let document = json!({
        "methods": { "a.get": { "result": refer("Answer") } },
        "event": {},
        "error": {},
        "$defs": { "fromServer": { "$defs": {
            "Answer": object(json!({
                "open": open("Inner"),
                "list": { "type": "array", "items": open("Listed") },
                "shared": refer("Shared"),
            })),
            "Inner": object(inner),
            "Listed": { "type": "string" },
            "Shared": { "type": "string" },
            "Deep": { "type": "string" },
            "Health": { "type": "string" },
            "Body": object(json!({ "deep": { "anyOf": [refer("Deep"), { "type": "object" }] } })),
        } } },
    });
    let Reached { outside, through } = reached(&document);
    let set = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(
        through,
        set(&["Deep", "Health", "Inner", "Listed", "Shared"])
    );
    // An unmarked `anyOf` beside an object is no `OpenValue`, and a
    // definition nothing names, or a route's body, is a root.
    assert_eq!(
        outside,
        set(&["Answer", "Body", "Deep", "Health", "Shared"])
    );
    let positions = positions(&document, FROM_SERVER);
    assert_eq!(positions, set(&["Answer.list", "Answer.open"]));
}

/// What a later server answers `artwork.offers`, `devices.get`, `jobs.list`,
/// `server.settings` and `server.status` with, holding a kind of picture, a codec, an
/// MP3 mode, a predicate, a rule's role and a job's target this contract does not know.
/// `scripts/tests/contract-swift.swift` reads the same file.
const LATER_ANSWERS: &str = include_str!("later-answers.json");

/// `answer` read as `T`, after checking it is written back as it came.
fn whole<T: serde::de::DeserializeOwned + serde::Serialize>(answer: &Value) -> T {
    let read: T = serde_json::from_value(answer.clone()).unwrap();
    assert_eq!(serde_json::to_value(&read).unwrap(), *answer);
    read
}

#[test]
fn later_answers_read_and_written_back_whole() {
    use crate::transcode::Profile;
    use crate::{ArtworkOffers, DeviceDetail, JobsList, ServerSettings, ServerStatus};
    let later: Value = serde_json::from_str(LATER_ANSWERS).unwrap();
    for (method, result) in [
        ("artwork.offers", "ArtworkOffers"),
        ("devices.get", "DeviceDetail"),
        ("jobs.list", "JobsList"),
        ("server.settings", "ServerSettings"),
        ("server.status", "ServerStatus"),
    ] {
        let row = crate::METHODS.iter().find(|row| row.name == method);
        assert_eq!(row.map(|row| row.result), Some(result));
    }
    let profiles = |profiles: &std::collections::BTreeMap<String, Profile>| -> Vec<bool> {
        let targets = profiles.values().map(|profile| profile.target.known());
        targets.map(|target| target.is_some()).collect()
    };

    let offers: ArtworkOffers = whole(&later["artwork.offers"]);
    assert_eq!(offers.target.known(), None);

    let device: DeviceDetail = whole(&later["devices.get"]);
    assert_eq!(device.settings.format.known(), None);
    let rules: Vec<_> = device
        .rules
        .iter()
        .map(|rule| rule.known().is_some())
        .collect();
    assert_eq!(rules, [true, false, false]);
    assert_eq!(device.rule_specs(), None);

    let jobs: JobsList = whole(&later["jobs.list"]);
    let targets = jobs
        .jobs
        .iter()
        .map(|job| job.target.as_ref().unwrap().known());
    let targets: Vec<_> = targets.map(|target| target.is_some()).collect();
    assert_eq!(targets, [true, false]);

    let settings: ServerSettings = whole(&later["server.settings"]);
    let car_and_lossless = profiles(&settings.transcode.unwrap().profiles.value);
    assert_eq!(car_and_lossless, [false, true]);

    let status: ServerStatus = whole(&later["server.status"]);
    let phone_and_portable = profiles(&status.transcode.unwrap().profiles.value);
    assert_eq!(phone_and_portable, [false, true]);
}
