//! `providers.list` and `providers.set`: the services that the hub asks, and what a
//! listener says of them. See "Providers" in docs/internals/contract.md.

use std::collections::BTreeSet;

use ritornel_contract::methods::{Method, ProvidersSetCall};
use ritornel_contract::{
    CredentialState, ErrorCode, ErrorReason, Patch, Provider, ProviderChange, ProviderList,
    ProviderWait, ProviderWaitCause, ProvidersSet, Receipt, RpcError, SetBy, SetProvidersParams,
};
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
use ritornel_contract::{ProviderRequest, RequestPriority};
use ritornel_engine::Command;
use ritornel_engine::provider_state::{ProviderSetting, ProviderSettings};
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
use ritornel_source::Priority;
use tokio::time::Instant;

use super::playback::refused;
use super::{Core, Stores, fingerprint, lock};
use crate::providers::{Prepared, Providers, is_credential};

/// The key of Last.fm, which none of the others has.
const LASTFM: &str = "lastfm";

fn invalid(why: impl Into<String>) -> RpcError {
    RpcError::new(ErrorCode::Invalid, why)
}

fn free(what: &str, set_by: &SetBy) -> Result<(), RpcError> {
    if set_by.is_mutable() {
        return Ok(());
    }
    let place = match set_by {
        SetBy::Flag => "a flag that the server was started with",
        SetBy::Environment => "the server's environment",
        _ => "a file in the data directory",
    };
    let why = format!("{what} is set by {place}: change it there");
    Err(RpcError::new(ErrorCode::Conflict, why).with_reason(ErrorReason::SetElsewhere))
}

/// Refuses a change that cannot be made, before anything is.
fn check(providers: &Providers, params: &SetProvidersParams) -> Result<(), RpcError> {
    let is_of_all = params.enabled.is_some() || params.global_pause.is_some();
    if !is_of_all && params.providers.is_empty() {
        return Err(invalid("name something to change"));
    }
    if params.enabled.is_some() {
        free("whether providers are asked", &providers.enabled.set_by)?;
    }
    let mut seen = BTreeSet::new();
    for change in &params.providers {
        if !seen.insert(&*change.key) {
            return Err(invalid(format!("{} is named twice", change.key)));
        }
        check_one(providers, change)?;
    }
    Ok(())
}

fn check_one(providers: &Providers, change: &ProviderChange) -> Result<(), RpcError> {
    let ProviderChange {
        key,
        on,
        credential,
        pause,
        options,
    } = change;
    if key == LASTFM {
        return Err(invalid("Last.fm is set by `lastfm.setScrobbling`"));
    }
    let of = providers.inventory.iter().find(|of| of.key == *key);
    let of = of.ok_or_else(|| {
        RpcError::new(ErrorCode::NotFound, "this hub has no such provider")
            .with_detail("key", &**key)
    })?;
    let by_names = options.as_ref().and_then(|of| of.search_by_names);
    if on.is_none() && credential.is_omit() && pause.is_none() && by_names.is_none() {
        return Err(invalid(format!("name something to change of {}", of.name)));
    }
    if on.is_some() {
        free(&of.name, &of.on.set_by)?;
    }
    if by_names.is_some() {
        let option = of.options.search_by_names.as_ref();
        let option = option.ok_or_else(|| invalid(format!("{} has no such option", of.name)))?;
        free("searchByNames", &option.set_by)?;
    }
    if credential.is_omit() {
        return Ok(());
    }
    let held = of.credential.as_ref();
    let held = held.ok_or_else(|| invalid(format!("{} takes no credential", of.name)))?;
    free("its credential", &held.set_by)?;
    match credential {
        Patch::Set(secret) if !is_credential(key, secret.expose().trim()) => Err(invalid(format!(
            "that cannot be a credential of {}",
            of.name
        ))),
        _ => Ok(()),
    }
}

/// What of these params is kept in `server.db`: no credential.
fn settings(params: &SetProvidersParams) -> ProviderSettings {
    let providers = params.providers.iter().map(|change| {
        let options = change.options.as_ref();
        let setting = ProviderSetting {
            on: change.on,
            search_by_names: options.and_then(|of| of.search_by_names),
        };
        (change.key.clone(), setting)
    });
    ProviderSettings {
        enabled: params.enabled,
        providers: providers
            .filter(|(_, of)| *of != ProviderSetting::default())
            .collect(),
    }
}

