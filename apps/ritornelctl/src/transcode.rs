//! Inspect this server's transcode settings and verify cached outputs.
use crate::cli::{Error, ServerArgs};
use crate::server;
use clap::Subcommand;
use ritornel_client::contract::methods::{JobsGet, ServerStatus, TranscodeRun};
use ritornel_client::contract::{
    JobGetParams, JobState, NoParams, TrackId, TranscodeOutcome, TranscodeParams,
    TranscodePruneParams, TranscodeRunParams,
};
use ritornel_client::local;
use std::io::Write;

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum TranscodeCommand {
    /// List detected audio encoders.
    Encoders(ServerArgs),
    /// Show cache usage, workers and profiles.
    Stats(ServerArgs),
    /// Remove unpinned encodings.
    Prune(ServerArgs),
    /// Encode the selected tracks with a profile.
    Run {
        /// Encoding profile to use.
        #[arg(long, value_name = "profile")]
        profile: String,
        /// IDs of the tracks to encode.
        #[arg(required = true, value_name = "id")]
        tracks: Vec<TrackId>,
        #[command(flatten)]
        server: ServerArgs,
    },
}

pub(crate) fn run(
    command: TranscodeCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let (args, request) = match command {
        TranscodeCommand::Stats(ref args) | TranscodeCommand::Encoders(ref args) => {
            let status = server::ask(args, env, async |client| {
                client.call::<ServerStatus>(&NoParams {}).await
            })?
            .transcode
            .ok_or(Error::Nothing("transcode status unavailable"))?;
            if matches!(command, TranscodeCommand::Encoders(_)) {
                return server::print(args, out, &status.encoders, |list| {
                    if list.is_empty() {
                        return "No external encoders available.\n".into();
                    }
                    list.iter()
                        .map(|e| format!("{} {}  {}\n", e.family, e.version, e.formats.join(", ")))
                        .collect()
                });
            }
            return server::print(args, out, &status, |s| {
                format!(
                    "{} of {} used, {} derivatives\n{} workers\nProfiles: {}\n",
                    crate::server::size(s.used_bytes),
                    crate::server::size(s.budget_bytes.value),
                    s.derivatives,
                    s.workers.value,
                    s.profiles
                        .value
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            });
        }
        TranscodeCommand::Prune(args) => (args, None),
        TranscodeCommand::Run {
            server,
            profile,
            tracks,
        } => (
            server,
            Some(TranscodeParams {
                command_id: (ritornel_client::idempotency_key()?).into(),
                profile,
                track_ids: tracks,
            }),
        ),
    };
    let detail = server::ask_for(&args, env, None, async |client| {
        let params = match request {
            Some(params) => TranscodeRunParams::Encode(params),
            None => TranscodeRunParams::Prune(TranscodePruneParams {
                command_id: (ritornel_client::idempotency_key()?).into(),
            }),
        };
        let started = client.call::<TranscodeRun>(&params).await?;
        crate::jobs::wait(client, started.job.job_id.into(), |_| {}, |_| {}).await?;
        client
            .call::<JobsGet>(&JobGetParams {
                job_id: started.job.job_id,
            })
            .await
    })?;
    server::print(&args, out, &detail, |d| {
        let mut text = format!("{} {}\n", d.job.kind, d.job.state.as_str());
        if let Some(e) = &d.job.error {
            text.push_str(&server::safe_text(e));
            text.push('\n')
        }
        for item in &d.transcodes {
            text.push_str(&format!("{}  {}\n", item.track_id, outcome(&item.outcome)));
        }
        text
    })?;
    if detail.job.state != JobState::Succeeded {
        return Err(Error::Job(detail.job.state.as_str()));
    }
    let unsent = detail
        .transcodes
        .iter()
        .filter(|item| {
            matches!(
                item.outcome,
                TranscodeOutcome::Blocked { .. } | TranscodeOutcome::Failed { .. }
            )
        })
        .count();
    if unsent > 0 {
        return Err(Error::Transcodes(unsent));
    }
    Ok(())
}

/// What became of one track, as a person reads it.
fn outcome(outcome: &TranscodeOutcome) -> String {
    match outcome {
        TranscodeOutcome::Encoded {
            key, size_bytes, ..
        } => format!("encoded  {key}  {}", server::size(*size_bytes)),
        TranscodeOutcome::PassedThrough => "passed through".to_owned(),
        TranscodeOutcome::Blocked { reason } => {
            format!("blocked: {}", server::safe_text(reason.as_str()))
        }
        TranscodeOutcome::Failed { reason } => format!("failed: {}", server::safe_text(reason)),
    }
}

#[cfg(test)]
mod tests {
    use ritornel_client::contract::TranscodeBlocked;

    use super::*;

    #[test]
    fn reason_a_newer_server_sends_is_escaped() {
        let blocked = TranscodeOutcome::Blocked {
            reason: TranscodeBlocked::parse("drm\u{1b}[2J"),
        };
        assert_eq!(outcome(&blocked), "blocked: drm\\u{1b}[2J");
        // `--json` passes it on as it came.
        let json = serde_json::to_value(&blocked).unwrap();
        assert_eq!(json["reason"], "drm\u{1b}[2J");
    }
}
