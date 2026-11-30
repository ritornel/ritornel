//! `ritornelctl devices`: the players and folders the library is synced to.
//! See "Devices" in docs/internals/contract.md.
//!
//! A device is named by its name or its ID. A sync is the server's, not this
//! program's: it carries on if this program is stopped, and `ritornelctl
//! jobs --cancel` stops it.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use ritornel_client::Client;
use ritornel_client::contract::methods::{
    DevicesActions, DevicesAddFolder, DevicesEject, DevicesForget, DevicesFormats, DevicesGet,
    DevicesList, DevicesPlays, DevicesResolve, DevicesSet, DevicesSync, DevicesUnmanaged,
};
use ritornel_client::contract::transcode::{Mp3, Target, Vbr};
use ritornel_client::contract::{
    AddSyncFolderParams, ErrorCode, Id, JobState, NoParams, ResolveSyncDeviceParams, RpcError,
    SetSyncDeviceParams, SyncDevice, SyncDeviceActionKind, SyncDeviceActionState,
    SyncDeviceActions, SyncDeviceActionsParams, SyncDeviceActivity, SyncDeviceAttentionLevel,
    SyncDeviceChanged, SyncDeviceChoice, SyncDeviceCommandParams, SyncDeviceConnection,
    SyncDeviceDelivery, SyncDeviceDetail, SyncDeviceDone, SyncDeviceFormat, SyncDeviceFormats,
    SyncDeviceGroupBy, SyncDeviceHiRes, SyncDeviceKind, SyncDeviceLogClock, SyncDeviceLossless,
    SyncDeviceLossy, SyncDeviceOnConnect, SyncDeviceOnLibraryChange, SyncDeviceOutcome,
    SyncDevicePageParams, SyncDeviceParams, SyncDevicePlays, SyncDevicePurpose,
    SyncDeviceResolution, SyncDeviceRow, SyncDeviceRunState, SyncDeviceSetup, SyncDeviceSourceSpec,
    SyncDeviceSyncParams, SyncDeviceUnmanaged, SyncDeviceWhenFull, SyncDevicesList,
};
use ritornel_client::local;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::cli::{Error, ServerArgs};
use crate::server::{self, facts, safe_text};
use crate::status::size;

/// How long this program waits between two looks at a sync.
const LOOK_EVERY: Duration = Duration::from_millis(500);

/// How many rows a page is where nothing says.
const PAGE: u64 = 50;

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum DevicesCommand {
    List(ServerArgs),
    Get(DeviceArgs),
    Formats(DeviceArgs),
    Actions(ActionsArgs),
    Plays(PageArgs),
    Unmanaged(PageArgs),
    AddFolder(AddFolderArgs),
    Set(Box<SetArgs>),
    Resolve(ResolveArgs),
    Sync(SyncArgs),
    Eject(DeviceArgs),
    Forget(DeviceArgs),
}

/// What a command about one device takes.
#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct DeviceArgs {
    /// The device, by its name or its ID.
    pub(crate) device: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

/// What a command that pages takes.
#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct PageArgs {
    pub(crate) device: String,
    #[arg(long)]
    pub(crate) offset: Option<u64>,
    #[arg(long)]
    pub(crate) limit: Option<u64>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

/// What `devices actions` takes.
#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ActionsArgs {
    pub(crate) device: String,
    /// The last run's rows, in place of the next plan's.
    #[arg(long)]
    pub(crate) run: bool,
    /// album, artist, track or source.
    #[arg(long)]
    pub(crate) group_by: Option<String>,
    /// The group whose rows are shown.
    #[arg(long)]
    pub(crate) parent: Option<String>,
    /// add, replace, remove, conflict or blocked.
    #[arg(long)]
    pub(crate) kind: Option<String>,
    /// waiting, done, failed and so on.
    #[arg(long)]
    pub(crate) state: Option<String>,
    #[arg(long)]
    pub(crate) offset: Option<u64>,
    #[arg(long)]
    pub(crate) limit: Option<u64>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

/// What `devices add-folder` takes.
#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct AddFolderArgs {
    pub(crate) folder: PathBuf,
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// car-stereo, phone, other-player or plain-copy.
    #[arg(long)]
    pub(crate) purpose: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

/// On or off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Switch {
    On,
    Off,
}

