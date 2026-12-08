//! `ritornelctl inspect runtime`: on-demand runtime, audio pipeline, outbox,
//! and satellite link diagnostics. See "Runtime and log diagnostics" in
//! docs/internals/server.md.

use std::io::Write;

use ritornel_client::Client;
use ritornel_client::contract::methods::{LinkStatusCall, OpsRuntime, ServerStatus};
use ritornel_client::contract::{
    Id, NoParams, OpsRuntimeParams, RuntimeCounter, RuntimeSnapshot, ServerId, StorageStatus,
};
use ritornel_client::local;

use crate::cli::{Error, InspectCommand, ServerArgs};
use crate::server;

/// Matches a server name against the known server candidates (ASCII
/// case-insensitively with an exact-case tie-break) and returns `None` for
/// `local_id` or `Some(id)` for a reachable satellite.
fn match_server(
    local_id: Id,
    candidates: &[(Id, String, bool)],
    target: &str,
) -> Result<Option<Id>, Error> {
    match server::match_name(candidates, target, |(_, name, _)| name.as_str()) {
        server::NameMatch::NotFound => Err(Error::Nothing("no server has that name")),
        server::NameMatch::Ambiguous => Err(Error::Nothing(
            "more than one server has that name: use its ID",
        )),
        server::NameMatch::One(&(_, _, false)) => Err(Error::Nothing("the named server is away")),
        server::NameMatch::One(&(server_id, _, true)) => {
            Ok((server_id != local_id).then_some(server_id))
        }
    }
}

/// Resolves `--on <name|id>` for diagnostic commands: an ID is passed straight
/// through to the server (which routes to that satellite or answers locally for
/// its own ID); otherwise the name is resolved against `server.status` and
/// `link.status`.
pub(crate) async fn resolve_server(
    client: &Client,
    on: Option<&str>,
) -> Result<Result<Option<Id>, Error>, ritornel_client::Error> {
    let Some(name) = on else {
        return Ok(Ok(None));
    };
    if let Ok(id) = name.parse::<ServerId>() {
        return Ok(Ok(Some(id.into())));
    }
    let local = client.call::<ServerStatus>(&NoParams {}).await?;
    let link = client.call::<LinkStatusCall>(&NoParams {}).await?;
    let mut candidates = Vec::with_capacity(1 + link.satellites.len());
    candidates.push((local.server_id.into(), local.name, true));
    for sat in link.satellites {
        candidates.push((sat.server_id.into(), sat.name, sat.reachable));
    }
    Ok(match_server(local.server_id.into(), &candidates, name))
}

pub(crate) fn inspect(
    command: &InspectCommand,
    on: Option<&str>,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        InspectCommand::Runtime(args) => runtime(args, on, env, out),
    }
}

fn runtime(
    args: &ServerArgs,
    on: Option<&str>,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let snapshot = server::ask(args, env, async |client| {
        let server_id = match resolve_server(client, on).await? {
            Ok(id) => id,
            Err(error) => return Ok(Err(error)),
        };
        let snap = client
            .call::<OpsRuntime>(&OpsRuntimeParams {
                server_id: server_id.map(Into::into),
            })
            .await?;
        Ok(Ok(snap))
    })??;
    server::print(args, out, &snapshot, render_runtime)
}

