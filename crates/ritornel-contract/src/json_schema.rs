//! The contract as JSON Schema: `contract/contract.json` at the repository
//! root, which a client in any language can be typed by or checked against.
//! A test here fails when that file and the Rust types disagree, as one
//! does for `contract/contract.ts`. See "Schema definition and code
//! generation" in docs/internals/contract.md.
//!
//! To write the file again after changing a wire type or the method table:
//! `mise run contract`.
//!
//! schemars writes each type from its serde attributes, and is built only
//! for this crate's tests. What a server reads and what it writes are not
//! one schema: a field with a `default` may be left out of what it reads
//! and is always in what it writes. So the file holds two sets of
//! definitions, [`TO_SERVER`] and [`FROM_SERVER`], and a type that travels
//! both ways is in both.

use schemars::generate::{Contract, SchemaSettings};
use schemars::transform::{Transform, transform_subschemas};
use schemars::{Schema, SchemaGenerator};
use serde_json::{Map, Value, json};

use crate::methods::{Method, MethodKind, MethodVisitor, OnSatellite, visit_methods};
use crate::typescript::{CAPABILITIES, ROUTES, committed_is};
use crate::{
    CONTRACT_VERSION, EVENT_METHOD, Event, FILTER_VERSION, IMAGE_SIZES, LinkGranted, LinkRequest,
    MAX_CLIENT_TEXT, MEDIA_TOKEN_PARAM, MIN_CONTRACT_VERSION, NONCE_PARAM, Permission,
    PublicDescriptor, Receipt, RpcError, SocketTicket, TICKET_PARAM, TokenRole, Topic, route,
};

#[path = "tests/source_audit.rs"]
mod source_audit;

#[path = "tests/wire_rules.rs"]
mod wire_rules;

#[path = "tests/generate_shapes.rs"]
mod generate_shapes;

#[path = "tests/open_params.rs"]
mod open_params;

#[path = "tests/stored_at_rest.rs"]
mod stored_at_rest;

#[path = "tests/open_values.rs"]
mod open_values;

/// Types that a call's params read strictly, though serde reads them
/// tolerantly elsewhere, as from a stored row.
const STRICT_WITHIN_PARAMS: &[&str] = &[
    "AlbumRef",
    "Awake",
    "DeviceFormat",
    "DeviceLossyTarget",
    "DiscManualMetadata",
    "DiscManualTrack",
    "Filter",
    "HandoffEntry",
    "HandoffSnapshot",
    "HistorySubject",
    "Mp3",
    "PlayContext",
    "PlayCursor",
    "Predicate",
    "Query",
    "Sort",
    "SyncRuleSpec",
    "TimeZonePeriod",
];

/// Open enums declared `in_params`: open where a server writes them, and
/// closed in `toServer`, where a server refuses a word it does not know.
const OPEN_IN_ANSWERS: &[&str] = &[
    "IdentificationOutcome",
    "ListKind",
    "Permission",
    "SortKey",
    "TokenRole",
    "Topic",
];

/// The file, from the repository root.
const FILE: &str = "contract/contract.json";

/// What [`document_for`] defines in `fromServer` apart from any call: the
/// receipt, the greeting's words and the bodies of routes. Each is a root of
/// its own, whatever else names it. `SUPPORT` in scripts/contract_schema.py
/// lists the same.
pub(super) const SUPPORT_ROOTS: &[&str] = &[
    "Health",
    "LinkGranted",
    "Permission",
    "PublicDescriptor",
    "Receipt",
    "SocketTicket",
    "TokenRole",
    "Topic",
];

/// The schema of `T` that an `OpenValue<T>` position holds, if `node` is
/// one: `anyOf` it or any object, marked open.
pub(super) fn open_value(node: &Value) -> Option<&Value> {
    match node["anyOf"].as_array()?.as_slice() {
        [known, any]
            if node["x-ritornel-enum-class"] == "open" && *any == json!({ "type": "object" }) =>
        {
            Some(known)
        }
        _ => None,
    }
}

/// The definitions of what a client sends a server: the params of a call
/// and the body of a `POST`. Each is the type as serde reads it.
const TO_SERVER: &str = "toServer";