/// What `devices set` takes.
#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SetArgs {
    pub(crate) device: String,
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// A key, or `default`.
    #[arg(long)]
    pub(crate) icon: Option<String>,
    #[arg(long, value_enum)]
    pub(crate) ignored: Option<Switch>,
    /// A JSON file of the whole list of sources, or `-` for standard input.
    #[arg(long)]
    pub(crate) sources: Option<PathBuf>,
    /// A format's name, as `devices formats` prints it.
    #[arg(long)]
    pub(crate) format: Option<String>,
    #[arg(long)]
    pub(crate) purpose: Option<String>,
    /// Pixels, or `none`.
    #[arg(long)]
    pub(crate) cover: Option<String>,
    #[arg(long, value_enum)]
    pub(crate) id3v1: Option<Switch>,
    /// Bytes, or `default`.
    #[arg(long)]
    pub(crate) reserve: Option<String>,
    /// Bytes, or `none`.
    #[arg(long)]
    pub(crate) limit: Option<String>,
    /// ask or fill.
    #[arg(long)]
    pub(crate) when_full: Option<String>,
    /// nothing, ask or sync.
    #[arg(long)]
    pub(crate) on_connect: Option<String>,
    /// nothing or sync.
    #[arg(long)]
    pub(crate) on_library_change: Option<String>,
    #[arg(long, value_enum)]
    pub(crate) read_plays: Option<Switch>,
    #[arg(long, value_enum)]
    pub(crate) scrobble_plays: Option<Switch>,
    /// local or utc.
    #[arg(long)]
    pub(crate) log_clock: Option<String>,
    /// Days, or `never`.
    #[arg(long)]
    pub(crate) remind: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

/// What `devices resolve` takes.
#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ResolveArgs {
    pub(crate) device: String,
    /// keep-library, keep-device or skip.
    pub(crate) choice: String,
    /// The conflicts, by their IDs. With none, every one needs `--all`.
    pub(crate) conflicts: Vec<Id>,
    #[arg(long)]
    pub(crate) all: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

/// What `devices sync` takes.
#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SyncArgs {
    pub(crate) device: String,
    /// The plan that was read, where another is not to be carried out.
    #[arg(long)]
    pub(crate) plan: Option<u64>,
    #[arg(long)]
    pub(crate) adopt: bool,
    #[arg(long)]
    pub(crate) accept_cut: bool,
    #[arg(long)]
    pub(crate) skip_retags: bool,
    #[arg(long)]
    pub(crate) no_wait: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

/// A word of the contract's, as the command line writes it: with hyphens.
fn word<T: DeserializeOwned>(text: &str, message: &'static str) -> Result<T, Error> {
    serde_json::from_value(serde_json::Value::String(text.replace('-', "_")))
        .map_err(|_| Error::Usage(message))
}

/// A word of the contract's, as it is printed.
fn said<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(word)) => word.replace('_', " "),
        _ => String::new(),
    }
}

/// A number, or a word that clears it.
fn cleared<T: std::str::FromStr>(
    text: &str,
    clears: &str,
    message: &'static str,
) -> Result<Option<T>, Error> {
    if text == clears {
        return Ok(None);
    }
    text.parse().map(Some).map_err(|_| Error::Usage(message))
}

