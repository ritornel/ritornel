//! Every call's params refuse a word of an open enum the server does not
//! know, wherever the enum sits in them.
//!
//! An `in_params` open enum is open where a server writes it and closed in
//! `toServer`. Which ones those are, and which params take them, is read
//! from the committed `contract/contract.json`, not from a list kept here:
//! a new open enum in params, or new params that take one, is held to the
//! rule when it lands. For each place an enum can sit in a call's params,
//! the test builds the least params that hold it there, and reads them as
//! the server does, through the method's params type: with a word the
//! server knows they are read, and with one it does not they are refused.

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
    /// The open enums params take: open where a server writes them, and
    /// defined in `toServer` too.
    open: BTreeSet<&'a str>,
}

impl<'a> Schema<'a> {
    fn new(document: &'a Value) -> Self {
        let defs = document["$defs"][TO_SERVER]["$defs"].as_object().unwrap();
        let answers = document["$defs"][FROM_SERVER]["$defs"].as_object().unwrap();
        let open = answers
            .iter()
            .filter(|(name, schema)| {
                schema["x-ritornel-enum-class"] == "open" && defs.contains_key(*name)
            })
            .map(|(name, _)| name.as_str())
            .collect();
        Self { defs, open }
    }

    fn named(&self, reference: &str) -> (&'a str, &'a Value) {
        let name = reference.rsplit('/').next().unwrap();
        let (name, schema) = self.defs.get_key_value(name).unwrap();
        (name, schema)
    }

    /// Every way from `schema` to an open enum within it. `within` holds
    /// the definitions on the way, so a recursive one is followed once.
    fn paths(&self, schema: &'a Value, within: &mut Vec<&'a str>) -> Vec<Vec<Step>> {
        let mut found = Vec::new();
        if let Some(reference) = schema["$ref"].as_str() {
            let (name, def) = self.named(reference);
            if self.open.contains(name) {
                found.push(vec![Step::Word(name.to_owned())]);
            } else if !within.contains(&name) {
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
        if path.is_empty() && types.contains(&"null") {
            return Value::Null;
        }
        match types.iter().find(|kind| **kind != "null").copied() {
            Some("object") => self.members(schema, path, word),
            Some("array") => {
                let items = &schema["items"];
                let least = schema["minItems"].as_u64().unwrap_or(0);
                let mut array: Vec<_> = (0..least).map(|_| self.value(items, &[], word)).collect();
                if let [Step::Item, rest @ ..] = path {
                    array.push(self.value(items, rest, word));
                }
                Value::Array(array)
            }
            Some("string") => match schema["x-ritornel-id-prefix"].as_str() {
                Some(prefix) => json!(format!("{prefix}_0123456789abcdef0123456789abcdef")),
                None if schema.get("pattern").is_none() => json!("x"),
                None => panic!("no value is made for a string of a pattern: {schema}"),
            },
            Some("integer") => schema.get("minimum").cloned().unwrap_or(json!(0)),
            Some("number") => json!(0),
            Some("boolean") => json!(false),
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
    assert_eq!(schema.open, generated);
    assert!(
        !types.is_empty() && tried >= types.len(),
        "{tried} in {types:?}"
    );
}
