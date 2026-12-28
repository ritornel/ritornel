//! CD drives and the hub's rips. The hub owns the job after this program exits.

mod args;
mod render;

use std::collections::BTreeSet;
use std::io::Write;
use std::time::Duration;

use ritornel_client::contract::methods::{
    DiscsCalibrate, DiscsDiscard, DiscsEject, DiscsGet, DiscsKeep, DiscsList, DiscsLog,
    DiscsLookup, DiscsRip, DiscsSetProfile, DiscsVerify, JobsCancel, JobsGet,
};
use ritornel_client::contract::{
    CommandId, DiscCalibrateParams, DiscDiscardParams, DiscDriveDetail, DiscDriveState,
    DiscDriveSummary, DiscDrives, DiscEjectParams, DiscGetParams, DiscJobStarted,
    DiscKeepExpectedState, DiscKeepParams, DiscListParams, DiscLogIntegrity, DiscLogPage,
    DiscLogParams, DiscLookupAction, DiscLookupParams, DiscRipParams, DiscVerifyParams, ErrorCode,
    Job, JobCancelParams, JobGetParams, JobState,
};
use ritornel_client::{Client, local};
use tokio::time::{Instant, sleep};

use crate::cli::{Error, ServerArgs};
use crate::server::{self, safe_text};
pub(crate) use args::{Choice, DiscsCommand};
use args::{Drive, Profile, Rip, Target};

const POLL: Duration = Duration::from_millis(500);
const DISCOVERY: Duration = Duration::from_secs(3);
const IDENTIFICATION: Duration = Duration::from_secs(15);
const EJECT: Duration = Duration::from_secs(90);

pub(crate) fn run(
    command: DiscsCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let server = command.server();
    server::ask_for(server, env, None, async |client| {
        Ok(execute(&command, client, out).await)
    })?
}

fn command_id() -> Result<CommandId, Error> {
    Ok(ritornel_client::idempotency_key()?.into())
}

async fn execute(
    command: &DiscsCommand,
    client: &mut Client,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let server = command.server();
    match command {
        DiscsCommand::List(_) => {
            let list = list(client).await?;
            server::print(server, out, &list, render::list)
        }
        DiscsCommand::Info(a) => {
            let detail = match &a.rip {
                Some(id) => get_rip(client, id, Editions::All).await?,
                None => {
                    let drive = select_drive(client, &a.drive).await?;
                    get_drive(client, &drive, Editions::All).await?
                }
            };
            server::print(server, out, &detail, render::info)
        }
        DiscsCommand::Rip(a) => {
            let drive = medium(client, &a.drive).await?;
            let detail = get_drive(client, &drive, Editions::FirstPage).await?;
            let params = rip_params(a, &detail)?;
            let started = client.call::<DiscsRip>(&params).await?;
            publish(client, server, out, &started, a.rip.as_deref(), a.detach).await
        }
        DiscsCommand::Keep(a) => {
            let id = resolve_rip(client, &a.target, RipAction::Keep).await?;
            let detail = get_rip(client, &id, Editions::FirstPage).await?;
            let expected_state = keep_state(&detail, &id, a.edition.is_some())?;
            let params = DiscKeepParams {
                command_id: command_id()?,
                rip_id: id.clone(),
                expected_state,
                edition: a.edition.clone(),
                manual_metadata: None,
            };
            let started = client.call::<DiscsKeep>(&params).await?;
            publish(client, server, out, &started, Some(&id), a.detach).await
        }
        DiscsCommand::Stop(a) => {
            let job_id = match a.job {
                Some(id) => id,
                None => {
                    let seen = discover(client).await?;
                    if a.drive.drive.is_none()
                        && seen.drives.iter().all(|d| d.active_job_id.is_none())
                    {
                        return Err(Error::Nothing("no active disc job"));
                    }
                    let drive = choose(&seen, &a.drive, |d| d.active_job_id.is_some())?;
                    drive
                        .active_job_id
                        .ok_or(Error::Nothing("no active job on that drive"))?
                }
            };
            let params = JobCancelParams {
                command_id: command_id()?,
                job_id,
            };
            let answer = client.call::<JobsCancel>(&params).await?;
            server::print(server, out, &answer, |reply| {
                format!("Job {job_id} is {}.\n", reply.job.state.as_str())
            })
        }
        DiscsCommand::Discard(a) => {
            let params = DiscDiscardParams {
                command_id: command_id()?,
                rip_id: resolve_rip(client, a, RipAction::Discard).await?,
            };
            let receipt = client.call::<DiscsDiscard>(&params).await?;
            server::print(server, out, &receipt, |_| {
                "Discarded the held rip.\n".to_owned()
            })
        }
        DiscsCommand::Eject(a) => {
            let drive = medium(client, a).await?;
            let params = DiscEjectParams {
                command_id: command_id()?,
                drive: drive.drive,
                media_rev: drive.media_rev,
            };
            let receipt = client
                .call_with_timeout::<DiscsEject>(&params, Some(EJECT))
                .await?;
            server::print(server, out, &receipt, |_| "Ejected.\n".to_owned())
        }
        DiscsCommand::Log(a) => {
            let rip_id = resolve_rip(client, a, RipAction::Log).await?;
            let log = read_log(client, rip_id).await?;
            server::print(server, out, &log, render::log)?;
            match log.integrity {
                DiscLogIntegrity::Valid | DiscLogIntegrity::MissingChecksum => Ok(()),
                DiscLogIntegrity::Invalid => Err(Error::Nothing("the rip log checksum is invalid")),
                _ => Err(Error::Nothing("unknown rip log integrity")),
            }
        }
        DiscsCommand::Lookup(a) => {
            let drive = medium(client, &a.drive).await?;
            let action = if a.refresh {
                DiscLookupAction::Refresh
            } else if a.fuzzy {
                DiscLookupAction::Fuzzy
            } else if a.release.is_some() {
                DiscLookupAction::ResolveRelease
            } else {
                DiscLookupAction::Identify
            };
            let params = DiscLookupParams {
                command_id: command_id()?,
                drive: drive.drive.clone(),
                media_rev: drive.media_rev,
                action,
                source: a.source,
                release: a.release.clone(),
            };
            let started = client.call::<DiscsLookup>(&params).await?;
            if a.detach {
                return detached(server, out, &started);
            }
            wait(client, server, out, &started).await?;
            let detail = get_drive(client, &drive, Editions::All).await?;
            server::print(server, out, &detail, render::editions)
        }
        DiscsCommand::Calibrate(a) => {
            let drive = medium(client, &a.drive).await?;
            let params = DiscCalibrateParams {
                command_id: command_id()?,
                drive: drive.drive.clone(),
                media_rev: drive.media_rev,
                checks: a.checks.clone(),
            };
            let started = client.call::<DiscsCalibrate>(&params).await?;
            if a.detach {
                return detached(server, out, &started);
            }
            wait(client, server, out, &started).await?;
            show_profile(client, server, out, &drive).await
        }
        DiscsCommand::Profile(a) => profile(client, a, out).await,
        DiscsCommand::Verify(a) => {
            let params = DiscVerifyParams {
                command_id: command_id()?,
                rip_id: a.rip.clone(),
                release_id: a.release,
                offline: a.offline.then_some(true),
            };
            let started = client.call::<DiscsVerify>(&params).await?;
            if let Some(id) = &a.rip
                && started.rip_id.as_deref() != Some(id.as_str())
            {
                return Err(Error::Nothing("the hub returned a different rip ID"));
            }
            if a.detach {
                return detached(server, out, &started);
            }
            let job = wait(client, server, out, &started).await?;
            if let Some(id) = &a.rip {
                let detail = get_rip(client, id, Editions::FirstPage).await?;
                let verified = detail.disc.and_then(|d| d.last_verify_ok);
                let answer = serde_json::json!({"job":job,"ripId":id,"lastVerifyOk":verified});
                server::print(server, out, &answer, |_| match verified {
                    Some(true) => "Verification succeeded.\n".to_owned(),
                    _ => String::new(),
                })?;
                return match verified {
                    Some(true) => Ok(()),
                    Some(false) => Err(Error::Nothing("the saved rip did not verify")),
                    None => Err(Error::Nothing("the hub returned no verification result")),
                };
            }
            server::print(server, out, &job, |_| {
                "Verification succeeded.\n".to_owned()
            })
        }
        DiscsCommand::Settings(a) => {
            crate::settings::ripping(server, a.changes(), client, out).await
        }
    }
}