/// A format by the name it is printed with.
fn format_named(name: &str) -> Option<SyncDeviceFormat> {
    let as_is = |hi_res| SyncDeviceFormat {
        lossless: SyncDeviceLossless::AsIs,
        hi_res,
        lossy: SyncDeviceLossy::AsIs,
    };
    match name {
        "flac" => return Some(as_is(SyncDeviceHiRes::AsIs)),
        "flac-cd" => return Some(as_is(SyncDeviceHiRes::Cd)),
        _ => {}
    }
    let (codec, rate) = name.split_once('-')?;
    let target = match (codec, rate) {
        ("mp3", "v0") => Target::Mp3 { mode: Mp3::V0 },
        ("mp3", "v2") => Target::Mp3 { mode: Mp3::V2 },
        ("mp3", kbps) => Target::Mp3 {
            mode: Mp3::Cbr(kbps.parse().ok()?),
        },
        ("opus", kbps) => Target::Opus {
            bitrate_kbps: kbps.parse().ok()?,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        _ => return None,
    };
    Some(SyncDeviceFormat {
        lossless: SyncDeviceLossless::Encode { target },
        ..as_is(SyncDeviceHiRes::AsIs)
    })
}

/// The name a format is printed with.
fn format_name(format: &SyncDeviceFormat) -> String {
    match format.lossless {
        SyncDeviceLossless::AsIs => match format.hi_res {
            SyncDeviceHiRes::AsIs => "flac".to_owned(),
            SyncDeviceHiRes::Cd => "flac-cd".to_owned(),
        },
        SyncDeviceLossless::Encode { target } => match target {
            Target::Mp3 { mode: Mp3::V0 } => "mp3-v0".to_owned(),
            Target::Mp3 { mode: Mp3::V2 } => "mp3-v2".to_owned(),
            Target::Mp3 {
                mode: Mp3::Cbr(kbps),
            } => format!("mp3-{kbps}"),
            Target::Opus { bitrate_kbps, .. } => format!("opus-{bitrate_kbps}"),
            Target::Flac {} => "flac".to_owned(),
        },
    }
}

/// The sources a file holds: the list as `devices get --json` prints it, or
/// as the contract takes it.
fn read_sources(path: &std::path::Path) -> Result<Vec<SyncDeviceSourceSpec>, Error> {
    let mut text = String::new();
    if path == std::path::Path::new("-") {
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(Error::SourcesFile)?;
    } else {
        text = std::fs::read_to_string(path).map_err(Error::SourcesFile)?;
    }
    serde_json::from_str(&text)
        .map_err(|_| Error::Usage("the sources are not a list the server takes"))
}

/// What is asked of the server where a device is named.
fn not_found(message: &str) -> ritornel_client::Error {
    ritornel_client::Error::Call(RpcError::new(ErrorCode::NotFound, message))
}

/// The device with this ID, or the only one with this name.
async fn find(client: &Client, named: &str) -> Result<Id, ritornel_client::Error> {
    if let Ok(id) = named.parse() {
        return Ok(id);
    }
    let list = client.call::<DevicesList>(&NoParams {}).await?;
    let mut found = list
        .devices
        .iter()
        .filter(|device| device.name.eq_ignore_ascii_case(named));
    match (found.next(), found.next()) {
        (Some(only), None) => Ok(only.device_id),
        (Some(_), Some(_)) => Err(not_found("more than one device has that name: use its ID")),
        (None, _) => Err(not_found("no device has that name")),
    }
}

pub(crate) fn run(
    command: DevicesCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        DevicesCommand::List(args) => {
            let list = server::ask(&args, env, async |client| {
                client.call::<DevicesList>(&NoParams {}).await
            })?;
            server::print(&args, out, &list, serde_json::to_string_pretty, render_list)
        }
        DevicesCommand::Get(args) => {
            let detail = server::ask(&args.server, env, async |client| {
                let device_id = find(client, &args.device).await?;
                client
                    .call::<DevicesGet>(&SyncDeviceParams { device_id })
                    .await
            })?;
            server::print(
                &args.server,
                out,
                &detail,
                serde_json::to_string_pretty,
                render,
            )
        }
        DevicesCommand::Formats(args) => {
            let formats = server::ask(&args.server, env, async |client| {
                let device_id = find(client, &args.device).await?;
                client
                    .call::<DevicesFormats>(&SyncDeviceParams { device_id })
                    .await
            })?;
            server::print(
                &args.server,
                out,
                &formats,
                serde_json::to_string_pretty,
                render_formats,
            )
        }
        DevicesCommand::Actions(args) => actions(&args, env, out),
        DevicesCommand::Plays(args) => {
            let plays = server::ask(&args.server, env, async |client| {
                let page = page(client, &args).await?;
                client.call::<DevicesPlays>(&page).await
            })?;
            server::print(
                &args.server,
                out,
                &plays,
                serde_json::to_string_pretty,
                render_plays,
            )
        }
        DevicesCommand::Unmanaged(args) => {
            let files = server::ask(&args.server, env, async |client| {
                let page = page(client, &args).await?;
                client.call::<DevicesUnmanaged>(&page).await
            })?;
            server::print(
                &args.server,
                out,
                &files,
                serde_json::to_string_pretty,
                render_unmanaged,
            )
        }
        DevicesCommand::AddFolder(args) => add_folder(&args, env, out),
        DevicesCommand::Set(args) => set(&args, env, out),
        DevicesCommand::Resolve(args) => resolve(&args, env, out),
        DevicesCommand::Sync(args) => sync(&args, env, out),
        DevicesCommand::Eject(args) => {
            let done = server::ask(&args.server, env, async |client| {
                let params = command_on(client, &args.device).await?;
                client.call::<DevicesEject>(&params).await
            })?;
            print_done(&args.server, out, &done, "It is safe to unplug.\n")
        }
        DevicesCommand::Forget(args) => {
            let done = server::ask(&args.server, env, async |client| {
                let params = command_on(client, &args.device).await?;
                client.call::<DevicesForget>(&params).await
            })?;
            print_done(
                &args.server,
                out,
                &done,
                "Forgotten. Its files and its plays stay.\n",
            )
        }
    }
}

async fn command_on(
    client: &Client,
    named: &str,
) -> Result<SyncDeviceCommandParams, ritornel_client::Error> {
    Ok(SyncDeviceCommandParams {
        idempotency_key: ritornel_client::idempotency_key()?,
        device_id: find(client, named).await?,
    })
}

async fn page(
    client: &Client,
    args: &PageArgs,
) -> Result<SyncDevicePageParams, ritornel_client::Error> {
    Ok(SyncDevicePageParams {
        device_id: find(client, &args.device).await?,
        offset: args.offset.unwrap_or(0),
        limit: args.limit.unwrap_or(PAGE),
    })
}

fn print_done(
    args: &ServerArgs,
    out: &mut dyn Write,
    done: &SyncDeviceDone,
    text: &str,
) -> Result<(), Error> {
    server::print(args, out, done, serde_json::to_string_pretty, |_| {
        text.to_owned()
    })
}

