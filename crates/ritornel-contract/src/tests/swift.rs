use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use serde_json::{Map, Value, json};

use crate::{json_schema, typescript::committed_is};

fn listener(name: &str) -> bool {
    !name.starts_with("ops.")
}

pub(super) fn generate() -> String {
    render(&json_schema::document_for(false, listener))
}

fn object(value: &Value) -> &Map<String, Value> {
    value.as_object().unwrap()
}

fn ident(name: &str) -> String {
    const KEYWORDS: &str =
        "Protocol Self Type _ __consuming __owned __shared actor any as assignment associatedtype
            associativity async await borrowing break case catch class consume consuming continue
            convenience copy default defer deinit didSet discard distributed do dynamic dynamicType
            each else enum extension fallthrough false fileprivate final for func get guard
            higherThan if import in indirect infix init inout internal is isolated lazy left let
            lowerThan macro mutating nil noncopyable none nonisolated nonmutating open operator
            optional override package postfix precedence precedencegroup prefix private protocol
            public reasync repeat required rethrows return right safe self sending set setter some
            static struct subscript super switch throw throws true try typealias unowned unsafe var
            weak where while willSet yield yielding yields";
    let mut name = name.replace(|c: char| !c.is_ascii_alphanumeric() && c != '_', "_");
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        name.insert(0, '_');
    }
    if KEYWORDS.split_ascii_whitespace().any(|k| k == name) {
        format!("`{name}`")
    } else {
        name
    }
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |c| {
        c.to_ascii_uppercase().to_string() + chars.as_str()
    })
}

fn case_name(raw: &str, used: &mut BTreeSet<String>) -> String {
    let mut words = raw
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty());
    let mut name = words.next().expect("empty enum case").to_owned();
    for word in words {
        name.push_str(&capitalize(word));
    }
    let id = ident(&name);
    assert!(
        used.insert(id.clone()),
        "duplicate Swift enum case {raw} ({id})"
    );
    id
}

fn strings(values: &Value) -> String {
    let values: Vec<_> = values
        .as_array()
        .unwrap()
        .iter()
        .map(Value::to_string)
        .collect();
    format!("[{}]", values.join(", "))
}