/// Let discovery settle briefly. Identification on other drives is independent.
async fn discover(client: &Client) -> Result<DiscDrives, Error> {
    let deadline = Instant::now() + DISCOVERY;
    loop {
        let seen = client.call::<DiscsList>(&DiscListParams::default()).await?;
        if !seen.looking || Instant::now() >= deadline {
            return Ok(seen);
        }
        // sleep: poll until drive discovery finishes
        sleep(POLL).await;
    }
}

async fn list(client: &Client) -> Result<DiscDrives, Error> {
    let mut all = discover(client).await?;
    let mut cursors = BTreeSet::new();
    while let Some(cursor) = all.next_cursor.take() {
        if !cursors.insert(cursor.clone()) {
            return Err(Error::Nothing("the server repeated a rip page"));
        }
        let params = DiscListParams {
            limit: None,
            cursor: Some(cursor),
        };
        let page = client.call::<DiscsList>(&params).await?;
        if all.boot_id != page.boot_id {
            return Err(Error::Nothing("the hub restarted while listing rips"));
        }
        all.recoverable_rips.extend(page.recoverable_rips);
        all.next_cursor = page.next_cursor;
    }
    Ok(all)
}

fn choose<'a>(
    seen: &'a DiscDrives,
    args: &Drive,
    eligible: impl Fn(&DiscDriveSummary) -> bool,
) -> Result<&'a DiscDriveSummary, Error> {
    let named = args.drive.as_deref();
    if let Some(exact) = seen.drives.iter().find(|d| Some(d.drive.as_str()) == named) {
        return Ok(exact);
    }
    let matches: Vec<_> = seen
        .drives
        .iter()
        .filter(|d| match named {
            Some(name) => d.name.eq_ignore_ascii_case(name),
            None => eligible(d),
        })
        .collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => Err(Error::Nothing("no matching CD drive")),
        _ => {
            let ids: Vec<_> = matches.iter().map(|d| d.drive.as_str()).collect();
            Err(Error::Disc(format!(
                "choose a drive with --drive from {}",
                ids.join(", ")
            )))
        }
    }
}

async fn select_drive(client: &Client, args: &Drive) -> Result<DiscDriveSummary, Error> {
    let seen = discover(client).await?;
    let mut drive = choose(&seen, args, |d| d.loaded)?.clone();
    // Keep the original drive and medium pinned even if a second drive becomes ready.
    tokio::time::timeout(IDENTIFICATION, async {
        while drive.state == DiscDriveState::Identifying {
            // sleep: poll the selected medium until identification finishes
            sleep(POLL).await;
            drive = get_drive(client, &drive, Editions::FirstPage)
                .await?
                .summary
                .ok_or(Error::Nothing("the drive disconnected"))?;
        }
        Ok(drive)
    })
    .await
    .map_err(|_| Error::Nothing("the hub is still identifying the disc, try again"))?
}

async fn medium(client: &Client, args: &Drive) -> Result<DiscDriveSummary, Error> {
    let drive = select_drive(client, args).await?;
    if !drive.loaded {
        return Err(Error::Nothing("there is no disc in that drive"));
    }
    Ok(drive)
}

enum RipAction {
    Keep,
    Discard,
    Log,
}

impl RipAction {
    fn live_rip<'a>(&self, drive: &'a DiscDriveSummary) -> Option<&'a str> {
        use DiscDriveState::{Failed, Held, Interrupted, SavedUnimported};
        match self {
            Self::Keep if !matches!(drive.state, Held | SavedUnimported) => None,
            Self::Discard if !matches!(drive.state, Held | Interrupted | Failed) => None,
            _ => drive.rip_id.as_deref(),
        }
    }
}

async fn resolve_rip(client: &Client, target: &Target, action: RipAction) -> Result<String, Error> {
    if let Some(id) = &target.rip {
        return Ok(id.clone());
    }
    let seen = if target.drive.drive.is_some() {
        discover(client).await?
    } else {
        list(client).await?
    };
    choose_rip(&seen, &target.drive, action)
}

fn choose_rip(seen: &DiscDrives, drive: &Drive, action: RipAction) -> Result<String, Error> {
    if drive.drive.is_some() {
        let selected = choose(seen, drive, |_| true)?;
        return action
            .live_rip(selected)
            .map(str::to_owned)
            .ok_or(Error::Nothing(
                "no matching rip on that drive, specify --rip",
            ));
    }
    let ids: BTreeSet<_> = seen
        .recoverable_rips
        .iter()
        .map(|r| r.rip_id.as_str())
        .chain(seen.drives.iter().filter_map(|d| action.live_rip(d)))
        .collect();
    let ids: Vec<_> = ids.into_iter().collect();
    match ids.as_slice() {
        [] => Err(Error::Nothing("no matching rip, specify --rip")),
        [id] => Ok((*id).to_owned()),
        _ => Err(Error::Disc(format!(
            "choose a rip with --rip from {}",
            ids.join(", ")
        ))),
    }
}