fn print_changed(
    args: &ServerArgs,
    out: &mut dyn Write,
    changed: &SyncDeviceChanged,
) -> Result<(), Error> {
    server::print(
        args,
        out,
        changed,
        serde_json::to_string_pretty,
        |changed| line(&changed.device),
    )
}

fn actions(args: &ActionsArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let group_by: Option<SyncDeviceGroupBy> = args
        .group_by
        .as_deref()
        .map(|by| word(by, "--group-by is album, artist, track or source"))
        .transpose()?;
    if args.parent.is_some() && group_by.is_none() {
        return Err(Error::Usage(
            "--parent needs the --group-by its group is of",
        ));
    }
    let kind: Option<SyncDeviceActionKind> = args
        .kind
        .as_deref()
        .map(|kind| word(kind, "--kind is add, replace, remove, conflict or blocked"))
        .transpose()?;
    let state: Option<SyncDeviceActionState> = args
        .state
        .as_deref()
        .map(|state| word(state, "--state is no state of an action"))
        .transpose()?;
    let found = server::ask(&args.server, env, async |client| {
        let device_id = find(client, &args.device).await?;
        let detail = client
            .call::<DevicesGet>(&SyncDeviceParams { device_id })
            .await?;
        let (plan_revision, run_id) = if args.run {
            let run = detail
                .run
                .ok_or_else(|| not_found("the device was never synced"))?;
            (None, Some(run.run_id))
        } else {
            let plan = detail
                .plan
                .ok_or_else(|| not_found("what a sync would do is not known yet"))?;
            (Some(plan.plan_revision), None)
        };
        client
            .call::<DevicesActions>(&SyncDeviceActionsParams {
                device_id,
                plan_revision,
                run_id,
                kind,
                state,
                exclude_done: false,
                source_id: None,
                group_by,
                parent_id: args.parent.clone(),
                offset: args.offset.unwrap_or(0),
                limit: args.limit.unwrap_or(PAGE),
            })
            .await
    })?;
    server::print(
        &args.server,
        out,
        &found,
        serde_json::to_string_pretty,
        render_actions,
    )
}

fn purpose(text: &str) -> Result<SyncDevicePurpose, Error> {
    word(
        text,
        "a purpose is car-stereo, phone, other-player or plain-copy",
    )
}

fn add_folder(args: &AddFolderArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    // The server is given the folder's real path, however it was named.
    let folder = std::fs::canonicalize(&args.folder).map_err(Error::DeviceFolder)?;
    let (Some(path), true) = (folder.to_str(), folder.is_dir()) else {
        return Err(Error::Usage(
            "add-folder needs a folder whose path is UTF-8",
        ));
    };
    let name = match &args.name {
        Some(name) => name.clone(),
        None => folder
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Folder")
            .to_owned(),
    };
    let purpose = args.purpose.as_deref().map(purpose).transpose()?;
    let changed = server::ask(&args.server, env, async |client| {
        client
            .call::<DevicesAddFolder>(&AddSyncFolderParams {
                idempotency_key: ritornel_client::idempotency_key()?,
                path: path.to_owned(),
                name,
                purpose,
            })
            .await
    })?;
    print_changed(&args.server, out, &changed)
}

/// What `devices set` asks for, but for the device and the command's ID.
fn changes(args: &SetArgs) -> Result<SetSyncDeviceParams, Error> {
    let on = |switch: Option<Switch>| switch.map(|switch| switch == Switch::On);
    let number = "a number of bytes, or the word that clears it, is needed";
    let mut set = SetSyncDeviceParams {
        idempotency_key: Id::from_bytes([0; 16]),
        device_id: Id::from_bytes([0; 16]),
        name: args.name.clone(),
        icon_key: args
            .icon
            .as_ref()
            .map(|icon| Some(icon.clone()).filter(|icon| icon != "default")),
        ignored: on(args.ignored),
        sources: None,
        format: None,
        folder_purpose: args.purpose.as_deref().map(purpose).transpose()?,
        cover_px: args
            .cover
            .as_deref()
            .map(|px| cleared(px, "none", "--cover is pixels or none"))
            .transpose()?,
        id3v1: on(args.id3v1),
        reserve_bytes: args
            .reserve
            .as_deref()
            .map(|bytes| cleared(bytes, "default", number))
            .transpose()?,
        limit_bytes: args
            .limit
            .as_deref()
            .map(|bytes| cleared(bytes, "none", number))
            .transpose()?,
        when_full: args
            .when_full
            .as_deref()
            .map(|when| word::<SyncDeviceWhenFull>(when, "--when-full is ask or fill"))
            .transpose()?,
        on_connect: args
            .on_connect
            .as_deref()
            .map(|on| word::<SyncDeviceOnConnect>(on, "--on-connect is nothing, ask or sync"))
            .transpose()?,
        on_library_change: args
            .on_library_change
            .as_deref()
            .map(|on| {
                word::<SyncDeviceOnLibraryChange>(on, "--on-library-change is nothing or sync")
            })
            .transpose()?,
        read_plays: on(args.read_plays),
        scrobble_plays: on(args.scrobble_plays),
        log_clock: args
            .log_clock
            .as_deref()
            .map(|clock| word::<SyncDeviceLogClock>(clock, "--log-clock is local or utc"))
            .transpose()?,
        remind_after_days: args
            .remind
            .as_deref()
            .map(|days| cleared(days, "never", "--remind is days or never"))
            .transpose()?,
    };
    if let Some(format) = &args.format {
        set.format = Some(format_named(format).ok_or(Error::Usage(
            "a format is flac, flac-cd, mp3-v0, mp3-v2, mp3-<kbps> or opus-<kbps>",
        ))?);
    }
    if let Some(path) = &args.sources {
        set.sources = Some(read_sources(path)?);
    }
    Ok(set)
}