/// The definitions of what a server sends a client: the result of a call,
/// an event, an error and the body of a response. Each is the type as
/// serde writes it.
const FROM_SERVER: &str = "fromServer";

/// What the file says of itself.
const DESCRIPTION: &str = "The Ritornel contract as JSON Schema: every call, event, error and \
    route a client uses to talk to a server. Generated from the Rust types and the method table \
    in crates/ritornel-contract. Do not edit it: change those, then run `mise run contract`. \
    Fields are camelCase and enum values are snake_case. Instants are Unix milliseconds and \
    durations are milliseconds. Every integer fits in 53 bits, whatever its format says.";

/// Writes each description as its paragraphs, each on one line. schemars
/// takes one from a doc comment with the comment's line breaks, which say
/// only where the Rust source wraps.
#[derive(Debug, Clone)]
struct Unwrapped;

impl Transform for Unwrapped {
    fn transform(&mut self, schema: &mut Schema) {
        if let Some(Value::String(description)) = schema.get_mut("description") {
            *description = unwrapped(description);
        }
        transform_subschemas(self, schema);
    }
}

/// `text` with the lines of each paragraph joined by a space.
fn unwrapped(text: &str) -> String {
    let paragraphs: Vec<_> = text
        .split("\n\n")
        .map(|paragraph| {
            let lines: Vec<_> = paragraph.lines().map(str::trim).collect();
            lines.join(" ")
        })
        .collect();
    paragraphs.join("\n\n")
}

/// The definitions of both directions, as they are gathered.
struct Sides {
    to_server: SchemaGenerator,
    from_server: SchemaGenerator,
}

impl Sides {
    fn new() -> Self {
        let generator = |side: &str, contract| {
            SchemaSettings::draft2020_12()
                .with(|settings| {
                    settings.definitions_path = format!("/$defs/{side}/$defs").into();
                    settings.contract = contract;
                    settings.transforms.push(Box::new(Unwrapped));
                })
                .into_generator()
        };
        Self {
            to_server: generator(TO_SERVER, Contract::Deserialize),
            from_server: generator(FROM_SERVER, Contract::Serialize),
        }
    }
}

/// Adds a method's params and result to the definitions, and answers with a
/// reference to each.
type Define = fn(&mut Sides) -> (Schema, Schema);