// Only info and lookup display editions. Polling a job needs just the first page.
enum Editions {
    FirstPage,
    All,
}

async fn get_drive(
    client: &Client,
    drive: &DiscDriveSummary,
    editions: Editions,
) -> Result<DiscDriveDetail, Error> {
    let params = DiscGetParams {
        drive: Some(drive.drive.clone()),
        ..Default::default()
    };
    get_detail(client, params, editions, Some(drive)).await
}

async fn get_rip(client: &Client, id: &str, editions: Editions) -> Result<DiscDriveDetail, Error> {
    let params = DiscGetParams {
        rip_id: Some(id.to_owned()),
        ..Default::default()
    };
    get_detail(client, params, editions, None).await
}

async fn get_detail(
    client: &Client,
    mut params: DiscGetParams,
    editions: Editions,
    drive: Option<&DiscDriveSummary>,
) -> Result<DiscDriveDetail, Error> {
    const MAX_PAGES: usize = 20;
    let read = async |params: &DiscGetParams| {
        let detail = client.call::<DiscsGet>(params).await?;
        if let Some(drive) = drive
            && !detail.summary.as_ref().is_some_and(|s| {
                s.drive == drive.drive
                    && s.media_rev == drive.media_rev
                    && s.drive_key == drive.drive_key
            })
        {
            return Err(Error::Nothing("the drive or disc changed, try again"));
        }
        Ok(detail)
    };
    let mut detail = read(&params).await?;
    if let (Editions::All, Some(disc)) = (editions, &mut detail.disc) {
        let mut cursors = BTreeSet::new();
        while let Some(cursor) = disc.next_editions_cursor.take() {
            if !cursors.insert(cursor.clone()) {
                return Err(Error::Nothing("the hub repeated an editions page"));
            }
            if cursors.len() >= MAX_PAGES {
                return Err(Error::Nothing("too many pages of disc editions"));
            }
            params.editions_cursor = Some(cursor);
            let next = read(&params).await?.disc.filter(|d| {
                d.disc_id == disc.disc_id
                    && d.media_rev == disc.media_rev
                    && d.editions_total == disc.editions_total
            });
            let page = next.ok_or(Error::Nothing("the disc editions changed, try again"))?;
            disc.editions.extend(page.editions);
            disc.next_editions_cursor = page.next_editions_cursor;
        }
    }
    Ok(detail)
}

fn rip_params(a: &Rip, detail: &DiscDriveDetail) -> Result<DiscRipParams, Error> {
    let drive = detail
        .summary
        .as_ref()
        .ok_or(Error::Nothing("the drive disconnected"))?;
    let disc = detail
        .disc
        .as_ref()
        .ok_or(Error::Nothing("the disc is not ready"))?;
    if disc.media_rev.is_some_and(|rev| rev != drive.media_rev)
        || drive.disc_id.as_ref().is_some_and(|id| *id != disc.disc_id)
    {
        return Err(Error::Nothing("the disc changed, try again"));
    }
    let plan = &a.plan;
    Ok(DiscRipParams {
        command_id: command_id()?,
        drive: drive.drive.clone(),
        media_rev: drive.media_rev,
        disc_id: disc.disc_id.clone(),
        rip_id: a.rip.clone(),
        edition: plan.edition.clone(),
        manual_metadata: None,
        tracks: plan.tracks.clone(),
        offline: a.offline.then_some(true),
        rip_mode: plan.mode,
        output_format: plan.format,
        flac_compression: plan.compression,
        gap_mode: plan.gaps,
        compute_replaygain: plan.no_replaygain.then_some(false),
        deemphasize: plan.deemphasize.then_some(true),
        write_cue: plan.no_cue.then_some(false),
        write_log: plan.no_log.then_some(false),
        strict_edges: plan.strict_edges.then_some(true),
        eject_after_rip: plan.eject.then_some(true),
    })
}

fn rip_state<'a>(detail: &'a DiscDriveDetail, id: &str) -> Option<&'a DiscDriveState> {
    if let Some(work) = &detail.workspace {
        return (work.rip_id == id).then_some(&work.state);
    }
    if let Some(drive) = &detail.summary
        && drive.rip_id.as_deref() == Some(id)
    {
        return Some(&drive.state);
    }
    // After ejection the drive can be empty or have a new disc. Only a saved
    // result fetched by rip ID ties the library entry to this rip.
    detail
        .disc
        .as_ref()
        .filter(|d| d.media_rev.is_none() && d.in_library)
        .map(|_| &DiscDriveState::Added)
}

fn keep_state(
    detail: &DiscDriveDetail,
    id: &str,
    edition: bool,
) -> Result<DiscKeepExpectedState, Error> {
    match rip_state(detail, id) {
        Some(DiscDriveState::Held) => Ok(DiscKeepExpectedState::Held),
        Some(DiscDriveState::SavedUnimported) if edition => {
            Err(Error::Usage("a saved rip cannot change edition"))
        }
        Some(DiscDriveState::SavedUnimported) => Ok(DiscKeepExpectedState::SavedUnimported),
        _ => Err(Error::Nothing(
            "only held or saved, unimported rips can be kept",
        )),
    }
}

async fn profile(client: &Client, a: &Profile, out: &mut dyn Write) -> Result<(), Error> {
    let server = &a.drive.server;
    let change = a.reset || a.overrides != args::Overrides::default();
    let key = match &a.drive_key {
        Some(key) if change => key.clone(),
        _ => {
            let seen = discover(client).await?;
            let drive = choose(&seen, &a.drive, |d| {
                a.drive_key.as_ref().is_none_or(|key| *key == d.drive_key)
            })?;
            if !change {
                return show_profile(client, server, out, drive).await;
            }
            drive.drive_key.clone()
        }
    };
    let set = client
        .call::<DiscsSetProfile>(&a.change(command_id()?, key))
        .await?;
    server::print(server, out, &set, |set| {
        set.profile
            .as_ref()
            .map_or_else(|| "Drive profile reset.\n".to_owned(), render::profile)
    })
}

async fn show_profile(
    client: &Client,
    server: &ServerArgs,
    out: &mut dyn Write,
    drive: &DiscDriveSummary,
) -> Result<(), Error> {
    let detail = get_drive(client, drive, Editions::FirstPage).await?;
    server::print(server, out, &detail, render::hardware)
}

fn detached(
    server: &ServerArgs,
    out: &mut dyn Write,
    started: &DiscJobStarted,
) -> Result<(), Error> {
    server::print(server, out, started, |started| {
        let mut text = format!("Job {}\n", started.job_id);
        if let Some(id) = &started.rip_id {
            text.push_str(&format!("Rip {}\n", safe_text(id)));
        }
        text
    })
}

