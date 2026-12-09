//! Schema-driven checks of the Rust request readers. One probe follows every
//! open enum to the places where a request must refuse an unknown word.
//! The object probes populate optional fields, array items and tagged arms
//! from the committed receiving schema, then exercise shape and field checks.
//! Another follows every union params take that is tagged by `type`, however
//! deep, to the places where a request must refuse a tag it does not know,
//! though an answer may hold the same type open (an `OpenValue`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Map, Value, json};

use super::{FROM_SERVER, OPEN_IN_ANSWERS, TO_SERVER};
use crate::methods::{Method, MethodVisitor, visit_methods};

/// A word no enum of the contract knows.
const UNKNOWN: &str = "not_a_word_of_this_contract";

/// One step from a schema towards where an open enum sits in it.
#[derive(Debug, Clone)]
enum Step {
    /// Into the definition a `$ref` names.
    Ref,
    /// A member of an object.
    Member(String),
    /// An item of an array.
    Item,
    /// A branch of `oneOf` or `anyOf`.
    Branch(usize),
    /// The open enum itself.
    Word(String),
}

/// Keywords whose schemas the test builds no value through: an open enum
/// under one fails the test rather than leave its params unproven.
const UNBUILT: &[&str] = &[
    "allOf",
    "prefixItems",
    "propertyNames",
    "patternProperties",
    "dependentSchemas",
    "contains",
    "not",
    "if",
    "then",
    "else",
    "unevaluatedItems",
    "unevaluatedProperties",
];

/// `paths`, each with `step` before it.
fn under(found: &mut Vec<Vec<Step>>, step: &Step, paths: Vec<Vec<Step>>) {
    found.extend(
        paths
            .into_iter()
            .map(|path| [vec![step.clone()], path].concat()),
    );
}

/// One value of two built for the same schema: the members of both, or
/// the other where the first has none.
fn merged(members: Value, other: Value) -> Value {
    match (members, other) {
        (Value::Object(mut members), Value::Object(more)) => {
            members.extend(more);
            Value::Object(members)
        }
        (Value::Object(members), other) if members.is_empty() => other,
        (members, other) => panic!("{members} and {other} do not make one value"),
    }
}

/// The committed schema, read where every client reads it.
fn committed() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contract/contract.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

struct Schema<'a> {
    defs: &'a Map<String, Value>,
    all_fields: bool,
    /// The definitions the paths lead to: by default, the open enums params
    /// take, open where a server writes them and defined in `toServer` too.
    targets: BTreeSet<&'a str>,
}

impl<'a> Schema<'a> {
    fn new(document: &'a Value) -> Self {
        let defs = document["$defs"][TO_SERVER]["$defs"].as_object().unwrap();
        let answers = document["$defs"][FROM_SERVER]["$defs"].as_object().unwrap();
        let targets = answers
            .iter()
            .filter(|(name, schema)| {
                schema["x-ritornel-enum-class"] == "open" && defs.contains_key(*name)
            })
            .map(|(name, _)| name.as_str())
            .collect();
        Self {
            defs,
            targets,
            all_fields: false,
        }
    }

    /// Paths to the unions params take that are tagged by `type`.
    fn tagged_unions(document: &'a Value) -> Self {
        let defs = document["$defs"][TO_SERVER]["$defs"].as_object().unwrap();
        let tagged = |schema: &Value| {
            let variants = schema["oneOf"].as_array().into_iter().flatten();
            let mut tags =
                variants.map(|variant| variant["properties"]["type"]["const"].is_string());
            schema["oneOf"].is_array() && tags.all(|tag| tag)
        };
        let targets = defs
            .iter()
            .filter(|(_, schema)| tagged(schema))
            .map(|(name, _)| name.as_str())
            .collect();
        Self {
            defs,
            targets,
            all_fields: false,
        }
    }

    fn named(&self, reference: &str) -> (&'a str, &'a Value) {
        let name = reference.rsplit('/').next().unwrap();
        let (name, schema) = self.defs.get_key_value(name).unwrap();
        (name, schema)
    }