fn constants(doc: &Value, out: &mut String) {
    let version = &doc["contractVersion"];
    let floor = doc["minContractVersion"].as_u64().unwrap();
    writeln!(
        out,
        "\npublic let CONTRACT_VERSION = {version}\npublic let MIN_CONTRACT_VERSION = {floor}"
    )
    .unwrap();
    for (key, name) in [
        ("ticketParam", "TICKET_PARAM"),
        ("nonceParam", "NONCE_PARAM"),
        ("mediaTokenParam", "MEDIA_TOKEN_PARAM"),
        ("eventMethod", "EVENT_METHOD"),
    ] {
        writeln!(out, "public let {name} = {}", doc[key]).unwrap();
    }
    writeln!(
        out,
        "public let PERMISSIONS: [String] = {}",
        strings(&doc["permissions"])
    )
    .unwrap();
    let methods = object(&doc["methods"]);
    for (name, values) in [
        (
            "MethodName",
            methods.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        ),
        (
            "MethodKind",
            methods
                .values()
                .map(|m| m["kind"].as_str().unwrap())
                .collect(),
        ),
        (
            "OnSatellite",
            methods
                .values()
                .map(|m| m["onSatellite"].as_str().unwrap())
                .collect(),
        ),
        (
            "LinkAccess",
            methods
                .values()
                .map(|m| m["linkAccess"].as_str().unwrap())
                .collect(),
        ),
        (
            "Capability",
            object(&doc["capabilities"])
                .values()
                .map(|v| v.as_str().unwrap())
                .collect(),
        ),
    ] {
        writeln!(
            out,
            "\npublic enum {name}: String, CaseIterable, Sendable {{"
        )
        .unwrap();
        let mut used = BTreeSet::new();
        for value in values {
            writeln!(
                out,
                "    case {} = \"{value}\"",
                case_name(value, &mut used)
            )
            .unwrap();
        }
        out.push_str("}\n");
    }
    for (key, name, ty) in [
        ("routes", "ROUTES", "String"),
        ("capabilities", "CAPABILITIES", "String"),
        ("capabilityInfo", "CAPABILITY_INFO", "CapabilityInfo"),
        ("methods", "METHODS", "MethodInfo"),
        ("topics", "TOPICS", "TopicInfo"),
        ("tokenRoles", "TOKEN_ROLES", "[String]"),
    ] {
        let key_type = match key {
            "methods" => "MethodName",
            "capabilityInfo" => "Capability",
            _ => "String",
        };
        let mut keys = BTreeSet::new();
        if object(&doc[key]).is_empty() {
            writeln!(out, "\npublic let {name}: [{key_type}: {ty}] = [:]").unwrap();
            continue;
        }
        writeln!(out, "\npublic let {name}: [{key_type}: {ty}] = [").unwrap();
        for (k, row) in object(&doc[key]) {
            let value = match key {
                "methods" => {
                    let requires_cap = row["requiresCapability"].as_str().map_or_else(
                        || "nil".to_owned(),
                        |cap| format!(".{}", case_name(cap, &mut BTreeSet::new())),
                    );
                    let link_access =
                        case_name(row["linkAccess"].as_str().unwrap(), &mut BTreeSet::new());
                    format!(
                        ".init(kind: .{}, needs: {}, linkOnly: {}, linkAccess: .{link_access}, playerRouted: {}, requiresHub: {}, requiresCapability: {requires_cap}, onSatellite: .{}, since: {})",
                        ident(row["kind"].as_str().unwrap()),
                        strings(&row["needs"]),
                        row["linkOnly"],
                        row["playerRouted"],
                        row["requiresHub"],
                        ident(row["onSatellite"].as_str().unwrap()),
                        row["since"].as_u64().unwrap_or(floor)
                    )
                }
                "capabilityInfo" => format!(
                    ".init(since: {}, forwarded: {})",
                    row["since"].as_u64().unwrap_or(floor),
                    row["forwarded"]
                ),
                "topics" => format!(
                    ".init(needsAny: {}, perPlayer: {})",
                    strings(&row["needsAny"]),
                    row["perPlayer"]
                ),
                "tokenRoles" => strings(row),
                "routes" if row.is_object() => row["path"].to_string(),
                _ => row.to_string(),
            };
            let label = if matches!(key, "methods" | "capabilityInfo") {
                format!(".{}", case_name(k, &mut keys))
            } else {
                format!("\"{k}\"")
            };
            writeln!(out, "    {label}: {value},").unwrap();
        }
        out.push_str("]\n");
    }
}

fn nullable(s: &Value) -> Option<Value> {
    if let Some(types) = s["type"].as_array()
        && types.iter().any(|t| t == "null")
    {
        assert_eq!(types.len(), 2, "unsupported nullable union {s}");
        let mut inner = s.clone();
        inner["type"] = types.iter().find(|t| *t != "null").unwrap().clone();
        return Some(inner);
    }
    s["anyOf"]
        .as_array()
        .filter(|v| v.len() == 2 && v.iter().any(|t| t["type"] == "null"))
        .and_then(|v| v.iter().find(|t| t["type"] != "null"))
        .cloned()
}

fn field_type(s: &Value, types: &Names) -> String {
    if s == true {
        return "JSONValue".into();
    }
    if let Some(prefix) = s["x-ritornel-id-prefix"].as_str() {
        return format!("RitornelID<IDKinds.{}>", ident(prefix));
    }
    if let Some(r) = s["$ref"].as_str() {
        return types.reference(r);
    }
    if let Some(known) = json_schema::open_value(s) {
        return format!("OpenValue<{}>", field_type(known, types));
    }
    if let Some(inner) = nullable(s) {
        return format!("{}?", field_type(&inner, types));
    }
    match s["type"].as_str() {
        Some("integer") => "Int64".into(),
        Some("number") => "Double".into(),
        Some("string") if s["format"] == "uuid" => "UUID".into(),
        Some("string") if s["x-ritornel-secret"] == true => "SecretString".into(),
        Some("string") => "String".into(),
        Some("boolean") => "Bool".into(),
        Some("array") => format!("[{}]", field_type(&s["items"], types)),
        Some("object") if s["additionalProperties"] == true => "[String: JSONValue]".into(),
        Some("object") if s["additionalProperties"].is_object() => {
            format!(
                "[String: {}]",
                field_type(&s["additionalProperties"], types)
            )
        }
        None if object(s)
            .keys()
            .all(|k| matches!(k.as_str(), "description" | "default")) =>
        {
            "JSONValue".into()
        }
        _ => panic!("unsupported Swift field schema {s}"),
    }
}

