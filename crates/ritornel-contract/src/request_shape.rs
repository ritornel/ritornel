//! The object and discriminator checks at typed request readers.

use serde_json::Value;

enum Shape {
    Object(&'static [(&'static str, &'static Shape)]),
    Tagged(&'static str, &'static [(&'static str, &'static Shape)]),
    Items(&'static Shape),
    Nullable(&'static Shape),
}

use Shape::{Items, Nullable, Object, Tagged};
static OBJECT: Shape = Object(&[]);

include!("request_shape_table.rs");

impl Shape {
    // Build the path on the way out, only on error. Its keys come from the contract.
    fn check(&self, value: &Value) -> Result<(), String> {
        match self {
            Object(fields) => {
                let object = value.as_object().ok_or(": expected an object")?;
                for &(key, shape) in *fields {
                    if let Some(member) = object.get(key) {
                        shape.check(member).map_err(|why| format!(".{key}{why}"))?;
                    }
                }
            }
            Tagged(tag, branches) => {
                let object = value.as_object().ok_or(": expected an object")?;
                let name = object
                    .get(*tag)
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!(".{tag}: expected a string"))?;
                if let Some((_, shape)) = branches.iter().find(|(name_here, _)| *name_here == name)
                {
                    shape.check(value)?;
                }
            }
            Items(item) => {
                if let Some(array) = value.as_array() {
                    for (index, value) in array.iter().enumerate() {
                        item.check(value).map_err(|why| format!("[{index}]{why}"))?;
                    }
                }
            }
            Nullable(shape) if !value.is_null() => shape.check(value)?,
            Nullable(_) => {}
        }
        Ok(())
    }
}

/// Checks named params at the point where a server would deserialize them.
pub fn params(method: &str, raw: &Value) -> Result<(), String> {
    method_shape(method)
        .check(raw)
        .map_err(|why| format!("params{why}"))
}

/// Reads a link body with the version-range fallback for peers whose body has changed.
pub fn link_body(
    body: &[u8],
    own: crate::ContractRange,
) -> Result<crate::LinkRequest, LinkBodyError> {
    use crate::ContractRange;
    // Read from the bytes so duplicate fields still fail typed deserialization.
    let asked = serde_json::from_slice::<crate::LinkRequest>(body);
    let unreadable = || LinkBodyError::Invalid("that is not a request to link".to_owned());
    let raw = serde_json::from_slice::<Value>(body).map_err(|_| unreadable())?;
    if let Ok(asked) = &asked {
        let peer = ContractRange::new(asked.contract_version, asked.min_contract_version);
        if !peer.is_valid() {
            return Err(LinkBodyError::Invalid(
                "the satellite advertised an invalid contract version range".to_owned(),
            ));
        }
        if !own.overlaps(peer) {
            return Err(LinkBodyError::Incompatible(peer));
        }
    } else if let Some(peer) = ContractRange::advertised(&raw)
        && !own.overlaps(peer)
    {
        return Err(LinkBodyError::Incompatible(peer));
    }
    check_link_shape(&raw).map_err(LinkBodyError::Invalid)?;
    asked.map_err(|_| unreadable())
}

/// The HTTP link reader returns a conflict for an incompatible peer and a bad request otherwise.
#[derive(Debug)]
pub enum LinkBodyError {
    /// A readable version range outside this server's.
    Incompatible(crate::ContractRange),
    /// An invalid body or version range.
    Invalid(String),
}

pub(crate) fn check_link_shape(raw: &Value) -> Result<(), String> {
    link_shape().check(raw).map_err(|why| format!("body{why}"))
}
