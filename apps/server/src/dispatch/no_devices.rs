//! Local device calls on a build without portable sync. A satellite has
//! already forwarded calls destined for its hub before dispatch gets here.

use std::path::Path;

use ritornel_contract::RpcError;
use ritornel_contract::methods::{self, Method};
use ritornel_engine::{LibraryStore, ServerStore};
use serde_json::Value;

use super::{Core, read_params};
use crate::session::Session;

fn unavailable<M: Method>(params: Option<Value>) -> Result<Value, RpcError> {
    read_params::<M>(params)?;
    Err(RpcError::not_built("portable sync"))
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
            return Err(RpcError::not_built("portable sync"));
        }
        Ok(())
    }

    pub(super) fn devices_call(
        &self,
        _session: &Session,
        method: super::DeviceMethod,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        if self.with_stores(|_| ()).is_none() {
            return Err(RpcError::new(
                ritornel_contract::ErrorCode::Unavailable,
                "the server is stopping",
            ));
        }
        use super::DeviceMethod;
        match method {
            DeviceMethod::List => unavailable::<methods::DevicesList>(params),
            DeviceMethod::Get => unavailable::<methods::DevicesGet>(params),
            DeviceMethod::Formats => unavailable::<methods::DevicesFormats>(params),
            DeviceMethod::Actions => unavailable::<methods::DevicesActions>(params),
            DeviceMethod::Music => unavailable::<methods::DevicesMusic>(params),
            DeviceMethod::Unmanaged => unavailable::<methods::DevicesUnmanaged>(params),
            DeviceMethod::Plays => unavailable::<methods::DevicesPlays>(params),
            DeviceMethod::Set => unavailable::<methods::DevicesSet>(params),
            DeviceMethod::AddFolder => unavailable::<methods::DevicesAddFolder>(params),
            DeviceMethod::Resolve => unavailable::<methods::DevicesResolve>(params),
            DeviceMethod::Sync => unavailable::<methods::DevicesSync>(params),
            DeviceMethod::Eject => unavailable::<methods::DevicesEject>(params),
            DeviceMethod::Forget => unavailable::<methods::DevicesForget>(params),
        }
    }
}
