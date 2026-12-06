//! Stub transcode RPC handlers when the `transcode` Cargo feature is disabled.

use super::{Core, ErrorCode, RpcError, Session, Stores};
use ritornel_contract::transcode::{JobStarted, TranscodeRunParams, TranscodeStatus};
use std::sync::atomic::AtomicBool;

pub(crate) const ENCODE_JOB: &str = "transcode.start";
pub(crate) const PRUNE_JOB: &str = "transcode.prune";

impl Core {
    pub(super) fn transcode_status(
        &self,
        _stores: &Stores,
    ) -> Result<Option<TranscodeStatus>, RpcError> {
        Ok(None)
    }

    pub(super) fn transcode_run(
        &self,
        _stores: &Stores,
        _session: &Session,
        _p: &TranscodeRunParams,
        _show_paths: bool,
    ) -> Result<JobStarted, RpcError> {
        Err(RpcError::new(
            ErrorCode::Unavailable,
            "transcode pool is unavailable",
        ))
    }

    pub(crate) fn run_transcode(&self, job: ritornel_engine::Job, _shutdown: &AtomicBool) {
        let ended = self.with_stores(|stores| {
            stores.server().finish_job(
                job.id,
                ritornel_engine::JobState::Failed,
                Some("transcoding is not enabled in this build".to_owned()),
            )
        });
        if let Some(Ok(job)) = ended {
            self.publish_job(&job);
        }
    }
}