async fn wait(
    client: &mut Client,
    server: &ServerArgs,
    out: &mut dyn Write,
    started: &DiscJobStarted,
) -> Result<Job, Error> {
    let job = crate::jobs::wait(client, started.job_id.into(), |_| {}, |_| {}).await?;
    if job.state != JobState::Succeeded || job.failed != 0 {
        server::print(server, out, &job, render::job)?;
        return Err(Error::Job(if job.state == JobState::Canceled {
            "was canceled"
        } else {
            "failed"
        }));
    }
    Ok(job)
}

async fn read_while_ripping<T>(
    mut read: impl AsyncFnMut() -> Result<T, Error>,
) -> Result<T, Error> {
    let mut unreachable_since = None;
    loop {
        match read().await {
            Err(Error::Client(error)) => {
                let Some(delay) = crate::jobs::hub_retry_delay(&error, &mut unreachable_since)
                else {
                    return Err(error.into());
                };
                // sleep: back off while the satellite reconnects to its hub
                sleep(delay).await;
            }
            result => return result,
        }
    }
}

/// The workspace alone cannot tell us whether this particular attempt has ended.
/// For example, a queued retry can still show the previous held state.
async fn publish(
    client: &Client,
    server: &ServerArgs,
    out: &mut dyn Write,
    started: &DiscJobStarted,
    requested: Option<&str>,
    detach: bool,
) -> Result<(), Error> {
    let id = started
        .rip_id
        .as_deref()
        .ok_or(Error::Nothing("the hub returned no rip ID"))?;
    if requested.is_some_and(|wanted| id != wanted) {
        return Err(Error::Nothing("the hub returned a different rip ID"));
    }
    if detach {
        return detached(server, out, started);
    }
    let params = JobGetParams {
        job_id: started.job_id,
    };
    let mut progress = render::Progress::default();
    loop {
        let job =
            read_while_ripping(async || Ok(client.call::<JobsGet>(&params).await?.job)).await?;
        if job.job_id != started.job_id {
            return Err(Error::Nothing("the hub returned a different job ID"));
        }
        if !server.json || job.state.ended() {
            let read = async || get_rip(client, id, Editions::FirstPage).await;
            let detail = match read_while_ripping(read).await {
                Ok(detail) => Some(detail),
                // A queued job may not have a workspace yet. Cancellation can remove it.
                Err(Error::Client(ritornel_client::Error::Call(rpc)))
                    if rpc.data.code == ErrorCode::NotFound =>
                {
                    None
                }
                Err(error) => return Err(error),
            };
            if let Some(detail) = &detail
                && !server.json
            {
                let text = progress.update(detail, started);
                if !text.is_empty() {
                    out.write_all(text.as_bytes())
                        .and_then(|()| out.flush())
                        .map_err(Error::Output)?;
                }
            }
            if job.state.ended() {
                let state = detail.as_ref().and_then(|d| rip_state(d, id));
                let result = serde_json::json!({
                    "job": job, "ripId": id, "state": state, "detail": detail
                });
                server::print(server, out, &result, |_| {
                    render::outcome(&job, detail.as_ref(), state, id)
                })?;
                return match state {
                    Some(DiscDriveState::Added) if job.state == JobState::Succeeded => Ok(()),
                    Some(DiscDriveState::Held) if job.state != JobState::Canceled => {
                        Err(Error::RipHeld)
                    }
                    _ => Err(Error::NotRipped),
                };
            }
        }
        // sleep: poll the rip job through publication and import
        sleep(POLL).await;
    }
}

async fn read_log(client: &Client, rip_id: String) -> Result<DiscLogPage, Error> {
    let mut params = DiscLogParams {
        rip_id,
        offset_bytes: Some(0),
        limit_bytes: None,
    };
    let mut log = client.call::<DiscsLog>(&params).await?;
    check_page(&log, 0)?;
    while let Some(offset) = log.next_offset_bytes {
        params.offset_bytes = Some(offset);
        let page = client.call::<DiscsLog>(&params).await?;
        check_page(&page, offset)?;
        if page.blake3 != log.blake3
            || page.total_bytes != log.total_bytes
            || page.integrity != log.integrity
        {
            return Err(Error::Nothing("the rip log changed while reading it"));
        }
        log.text.push_str(&page.text);
        log.next_offset_bytes = page.next_offset_bytes;
    }
    Ok(log)
}

