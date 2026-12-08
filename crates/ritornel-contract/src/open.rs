//! Open enums: word lists a newer server may add to. See "Schema definition
//! and code generation" in docs/internals/contract.md.

/// A word list declared with `open_enum!`, for code that keeps its words:
/// a server stores and reads back only the words it knows.
pub trait OpenEnum: Sized {
    /// The word as the wire spells it, if this side knows it.
    fn known_str(&self) -> Option<&'static str>;
    /// The word `word` names, kept as it came if this side does not know it.
    fn parse(word: &str) -> Self;
}

/// What params hold of an open enum: a word, or a list of them.
pub(crate) trait Words {
    /// Whether this side knows every word.
    fn all_known(&self) -> bool;
}

impl<T: OpenEnum> Words for T {
    fn all_known(&self) -> bool {
        self.known_str().is_some()
    }
}

impl<T: Words> Words for Option<T> {
    fn all_known(&self) -> bool {
        self.as_ref().is_none_or(Words::all_known)
    }
}

impl<T: OpenEnum> Words for Vec<T> {
    fn all_known(&self) -> bool {
        self.iter().all(Words::all_known)
    }
}

/// Reads an open enum's words as params do: a server refuses one it does
/// not know.
pub(crate) fn known<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: Words + serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    let read = T::deserialize(deserializer)?;
    if !read.all_known() {
        return Err(serde::de::Error::custom("a word this server does not know"));
    }
    Ok(read)
}

/// Refuses a word of `T` in params' JSON that this side does not know.
pub(crate) fn check_known<T: OpenEnum, E: serde::de::Error>(
    word: Option<&serde_json::Value>,
) -> Result<(), E> {
    match word.and_then(serde_json::Value::as_str) {
        Some(word) if T::parse(word).known_str().is_none() => {
            Err(E::custom("a word this server does not know"))
        }
        _ => Ok(()),
    }
}

/// Declares an open enum from one line per word: its variant and how the
/// wire spells it. A word this side does not know is read as
/// `Unrecognized` holding it as it came, and written back as it came, so a
/// value passed on, printed or relayed loses nothing. A server refuses it
/// where it reads params, with [`known`] or [`check_known`].
///
/// `in_params` keeps the type closed in `toServer` and in TypeScript, for a
/// type params take as well as answers carry.
macro_rules! open_enum {
    (in_params $($rest:tt)*) => {
        open_enum!(@ [ts(skip)] [] $($rest)*);
    };
    (@ [$($ts:tt)*] [$($schema:meta)*]
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $($(#[$doc:meta])* $variant:ident = $wire:literal,)*
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        #[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema) $(, $schema)*)]
        $vis enum $name {
            $(
                $(#[$doc])*
                #[cfg_attr(test, schemars(rename = $wire), ts(rename = $wire))]
                $variant,
            )*
            /// A word this side does not know, from a newer peer, kept as it
            /// came and written back as it came. Build one with `parse`, which
            /// never holds a word this side knows here.
            #[cfg_attr(test, schemars(skip), $($ts)*)]
            Unrecognized(String),
        }

        impl $name {
            /// Every word this side knows.
            pub const ALL: &[Self] = &[$(Self::$variant),*];

            /// The word as the wire spells it, if this side knows it.
            pub const fn known_str(&self) -> Option<&'static str> {
                match self {
                    $(Self::$variant => Some($wire),)*
                    Self::Unrecognized(_) => None,
                }
            }

            /// The word as the wire spells it.
            pub fn as_str(&self) -> &str {
                match self {
                    Self::Unrecognized(word) => word,
                    known => known.known_str().unwrap_or_default(),
                }
            }

            /// Whether this side knows the word.
            pub const fn is_known(&self) -> bool {
                self.known_str().is_some()
            }

            /// The word `word` names, kept as it came if this side does not
            /// know it.
            pub fn parse(word: &str) -> Self {
                match word {
                    $($wire => Self::$variant,)*
                    _ => Self::Unrecognized(word.to_owned()),
                }
            }
        }

        impl $crate::OpenEnum for $name {
            fn known_str(&self) -> Option<&'static str> {
                Self::known_str(self)
            }

            fn parse(word: &str) -> Self {
                Self::parse(word)
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let word = <String as ::serde::Deserialize>::deserialize(d)?;
                Ok(match word.as_str() {
                    $($wire => Self::$variant,)*
                    _ => Self::Unrecognized(word),
                })
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
    ($($rest:tt)*) => {
        open_enum!(@ [ts(untagged, type = "(string & {})")]
            [schemars(extend("x-ritornel-enum-class" = "open"))] $($rest)*);
    };
}

#[cfg(test)]
mod tests {
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    use crate::*;

    /// Reads `wire` as `T` and prints it as `ritornelctl --json` does.
    fn printed<T: DeserializeOwned + Serialize>(wire: &Value) -> Value {
        let read: T = serde_json::from_value(wire.clone()).unwrap();
        serde_json::from_str(&serde_json::to_string_pretty(&read).unwrap()).unwrap()
    }

    #[test]
    fn unknown_words_printed_and_relayed_as_they_came() {
        let error = json!({ "code": -32000, "message": "later", "data": {
            "code": "quota_spent", "retryable": true, "details": { "reason": "rate" } } });
        assert_eq!(printed::<RpcError>(&error), error);
        let subscriptions = json!({ "topics": ["servers", "weather"] });
        assert_eq!(printed::<Subscriptions>(&subscriptions), subscriptions);
        for word in ["quota_spent", "weather"] {
            assert_eq!(printed::<ErrorCode>(&json!(word)), json!(word));
            assert_eq!(printed::<ErrorReason>(&json!(word)), json!(word));
            assert_eq!(printed::<Topic>(&json!(word)), json!(word));
        }
        let code = ErrorCode::parse("quota_spent");
        assert_eq!(
            (code.as_str(), code.known_str(), code.is_known()),
            ("quota_spent", None, false)
        );
        assert_eq!(code.to_string(), "quota_spent");
    }

    #[test]
    fn known_words_round_trip_as_wire_spells_them() {
        for code in ErrorCode::ALL {
            assert!(code.is_known());
            assert_eq!(ErrorCode::parse(code.as_str()), *code);
            assert_eq!(Some(code.as_str()), code.known_str());
        }
        for reason in ErrorReason::ALL {
            assert_eq!(ErrorReason::parse(reason.as_str()), *reason);
        }
        for topic in Topic::ALL {
            assert_eq!(Topic::parse(topic.as_str()), *topic);
        }
        // Only a string is a word.
        assert!(serde_json::from_value::<ErrorCode>(json!(3)).is_err());
        assert!(serde_json::from_value::<Topic>(json!({ "topic": "servers" })).is_err());
    }

    #[test]
    fn topics_params_refuse_unknown_topic() {
        let params = json!({ "topics": ["servers", "weather"] });
        assert!(serde_json::from_value::<TopicsParams>(params).is_err());
        let params = TopicsParams {
            player_id: None,
            topics: vec![Topic::Unrecognized("weather".into())],
        };
        let written = serde_json::to_value(params).unwrap();
        assert!(serde_json::from_value::<TopicsParams>(written).is_err());
    }
}