fn set(args: &SetArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let mut params = changes(args)?;
    let changed = server::ask(&args.server, env, async |client| {
        params.idempotency_key = ritornel_client::idempotency_key()?;
        params.device_id = find(client, &args.device).await?;
        client.call::<DevicesSet>(&params).await
    })?;
    print_changed(&args.server, out, &changed)
}

/// Every conflict of a plan, with what the device's file is told by: a choice
/// is on the file as it is shown.
async fn conflicts(
    client: &Client,
    device_id: Id,
    plan: u64,
) -> Result<Vec<(Id, String)>, ritornel_client::Error> {
    let mut all = Vec::new();
    loop {
        let found = client
            .call::<DevicesActions>(&SyncDeviceActionsParams {
                device_id,
                plan_revision: Some(plan),
                run_id: None,
                kind: Some(SyncDeviceActionKind::Conflict),
                state: None,
                exclude_done: false,
                source_id: None,
                group_by: None,
                parent_id: None,
                offset: all.len() as u64,
                limit: 500,
            })
            .await?;
        let before = all.len();
        all.extend(found.rows.into_iter().filter_map(|row| match row {
            SyncDeviceRow::Track(row) => Some((row.action_id, row.conflict?.signature)),
            SyncDeviceRow::Group(_) => None,
        }));
        if all.len() == before || all.len() as u64 >= found.total {
            return Ok(all);
        }
    }
}

fn resolve(args: &ResolveArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let choice: SyncDeviceChoice = word(
        &args.choice,
        "a choice is keep-library, keep-device or skip",
    )?;
    if args.all != args.conflicts.is_empty() {
        return Err(Error::Usage("name conflicts by their IDs, or give --all"));
    }
    let changed = server::ask(&args.server, env, async |client| {
        let device_id = find(client, &args.device).await?;
        let plan = client
            .call::<DevicesGet>(&SyncDeviceParams { device_id })
            .await?
            .plan
            .ok_or_else(|| not_found("what a sync would do is not known yet"))?;
        let choices = if args.all {
            Vec::new()
        } else {
            let found = conflicts(client, device_id, plan.plan_revision).await?;
            args.conflicts
                .iter()
                .map(|asked| {
                    let signature = found
                        .iter()
                        .find(|(id, _)| id == asked)
                        .map(|(_, signature)| signature.clone())
                        .ok_or_else(|| not_found("there is no such conflict"))?;
                    Ok(SyncDeviceResolution {
                        action_id: *asked,
                        signature,
                        choice,
                    })
                })
                .collect::<Result<_, ritornel_client::Error>>()?
        };
        client
            .call::<DevicesResolve>(&ResolveSyncDeviceParams {
                idempotency_key: ritornel_client::idempotency_key()?,
                device_id,
                plan_revision: plan.plan_revision,
                choices,
                all: args.all.then_some(choice),
            })
            .await
    })?;
    print_changed(&args.server, out, &changed)
}

/// One line of a run, as a person reads it.
fn progress(detail: &SyncDeviceDetail) -> String {
    let Some(run) = &detail.run else {
        return String::new();
    };
    let step = run
        .steps
        .iter()
        .find(|step| step.state == ritornel_client::contract::SyncDeviceStepState::Running)
        .map_or_else(|| said(&detail.device.activity), |step| said(&step.step));
    let rate = run
        .rate_bytes_per_sec
        .map(|rate| format!(", {}/s", size(rate)))
        .unwrap_or_default();
    format!(
        "{step}: {} of {} tracks, {} of {}{rate}\n",
        run.actions_done,
        run.actions_total,
        size(run.bytes_done),
        size(run.bytes_total),
    )
}

