//! The 12 Contract 23 `discs.*` stubs on a build without `feature = "discs"`.

use ritornel_contract::{
    DiscCalibrateParams, DiscCover, DiscCoverParams, DiscDiscardParams, DiscDriveDetail,
    DiscDrives, DiscEjectParams, DiscGetParams, DiscJobStarted, DiscKeepParams, DiscListParams,
    DiscLogPage, DiscLogParams, DiscLookupParams, DiscProfileSet, DiscRipParams,
    DiscSetProfileParams, DiscVerifyParams, Receipt, RpcError,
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

    pub(super) fn discs_list(&self, _: &DiscListParams, _: bool) -> Result<DiscDrives, RpcError> {
        unavailable()
    }

    pub(super) fn discs_get(
        &self,
        _: &Stores,
        _: &DiscGetParams,
        _: bool,
    ) -> Result<DiscDriveDetail, RpcError> {
        unavailable()
    }

    pub(super) fn discs_cover(&self, _: &DiscCoverParams) -> Result<DiscCover, RpcError> {
        unavailable()
    }

    pub(super) fn discs_log(&self, _: &DiscLogParams) -> Result<DiscLogPage, RpcError> {
        unavailable()
    }

    pub(super) fn discs_lookup(
        &self,
        _: &Stores,
        _: &Session,
        _: &DiscLookupParams,
    ) -> Result<DiscJobStarted, RpcError> {
        unavailable()
    }

    pub(super) fn discs_rip(
        &self,
        _: &Stores,
        _: &Session,
        _: &DiscRipParams,
    ) -> Result<DiscJobStarted, RpcError> {
        unavailable()
    }

    pub(super) fn discs_keep(
        &self,
        _: &Stores,
        _: &Session,
        _: &DiscKeepParams,
    ) -> Result<DiscJobStarted, RpcError> {
        unavailable()
    }

    pub(super) fn discs_discard(
        &self,
        _: &Stores,
        _: &DiscDiscardParams,
    ) -> Result<Receipt, RpcError> {
        unavailable()
    }

    pub(super) fn discs_eject(&self, _: &Stores, _: &DiscEjectParams) -> Result<Receipt, RpcError> {
        unavailable()
    }

    pub(super) fn discs_calibrate(
        &self,
        _: &Stores,
        _: &Session,
        _: &DiscCalibrateParams,
    ) -> Result<DiscJobStarted, RpcError> {
        unavailable()
    }

    pub(super) fn discs_set_profile(
        &self,
        _: &Stores,
        _: &DiscSetProfileParams,
    ) -> Result<DiscProfileSet, RpcError> {
        unavailable()
    }

    pub(super) fn discs_verify(
        &self,
        _: &Stores,
        _: &Session,
        _: &DiscVerifyParams,
    ) -> Result<DiscJobStarted, RpcError> {
        unavailable()
    }
}