    /// Every way from `schema` to a target within it, and on within the
    /// target. `within` holds the definitions on the way, so a recursive one
    /// is followed once.
    fn paths(&self, schema: &'a Value, within: &mut Vec<&'a str>) -> Vec<Vec<Step>> {
        let mut found = Vec::new();
        if let Some(reference) = schema["$ref"].as_str() {
            let (name, def) = self.named(reference);
            if self.targets.contains(name) {
                found.push(vec![Step::Word(name.to_owned())]);
            }
            if !within.contains(&name) {
                within.push(name);
                under(&mut found, &Step::Ref, self.paths(def, within));
                within.pop();
            }
        }
        for key in ["oneOf", "anyOf"] {
            for (index, branch) in schema[key].as_array().into_iter().flatten().enumerate() {
                under(&mut found, &Step::Branch(index), self.paths(branch, within));
            }
        }
        for (name, member) in schema["properties"].as_object().into_iter().flatten() {
            under(
                &mut found,
                &Step::Member(name.clone()),
                self.paths(member, within),
            );
        }
        for key in ["items", "additionalProperties"] {
            if schema[key].is_object() {
                under(&mut found, &Step::Item, self.paths(&schema[key], within));
            }
        }
        for key in UNBUILT {
            let inner: Vec<&Value> = match &schema[*key] {
                Value::Array(schemas) => schemas.iter().collect(),
                Value::Object(schemas)
                    if matches!(*key, "patternProperties" | "dependentSchemas") =>
                {
                    schemas.values().collect()
                }
                inner @ Value::Object(_) => vec![inner],
                _ => Vec::new(),
            };
            for inner in inner {
                let paths = self.paths(inner, within);
                assert!(paths.is_empty(), "an open enum under `{key}` in {schema}");
            }
        }
        found
    }

    /// The least value of `schema` that follows `path`, with `word` where
    /// the path ends in an open enum.
    fn value(&self, schema: &Value, path: &[Step], word: &dyn Fn(&Value) -> Value) -> Value {
        // A `$ref` beside members is the definition's members and its own,
        // as a tagged union's arm is its tag beside the event it names.
        if let Some(reference) = schema["$ref"].as_str() {
            let (_, def) = self.named(reference);
            let (inner, outer) = match path {
                [Step::Word(_)] => return word(def),
                [Step::Ref, inner @ ..] => (inner, &[][..]),
                outer => (&[][..], outer),
            };
            return merged(
                self.members(schema, outer, word),
                self.value(def, inner, word),
            );
        }
        // An enum flattened into a struct is the struct's members too.
        let branches = schema["oneOf"].as_array().or(schema["anyOf"].as_array());
        if let Some(branches) = branches {
            let (index, inner, outer) = match path {
                [Step::Branch(index), inner @ ..] => (*index, inner, &[][..]),
                outer => (0, &[][..], outer),
            };
            let branch = self.value(&branches[index], inner, word);
            return merged(self.members(schema, outer, word), branch);
        }
        if let Some(constant) = schema.get("const") {
            return constant.clone();
        }
        if let Some(words) = schema["enum"].as_array() {
            return words[0].clone();
        }
        let types: Vec<_> = match &schema["type"] {
            Value::Array(types) => types.iter().filter_map(Value::as_str).collect(),
            kind => kind.as_str().into_iter().collect(),
        };
        if !self.all_fields && path.is_empty() && types.contains(&"null") {
            return Value::Null;
        }
        match types.iter().find(|kind| **kind != "null").copied() {
            Some("object") => self.members(schema, path, word),
            Some("array") => {
                let items = &schema["items"];
                let least = schema["minItems"]
                    .as_u64()
                    .unwrap_or(0)
                    .max(if self.all_fields { 2 } else { 0 });
                let mut array: Vec<_> = (0..least).map(|_| self.value(items, &[], word)).collect();
                if let [Step::Item, rest @ ..] = path {
                    array.push(self.value(items, rest, word));
                }
                Value::Array(array)
            }
            Some("string") => match schema["x-ritornel-id-prefix"].as_str() {
                Some(prefix) => json!(format!("{prefix}_0123456789abcdef0123456789abcdef")),
                None if schema.get("pattern").is_none() => json!("2000-01-01"),
                None if schema["pattern"]
                    == "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$" =>
                {
                    json!("00000000-0000-0000-0000-000000000000")
                }
                None => panic!("no value is made for a string of a pattern: {schema}"),
            },
            Some("integer") => schema.get("minimum").cloned().unwrap_or(json!(0)),
            None if types == ["null"] => Value::Null,
            Some("number") => json!(0),
            Some("boolean") => json!(false),
            None if schema
                .as_object()
                .unwrap()
                .keys()
                .all(|key| key == "description") =>
            {
                json!([{"type": 0, "extra": []}])
            }
            _ => panic!("no value is made for {schema}"),
        }
    }