fn sync(args: &SyncArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let quiet = args.server.json;
    let (started, done) = server::ask_for(
        &args.server,
        env,
        args.no_wait.then_some(server::ANSWER_WAIT),
        async |client| {
            let device_id = find(client, &args.device).await?;
            let get = async || {
                client
                    .call::<DevicesGet>(&SyncDeviceParams { device_id })
                    .await
            };
            let plan_revision = match args.plan {
                Some(plan) => plan,
                None => {
                    get()
                        .await?
                        .plan
                        .ok_or_else(|| not_found("what a sync would do is not known yet"))?
                        .plan_revision
                }
            };
            let started = client
                .call::<DevicesSync>(&SyncDeviceSyncParams {
                    idempotency_key: ritornel_client::idempotency_key()?,
                    device_id,
                    plan_revision,
                    adopt: args.adopt,
                    accept_cut: args.accept_cut,
                    skip_retags: args.skip_retags,
                })
                .await?;
            if args.no_wait {
                return Ok((started, None));
            }
            let mut last = String::new();
            loop {
                let detail = get().await?;
                let of_run = detail
                    .run
                    .as_ref()
                    .is_some_and(|run| run.run_id == started.run_id);
                let line = progress(&detail);
                if of_run && !quiet && line != last {
                    // Nothing useful can be done if the terminal is gone.
                    let _ = out.write_all(line.as_bytes()).and_then(|()| out.flush());
                    last = line;
                }
                let job = client.job(started.job.job_id).await?.job;
                if job.state.ended() {
                    return Ok((started, Some((get().await?, job))));
                }
                tokio::time::sleep(LOOK_EVERY).await;
            }
        },
    )?;
    let Some((detail, job)) = done else {
        return server::print(
            &args.server,
            out,
            &started,
            serde_json::to_string_pretty,
            |started| format!("A sync has begun. Its job is {}.\n", started.job.job_id),
        );
    };
    server::print(
        &args.server,
        out,
        &detail,
        serde_json::to_string_pretty,
        render,
    )?;
    if job.state != JobState::Succeeded {
        return Err(Error::Job(job.state.as_str()));
    }
    match detail.run.and_then(|run| run.outcome) {
        Some(SyncDeviceOutcome::FailedInPart) => Err(Error::SyncInPart),
        _ => Ok(()),
    }
}

/// Where a device is.
fn connected(connection: &SyncDeviceConnection) -> String {
    match (
        connection.attached,
        &connection.problem,
        connection.ejected_at_ms,
        connection.since_ms,
    ) {
        (true, ..) => "attached".to_owned(),
        (false, Some(problem), _, _) => said(&problem.reason),
        (false, None, Some(ejected), _) => format!("ejected at {}", crate::lastfm::utc(ejected)),
        (false, None, None, Some(since)) => format!("away since {}", crate::lastfm::utc(since)),
        (false, None, None, None) => "away".to_owned(),
    }
}

/// A device, on one line.
fn line(device: &SyncDevice) -> String {
    let mut parts = vec![connected(&device.connection)];
    match device.setup {
        SyncDeviceSetup::New => parts.push("not set up".to_owned()),
        SyncDeviceSetup::Ignored => parts.push("ignored".to_owned()),
        SyncDeviceSetup::Ready => {}
    }
    if device.activity != SyncDeviceActivity::Idle {
        parts.push(said(&device.activity));
    }
    if let Some(bytes) = device.to_copy_bytes.filter(|bytes| *bytes > 0) {
        parts.push(format!("{} to copy", size(bytes)));
    }
    if device.attention.level != SyncDeviceAttentionLevel::None {
        parts.extend(
            device
                .attention
                .reasons
                .iter()
                .map(|reason| reason.reason.replace('_', " ")),
        );
    }
    format!(
        "{}  {:<7}{}  {}\n",
        device.device_id,
        match device.kind {
            SyncDeviceKind::Player => "player",
            SyncDeviceKind::Folder => "folder",
        },
        safe_text(&device.name),
        parts.join(", ")
    )
}

fn render_list(list: &SyncDevicesList) -> String {
    if list.devices.is_empty() {
        return "There are no devices.\n".to_owned();
    }
    list.devices.iter().map(line).collect()
}