fn model(name: &str, s: &Value, types: &Names) -> String {
    let mut out = format!("public struct {name}: Codable, Hashable, Sendable {{\n");
    let mut params = Vec::new();
    let mut assign = String::new();
    let mut decode = String::new();
    let mut encode = String::new();
    let mut custom = false;
    for (key, field) in s["properties"].as_object().into_iter().flatten() {
        let id = ident(key);
        assert_eq!(id.trim_matches('`'), key, "unsupported Swift property key");
        let required = s["required"]
            .as_array()
            .is_some_and(|v| v.iter().any(|x| x == key));
        let inner = nullable(field);
        let base = field_type(inner.as_ref().unwrap_or(field), types);
        let (ty, default, read, write);
        if !required && field["x-ritornel-patch"] == true {
            ty = format!("Patch<{base}>");
            default = " = .omit".into();
            read = format!("try c.decode({ty}.self, forKey: .{id})");
            write = "encode";
        } else if !required && let Some(b) = field["default"].as_bool() {
            custom = true;
            ty = "Bool".into();
            default = format!(" = {b}");
            read = format!("c.contains(.{id}) ? try c.decode(Bool.self, forKey: .{id}) : {b}");
            write = "encode";
        } else {
            let optional = !required || inner.is_some();
            ty = if optional {
                format!("{base}?")
            } else {
                base.clone()
            };
            default = if !required {
                " = nil".into()
            } else {
                String::new()
            };
            if required && optional {
                custom = true;
            }
            let op = if required {
                "decode"
            } else {
                "decodeIfPresent"
            };
            let decoded = if required { &ty } else { &base };
            read = format!("try c.{op}({decoded}.self, forKey: .{id})");
            write = if required {
                "encode"
            } else {
                "encodeIfPresent"
            };
        }
        writeln!(out, "    public var {id}: {ty}").unwrap();
        params.push(format!("{id}: {ty}{default}"));
        writeln!(assign, "        self.{id} = {id}").unwrap();
        writeln!(decode, "        self.{id} = {read}").unwrap();
        writeln!(encode, "        try c.{write}(self.{id}, forKey: .{id})").unwrap();
    }
    writeln!(
        out,
        "    public init({}) {{\n{assign}    }}",
        params.join(", ")
    )
    .unwrap();
    if custom {
        let keys = object(&s["properties"])
            .keys()
            .map(|k| ident(k))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            out,
            "    private enum CodingKeys: String, CodingKey {{ case {keys} }}"
        )
        .unwrap();
        writeln!(out,"    public init(from decoder: Decoder) throws {{\n        let c = try decoder.container(keyedBy: CodingKeys.self)\n{decode}    }}").unwrap();
        writeln!(out,"    public func encode(to encoder: Encoder) throws {{\n        var c = encoder.container(keyedBy: CodingKeys.self)\n{encode}    }}").unwrap();
    }
    out.push_str("}\n");
    out
}

/// Whether an enum keeps values it does not know: only one annotated open.
fn open(s: &Value) -> bool {
    match s["x-ritornel-enum-class"].as_str() {
        None | Some("closed") => false,
        Some("open") => true,
        Some(class) => panic!("unknown enum class {class}"),
    }
}

/// What names an open word list's words: the first of the two branches
/// Draft 2020-12 has it as, the second taking any other word. Any other
/// schema is its own.
fn named(s: &Value) -> &Value {
    match s["anyOf"].as_array().map(Vec::as_slice) {
        Some([words, any]) if open(s) && *any == json!({ "type": "string" }) => words,
        _ => s,
    }
}

/// The words of a string enum, or `None` for any other schema.
fn words(s: &Value) -> Option<BTreeSet<&str>> {
    let s = named(s);
    let consts = s["oneOf"]
        .as_array()
        .map(|arms| arms.iter().map(|arm| &arm["const"]));
    let values: Vec<_> = match s["enum"].as_array() {
        Some(values) => values.iter().collect(),
        None => consts?.collect(),
    };
    values.into_iter().map(Value::as_str).collect()
}

