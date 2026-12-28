//! The services that the hub asks for what the library lacks, and what a
//! listener says of them: `providers.list` and `providers.set`. See
//! "Providers" in docs/internals/contract.md.

use serde::{Deserialize, Serialize};

use crate::{CommandId, OptionalSetting, Patch, SecretString, SetBy, Setting};

open_enum! {
    /// What the hub asks a provider for.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    pub enum ProviderCapability {
        /// Which album a release is.
        Identification = "identification",
        /// Who made an album.
        Credits = "credits",
        /// Covers of albums.
        Covers = "covers",
        /// Portraits of artists.
        Portraits = "portraits",
        /// Wide pictures of artists.
        Headers = "headers",
        /// Plays from before, to import.
        History = "history",
        /// It takes what is played here.
        Scrobbling = "scrobbling",
    }
}

open_enum! {
    /// How the credential of a provider stands. The credential itself is never
    /// sent.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    pub enum CredentialState {
        /// There is none, so the provider is not asked.
        None = "none",
        /// There is one. Whether it is used is said by the provider's switch.
        Set = "set",
        /// One was given that cannot be used, such as a file that other users
        /// can read. The server's log says why.
        Unusable = "unusable",
        /// The provider refused it, and is asked nothing before it is given
        /// another or the server restarts.
        Refused = "refused",
    }
}

open_enum! {
    /// Why a provider is left alone for a while.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    #[derive(PartialOrd, Ord)]
    pub enum ProviderWaitCause {
        /// The provider asked for it, for all requests.
        Global = "global",
        /// The provider asked for it, for searches alone.
        Search = "search",
        /// It gave no usable answer to several requests in a row, so the hub
        /// asks it nothing for a while.
        Hub = "hub",
    }
}

open_enum! {
    /// Who a request is for, which decides what is sent first.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    pub enum RequestPriority {
        /// A listener asked for it and waits.
        Asked = "asked",
        /// It is for what a client has in [focus](crate::methods::Focus).
        InView = "in_view",
        /// Nobody waits for it.
        Background = "background",
    }
}

/// The credential of a provider, without the credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProviderCredential {
    /// How it stands.
    #[cfg_attr(test, ts(as = "crate::open::Open<CredentialState>"))]
    pub state: CredentialState,
    /// What gave it: `call` for one that `providers.set` keeps, `default` for the
    /// one that a build comes with, and `file` for a key file of the listener's.
    pub set_by: SetBy,
}

/// Until when a provider is left alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProviderWait {
    /// Why.
    #[cfg_attr(test, ts(as = "crate::open::Open<ProviderWaitCause>"))]
    pub cause: ProviderWaitCause,
    /// When it is over, as Unix milliseconds.
    pub ends_at_ms: u64,
}

/// A request to a provider that is under way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProviderRequest {
    /// Who it is for.
    #[cfg_attr(test, ts(as = "crate::open::Open<RequestPriority>"))]
    pub priority: RequestPriority,
    /// When it was sent, as Unix milliseconds.
    pub started_at_ms: u64,
}

/// What can be set of one provider and of no other. Each is left out by a
/// provider that has no such option.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ProviderOptions {
    /// Whether iTunes is asked by an album's artist and title, and not by its
    /// barcode alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_by_names: Option<Setting<bool>>,
}

/// A service that the hub asks, as it is now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Provider {
    /// Its stable key, such as `discogs`.
    pub key: String,
    /// Its name, as in "Data provided by Discogs".
    pub name: String,
    /// What it is asked for.
    #[cfg_attr(test, ts(as = "Vec<crate::open::Open<ProviderCapability>>"))]
    pub capabilities: Vec<ProviderCapability>,
    /// Its own switch. It is asked only while `enabled` is on as well. For Last.fm
    /// it is whether plays are scrobbled, which `lastfm.setScrobbling` sets.
    pub on: Setting<bool>,
    /// How its credential stands. Left out for a provider that takes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<ProviderCredential>,
    /// The address it is asked at. Its value is hidden from a caller without
    /// `folders:manage`, and so from every client of a satellite.
    pub url: OptionalSetting,
    /// The least time between the starts of two requests to it, in
    /// milliseconds.
    pub pace_ms: u64,
    /// What else can be set of it.
    pub options: ProviderOptions,
    /// Whether it is paused by itself, whatever `globalPause` is.
    pub pause: bool,
    /// Why it is left alone now, each cause once. The latest end counts.
    pub waits: Vec<ProviderWait>,
    /// The requests to it that are under way, oldest first.
    pub active: Vec<ProviderRequest>,
}

/// The result of `providers.list`. It carries no revision, as much of it is not
/// stored: a client reads it again on the `providers` event, and whenever it
/// connects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProviderList {
    /// Whether the hub asks any provider for what the library lacks. Last.fm does
    /// not go by it.
    pub enabled: Setting<bool>,
    /// Whether all of them are paused, those that are connected later among them.
    /// Last.fm does not go by it.
    pub global_pause: bool,
    /// The providers that this build has, always in the same order.
    pub providers: Vec<Provider>,
}

/// What to change of a provider's options, each left out to keep it as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct ProviderOptionsChange {
    /// Whether iTunes is asked by an album's artist and title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_by_names: Option<bool>,
}

/// What to change of one provider, each left out to keep it as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct ProviderChange {
    /// Which provider, by its key.
    pub key: String,
    /// Its switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    /// Its credential, or null to forget the one that was set by this call before.
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub credential: Patch<SecretString>,
    /// Whether it is paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause: Option<bool>,
    /// Its options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<ProviderOptionsChange>,
}

/// The params of `providers.set`: what to change, each left out to keep it as it
/// is. At least one thing is given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct SetProvidersParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// Whether the hub asks any provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Whether all of them are paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_pause: Option<bool>,
    /// The providers to change, each once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<ProviderChange>>"))]
    pub providers: Vec<ProviderChange>,
}

/// The result of `providers.set`: the receipt, and the providers as
/// `providers.list` now gives them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProvidersSet {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: crate::Receipt,
    /// The providers, as they are now.
    pub list: ProviderList,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn credential_is_set_cleared_or_kept_and_never_shown() {
        let read = |change| serde_json::from_value::<ProviderChange>(change).unwrap();
        assert!(read(json!({"key": "discogs"})).credential.is_omit());
        let cleared = read(json!({"key": "discogs", "credential": null}));
        assert_eq!(cleared.credential, Patch::Clear);
        let set = read(json!({"key": "discogs", "credential": "SENTINEL"}));
        assert!(!format!("{set:?}").contains("SENTINEL"));
        let Patch::Set(secret) = set.credential else {
            panic!("it is set");
        };
        assert_eq!(secret.expose(), "SENTINEL");
    }
}