fn render(detail: &SyncDeviceDetail) -> String {
    let device = &detail.device;
    let mut lines = vec![
        ("Device", device.device_id.to_string()),
        ("Name", safe_text(&device.name)),
        ("Where", connected(&device.connection)),
        ("Set up", said(&device.setup)),
        ("Now", said(&device.activity)),
    ];
    if let Some(model) = &detail.facts.model {
        lines.push(("Model", safe_text(model)));
    }
    if let Some(firmware) = &detail.facts.firmware {
        lines.push(("Firmware", safe_text(firmware)));
    }
    if let Some(path) = &detail.facts.path {
        lines.push(("Folder", safe_text(path)));
    }
    lines.push((
        "Holds",
        format!(
            "{} tracks of {} albums",
            detail.facts.tracks, detail.facts.albums
        ),
    ));
    lines.push(("Format", format_name(&detail.settings.format)));
    if let Some(room) = &detail.room {
        lines.push((
            "Room",
            format!(
                "{} free of {}, {} Ritornel's, {} not",
                size(room.now.free_bytes),
                size(room.capacity_bytes),
                size(room.now.managed_bytes),
                size(room.now.unmanaged_bytes)
            ),
        ));
    }
    if let Some(plan) = &detail.plan {
        let replace = plan.counts.replace;
        let replaced = replace.tags.tracks
            + replace.cover.tracks
            + replace.audio.tracks
            + replace.format.tracks;
        lines.push(("Plan", plan.plan_revision.to_string()));
        lines.push((
            "Next sync",
            format!(
                "{} to add, {replaced} to replace, {} to remove, {} in conflict, {} blocked",
                plan.counts.add.tracks,
                plan.counts.remove.tracks,
                plan.counts.conflict.tracks,
                plan.counts.blocked.tracks,
            ),
        ));
        lines.push((
            "To copy",
            format!(
                "{}{}, about {}",
                size(plan.figures.to_copy_bytes),
                if plan.figures.exact {
                    ""
                } else {
                    " (an estimate)"
                },
                took(plan.figures.estimated_ms)
            ),
        ));
        if plan.wanted.tracks > 0 {
            lines.push((
                "Wanted",
                format!(
                    "{} tracks ({} albums), {}",
                    plan.wanted.tracks,
                    plan.wanted.albums,
                    size(plan.wanted.bytes)
                ),
            ));
        }
        if !plan.fits {
            lines.push((
                "Does not fit",
                format!("{} tracks, {}", plan.cut.tracks, size(plan.cut.bytes)),
            ));
        }
    }
    if !device.attention.reasons.is_empty() {
        let reasons: Vec<String> = device
            .attention
            .reasons
            .iter()
            .map(|reason| reason.reason.replace('_', " "))
            .collect();
        lines.push(("Asks for", reasons.join(", ")));
    }
    if let Some(run) = &detail.run {
        let how = match run.outcome {
            Some(outcome) => said(&outcome),
            None if run.state == SyncDeviceRunState::Stopping => "stopping".to_owned(),
            None => "under way".to_owned(),
        };
        let failed = if run.actions_failed > 0 {
            format!(", {} failed", run.actions_failed)
        } else {
            String::new()
        };
        lines.push((
            "Last sync",
            format!(
                "{how}, {} of {} tracks{failed}, {}",
                run.actions_done,
                run.actions_total,
                size(run.bytes_done)
            ),
        ));
    }
    if let Some(plays) = &detail.plays {
        lines.push(("Plays read", plays.count.to_string()));
    }
    if let Some(clock) = detail.settings.log_clock {
        lines.push(("Play log clock", said(&clock)));
    }
    facts(&lines)
}