    /// The required members of an object, and the one `path` goes through.
    fn members(&self, schema: &Value, path: &[Step], word: &dyn Fn(&Value) -> Value) -> Value {
        let properties = schema["properties"].as_object();
        let required = schema["required"].as_array().into_iter().flatten();
        let mut members: Map<String, Value> = required
            .filter_map(Value::as_str)
            .map(|name| {
                let member = &properties.unwrap()[name];
                (name.to_owned(), self.value(member, &[], word))
            })
            .collect();
        if self.all_fields {
            for (name, member) in properties.into_iter().flatten() {
                members
                    .entry(name)
                    .or_insert_with(|| self.value(member, &[], word));
            }
        }
        match path {
            [Step::Member(name), rest @ ..] => {
                let member = &properties.unwrap()[name];
                members.insert(name.clone(), self.value(member, rest, word));
            }
            [Step::Item, rest @ ..] => {
                let value = self.value(&schema["additionalProperties"], rest, word);
                members.insert("x".to_owned(), value);
            }
            [] => {}
            _ => panic!("{path:?} is no way through {schema}"),
        }
        Value::Object(members)
    }
}

/// The words an enum's schema names, in order.
fn words(schema: &Value) -> impl Iterator<Item = &Value> {
    let branches = schema["oneOf"].as_array().into_iter().flatten();
    let constants = branches.filter_map(|branch| branch.get("const"));
    constants.chain(schema["enum"].as_array().into_iter().flatten())
}

/// The first word an enum's schema names.
fn known(schema: &Value) -> Value {
    words(schema).next().unwrap().clone()
}

/// The words an enum's schema names, as serde says it expected them.
fn expected(schema: &Value) -> String {
    let quoted: Vec<_> = words(schema)
        .map(|word| format!("`{}`", word.as_str().unwrap()))
        .collect();
    match quoted.as_slice() {
        [] => "there are no variants".to_owned(),
        [one] => format!("expected {one}"),
        [one, two] => format!("expected {one} or {two}"),
        all => format!("expected one of {}", all.join(", ")),
    }
}

/// Reads a call's params by name, as the server does.
type Read = fn(Value) -> Result<(), String>;

