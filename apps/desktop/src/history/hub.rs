//! The one way a History request leaves the page ("History tab and Lean back"
//! in docs/internals/desktop.md).

use std::sync::Arc;

use gpui::{Context, Task};
use ritornel_client::Error;
use ritornel_contract::ServerRole;
use ritornel_contract::methods::{HistorySpanCall, Method};
use tokio::task::JoinError;

use super::HistoryPage;
use crate::net::{Net, invalid, no_library, not_found};

/// A connected hub that answers the page's reads. Only [`Hub::of`] makes one,
/// from the connection it checked, so nothing can be asked of an older hub.
#[derive(Clone)]
pub(super) struct Hub(Arc<Net>);

/// Why a read has no answer.
pub(super) enum RpcFailure {
    NoLibrary,
    NotFound,
    Invalid(String),
    Other(String),
}

type Answer<M> = Result<<M as Method>::Result, RpcFailure>;

impl Hub {
    /// `None` when the server, or the hub behind a satellite, is known to speak
    /// a contract older than the page's reads, which all came with
    /// `history.span`.
    pub(super) fn of(net: &Arc<Net>) -> Option<Self> {
        // Asked many times a frame, and nearly always yes, which takes no copy of
        // the descriptor to say.
        if !net.client.can::<HistorySpanCall>()
            && let Some(desc) = net.client.descriptor()
        {
            let hub = match desc.server.role {
                ServerRole::Satellite => desc.hub_contract_version,
                ServerRole::Hub | ServerRole::Unassigned => None,
            };
            let spoken = desc.server.contract_version;
            if hub.map_or(spoken, |hub| hub.min(spoken)) < HistorySpanCall::SINCE {
                return None;
            }
        }
        Some(Self(Arc::clone(net)))
    }

    /// Asks the hub and hands its answer to the page. A hub that answers is one
    /// to try again with what it failed to before.
    pub(super) fn ask<M: Method>(
        self,
        params: M::Params,
        cx: &mut Context<HistoryPage>,
        then: impl FnOnce(&mut HistoryPage, Answer<M>, &mut Context<HistoryPage>) + 'static,
    ) -> Task<()>
    where
        M::Params: Send + Sync + 'static,
        M::Result: Send + 'static,
    {
        let client = Arc::clone(&self.0.client);
        let read = self
            .0
            .rt()
            .spawn(async move { client.call::<M>(&params).await });
        cx.spawn(async move |this, cx| {
            let answer = flatten(read.await);
            let _ = this.update(cx, |page, cx| {
                let answered = answer.is_ok();
                then(page, answer, cx);
                page.after_answer(answered, cx);
            });
        })
    }
}

fn flatten<T>(answer: Result<Result<T, Error>, JoinError>) -> Result<T, RpcFailure> {
    match answer {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) if no_library(&error) => Err(RpcFailure::NoLibrary),
        Ok(Err(error)) if not_found(&error) => Err(RpcFailure::NotFound),
        Ok(Err(error)) if invalid(&error) => Err(RpcFailure::Invalid(error.to_string())),
        Ok(Err(error)) => Err(RpcFailure::Other(error.to_string())),
        Err(error) => Err(RpcFailure::Other(error.to_string())),
    }
}
