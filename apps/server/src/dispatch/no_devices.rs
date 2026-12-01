//! Local device calls on a build without portable sync. A satellite has
//! already forwarded calls destined for its hub before dispatch gets here.

use std::path::Path;

use ritornel_contract::methods::{self, Method};
use ritornel_contract::{ErrorCode, RpcError};
use ritornel_engine::{LibraryStore, ServerStore};
use serde_json::Value;

use super::{Core, Stores, read_params};
use crate::session::Session;

fn unavailable<M: Method>(params: Option<Value>) -> Result<Value, RpcError> {
    read_params::<M>(params)?;
    Err(RpcError::new(
        ErrorCode::Unsupported,
        "this server was built without portable sync",
    )
    .with_detail("reason", "no_devices"))
}

impl Core {
    pub(super) fn look_at_devices(&self) {}

    /// Without the volume drivers, a registered target's folder cannot be
    /// checked for overlap, even when the device is currently attached.
    pub(super) fn check_source_folder(
        &self,
        _server: &ServerStore,
        library: &LibraryStore,
        _folder: &Path,
    ) -> Result<(), RpcError> {
        if library
            .has_sync_targets()
            .map_err(super::calls::in_library)?
        {
            return Err(RpcError::new(
                ErrorCode::Unsupported,
                "checking this folder against registered devices requires portable sync",
            )
            .with_detail("reason", "no_devices"));
        }
        Ok(())
    }

    pub(super) fn devices_call(
        &self,
        _stores: &Stores,
        _session: &Session,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        macro_rules! devices {
            ($($call:ident),+) => {
                match method {
                    $(methods::$call::NAME => unavailable::<methods::$call>(params),)+
                    _ => Err(RpcError::new(ErrorCode::Unsupported, "this server has no such method")),
                }
            };
        }
        devices!(
            DevicesList,
            DevicesGet,
            DevicesFormats,
            DevicesActions,
            DevicesMusic,
            DevicesUnmanaged,
            DevicesPlays,
            DevicesSet,
            DevicesAddFolder,
            DevicesResolve,
            DevicesSync,
            DevicesEject,
            DevicesForget
        )
    }
}