fn string_enum(name: &str, values: &[&Value], open: bool) -> String {
    let mut out = if open {
        format!("public enum {name}: RawRepresentable, Codable, Hashable, Sendable {{\n")
    } else {
        format!("public enum {name}: String, Codable, Hashable, Sendable {{\n")
    };
    let mut decode = String::new();
    let mut encode = String::new();
    let mut used = BTreeSet::from(["unrecognized".into()]);
    for value in values {
        let case = case_name(value.as_str().unwrap(), &mut used);
        if open {
            writeln!(out, "    case {case}").unwrap();
            writeln!(decode, "        case {value}: self = .{case}").unwrap();
            writeln!(encode, "        case .{case}: return {value}").unwrap();
        } else {
            writeln!(out, "    case {case} = {value}").unwrap();
        }
    }
    if open {
        writeln!(out,"    case unrecognized(String)\n    public init(rawValue: String) {{\n        switch rawValue {{\n{decode}        default: self = .unrecognized(rawValue)\n        }}\n    }}").unwrap();
        writeln!(out,"    public var rawValue: String {{\n        switch self {{\n{encode}        case let .unrecognized(s): return s\n        }}\n    }}").unwrap();
    }
    out.push_str("}\n");
    out
}

fn combine(target: &mut Value, source: &Value) {
    for (key, field) in source["properties"].as_object().into_iter().flatten() {
        target["properties"][key] = field.clone();
    }
    if let Some(keys) = source["required"].as_array() {
        target["required"]
            .as_array_mut()
            .unwrap()
            .extend(keys.iter().cloned());
    }
}

fn external_enum(name: &str, variants: &[Value], open: bool, types: &Names) -> String {
    let name = types.declaration(name);
    let mut out = format!("public enum {name}: Codable, Hashable, Sendable {{\n");
    let mut units = String::new();
    let mut payloads = String::new();
    let mut encode = String::new();
    let mut used = BTreeSet::from(["unrecognized".into(), "unrecognizedObject".into()]);
    for variant in variants {
        if variant["type"] == "string" {
            let tags = variant["enum"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_else(|| std::slice::from_ref(&variant["const"]));
            for tag in tags {
                let case = case_name(tag.as_str().unwrap(), &mut used);
                writeln!(out, "    case {case}").unwrap();
                writeln!(units, "            case {tag}: self = .{case}").unwrap();
                writeln!(encode, "        case .{case}: try c.encode({tag})").unwrap();
            }
        } else {
            let fields = object(&variant["properties"]);
            assert_eq!(fields.len(), 1, "externally tagged payload in {name}");
            let (key, field) = fields.iter().next().unwrap();
            let case = case_name(key, &mut used);
            let ty = field_type(field, types);
            writeln!(out, "    case {case}({ty})").unwrap();
            writeln!(
                payloads,
                "        case \"{key}\": self = .{case}(try map.decode({ty}.self, forKey: key))"
            )
            .unwrap();
            writeln!(
                encode,
                "        case let .{case}(v): try c.encode([\"{key}\": v])"
            )
            .unwrap();
        }
    }
    if open {
        out.push_str(
            "    case unrecognized(String)\n    case unrecognizedObject([String: JSONValue])\n",
        );
        units.push_str("            default: self = .unrecognized(tag)\n");
        payloads.push_str(
            "        default: self = .unrecognizedObject(try c.decode([String: JSONValue].self))\n",
        );
        encode.push_str("        case let .unrecognized(tag): try c.encode(tag)\n        case let .unrecognizedObject(map): try c.encode(map)\n");
    } else {
        units.push_str("            default: throw DecodingError.dataCorruptedError(in: c, debugDescription: \"Unknown tag\")\n");
        payloads.push_str("        default: throw DecodingError.dataCorruptedError(in: c, debugDescription: \"Unknown tag\")\n");
    }
    writeln!(out, r#"    public init(from decoder: Decoder) throws {{
        let c = try decoder.singleValueContainer()
        if let tag = try? c.decode(String.self) {{
            switch tag {{
{units}            }}
            return
        }}
        let map = try decoder.container(keyedBy: WireKey.self)
        guard map.allKeys.count == 1, let key = map.allKeys.first else {{
            throw DecodingError.dataCorruptedError(in: c, debugDescription: "Expected one tagged payload")
        }}
        switch key.stringValue {{
{payloads}        }}
    }}
    public func encode(to encoder: Encoder) throws {{
        var c = encoder.singleValueContainer()
        switch self {{
{encode}        }}
    }}
}}"#).unwrap();
    out
}