fn format_uptime(ms: u64) -> String {
    let total_secs = ms / 1000;
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3_600;
    let mins = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m {secs}s")
    } else if hours > 0 {
        format!("{hours}h {mins}m {secs}s")
    } else if mins > 0 {
        format!("{mins}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

fn format_counter(counter: &RuntimeCounter) -> String {
    match counter.last_seen_at_ms {
        Some(at) if counter.count > 0 => {
            format!("{} (last {})", counter.count, crate::lastfm::utc(at))
        }
        _ => counter.count.to_string(),
    }
}

fn format_storage(storage: &StorageStatus) -> String {
    let mut parts = Vec::new();
    match (storage.available_bytes, storage.total_bytes) {
        (Some(avail), Some(total)) => parts.push(format!(
            "{} free / {} total",
            crate::status::size(avail),
            crate::status::size(total)
        )),
        (Some(avail), None) => parts.push(format!("{} free", crate::status::size(avail))),
        (None, Some(total)) => parts.push(format!("{} total", crate::status::size(total))),
        (None, None) => {}
    }
    if let Some(library) = storage.library_db_bytes {
        parts.push(format!("library {}", crate::status::size(library)));
    }
    parts.push(format!(
        "server {}",
        crate::status::size(storage.server_db_bytes)
    ));
    parts.push(format!(
        "cache {}",
        crate::status::size(storage.cache_used_bytes)
    ));
    parts.push(format!(
        "local backups {}",
        crate::status::size(storage.local_backups_bytes)
    ));
    parts.push(format!("logs {}", crate::status::size(storage.logs_bytes)));
    let mut summary = parts.join(", ");
    if storage.truncated {
        summary.push_str(" (truncated)");
    }
    summary
}

fn render_runtime(snap: &RuntimeSnapshot) -> String {
    let mut lines = vec![
        (
            "Server",
            format!("{} ({})", server::safe_text(&snap.name), snap.server_id),
        ),
        ("Role", snap.role.as_str().to_owned()),
        (
            "Version",
            format!(
                "{} (contract v{})",
                server::safe_text(&snap.version),
                snap.contract_version
            ),
        ),
        ("Started", crate::lastfm::utc(snap.started_at_ms)),
        ("Uptime", format_uptime(snap.uptime_ms)),
        (
            "Outbox",
            format!(
                "{} pending ({} ready), {} quarantined",
                snap.outbox.pending, snap.outbox.ready, snap.outbox.quarantined
            ),
        ),
        ("Storage", format_storage(&snap.storage)),
    ];

    if let Some(audio) = &snap.audio {
        let output_desc = match &audio.output {
            Some(output) => format!(
                "{}, {} Hz, {} ch{}, ring {}/{} frames",
                server::safe_text(&output.name),
                output.sample_rate_hz,
                output.channels,
                if output.resampling {
                    ", resampling"
                } else {
                    ""
                },
                output.ring_fill_frames,
                output.ring_capacity_frames,
            ),
            None => "closed".to_owned(),
        };
        lines.push(("Audio output", output_desc));
        if let Some(problem) = &audio.problem {
            lines.push((
                "Audio problem",
                format!(
                    "{} (since {})",
                    server::safe_text(&problem.detail),
                    crate::lastfm::utc(problem.began_at_ms)
                ),
            ));
        }
        lines.push(("Underruns", format_counter(&audio.underruns)));
        lines.push(("Underrun frames", format_counter(&audio.underrun_frames)));
        lines.push(("Late callbacks", format_counter(&audio.late_callbacks)));
        lines.push(("Stream errors", format_counter(&audio.stream_errors)));
        lines.push(("Bad packets", format_counter(&audio.bad_packets)));
        lines.push((
            "Dropped events",
            format_counter(&audio.dropped_callback_events),
        ));
    }

    if let Some(link) = &snap.link {
        lines.push((
            "Link cache",
            format!(
                "{} hits, {} misses; {} audio files ({})",
                link.cache_hits,
                link.cache_misses,
                link.cached_entries,
                crate::status::size(link.cached_bytes)
            ),
        ));
        if let Some(last) = &link.last_pull {
            lines.push((
                "Last pull",
                format!(
                    "{} in {} ms",
                    crate::status::size(last.bytes),
                    last.duration_ms
                ),
            ));
        }
        if let Some(worst) = &link.worst_pull {
            lines.push((
                "Worst pull",
                format!(
                    "{} in {} ms",
                    crate::status::size(worst.bytes),
                    worst.duration_ms
                ),
            ));
        }
        lines.push(("Reconnects", link.reconnects.to_string()));
        if let Some(rtt) = link.last_rtt_ms {
            lines.push(("Last hub RTT", format!("{rtt} ms")));
        }
    }

    server::facts(&lines)
}

#[cfg(test)]
mod tests {
    use ritornel_client::contract::{
        ActiveOutputRuntime, AudioRuntime, LinkRuntime, MasterPullSample, OutboxDepths,
        OutputProblem, ServerRole, StorageStatus,
    };

    use super::*;

    #[test]
    fn renders_runtime_snapshot_with_storage_audio_and_link_sections() {
        let snap = RuntimeSnapshot {
            server_id: (Id::from_bytes([0x11; 16])).into(),
            name: "living-room".to_owned(),
            role: ServerRole::Satellite,
            started_at_ms: 1_763_744_462_000,
            uptime_ms: 3_661_000,
            version: "0.1.0".to_owned(),
            contract_version: 9,
            outbox: OutboxDepths {
                pending: 2,
                ready: 1,
                quarantined: 0,
            },
            storage: StorageStatus {
                available_bytes: Some(50_000_000_000),
                total_bytes: Some(100_000_000_000),
                library_db_bytes: None,
                server_db_bytes: 128_000,
                cache_used_bytes: 15_000_000,
                local_backups_bytes: 0,
                logs_bytes: 4_000,
                truncated: false,
            },
            audio: Some(AudioRuntime {
                underruns: RuntimeCounter {
                    count: 1,
                    last_seen_at_ms: Some(1_763_744_500_000),
                },
                underrun_frames: RuntimeCounter {
                    count: 256,
                    last_seen_at_ms: Some(1_763_744_500_000),
                },
                late_callbacks: RuntimeCounter::default(),
                stream_errors: RuntimeCounter::default(),
                bad_packets: RuntimeCounter::default(),
                dropped_callback_events: RuntimeCounter::default(),
                output: Some(ActiveOutputRuntime {
                    name: "USB DAC".to_owned(),
                    sample_rate_hz: 48_000,
                    channels: 2,
                    resampling: true,
                    ring_capacity_frames: 24_000,
                    ring_fill_frames: 12_000,
                }),
                problem: None,
            }),
            link: Some(LinkRuntime {
                last_pull: Some(MasterPullSample {
                    bytes: 4_500_000,
                    duration_ms: 120,
                }),
                worst_pull: Some(MasterPullSample {
                    bytes: 9_000_000,
                    duration_ms: 450,
                }),
                cache_hits: 5,
                cache_misses: 2,
                cached_entries: 3,
                cached_bytes: 15_000_000,
                reconnects: 1,
                last_rtt_ms: Some(14),
            }),
        };
        let rendered = render_runtime(&snap);
        assert!(rendered.contains("living-room"), "{rendered}");
        assert!(
            rendered.contains("Role              satellite\n"),
            "{rendered}"
        );
        assert!(rendered.contains("1h 1m 1s"), "{rendered}");
        assert!(
            rendered.contains("2 pending (1 ready), 0 quarantined"),
            "{rendered}"
        );
        assert!(
            rendered.contains("50.0 GB free / 100.0 GB total, server 128.0 kB, cache 15.0 MB, local backups 0 B, logs 4.0 kB"),
            "{rendered}"
        );
        assert!(
            rendered.contains("USB DAC, 48000 Hz, 2 ch, resampling, ring 12000/24000 frames"),
            "{rendered}"
        );
        assert!(
            rendered.contains("5 hits, 2 misses; 3 audio files (15.0 MB)"),
            "{rendered}"
        );
        assert!(rendered.contains("4.5 MB in 120 ms"), "{rendered}");
        assert!(rendered.contains("9.0 MB in 450 ms"), "{rendered}");
        assert!(rendered.contains("14 ms"), "{rendered}");
    }

    #[test]
    fn runtime_renderer_escapes_untrusted_control_and_bidi_characters() {
        let snap = RuntimeSnapshot {
            server_id: (Id::from_bytes([0x22; 16])).into(),
            name: "desk\x1b[31m\nfake".to_owned(),
            role: ServerRole::Hub,
            started_at_ms: 1_763_744_462_000,
            uptime_ms: 1_000,
            version: "0.1.0\u{202e}evil".to_owned(),
            contract_version: 9,
            outbox: OutboxDepths::default(),
            storage: StorageStatus {
                available_bytes: None,
                total_bytes: None,
                library_db_bytes: None,
                server_db_bytes: 0,
                cache_used_bytes: 0,
                local_backups_bytes: 0,
                logs_bytes: 0,
                truncated: true,
            },
            audio: Some(AudioRuntime {
                underruns: RuntimeCounter::default(),
                underrun_frames: RuntimeCounter::default(),
                late_callbacks: RuntimeCounter::default(),
                stream_errors: RuntimeCounter::default(),
                bad_packets: RuntimeCounter::default(),
                dropped_callback_events: RuntimeCounter::default(),
                output: None,
                problem: Some(OutputProblem {
                    began_at_ms: 1_763_744_462_000,
                    detail: "unplugged\x1b[2J\r\n".to_owned(),
                    reason: None,
                    source: None,
                }),
            }),
            link: None,
        };
        let rendered = render_runtime(&snap);
        assert!(!rendered.contains('\x1b'), "{rendered}");
        assert!(!rendered.contains('\u{202e}'), "{rendered}");
        assert!(rendered.contains("(truncated)"), "{rendered}");
        assert!(rendered.contains("unplugged\\u{1b}[2J\\r\\n"), "{rendered}");
    }

    #[test]
    fn match_server_resolves_case_insensitively_with_exact_tie_break() {
        let local = Id::from_bytes([1; 16]);
        let sat_desk = Id::from_bytes([2; 16]);
        let sat_away = Id::from_bytes([3; 16]);
        let sat_lower = Id::from_bytes([4; 16]);
        let candidates = vec![
            (local, "Hub".to_owned(), true),
            (sat_desk, "Desk".to_owned(), true),
            (sat_away, "Porch".to_owned(), false),
            (sat_lower, "desk".to_owned(), true),
        ];

        assert!(matches!(match_server(local, &candidates, "hub"), Ok(None)));
        assert!(matches!(
            match_server(local, &candidates, "Desk"),
            Ok(Some(id)) if id == sat_desk
        ));
        assert!(matches!(
            match_server(local, &candidates, "desk"),
            Ok(Some(id)) if id == sat_lower
        ));
        assert!(matches!(
            match_server(local, &candidates, "DESK"),
            Err(Error::Nothing(msg)) if msg.contains("more than one server")
        ));
        assert!(matches!(
            match_server(local, &candidates, "porch"),
            Err(Error::Nothing("the named server is away"))
        ));
        assert!(matches!(
            match_server(local, &candidates, "Attic"),
            Err(Error::Nothing("no server has that name"))
        ));
    }
}
