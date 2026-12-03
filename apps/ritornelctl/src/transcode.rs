//! Inspect this server's transcode settings and verify cached outputs.
use crate::cli::{Error, ServerArgs};
use crate::server;
use clap::Subcommand;
use ritornel_client::contract::methods::{TranscodePrune, TranscodeStart};
use ritornel_client::contract::{
    Id, JobState, TranscodeOutcome, TranscodeParams, TranscodePruneParams,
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
        /// Track appearance IDs to encode.
        #[arg(required = true, value_name = "id")]
        appearances: Vec<Id>,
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
            let status = server::ask(args, env, async |client| client.status().await)?
                .transcode
                .ok_or(Error::Nothing("transcode status unavailable"))?;
            if matches!(command, TranscodeCommand::Encoders(_)) {
                return server::print(
                    args,
                    out,
                    &status.encoders,
                    serde_json::to_string_pretty,
                    |list| {
                        if list.is_empty() {
                            return "No external encoders available.\n".into();
                        }
                        list.iter()
                            .map(|e| {
                                format!("{} {}  {}\n", e.family, e.version, e.formats.join(", "))
                            })
                            .collect()
                    },
                );
            }
            return server::print(args, out, &status, serde_json::to_string_pretty, |s| {
                format!(
                    "{} of {} used, {} derivatives\n{} workers\nProfiles: {}\n",
                    crate::status::size(s.used_bytes),
                    crate::status::size(s.budget_bytes.value),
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
            appearances,
        } => (
            server,
            Some(TranscodeParams {
                idempotency_key: ritornel_client::idempotency_key()?,
                profile,
                appearances,
            }),
        ),
    };
    let detail = server::ask_for(&args, env, None, async |client| {
        let started = match request {
            Some(params) => client.call::<TranscodeStart>(&params).await?,
            None => {
                client
                    .call::<TranscodePrune>(&TranscodePruneParams {
                        idempotency_key: ritornel_client::idempotency_key()?,
                    })
                    .await?
            }
        };
        crate::jobs::wait(client, started.job.job_id, |_| {}, |_| {}).await?;
        client.job(started.job.job_id).await
    })?;
    server::print(&args, out, &detail, serde_json::to_string_pretty, |d| {
        let mut text = format!("{} {}\n", d.job.kind, d.job.state.as_str());
        if let Some(e) = &d.job.error {
            text.push_str(e);
            text.push('\n')
        }
        for item in &d.transcodes {
            let outcome = match &item.outcome {
                TranscodeOutcome::Encoded {
                    key, size_bytes, ..
                } => format!("encoded  {key}  {size_bytes} bytes"),
                TranscodeOutcome::PassedThrough => "passed through".to_owned(),
                TranscodeOutcome::Blocked { reason } => format!("blocked: {}", reason.as_str()),
                TranscodeOutcome::Failed { reason } => format!("failed: {reason}"),
            };
            text.push_str(&format!("{}  {outcome}\n", item.appearance_id));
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