fn union(name: &str, s: &Value, doc: &Value, types: &Names) -> String {
    let variants = s["oneOf"].as_array().unwrap();
    if variants.iter().any(|v| v["type"] == "string") {
        return external_enum(name, variants, open(s), types);
    }

    let swift_name = types.declaration(name);
    let mut out = format!("public enum {swift_name}: Codable, Hashable, Sendable {{\n");
    let mut decode = String::new();
    let mut encode = String::new();
    let mut tag_key = None;
    let mut used = BTreeSet::from(["unrecognized".into()]);
    for v in variants {
        let props = object(&v["properties"]);
        let (key, tag) = if let Some(tag) = props.get("type").and_then(|t| t["const"].as_str()) {
            ("type", tag)
        } else {
            let mut constants = props
                .iter()
                .filter_map(|(k, t)| Some((k.as_str(), t["const"].as_str()?)));
            let pair = constants.next().expect("missing discriminator");
            assert!(
                constants.next().is_none(),
                "ambiguous discriminator in {name}"
            );
            pair
        };
        assert_eq!(*tag_key.get_or_insert(key), key);
        let case = case_name(tag, &mut used);
        let mut fields = json!({"properties": {}, "required":[]});
        combine(&mut fields, s);
        if let Some(r) = v["$ref"].as_str() {
            combine(
                &mut fields,
                doc.pointer(r.strip_prefix('#').unwrap()).unwrap(),
            );
        }
        combine(&mut fields, v);
        fields["properties"].as_object_mut().unwrap().remove(key);
        if !object(&fields["properties"]).is_empty() {
            let mut payload = capitalize(case.trim_matches('`'));
            // A nested Mp3 would hide the global Mp3 used by its mode field.
            if object(&doc["$defs"])
                .values()
                .any(|side| side["$defs"].get(&payload).is_some())
            {
                payload.push_str("Payload");
            }
            out.push_str(&indent(&model(&payload, &fields, types)));
            writeln!(out, "    case {case}({payload})").unwrap();
            writeln!(
                decode,
                "        case \"{tag}\": self = .{case}(try {payload}(from: decoder))"
            )
            .unwrap();
            writeln!(encode,"        case let .{case}(payload):\n            try payload.encode(to: encoder)\n            var c = encoder.container(keyedBy: Keys.self)\n            try c.encode(\"{tag}\", forKey: .tag)").unwrap();
        } else {
            writeln!(out, "    case {case}").unwrap();
            writeln!(decode, "        case \"{tag}\": self = .{case}").unwrap();
            writeln!(
                    encode,
                    "        case .{case}:\n            var c = encoder.container(keyedBy: Keys.self)\n            try c.encode(\"{tag}\", forKey: .tag)"
                )
                .unwrap();
        }
    }
    let key = tag_key.unwrap();
    let fallback = if open(s) {
        out.push_str("    case unrecognized([String: JSONValue])\n");
        encode.push_str("        case let .unrecognized(object): try object.encode(to: encoder)\n");
        "self = .unrecognized(try [String: JSONValue](from: decoder))"
    } else {
        "throw DecodingError.dataCorruptedError(forKey: .tag, in: c, debugDescription: \"Unknown tag\")"
    };
    writeln!(out,"    private enum Keys: String, CodingKey {{ case tag = \"{key}\" }}\n    public init(from decoder: Decoder) throws {{\n        let c = try decoder.container(keyedBy: Keys.self)\n        switch try c.decode(String.self, forKey: .tag) {{\n{decode}        default: {fallback}\n        }}\n    }}").unwrap();
    writeln!(out,"    public func encode(to encoder: Encoder) throws {{\n        switch self {{\n{encode}        }}\n    }}\n}}").unwrap();
    out
}

fn indent(text: &str) -> String {
    text.lines().map(|l| format!("    {l}\n")).collect()
}