fn check_page(page: &DiscLogPage, offset: u32) -> Result<(), Error> {
    let end = u32::try_from(page.text.len())
        .ok()
        .and_then(|n| offset.checked_add(n));
    let valid = match page.next_offset_bytes {
        Some(next) => next > offset && next < page.total_bytes && Some(next) == end,
        None => end == Some(page.total_bytes),
    };
    if offset != page.offset_bytes || !valid {
        return Err(Error::Nothing("the hub returned an incomplete rip log"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use ritornel_client::contract::{BootId, ErrorReason, JobId, Receipt, RpcError};
    use serde_json::{Value, from_slice, from_value, json};
    use tokio::sync::mpsc;

    #[derive(Parser)]
    struct Discs {
        #[command(subcommand)]
        command: DiscsCommand,
    }

    fn parse(line: &str) -> DiscsCommand {
        Discs::try_parse_from(std::iter::once("discs").chain(line.split_whitespace()))
            .unwrap()
            .command
    }

    fn drive(id: &str) -> Value {
        json!({
            "drive": id, "driveKey": format!("key-{id}"), "name": "Drive X",
            "vendor": "Acme", "product": "X", "revision": "1", "state": "ready",
            "away": false, "loaded": true, "calibrated": true, "mediaRev": 15,
            "discId": "disc", "title": "Low\nTide", "inLibrary": false,
            "uncertainTracks": 0, "hasCover": false
        })
    }

    fn workspace(id: &str, state: &str) -> Value {
        json!({
            "ripId": id, "driveKey": "key-a", "discId": "disc", "state": state,
            "updatedAtMs": 1, "uncertainTracks": 2
        })
    }

    fn snapshot() -> Value {
        json!({
            "bootId": BootId::from_bytes([1;16]), "revision": 1, "looking": false,
            "drives": [drive("a")], "recoverableRips": []
        })
    }

    fn detail() -> Value {
        let track = json!({
            "number":1, "isData":false, "durationMs":60500, "readDurationMs":2000,
            "pregapDurationMs":1000, "state":"uncertain", "preEmphasis":true,
            "preEmphasisSource":"toc", "copyPermitted":true, "fourChannel":true,
            "hdcd":true, "accurateRipV1":10, "accurateRipV2":5, "accurateRipTotal":20,
            "accurateRipShift":-2, "ctdb":3, "ctdbTotal":4, "testCopyVerified":true,
            "testCopyInconclusive":false, "rereadSectors":5, "votedSectors":2,
            "repairedSamples":1, "missingEdgeSamples":3, "damagedDurationMs":10,
            "suspiciousRanges":[{"positionMs":1234,"durationMs":10}],
            "suspiciousRangesTotal":1
        });
        json!({
            "summary": drive("a"),
            "profile": {
                "driveKey":"key-a", "vendor":"Acme", "product":"X", "revision":"1",
                "keyDiscsVerified":2, "measuredOffset":6, "overrideC2Mode":"force_off"
            },
            "effectiveOptions": {
                "readOffset": 6, "offsetSource": "measured", "ripMode": "secure",
                "outputFormat":"flac", "flacCompression":"standard", "gapMode":"append",
                "c2Mode":"force_off", "defeatCache":true, "overreadLeadIn":false,
                "overreadLeadOut":true, "computeReplaygain":true, "deemphasize":false,
                "writeCue":true, "writeLog":true, "strictEdges":false, "ejectAfterRip":false
            },
            "disc":{
                "mediaRev":15, "discId":"disc", "accurateRipId":"ar", "cddbId":"cddb",
                "ctdbTocid":"toc", "barcode":"231", "inLibrary":false, "knownRips":15,
                "accurateripStatus":"matched", "ctdbStatus":"offline", "metadataStatus":"matched",
                "hasCover":false, "editionsTotal":2, "selectedEdition":"ed", "editions":[{
                    "editionId":"ed", "source":"musicbrainz", "artist":"Ace", "title":"Tide",
                    "date":"2011", "country":"FR", "label":"X", "catalogNumber":"X12",
                    "discSubtitle":"Sea", "discNumber":1, "discTotal":1, "hasCover":false,
                    "approximate":true, "titles":["Moon"], "trackArtists":[]
                }],
                "logAvailable":true, "logBlake3":"abcdef", "destinationDir":"Music/Tide",
                "tracks":[track]
            }
        })
    }

    fn started() -> DiscJobStarted {
        DiscJobStarted {
            receipt: Receipt::accepted(CommandId::from_bytes([4; 16]), None),
            job_id: JobId::from_bytes([5; 16]),
            rip_id: Some("r".to_owned()),
        }
    }

    fn job(state: JobState) -> Value {
        let job = Job {
            job_id: started().job_id,
            kind: "discs.rip".to_owned(),
            state,
            failed: 0,
            ..crate::jobs::tests::job()
        };
        json!({"job":job, "failedItems":[]})
    }

    /// Exact request order and parameters, apart from fresh idempotency keys.
    async fn scripted(
        line: &str,
        steps: Vec<(&str, Value, Value)>,
    ) -> (Result<(), Error>, Vec<u8>) {
        let command = parse(line);
        let mut out = Vec::new();
        let (outgoing, mut requests) = mpsc::channel::<String>(4);
        let (replies, incoming) = mpsc::channel(4);
        let mut client = Client::over_memory(outgoing, incoming);
        let serve = async {
            for (method, params, answer) in steps {
                let raw = requests.recv().await.expect("missing call");
                let mut request: Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(request["method"], method);
                let actual = request["params"].as_object_mut().unwrap();
                if params.get("commandId").is_some() {
                    let _: CommandId = from_value(actual["commandId"].clone()).unwrap();
                    actual.insert("commandId".into(), Value::Null);
                }
                assert_eq!(request["params"], params, "{method}");
                let mut response = json!({"jsonrpc":"2.0", "id":request["id"]});
                if answer.get("code").is_some() {
                    response["error"] = answer;
                } else {
                    response["result"] = answer;
                }
                replies.send(response.to_string()).await.unwrap();
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(execute(&command, &mut client, &mut out), serve)
        })
        .await
        .expect("script never completed");
        (result, out)
    }

    #[test]
    fn drive_id_wins_but_duplicate_names_or_loaded_media_need_a_choice() {
        let mut seen: DiscDrives = from_value(snapshot()).unwrap();
        let auto = Drive {
            drive: None,
            server: ServerArgs::default(),
        };
        let loaded = |d: &DiscDriveSummary| d.loaded;
        assert_eq!(choose(&seen, &auto, loaded).unwrap().drive, "a");
        seen.drives[0].loaded = false;
        assert!(choose(&seen, &auto, loaded).is_err());
        seen.drives.push(from_value(drive("b")).unwrap());
        assert_eq!(choose(&seen, &auto, loaded).unwrap().drive, "b");
        seen.drives[0].loaded = true;
        assert!(
            choose(&seen, &auto, loaded)
                .unwrap_err()
                .to_string()
                .contains("a, b")
        );
        let mut named = Drive {
            drive: Some("drive x".into()),
            ..auto
        };
        assert!(choose(&seen, &named, loaded).is_err());
        named.drive = Some("b".into());
        assert_eq!(choose(&seen, &named, loaded).unwrap().drive, "b");
        seen.drives.clear();
        assert!(choose(&seen, &named, loaded).is_err());
    }

    #[test]
    fn recoveries_include_detached_work_without_counting_the_current_rip_twice() {
        let mut seen: DiscDrives = from_value(snapshot()).unwrap();
        let mut target = Drive {
            drive: None,
            server: ServerArgs::default(),
        };
        assert!(choose_rip(&seen, &target, RipAction::Keep).is_err());
        seen.recoverable_rips
            .push(from_value(workspace("r", "held")).unwrap());
        seen.drives[0].rip_id = Some("r".into());
        seen.drives[0].state = DiscDriveState::Held;
        assert_eq!(choose_rip(&seen, &target, RipAction::Keep).unwrap(), "r");
        seen.recoverable_rips
            .push(from_value(workspace("s", "saved_unimported")).unwrap());
        assert!(
            choose_rip(&seen, &target, RipAction::Log)
                .unwrap_err()
                .to_string()
                .contains("r, s")
        );
        target.drive = Some("a".into());
        assert_eq!(choose_rip(&seen, &target, RipAction::Keep).unwrap(), "r");
        assert_eq!(choose_rip(&seen, &target, RipAction::Discard).unwrap(), "r");
        assert_eq!(choose_rip(&seen, &target, RipAction::Log).unwrap(), "r");
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_drive_never_uses_a_detached_rip_with_the_same_key() {
        let mut seen = snapshot();
        seen["drives"][0]["drive"] = json!("sr0");
        seen["recoverableRips"] = json!([workspace("detached", "held")]);
        seen["nextCursor"] = json!("unrelated");
        for command in ["keep", "discard", "log"] {
            let line = format!("{command} --drive sr0");
            let (result, out) =
                scripted(&line, vec![("discs.list", json!({}), seen.clone())]).await;
            assert!(matches!(result, Err(Error::Nothing(_))), "{command}");
            assert!(out.is_empty());
        }
        seen["drives"][0]["state"] = json!("added");
        seen["drives"][0]["ripId"] = json!("live");
        for command in ["keep", "discard"] {
            let line = format!("{command} --drive sr0");
            let (result, out) =
                scripted(&line, vec![("discs.list", json!({}), seen.clone())]).await;
            assert!(matches!(result, Err(Error::Nothing(_))), "{command}");
            assert!(out.is_empty());
        }
        let (result, out) = scripted(
            "log --drive sr0",
            vec![
                ("discs.list", json!({}), seen),
                (
                    "discs.log",
                    json!({"ripId":"live","offsetBytes":0}),
                    json!({
                        "offsetBytes":0,"text":"ok\r\n","totalBytes":4,
                        "blake3":"abc","integrity":"valid"
                    }),
                ),
            ],
        )
        .await;
        result.unwrap();
        assert_eq!(out, b"ok\n");
    }

    #[tokio::test(start_paused = true)]
    async fn identification_polls_only_the_selected_drive_until_ready() {
        let mut seen = snapshot();
        seen["drives"] = json!([drive("a"), drive("b")]);
        seen["drives"][0]["state"] = json!("identifying");
        seen["drives"][1]["state"] = json!("identifying");
        let mut identifying = detail();
        identifying["summary"]["state"] = json!("identifying");
        let (result, _) = scripted(
            "eject --drive a",
            vec![
                ("discs.list", json!({}), seen),
                ("discs.get", json!({"drive":"a"}), identifying),
                ("discs.get", json!({"drive":"a"}), detail()),
                (
                    "discs.eject",
                    json!({"commandId":null,"drive":"a","mediaRev":15}),
                    json!(started().receipt),
                ),
            ],
        )
        .await;
        result.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn identification_stops_on_a_disc_swap() {
        let mut seen = snapshot();
        seen["drives"][0]["state"] = json!("identifying");
        let mut swapped = detail();
        swapped["summary"]["mediaRev"] = json!(16);
        let (result, out) = scripted(
            "rip --detach",
            vec![
                ("discs.list", json!({}), seen),
                ("discs.get", json!({"drive":"a"}), swapped),
            ],
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("changed"));
        assert!(out.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn identification_times_out_without_starting_a_job() {
        let mut seen = snapshot();
        seen["drives"][0]["state"] = json!("identifying");
        let mut identifying = detail();
        identifying["summary"]["state"] = json!("identifying");
        let mut steps = vec![("discs.list", json!({}), seen)];
        for _ in 1..IDENTIFICATION.as_millis() / POLL.as_millis() {
            steps.push(("discs.get", json!({"drive":"a"}), identifying.clone()));
        }
        let (result, out) = scripted("calibrate --detach", steps).await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("still identifying")
        );
        assert!(out.is_empty());
    }

    #[test]
    fn list_includes_speed_recovery_and_escaped_titles() {
        let mut seen = snapshot();
        seen["recoverableRips"] = json!([workspace("r", "saved_unimported")]);
        let d = &mut seen["drives"][0];
        d["speedX100"] = json!(375);
        d["progressPercent"] = json!(43);
        d["remainingDurationMs"] = json!(63400);
        let text = render::list(&from_value(seen).unwrap());
        for part in [
            "Drive X (a)",
            "key-a",
            "calibrated",
            "Low\\nTide",
            "43%",
            "3.75×",
            "ETA 1:03.400",
            "Rip r",
            "saved_unimported",
            "2 uncertain tracks",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    #[test]
    fn info_includes_profile_editions_and_track_evidence() {
        let mut data = detail();
        data["disc"]["htoa"] = data["disc"]["tracks"][0].clone();
        data["disc"]["editions"][0]["label"] = json!("X\u{1b}");
        let text = render::info(&from_value(data).unwrap());
        for part in [
            "Measured offset",
            "Overrides",
            "force-off",
            "Effective options",
            "AccurateRip ID",
            "CTDB TOCID",
            "Editions (1 of 2)",
            "* ed",
            "approximate",
            "2011, FR, X\\u{1b}, X12",
            "Sea",
            "HTOA",
            "1:00.500",
            "0:01.000",
            "PRE DCP 4CH HDCD",
            "AR v1 10  v2 5  total 20  shift -2",
            "CTDB 3/4",
            "Test & Copy matched",
            "Rereads 5",
            "voted 2",
            "repaired 1",
            "missing edges 3",
            "0:01.234 (+10 ms)",
            "Music/Tide",
            "abcdef",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains('\u{1b}'));
    }

    #[tokio::test(start_paused = true)]
    async fn info_follows_edition_pages_by_drive_or_rip() {
        let mut first = detail();
        first["disc"]["nextEditionsCursor"] = json!("more");
        let mut next = detail();
        next["disc"]["editions"][0]["editionId"] = json!("second");
        for (line, target) in [
            ("info --drive a --json", json!({"drive":"a"})),
            ("info --rip r --json", json!({"ripId":"r"})),
        ] {
            let mut steps = Vec::new();
            if target.get("drive").is_some() {
                steps.push(("discs.list", json!({}), snapshot()));
            }
            let mut page = target.clone();
            page["editionsCursor"] = json!("more");
            steps.push(("discs.get", target, first.clone()));
            steps.push(("discs.get", page, next.clone()));
            let (result, out) = scripted(line, steps).await;
            result.unwrap();
            let reply: Value = from_slice(&out).unwrap();
            let disc = &reply["disc"];
            assert_eq!(disc["editions"][0]["editionId"], "ed");
            assert_eq!(disc["editions"][1]["editionId"], "second");
            assert!(disc.get("nextEditionsCursor").is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn edition_pages_reject_a_repeated_cursor_or_changed_medium() {
        let mut first = detail();
        first["disc"]["nextEditionsCursor"] = json!("more");
        let mut swapped = detail();
        swapped["summary"]["mediaRev"] = json!(16);
        for (page, message) in [(first.clone(), "repeated"), (swapped, "changed")] {
            let (result, out) = scripted(
                "info",
                vec![
                    ("discs.list", json!({}), snapshot()),
                    ("discs.get", json!({"drive":"a"}), first.clone()),
                    (
                        "discs.get",
                        json!({"drive":"a","editionsCursor":"more"}),
                        page,
                    ),
                ],
            )
            .await;
            assert!(result.unwrap_err().to_string().contains(message));
            assert!(out.is_empty());
        }
    }

    #[test]
    fn profile_and_defaults_keep_omitted_values() {
        let DiscsCommand::Profile(p) = parse("profile --offset -6 --clear-c2 --defeat-cache false")
        else {
            panic!()
        };
        let id = CommandId::from_bytes([1; 16]);
        assert_eq!(
            json!(p.change(id, "k".into())),
            json!({
                "commandId":id,"driveKey":"k","readOffset":-6,"c2Mode":null,"defeatCache":false
            })
        );
        let DiscsCommand::Settings(s) = parse("settings --clear-output-dir --log false") else {
            panic!()
        };
        assert_eq!(
            json!(s.changes()),
            json!({"outputDir":null,"writeLog":false})
        );
    }

    #[tokio::test(start_paused = true)]
    async fn discard_finds_ambiguity_on_the_next_page_before_sending_any_command() {
        let mut first = snapshot();
        first["nextCursor"] = json!("next");
        first["recoverableRips"] = json!([workspace("r", "held")]);
        let mut next = snapshot();
        next["recoverableRips"] = json!([workspace("s", "held")]);
        let (result, out) = scripted(
            "discard --json",
            vec![
                ("discs.list", json!({}), first),
                ("discs.list", json!({"cursor":"next"}), next),
            ],
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("r, s"));
        assert!(out.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn detached_rip_pins_media_without_waiting_for_another_drive() {
        let mut seen = snapshot();
        let mut other = drive("b");
        other["state"] = json!("identifying");
        seen["drives"] = json!([drive("a"), other]);
        let (result, out) = scripted(
            "rip --drive a --mode test-and-copy --tracks 1,3 --no-cue --offline --detach --json",
            vec![
                ("discs.list", json!({}), seen),
                ("discs.get", json!({"drive":"a"}), detail()),
                (
                    "discs.rip",
                    json!({
                        "commandId":null, "drive":"a", "mediaRev":15, "discId":"disc",
                        "ripMode":"test_and_copy", "tracks":[1,3], "writeCue":false,"offline":true
                    }),
                    json!(started()),
                ),
            ],
        )
        .await;
        result.unwrap();
        assert_eq!(from_slice::<Value>(&out).unwrap(), json!(started()));
    }

    #[tokio::test(start_paused = true)]
    async fn keep_waits_for_its_job_and_rip_then_prints_one_json_object() {
        for (state, job_state) in [
            ("added", JobState::Succeeded),
            ("held", JobState::Succeeded),
            ("saved_unimported", JobState::Failed),
            ("failed", JobState::Failed),
            ("interrupted", JobState::Canceled),
            ("added", JobState::Canceled),
        ] {
            let mut before = detail();
            before["workspace"] = workspace("r", "saved_unimported");
            let mut after = detail();
            after["workspace"] = workspace("r", state);
            after["summary"] = Value::Null;
            let job_id = started().job_id;
            let (result, out) = scripted(
                "keep --rip r --json",
                vec![
                    ("discs.get", json!({"ripId":"r"}), before),
                    (
                        "discs.keep",
                        json!({
                            "commandId":null,"ripId":"r","expectedState":"saved_unimported"
                        }),
                        json!(started()),
                    ),
                    ("jobs.get", json!({"jobId":job_id}), job(JobState::Running)),
                    ("jobs.get", json!({"jobId":job_id}), job(job_state)),
                    ("discs.get", json!({"ripId":"r"}), after),
                ],
            )
            .await;
            let reply: Value = from_slice(&out).unwrap();
            assert_eq!(reply["job"]["jobId"], json!(job_id));
            assert_eq!(reply["detail"]["workspace"]["state"], state);
            match (state, job_state) {
                ("added", JobState::Succeeded) => result.unwrap(),
                ("held", _) => assert!(matches!(result, Err(Error::RipHeld))),
                _ => assert!(matches!(result, Err(Error::NotRipped))),
            }
        }
    }

    #[test]
    fn only_a_detached_completed_result_can_stand_in_for_an_added_workspace() {
        use ritornel_client::contract::ReleaseId;
        let mut result: DiscDriveDetail = from_value(detail()).unwrap();
        let disc = result.disc.as_mut().unwrap();
        disc.in_library = true;
        disc.release_id = Some(ReleaseId::from_bytes([6; 16]));
        assert_eq!(rip_state(&result, "r"), None);
        result.summary = None;
        assert_eq!(rip_state(&result, "r"), None);
        result.disc.as_mut().unwrap().media_rev = None;
        assert_eq!(rip_state(&result, "r"), Some(&DiscDriveState::Added));
        result.disc.as_mut().unwrap().in_library = false;
        assert_eq!(rip_state(&result, "r"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn completed_rip_survives_ejection_and_temporary_hub_loss() {
        let mut after = detail();
        after["summary"]["loaded"] = json!(false);
        after["summary"]["state"] = json!("empty");
        after["summary"]["mediaRev"] = json!(16);
        after["summary"]["problem"] = json!("unrelated drive problem");
        after["disc"]["mediaRev"] = Value::Null;
        after["disc"]["inLibrary"] = json!(true);
        let away = RpcError::new(ErrorCode::Unavailable, "hub temporarily away")
            .with_reason(ErrorReason::HubUnreachable);
        let get = json!({"jobId":started().job_id});
        let (result, out) = scripted(
            "rip --eject",
            vec![
                ("discs.list", json!({}), snapshot()),
                ("discs.get", json!({"drive":"a"}), detail()),
                (
                    "discs.rip",
                    json!({
                        "drive":"a","mediaRev":15,"discId":"disc",
                        "commandId":null,"ejectAfterRip":true
                    }),
                    json!(started()),
                ),
                ("jobs.get", get.clone(), json!(away)),
                ("jobs.get", get, job(JobState::Succeeded)),
                ("discs.get", json!({"ripId":"r"}), json!(away)),
                ("discs.get", json!({"ripId":"r"}), after),
            ],
        )
        .await;
        result.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("The album is in the library."));
        assert!(!text.contains("unrelated drive problem"));
    }

    #[test]
    fn saved_rips_reject_edition_changes_and_unrelated_state() {
        let mut data = detail();
        data["workspace"] = workspace("r", "saved_unimported");
        let d = from_value(data).unwrap();
        assert!(matches!(keep_state(&d, "r", true), Err(Error::Usage(_))));
        assert!(keep_state(&d, "other", false).is_err());
        let job = crate::jobs::tests::job();
        let text = render::outcome(&job, Some(&d), rip_state(&d, "r"), "r");
        assert!(text.contains("Audio was saved"));
        assert!(text.contains("ritornelctl discs keep --rip r"));
    }

    #[tokio::test(start_paused = true)]
    async fn log_pages_follow_byte_offsets_and_report_bad_checksums_after_printing() {
        for integrity in ["valid", "invalid", "missing_checksum"] {
            let (result, out) = scripted(
                "log --rip r --json",
                vec![
                    (
                        "discs.log",
                        json!({"ripId":"r","offsetBytes":0}),
                        json!({
                            "offsetBytes":0,"nextOffsetBytes":2,"text":"é","totalBytes":4,
                            "blake3":"abc","integrity":integrity
                        }),
                    ),
                    (
                        "discs.log",
                        json!({"ripId":"r","offsetBytes":2}),
                        json!({
                            "offsetBytes":2,"text":"x\n","totalBytes":4,
                            "blake3":"abc","integrity":integrity
                        }),
                    ),
                ],
            )
            .await;
            assert_eq!(result.is_err(), integrity == "invalid");
            let answer: Value = from_slice(&out).unwrap();
            assert_eq!(answer["text"], "éx\n");
            assert_eq!(answer["integrity"], integrity);
            assert!(answer.get("nextOffsetBytes").is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stop_requests_cancellation_for_the_selected_job() {
        let mut seen = snapshot();
        let id = started().job_id;
        seen["drives"][0]["activeJobId"] = json!(id);
        let mut canceled = json!(started().receipt);
        canceled["job"] = job(JobState::Canceling)["job"].clone();
        let (result, out) = scripted(
            "stop --drive a --json",
            vec![
                ("discs.list", json!({}), seen),
                (
                    "jobs.cancel",
                    json!({"jobId":id,"commandId":null}),
                    canceled.clone(),
                ),
            ],
        )
        .await;
        result.unwrap();
        assert_eq!(from_slice::<Value>(&out).unwrap(), canceled);
    }

    #[tokio::test(start_paused = true)]
    async fn calibration_defaults_to_all_checks() {
        let mut answer = started();
        answer.rip_id = None;
        let (result, out) = scripted(
            "calibrate --detach --json",
            vec![
                ("discs.list", json!({}), snapshot()),
                (
                    "discs.calibrate",
                    json!({
                        "commandId":null,"drive":"a","mediaRev":15,
                        "checks":["cache","accurate_stream","c2","offset"]
                    }),
                    json!(answer),
                ),
            ],
        )
        .await;
        result.unwrap();
        assert_eq!(from_slice::<Value>(&out).unwrap(), json!(answer));
    }

    #[tokio::test(start_paused = true)]
    async fn failed_verification_is_visible_even_when_the_job_succeeded() {
        for verified in [Some(false), None, Some(true)] {
            let topics = json!({"topics":["jobs","servers"]});
            let mut after = detail();
            after["disc"]["lastVerifyOk"] = json!(verified);
            let (result, out) = scripted(
                "verify --rip r --offline --json",
                vec![
                    (
                        "discs.verify",
                        json!({"commandId":null,"ripId":"r","offline":true}),
                        json!(started()),
                    ),
                    ("events.subscribe", topics.clone(), topics),
                    (
                        "jobs.get",
                        json!({"jobId":started().job_id}),
                        job(JobState::Succeeded),
                    ),
                    ("discs.get", json!({"ripId":"r"}), after),
                ],
            )
            .await;
            assert_eq!(result.is_ok(), verified == Some(true));
            assert_eq!(
                from_slice::<Value>(&out).unwrap()["lastVerifyOk"],
                json!(verified)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn verification_rejects_an_unrelated_or_missing_rip_id() {
        for rip_id in [Some("other".to_owned()), None] {
            let answer = DiscJobStarted {
                rip_id,
                ..started()
            };
            let (result, out) = scripted(
                "verify --rip r --detach",
                vec![(
                    "discs.verify",
                    json!({"commandId":null,"ripId":"r"}),
                    json!(answer),
                )],
            )
            .await;
            assert!(result.unwrap_err().to_string().contains("different rip ID"));
            assert!(out.is_empty());
        }
    }

    #[test]
    fn progress_labels_hidden_audio_without_printing_an_empty_phase() {
        let mut data = detail();
        data["summary"]["phase"] = json!("reading");
        data["summary"]["activeJobId"] = json!(started().job_id);
        data["summary"]["ripId"] = json!("r");
        data["disc"]["htoa"] = data["disc"]["tracks"][0].clone();
        data["disc"]["htoa"]["number"] = json!(0);
        let mut reading: DiscDriveDetail = from_value(data).unwrap();
        let mut progress = render::Progress::default();
        let text = progress.update(&reading, &started());
        assert!(text.contains("HTOA  uncertain"));
        assert!(text.contains("Track  1  uncertain"));
        reading.summary.as_mut().unwrap().phase = None;
        assert!(progress.update(&reading, &started()).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn progress_only_reports_changes_and_an_exact_retry_command() {
        let mut reading = detail();
        reading["summary"]["phase"] = json!("reading");
        reading["summary"]["activeJobId"] = json!(started().job_id);
        reading["summary"]["ripId"] = json!("r");
        let mut held = reading.clone();
        held["workspace"] = workspace("r", "held");
        let get = json!({"jobId":started().job_id});
        let (result, out) = scripted(
            "rip",
            vec![
                ("discs.list", json!({}), snapshot()),
                ("discs.get", json!({"drive":"a"}), detail()),
                (
                    "discs.rip",
                    json!({
                        "drive":"a","mediaRev":15,"discId":"disc","commandId":null
                    }),
                    json!(started()),
                ),
                ("jobs.get", get.clone(), job(JobState::Running)),
                ("discs.get", json!({"ripId":"r"}), reading),
                ("jobs.get", get, job(JobState::Succeeded)),
                ("discs.get", json!({"ripId":"r"}), held),
            ],
        )
        .await;
        assert!(matches!(result, Err(Error::RipHeld)));
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches("reading").count(), 1);
        assert_eq!(text.matches("Track  1  uncertain").count(), 1);
        assert!(text.contains("ritornelctl discs rip --rip r"));
        assert!(text.contains("ritornelctl discs keep --rip r"));
    }

    #[test]
    fn log_rejects_unadvanced_or_truncated_pages() {
        let mut page = DiscLogPage {
            offset_bytes: 0,
            total_bytes: 4,
            text: "é".to_owned(),
            integrity: DiscLogIntegrity::Valid,
            blake3: "abc".into(),
            next_offset_bytes: None,
        };
        for next in [None, Some(0), Some(1), Some(3)] {
            page.next_offset_bytes = next;
            assert!(check_page(&page, 0).is_err());
        }
        page.next_offset_bytes = Some(2);
        check_page(&page, 0).unwrap();
    }
}
