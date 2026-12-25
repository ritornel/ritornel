//! The identification call: what was decided about which album each release is,
//! and whether the hub looks albums up by itself. See
//! docs/internals/identification.md.

use ritornel_contract::{IdentificationList, IdentificationListParams, RpcError};

use super::playback::refused;
use super::{Core, Stores};

impl Core {
    /// `identification.list`: one page of the decisions, and whether the hub
    /// looks albums up by itself.
    pub(super) fn identification_list(
        &self,
        stores: &Stores,
        params: &IdentificationListParams,
    ) -> Result<IdentificationList, RpcError> {
        let lookups = self.services.online.is_some();
        self.library(stores, |library| {
            library.identifications(params, lookups).map_err(refused)
        })
    }
}
