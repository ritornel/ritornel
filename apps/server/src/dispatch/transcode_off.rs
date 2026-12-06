//! Stub transcode RPC handlers when the `transcode` Cargo feature is disabled.

use super::{Core, DISABLED_TRANSCODE_REASON, RpcError, Session, Stores};
use ritornel_contract::transcode::{JobStarted, TranscodeRunParams, TranscodeStatus};
use std::sync::atomic::AtomicBool;

impl Core {
    pub(super) fn transcode_status(
        &self,
        _stores: &Stores,
    ) -> Result<Option<TranscodeStatus>, RpcError> {
        Ok(None)
    }

    pub(super) fn transcode_run(
        &self,
        stores: &Stores,
        _session: &Session,
        p: &TranscodeRunParams,
        show_paths: bool,
    ) -> Result<JobStarted, RpcError> {
        if let (_, Some(started)) = super::calls::transcode_replay(stores, p, show_paths)? {
            return Ok(started);
        }
        Err(RpcError::not_built("transcoding"))
    }

    pub(crate) fn run_transcode(&self, job: ritornel_engine::Job, _shutdown: &AtomicBool) {
        let (state, error) = match job.state {
            ritornel_engine::JobState::Cancelling => (ritornel_engine::JobState::Cancelled, None),
            _ => (
                ritornel_engine::JobState::Failed,
                Some(DISABLED_TRANSCODE_REASON.to_owned()),
            ),
        };
        match self.with_stores(|stores| stores.server().finish_job(job.id, state, error)) {
            Some(Ok(ended)) => self.publish_job(&ended),
            Some(Err(err)) => tracing::error!(
                job_id = %job.public_id,
                error = %err,
                "stranded transcode job end could not be saved"
            ),
            None => {}
        }
    }
}
