//! Local device calls on a build without portable sync. A satellite has
//! already forwarded calls destined for its hub before dispatch gets here.

use ritornel_contract::methods::{self, Method};
use ritornel_contract::{ErrorCode, RpcError};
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
