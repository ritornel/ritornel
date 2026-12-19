//! `ritornelctl credits`: start background album credits refreshes and read
//! projected album or contributor credits from the running hub (local state
//! only; reads never wait on the network).

use std::collections::BTreeMap;
use std::io::Write;
use std::time::Duration;

use clap::{Args, Subcommand};
use ritornel_client::contract::methods::{EventsSubscribe, JobsGet};
use ritornel_client::contract::{Event, Job, JobGetParams, Topic, TopicsParams};
use ritornel_client::local;
use serde_json::{Value, json};

use crate::cli::{Error, ServerArgs};
use crate::server;

/// Subcommands under `ritornelctl credits`.
#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum CreditsCommand {
    /// Start a managed hub job to fetch album credits from MusicBrainz.
    Refresh(CreditsRefreshArgs),
    /// Show projected credits for an album, grouped by role with scope and source.
    Album(CreditsAlbumArgs),
    /// Show library albums crediting a contributor (optionally narrowed by role).
    Contributor(CreditsContributorArgs),
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct CreditsRefreshArgs {
    /// Refresh only this album (release or release group ID).
    #[arg(long, value_name = "album-id")]
    pub(crate) album: Option<String>,
    /// Ignore cached replies and re-fetch from MusicBrainz.
    #[arg(long)]
    pub(crate) force: bool,
    /// Wait for the job to finish before returning.
    #[arg(long)]
    pub(crate) wait: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct CreditsAlbumArgs {
    /// Album release or release group ID.
    #[arg(value_name = "album-id")]
    pub(crate) album: String,
    /// Include stored verbatim reply trace metadata.
    #[arg(long)]
    pub(crate) trace: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct CreditsContributorArgs {
    /// Contributor MusicBrainz artist ID (with or without `musicbrainz:` prefix).
    #[arg(value_name = "contributor-id")]
    pub(crate) contributor: String,
    /// Narrow to one role or group (for example: production, producer, mix, writing).
    #[arg(long, value_name = "role")]
    pub(crate) role: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

pub(crate) fn run(
    command: CreditsCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        CreditsCommand::Refresh(args) => refresh(&args, env, out),
        CreditsCommand::Album(args) => album(&args, env, out),
        CreditsCommand::Contributor(args) => contributor(&args, env, out),
    }
}

fn refresh(
    args: &CreditsRefreshArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let command_id = ritornel_client::idempotency_key()?;
    let wait = args.wait;
    let params = json!({
        "commandId": ritornel_client::contract::CommandId::from(command_id),
        "albumId": args.album,
        "force": args.force,
    });
    let timeout = if wait {
        None
    } else {
        Some(server::ANSWER_WAIT)
    };
    let value = server::ask_for(&args.server, env, timeout, async |client| {
        if wait {
            client
                .call::<EventsSubscribe>(&TopicsParams {
                    topics: vec![Topic::Jobs],
                    player_id: None,
                })
                .await?;
        }
        let started = client.call_raw("credits.refresh", params).await?;
        if !wait {
            return Ok(started);
        }
        let job: Job = serde_json::from_value(started.get("job").cloned().unwrap_or(Value::Null))
            .map_err(|e| {
            ritornel_client::Error::Protocol(format!(
                "credits.refresh returned unreadable job: {e}"
            ))
        })?;
        let job_id = job.job_id;
        let mut latest = job;
        while !latest.state.ended() {
            match tokio::time::timeout(Duration::from_secs(2), server::next_event(client)).await {
                Ok(Ok(Some(Event::Jobs(ev)))) if ev.job.job_id == job_id => {
                    latest = ev.job;
                }
                Ok(Ok(_)) | Err(_) => {
                    let detail = client.call::<JobsGet>(&JobGetParams { job_id }).await?;
                    latest = detail.job;
                }
                Ok(Err(err)) => return Err(err),
            }
        }
        let detail = client.call::<JobsGet>(&JobGetParams { job_id }).await?;
        Ok(json!({
            "receipt": started.get("receipt").cloned().unwrap_or(Value::Null),
            "job": detail.job,
            "failedItems": detail.failed_items,
        }))
    })?;
    let ended_state = value
        .get("job")
        .and_then(|j| j.get("state"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    server::print(&args.server, out, &value, render_refresh)?;
    if wait {
        match ended_state.as_deref() {
            Some("succeeded") => {}
            Some("canceled") => return Err(Error::Job("was canceled")),
            Some("failed") => return Err(Error::Job("failed")),
            _ => {}
        }
    }
    Ok(())
}

fn album(args: &CreditsAlbumArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let params = json!({
        "albumId": args.album,
        "includeTrace": args.trace,
    });
    let value = server::ask(&args.server, env, async |client| {
        client.call_raw("credits.album", params).await
    })?;
    server::print(&args.server, out, &value, render_album)
}

fn contributor(
    args: &CreditsContributorArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let params = json!({
        "contributorId": args.contributor,
        "role": args.role,
    });
    let value = server::ask(&args.server, env, async |client| {
        client.call_raw("credits.contributor", params).await
    })?;
    server::print(&args.server, out, &value, render_contributor)
}

fn field_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn field_u64(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

fn render_refresh(value: &Value) -> String {
    let job = value.get("job").unwrap_or(&Value::Null);
    let job_id = field_str(job, "jobId").unwrap_or("?");
    let state = field_str(job, "state").unwrap_or("?");
    let done = field_u64(job, "done").unwrap_or(0);
    let total = field_u64(job, "total").map_or_else(|| "?".to_owned(), |n| n.to_string());
    let failed = field_u64(job, "failed").unwrap_or(0);
    let skipped = field_u64(job, "skipped").unwrap_or(0);
    let mut out = format!(
        "Job {job_id} ({state}): {done}/{total} done, {skipped} skipped, {failed} failed\n"
    );
    if let Some(error) = field_str(job, "error") {
        out.push_str(&format!("Error: {}\n", server::safe_text(error)));
    }
    if let Some(items) = value.get("failedItems").and_then(Value::as_array) {
        for item in items {
            let item_ref = field_str(item, "item").unwrap_or("?");
            let detail = field_str(item, "detail").unwrap_or("");
            out.push_str(&format!(
                "  failed {}: {}\n",
                server::safe_text(item_ref),
                server::safe_text(detail)
            ));
        }
    }
    out
}

fn group_label(group: &str) -> &'static str {
    match group {
        "performers" => "Performers",
        "writing" => "Writing",
        "production_and_sound" => "Production and sound",
        "artwork_and_notes" => "Artwork and notes",
        _ => "Other",
    }
}

fn format_track_positions(tracks: &[Value]) -> String {
    let mut positions: Vec<(u64, u64)> = tracks
        .iter()
        .filter_map(|t| Some((t.get("disc")?.as_u64()?, t.get("position")?.as_u64()?)))
        .collect();
    positions.sort_unstable();
    positions.dedup();
    if positions.is_empty() {
        return "tracks (none)".to_owned();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut idx = 0;
    while idx < positions.len() {
        let Some(&(disc, start)) = positions.get(idx) else {
            break;
        };
        let mut end = start;
        while positions
            .get(idx + 1)
            .is_some_and(|&(d, p)| d == disc && p == end + 1)
        {
            idx += 1;
            end += 1;
        }
        if start == end {
            parts.push(format!("{disc}.{start}"));
        } else {
            parts.push(format!("{disc}.{start}-{disc}.{end}"));
        }
        idx += 1;
    }
    format!("tracks {}", parts.join(", "))
}

fn format_scope(scope: &Value) -> String {
    match scope.get("type").and_then(Value::as_str) {
        Some("whole_release") => "release".to_owned(),
        Some("tracks") => {
            let tracks = scope
                .get("tracks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            format_track_positions(tracks)
        }
        Some("recording") => {
            let mbid = scope
                .get("recordingMbid")
                .and_then(Value::as_str)
                .unwrap_or("?");
            format!("recording {mbid}")
        }
        Some("performed_work") => {
            let title = scope
                .get("workTitle")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let tracks = scope
                .get("tracks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            format!(
                "work \"{}\" ({})",
                server::safe_text(title),
                format_track_positions(tracks)
            )
        }
        _ => "unknown".to_owned(),
    }
}

fn format_sources(sources: &[Value]) -> String {
    let mut items: Vec<String> = sources
        .iter()
        .filter_map(|s| {
            let provider = s.get("provider")?.as_str()?;
            let kind = s.get("entityKind")?.as_str()?;
            let mbid = s.get("entityMbid")?.as_str()?;
            Some(format!("{provider}:{kind}/{mbid}"))
        })
        .collect();
    items.sort();
    items.dedup();
    if items.len() > 3 {
        let rest = items.len() - 3;
        format!(
            "{} (+{rest} more)",
            items.get(..3).unwrap_or_default().join(", ")
        )
    } else {
        items.join(", ")
    }
}

fn format_role_text(credit: &Value) -> String {
    let code = field_str(credit, "roleCode").unwrap_or("other");
    let orig = field_str(credit, "originalRole").unwrap_or(code);
    let attrs: Vec<&str> = credit
        .get("attributes")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut text = if orig.eq_ignore_ascii_case(code) {
        code.to_owned()
    } else {
        format!("{code} ({orig})")
    };
    if !attrs.is_empty() {
        text.push_str(&format!(" [{}]", attrs.join(", ")));
    }
    text
}

fn render_album(value: &Value) -> String {
    let title = field_str(value, "title").unwrap_or("(untitled)");
    let artist = field_str(value, "artistText").unwrap_or("(unknown artist)");
    let release_id = field_str(value, "releaseId").unwrap_or("?");
    let status = field_str(value, "status").unwrap_or("?");
    let eff_mbid = value
        .get("target")
        .and_then(|t| field_str(t, "releaseMbid"))
        .unwrap_or("none");
    let mut out = format!(
        "{} — {} ({release_id})\nStatus: {status} | Effective release MBID: {eff_mbid}\n",
        server::safe_text(artist),
        server::safe_text(title),
    );
    if let Some(canon) = field_str(value, "canonicalReleaseMbid") {
        out.push_str(&format!("Source release MBID: {canon}\n"));
    }
    let credits = value
        .get("credits")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if credits.is_empty() {
        out.push_str("No credits stored for this album target.\n");
    } else {
        let mut grouped: BTreeMap<u8, (&'static str, Vec<&Value>)> = BTreeMap::new();
        for credit in credits {
            let group_key = field_str(credit, "roleGroup").unwrap_or("other");
            let rank = match group_key {
                "performers" => 0,
                "writing" => 1,
                "production_and_sound" => 2,
                "artwork_and_notes" => 3,
                _ => 4,
            };
            grouped
                .entry(rank)
                .or_insert_with(|| (group_label(group_key), Vec::new()))
                .1
                .push(credit);
        }
        for (_, (heading, rows)) in grouped {
            out.push_str(&format!("\n{heading}:\n"));
            for row in rows {
                let printed = field_str(row, "printedName").unwrap_or("?");
                let artist_name = field_str(row, "artistName").unwrap_or(printed);
                let contributor = field_str(row, "contributorId").unwrap_or("?");
                let name_display = if printed == artist_name {
                    server::safe_text(printed)
                } else {
                    format!(
                        "{} (as {})",
                        server::safe_text(artist_name),
                        server::safe_text(printed)
                    )
                };
                let role = format_role_text(row);
                let scope = format_scope(row.get("scope").unwrap_or(&Value::Null));
                let sources = format_sources(
                    row.get("sources")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or_default(),
                );
                out.push_str(&format!(
                    "  - {name_display} [{contributor}] | {role} | scope: {scope} | source: {sources}\n"
                ));
            }
        }
    }
    if let Some(trace) = value.get("trace").and_then(Value::as_array)
        && !trace.is_empty()
    {
        out.push_str("\nStored replies:\n");
        for entry in trace {
            let url = field_str(entry, "requestUrl").unwrap_or("?");
            let status = field_u64(entry, "status").unwrap_or(0);
            let bytes = field_u64(entry, "bodyBytes").unwrap_or(0);
            out.push_str(&format!("  - HTTP {status} ({bytes} bytes) {url}\n"));
        }
    }
    out
}

fn render_contributor(value: &Value) -> String {
    let contributor_id = field_str(value, "contributorId").unwrap_or("?");
    let role = field_str(value, "role").unwrap_or("any");
    let mut out = format!("Contributor: {contributor_id} (role: {role})\n");
    if let Some(local) = value.get("localArtist").filter(|v| v.is_object()) {
        let name = field_str(local, "name").unwrap_or("?");
        let id = field_str(local, "artistId").unwrap_or("?");
        out.push_str(&format!(
            "Local artist: {} ({id})\n",
            server::safe_text(name)
        ));
    }
    let albums = value
        .get("albums")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if albums.is_empty() {
        out.push_str("No matching albums in library.\n");
        return out;
    }
    out.push_str(&format!("Albums ({}):\n", albums.len()));
    for album in albums {
        let artist = field_str(album, "artistText").unwrap_or("(unknown artist)");
        let title = field_str(album, "title").unwrap_or("(untitled)");
        let rel_id = field_str(album, "releaseId").unwrap_or("?");
        let mbid = field_str(album, "canonicalReleaseMbid").unwrap_or("?");
        out.push_str(&format!(
            "  - {} — {} ({rel_id}, mb:{mbid})\n",
            server::safe_text(artist),
            server::safe_text(title),
        ));
        if let Some(credits) = album.get("matchedCredits").and_then(Value::as_array) {
            for c in credits {
                let printed = field_str(c, "printedName").unwrap_or("?");
                let role = format_role_text(c);
                let scope = format_scope(c.get("scope").unwrap_or(&Value::Null));
                let sources = format_sources(
                    c.get("sources")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or_default(),
                );
                out.push_str(&format!(
                    "      * {} | {role} | scope: {scope} | source: {sources}\n",
                    server::safe_text(printed),
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_album_grouped_by_role_with_scope_and_source() {
        let payload = json!({
            "status": "ready",
            "releaseId": "release_00000000000000000000000000000001",
            "title": "Harbor Lights",
            "artistText": "Moss Arcade",
            "canonicalReleaseMbid": "10000000-0000-4000-8000-000000000001",
            "target": { "releaseMbid": "10000000-0000-4000-8000-000000000001" },
            "credits": [
                {
                    "contributorId": "musicbrainz:40000000-0000-4000-8000-000000000001",
                    "printedName": "Alice North",
                    "artistName": "Alice North",
                    "roleCode": "producer",
                    "roleGroup": "production_and_sound",
                    "originalRole": "producer",
                    "attributes": [],
                    "scope": { "type": "whole_release" },
                    "sources": [{ "provider": "musicbrainz", "entityKind": "release", "entityMbid": "10000000-0000-4000-8000-000000000001" }]
                },
                {
                    "contributorId": "musicbrainz:40000000-0000-4000-8000-000000000002",
                    "printedName": "B. South",
                    "artistName": "Bob South",
                    "roleCode": "composer",
                    "roleGroup": "writing",
                    "originalRole": "composer",
                    "attributes": [],
                    "scope": {
                        "type": "performed_work",
                        "workTitle": "Opening Wave",
                        "tracks": [{ "disc": 1, "position": 1 }, { "disc": 1, "position": 2 }]
                    },
                    "sources": [{ "provider": "musicbrainz", "entityKind": "work", "entityMbid": "30000000-0000-4000-8000-000000000001" }]
                }
            ]
        });
        let rendered = render_album(&payload);
        assert!(rendered.contains("Writing:"));
        assert!(rendered.contains("Production and sound:"));
        assert!(rendered.contains("Bob South (as B. South)"));
        assert!(rendered.contains("scope: release"));
        assert!(rendered.contains("scope: work \"Opening Wave\" (tracks 1.1-1.2)"));
        assert!(rendered.contains("musicbrainz:release/10000000-0000-4000-8000-000000000001"));
    }
}