impl Core {
    /// `providers.list`. The addresses of the providers are left out when `show_addresses`
    /// is false: one may name a server on the listener's own network.
    pub(super) fn providers_list(
        &self,
        stores: &Stores,
        show_addresses: bool,
    ) -> Result<ProviderList, RpcError> {
        let providers = self.providers();
        let mut list: Vec<Provider> = providers.inventory.clone();
        #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
        for (key, gate) in providers.gates() {
            let Some(of) = list.iter_mut().find(|of| of.key == key) else {
                continue;
            };
            of.waits = Vec::from_iter(gate.search_rests_until().map(|until| ProviderWait {
                cause: ProviderWaitCause::Search,
                ends_at_ms: self.unix_ms(until),
            }));
            let active = gate.active().into_iter().map(|of| ProviderRequest {
                priority: match of.priority {
                    Priority::Interactive => RequestPriority::Asked,
                    Priority::InView => RequestPriority::InView,
                    Priority::Background => RequestPriority::Background,
                },
                started_at_ms: self.unix_ms(of.since),
            });
            of.active = active.collect();
        }
        let global_pause = {
            let now = Instant::now();
            let availability = lock(&self.reconciler().availability);
            for of in &mut list {
                let key = &*of.key;
                let causes = [
                    (ProviderWaitCause::Global, availability.provider.get(key)),
                    (ProviderWaitCause::Hub, availability.rests.get(key)),
                ];
                let waits = causes.into_iter().filter_map(|(cause, until)| {
                    let until = until.copied().filter(|until| *until > now)?;
                    let ends_at_ms = self.unix_ms(until);
                    Some(ProviderWait { cause, ends_at_ms })
                });
                of.waits.extend(waits);
                of.waits.sort_by(|a, b| a.cause.cmp(&b.cause));
                of.pause = availability.pauses.is_set(Some(key));
                if let Some(credential) = &mut of.credential
                    && availability.denied.contains(key)
                {
                    credential.state = CredentialState::Refused;
                }
            }
            availability.pauses.is_set(None)
        };
        list.extend(self.lastfm_provider(stores)?);
        if !show_addresses {
            list.iter_mut().for_each(|of| of.url.value = None);
        }
        Ok(ProviderList {
            enabled: providers.enabled.clone(),
            global_pause,
            providers: list,
        })
    }

    /// `providers.set`: what is set is kept with the receipt in `server.db`, and a credential
    /// in a file of its own before that, so that a call that is cut off and sent again does
    /// all of it. The providers go by it at once.
    pub(super) fn providers_set(
        &self,
        stores: &Stores,
        params: &SetProvidersParams,
        show_addresses: bool,
    ) -> Result<ProvidersSet, RpcError> {
        let command = Command {
            id: params.command_id.into(),
            fingerprint: fingerprint::<ProvidersSetCall>(params)?,
        };
        let registry = self.registry();
        let _changing = registry.change();
        let done = stores.server().stored_result(command).map_err(refused)?;
        if done.is_none() {
            check(&self.providers(), params)?;
            let mut renewed = Vec::new();
            if let Err(error) = self.change_providers(stores, command, params, &mut renewed) {
                // A file may be another by now all the same, and is what counts.
                if !renewed.is_empty()
                    && let Ok(stored) = stores.server().provider_settings()
                    && let Ok(prepared) = self.prepare_providers(stores, stored, &renewed)
                {
                    self.follow_providers(prepared, &renewed);
                }
                return Err(error);
            }
        }
        Ok(ProvidersSet {
            receipt: Receipt::done(params.command_id, None),
            list: self.providers_list(stores, show_addresses)?,
        })
    }