/// How long something takes, as a person reads it.
fn took(ms: u64) -> String {
    let seconds = ms.div_ceil(1000);
    match seconds {
        0..=59 => format!("{seconds} s"),
        60..=3599 => format!("{} min", seconds.div_ceil(60)),
        _ => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}

fn render_formats(formats: &SyncDeviceFormats) -> String {
    if formats.formats.is_empty() {
        return "The hub can make no format the device plays.\n".to_owned();
    }
    formats
        .formats
        .iter()
        .map(|offer| {
            let over = offer
                .over_bytes
                .map(|over| format!(", {} too much", size(over)))
                .unwrap_or_default();
            format!(
                "{:<10}{}{over}, about {}\n",
                format_name(&offer.format),
                size(offer.estimated_bytes),
                took(offer.estimated_ms)
            )
        })
        .collect()
}

fn shown(text: Option<&str>) -> String {
    text.map_or_else(|| "?".to_owned(), safe_text)
}

fn render_actions(actions: &SyncDeviceActions) -> String {
    if actions.rows.is_empty() {
        return "Nothing.\n".to_owned();
    }
    let mut text: String = actions
        .rows
        .iter()
        .map(|row| match row {
            SyncDeviceRow::Group(group) => {
                // A source's has the name of neither.
                let named = match (&group.artist, &group.title) {
                    (None, None) => String::new(),
                    (artist, title) => format!(
                        "{} - {}, ",
                        shown(artist.as_deref()),
                        shown(title.as_deref())
                    ),
                };
                format!(
                    "{}  {named}{} tracks, {}, {}\n",
                    group.group_id,
                    group.tracks,
                    size(group.bytes),
                    said(&group.state)
                )
            }
            SyncDeviceRow::Track(row) => {
                let error = row
                    .error
                    .as_ref()
                    .map(|error| format!(", {}", error.code.replace('_', " ")))
                    .unwrap_or_default();
                format!(
                    "{}  {:<9}{} - {}, {}, {}, {}{error}\n",
                    row.action_id,
                    said(&row.kind),
                    shown(row.artist.as_deref()),
                    shown(row.title.as_deref()),
                    said(&row.reason),
                    size(row.bytes),
                    said(&row.state)
                )
            }
        })
        .collect();
    let end = actions.offset + actions.rows.len() as u64;
    if end < actions.total {
        text.push_str(&format!("{end} of {}\n", actions.total));
    }
    text
}

fn render_plays(plays: &SyncDevicePlays) -> String {
    if plays.plays.is_empty() {
        return "No plays.\n".to_owned();
    }
    plays
        .plays
        .iter()
        .map(|play| {
            let what = match (&play.title, &play.path) {
                (Some(title), _) => {
                    format!("{} - {}", shown(play.artist.as_deref()), safe_text(title))
                }
                (None, path) => shown(path.as_deref()),
            };
            let when = play
                .at_ms
                .map_or_else(|| "undated".to_owned(), crate::lastfm::utc);
            let delivery = match &play.delivery {
                SyncDeviceDelivery::NotSent { why } => format!("not sent: {}", said(why)),
                other => serde_json::to_value(other)
                    .ok()
                    .and_then(|value| Some(value.get("state")?.as_str()?.to_owned()))
                    .unwrap_or_default(),
            };
            format!("{when}  {what}  {delivery}\n")
        })
        .collect()
}

fn render_unmanaged(files: &SyncDeviceUnmanaged) -> String {
    if files.files.is_empty() {
        return "Every file in its music folder is Ritornel's.\n".to_owned();
    }
    let mut text: String = files
        .files
        .iter()
        .map(|file| format!("{:>10}  {}\n", size(file.bytes), safe_text(&file.path)))
        .collect();
    let end = files.offset + files.files.len() as u64;
    if end < files.total {
        text.push_str(&format!("{end} of {}\n", files.total));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_format_is_named_as_it_is_printed() {
        for name in ["flac", "flac-cd", "mp3-v0", "mp3-v2", "mp3-320", "opus-160"] {
            let format = format_named(name).unwrap();
            assert_eq!(format_name(&format), name);
        }
        for bad in ["", "wma-192", "mp3", "mp3-fast", "opus-"] {
            assert_eq!(format_named(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_setting_left_out_is_kept_and_a_word_clears_one() {
        let none = changes(&SetArgs::default()).unwrap();
        assert_eq!((none.cover_px, none.reserve_bytes), (None, None));
        let args = SetArgs {
            cover: Some("none".to_owned()),
            reserve: Some("default".to_owned()),
            limit: Some("1000".to_owned()),
            remind: Some("never".to_owned()),
            icon: Some("default".to_owned()),
            on_connect: Some("sync".to_owned()),
            read_plays: Some(Switch::Off),
            log_clock: Some("utc".to_owned()),
            ..SetArgs::default()
        };
        let set = changes(&args).unwrap();
        assert_eq!(set.cover_px, Some(None));
        assert_eq!(set.reserve_bytes, Some(None));
        assert_eq!(set.limit_bytes, Some(Some(1000)));
        assert_eq!(set.remind_after_days, Some(None));
        assert_eq!(set.icon_key, Some(None));
        assert_eq!(set.on_connect, Some(SyncDeviceOnConnect::Sync));
        assert_eq!(set.read_plays, Some(false));
        assert_eq!(set.log_clock, Some(SyncDeviceLogClock::Utc));
        let wrong = SetArgs {
            when_full: Some("burst".to_owned()),
            ..SetArgs::default()
        };
        assert!(matches!(changes(&wrong), Err(Error::Usage(_))));
        let wrong_clock = SetArgs {
            log_clock: Some("tai".to_owned()),
            ..SetArgs::default()
        };
        assert!(matches!(changes(&wrong_clock), Err(Error::Usage(_))));
    }

    #[test]
    fn a_group_with_no_name_is_shown_by_what_is_in_it() {
        let group = |named: serde_json::Value| {
            let mut row = serde_json::json!({
                "row": "group", "groupId": "source:1", "title": null, "artist": null,
                "tracks": 3, "bytes": 0, "bytesDone": 0, "state": "waiting",
            });
            for (field, value) in named.as_object().unwrap() {
                row[field] = value.clone();
            }
            let row: SyncDeviceRow = serde_json::from_value(row).unwrap();
            render_actions(&SyncDeviceActions {
                rows: vec![row],
                total: 1,
                offset: 0,
            })
        };
        assert!(group(serde_json::json!({})).starts_with("source:1  3 tracks, "));
        assert!(
            group(serde_json::json!({ "title": "Tin Weather" }))
                .starts_with("source:1  ? - Tin Weather, 3 tracks, ")
        );
    }

    #[test]
    fn a_time_reads_as_seconds_minutes_or_hours() {
        for (ms, text) in [
            (0, "0 s"),
            (1, "1 s"),
            (61_000, "2 min"),
            (3_700_000, "1 h 1 min"),
        ] {
            assert_eq!(took(ms), text);
        }
    }
}