/// A definition can be shared verbatim, shared with a direction-specific
/// field type, or expose different fields in each direction.
#[derive(Default)]
struct Layout {
    split: BTreeSet<String>,
    parameters: BTreeMap<String, BTreeSet<String>>,
}

fn normalize_refs(node: &mut Value, visit: &mut impl FnMut(&mut Value)) {
    if let Some(fields) = node.as_object_mut() {
        for annotation in ["description", "title", "$comment", "examples"] {
            fields.remove(annotation);
        }
        if fields.get("additionalProperties") == Some(&Value::Bool(false)) {
            fields.remove("additionalProperties");
        }
    }
    if let Some(reference) = node.get_mut("$ref") {
        visit(reference);
    }
    if let Some(fields) = node.get_mut("properties").and_then(Value::as_object_mut) {
        for field in fields.values_mut() {
            normalize_refs(field, visit);
        }
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(items) = node.get_mut(key).and_then(Value::as_array_mut) {
            for item in items {
                normalize_refs(item, visit);
            }
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(inner) = node.get_mut(key) {
            normalize_refs(inner, visit);
        }
    }
}

fn local_refs(schema: &Value) -> (Value, BTreeSet<String>) {
    let mut copy = schema.clone();
    // A member left out is `nil` in Swift, whether or not `null` stands for it.
    json_schema::without_optional_null(&mut copy);
    let mut refs = BTreeSet::new();
    normalize_refs(&mut copy, &mut |reference| {
        let name = reference
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .to_owned();
        refs.insert(name.clone());
        *reference = Value::String(name);
    });
    (copy, refs)
}

impl Layout {
    fn new(input: &Map<String, Value>, output: &Map<String, Value>) -> Self {
        let mut layout = Self::default();
        let mut shared = BTreeMap::new();
        for (name, left) in input {
            if let Some(right) = output.get(name) {
                let (shape, refs) = local_refs(left);
                if shape == local_refs(right).0 {
                    shared.insert(name, refs);
                } else {
                    layout.split.insert(name.clone());
                }
            }
        }
        // Propagate the type parameters through shared models, including
        // cycles. A field such as PlaybackEvent.state.track keeps its direction.
        loop {
            let mut changed = false;
            for (name, refs) in &shared {
                let mut parameters = BTreeSet::new();
                for target in refs {
                    if layout.split.contains(target) {
                        parameters.insert(target.clone());
                    }
                    if let Some(nested) = layout.parameters.get(target) {
                        parameters.extend(nested.iter().cloned());
                    }
                }
                if !parameters.is_empty() && layout.parameters.get(*name) != Some(&parameters) {
                    layout.parameters.insert((*name).clone(), parameters);
                    changed = true;
                }
            }
            if !changed {
                return layout;
            }
        }
    }
}

struct Names<'a> {
    layout: &'a Layout,
    generic: bool,
}

impl Names<'_> {
    fn reference(&self, reference: &str) -> String {
        let (_, name) = reference.rsplit_once('/').unwrap();
        let ns = if reference.starts_with("#/$defs/toServer/") {
            "ToServer"
        } else {
            "FromServer"
        };
        let argument = |target: &str| {
            if self.generic {
                format!("{target}Model")
            } else {
                format!("{ns}.{}", ident(target))
            }
        };
        if self.layout.split.contains(name) {
            return argument(name);
        }
        let mut rendered = ident(name);
        if let Some(params) = self.layout.parameters.get(name) {
            if !self.generic {
                return format!("{ns}.{}", ident(name));
            }
            let args = params
                .iter()
                .map(|p| argument(p))
                .collect::<Vec<_>>()
                .join(", ");
            write!(rendered, "<{args}>").unwrap();
        }
        rendered
    }

    fn declaration(&self, name: &str) -> String {
        let mut rendered = ident(name);
        if let Some(params) = self.layout.parameters.get(name) {
            let bounds = params
                .iter()
                .map(|p| format!("{p}Model: Codable & Hashable & Sendable"))
                .collect::<Vec<_>>()
                .join(", ");
            write!(rendered, "<{bounds}>").unwrap();
        }
        rendered
    }
}

