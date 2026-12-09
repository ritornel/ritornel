//! `ritornelctl devices`: the players and folders the library is synced to.
//! See "Devices" in docs/internals/contract.md.
//!
//! A device is named by its name or its ID. A sync is the server's, not this
//! program's: it carries on if this program is stopped, and `ritornelctl
//! jobs --cancel` stops it.

use std::io::{Read, Write};
use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use ritornel_client::Client;
use ritornel_client::contract::methods::{
    DevicesActions, DevicesAddFolder, DevicesEject, DevicesForget, DevicesFormats, DevicesGet,
    DevicesList, DevicesPlays, DevicesResolve, DevicesSet, DevicesSync, DevicesUnmanaged,
};
use ritornel_client::contract::transcode::{Mp3, Vbr};
use ritornel_client::contract::{
    AddDeviceFolderParams, Device, DeviceActivity, DeviceAttentionLevel, DeviceChoice,
    DeviceCommandParams, DeviceConnection, DeviceDelivery, DeviceDetail, DeviceFormat,
    DeviceFormats, DeviceGroupBy, DeviceHiRes, DeviceId, DeviceKind, DeviceList, DeviceLogClock,
    DeviceLogging, DeviceLossyTarget, DeviceOnConnect, DeviceOnLibraryChange, DeviceOutcome,
    DevicePageParams, DeviceParams, DevicePlays, DevicePurpose, DeviceResolution, DeviceRow,
    DeviceSetup, DeviceSyncParams, DeviceUnmanaged, DeviceUpdated, DeviceWhenFull, ErrorCode, Id,
    JobState, NoParams, OpenValue, Patch, Receipt, ResolveDeviceParams, RpcError, SetDeviceParams,
    SyncActionId, SyncActionKind, SyncActionState, SyncActions, SyncActionsParams, SyncRuleSpec,
    SyncRun, SyncRunState, SyncStepName, SyncStepState, Topic,
};
use ritornel_client::local;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::cli::{Error, ServerArgs};
use crate::server::{self, facts, safe_text, size};

