//! Redacted string newtypes for wire secrets and secret-carrying URLs.
//!
//! Both types serialize and deserialize transparently as JSON strings while
//! printing `"[redacted]"` in [`fmt::Debug`] and [`fmt::Display`].

use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! secret_newtype {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Wraps a secret string.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// Borrows the underlying secret text for wire transport or parsing.
            pub fn expose(&self) -> &str {
                &self.0
            }

            /// Consumes the wrapper and returns the underlying secret text.
            pub fn into_inner(self) -> String {
                self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("[redacted]")
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("[redacted]")
            }
        }
    };
}

secret_newtype!(
    /// A secret wire string such as a bearer token, socket ticket, media token, or invite secret.
    SecretString
);

secret_newtype!(
    /// A URL that embeds a secret such as an invite link or OAuth approval URL.
    SecretUrl
);

#[cfg(test)]
mod schema {
    use super::{SecretString, SecretUrl};

    macro_rules! secret_schema {
        ($($name:ident),*) => {
            $(
                impl ts_rs::TS for $name {
                    type WithoutGenerics = Self;
                    type OptionInnerType = Self;

                    fn name(_: &ts_rs::Config) -> String {
                        "string".to_owned()
                    }

                    fn inline(config: &ts_rs::Config) -> String {
                        Self::name(config)
                    }
                }

                impl schemars::JsonSchema for $name {
                    fn inline_schema() -> bool {
                        true
                    }

                    fn schema_name() -> std::borrow::Cow<'static, str> {
                        stringify!($name).into()
                    }

                    fn schema_id() -> std::borrow::Cow<'static, str> {
                        concat!(module_path!(), "::", stringify!($name)).into()
                    }

                    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                        schemars::json_schema!({
                            "type": "string",
                            "x-ritornel-secret": true,
                        })
                    }
                }
            )*
        };
    }

    secret_schema!(SecretString, SecretUrl);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_types_redact_debug_and_display_but_round_trip_on_the_wire() {
        let token = SecretString::new("SENTINEL_SECRET_VALUE");
        let url = SecretUrl::new("ritornel://link/hub#SENTINEL_URL_SECRET");
        for printed in [
            format!("{token:?}"),
            format!("{token:#?}"),
            format!("{token}"),
            format!("{url:?}"),
            format!("{url:#?}"),
            format!("{url}"),
        ] {
            assert_eq!(printed, "[redacted]");
            assert!(!printed.contains("SENTINEL"));
        }
        assert_eq!(token.expose(), "SENTINEL_SECRET_VALUE");
        assert_eq!(
            serde_json::to_string(&token).unwrap(),
            "\"SENTINEL_SECRET_VALUE\""
        );
        assert_eq!(
            serde_json::from_str::<SecretString>("\"SENTINEL_SECRET_VALUE\"").unwrap(),
            token
        );
        assert_eq!(
            serde_json::from_str::<SecretUrl>("\"ritornel://link/hub#SENTINEL_URL_SECRET\"")
                .unwrap(),
            url
        );
    }
}