fn id_prefixes<'a>(node: &'a Value, prefixes: &mut BTreeSet<&'a str>) {
    if let Some(prefix) = node["x-ritornel-id-prefix"].as_str() {
        assert!(!prefix.is_empty() && prefix.bytes().all(|c| c.is_ascii_lowercase()));
        prefixes.insert(prefix);
    }
    for field in node["properties"]
        .as_object()
        .into_iter()
        .flat_map(|fields| fields.values())
    {
        id_prefixes(field, prefixes);
    }
    for key in ["oneOf", "anyOf"] {
        for branch in node[key].as_array().into_iter().flatten() {
            id_prefixes(branch, prefixes);
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(inner) = node.get(key) {
            id_prefixes(inner, prefixes);
        }
    }
}

fn render(doc: &Value) -> String {
    let mut out = include_str!("../swift-support.swift").replace("\r\n", "\n");
    constants(doc, &mut out);
    let mut prefixes = BTreeSet::new();
    for side in object(&doc["$defs"]).values() {
        for schema in object(&side["$defs"]).values() {
            id_prefixes(schema, &mut prefixes);
        }
    }
    if !prefixes.is_empty() {
        out.push_str("\npublic enum IDKinds {\n");
        for prefix in prefixes {
            writeln!(
                out,
                "    public enum {}: RitornelIDKind {{ public static let prefix = \"{prefix}\" }}",
                ident(prefix)
            )
            .unwrap();
        }
        out.push_str("}\n");
    }
    let output = object(&doc["$defs"]["fromServer"]["$defs"]);
    // A word list open where a server writes it, of the same words both
    // ways, is one open type: the server refuses a word it does not know in
    // params.
    let mut input = object(&doc["$defs"]["toServer"]["$defs"]).clone();
    for (name, schema) in &mut input {
        if let Some(answer) = output.get(name).filter(|answer| open(answer))
            && words(answer).is_some()
            && words(answer) == words(schema)
        {
            *schema = answer.clone();
        }
    }
    let input = &input;
    let layout = Layout::new(input, output);
    // Swift resolves an alias inside a namespace against its own name first.
    // Keep the generic model accessible even when clients choose a module name.
    for name in layout.parameters.keys() {
        assert!(
            !input.contains_key(&format!("Shared{name}"))
                && !output.contains_key(&format!("Shared{name}"))
        );
        writeln!(out, "\npublic typealias Shared{name} = {}", ident(name)).unwrap();
    }
    for (defs, namespace) in [(input, "ToServer"), (output, "FromServer")] {
        let mut nested = String::new();
        for (name, params) in &layout.parameters {
            let args = params
                .iter()
                .map(|p| ident(p))
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(
                nested,
                "    public typealias {} = Shared{name}<{args}>",
                ident(name)
            )
            .unwrap();
        }
        for (name, s) in defs {
            let split = layout.split.contains(name);
            if namespace == "FromServer" && input.contains_key(name) && !split {
                continue;
            }
            let types = Names {
                layout: &layout,
                generic: layout.parameters.contains_key(name),
            };
            let swift_name = types.declaration(name);
            let decl = if s["x-ritornel-id-prefix"].is_string() {
                format!(
                    "public typealias {swift_name} = {}\n",
                    field_type(s, &types)
                )
            } else if let Some(values) = named(s)["enum"].as_array() {
                string_enum(&swift_name, &values.iter().collect::<Vec<_>>(), open(s))
            } else if let Some(variants) = named(s)["oneOf"].as_array() {
                if variants.iter().all(|v| v["const"].is_string()) {
                    string_enum(
                        &swift_name,
                        &variants.iter().map(|v| &v["const"]).collect::<Vec<_>>(),
                        open(s),
                    )
                } else {
                    union(name, s, doc, &types)
                }
            } else if s["type"] == "object" && !s["additionalProperties"].is_object() {
                model(&swift_name, s, &types)
            } else {
                format!(
                    "public typealias {swift_name} = {}\n",
                    field_type(s, &types)
                )
            };
            if split {
                nested.push_str(&indent(&decl));
                nested.push('\n');
            } else {
                out.push('\n');
                out.push_str(&decl);
            }
        }
        if !nested.is_empty() {
            writeln!(out, "\npublic enum {namespace} {{\n{nested}}}").unwrap();
        }
    }
    out
}

