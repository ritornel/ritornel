//! Tri-state patch field distinguishing omitted, explicit `null` reset, and set.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A tri-state field in a partial-update request.
///
/// Fields using `Patch<T>` must carry
/// `#[serde(default, skip_serializing_if = "Patch::is_omit")]` and
/// `#[cfg_attr(test, ts(optional))]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Patch<T> {
    /// Leave the existing value unchanged (field omitted on the wire).
    #[default]
    Omit,
    /// Reset or clear the value (explicit `null` on the wire).
    Clear,
    /// Replace the value with `T`.
    Set(T),
}

impl<T> Patch<T> {
    /// Whether the field should be left unchanged and omitted on the wire.
    pub const fn is_omit(&self) -> bool {
        matches!(self, Self::Omit)
    }

    /// Converts an `Option<T>` patch value (`Some(v)` -> `Set(v)`, `None` -> `Clear`).
    pub fn from_option(value: Option<T>) -> Self {
        value.map_or(Self::Clear, Self::Set)
    }

    /// Returns `Some(Some(&T))` for `Set`, `Some(None)` for `Clear`, and `None` for `Omit`.
    pub fn as_change(&self) -> Option<Option<&T>> {
        match self {
            Self::Omit => None,
            Self::Clear => Some(None),
            Self::Set(value) => Some(Some(value)),
        }
    }

    /// Converts into `Some(Some(T))` for `Set`, `Some(None)` for `Clear`, and `None` for `Omit`.
    pub fn into_change(self) -> Option<Option<T>> {
        match self {
            Self::Omit => None,
            Self::Clear => Some(None),
            Self::Set(value) => Some(Some(value)),
        }
    }
}

impl<T> From<Option<Option<T>>> for Patch<T> {
    fn from(change: Option<Option<T>>) -> Self {
        match change {
            None => Self::Omit,
            Some(None) => Self::Clear,
            Some(Some(value)) => Self::Set(value),
        }
    }
}

impl<T: Serialize> Serialize for Patch<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Omit => Err(serde::ser::Error::custom(
                "Patch::Omit must be skipped with skip_serializing_if = \"Patch::is_omit\"",
            )),
            Self::Clear => serializer.serialize_none(),
            Self::Set(value) => value.serialize(serializer),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Patch<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::from_option(Option::<T>::deserialize(deserializer)?))
    }
}

#[cfg(test)]
mod schema {
    use super::Patch;

    impl<T> ts_rs::IsOption for Patch<T> {
        type Inner = Option<T>;
    }

    impl<T: ts_rs::TS> ts_rs::TS for Patch<T> {
        type WithoutGenerics = Patch<ts_rs::Dummy>;
        type OptionInnerType = Self;

        fn name(config: &ts_rs::Config) -> String {
            format!("{} | null", T::name(config))
        }

        fn inline(config: &ts_rs::Config) -> String {
            format!("{} | null", T::inline(config))
        }

        fn visit_dependencies(visitor: &mut impl ts_rs::TypeVisitor)
        where
            Self: 'static,
        {
            T::visit_dependencies(visitor);
        }

        fn visit_generics(visitor: &mut impl ts_rs::TypeVisitor)
        where
            Self: 'static,
        {
            T::visit_generics(visitor);
        }
    }

    impl<T: schemars::JsonSchema> schemars::JsonSchema for Patch<T> {
        fn inline_schema() -> bool {
            true
        }

        fn schema_name() -> std::borrow::Cow<'static, str> {
            format!("Patch_of_{}", T::schema_name()).into()
        }

        fn schema_id() -> std::borrow::Cow<'static, str> {
            format!("{}::Patch<{}>", module_path!(), T::schema_id()).into()
        }

        fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
            let mut schema = Option::<T>::json_schema(generator);
            schema.insert("x-ritornel-patch".to_owned(), serde_json::Value::Bool(true));
            schema
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
    #[serde(rename_all = "camelCase")]
    struct Sample {
        #[serde(default, skip_serializing_if = "Patch::is_omit")]
        #[cfg_attr(test, ts(optional))]
        icon_key: Patch<String>,
        #[serde(default, skip_serializing_if = "Patch::is_omit")]
        #[cfg_attr(test, ts(optional))]
        limit: Patch<u32>,
    }

    #[test]
    fn patch_distinguishes_omit_clear_and_set() {
        let omitted: Sample = serde_json::from_value(json!({})).unwrap();
        assert_eq!(omitted.icon_key, Patch::Omit);
        assert_eq!(omitted.limit, Patch::Omit);
        assert_eq!(serde_json::to_value(&omitted).unwrap(), json!({}));

        let cleared: Sample =
            serde_json::from_value(json!({ "iconKey": null, "limit": null })).unwrap();
        assert_eq!(cleared.icon_key, Patch::Clear);
        assert_eq!(cleared.limit, Patch::Clear);
        assert_eq!(
            serde_json::to_value(&cleared).unwrap(),
            json!({ "iconKey": null, "limit": null })
        );

        let set: Sample =
            serde_json::from_value(json!({ "iconKey": "cover", "limit": 42 })).unwrap();
        assert_eq!(set.icon_key, Patch::Set("cover".to_owned()));
        assert_eq!(set.limit, Patch::Set(42));
        assert_eq!(
            serde_json::to_value(&set).unwrap(),
            json!({ "iconKey": "cover", "limit": 42 })
        );
        assert!(serde_json::to_value(&Patch::<String>::Omit).is_err());
    }
}