/// The method table: each method's name, what its row says but its types,
/// and how to define those.
#[derive(Default)]
struct Table(Vec<(&'static str, Value, Define)>);

impl MethodVisitor for Table {
    fn visit<M: Method>(&mut self) {
        let kind = match M::KIND {
            MethodKind::Session => "session",
            MethodKind::Query => "query",
            MethodKind::Command => "command",
        };
        let on_satellite = match M::ON_SATELLITE {
            OnSatellite::Local => "local",
            OnSatellite::Forward => "forward",
            OnSatellite::Refused(_) => "refused",
        };
        let row = json!({
            "kind": kind,
            "needs": names(M::NEEDS),
            "linkOnly": M::LINK_ONLY,
            "linkAccess": M::LINK_ACCESS.as_str(),
            "playerRouted": M::PLAYER_ROUTED,
            "requiresHub": M::REQUIRES_HUB,
            "requiresCapability": M::REQUIRES_CAPABILITY.map(crate::Capability::as_str),
            "onSatellite": on_satellite,
            "since": M::SINCE,
        });
        self.0.push((M::NAME, row, |sides| {
            (
                sides.to_server.subschema_for::<M::Params>(),
                sides.from_server.subschema_for::<M::Result>(),
            )
        }));
    }
}

/// Permissions as they are written on the wire.
fn names(permissions: &'static [Permission]) -> Vec<&'static str> {
    permissions
        .iter()
        .map(|permission| permission.as_str())
        .collect()
}

/// Constants by the name each has in the file.
fn constants(constants: &[(&str, &str)]) -> Value {
    constants
        .iter()
        .map(|(name, value)| ((*name).to_owned(), json!(value)))
        .collect::<Map<_, _>>()
        .into()
}

/// `value` with the members of every object in the order of their names.
/// serde_json keeps them so unless its `preserve_order` feature is on,
/// which a crate built beside this one may turn on.
fn in_name_order(value: Value) -> Value {
    match value {
        Value::Object(members) => {
            let mut members: Vec<_> = members.into_iter().collect();
            members.sort_by(|(a, _), (b, _)| a.cmp(b));
            members
                .into_iter()
                .map(|(name, value)| (name, in_name_order(value)))
                .collect::<Map<_, _>>()
                .into()
        }
        Value::Array(values) => values.into_iter().map(in_name_order).collect(),
        value => value,
    }
}

/// `contract/contract.json`, whole, as a JSON value.
///
/// The same contract gives the same file on every machine and in every
/// build: the members of every object, the methods and a type's fields
/// among them, are in the order of their names, and nothing depends on the
/// time or the place. `backwards` defines the methods' types in the table's
/// order reversed, which a test uses to show that no name depends on the
/// order.
pub(super) fn document(backwards: bool) -> Value {
    document_for(backwards, |_| true)
}

/// Takes `null` from the schema of each member an object may leave out,
/// in `node` and in every schema within it. Only such a member's own
/// schema changes: an array's items that may be `null` stay so.
pub(super) fn without_optional_null(node: &mut Value) {
    let Some(fields) = node.as_object_mut() else {
        return;
    };
    let required = fields.get("required").cloned().unwrap_or_default();
    let required = |name: &str| {
        required
            .as_array()
            .is_some_and(|all| all.contains(&json!(name)))
    };
    for (key, value) in fields.iter_mut() {
        match (key.as_str(), value) {
            ("properties" | "$defs" | "patternProperties", Value::Object(members)) => {
                for (name, member) in members {
                    if key == "properties" && !required(name) {
                        not_null(member);
                    }
                    without_optional_null(member);
                }
            }
            ("oneOf" | "anyOf" | "allOf" | "prefixItems", Value::Array(items)) => {
                items.iter_mut().for_each(without_optional_null);
            }
            (
                "items" | "additionalProperties" | "not" | "if" | "then" | "else" | "contains",
                one,
            ) => {
                without_optional_null(one);
            }
            _ => {}
        }
    }
}

/// `schema` without `null`: `type: [T, "null"]` as `type: T`, and
/// `anyOf: [X, {type: "null"}]` as `X`, keeping what `schema` says beside.
fn not_null(schema: &mut Value) {
    let Some(fields) = schema.as_object_mut() else {
        return;
    };
    if let Some(Value::Array(types)) = fields.get_mut("type") {
        types.retain(|kind| kind != "null");
        if let [only] = types.as_slice() {
            fields["type"] = only.clone();
        }
    }
    if let Some(Value::Array(branches)) = fields.get_mut("anyOf") {
        branches.retain(|branch| *branch != json!({ "type": "null" }));
        if let [Value::Object(only)] = branches.as_slice() {
            let only = only.clone();
            fields.remove("anyOf");
            for (key, value) in only {
                fields.entry(key).or_insert(value);
            }
        }
    }
}

/// An open word list as Draft 2020-12 reads it: one of its words, or any
/// other string, which a newer peer may send. The words stay together in
/// the first of two branches, each with its description, for a generator,
/// and `x-ritornel-enum-class` says what the second does.
fn open_words(schema: &mut Value) {
    let Some(fields) = schema.as_object_mut() else {
        return;
    };
    let words = match (fields.get("enum"), fields.get("oneOf")) {
        (Some(Value::Array(words)), None) => words.iter().all(Value::is_string),
        (None, Some(Value::Array(arms))) => arms.iter().all(|arm| arm["const"].is_string()),
        _ => false,
    };
    if !words || fields.get("x-ritornel-enum-class") != Some(&json!("open")) {
        return;
    }
    let named: Map<_, _> = ["type", "enum", "oneOf"]
        .into_iter()
        .filter_map(|key| fields.remove_entry(key))
        .collect();
    fields.insert("anyOf".into(), json!([named, { "type": "string" }]));
}

/// Collect only the selected methods' types, alongside the event, error and HTTP roots.
pub(super) fn document_for(backwards: bool, include: impl Fn(&str) -> bool) -> Value {
    let mut table = Table::default();
    visit_methods(&mut table);
    let mut sides = Sides::new();

    if backwards {
        table.0.reverse();
    }
    let methods: Map<String, Value> = table
        .0
        .into_iter()
        .filter(|(name, _, _)| include(name))
        .map(|(name, mut row, define)| {
            let (params, result) = define(&mut sides);
            row["params"] = params.into();
            row["result"] = result.into();
            (name.to_owned(), row)
        })
        .collect();

    // What no method names: an event, an error, the body of a route, and
    // the receipt, which each command's result holds as fields of its own.
    let event = sides.from_server.subschema_for::<Event>();
    let error = sides.from_server.subschema_for::<RpcError>();
    // Keep these standalone roots in sync with `SUPPORT_ROOTS`.
    sides.from_server.subschema_for::<Receipt>();
    sides.from_server.subschema_for::<Topic>();
    sides.from_server.subschema_for::<Permission>();
    sides.from_server.subschema_for::<TokenRole>();
    sides.from_server.subschema_for::<PublicDescriptor>();
    sides.from_server.subschema_for::<route::Health>();
    sides.from_server.subschema_for::<SocketTicket>();
    sides.from_server.subschema_for::<LinkGranted>();
    sides.to_server.subschema_for::<LinkRequest>();

    let topics: Map<String, Value> = Topic::ALL
        .iter()
        .map(|topic| {
            let mut row = json!({
                "needsAny": names(topic.any_permission()),
                "perPlayer": topic.is_per_player(),
            });
            // One that every supported peer knows has no version to it.
            if topic.since() > MIN_CONTRACT_VERSION {
                row["since"] = json!(topic.since());
            }
            (topic.as_str().to_owned(), row)
        })
        .collect();
    let token_roles: Map<String, Value> = TokenRole::ALL
        .iter()
        .map(|role| (role.as_str().to_owned(), json!(names(role.permissions()))))
        .collect();
    let capability_info: Map<String, Value> = crate::Capability::ALL
        .iter()
        .map(|cap| {
            (
                cap.as_str().to_owned(),
                json!({
                    "since": cap.since(),
                    "forwarded": cap.is_forwarded(),
                }),
            )
        })
        .collect();

    let mut input = sides.to_server.take_definitions(true);
    deny_unknown_on_to_server(&mut input, STRICT_WITHIN_PARAMS);
    // A client passes over a word a newer server writes, and a server
    // refuses one it does not know in params.
    let mut output = sides.from_server.take_definitions(true);
    for name in OPEN_IN_ANSWERS {
        output[*name]["x-ritornel-enum-class"] = json!("open");
    }
    input.values_mut().for_each(open_words);
    output.values_mut().for_each(open_words);
    // A server leaves out a member it may, and never writes it as `null`.
    output.values_mut().for_each(without_optional_null);
    in_name_order(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "description": DESCRIPTION,
        "contractVersion": CONTRACT_VERSION,
        "minContractVersion": MIN_CONTRACT_VERSION,
        "routes": constants(ROUTES),
        "ticketParam": TICKET_PARAM,
        "nonceParam": NONCE_PARAM,
        "mediaTokenParam": MEDIA_TOKEN_PARAM,
        "capabilities": constants(CAPABILITIES),
        "capabilityInfo": capability_info,
        "eventMethod": EVENT_METHOD,
        "maxClientText": MAX_CLIENT_TEXT,
        "imageSizes": IMAGE_SIZES,
        "filterVersion": FILTER_VERSION,
        "permissions": names(Permission::ALL),
        "tokenRoles": token_roles,
        "methods": methods,
        "topics": topics,
        "event": event,
        "error": error,
        "$defs": {
            TO_SERVER: { "$defs": input },
            FROM_SERVER: { "$defs": output },
        },
    }))
}

#[test]
fn the_committed_json_schema_is_what_the_contract_generates() {
    let document = document(false);
    committed_is(
        "crates/ritornel-contract/src/request_shape_table.rs",
        &generate_shapes::generate(&document),
    );
    let doc = serde_json::to_string_pretty(&document).unwrap();
    committed_is(FILE, &format!("{doc}\n"));
}

/// schemars gives two types of one name a number each, in the order it
/// meets them, so a method added to the table could rename the types of
/// another. Every name here is one type's alone, and so stays.
#[test]
fn no_name_depends_on_the_order_the_types_are_met_in() {
    let written = |backwards| serde_json::to_string(&document(backwards)).unwrap();
    assert_eq!(written(false), written(true));
    let document = document(false);
    let settings: Vec<_> = definition(&document, FROM_SERVER, "")
        .as_object()
        .unwrap()
        .keys()
        .filter(|name| name.starts_with("Setting"))
        .collect();
    assert!(settings.contains(&&"Setting_of_boolean".to_owned()));
    assert!(settings.iter().all(|name| name.starts_with("Setting_of_")));
}

/// One direction's definition of `name`, or all of them for no name.
fn definition<'a>(document: &'a Value, side: &str, name: &str) -> &'a Value {
    let pointer = format!("/$defs/{side}/$defs/{name}");
    document
        .pointer(pointer.trim_end_matches('/'))
        .unwrap_or_else(|| panic!("{side} has no definition of {name}"))
}

