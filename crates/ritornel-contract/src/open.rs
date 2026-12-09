//! Open enums: word lists a newer server may add to. See "Schema definition
//! and code generation" in docs/internals/contract.md.

/// A word list declared with `open_enum!`, for code that keeps its words:
/// a server stores and reads back only the words it knows.
pub trait OpenEnum: Sized {
    /// Every word this side knows, as the wire spells it.
    const WORDS: &'static [&'static str];
    /// The word as the wire spells it.
    fn as_str(&self) -> &str;
    /// The word as the wire spells it, if this side knows it.
    fn known_str(&self) -> Option<&'static str>;
    /// The word `word` names, kept as it came if this side does not know it.
    fn parse(word: &str) -> Self;
}

/// What params hold of an open enum: a word, or a list of them.
pub(crate) trait Words {
    /// Every word this side knows of the enum, as the wire spells it.
    const KNOWN: &'static [&'static str];
    /// The first word held that this side does not know.
    fn unknown(&self) -> Option<&str>;
}

impl<T: OpenEnum> Words for T {
    const KNOWN: &'static [&'static str] = T::WORDS;

    fn unknown(&self) -> Option<&str> {
        self.known_str().is_none().then(|| self.as_str())
    }
}

impl<T: Words> Words for Option<T> {
    const KNOWN: &'static [&'static str] = T::KNOWN;

    fn unknown(&self) -> Option<&str> {
        self.as_ref().and_then(Words::unknown)
    }
}

impl<T: OpenEnum> Words for Vec<T> {
    const KNOWN: &'static [&'static str] = T::WORDS;

    fn unknown(&self) -> Option<&str> {
        self.iter().find_map(Words::unknown)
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
    if let Some(word) = read.unknown() {
        return Err(serde::de::Error::unknown_variant(word, T::KNOWN));
    }
    Ok(read)
}

/// Refuses a word of `T` in params' JSON that this side does not know.
pub(crate) fn check_known<T: OpenEnum, E: serde::de::Error>(
    word: Option<&serde_json::Value>,
) -> Result<(), E> {
    match word.and_then(serde_json::Value::as_str) {
        Some(word) if T::parse(word).known_str().is_none() => {
            Err(E::unknown_variant(word, T::WORDS))
        }
        _ => Ok(()),
    }
}

/// A value of `T` where a server writes it whole as one answer's part: one
/// this side reads, or an object a newer server writes that it cannot. `T`
/// stays closed in params and at rest; only the place it sits in an answer is
/// open.
///
/// Read from a JSON object: as `T` when `T` reads it, and otherwise kept
/// whole as `Unrecognized`, whether its tag is one this side does not know
/// or its body is one it cannot read. Anything but an object is refused.
/// Written back as it came, so a value printed (`ritornelctl --json`) or
/// relayed loses nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum OpenValue<T> {
    /// A value this side reads.
    #[cfg_attr(test, ts(untagged))]
    Known(T),
    /// An object a newer server writes, kept as it came.
    #[cfg_attr(test, ts(untagged, type = "{ readonly [member: string]: unknown }"))]
    Unrecognized(serde_json::Map<String, serde_json::Value>),
}

impl<T> OpenValue<T> {
    /// The value, if this side reads it.
    pub const fn known(&self) -> Option<&T> {
        match self {
            Self::Known(value) => Some(value),
            Self::Unrecognized(_) => None,
        }
    }
}

impl<T> From<T> for OpenValue<T> {
    fn from(value: T) -> Self {
        Self::Known(value)
    }
}

impl<T: serde::Serialize> serde::Serialize for OpenValue<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Known(value) => value.serialize(serializer),
            Self::Unrecognized(object) => object.serialize(serializer),
        }
    }
}

impl<'de, T: serde::de::DeserializeOwned> serde::Deserialize<'de> for OpenValue<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let object = serde_json::Map::deserialize(deserializer)?;
        Ok(match T::deserialize(&object) {
            Ok(value) => Self::Known(value),
            Err(_) => Self::Unrecognized(object),
        })
    }
}