/// How many rows a page is where nothing says.
const PAGE: u64 = 50;

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum DevicesCommand {
    /// List portable players and synced folders.
    List(ServerArgs),
    /// Show device space, sync plan and last run.
    Get(DeviceArgs),
    /// List supported formats and estimated sizes.
    Formats(DeviceArgs),
    /// List planned or completed sync actions.
    Actions(ActionsArgs),
    /// Show plays read from the device.
    Plays(PageArgs),
    /// List files outside the sync.
    Unmanaged(PageArgs),
    /// Use a folder on the server as a device.
    AddFolder(AddFolderArgs),
    /// Change device settings or sync rules.
    Set(Box<SetArgs>),
    /// Choose how to resolve sync conflicts.
    Resolve(ResolveArgs),
    /// Sync a device and follow its progress.
    ///
    /// The server continues the sync if this program stops.
    Sync(SyncArgs),
    /// Eject a device for safe removal.
    Eject(DeviceArgs),
    /// Forget the device and keep its files and recorded plays.
    Forget(DeviceArgs),
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct DeviceArgs {
    /// The device, by its name or its ID.
    #[arg(value_name = "device")]
    pub(crate) device: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct PageArgs {
    /// Device name or ID.
    #[arg(value_name = "device")]
    pub(crate) device: String,
    /// Number of rows to skip.
    #[arg(long, value_name = "n")]
    pub(crate) offset: Option<u64>,
    /// Maximum number of rows to show.
    #[arg(long, value_name = "n")]
    pub(crate) limit: Option<u64>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ActionsArgs {
    /// Device name or ID.
    #[arg(value_name = "device")]
    pub(crate) device: String,
    /// The last run's rows, in place of the next plan's.
    #[arg(long)]
    pub(crate) run: bool,
    /// album, artist, track or rule.
    #[arg(long, value_name = "group")]
    pub(crate) group_by: Option<String>,
    /// The group whose rows are shown.
    #[arg(long, value_name = "parent")]
    pub(crate) parent: Option<String>,
    /// add, replace, retag, remove, conflict or blocked.
    #[arg(long, value_name = "kind")]
    pub(crate) kind: Option<String>,
    /// waiting, done, failed and so on.
    #[arg(long, value_name = "state")]
    pub(crate) state: Option<String>,
    /// Number of rows to skip.
    #[arg(long, value_name = "n")]
    pub(crate) offset: Option<u64>,
    /// Maximum number of rows to show.
    #[arg(long, value_name = "n")]
    pub(crate) limit: Option<u64>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct AddFolderArgs {
    /// Folder on the server to use as a device.
    #[arg(value_name = "folder")]
    pub(crate) folder: PathBuf,
    /// Display name for the device.
    #[arg(long, value_name = "name")]
    pub(crate) name: Option<String>,
    /// Device purpose: car-stereo, phone, other-player or plain-copy.
    #[arg(long, value_name = "purpose")]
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

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SetArgs {
    /// Device name or ID.
    #[arg(value_name = "device")]
    pub(crate) device: String,
    /// Display name for the device.
    #[arg(long, value_name = "name")]
    pub(crate) name: Option<String>,
    /// A key, or `default`.
    #[arg(long, value_name = "icon")]
    pub(crate) icon: Option<String>,
    /// Ignore this device when it connects.
    #[arg(long, value_enum, value_name = "on-or-off")]
    pub(crate) ignored: Option<Switch>,
    /// A JSON file of the whole list of rules, or `-` for standard input.
    #[arg(long, value_name = "file")]
    pub(crate) rules: Option<PathBuf>,
    /// A format's name, as `devices formats` prints it.
    #[arg(long, value_name = "format")]
    pub(crate) format: Option<String>,
    /// Device purpose: car-stereo, phone, other-player or plain-copy.
    #[arg(long, value_name = "purpose")]
    pub(crate) purpose: Option<String>,
    /// Pixels, or `none`.
    #[arg(long, value_name = "pixels")]
    pub(crate) cover: Option<String>,
    /// Write ID3v1 tags when copying MP3 files.
    #[arg(long, value_enum, value_name = "on-or-off")]
    pub(crate) id3v1: Option<Switch>,
    /// Bytes, or `default`.
    #[arg(long, value_name = "bytes")]
    pub(crate) reserve: Option<String>,
    /// Bytes, or `none`.
    #[arg(long, value_name = "bytes")]
    pub(crate) limit: Option<String>,
    /// ask or fill.
    #[arg(long, value_name = "action")]
    pub(crate) when_full: Option<String>,
    /// nothing, ask or sync.
    #[arg(long, value_name = "action")]
    pub(crate) on_connect: Option<String>,
    /// nothing or sync.
    #[arg(long, value_name = "action")]
    pub(crate) on_library_change: Option<String>,
    /// Read listening history from the device.
    #[arg(long, value_enum, value_name = "on-or-off")]
    pub(crate) read_plays: Option<Switch>,
    /// Send eligible device plays to Last.fm.
    #[arg(long, value_enum, value_name = "on-or-off")]
    pub(crate) scrobble_plays: Option<Switch>,
    /// local or utc.
    #[arg(long, value_name = "clock")]
    pub(crate) log_clock: Option<String>,
    /// Days, or `never`.
    #[arg(long, value_name = "remind")]
    pub(crate) remind: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ResolveArgs {
    /// Device name or ID.
    #[arg(value_name = "device")]
    pub(crate) device: String,
    /// keep-library, keep-device or skip.
    #[arg(value_name = "choice")]
    pub(crate) choice: String,
    /// The conflicts, by their IDs. With none, every one needs `--all`.
    #[arg(value_name = "conflict")]
    pub(crate) conflicts: Vec<SyncActionId>,
    /// Apply the choice to every conflict.
    #[arg(long)]
    pub(crate) all: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SyncArgs {
    /// Device name or ID.
    #[arg(value_name = "device")]
    pub(crate) device: String,
    /// The plan that was read, where another is not to be carried out.
    #[arg(long, value_name = "revision")]
    pub(crate) plan: Option<u64>,
    /// Start a new sync epoch, including the first sync.
    #[arg(long)]
    pub(crate) begin_again: bool,
    /// Accept a plan that leaves out tracks to fit the device.
    #[arg(long)]
    pub(crate) accept_cut: bool,
    /// Leave tag-only and artwork-only changes for a later sync.
    #[arg(long)]
    pub(crate) skip_retags: bool,
    /// Return as soon as the sync starts.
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
        Ok(serde_json::Value::String(word)) => safe_text(&word.replace('_', " ")),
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
fn format_named(name: &str) -> Option<DeviceFormat> {
    match name {
        "flac" => {
            return Some(DeviceFormat::Lossless {
                hi_res: DeviceHiRes::AsIs,
            });
        }
        "flac-cd" => {
            return Some(DeviceFormat::Lossless {
                hi_res: DeviceHiRes::Cd,
            });
        }
        _ => {}
    }
    let (codec, rate) = name.split_once('-')?;
    let target = match (codec, rate) {
        ("mp3", "v0") => DeviceLossyTarget::Mp3 { mode: Mp3::V0 },
        ("mp3", "v2") => DeviceLossyTarget::Mp3 { mode: Mp3::V2 },
        ("mp3", kbps) => DeviceLossyTarget::Mp3 {
            mode: Mp3::Cbr {
                bitrate_kbps: kbps.parse().ok()?,
            },
        },
        ("opus", kbps) => DeviceLossyTarget::Opus {
            bitrate_kbps: kbps.parse().ok()?,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        _ => return None,
    };
    Some(DeviceFormat::Encode { target })
}

/// The name a format is printed with.
fn format_name(format: &DeviceFormat) -> String {
    match format {
        DeviceFormat::Lossless {
            hi_res: DeviceHiRes::AsIs,
        } => "flac".to_owned(),
        DeviceFormat::Lossless {
            hi_res: DeviceHiRes::Cd,
        } => "flac-cd".to_owned(),
        DeviceFormat::Encode { target } => match target {
            DeviceLossyTarget::Mp3 { mode: Mp3::V0 } => "mp3-v0".to_owned(),
            DeviceLossyTarget::Mp3 { mode: Mp3::V2 } => "mp3-v2".to_owned(),
            DeviceLossyTarget::Mp3 {
                mode: Mp3::Cbr { bitrate_kbps },
            } => format!("mp3-{bitrate_kbps}"),
            DeviceLossyTarget::Opus { bitrate_kbps, .. } => format!("opus-{bitrate_kbps}"),
        },
    }
}

/// A format as the server says it, which a newer server may name in a way
/// this version cannot read.
fn open_format_name(format: &OpenValue<DeviceFormat>) -> String {
    let unknown = || "not known to this version".to_owned();
    format.known().map_or_else(unknown, format_name)
}

/// The rules a file holds: the list as `devices get --json` prints it, or
/// as the contract takes it.
fn read_rules(path: &std::path::Path) -> Result<Vec<SyncRuleSpec>, Error> {
    let mut text = String::new();
    if path == std::path::Path::new("-") {
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(Error::RulesFile)?;
    } else {
        text = std::fs::read_to_string(path).map_err(Error::RulesFile)?;
    }
    serde_json::from_str(&text)
        .map_err(|_| Error::Usage("the rules are not a list the server takes"))
}

/// What is asked of the server where a device is named.
fn not_found(message: &str) -> ritornel_client::Error {
    ritornel_client::Error::Call(Box::new(RpcError::new(ErrorCode::NotFound, message)))
}

/// Resolves a device argument: a device ID is passed straight through to the server;
/// otherwise the name is resolved against `devices.list` using ASCII
/// case-insensitive matching with an exact-case tie-break.
async fn find(client: &Client, named: &str) -> Result<Id, ritornel_client::Error> {
    if let Ok(id) = named.parse::<DeviceId>() {
        return Ok(id.into());
    }
    let list = client.call::<DevicesList>(&NoParams {}).await?;
    match server::match_name(&list.devices, named, |device| &device.name) {
        server::NameMatch::One(only) => Ok(only.device_id.into()),
        server::NameMatch::Ambiguous => {
            Err(not_found("more than one device has that name: use its ID"))
        }
        server::NameMatch::NotFound => Err(not_found("no device has that name")),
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
            server::print(&args, out, &list, render_list)
        }
        DevicesCommand::Get(args) => {
            let detail = server::ask(&args.server, env, async |client| {
                let device_id = find(client, &args.device).await?;
                client
                    .call::<DevicesGet>(&DeviceParams {
                        device_id: device_id.into(),
                    })
                    .await
            })?;
            server::print(&args.server, out, &detail, render)
        }
        DevicesCommand::Formats(args) => {
            let formats = server::ask(&args.server, env, async |client| {
                let device_id = find(client, &args.device).await?;
                client
                    .call::<DevicesFormats>(&DeviceParams {
                        device_id: device_id.into(),
                    })
                    .await
            })?;
            server::print(&args.server, out, &formats, render_formats)
        }
        DevicesCommand::Actions(args) => actions(&args, env, out),
        DevicesCommand::Plays(args) => {
            let plays = server::ask(&args.server, env, async |client| {
                let page = page(client, &args).await?;
                client.call::<DevicesPlays>(&page).await
            })?;
            server::print(&args.server, out, &plays, render_plays)
        }
        DevicesCommand::Unmanaged(args) => {
            let files = server::ask(&args.server, env, async |client| {
                let page = page(client, &args).await?;
                client.call::<DevicesUnmanaged>(&page).await
            })?;
            server::print(&args.server, out, &files, render_unmanaged)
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
) -> Result<DeviceCommandParams, ritornel_client::Error> {
    Ok(DeviceCommandParams {
        command_id: (ritornel_client::idempotency_key()?).into(),
        device_id: (find(client, named).await?).into(),
    })
}

async fn page(
    client: &Client,
    args: &PageArgs,
) -> Result<DevicePageParams, ritornel_client::Error> {
    Ok(DevicePageParams {
        device_id: (find(client, &args.device).await?).into(),
        offset: args.offset.unwrap_or(0),
        limit: args.limit.unwrap_or(PAGE),
    })
}

fn print_done(
    args: &ServerArgs,
    out: &mut dyn Write,
    done: &Receipt,
    text: &str,
) -> Result<(), Error> {
    server::print(args, out, done, |_| text.to_owned())
}

fn print_changed(
    args: &ServerArgs,
    out: &mut dyn Write,
    changed: &DeviceUpdated,
) -> Result<(), Error> {
    server::print(args, out, changed, |changed| line(&changed.device))
}

fn actions(args: &ActionsArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let group_by: Option<DeviceGroupBy> = args
        .group_by
        .as_deref()
        .map(|by| word(by, "--group-by is album, artist, track or rule"))
        .transpose()?;
    if args.parent.is_some() && group_by.is_none() {
        return Err(Error::Usage(
            "--parent needs the --group-by its group is of",
        ));
    }
    let kind: Option<SyncActionKind> = args
        .kind
        .as_deref()
        .map(|kind| {
            word(
                kind,
                "--kind is add, replace, retag, remove, conflict or blocked",
            )
        })
        .transpose()?;
    let state: Option<SyncActionState> = args
        .state
        .as_deref()
        .map(|state| word(state, "--state is no state of an action"))
        .transpose()?;
    let found = server::ask(&args.server, env, async |client| {
        let device_id = find(client, &args.device).await?;
        let detail = client
            .call::<DevicesGet>(&DeviceParams {
                device_id: device_id.into(),
            })
            .await?;
        let (plan_revision, run_id) = if args.run {
            let run = detail
                .run
                .ok_or_else(|| not_found("the device was never synced"))?;
            (None, Some(run.sync_run_id))
        } else {
            let plan = detail
                .plan
                .ok_or_else(|| not_found("what a sync would do is not known yet"))?;
            (Some(plan.plan_revision), None)
        };
        client
            .call::<DevicesActions>(&SyncActionsParams {
                device_id: device_id.into(),
                plan_revision,
                sync_run_id: run_id,
                kind,
                state,
                exclude_done: false,
                sync_rule_id: None,
                group_by,
                parent_key: args.parent.clone(),
                offset: args.offset.unwrap_or(0),
                limit: args.limit.unwrap_or(PAGE),
            })
            .await
    })?;
    server::print(&args.server, out, &found, render_actions)
}

fn purpose(text: &str) -> Result<DevicePurpose, Error> {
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
            .call::<DevicesAddFolder>(&AddDeviceFolderParams {
                command_id: (ritornel_client::idempotency_key()?).into(),
                path: path.to_owned(),
                name,
                purpose,
            })
            .await
    })?;
    print_changed(&args.server, out, &changed)
}

/// What `devices set` asks for, but for the device and the command's ID.
fn changes(args: &SetArgs) -> Result<SetDeviceParams, Error> {
    let on = |switch: Option<Switch>| switch.map(|switch| switch == Switch::On);
    let number = "a number of bytes, or the word that clears it, is needed";
    let mut set = SetDeviceParams {
        command_id: (Id::from_bytes([0; 16])).into(),
        device_id: (Id::from_bytes([0; 16])).into(),
        name: args.name.clone(),
        icon_key: Patch::from(
            args.icon
                .as_ref()
                .map(|icon| (icon != "default").then(|| icon.clone())),
        ),
        ignored: on(args.ignored),
        rules: None,
        expected_rules_revision: None,
        format: None,
        folder_purpose: args.purpose.as_deref().map(purpose).transpose()?,
        cover_px: Patch::from(
            args.cover
                .as_deref()
                .map(|px| cleared(px, "none", "--cover is pixels or none"))
                .transpose()?,
        ),
        id3v1: on(args.id3v1),
        reserve_bytes: Patch::from(
            args.reserve
                .as_deref()
                .map(|bytes| cleared(bytes, "default", number))
                .transpose()?,
        ),
        limit_bytes: Patch::from(
            args.limit
                .as_deref()
                .map(|bytes| cleared(bytes, "none", number))
                .transpose()?,
        ),
        when_full: args
            .when_full
            .as_deref()
            .map(|when| word::<DeviceWhenFull>(when, "--when-full is ask or fill"))
            .transpose()?,
        on_connect: args
            .on_connect
            .as_deref()
            .map(|on| word::<DeviceOnConnect>(on, "--on-connect is nothing, ask or sync"))
            .transpose()?,
        on_library_change: args
            .on_library_change
            .as_deref()
            .map(|on| word::<DeviceOnLibraryChange>(on, "--on-library-change is nothing or sync"))
            .transpose()?,
        read_plays: on(args.read_plays),
        scrobble_plays: on(args.scrobble_plays),
        log_clock: args
            .log_clock
            .as_deref()
            .map(|clock| word::<DeviceLogClock>(clock, "--log-clock is local or utc"))
            .transpose()?,
        remind_after_days: Patch::from(
            args.remind
                .as_deref()
                .map(|days| cleared(days, "never", "--remind is days or never"))
                .transpose()?,
        ),
    };
    if let Some(format) = &args.format {
        set.format = Some(format_named(format).ok_or(Error::Usage(
            "a format is flac, flac-cd, mp3-v0, mp3-v2, mp3-<kbps> or opus-<kbps>",
        ))?);
    }
    if let Some(path) = &args.rules {
        set.rules = Some(read_rules(path)?);
    }
    Ok(set)
}

fn set(args: &SetArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let mut params = changes(args)?;
    let changed = server::ask(&args.server, env, async |client| {
        params.command_id = (ritornel_client::idempotency_key()?).into();
        params.device_id = (find(client, &args.device).await?).into();
        if params.rules.is_some() {
            let current = client
                .call::<DevicesGet>(&DeviceParams {
                    device_id: params.device_id,
                })
                .await?;
            // The list replaces every rule, so it is not sent over one this
            // version cannot show.
            if current.rule_specs().is_none() {
                return Ok(None);
            }
            params.expected_rules_revision = Some(current.rules_revision);
        }
        client.call::<DevicesSet>(&params).await.map(Some)
    })?;
    let changed = changed.ok_or(Error::UnreadableRule)?;
    print_changed(&args.server, out, &changed)
}

/// Every conflict of a plan, with what the device's file is told by: a choice
/// is on the file as it is shown.
async fn conflicts(
    client: &Client,
    device_id: Id,
    plan: u64,
) -> Result<Vec<(SyncActionId, String)>, ritornel_client::Error> {
    let mut all = Vec::new();
    loop {
        let found = client
            .call::<DevicesActions>(&SyncActionsParams {
                device_id: device_id.into(),
                plan_revision: Some(plan),
                sync_run_id: None,
                kind: Some(SyncActionKind::Conflict),
                state: None,
                exclude_done: false,
                sync_rule_id: None,
                group_by: None,
                parent_key: None,
                offset: all.len() as u64,
                limit: 500,
            })
            .await?;
        let before = all.len();
        all.extend(found.rows.into_iter().filter_map(|row| match row {
            DeviceRow::Track(row) => Some((row.sync_action_id, row.conflict?.signature)),
            DeviceRow::Group(_) => None,
        }));
        if all.len() == before || all.len() as u64 >= found.total {
            return Ok(all);
        }
    }
}

fn resolve(args: &ResolveArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let choice: DeviceChoice = word(
        &args.choice,
        "a choice is keep-library, keep-device or skip",
    )?;
    if args.all != args.conflicts.is_empty() {
        return Err(Error::Usage("name conflicts by their IDs, or give --all"));
    }
    let changed = server::ask(&args.server, env, async |client| {
        let device_id = find(client, &args.device).await?;
        let plan = client
            .call::<DevicesGet>(&DeviceParams {
                device_id: device_id.into(),
            })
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
                    Ok(DeviceResolution {
                        sync_action_id: *asked,
                        signature,
                        choice,
                    })
                })
                .collect::<Result<_, ritornel_client::Error>>()?
        };
        client
            .call::<DevicesResolve>(&ResolveDeviceParams {
                command_id: (ritornel_client::idempotency_key()?).into(),
                device_id: device_id.into(),
                plan_revision: plan.plan_revision,
                choices,
                all: args.all.then_some(choice),
            })
            .await
    })?;
    print_changed(&args.server, out, &changed)
}

/// One line of a run, as a person reads it.
fn progress(run: &SyncRun) -> String {
    let active = run
        .steps
        .iter()
        .find(|step| step.state == SyncStepState::Running)
        .map(|step| &step.step);
    let step = active.map_or_else(|| said(&run.state), said);
    if run.actions_total == 0
        && matches!(
            active,
            Some(SyncStepName::Read | SyncStepName::Plan | SyncStepName::BeginAgain)
        )
    {
        return format!("{step}...\n");
    }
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

/// Draw only new progress from the device and run this command started.
fn sync_progress(
    device: Id,
    run_id: Id,
    out: &mut dyn Write,
) -> impl FnMut(Id, u64, Option<&SyncRun>) {
    let mut last_revision = None;
    let mut draw = crate::jobs::progress(out, false, progress);
    move |id, revision, run| {
        if id != device || last_revision.is_some_and(|seen| seen >= revision) {
            return;
        }
        last_revision = Some(revision);
        if let Some(run) = run.filter(|run| run.sync_run_id == run_id.into()) {
            draw(run);
        }
    }
}

fn sync(args: &SyncArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let quiet = args.server.json;
    let (started, done) = server::ask_for(
        &args.server,
        env,
        args.no_wait.then_some(server::ANSWER_WAIT),
        async |client| {
            let device_id = find(client, &args.device).await?;
            let plan_revision = match args.plan {
                Some(plan) => plan,
                None => {
                    client
                        .call::<DevicesGet>(&DeviceParams {
                            device_id: device_id.into(),
                        })
                        .await?
                        .plan
                        .ok_or_else(|| not_found("what a sync would do is not known yet"))?
                        .plan_revision
                }
            };
            let started = client
                .call::<DevicesSync>(&DeviceSyncParams {
                    command_id: (ritornel_client::idempotency_key()?).into(),
                    device_id: device_id.into(),
                    plan_revision,
                    begin_again: args.begin_again,
                    accept_cut: args.accept_cut,
                    skip_retags: args.skip_retags,
                })
                .await?;
            if args.no_wait {
                return Ok((started, None));
            }
            let mut show = sync_progress(device_id, started.sync_run_id.into(), out);
            if !quiet {
                client.subscribe(&[Topic::Devices]).await?;
                let snapshot = client
                    .call::<DevicesGet>(&DeviceParams {
                        device_id: device_id.into(),
                    })
                    .await?;
                show(
                    device_id,
                    snapshot.device.device_revision,
                    snapshot.run.as_ref(),
                );
            }
            let job = crate::jobs::wait(
                client,
                started.job.job_id.into(),
                |_| {},
                |event| {
                    show(
                        event.device_id.into(),
                        event.device_revision,
                        event.run.as_ref(),
                    );
                },
            )
            .await?;
            let detail = client
                .call::<DevicesGet>(&DeviceParams {
                    device_id: device_id.into(),
                })
                .await?;
            // Tie the partial-failure exit code strictly to `started.sync_run_id`,
            // even if another sync began before our final `devices.get`.
            let outcome = match detail
                .run
                .as_ref()
                .filter(|r| r.sync_run_id == started.sync_run_id)
            {
                Some(run) => run.outcome,
                None if job.state == JobState::Succeeded => {
                    let failed = client
                        .call::<DevicesActions>(&SyncActionsParams {
                            device_id: device_id.into(),
                            plan_revision: None,
                            sync_run_id: Some(started.sync_run_id),
                            kind: None,
                            state: Some(SyncActionState::Failed),
                            exclude_done: false,
                            sync_rule_id: None,
                            group_by: None,
                            parent_key: None,
                            offset: 0,
                            limit: 1,
                        })
                        .await
                        .ok()
                        .map(|page| page.total)
                        .unwrap_or(0);
                    Some(if failed > 0 {
                        DeviceOutcome::FailedInPart
                    } else {
                        DeviceOutcome::Complete
                    })
                }
                None => None,
            };
            Ok((started, Some((detail, job, outcome))))
        },
    )?;
    let Some((detail, job, outcome)) = done else {
        return server::print(&args.server, out, &started, |started| {
            format!("A sync has begun. Its job is {}.\n", started.job.job_id)
        });
    };
    server::print(&args.server, out, &detail, render)?;
    if job.state != JobState::Succeeded {
        return Err(Error::Job(job.state.as_str()));
    }
    match outcome {
        Some(DeviceOutcome::FailedInPart) => Err(Error::SyncInPart),
        _ => Ok(()),
    }
}

/// Where a device is.
fn connected(connection: &DeviceConnection) -> String {
    match (
        connection.attached,
        &connection.problem,
        connection.ejected_at_ms,
        connection.since_at_ms,
    ) {
        (true, ..) => "attached".to_owned(),
        (false, Some(problem), _, _) => said(&problem.reason),
        (false, None, Some(ejected), _) => format!("ejected at {}", crate::lastfm::utc(ejected)),
        (false, None, None, Some(since)) => format!("away since {}", crate::lastfm::utc(since)),
        (false, None, None, None) => "away".to_owned(),
    }
}

/// A device, on one line.
fn line(device: &Device) -> String {
    let mut parts = vec![connected(&device.connection)];
    match device.setup {
        DeviceSetup::New => parts.push("not set up".to_owned()),
        DeviceSetup::Ignored => parts.push("ignored".to_owned()),
        DeviceSetup::Ready => {}
    }
    if device.activity != DeviceActivity::Idle {
        parts.push(said(&device.activity));
    }
    if let Some(bytes) = device.to_copy_bytes.filter(|bytes| *bytes > 0) {
        parts.push(format!("{} to copy", size(bytes)));
    } else if let Some(counts) = device.counts {
        let mut pending = Vec::new();
        if counts.remove.tracks > 0 {
            pending.push(format!("{} to remove", counts.remove.tracks));
        }
        if counts.conflict.tracks > 0 {
            pending.push(format!("{} in conflict", counts.conflict.tracks));
        }
        if counts.blocked.tracks > 0 {
            pending.push(format!("{} blocked", counts.blocked.tracks));
        }
        if !pending.is_empty() {
            parts.extend(pending);
        }
    }
    if let Some(retag) = device
        .counts
        .as_ref()
        .map(|counts| counts.retag.tracks)
        .filter(|tracks| *tracks > 0)
    {
        let noun = if retag == 1 { "track" } else { "tracks" };
        parts.push(format!("{retag} {noun} to retag"));
    }
    if device.attention.level != DeviceAttentionLevel::None {
        parts.extend(
            device
                .attention
                .reasons
                .iter()
                .filter(|reason| reason.level != DeviceAttentionLevel::None)
                .map(|reason| said(&reason.reason)),
        );
    }
    format!(
        "{}  {:<9}{}  {}\n",
        device.device_id,
        match device.kind {
            DeviceKind::Portable => "portable",
            DeviceKind::Folder => "folder",
        },
        safe_text(&device.name),
        parts.join(", ")
    )
}

fn render_list(list: &DeviceList) -> String {
    if list.devices.is_empty() {
        return "There are no devices.\n".to_owned();
    }
    list.devices.iter().map(line).collect()
}

fn render(detail: &DeviceDetail) -> String {
    let device = &detail.device;
    let mut lines = vec![
        ("Device", device.device_id.to_string()),
        ("Name", safe_text(&device.name)),
        ("Status", connected(&device.connection)),
        ("Setup", said(&device.setup)),
        ("Activity", said(&device.activity)),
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
    lines.push(("Format", open_format_name(&detail.settings.format)));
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
        let retags = if plan.counts.retag.tracks > 0 {
            format!("{} to retag, ", plan.counts.retag.tracks)
        } else {
            String::new()
        };
        lines.push(("Plan", plan.plan_revision.to_string()));
        lines.push((
            "Next sync",
            format!(
                "{} to add, {replaced} to replace, {retags}{} to remove, {} in conflict, {} blocked",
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
            .map(|reason| said(&reason.reason))
            .collect();
        lines.push(("Attention", reasons.join(", ")));
    }
    if let Some(probe) = &detail.probe {
        let mut notes: Vec<String> = probe.notes.iter().map(said).collect();
        if probe.logging == DeviceLogging::Off {
            notes.insert(0, "play logging off".to_owned());
        }
        if !notes.is_empty() {
            lines.push(("Notes", notes.join(", ")));
        }
    }
    if let Some(run) = &detail.run {
        let how = match run.outcome {
            Some(outcome) => said(&outcome),
            None if run.state == SyncRunState::Stopping => "stopping".to_owned(),
            None => "under way".to_owned(),
        };
        let error = run
            .error
            .as_ref()
            .map(
                |err| match err.detail.as_deref().filter(|d| !d.is_empty()) {
                    Some(detail) => format!(" ({}: {})", said(&err.code), safe_text(detail)),
                    None => format!(" ({})", said(&err.code)),
                },
            )
            .unwrap_or_default();
        let failed = if run.actions_failed > 0 {
            format!(", {} failed", run.actions_failed)
        } else {
            String::new()
        };
        lines.push((
            "Last sync",
            if run.outcome == Some(DeviceOutcome::NotStarted) {
                format!("{how}{error}")
            } else {
                format!(
                    "{how}{error}, {} of {} tracks{failed}, {}",
                    run.actions_done,
                    run.actions_total,
                    size(run.bytes_done)
                )
            },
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

fn render_formats(formats: &DeviceFormats) -> String {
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
                "{:<8}  {}{over}, about {}\n",
                open_format_name(&offer.format),
                size(offer.estimated_bytes),
                took(offer.estimated_ms)
            )
        })
        .collect()
}

fn shown(text: Option<&str>) -> String {
    text.map_or_else(|| "?".to_owned(), safe_text)
}

fn render_actions(actions: &SyncActions) -> String {
    if actions.rows.is_empty() {
        return "Nothing.\n".to_owned();
    }
    let mut text: String = actions
        .rows
        .iter()
        .map(|row| match row {
            DeviceRow::Group(group) => {
                // A rule's has the name of neither; an artist group carries
                // the artist in both fields.
                let named = match (&group.artist, &group.title) {
                    (None, None) => String::new(),
                    (Some(artist), Some(title)) if artist == title => {
                        format!("{}, ", safe_text(title))
                    }
                    (artist, title) => format!(
                        "{} - {}, ",
                        shown(artist.as_deref()),
                        shown(title.as_deref())
                    ),
                };
                format!(
                    "{}  {named}{} tracks, {}, {}\n",
                    group.group_key,
                    group.tracks,
                    size(group.bytes),
                    said(&group.state)
                )
            }
            DeviceRow::Track(row) => {
                let error = row
                    .error
                    .as_ref()
                    .map(|error| format!(", {}", said(&error.code)))
                    .unwrap_or_default();
                format!(
                    "{}  {:<9}{} - {}, {}, {}, {}{error}\n",
                    row.sync_action_id,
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

fn render_plays(plays: &DevicePlays) -> String {
    if plays.plays.is_empty() {
        return "No plays.\n".to_owned();
    }
    let mut text: String = plays
        .plays
        .iter()
        .map(|play| {
            let what = match (&play.title, &play.path) {
                (Some(title), _) => {
                    format!("{} - {}", shown(play.artist.as_deref()), safe_text(title))
                }
                (None, path) => shown(path.as_deref()),
            };
            let when = match (play.at_ms, play.not_before_at_ms, play.not_after_at_ms) {
                (Some(at), ..) => crate::lastfm::utc(at),
                (None, Some(after), Some(before)) => {
                    format!(
                        "{}..{}",
                        crate::lastfm::utc(after),
                        crate::lastfm::utc(before)
                    )
                }
                (None, None, Some(before)) => format!("before {}", crate::lastfm::utc(before)),
                (None, Some(after), None) => format!("after {}", crate::lastfm::utc(after)),
                (None, None, None) => "undated".to_owned(),
            };
            let delivery = match &play.delivery {
                DeviceDelivery::NotSent { why } => format!("not sent: {}", said(why)),
                other => serde_json::to_value(other)
                    .ok()
                    .and_then(|value| Some(value.get("state")?.as_str()?.to_owned()))
                    .unwrap_or_default(),
            };
            format!("{when}  {what}  {delivery}\n")
        })
        .collect();
    let end = plays.offset + plays.plays.len() as u64;
    if end < plays.total {
        text.push_str(&format!("{end} of {}\n", plays.total));
    }
    text
}

fn render_unmanaged(files: &DeviceUnmanaged) -> String {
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
    use ritornel_client::contract::{DeviceId, DeviceNotSent, JobId, SyncRunId};

    #[test]
    fn word_a_newer_server_sends_is_escaped_when_said() {
        let why = DeviceNotSent::parse("too_big\u{1b}[2J");
        assert_eq!(said(&why), "too big\\u{1b}[2J");
        // `--json` passes it on as it came.
        assert_eq!(serde_json::to_value(&why).unwrap(), "too_big\u{1b}[2J");
    }

    #[tokio::test]
    async fn sync_redraws_the_current_runs_step_from_device_events() {
        use crate::jobs::tests::{Frame, completion, job, scripted_wait};
        use serde_json::json;

        let device = Id::from_bytes([1; 16]);
        let run = Id::from_bytes([2; 16]);
        let other = Id::from_bytes([3; 16]);
        let step = |device, run, revision, step| {
            Frame::Event(json!({
                "topic": "devices", "deviceId": DeviceId::from(device), "deviceRevision": revision,
                "changed": ["state"],
                "run": {"syncRunId": SyncRunId::from(run), "jobId": JobId::from(job().job_id),
                        "state": "running", "steps": [{"step": step, "state":"running"}],
                        "actionsDone":0, "actionsTotal":0, "actionsFailed":0, "bytesDone":0, "bytesTotal":0, "working":[]}
            }))
        };
        let mut out = Vec::new();
        let frames = vec![
            Frame::Snapshot(JobState::Running),
            step(device, run, 4, "read"),
            step(other, run, 5, "plan"),
            step(device, other, 5, "plan"),
            step(device, run, 6, "begin_again"),
            step(device, run, 4, "read"),
            step(device, run, 7, "plan"),
            completion(),
        ];
        let (result, _) = {
            let mut draw = sync_progress(device, run, &mut out);
            scripted_wait(frames, |event| {
                draw(
                    event.device_id.into(),
                    event.device_revision,
                    event.run.as_ref(),
                )
            })
            .await
        };
        assert_eq!(result.unwrap().state, JobState::Succeeded);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "read...\nbegin again...\nplan...\n"
        );
    }

    #[test]
    fn newer_format_shown_as_unknown_and_passed_on_whole() {
        let offers = serde_json::json!({ "formats": [
            { "format": { "type": "lossless", "hiRes": "as_is" },
              "estimatedBytes": 1000, "fits": true, "estimatedMs": 10 },
            { "format": { "type": "encode", "target": { "type": "aac", "bitrateKbps": 256 } },
              "estimatedBytes": 500, "fits": true, "estimatedMs": 20 },
        ] });
        let formats: DeviceFormats = serde_json::from_value(offers.clone()).unwrap();
        let shown = render_formats(&formats);
        assert!(shown.starts_with("flac      1000 bytes, "), "{shown}");
        assert!(
            shown.contains("\nnot known to this version  500 bytes, "),
            "{shown}"
        );
        // `--json` passes it on as it came.
        assert_eq!(serde_json::to_value(&formats).unwrap(), offers);
    }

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
        assert_eq!(
            (none.cover_px, none.reserve_bytes),
            (Patch::Omit, Patch::Omit)
        );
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
        assert_eq!(set.cover_px, Patch::Clear);
        assert_eq!(set.reserve_bytes, Patch::Clear);
        assert_eq!(set.limit_bytes, Patch::Set(1000));
        assert_eq!(set.remind_after_days, Patch::Clear);
        assert_eq!(set.icon_key, Patch::Clear);
        assert_eq!(set.on_connect, Some(DeviceOnConnect::Sync));
        assert_eq!(set.read_plays, Some(false));
        assert_eq!(set.log_clock, Some(DeviceLogClock::Utc));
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
    fn a_group_with_no_name_is_shown_by_what_is_in_it_and_artist_is_not_doubled() {
        let group = |named: serde_json::Value| {
            let mut row = serde_json::json!({
                "type": "group", "groupKey": "rule:1", "title": null, "artist": null,
                "tracks": 3, "bytes": 0, "bytesDone": 0, "state": "waiting",
            });
            for (field, value) in named.as_object().unwrap() {
                row[field] = value.clone();
            }
            let row: DeviceRow = serde_json::from_value(row).unwrap();
            render_actions(&SyncActions {
                rows: vec![row],
                total: 1,
                offset: 0,
            })
        };
        assert!(group(serde_json::json!({})).starts_with("rule:1  3 tracks, "));
        assert!(
            group(serde_json::json!({ "title": "Tin Weather" }))
                .starts_with("rule:1  ? - Tin Weather, 3 tracks, ")
        );
        assert!(
            group(serde_json::json!({
                "groupKey": "artist:abc",
                "title": "Moss Arcade",
                "artist": "Moss Arcade"
            }))
            .starts_with("artist:abc  Moss Arcade, 3 tracks, ")
        );
    }

    #[test]
    fn render_plays_prints_pagination_footer_when_truncated() {
        let out = render_plays(&DevicePlays {
            total: 3,
            offset: 0,
            plays: vec![ritornel_client::contract::DevicePlay {
                track_id: None,
                title: Some("First Light".to_owned()),
                artist: Some("Moss Arcade".to_owned()),
                image_id: None,
                path: None,
                at_ms: Some(1_700_000_000_000),
                not_before_at_ms: None,
                not_after_at_ms: None,
                delivery: DeviceDelivery::Accepted,
            }],
        });
        assert!(out.ends_with("\n1 of 3\n"), "{out}");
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
