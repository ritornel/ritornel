//! Property lists, as far as `diskutil` and `ioreg` write them.

use std::collections::BTreeMap;

/// A value of a property list.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Value {
    Dict(BTreeMap<String, Value>),
    Array(Vec<Value>),
    Text(String),
    Number(u64),
    Flag(bool),
    Other,
}

impl Value {
    fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Dict(all) => all.get(key),
            _ => None,
        }
    }

    pub(super) fn text(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    pub(super) fn number(&self, key: &str) -> Option<u64> {
        match self.get(key)? {
            Self::Number(number) => Some(*number),
            _ => None,
        }
    }

    pub(super) fn flag(&self, key: &str) -> Option<bool> {
        match self.get(key)? {
            Self::Flag(flag) => Some(*flag),
            _ => None,
        }
    }

    pub(super) fn array(&self, key: &str) -> impl Iterator<Item = &Self> {
        match self.get(key) {
            Some(Self::Array(all)) => all.as_slice(),
            _ => &[],
        }
        .iter()
    }
}

/// The value a property list holds.
pub(super) fn parse(text: &str) -> Option<Value> {
    let options = roxmltree::ParsingOptions {
        // It names one, which is not fetched.
        allow_dtd: true,
        ..roxmltree::ParsingOptions::default()
    };
    let document = roxmltree::Document::parse_with_options(text, options).ok()?;
    let top = document.root_element().first_element_child()?;
    Some(value(top))
}

fn value(node: roxmltree::Node<'_, '_>) -> Value {
    let text = || node.text().unwrap_or_default().to_owned();
    match node.tag_name().name() {
        "dict" => {
            let mut all = BTreeMap::new();
            let mut key = None;
            for child in node.children().filter(roxmltree::Node::is_element) {
                if child.has_tag_name("key") {
                    key = child.text().map(str::to_owned);
                } else if let Some(key) = key.take() {
                    all.insert(key, value(child));
                }
            }
            Value::Dict(all)
        }
        "array" => Value::Array(
            node.children()
                .filter(roxmltree::Node::is_element)
                .map(value)
                .collect(),
        ),
        "string" => Value::Text(text()),
        "integer" => text().trim().parse().map_or(Value::Other, Value::Number),
        "true" => Value::Flag(true),
        "false" => Value::Flag(false),
        _ => Value::Other,
    }
}
