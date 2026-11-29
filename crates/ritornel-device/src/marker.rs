//! The marker in a device's storage: which target, root, epoch and run it
//! holds.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::Token;

/// The version of the marker's text.
const FORMAT: u32 = 1;

/// What `.ritornel/root.json` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootMarker {
    /// The target the storage is of.
    pub target: Token,
    /// The root, which is new for each epoch.
    pub root: Token,
    /// The epoch.
    pub epoch: u64,
    /// The last run that finished. `None` until one has.
    pub run: Option<Token>,
}

/// A marker's text that is not one this version reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadMarker;

impl fmt::Display for BadMarker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the marker cannot be read")
    }
}

impl std::error::Error for BadMarker {}

#[derive(Serialize, Deserialize)]
struct Text {
    format: u32,
    target: String,
    root: String,
    epoch: u64,
    run: Option<String>,
}

impl Token {
    /// The token in lower-case hex.
    pub fn to_hex(self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// The token this hex is of.
    pub fn from_hex(hex: &str) -> Option<Self> {
        if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let number = u128::from_str_radix(hex, 16).ok()?;
        Some(Self(number.to_be_bytes()))
    }
}

impl RootMarker {
    /// The marker's text, the same for the same marker.
    pub fn to_text(&self) -> String {
        let text = Text {
            format: FORMAT,
            target: self.target.to_hex(),
            root: self.root.to_hex(),
            epoch: self.epoch,
            run: self.run.map(Token::to_hex),
        };
        serde_json::to_string(&text).unwrap_or_default()
    }

    /// Reads a marker.
    pub fn parse(text: &str) -> Result<Self, BadMarker> {
        let text: Text = serde_json::from_str(text).map_err(|_| BadMarker)?;
        if text.format != FORMAT {
            return Err(BadMarker);
        }
        let token = |hex: &str| Token::from_hex(hex).ok_or(BadMarker);
        Ok(Self {
            target: token(&text.target)?,
            root: token(&text.root)?,
            epoch: text.epoch,
            run: text.run.as_deref().map(token).transpose()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_reads_back_and_anything_else_does_not() {
        let marker = RootMarker {
            target: Token([1; 16]),
            root: Token([0xab; 16]),
            epoch: 3,
            run: Some(Token([9; 16])),
        };
        assert_eq!(RootMarker::parse(&marker.to_text()), Ok(marker));
        let unfinished = RootMarker {
            run: None,
            ..marker
        };
        assert_eq!(RootMarker::parse(&unfinished.to_text()), Ok(unfinished));
        for text in [
            String::new(),
            "{}".to_owned(),
            marker.to_text().replace("\"format\":1", "\"format\":2"),
            marker.to_text().replace("abab", "+bab"),
        ] {
            assert_eq!(RootMarker::parse(&text), Err(BadMarker), "{text}");
        }
    }
}
