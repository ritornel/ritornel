//! The identification calls: what was decided about which album each release
//! is, and whether the hub looks albums up by itself. See
//! docs/internals/identification.md.

use ritornel_contract::{
    IdentificationList, IdentificationListParams, IdentificationSettings, RpcError,
};

use super::playback::refused;
use super::{Core, Stores};

impl Core {
    /// `identification.list`: one page of the decisions.
    pub(super) fn identification_list(
        &self,
        stores: &Stores,
        params: &IdentificationListParams,
    ) -> Result<IdentificationList, RpcError> {
        self.library(stores, |library| {
            library.identifications(params).map_err(refused)
        })
    }

    /// `identification.settings`: whether the hub looks albums up by itself.
    pub(super) fn identification_settings(
        &self,
        stores: &Stores,
    ) -> Result<IdentificationSettings, RpcError> {
        self.library(stores, |_| Ok(()))?;
        Ok(IdentificationSettings {
            lookups: self.services.online.is_some(),
        })
    }
}
