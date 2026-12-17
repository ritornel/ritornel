//! The contract as TypeScript: `contract/contract.ts` at the repository
//! root, which a client written in TypeScript is typed by. A test here fails
//! when that file and the Rust types disagree, so CI catches a contract that
//! changed without its TypeScript. See "Schema definition and code
//! generation" in docs/internals/contract.md.
//!
//! To write the file again after changing a wire type or the method table:
//! `mise run contract`.
//!
//! Nothing here lists the methods or the wire types. The methods come from
//! [`visit_methods`], and a wire type is written because a method, an event,
//! an error or a route's body uses it. ts-rs writes each type from its serde
//! attributes, and is built only for this crate's tests. Three things it
//! cannot take from them are settled here and in the types:
//!
//! - A 64-bit integer would be a `bigint`. Every integer of the contract
//!   fits in 53 bits, so [`config`] makes each a `number`.
//! - An `Option` that serde omits when empty needs an optional property
//!   in TypeScript. The wire types mark it with `ts(optional)` on the field
//!   or `ts(optional_fields)` on a container whose options all omit `None`.
//! - A frame is written by hand in `frame.rs`, so its types live in
//!   [`FRAMES`] (`ts-frames.ts`). The runtime compatibility helpers live in
//!   [`SUPPORT`] (`ts-support.ts`), last, after [`HELPERS`]: they are a
//!   client's code, not the wire, and [`wire_digest`] stops before them.

use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use serde_json::Value;
use ts_rs::{Config, TS, TypeVisitor};

use crate::methods::{Method, MethodKind, MethodVisitor, OnSatellite, visit_methods};
use crate::{
    CONTRACT_VERSION, EVENT_METHOD, Event, FILTER_VERSION, IMAGE_SIZES, MAX_CLIENT_TEXT,
    MEDIA_TOKEN_PARAM, MIN_CONTRACT_VERSION, NONCE_PARAM, Permission, PublicDescriptor, Receipt,
    RpcError, SocketTicket, TICKET_PARAM, TokenRole, Topic, capability, route,
};

/// The file, from the repository root.
const FILE: &str = "contract/contract.ts";

/// The environment variable that makes the test write the file instead of
/// comparing it. It is the one the schema snapshots use.
const BLESS: &str = "RITORNEL_BLESS";

/// The routes, by the name each has in `ROUTES`. A route added to
/// [`route`] is added here.
pub(super) const ROUTES: &[(&str, &str)] = &[
    ("ws", route::WS),
    ("ticket", route::TICKET),
    ("descriptor", route::DESCRIPTOR),
    ("health", route::HEALTH),
    ("images", route::IMAGES),
    ("link", route::LINK),
    ("audio", route::AUDIO),
    ("cacheDerivative", route::CACHE_DERIVATIVE),
];

/// The capability flags, by the name each has in `CAPABILITIES`. A flag
/// added to [`capability`] is added here.
pub(super) const CAPABILITIES: &[(&str, &str)] = &[
    ("link", capability::LINK),
    ("playback", capability::PLAYBACK),
    ("players", capability::PLAYERS),
    ("devices", capability::DEVICES),
    ("curationLookup", capability::CURATION_LOOKUP),
    ("lastfm", capability::LASTFM),
];

const HEADER: &str = "\
// The Ritornel contract as TypeScript: every call, event, error and route a
// client uses to talk to a server.
//
// Generated from the Rust types and the method table in
// crates/ritornel-contract. Do not edit it: change those, then run
// `mise run contract`.
//
// Fields are camelCase and enum values are snake_case. An ID is an opaque
// string. Instants are Unix milliseconds and durations are milliseconds.
// Every integer fits in 53 bits, so each is a `number`.
";

/// The hand-written TypeScript frames. `frame.rs` reads and writes frames by
/// hand, so their types are written by hand too.
const FRAMES: &str = include_str!("ts-frames.ts");

/// The hand-written helpers a client runs: `contractsCompatible`, `can`,
/// `canFeature`, `knownEvent`, `known` and `applyServersEvent`.
const SUPPORT: &str = include_str!("ts-support.ts");