    /// Carries a change out. All that can fail comes before the receipt is kept, so that a
    /// call that was acknowledged is in force. `renewed` gets each provider whose credential
    /// was replaced or removed, also where something fails later.
    fn change_providers<'a>(
        &self,
        stores: &Stores,
        command: Command,
        params: &'a SetProvidersParams,
        renewed: &mut Vec<&'a str>,
    ) -> Result<(), RpcError> {
        for change in &params.providers {
            let Some(credential) = change.credential.as_change() else {
                continue;
            };
            let file = self
                .registry()
                .token_file(&change.key)
                .ok_or_else(|| invalid("this server keeps no credential of that provider"))?;
            let kept = match credential {
                Some(secret) => crate::credential::write_secret(&file, secret.expose().trim()),
                None => crate::credential::remove_secret(&file),
            };
            kept.map_err(|error| {
                let why = format!("the credential could not be kept: {}", error.kind());
                RpcError::new(ErrorCode::Internal, why)
            })?;
            renewed.push(&change.key);
        }
        let changed = settings(params);
        let stored = stores.server().provider_settings().map_err(refused)?;
        let prepared = self.prepare_providers(stores, stored.with(changed.clone()), renewed)?;
        let pauses = params.providers.iter();
        let pauses = pauses.filter_map(|of| Some((Some(of.key.clone()), of.pause?)));
        let pauses = params
            .global_pause
            .map(|on| (None, on))
            .into_iter()
            .chain(pauses);
        stores
            .server()
            .set_providers(command, ProvidersSetCall::NAME, changed, pauses.collect())
            .map_err(refused)?;
        self.follow_providers(prepared, renewed);
        Ok(())
    }

    /// Makes the providers as they are to be, with every client bound to its allowance.
    fn prepare_providers(
        &self,
        stores: &Stores,
        settings: ProviderSettings,
        renewed: &[&str],
    ) -> Result<Option<Prepared>, RpcError> {
        let prepared = self.registry().prepare(settings, renewed);
        #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
        if let Some(prepared) = &prepared {
            crate::admission::bind(self, stores.server(), &prepared.providers).map_err(refused)?;
        }
        let _ = stores;
        Ok(prepared)
    }

    /// Goes by these providers from now on.
    fn follow_providers(&self, prepared: Option<Prepared>, renewed: &[&str]) {
        let could_look_up = self.providers().catalogue.is_some();
        if let Some(prepared) = prepared {
            self.registry().publish(prepared);
        }
        {
            let mut availability = lock(&self.reconciler().availability);
            for key in renewed {
                availability.forget_refusal(key);
            }
        }
        self.reconciler().wake_all();
        self.provider_hints().changed();
        if self.providers().catalogue.is_some() != could_look_up {
            // A capability that this server advertises.
            self.changed(&mut lock(&self.topology));
        }
    }

    /// A moment of the reconciler's timers, by the clock of this run.
    pub(super) fn unix_ms(&self, at: Instant) -> u64 {
        let now = Instant::now();
        let millis = |far: std::time::Duration| i64::try_from(far.as_millis()).unwrap_or(i64::MAX);
        let now_ms = self.clock_ms();
        let at_ms = match at.checked_duration_since(now) {
            Some(ahead) => now_ms.saturating_add(millis(ahead)),
            None => now_ms.saturating_sub(millis(now.saturating_duration_since(at))),
        };
        u64::try_from(at_ms).unwrap_or(0)
    }

    #[cfg(not(feature = "lastfm"))]
    fn lastfm_provider(&self, _: &Stores) -> Result<Option<Provider>, RpcError> {
        Ok(None)
    }

    /// Last.fm among the providers. It is asked for nothing that the library lacks, and
    /// neither the switch nor the pause of all holds for it.
    #[cfg(feature = "lastfm")]
    fn lastfm_provider(&self, stores: &Stores) -> Result<Option<Provider>, RpcError> {
        use ritornel_contract::{ProviderCapability, ProviderCredential, Setting};

        let Some(lastfm) = &self.registry().lastfm else {
            return Ok(None);
        };
        let session = stores.server().service_session(LASTFM).map_err(refused)?;
        let is_on = session.is_some_and(|session| session.scrobble_from_ms.is_some());
        let on = Setting {
            value: is_on,
            set_by: if is_on { SetBy::Call } else { SetBy::Default },
        };
        let can = [ProviderCapability::History, ProviderCapability::Scrobbling];
        let (state, set_by) = lastfm.credential();
        Ok(Some(Provider {
            credential: Some(ProviderCredential { state, set_by }),
            ..crate::providers::provider(
                (LASTFM, "Last.fm", ritornel_lastfm::PACE),
                ritornel_lastfm::BASE_URL,
                &can,
                on,
            )
        }))
    }
}

#[cfg(all(
    test,
    feature = "artist-pictures",
    feature = "itunes",
    feature = "discogs"
))]
mod tests;