/// Whether a definition's field must be there, and the field's schema.
fn field<'a>(definition: &'a Value, name: &str) -> (bool, &'a Value) {
    let required = definition["required"]
        .as_array()
        .is_some_and(|required| required.iter().any(|field| field == name));
    (required, &definition["properties"][name])
}

#[test]
fn every_reference_names_a_definition() {
    fn check(document: &Value, value: &Value, seen: &mut usize) {
        match value {
            Value::Object(members) => {
                for (key, value) in members {
                    match (key.as_str(), value) {
                        ("$ref", Value::String(reference)) => {
                            let pointer = reference.strip_prefix('#').unwrap();
                            assert!(document.pointer(pointer).is_some(), "{reference}");
                            *seen += 1;
                        }
                        _ => check(document, value, seen),
                    }
                }
            }
            Value::Array(values) => values.iter().for_each(|value| check(document, value, seen)),
            _ => {}
        }
    }
    let document = document(false);
    let mut seen = 0;
    check(&document, &document, &mut seen);
    // Two for each method, at least: the test is finding them.
    assert!(seen >= 2 * crate::METHODS.len());
}

#[test]
fn the_rows_follow_the_method_table_and_the_topics() {
    let document = document(false);
    let methods = document["methods"].as_object().unwrap();
    let names: Vec<_> = methods.keys().map(String::as_str).collect();
    let mut table: Vec<_> = crate::METHODS.iter().map(|method| method.name).collect();
    table.sort_unstable();
    assert_eq!(names, table);
    assert_eq!(
        methods["devices.addFolder"],
        json!({
            "kind": "command",
            "needs": ["library:write", "folders:manage"],
            "linkOnly": false,
            "linkAccess": "none",
            "playerRouted": false,
            "requiresHub": false,
            "requiresCapability": "devices",
            "onSatellite": "refused",
            "since": MIN_CONTRACT_VERSION,
            "params": { "$ref": "#/$defs/toServer/$defs/AddDeviceFolderParams" },
            "result": { "$ref": "#/$defs/fromServer/$defs/DeviceUpdated" },
        })
    );
    assert_eq!(methods["albums.list"]["onSatellite"], "forward");
    assert_eq!(methods["link.tracks"]["onSatellite"], "local");
    assert_eq!(methods["link.tracks"]["linkOnly"], true);
    let topics: Vec<_> = document["topics"].as_object().unwrap().keys().collect();
    let mut all: Vec<_> = Topic::ALL.iter().map(|topic| topic.as_str()).collect();
    all.sort_unstable();
    assert_eq!(topics, all);
    assert_eq!(
        document["topics"]["queue"],
        json!({ "needsAny": ["playback:control"], "perPlayer": true })
    );
}