#[derive(Default)]
struct Readers(BTreeMap<&'static str, Read>);

impl MethodVisitor for Readers {
    fn visit<M: Method>(&mut self) {
        fn read<M: Method>(params: Value) -> Result<(), String> {
            serde_json::from_value::<M::Params>(params)
                .map(drop)
                .map_err(|error| error.to_string())
        }
        self.0.insert(M::NAME, read::<M>);
    }
}

#[test]
fn every_open_word_in_params_is_refused_when_unknown() {
    let document = committed();
    let schema = Schema::new(&document);
    let mut readers = Readers::default();
    visit_methods(&mut readers);
    let mut types = BTreeSet::new();
    let mut tried = 0;
    for (method, row) in document["methods"].as_object().unwrap() {
        let params = &row["params"];
        let paths = schema.paths(params, &mut Vec::new());
        if paths.is_empty() {
            continue;
        }
        types.insert(params["$ref"].as_str().unwrap().rsplit('/').next().unwrap());
        let read = readers.0[method.as_str()];
        for path in paths {
            let Some(Step::Word(open)) = path.last() else {
                unreachable!()
            };
            let with_known = schema.value(params, &path, &known);
            read(with_known.clone())
                .unwrap_or_else(|why| panic!("{method} {path:?} {with_known}: {why}"));
            let with_unknown = schema.value(params, &path, &|_| json!(UNKNOWN));
            assert_ne!(with_known, with_unknown, "{method} {path:?}");
            let why = read(with_unknown.clone()).err().unwrap_or_else(|| {
                panic!("{method} reads {open} {UNKNOWN:?} at {path:?}: {with_unknown}")
            });
            // The refusal names the word and every word the server knows.
            let expected = format!(
                "unknown variant `{UNKNOWN}`, {}",
                expected(&schema.defs[open.as_str()])
            );
            assert_eq!(why, expected, "{method} {path:?}");
            tried += 1;
        }
    }
    // What the schema says is open in params is what the generator opened.
    let generated: BTreeSet<&str> = OPEN_IN_ANSWERS.iter().copied().collect();
    assert_eq!(schema.targets, generated);
    assert!(
        !types.is_empty() && tried >= types.len(),
        "{tried} in {types:?}"
    );
}

/// Visit every object in its enclosing request, varying one union arm at a time.
/// At a recursive reference, check the populated leaf once and stop descending.
fn visit_objects(
    schema: &Schema<'_>,
    node: &Value,
    root: &Value,
    pointer: &str,
    refs: &mut Vec<String>,
    visit: &mut impl FnMut(&Value, &str, &Value),
) {
    if let Some(reference) = node["$ref"].as_str() {
        let (_, def) = schema.named(reference);
        if refs.iter().any(|r| r == reference) {
            // Re-enter the recursive type through its finite sample's selected branch.
            let leaf = def["oneOf"].as_array().unwrap().first().unwrap();
            visit(root, pointer, leaf);
            return;
        }
        refs.push(reference.to_owned());
        visit_objects(schema, def, root, pointer, refs, visit);
        refs.pop();
    }
    if let Some(branches) = node["oneOf"].as_array().or(node["anyOf"].as_array()) {
        for branch in branches {
            let mut sample = root.clone();
            *sample.pointer_mut(pointer).unwrap() = schema.value(branch, &[], &known);
            if branch["type"] != "object" && branch.get("$ref").is_none() {
                visit(&sample, pointer, branch);
            }
            visit_objects(schema, branch, &sample, pointer, refs, visit);
        }
    }
    if node["type"] == "object" {
        visit(root, pointer, node);
        for (name, member) in node["properties"].as_object().into_iter().flatten() {
            let child = format!("{pointer}/{name}");
            visit_objects(schema, member, root, &child, refs, visit);
        }
    }
    if let Some(item) = node.get("items") {
        // Leave the first item valid to catch a reader that only checks that item.
        visit_objects(schema, item, root, &format!("{pointer}/1"), refs, visit);
    }
}

fn for_each_request(mut visit: impl FnMut(&str, &Value, &str, &Value, Read)) {
    let doc = committed();
    let mut schema = Schema::new(&doc);
    schema.all_fields = true;
    let mut readers = Readers::default();
    visit_methods(&mut readers);
    let mut walk = |method: &str, params: &Value, read: Read| {
        let sample = schema.value(params, &[], &known);
        visit_objects(
            &schema,
            params,
            &sample,
            "",
            &mut vec![],
            &mut |root, path, node| {
                visit(method, root, path, node, read);
            },
        );
    };
    for (method, row) in doc["methods"].as_object().unwrap() {
        walk(method, &row["params"], readers.0[method.as_str()]);
    }
    walk(
        "POST /v1/link",
        &json!({"$ref": "#/$defs/toServer/$defs/LinkRequest"}),
        |p| {
            serde_json::from_value::<crate::LinkRequest>(p)
                .map(drop)
                .map_err(|e| e.to_string())
        },
    );
}

fn check_shape(method: &str, root: &Value) -> Result<(), String> {
    if method == "POST /v1/link" {
        return crate::request_shape::check_link_shape(root);
    }
    crate::request_shape::params(method, root)
}

#[test]
fn populated_request_objects_agree_with_both_readers() {
    for_each_request(|method, root, path, _, read| {
        check_shape(method, root)
            .and_then(|()| read(root.clone()))
            .unwrap_or_else(|why| panic!("{method} at {path}: {why}\n{root}"));
    });
}

#[test]
fn closed_fields_object_shapes_and_discriminators_are_checked_at_depth() {
    for_each_request(|method, root, path, node, read| {
        if node["type"] != "object" {
            return;
        }
        if node["additionalProperties"] == false {
            let mut sample = root.clone();
            sample.pointer_mut(path).unwrap()[UNKNOWN] = json!(true);
            assert!(check_shape(method, &sample).is_ok(), "{method} {path}");
            let why = read(sample).expect_err("typed reader accepted an extra field");
            assert!(why.contains(UNKNOWN), "{method} {path}: {why}");
        }
        let mut sample = root.clone();
        let value = sample.pointer_mut(path).unwrap();
        *value = Value::Array(value.as_object().unwrap().values().cloned().collect());
        let why =
            check_shape(method, &sample).expect_err("shape reader accepted a positional array");
        let location = path.replace("/1", "[1]").replace('/', ".");
        assert!(
            why.ends_with(&format!("{location}: expected an object")),
            "{method}: {why}"
        );
        for (tag, member) in node["properties"].as_object().into_iter().flatten() {
            if !member["const"].is_string() {
                continue;
            }
            for index in [0, 1] {
                let mut sample = root.clone();
                sample.pointer_mut(path).unwrap()[tag] = json!(index);
                let why =
                    check_shape(method, &sample).expect_err("shape reader accepted a numeric tag");
                assert!(
                    why.ends_with(&format!("{location}.{tag}: expected a string")),
                    "{method}: {why}"
                );
            }
        }
    });
}

#[test]
fn a_positional_link_request_keeps_its_version_error_before_its_shape_error() {
    use crate::ContractRange;
    use crate::request_shape::{LinkBodyError, link_body};
    let body = |version, min| {
        serde_json::to_vec(&json!([
            "secret",
            "server_0123456789abcdef0123456789abcdef",
            "Satellite",
            "key",
            "proof",
            version,
            min
        ]))
        .unwrap()
    };
    let own = ContractRange::new(20, 18);
    assert!(matches!(
        link_body(&body(17, 17), own),
        Err(LinkBodyError::Incompatible(peer)) if peer == ContractRange::new(17, 17)
    ));
    assert!(matches!(
        link_body(&body(17, 18), own),
        Err(LinkBodyError::Invalid(why)) if why.contains("invalid contract version range")
    ));
    assert!(matches!(
        link_body(&body(19, 18), own),
        Err(LinkBodyError::Invalid(why)) if why == "body: expected an object"
    ));
}

#[test]
fn every_tagged_union_in_params_refuses_an_unknown_type() {
    let document = committed();
    let schema = Schema::tagged_unions(&document);
    let mut readers = Readers::default();
    visit_methods(&mut readers);
    let mut unions = BTreeSet::new();
    for (method, row) in document["methods"].as_object().unwrap() {
        let params = &row["params"];
        let read = readers.0[method.as_str()];
        for path in schema.paths(params, &mut Vec::new()) {
            let Some(Step::Word(union)) = path.last() else {
                unreachable!()
            };
            let least = |def: &Value| schema.value(def, &[], &|_| unreachable!());
            let with_known = schema.value(params, &path, &least);
            read(with_known.clone())
                .unwrap_or_else(|why| panic!("{method} {path:?} {with_known}: {why}"));
            let with_unknown = schema.value(params, &path, &|_| json!({ "type": UNKNOWN }));
            let why = read(with_unknown.clone()).err().unwrap_or_else(|| {
                panic!("{method} reads {union} of type {UNKNOWN:?} at {path:?}: {with_unknown}")
            });
            assert!(why.contains(UNKNOWN), "{method} {path:?}: {why}");
            unions.insert(union.clone());
        }
    }
    for union in [
        "DeviceFormat",
        "DeviceLossyTarget",
        "Mp3",
        "Predicate",
        "AlbumRef",
    ] {
        assert!(
            unions.contains(union),
            "no params were tried with {union}: {unions:?}"
        );
    }
}