/// Inline where it sits: `T`, or any object, marked open.
#[cfg(test)]
impl<T: schemars::JsonSchema> schemars::JsonSchema for OpenValue<T> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        format!("OpenValue_of_{}", T::schema_name()).into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "anyOf": [generator.subschema_for::<T>(), { "type": "object" }],
            "x-ritornel-enum-class": "open",
        })
    }
}

/// A word of `T` as a server writes it: one of `T`, or one a newer server
/// adds. Params take only `T`.
// TypeScript's view of an `in_params` open enum where only a server writes
// it, through `ts(concrete)`. Rust reads both the same.
#[cfg(test)]
#[derive(Debug, ts_rs::TS)]
pub enum Open<T> {
    /// A word this side knows.
    #[ts(untagged)]
    Known(T),
    /// A word a newer server adds.
    #[ts(untagged, type = "(string & {})")]
    Unrecognized(String),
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
            const WORDS: &'static [&'static str] = &[$($wire),*];

            fn as_str(&self) -> &str {
                Self::as_str(self)
            }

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

    mod open_value {
        use super::*;

        fn read(wire: &Value) -> Result<OpenValue<DeviceFormat>, serde_json::Error> {
            serde_json::from_value(wire.clone())
        }

        #[test]
        fn known_is_read_and_written_as_its_type() {
            let wire = json!({ "type": "lossless", "hiRes": "cd" });
            let read = read(&wire).unwrap();
            let lossless = DeviceFormat::Lossless {
                hi_res: DeviceHiRes::Cd,
            };
            assert_eq!(read.known(), Some(&lossless));
            assert_eq!(serde_json::to_value(&read).unwrap(), wire);
        }

        #[test]
        fn unknown_variant_kept_whole() {
            let wire = json!({ "type": "aac", "bitrateKbps": 256, "profile": { "he": true } });
            let read = read(&wire).unwrap();
            assert!(matches!(&read, OpenValue::Unrecognized(kept) if kept["type"] == "aac"));
            assert_eq!(printed::<OpenValue<DeviceFormat>>(&wire), wire);
        }

        #[test]
        fn known_variant_with_unreadable_body_kept_whole() {
            let wire = json!({
                "type": "encode",
                "target": { "type": "mp3", "mode": { "type": "abr", "bitrateKbps": 192 } },
            });
            assert_eq!(read(&wire).unwrap().known(), None);
            assert_eq!(printed::<OpenValue<DeviceFormat>>(&wire), wire);
        }

        #[test]
        fn non_object_refused() {
            for wire in [
                json!(42),
                json!("lossless"),
                json!([]),
                json!(null),
                json!(true),
            ] {
                assert!(read(&wire).is_err(), "{wire}");
            }
        }
    }

    #[test]
    fn a_newer_servers_setting_origin_and_source_kind_are_kept() {
        let setting = json!({ "value": "on", "setBy": "policy" });
        let read: OptionalSetting = serde_json::from_value(setting.clone()).unwrap();
        assert_eq!(read.set_by, SetBy::parse("policy"));
        assert_eq!(printed::<OptionalSetting>(&setting), setting);
        let source = json!({
            "sourceId": "source_0123456789abcdef0123456789abcdef",
            "name": "shared",
            "kind": "network",
        });
        let read: Source = serde_json::from_value(source.clone()).unwrap();
        assert_eq!(
            (read.kind.as_str(), read.kind.is_known()),
            ("network", false)
        );
        assert_eq!(printed::<Source>(&source), source);
    }

    #[test]
    fn invite_params_refuse_unknown_role() {
        let params = json!({ "role": "curator" });
        assert!(serde_json::from_value::<LinkInviteParams>(params).is_err());
        let params = json!({ "role": "personal" });
        let read: LinkInviteParams = serde_json::from_value(params).unwrap();
        assert_eq!(read.role, Some(TokenRole::Personal));
        let params = LinkInviteParams {
            role: Some(TokenRole::parse("curator")),
            ..LinkInviteParams::default()
        };
        let written = serde_json::to_value(params).unwrap();
        assert!(serde_json::from_value::<LinkInviteParams>(written).is_err());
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