/// What serde reads and what it writes, where the two differ or a type
/// says more than its fields do.
#[test]
fn each_direction_is_the_type_as_serde_has_it_that_way() {
    let document = document(false);

    // A field with a default may be left out of what a server reads.
    let sync = definition(&document, TO_SERVER, "DeviceSyncParams");
    let (required, begin_again) = field(sync, "beginAgain");
    assert!(!required);
    assert_eq!(begin_again["type"], "boolean");
    assert_eq!(begin_again["default"], false);
    assert!(field(sync, "planRevision").0);

    // A field that is told from one left out when it is `null` is both.
    let set = definition(&document, TO_SERVER, "SetDeviceParams");
    let (required, icon_key) = field(set, "iconKey");
    assert!(!required);
    assert_eq!(icon_key["type"], json!(["string", "null"]));

    // A field a server leaves out when it is nothing is not required of
    // what it writes, and one it always writes is.
    let player = definition(&document, FROM_SERVER, "PlayerInfo");
    let (required, fixed_volume) = field(player, "fixedVolume");
    assert!(!required);
    assert_eq!(fixed_volume["type"], "boolean");
    assert!(!field(player, "title").0);
    assert!(field(player, "name").0);

    // An enum flattened into a struct is the struct's fields and one of
    // the enum's variants.
    let item = definition(&document, FROM_SERVER, "TranscodeItem");
    assert!(field(item, "trackId").0);
    let outcomes: Vec<_> = item["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|variant| &variant["properties"]["type"]["const"])
        .collect();
    assert_eq!(outcomes, ["encoded", "passed_through", "blocked", "failed"]);
}

#[test]
fn the_members_of_an_object_are_in_the_order_of_their_names() {
    let ordered = in_name_order(json!({ "b": [{ "d": 1, "c": 2 }], "a": 3 }));
    assert_eq!(
        serde_json::to_string(&ordered).unwrap(),
        r#"{"a":3,"b":[{"c":2,"d":1}]}"#
    );
}

#[test]
fn a_description_is_its_paragraphs_each_on_one_line() {
    assert_eq!(
        unwrapped("One\nline.\n\nAnd\n  another."),
        "One line.\n\nAnd another."
    );
    let document = document(false);
    let described =
        definition(&document, FROM_SERVER, "RpcError")["properties"]["code"]["description"]
            .as_str()
            .unwrap();
    assert!(!described.contains('\n'), "{described}");
}

fn deny_unknown_on_to_server(defs: &mut Map<String, Value>, names: &[&str]) {
    fn mark(node: &mut Value) {
        let Some(obj) = node.as_object_mut() else {
            return;
        };
        if obj.get("type").and_then(Value::as_str) == Some("object") {
            obj.entry("additionalProperties".to_owned())
                .or_insert(Value::Bool(false));
        }
        for key in ["oneOf", "anyOf", "allOf"] {
            if let Some(Value::Array(items)) = obj.get_mut(key) {
                for item in items {
                    mark(item);
                }
            }
        }
    }

    for &name in names {
        if let Some(schema) = defs.get_mut(name) {
            mark(schema);
        }
    }
}

/// A field a client sends that its server does not know, however deep in
/// the params, is refused; the same type read from a stored row or from an
/// answer takes it.
#[test]
fn nested_params_refuse_unknown_fields_that_their_types_read_elsewhere() {
    use crate::{
        DeviceFormat, EditMetadataParams, HistoryRecentParams, SetDeviceParams,
        SetServerSettingsParams, SetTimeZonesParams,
    };
    fn reads<T: serde::de::DeserializeOwned>(value: &Value) -> bool {
        serde_json::from_value::<T>(value.clone()).is_ok()
    }
    /// `value` with a field no contract names, at `pointer`.
    fn unknown(value: &Value, pointer: &str) -> Value {
        let mut value = value.clone();
        let object = value.pointer_mut(pointer).and_then(Value::as_object_mut);
        object
            .unwrap()
            .insert("fromTheFuture".to_owned(), json!(true));
        value
    }
    let hex = "0123456789abcdef0123456789abcdef";
    let command = format!("command_{hex}");
    let format = json!({
        "type": "encode",
        "target": { "type": "mp3", "mode": { "type": "cbr", "bitrateKbps": 320 } },
    });
    let device =
        json!({ "commandId": command, "deviceId": format!("device_{hex}"), "format": format });
    let target = json!({ "type": "track", "trackId": format!("track_{hex}") });
    let edit = json!({ "commandId": command, "target": target, "field": "title", "value": "x" });
    let awake = json!({ "commandId": command, "awake": { "type": "while_active", "minutes": 5 } });
    let cursor = json!({ "playedAtMs": 1, "playId": format!("play_{hex}") });
    let recent = json!({ "before": cursor });
    let period = json!({ "zoneName": "Europe/London", "fromDate": "2020-01-01" });
    let zones = json!({ "commandId": command, "periods": [period] });
    let link = json!({
        "secret": "00",
        "serverId": format!("server_{hex}"),
        "name": "invented",
        "publicKey": "00",
        "proof": "00",
        "contractVersion": CONTRACT_VERSION,
        "minContractVersion": MIN_CONTRACT_VERSION,
    });
    assert!(reads::<SetServerSettingsParams>(&awake));
    assert!(!reads::<SetServerSettingsParams>(&unknown(
        &awake, "/awake"
    )));
    assert!(reads::<crate::Awake>(&unknown(&awake["awake"], "")));
    assert!(reads::<SetDeviceParams>(&device));
    for pointer in ["", "/target", "/target/mode"] {
        let sent = unknown(&device, &format!("/format{pointer}"));
        assert!(!reads::<SetDeviceParams>(&sent), "{pointer}");
        assert!(reads::<DeviceFormat>(&sent["format"]), "{pointer}");
    }
    // serde reads a numbered tag as a variant's index, past what a check of
    // the variant named would refuse.
    for pointer in ["/target", "/target/mode"] {
        let mut sent = unknown(&device, &format!("/format{pointer}"));
        *sent.pointer_mut(&format!("/format{pointer}/type")).unwrap() = json!(0);
        assert!(reads::<DeviceFormat>(&sent["format"]), "{pointer}");
        assert!(!reads::<SetDeviceParams>(&sent), "{pointer}");
    }
    let mut numbered = unknown(&awake, "/awake");
    numbered["awake"]["type"] = json!(0);
    assert!(!reads::<SetServerSettingsParams>(&numbered));
    assert!(reads::<EditMetadataParams>(&edit));
    assert!(!reads::<EditMetadataParams>(&unknown(&edit, "/target")));
    assert!(reads::<HistoryRecentParams>(&recent));
    assert!(!reads::<HistoryRecentParams>(&unknown(&recent, "/before")));
    assert!(reads::<crate::PlayCursor>(&unknown(&cursor, "")));
    assert!(reads::<SetTimeZonesParams>(&zones));
    assert!(!reads::<SetTimeZonesParams>(&unknown(&zones, "/periods/0")));
    assert!(reads::<crate::TimeZonePeriod>(&unknown(&period, "")));
    assert!(reads::<LinkRequest>(&link));
    assert!(!reads::<LinkRequest>(&unknown(&link, "")));
}

#[test]
fn to_server_strict_defs_reject_additional_properties_while_from_server_stays_tolerant() {
    let doc = document(false);
    for name in [
        "AlbumGetParams",
        "AlbumRef",
        "DiscManualMetadata",
        "DiscManualTrack",
        "Filter",
        "HandoffEntry",
        "HandoffSnapshot",
        "HistoryAlbumParams",
        "PlayContext",
        "Predicate",
        "Query",
        "Sort",
        "SyncRuleSpec",
    ] {
        let def = definition(&doc, TO_SERVER, name);
        let obj = def.as_object().unwrap();
        if let Some(variants) = obj.get("oneOf").and_then(Value::as_array) {
            for v in variants {
                assert_eq!(
                    v.get("additionalProperties"),
                    Some(&Value::Bool(false)),
                    "toServer/$defs/{name} variant missing additionalProperties: false: {v}"
                );
            }
        } else {
            assert_eq!(
                obj.get("additionalProperties"),
                Some(&Value::Bool(false)),
                "toServer/$defs/{name} missing additionalProperties: false: {def}"
            );
        }
    }
    for name in [
        "AlbumRef",
        "DiscManualMetadata",
        "DiscManualTrack",
        "PlayContext",
        "Predicate",
    ] {
        let def = definition(&doc, FROM_SERVER, name);
        if let Some(variants) = def.get("oneOf").and_then(Value::as_array) {
            for v in variants {
                assert_ne!(
                    v.get("additionalProperties"),
                    Some(&Value::Bool(false)),
                    "fromServer/$defs/{name} must remain tolerant: {v}"
                );
            }
        }
    }
}