#[test]
fn swift_annotations_select_the_id_kind_patch_and_enum_class() {
    let mut doc = json_schema::document(false);
    doc["minContractVersion"] = json!(7);
    let defs = &mut doc["$defs"]["toServer"]["$defs"];
    defs["PlayId"] = json!({"type":"string", "x-ritornel-id-prefix":"play"});
    defs["Probe"] = json!({"type":"object", "properties":{
        "default":{"type":["string","null"], "x-ritornel-id-prefix":"play", "x-ritornel-patch":true}
    }});
    defs["Flag"] = json!({"enum":["private"], "x-ritornel-enum-class":"closed"});
    defs["Mood"] = json!({"enum":["calm"]});
    defs["Weather"] = json!({"enum":["fair"], "x-ritornel-enum-class":"open"});
    let swift = render(&doc);
    assert!(swift.contains("public let MIN_CONTRACT_VERSION = 7\n"));
    assert!(swift.contains("typealias PlayId = RitornelID<IDKinds.play>"));
    assert!(swift.contains("var `default`: Patch<RitornelID<IDKinds.play>>"));
    assert!(swift.contains("case `private` = \"private\""));
    // Unannotated, an enum is closed; only one annotated open keeps a value
    // it does not know.
    assert!(swift.contains("public enum Mood: String, Codable"));
    assert!(swift.contains("public enum Weather: RawRepresentable, Codable"));
    let (_, weather) = swift.split_once("public enum Weather:").unwrap();
    assert!(weather.contains("case unrecognized(String)"));
}

#[test]
fn swift_declares_a_list_open_in_answers_once() {
    let mut doc = json_schema::document(false);
    let season = json!({"enum":["spring"]});
    doc["$defs"]["toServer"]["$defs"]["Season"] = season.clone();
    doc["$defs"]["fromServer"]["$defs"]["Season"] = season;
    doc["$defs"]["fromServer"]["$defs"]["Season"]["x-ritornel-enum-class"] = json!("open");
    let swift = render(&doc);
    assert_eq!(swift.matches("enum Season:").count(), 1);
    assert!(swift.contains("\npublic enum Season: RawRepresentable, Codable"));
}

#[test]
fn swift_keeps_a_list_of_other_words_in_params_closed() {
    let mut doc = json_schema::document(false);
    doc["$defs"]["toServer"]["$defs"]["Season"] = json!({"enum":["spring"]});
    doc["$defs"]["fromServer"]["$defs"]["Season"] =
        json!({"enum":["spring","summer"],"x-ritornel-enum-class":"open"});
    let swift = render(&doc);
    assert!(swift.contains("enum Season: String, Codable"));
    assert!(swift.contains("enum Season: RawRepresentable, Codable"));
}

#[test]
#[should_panic(expected = "duplicate Swift enum case")]
fn swift_rejects_colliding_case_names() {
    string_enum("Variant", &[&json!("one_two"), &json!("oneTwo")], true);
}

#[test]
fn swift_excludes_operator_inspection() {
    let swift = generate();
    assert!(!swift.contains("\"ops."));
    for name in ["OpsEntityParams", "InspectedEntity"] {
        assert!(!swift.contains(name), "{name}");
    }
    // ops.runtime shares OutputProblem with playback and ops.db shares NoParams.
    for name in ["OutputProblem", "NoParams"] {
        assert!(swift.contains(&format!("public struct {name}:")), "{name}");
    }
}

#[test]
fn swift_contract_matches_in_both_orders() {
    let swift = generate();
    assert_eq!(swift, render(&json_schema::document_for(true, listener)));
    let (_, body) = swift.split_once("public struct SetDeviceParams:").unwrap();
    let (fields, _) = body.split_once("    public init(").unwrap();
    for (name, ty) in [
        ("iconKey", "String"),
        ("coverPx", "Int64"),
        ("reserveBytes", "Int64"),
        ("limitBytes", "Int64"),
        ("remindAfterDays", "Int64"),
    ] {
        assert!(
            fields
                .lines()
                .any(|line| line.trim() == format!("public var {name}: Patch<{ty}>")),
            "missing Patch on {name}"
        );
    }
    committed_is("contract/RitornelContract.swift", &swift);
}