/// The line [`SUPPORT`] follows, where the wire ends.
const HELPERS: &str = "// The helpers a client runs, on the wire above. They are not the wire.\n";

/// A hand-written file as it is generated, whatever the checkout's line ends.
fn lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// How ts-rs writes a type. Every integer of the contract fits in 53 bits,
/// so the 64-bit ones are a `number` and never a `bigint`.
fn config() -> Config {
    Config::new().with_large_int("number")
}

/// Text as a TypeScript string literal. A JSON string is one.
fn quoted(text: &str) -> String {
    serde_json::to_string(text).unwrap()
}

/// The declaration of every type that is visited, and of every type those
/// are made of, by its name in TypeScript.
struct Declarations {
    config: Config,
    seen: HashSet<TypeId>,
    by_name: BTreeMap<String, String>,
}

impl TypeVisitor for Declarations {
    fn visit<T: TS + 'static + ?Sized>(&mut self) {
        // What has nowhere to be exported to has no declaration: a string,
        // a number or an array is written where it is used.
        if T::output_path().is_none() || !self.seen.insert(TypeId::of::<T>()) {
            return;
        }
        let name = T::ident(&self.config);
        let declaration = declaration::<T>(&self.config);
        // Two Rust types may share a declaration: ts-rs writes a JSON value
        // through a type of its own. Sharing a name and not the
        // declaration is two types where one file has room for one.
        if let Some(declared) = self.by_name.get(&name) {
            assert!(
                *declared == declaration,
                "two Rust types are both named {name} in TypeScript, and they differ: rename one"
            );
        }
        self.by_name.insert(name, declaration);
        T::visit_dependencies(self);
        // ts-rs writes the declaration from the type without its generics,
        // which `ts(concrete)` makes of other types: they are declared too.
        T::WithoutGenerics::visit_dependencies(self);
    }
}

/// One type's declaration with its documentation, as ts-rs writes it and
/// laid out one field to a line.
///
/// ts-rs puts a struct's fields on one line, with each field's
/// documentation flush left above it. Only white space is changed here:
/// the fields are indented, the closing brace gets a line of its own, and
/// no line ends in a space.
fn declaration<T: TS + ?Sized>(config: &Config) -> String {
    let written = T::decl(config);
    let (body, closing) = match written.strip_suffix(", };") {
        Some(body) => (body, ",\n};\n"),
        None => (written.as_str(), "\n"),
    };
    let mut text = T::docs().unwrap_or_default();
    text.push_str("export ");
    for (index, line) in body.lines().enumerate() {
        if index > 0 {
            text.push_str("\n  ");
        }
        text.push_str(line.trim_end());
    }
    text.push_str(closing);
    text
}

/// One row of the method table, with its types by their TypeScript names.
struct Row {
    name: &'static str,
    kind: MethodKind,
    needs: &'static [Permission],
    link_only: bool,
    link_access: crate::LinkAccess,
    player_routed: bool,
    requires_hub: bool,
    requires_capability: Option<crate::Capability>,
    on_satellite: OnSatellite,
    since: u32,
    params: String,
    result: String,
}

/// Reads the method table: a row for each method, and a declaration for
/// each type a method uses.
struct Table {
    declarations: Declarations,
    rows: Vec<Row>,
}

impl MethodVisitor for Table {
    fn visit<M: Method>(&mut self) {
        self.declarations.visit::<M::Params>();
        self.declarations.visit::<M::Result>();
        self.rows.push(Row {
            name: M::NAME,
            kind: M::KIND,
            needs: M::NEEDS,
            link_only: M::LINK_ONLY,
            link_access: M::LINK_ACCESS,
            player_routed: M::PLAYER_ROUTED,
            requires_hub: M::REQUIRES_HUB,
            requires_capability: M::REQUIRES_CAPABILITY,
            on_satellite: M::ON_SATELLITE,
            since: M::SINCE,
            params: M::Params::name(&self.declarations.config),
            result: M::Result::name(&self.declarations.config),
        });
    }
}

