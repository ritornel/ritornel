#[cfg(test)]
mod generation {
    use std::collections::BTreeSet;
    use std::fmt::Write;

    use serde_json::{Map, Value, json};

    use crate::{json_schema::document, typescript::committed_is};

    fn object(value: &Value) -> &Map<String, Value> {
        value.as_object().unwrap()
    }

    fn ident(name: &str) -> String {
        const KEYWORDS: &str = "Protocol Self Type _ __consuming __owned __shared actor any as assignment associatedtype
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
        let floor = doc.get("minContractVersion").unwrap_or(version);
        writeln!(
            out,
            "\npublic let CONTRACT_VERSION = {version}\npublic let MIN_CONTRACT_VERSION = {floor}"
        )
        .unwrap();
        for (key, name) in [
            ("ticketParam", "TICKET_PARAM"),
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
        for (key, name, ty) in [
            ("routes", "ROUTES", "String"),
            ("capabilities", "CAPABILITIES", "String"),
            ("methods", "METHODS", "MethodInfo"),
            ("topics", "TOPICS", "TopicInfo"),
            ("tokenRoles", "TOKEN_ROLES", "[String]"),
        ] {
            if object(&doc[key]).is_empty() {
                writeln!(out, "\npublic let {name}: [String: {ty}] = [:]").unwrap();
                continue;
            }
            writeln!(out, "\npublic let {name}: [String: {ty}] = [").unwrap();
            for (k, row) in object(&doc[key]) {
                let value = match key {
                    "methods" => format!(
                        ".init(kind: {}, needs: {}, linkOnly: {}, onSatellite: {}, since: {})",
                        row["kind"],
                        strings(&row["needs"]),
                        row["linkOnly"],
                        row["onSatellite"],
                        row.get("since").unwrap_or(floor)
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
                writeln!(out, "    \"{k}\": {value},").unwrap();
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

    fn field_type(s: &Value) -> String {
        if s == true {
            return "JSONValue".into();
        }
        if let Some(prefix) = s["x-ritornel-id-prefix"].as_str() {
            return format!("RitornelID<IDKinds.{}>", ident(prefix));
        }
        if let Some(r) = s["$ref"].as_str() {
            return ident(r.rsplit('/').next().unwrap());
        }
        if let Some(inner) = nullable(s) {
            return format!("{}?", field_type(&inner));
        }
        match s["type"].as_str() {
            Some("integer") => "Int64".into(),
            Some("number") => "Double".into(),
            Some("string") if s["format"] == "uuid" => "UUID".into(),
            Some("string") => "String".into(),
            Some("boolean") => "Bool".into(),
            Some("array") => format!("[{}]", field_type(&s["items"])),
            Some("object") if s["additionalProperties"] == true => "[String: JSONValue]".into(),
            Some("object") if s["additionalProperties"].is_object() => {
                format!("[String: {}]", field_type(&s["additionalProperties"]))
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

    fn model(name: &str, s: &Value, request: bool) -> String {
        let mut out = format!("public struct {name}: Codable, Hashable, Sendable {{\n");
        let mut params = Vec::new();
        let mut assign = String::new();
        let mut decode = String::new();
        let mut encode = String::new();
        let mut custom = false;
        for (key, field) in s["properties"].as_object().into_iter().flatten() {
            let id = ident(key);
            let required = s["required"]
                .as_array()
                .is_some_and(|v| v.iter().any(|x| x == key));
            let inner = nullable(field);
            let base = field_type(inner.as_ref().unwrap_or(field));
            let (ty, default, read, write);
            if !required
                && (field["x-ritornel-patch"] == true
                    || (request
                        && inner.is_some()
                        && field.get("default").is_none()
                        && field.get("x-ritornel-patch").is_none()))
            {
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
            writeln!(assign, "        self.{key} = {id}").unwrap();
            writeln!(decode, "        self.{key} = {read}").unwrap();
            writeln!(encode, "        try c.{write}(self.{key}, forKey: .{id})").unwrap();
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

    fn open(name: &str, s: &Value) -> bool {
        match s["x-ritornel-enum-class"].as_str() {
            Some("closed") => false,
            Some("open") => true,
            None => !matches!(
                name,
                "Frame" | "LinkHandoffParams" | "HandoffResult" | "HealthStatus"
            ),
            Some(class) => panic!("unknown enum class {class}"),
        }
    }

    fn string_enum(name: &str, values: &[&Value], open: bool) -> String {
        let mut out = if open {
            format!("public enum {name}: RawRepresentable, Codable, Hashable, Sendable {{\n")
        } else {
            format!("public enum {name}: String, Codable, Hashable, Sendable {{\n")
        };
        let mut decode = String::new();
        let mut encode = String::new();
        for value in values {
            let case = ident(value.as_str().unwrap());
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

    fn external_enum(name: &str, variants: &[Value], open: bool) -> String {
        let name = ident(name);
        let mut out = format!("public enum {name}: Codable, Hashable, Sendable {{\n");
        let mut units = String::new();
        let mut payloads = String::new();
        let mut encode = String::new();
        for variant in variants {
            if variant["type"] == "string" {
                let tags = variant["enum"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_else(|| std::slice::from_ref(&variant["const"]));
                for tag in tags {
                    let case = ident(tag.as_str().unwrap());
                    writeln!(out, "    case {case}").unwrap();
                    writeln!(units, "            case {tag}: self = .{case}").unwrap();
                    writeln!(encode, "        case .{case}: try c.encode({tag})").unwrap();
                }
            } else {
                let fields = object(&variant["properties"]);
                assert_eq!(fields.len(), 1, "externally tagged payload in {name}");
                let (key, field) = fields.iter().next().unwrap();
                let case = ident(key);
                let ty = field_type(field);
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
            payloads.push_str("        default: self = .unrecognizedObject(try c.decode([String: JSONValue].self))\n");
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

    fn union(name: &str, s: &Value, doc: &Value, request: bool) -> String {
        let variants = s["oneOf"].as_array().unwrap();
        if variants.iter().any(|v| v["type"] == "string") {
            return external_enum(name, variants, open(name, s));
        }

        let mut out = format!("public enum {name}: Codable, Hashable, Sendable {{\n");
        let mut decode = String::new();
        let mut encode = String::new();
        let mut tag_key = None;
        for v in variants {
            let (key, tag) = object(&v["properties"])
                .iter()
                .find_map(|(k, s)| Some((k, s["const"].as_str()?)))
                .unwrap();
            assert_eq!(*tag_key.get_or_insert(key), key);
            let case = ident(tag);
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
            let has_payload = !object(&fields["properties"]).is_empty();
            let payload = format!("Payload_{}", case.trim_matches('`'));
            if has_payload {
                out.push_str(&indent(&model(&payload, &fields, request)));
                writeln!(out, "    case {case}({payload})").unwrap();
                writeln!(
                    decode,
                    "        case \"{tag}\": self = .{case}(try {payload}(from: decoder))"
                )
                .unwrap();
                writeln!(encode,"        case let .{case}(payload):\n            try payload.encode(to: encoder)\n            try c.encode(\"{tag}\", forKey: .tag)").unwrap();
            } else {
                writeln!(out, "    case {case}").unwrap();
                writeln!(decode, "        case \"{tag}\": self = .{case}").unwrap();
                writeln!(
                    encode,
                    "        case .{case}: try c.encode(\"{tag}\", forKey: .tag)"
                )
                .unwrap();
            }
        }
        let key = tag_key.unwrap();
        let fallback = if open(name, s) {
            out.push_str("    case unrecognized([String: JSONValue])\n");
            encode.push_str(
                "        case let .unrecognized(object): try object.encode(to: encoder)\n",
            );
            "self = .unrecognized(try [String: JSONValue](from: decoder))"
        } else {
            "throw DecodingError.dataCorruptedError(forKey: .tag, in: c, debugDescription: \"Unknown tag\")"
        };
        writeln!(out,"    private enum Keys: String, CodingKey {{ case tag = \"{key}\" }}\n    public init(from decoder: Decoder) throws {{\n        let c = try decoder.container(keyedBy: Keys.self)\n        switch try c.decode(String.self, forKey: .tag) {{\n{decode}        default: {fallback}\n        }}\n    }}").unwrap();
        writeln!(out,"    public func encode(to encoder: Encoder) throws {{\n        var c = encoder.container(keyedBy: Keys.self)\n        switch self {{\n{encode}        }}\n    }}\n}}").unwrap();
        out
    }

    fn indent(text: &str) -> String {
        text.lines().map(|l| format!("    {l}\n")).collect()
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

    fn generate(doc: &Value) -> String {
        let mut out = include_str!("swift-support.swift").to_owned();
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
                writeln!(out, "    public enum {}: RitornelIDKind {{ public static let prefix = \"{prefix}\" }}", ident(prefix)).unwrap();
            }
            out.push_str("}\n");
        }
        for (side, ns) in [("toServer", "ToServer"), ("fromServer", "FromServer")] {
            writeln!(out, "\npublic enum {ns} {{").unwrap();
            for (name, s) in object(&doc["$defs"][side]["$defs"]) {
                let swift_name = ident(name);
                let decl = if s["x-ritornel-id-prefix"].is_string() {
                    format!("public typealias {swift_name} = {}\n", field_type(s))
                } else if name == "Id" {
                    continue;
                } else if let Some(values) = s["enum"].as_array() {
                    string_enum(
                        &swift_name,
                        &values.iter().collect::<Vec<_>>(),
                        open(name, s),
                    )
                } else if let Some(variants) = s["oneOf"].as_array() {
                    if variants.iter().all(|v| v["const"].is_string()) {
                        string_enum(
                            &swift_name,
                            &variants.iter().map(|v| &v["const"]).collect::<Vec<_>>(),
                            open(name, s),
                        )
                    } else {
                        union(name, s, doc, side == "toServer")
                    }
                } else if s["type"] == "object" && !s["additionalProperties"].is_object() {
                    model(&swift_name, s, side == "toServer")
                } else {
                    format!("public typealias {swift_name} = {}\n", field_type(s))
                };
                out.push_str(&indent(&decl));
                out.push('\n');
            }
            out.push_str("}\n");
        }
        out
    }

    #[test]
    fn swift_annotations_select_the_id_kind_patch_and_enum_class() {
        let mut doc = document(false);
        let defs = &mut doc["$defs"]["toServer"]["$defs"];
        defs["PlayId"] = json!({"type":"string", "x-ritornel-id-prefix":"play"});
        defs["Probe"] = json!({"type":"object", "properties":{
            "default":{"type":["string","null"], "x-ritornel-id-prefix":"play", "x-ritornel-patch":true}
        }});
        defs["Flag"] = json!({"enum":["private"], "x-ritornel-enum-class":"closed"});
        let swift = generate(&doc);
        assert!(swift.contains("typealias PlayId = RitornelID<IDKinds.play>"));
        assert!(swift.contains("var `default`: Patch<RitornelID<IDKinds.play>>"));
        assert!(swift.contains("case `private` = \"private\""));
    }

    #[test]
    fn swift_contract_matches_in_both_orders() {
        let swift = generate(&document(false));
        assert_eq!(swift, generate(&document(true)));
        committed_is("contract/RitornelContract.swift", &swift);
    }
}
