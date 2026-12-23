//! The `discs.*` calls on a build that reads no CD drives.

use ritornel_contract::{
    DiscCommandParams, DiscCover, DiscCoverParams, DiscDrives, DiscRipParams, Receipt, RpcError,
};

use super::{Core, Stores};
use crate::session::Session;

fn unavailable<T>() -> Result<T, RpcError> {
    Err(RpcError::not_built("CD ripping"))
}

impl Core {
    pub(super) fn offers_discs(&self) -> bool {
        false
    }

    pub(super) fn discs_list(&self) -> Result<DiscDrives, RpcError> {
        unavailable()
    }

    pub(super) fn discs_cover(&self, _: &DiscCoverParams) -> Result<DiscCover, RpcError> {
        unavailable()
    }

    pub(super) fn discs_rip(
        &self,
        _: &Stores,
        _: &Session,
        _: &DiscRipParams,
    ) -> Result<Receipt, RpcError> {
        unavailable()
    }

    pub(super) fn discs_keep(
        &self,
        _: &Stores,
        _: &Session,
        _: &DiscCommandParams,
    ) -> Result<Receipt, RpcError> {
        unavailable()
    }

    pub(super) fn discs_stop(&self, _: &DiscCommandParams) -> Result<Receipt, RpcError> {
        unavailable()
    }

    pub(super) fn discs_eject(&self, _: &DiscCommandParams) -> Result<Receipt, RpcError> {
        unavailable()
    }
}