/// `contract/contract.ts`, whole.
///
/// The same contract gives the same bytes on every machine: the methods
/// are in the table's order, the types are in the order of their names,
/// and nothing depends on the time or the place.
pub(super) fn generate() -> String {
    let mut table = Table {
        declarations: Declarations {
            config: config(),
            seen: HashSet::new(),
            by_name: BTreeMap::new(),
        },
        rows: Vec::new(),
    };
    visit_methods(&mut table);
    let Table {
        mut declarations,
        rows,
    } = table;
    // What no method names: an event, an error, the body of a route, and
    // the receipt, which each command's result holds as fields of its own.
    declarations.visit::<Receipt>();
    declarations.visit::<Event>();
    declarations.visit::<Topic>();
    declarations.visit::<Permission>();
    declarations.visit::<TokenRole>();
    declarations.visit::<RpcError>();
    declarations.visit::<crate::ErrorReason>();
    declarations.visit::<PublicDescriptor>();
    declarations.visit::<route::Health>();
    declarations.visit::<SocketTicket>();
    declarations.visit::<crate::LinkRequest>();
    declarations.visit::<crate::LinkGranted>();

    // `TOPICS` and the event map are written from `Topic::ALL`, and the
    // types `Topic` and `Event` from the enums. They must agree: the map
    // takes each topic's events out of `Event` by its tag, and a topic with
    // no events would come out as `never` and say nothing.
    let topics: Vec<String> = Topic::ALL
        .iter()
        .map(|topic| quoted(topic.as_str()))
        .collect();
    let topic = format!("export type Topic = {};\n", topics.join(" | "));
    assert!(
        declarations.by_name["Topic"].ends_with(&topic),
        "Topic::ALL is not every topic, or ts-rs no longer writes them as `{topic}`"
    );
    for topic in &topics {
        let tag = format!("\"topic\": {topic}");
        assert!(
            declarations.by_name["Event"].contains(&tag),
            "the topic {topic} has no variant in Event, or ts-rs no longer writes one as {{ {tag} }}"
        );
    }

    let constants = |constants: &[(&str, &str)]| -> String {
        constants
            .iter()
            .map(|(name, value)| format!("  {name}: {},\n", quoted(value)))
            .collect()
    };
    let kind = |kind| match kind {
        MethodKind::Session => "session",
        MethodKind::Query => "query",
        MethodKind::Command => "command",
    };
    let on_satellite = |place| match place {
        OnSatellite::Local => "local",
        OnSatellite::Forward => "forward",
        OnSatellite::Refused(_) => "refused",
    };
    let methods: String = rows
        .iter()
        .map(|row| {
            let (name, kind, place) = (
                quoted(row.name),
                quoted(kind(row.kind)),
                quoted(on_satellite(row.on_satellite)),
            );
            let needs: String = row
                .needs
                .iter()
                .map(|p| quoted(p.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            let link_only = row.link_only;
            let link_access = quoted(row.link_access.as_str());
            let player_routed = row.player_routed;
            let requires_hub = row.requires_hub;
            let requires_capability = row
                .requires_capability
                .map_or_else(|| "null".to_owned(), |cap| quoted(cap.as_str()));
            let since = row.since;
            format!(
                "  {name}: {{ kind: {kind}, needs: [{needs}], linkOnly: {link_only}, linkAccess: {link_access}, playerRouted: {player_routed}, requiresHub: {requires_hub}, requiresCapability: {requires_capability}, onSatellite: {place}, since: {since} }},\n"
            )
        })
        .collect();
    let capability_info: String = crate::Capability::ALL
        .iter()
        .map(|cap| {
            format!(
                "  {}: {{ since: {}, forwarded: {} }},\n",
                quoted(cap.as_str()),
                cap.since(),
                cap.is_forwarded()
            )
        })
        .collect();
    let permissions_const: String = Permission::ALL
        .iter()
        .map(|p| quoted(p.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let roles_const: String = TokenRole::ALL
        .iter()
        .map(|r| {
            let perms: String = r
                .permissions()
                .iter()
                .map(|p| quoted(p.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            format!("  {}: [{perms}],\n", quoted(r.as_str()))
        })
        .collect();
    let method_map: String = rows
        .iter()
        .map(|row| {
            let (name, params, result) = (quoted(row.name), &row.params, &row.result);
            format!("  {name}: {{ params: {params}; result: {result} }};\n")
        })
        .collect();
    let event_map: String = topics
        .iter()
        .map(|topic| format!("  {topic}: Extract<Event, {{ topic: {topic} }}>;\n"))
        .collect();

    let mut text = format!(
        "{HEADER}
/** The version of the contract these types are. */
export const CONTRACT_VERSION = {CONTRACT_VERSION};

/** The oldest contract version this build accepts from a peer. */
export const MIN_CONTRACT_VERSION = {MIN_CONTRACT_VERSION};

/** The HTTP routes. Each is a `GET` but `ticket` and `link`, which are `POST`s. */
export const ROUTES = {{
{routes}}} as const;

/**
 * The name of the query parameter that carries a ticket on the socket's
 * route.
 */
export const TICKET_PARAM = {ticket_param};

/** The name of the query parameter that carries a nonce on the descriptor route. */
export const NONCE_PARAM = {nonce_param};

/** The capability flags a server may list in its descriptor. */
export const CAPABILITIES = {{
{capabilities}}} as const;

/** A known capability flag from {{@link CAPABILITIES}}. */
export type Capability = (typeof CAPABILITIES)[keyof typeof CAPABILITIES];

/** Version floor and hub-forwarding metadata for each capability flag. */
export const CAPABILITY_INFO = {{
{capability_info}}} as const;

/** The method of every event notification. */
export const EVENT_METHOD = {event_method};

/** The longest a client's name or version may be, in characters. */
export const MAX_CLIENT_TEXT = {MAX_CLIENT_TEXT};

/**
 * The name of the query parameter that carries a media token on a media
 * route.
 */
export const MEDIA_TOKEN_PARAM = {media_token_param};

/**
 * The sizes a cover is served at, in pixels on its longer side. The
 * descriptor lists the ones a server serves.
 */
export const IMAGE_SIZES = [{image_sizes}] as const;

/** The version of the filter language a filter is written in. */
export const FILTER_VERSION = {FILTER_VERSION};

/** Every permission a token may hold, in canonical order. */
export const PERMISSIONS = [{permissions_const}] as const;

/** Default permission sets for each named token role. */
export const TOKEN_ROLES = {{
{roles_const}}} as const;

/**
 * Every method, in the order of the method table: what kind of call it is,
 * which permissions it needs, whether it is restricted to link sessions,
 * where a satellite answers it, and the contract version it was added in.
 */
export const METHODS = {{
{methods}}} as const;

/** Every topic a client can subscribe to. */
export const TOPICS = [{topics}] as const;

/** The params and the result of each method. */
export type MethodMap = {{
{method_map}}};

/** The name of a method. */
export type MethodName = keyof MethodMap;

/**
 * What an event on each topic carries: the params of its notification. Its
 * keys are the topics, as `Topic` is.
 */
export type EventMap = {{
{event_map}}};
{frames}",
        routes = constants(ROUTES),
        capabilities = constants(CAPABILITIES),
        event_method = quoted(EVENT_METHOD),
        ticket_param = quoted(TICKET_PARAM),
        nonce_param = quoted(NONCE_PARAM),
        media_token_param = quoted(MEDIA_TOKEN_PARAM),
        image_sizes = IMAGE_SIZES
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", "),
        topics = topics.join(", "),
        frames = lf(FRAMES),
    );
    for declaration in declarations.by_name.values() {
        text.push('\n');
        text.push_str(declaration);
    }
    text.push_str(&open_tags());
    text.push('\n');
    text.push_str(HELPERS);
    text.push('\n');
    let predicates: BTreeMap<_, _> = crate::ListSupport::all()
        .into_iter()
        .map(|list| {
            let conditions: Vec<_> = list.predicates.iter().map(|p| (p, p.since())).collect();
            (
                list.kind.as_str().to_owned(),
                serde_json::to_value(conditions).unwrap(),
            )
        })
        .collect();
    text.push_str("const listPredicates: Record<string, [PredicateName, number][]> = ");
    text.push_str(&serde_json::to_string(&predicates).unwrap());
    text.push_str(";\n\n");
    text.push_str(&lf(SUPPORT));
    text
}

/// What this version reads of each tagged union a server writes as an
/// `OpenValue`, by the union's name: what `known` in [`SUPPORT`] checks a
/// value against.
fn open_tags() -> String {
    fn held<'a>(node: &'a Value, found: &mut BTreeSet<&'a str>) {
        let known = crate::json_schema::open_value(node).and_then(|known| known["$ref"].as_str());
        found.extend(known.and_then(|reference| reference.rsplit('/').next()));
        match node {
            Value::Object(members) => members.values().for_each(|member| held(member, found)),
            Value::Array(items) => items.iter().for_each(|item| held(item, found)),
            _ => {}
        }
    }
    let document = crate::json_schema::document(false);
    let answers = &document["$defs"]["fromServer"]["$defs"];
    let mut names = BTreeSet::new();
    held(answers, &mut names);
    let tagged: Vec<(&str, String)> = names
        .into_iter()
        .filter_map(|name| Some((name, tag_tree(answers, name, &mut Vec::new())?)))
        .collect();
    let trees: String = tagged
        .iter()
        .map(|(name, tree)| format!("  {name}: {tree},\n"))
        .collect();
    let types: String = tagged
        .iter()
        .map(|(name, _)| {
            format!("  readonly {name}: {{ readonly [K in {name}[\"type\"]]: object }};\n")
        })
        .collect();
    format!(
        "
/**
 * What this version reads of each tagged union a server writes as an
 * `OpenValue`: each `type` it knows, with what it knows of each required
 * member that is itself a tagged union, or a closed list of words. What
 * `known` checks a value against.
 */
export const OPEN_TAGS = {{
{trees}}} as const satisfies {{
{types}}};
"
    )
}

/// A tagged union of `answers` as `known` checks it: `{ tag: { member: … } }`
/// for each of its tags, where each required member that is itself a tagged
/// union is the same again, and one that is a closed list of words is the
/// list. `None` for a schema that is no tagged union, or one already being
/// written above it.
fn tag_tree(answers: &Value, name: &str, within: &mut Vec<String>) -> Option<String> {
    let variants = answers[name]["oneOf"].as_array()?;
    if within.iter().any(|outer| outer == name) {
        return None;
    }
    within.push(name.to_owned());
    let arms: Option<Vec<String>> = variants
        .iter()
        .map(|variant| {
            let tag = variant["properties"]["type"]["const"].as_str()?;
            let required = variant["required"].as_array().into_iter().flatten();
            let members: Vec<String> = required
                .filter_map(Value::as_str)
                .filter_map(|member| {
                    let reference = variant["properties"][member]["$ref"].as_str()?;
                    let held = reference.rsplit('/').next()?;
                    let inner =
                        closed_words(&answers[held]).or_else(|| tag_tree(answers, held, within))?;
                    Some(format!("{member}: {inner}"))
                })
                .collect();
            Some(match members.as_slice() {
                [] => format!("{}: {{}}", quoted(tag)),
                _ => format!("{}: {{ {} }}", quoted(tag), members.join(", ")),
            })
        })
        .collect();
    within.pop();
    Some(format!("{{ {} }}", arms?.join(", ")))
}

/// A closed list of words as TypeScript, or `None` for any other schema.
fn closed_words(schema: &Value) -> Option<String> {
    if schema["x-ritornel-enum-class"] == "open" {
        return None;
    }
    let words: Option<Vec<String>> = match schema["enum"].as_array() {
        Some(words) => words.iter().map(|word| word.as_str().map(quoted)).collect(),
        None => schema["oneOf"]
            .as_array()?
            .iter()
            .map(|arm| arm["const"].as_str().map(quoted))
            .collect(),
    };
    Some(format!("[{}]", words?.join(", ")))
}

/// Holds the committed `file`, from the repository root, to what the
/// contract generates, or writes it when [`BLESS`] is set.
pub(super) fn committed_is(file: &str, produced: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(file);
    if std::env::var_os(BLESS).is_some() {
        std::fs::write(&path, produced).unwrap();
        return;
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    if committed != produced {
        let line = committed
            .lines()
            .zip(produced.lines())
            .position(|(committed, produced)| committed != produced)
            .unwrap_or_else(|| committed.lines().count().min(produced.lines().count()));
        panic!(
            "{file} is not what the contract generates; they first differ at line {}.\n\
             If the Rust types are right, run `mise run contract` and commit the result.",
            line + 1
        );
    }
}

#[test]
fn the_committed_typescript_is_what_the_contract_generates() {
    committed_is(FILE, &generate());
}

/// The contract's version and the digest of the wire it was set for,
/// committed beside `contract.ts`. `scripts/check-contract.py` compares it
/// with main's: a wire that differs from main's is one version above it.
const VERSION_FILE: &str = "contract/contract.version";

/// A digest of the wire as `contract.ts` writes it: FNV-1a, 64 bits, of its
/// words up to [`HELPERS`], leaving out the version's line and the comments.
/// It only has to change when the wire does, and neither a comment, nor
/// where a comment moves the line breaks, nor a client's helper code is the
/// wire.
fn wire_digest(text: &str) -> String {
    let text = text.split_once(HELPERS).map_or(text, |(wire, _)| wire);
    let comment = |line: &str| {
        let line = line.trim_start();
        line.starts_with("//") || line.starts_with("/*") || line.starts_with('*')
    };
    let mut digest: u64 = 0xcbf2_9ce4_8422_2325;
    let words = text
        .lines()
        .filter(|line| !line.starts_with("export const CONTRACT_VERSION = ") && !comment(line))
        .flat_map(str::split_whitespace);
    for word in words {
        for byte in word.bytes().chain(std::iter::once(b' ')) {
            digest ^= u64::from(byte);
            digest = digest.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{digest:016x}")
}

/// `contract.version`'s text for this version and wire.
fn version_file(digest: &str) -> String {
    format!(
        "# The contract version, and a digest of the wire it was set for. Written by\n\
         # `mise run contract`. scripts/check-contract.py refuses a wire that differs\n\
         # from main's under main's version: raise CONTRACT_VERSION, once, for it.\n\
         version {CONTRACT_VERSION}\ndigest {digest}\n"
    )
}

/// Whether the version changed with the wire is checked against main's, by
/// `scripts/check-contract.py`; here, that the file is this build's.
#[test]
fn the_version_file_is_this_builds_version_and_wire() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(VERSION_FILE);
    let digest = wire_digest(&generate());
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    let field = |name: &str| {
        committed
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
            .map(str::to_owned)
    };
    let (version, recorded) = (field("version"), field("digest"));
    let same_version = version.as_deref() == Some(CONTRACT_VERSION.to_string().as_str());
    let same_wire = recorded.as_deref() == Some(digest.as_str());
    if std::env::var_os(BLESS).is_some() {
        std::fs::write(&path, version_file(&digest)).unwrap();
        return;
    }
    assert!(
        same_version && same_wire,
        "{VERSION_FILE} is not this version and wire: run `mise run contract` and commit the result"
    );
}

#[test]
fn the_wire_digest_holds_the_frames_and_not_the_helpers() {
    let text = generate();
    let request_id = "export type RequestId = number | string;";
    let (wire, helpers) = text.split_once(HELPERS).unwrap();
    assert!(wire.contains(request_id) && helpers.contains("export function can("));
    let other_id = text.replace(request_id, "export type RequestId = string;");
    assert_ne!(wire_digest(&text), wire_digest(&other_id));
    let other_helper = text.replace("export function can(", "export function may(");
    assert_eq!(wire_digest(&text), wire_digest(&other_helper));
}

#[test]
fn the_wire_digest_follows_the_text_and_not_the_version() {
    let text = generate().split_once(HELPERS).unwrap().0.to_owned();
    assert_eq!(wire_digest(&text), wire_digest(&text));
    assert_ne!(
        wire_digest(&text),
        wire_digest(&format!("{text}export const MORE = 1;\n"))
    );
    assert_eq!(
        wire_digest(&text),
        wire_digest(&format!("{text}/** A comment. */\n"))
    );
    let other = text.replace(
        &format!("export const CONTRACT_VERSION = {CONTRACT_VERSION};"),
        "export const CONTRACT_VERSION = 999999;",
    );
    assert_eq!(wire_digest(&text), wire_digest(&other));
    // A field given a comment is put on a line of its own.
    let commented = text.replace(
        "export type Dismissed = { record: HealthReport,",
        "export type Dismissed = {\n/**\n * The record.\n */\nrecord: HealthReport,",
    );
    assert_ne!(text, commented);
    assert_eq!(wire_digest(&text), wire_digest(&commented));
}

#[test]
fn every_integer_is_a_number() {
    let text = generate();
    assert!(!text.contains("bigint"));
    // The 64-bit fields there are today.
    for field in [
        "maxMessageBytes: number",
        "dataBytes?: number",
        "serverSchema: number",
        "librarySchema?: number",
        "revision: number",
        "libraryRevision?: number",
    ] {
        assert!(text.contains(field), "{field}");
    }
}

#[test]
fn an_id_is_a_string_and_a_field_left_out_is_optional_and_never_null() {
    let text = generate();
    assert!(text.contains("  serverId: `server_${string}`,\n"));
    assert!(text.contains("  dataBytes?: number,\n"));
}

#[test]
fn the_maps_follow_the_method_table_and_the_topics() {
    let text = generate();
    for method in crate::METHODS {
        let row = format!(
            "  \"{}\": {{ params: {}; result: {} }};\n",
            method.name, method.params, method.result
        );
        assert!(text.contains(&row), "{row}");
    }
    assert!(text.contains(&format!(
        "  \"server.status\": {{ kind: \"query\", needs: [\"status:read\"], linkOnly: false, linkAccess: \"none\", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: \"local\", since: {MIN_CONTRACT_VERSION} }},\n"
    )));
    assert!(text.contains(&format!(
        "  \"library.create\": {{ kind: \"command\", needs: [\"server:manage\"], linkOnly: false, linkAccess: \"none\", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: \"refused\", since: {MIN_CONTRACT_VERSION} }},\n"
    )));
    assert!(text.contains(&format!(
        "  \"link.invite\": {{ kind: \"session\", needs: [\"access:manage\"], linkOnly: false, linkAccess: \"none\", playerRouted: false, requiresHub: true, requiresCapability: null, onSatellite: \"local\", since: {MIN_CONTRACT_VERSION} }},\n"
    )));
    assert!(text.contains(&format!(
        "  \"link.tracks\": {{ kind: \"query\", needs: [\"library:read\"], linkOnly: true, \
         linkAccess: \"satellite_to_hub\", playerRouted: false, requiresHub: false, \
         requiresCapability: null, onSatellite: \"local\", since: {MIN_CONTRACT_VERSION} }},\n"
    )));
    assert!(text.contains(&format!(
        "  \"link.handoff\": {{ kind: \"session\", needs: [\"playback:control\"], linkOnly: true, linkAccess: \"hub_to_satellite\", playerRouted: false, requiresHub: false, requiresCapability: \"playback\", onSatellite: \"local\", since: {MIN_CONTRACT_VERSION} }},\n"
    )));
    assert!(text.contains(&format!(
        "  \"playback.get\": {{ kind: \"query\", needs: [\"playback:control\"], linkOnly: false, linkAccess: \"bidirectional\", playerRouted: true, requiresHub: false, requiresCapability: \"playback\", onSatellite: \"local\", since: {MIN_CONTRACT_VERSION} }},\n"
    )));
    assert!(text.contains(&format!(
        "  \"lastfm.signInStart\": {{ kind: \"session\", needs: [\"services:connect\"], linkOnly: false, linkAccess: \"none\", playerRouted: false, requiresHub: false, requiresCapability: \"lastfm\", onSatellite: \"refused\", since: {MIN_CONTRACT_VERSION} }},\n"
    )));
    assert!(text.contains(&format!(
        "export const MIN_CONTRACT_VERSION = {MIN_CONTRACT_VERSION};\n"
    )));
    assert!(text.contains("export const NONCE_PARAM = \"nonce\";\n"));
    assert!(text.contains("export function can("));
    assert!(text.contains("export function canFeature("));
    assert!(text.contains("  \"servers\": Extract<Event, { topic: \"servers\" }>;\n"));
    assert!(text.contains("  \"jobs\": Extract<Event, { topic: \"jobs\" }>;\n"));
    assert!(text.contains(
        "export const TOPICS = [\"servers\", \"players\", \"jobs\", \"library\", \"playback\", \
         \"progress\", \"queue\", \"devices\"] as const;\n"
    ));
    assert!(text.contains("export type ListParams = {"));
    let list_params = text.split("export type ListParams = {").nth(1).unwrap();
    let list_params_body = list_params.split("};").next().unwrap();
    assert!(
        list_params_body.contains("  offset?: number,"),
        "ListParams.offset must be optional in TypeScript:\n{list_params_body}"
    );
    let library_event = text.split("export type LibraryEvent = {").nth(1).unwrap();
    let library_event_body = library_event.split("};").next().unwrap();
    assert!(
        library_event_body.contains("  catalogRevision: number,"),
        "LibraryEvent.catalogRevision missing:\n{library_event_body}"
    );
}

#[test]
fn the_ticket_has_its_route_its_parameter_and_its_type() {
    let text = generate();
    assert!(text.contains("  ticket: \"/v1/ticket\",\n"));
    assert!(text.contains("export const TICKET_PARAM = \"ticket\";\n"));
    assert!(text.contains("export type SocketTicket = {\n"));
    assert!(text.contains("  expiresInMs: number,\n"));
}

#[test]
fn the_frame_types_have_the_members_a_frame_is_written_with() {
    use serde_json::{Value, json};

    use crate::{ErrorCode, Frame, Notification, Request, RequestId, Response};

    /// The members of the frame type `name` that ends at `end`, one
    /// alternative at a time.
    fn alternatives(name: &str, end: &str) -> Vec<String> {
        let frames = lf(FRAMES);
        let start = frames.find(&format!("export type {name}")).unwrap();
        let (declaration, _) = frames[start..].split_once(end).unwrap();
        declaration
            .lines()
            .filter(|line| line.contains("jsonrpc: \"2.0\";"))
            .map(str::to_owned)
            .collect()
    }

    /// Whether the frame type has an alternative with exactly the members
    /// the frame was written with, leaving out those it declares `never`.
    fn written_as(frame: &Frame, name: &str, end: &str) {
        let Value::Object(wire) = serde_json::from_str(&frame.encode()).unwrap() else {
            panic!("a frame is an object");
        };
        let wire: Vec<_> = wire.keys().map(String::as_str).collect();
        let fits = alternatives(name, end).iter().any(|alternative| {
            let members: Vec<_> = alternative
                .split([' ', '{'])
                .filter_map(|word| word.strip_suffix(':'))
                .filter(|member| member.chars().all(char::is_alphanumeric))
                .collect();
            members.len() == wire.len() && wire.iter().all(|member| members.contains(member))
        });
        assert!(fits, "{name} has no alternative with the members {wire:?}");
    }

    let id = RequestId::Number(1);
    written_as(
        &Frame::Request(Request {
            id: id.clone(),
            method: "servers.list".to_owned(),
            params: Some(json!({})),
        }),
        "RequestFrame",
        "}[M];",
    );
    written_as(
        &Frame::Response(Response {
            id: Some(id),
            outcome: Ok(json!({})),
        }),
        "ResponseFrame",
        "\n\n",
    );
    written_as(
        &Frame::Response(Response {
            id: None,
            outcome: Err(RpcError::new(ErrorCode::Internal, "")),
        }),
        "ResponseFrame",
        "\n\n",
    );
    written_as(
        &Frame::Notification(Notification {
            method: EVENT_METHOD.to_owned(),
            params: Some(json!({})),
        }),
        "EventFrame",
        "\n\n",
    );
}
