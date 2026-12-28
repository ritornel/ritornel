//! Clap parses the command line and renders help. Parse failures go through
//! [`usage`] so arguments containing paths or credentials stay private.

use std::ffi::OsString;
use std::fmt;
use std::io::Write;
use std::path::PathBuf;

use clap::error::{ContextKind, ErrorKind};
use clap::{Args, Parser, Subcommand, ValueEnum};
use ritornel_client::contract::SkipDirection;
use ritornel_client::contract::local::Env;

use crate::{
    artists, backup, corrections, export, history, identity, inspect, jobs, lastfm, library, link,
    logs, playback, players, scan, settings, spotify, status,
};

/// The exit code of a command that failed for a reason with no code of its
/// own.
pub(crate) const EXIT_FAILED: u8 = 1;

/// The exit code when the command line was wrong.
pub(crate) const EXIT_USAGE: u8 = 2;

/// The exit code reserved for one case: no server is running on the data
/// directory. It is not 3, which `ritornel-server` uses for the opposite
/// case, a data directory that a server has.
pub(crate) const EXIT_NO_SERVER: u8 = 4;

/// Why a command did not do what it was asked.
///
/// `Display` is one line that is safe to print.
#[derive(Debug)]
pub(crate) enum Error {
    /// The command line was wrong. The text is fixed, so it repeats nothing
    /// it was given.
    Usage(&'static str),
    /// The server could not be found or reached, or it answered with an
    /// error.
    Client(ritornel_client::Error),
    /// The server took too long to answer.
    TimedOut,
    /// The async runtime could not be started.
    Runtime(std::io::Error),
    /// The answer could not be written to standard output.
    Output(std::io::Error),
    /// The folder to scan could not be found.
    Folder(std::io::Error),
    /// The folder of artist pictures could not be read.
    ImageFolder(std::io::Error),
    /// Spotify's history could not be read.
    Archive(spotify::ArchiveError),
    /// What `play` was given is no folder there is.
    PlayFolder(std::io::Error),
    /// The job that was waited for did not succeed. The text is its state.
    Job(&'static str),
    /// So many tracks of a batch have nothing to send.
    Transcodes(usize),
    /// The folder to sync to could not be found.
    DeviceFolder(std::io::Error),
    /// The file a device's rules are in could not be read.
    RulesFile(std::io::Error),
    /// The device holds a rule this version cannot read, so its rules are
    /// not replaced.
    UnreadableRule,
    /// A sync ended with some of it not done.
    SyncInPart,
    /// A sync ended, but its outcome could not be determined.
    SyncOutcomeUnknown,
    /// Why a disc or workspace could not be selected or checked.
    Disc(String),
    /// A rip is held, since not every track is certain.
    RipHeld,
    /// The disc was not ripped.
    NotRipped,
    /// There was nothing to do it to.
    Nothing(&'static str),
    /// The target player could not be used.
    Target(&'static str),
    /// The file a link is in could not be read.
    LinkFile(std::io::Error),
    /// The file a provider's credential is in could not be read.
    CredentialFile(std::io::Error),
    /// The server was asked to stop and had not when the wait ended.
    StillStopping,
}

impl Error {
    /// The exit code a process ends with after this error.
    pub(crate) fn exit_code(&self) -> u8 {
        match self {
            Self::Usage(_) => EXIT_USAGE,
            Self::Client(ritornel_client::Error::NotRunning { .. }) => EXIT_NO_SERVER,
            _ => EXIT_FAILED,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) => f.write_str(message),
            Self::Client(
                error @ ritornel_client::Error::NotRunning {
                    data_dir,
                    why: ritornel_client::NotRunning::Starting,
                },
            ) => {
                if let Some(status) = ritornel_client::local::preparing(data_dir) {
                    write!(
                        f,
                        "no server is running on {} ({})",
                        data_dir.display(),
                        preparing_summary(&status)
                    )
                } else {
                    write!(f, "{error}")
                }
            }
            Self::Client(error) => write!(f, "{error}"),
            Self::TimedOut => f.write_str("the server did not answer in time"),
            Self::Runtime(error) => write!(f, "cannot start: {error}"),
            Self::Output(error) => write!(f, "cannot write to standard output: {error}"),
            Self::Folder(error) => write!(f, "cannot scan that folder: {error}"),
            Self::ImageFolder(error) => {
                write!(f, "cannot read the artist picture folder: {error}")
            }
            Self::Archive(error) => write!(f, "{error}"),
            Self::PlayFolder(error) => write!(f, "cannot play that folder: {error}"),
            Self::Job(state) => write!(f, "the job {state}"),
            Self::Transcodes(1) => f.write_str("1 track was blocked or failed"),
            Self::Transcodes(count) => write!(f, "{count} tracks were blocked or failed"),
            Self::DeviceFolder(error) => write!(f, "cannot sync to that folder: {error}"),
            Self::RulesFile(error) => write!(f, "cannot read the rules: {error}"),
            Self::UnreadableRule => f.write_str(concat!(
                "the device holds a rule this version cannot read; ",
                "set its rules with a newer version",
            )),
            Self::Disc(message) => f.write_str(message),
            Self::RipHeld => f.write_str("some tracks are uncertain and the rip is held"),
            Self::NotRipped => f.write_str("the rip was not added to the library"),
            Self::SyncInPart => f.write_str("some of it was not done"),
            Self::SyncOutcomeUnknown => {
                f.write_str("the sync ended, but its outcome could not be determined")
            }
            Self::Nothing(what) => f.write_str(what),
            Self::Target(why) => write!(f, "target player: {why}"),
            Self::LinkFile(error) => write!(f, "cannot read the link: {error}"),
            Self::CredentialFile(error) => write!(f, "cannot read the credential: {error}"),
            Self::StillStopping => f.write_str("the server was asked to stop and has not yet"),
        }
    }
}

impl From<ritornel_client::Error> for Error {
    fn from(error: ritornel_client::Error) -> Self {
        Self::Client(error)
    }
}

fn preparing_summary(status: &ritornel_client::contract::local::PreparingStatus) -> String {
    use ritornel_client::contract::local::{Preparing, PreparingPhase};
    let (what, unit) = match &status.phase {
        PreparingPhase::Backup => ("backing up the library", None),
        PreparingPhase::Migration => ("updating the library", None),
        PreparingPhase::Catalog => ("rebuilding the catalog", Some("tracks")),
        PreparingPhase::History => ("updating listening history", Some("plays")),
        PreparingPhase::Gain => ("reading volume levels", Some("tracks")),
        PreparingPhase::Unrecognized(_) => match status.step {
            Preparing::Backup => ("backing up the library", None),
            Preparing::Migration => ("updating the library", None),
            Preparing::History => ("updating listening history", None),
        },
    };
    match (status.progress(), unit) {
        (Some((done, total)), Some(unit)) => format!("{what}: {done} of {total} {unit}"),
        _ => what.to_owned(),
    }
}

/// Control a running Ritornel server.
#[derive(Debug, PartialEq, Eq, Parser)]
#[command(name = "ritornelctl", version = env!("RITORNEL_VERSION_DISPLAY"), propagate_version = true)]
#[command(
    disable_help_subcommand = true,
    after_help = "Exit codes: 0 success, 1 failure, 2 invalid arguments, 4 no running server."
)]
struct Cli {
    // Accept the prefix form in scripts, e.g. ritornelctl --on Desk play.
    /// Select the target for a playback or diagnostic command.
    #[arg(long, hide = true, value_name = "name|id")]
    on: Option<String>,
    #[command(subcommand)]
    command: Command,
}

const PLAYER_TARGET: &str = "Select the player by name or ID.";
const SERVER_TARGET: &str = "Select the server by name or ID.";
const ON_NEEDS_TARGET: &str = "--on needs a playback, queue, ops runtime, or ops logs command";

// A target belongs to this command and its children. Clap propagates the
// selected value back to Cli::on, including when it follows "ops runtime".
fn on_arg(help: &'static str) -> clap::Arg {
    clap::Arg::new("on")
        .long("on")
        .value_name("name|id")
        .help(help)
        .global(true)
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum Command {
    /// Show server health and listening activity.
    Status(StatusArgs),
    /// Diagnose a server: its runtime, its logs and matches to review.
    #[command(subcommand)]
    Ops(OpsCommand),
    /// Back up the server's databases.
    ///
    /// Start the server with --backup-dir to choose where it writes backups.
    Backup(ServerArgs),
    /// Manage cached audio encodings.
    #[command(subcommand)]
    Transcode(crate::transcode::TranscodeCommand),
    /// Export listening history, ratings and loves to a folder.
    Export(ExportArgs),
    /// Create a library or inspect its contents.
    #[command(subcommand)]
    Library(LibraryCommand),
    /// Scan a music folder into the library.
    ///
    /// The server continues the scan if this program stops.
    Scan(ScanArgs),
    /// Manage artist portraits.
    #[command(subcommand)]
    Images(ImagesCommand),
    /// List jobs, inspect a job or cancel it.
    Jobs(JobsArgs),
    /// Review and correct album matches.
    #[command(subcommand)]
    Curation(CurationCommand),
    /// Choose the portrait and the header of an artist.
    #[command(subcommand)]
    Artist(ArtistCommand),
    /// Show who made an album, and choose its cover.
    #[command(subcommand)]
    Album(AlbumCommand),
    /// Show which online album each release was found to be.
    #[command(subcommand)]
    Identification(IdentificationCommand),
    /// Show and set the online services that the hub asks.
    #[command(subcommand)]
    Providers(ProvidersCommand),
    /// Show how much of the library has a match, credits and pictures.
    Coverage(CoverageArgs),
    /// Replace the queue and play tracks, a folder or an album.
    #[command(arg = on_arg(PLAYER_TARGET))]
    Play(PlayArgs),
    /// Pause playback.
    #[command(arg = on_arg(PLAYER_TARGET))]
    Pause(ServerArgs),
    /// Resume playback.
    #[command(arg = on_arg(PLAYER_TARGET))]
    Resume(ServerArgs),
    /// Stop playback.
    #[command(arg = on_arg(PLAYER_TARGET))]
    Stop(ServerArgs),
    /// Skip to the next track.
    #[command(arg = on_arg(PLAYER_TARGET))]
    Next(ServerArgs),
    /// Restart the current track or skip back.
    #[command(arg = on_arg(PLAYER_TARGET))]
    Previous(ServerArgs),
    /// Move to a position in the current track.
    #[command(arg = on_arg(PLAYER_TARGET))]
    Seek(SeekArgs),
    /// Show or set player volume.
    #[command(arg = on_arg(PLAYER_TARGET))]
    Volume(VolumeArgs),
    /// Show the current track and playback state.
    #[command(arg = on_arg(PLAYER_TARGET))]
    Now(ServerArgs),
    /// Show the queue and its current entry.
    #[command(arg = on_arg(PLAYER_TARGET))]
    Queue(ServerArgs),
    /// Move what is playing, and its queue, to another player.
    #[command(arg = on_arg(PLAYER_TARGET))]
    Move(MoveArgs),
    /// List available players.
    Players(ServerArgs),
    /// Manage portable players and synced folders.
    #[command(subcommand)]
    Devices(crate::devices::DevicesCommand),
    /// Rip audio CDs in the hub's drives.
    #[command(subcommand)]
    Discs(crate::discs::DiscsCommand),
    /// Show recent listening or explore play history.
    History(HistoryArgs),
    /// Show a track and its listening history.
    Show(ShowArgs),
    /// Manage Last.fm history and scrobbling.
    #[command(subcommand)]
    Lastfm(LastfmCommand),
    /// Manage links between servers.
    #[command(subcommand)]
    Link(LinkCommand),
    /// Control the local server.
    #[command(subcommand)]
    Server(ServerCommand),
    /// Show or change server settings.
    Settings(SettingsArgs),
    /// Read and import Spotify listening history.
    #[command(subcommand)]
    Spotify(SpotifyCommand),
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum SpotifyCommand {
    /// Summarize an archive without contacting a server.
    ///
    /// The reader discards the IP address, user agent, account name and country. It stores and sends nothing.
    Read(SpotifyReadArgs),
    /// Stage an archive and preview its matches.
    Import(SpotifyImportArgs),
    /// Apply a staged import.
    Apply(SpotifyRunArgs),
    /// Undo an import.
    Undo(SpotifyRunArgs),
    /// List import runs.
    Runs(ServerArgs),
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SpotifyRunArgs {
    /// The run, by its ID.
    #[arg(value_name = "run")]
    pub(crate) run: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SpotifyImportArgs {
    /// The zip file Spotify sent, or the folder it was unpacked to.
    #[arg(value_name = "archive")]
    pub(crate) archive: PathBuf,
    /// Show a sample of what tiers B and C join.
    #[arg(long)]
    pub(crate) samples: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SpotifyReadArgs {
    /// The zip file Spotify sent, or the folder it was unpacked to.
    #[arg(value_name = "archive")]
    pub(crate) archive: PathBuf,
    /// Print the result as JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum OpsCommand {
    /// Show process, playback and connection diagnostics.
    #[command(arg = on_arg(SERVER_TARGET))]
    Runtime(ServerArgs),
    /// Show recent server log entries.
    #[command(arg = on_arg(SERVER_TARGET))]
    Logs(LogsArgs),
    /// List uncertain matches of files to recordings and why they need review.
    IdentityReview(ServerArgs),
}

/// Minimum log severity accepted by `ritornelctl ops logs --level`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum LogLevelArg {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct LogsArgs {
    /// Maximum entries to return (1..=500, default 100).
    #[arg(long, value_name = "n")]
    pub(crate) limit: Option<u32>,
    /// Minimum severity: error, warn, info, debug, or trace.
    #[arg(long, value_enum, value_name = "level")]
    pub(crate) level: Option<LogLevelArg>,
    /// Only return entries at or after this Unix-millisecond timestamp.
    #[arg(long, value_name = "ms")]
    pub(crate) since: Option<i64>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum ServerCommand {
    /// Show or change server settings.
    Settings(SettingsArgs),
    /// Shut down the local server cleanly.
    Stop(ServerArgs),
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum LinkCommand {
    /// Create a single-use invitation valid for ten minutes.
    ///
    /// Start the hub with `--listen private:<port>` so the joining server can reach it.
    Invite(InviteArgs),
    /// Join the hub that issued the invitation.
    Join(JoinArgs),
    /// Disconnect a satellite from its hub.
    Unlink(UnlinkArgs),
    /// Replace this satellite's link token.
    Rotate(ServerArgs),
    /// Show the hub or its linked satellites.
    Status(ServerArgs),
}

/// What `settings` takes. Its options are for showing the settings, and
/// one given before a command is refused, as for `history`.
#[derive(Debug, Default, PartialEq, Eq, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct SettingsArgs {
    #[command(subcommand)]
    pub(crate) command: Option<SettingsCommand>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum SettingsCommand {
    /// Set when linked servers keep this machine awake.
    Awake(AwakeArgs),
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct AwakeArgs {
    /// `while-active`, `always` or `never`.
    #[arg(value_name = "mode")]
    pub(crate) mode: String,
    /// For `while-active`, how many minutes after a linked server's last
    /// call.
    #[arg(value_name = "minutes")]
    pub(crate) minutes: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

/// The role granted by `ritornelctl link invite --role`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum InviteRole {
    Satellite,
    Personal,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct InviteArgs {
    /// Where the hub is reached, in order.
    #[arg(long, value_name = "route")]
    pub(crate) route: Vec<String>,
    /// Role to grant the joining satellite (default: satellite).
    #[arg(long, value_enum, value_name = "role")]
    pub(crate) role: Option<InviteRole>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct JoinArgs {
    /// Invitation from the hub. Prefer --link-file to keep its secret out of shell history.
    #[arg(
        required_unless_present = "link_file",
        conflicts_with = "link_file",
        value_name = "link"
    )]
    pub(crate) link: Option<String>,
    /// The file the link is in, or `-` for the standard input.
    #[arg(long, value_name = "path")]
    pub(crate) link_file: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct UnlinkArgs {
    /// The satellite, by its name or its ID.
    #[arg(value_name = "server")]
    pub(crate) target: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct StatusArgs {
    /// Set aside every scrobble note and warning first: the scrobbles that
    /// ended unknown, withdrawn or refused.
    #[arg(long)]
    pub(crate) dismiss: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ExportArgs {
    /// The folder the export's own folder is made in.
    #[arg(value_name = "folder")]
    pub(crate) folder: PathBuf,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ShowArgs {
    /// The track, by its ID.
    #[arg(value_name = "track")]
    pub(crate) track: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum LastfmCommand {
    /// Show the account, sync and scrobble status.
    Status(ServerArgs),
    /// Sign in by approving the printed address in a browser.
    ///
    /// Set RITORNEL_LASTFM_API_KEY and RITORNEL_LASTFM_API_SECRET for the server,
    /// or put them in lastfm.env in its data directory.
    Signin(ServerArgs),
    /// Forget the Last.fm session and keep imported history.
    Signout(ServerArgs),
    /// Import listening history and loved tracks.
    ///
    /// The server continues the sync if this program stops.
    Sync(SyncArgs),
    /// Show how imported tracks matched the library.
    Report(ReportArgs),
    /// Turn scrobble delivery on or off.
    Scrobbling(ScrobblingArgs),
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SyncArgs {
    /// Read the whole history again.
    #[arg(long)]
    pub(crate) full: bool,
    /// Start it and return at once.
    #[arg(long)]
    pub(crate) no_wait: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ReportArgs {
    /// How many doubtful tracks.
    #[arg(long, value_name = "n")]
    pub(crate) limit: Option<u32>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ScrobblingArgs {
    /// `on` or `off`.
    #[arg(value_name = "state")]
    pub(crate) state: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct PlayArgs {
    /// A folder, or track IDs.
    #[arg(value_name = "folder-or-track")]
    pub(crate) what: Vec<String>,
    /// A release, by its ID.
    #[arg(long, value_name = "album")]
    pub(crate) album: Option<String>,
    /// The track to start at, from 1.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), value_name = "n")]
    pub(crate) start: Option<u32>,
    /// Show each track as it starts, until the queue ends.
    #[arg(long)]
    pub(crate) follow: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SeekArgs {
    /// Seconds, or m:ss.
    #[arg(value_name = "position")]
    pub(crate) position: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct VolumeArgs {
    /// 0 to 100, `mute` or `unmute`. With none, the volume is shown.
    #[arg(value_name = "level")]
    pub(crate) level: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct MoveArgs {
    /// Target player, by name or ID.
    #[arg(value_name = "to")]
    pub(crate) to: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

/// What `history` takes. Its options are for the recent plays alone, and
/// one given before a command is refused: each command takes its own, and
/// one read here and then ignored would act on the wrong data directory.
#[derive(Debug, Default, PartialEq, Eq, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct HistoryArgs {
    #[command(subcommand)]
    pub(crate) command: Option<HistoryCommand>,
    /// How many plays.
    #[arg(long, value_name = "n")]
    pub(crate) limit: Option<u32>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum HistoryCommand {
    /// Show listening history for one artist.
    Artist(OfArgs),
    /// Show listening history for one album.
    Album(OfArgs),
    /// List artists you have heard.
    Artists(HeardArgs),
    /// List albums you have heard.
    Albums(HeardArgs),
    /// List songs you have heard.
    Songs(HeardArgs),
    /// Show play counts and buckets over a date span.
    Span(SpanArgs),
    /// Show chronological plays with session boundaries.
    Plays(PlaysArgs),
    /// List listening sessions, whole or around one artist, album, or song.
    Sessions(SessionsArgs),
    /// Open one listening session in full from any play inside it.
    Session(SessionArgs),
    /// List songs played immediately next or before a song in listening sessions.
    Neighbors(NeighborsArgs),
    /// Search heard artists, albums, and songs with at least one counted play.
    Search(HistorySearchArgs),
    /// Show plays on this date across the years.
    OnThisDay(DayArgs),
    /// Rebuild plays from recorded listens.
    Rebuild(RebuildArgs),
    /// List or change the time zones used to date plays.
    TimeZones(TimeZonesArgs),
}

/// What `history time-zones` takes: with no command it lists the zones, and
/// like `history` it refuses an option given before a command.
#[derive(Debug, Default, PartialEq, Eq, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct TimeZonesArgs {
    #[command(subcommand)]
    pub(crate) command: Option<ZoneCommand>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum ZoneCommand {
    /// Set the time zone for a date range.
    Add(ZoneArgs),
    /// Forget all time zone assignments.
    Clear(ServerArgs),
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ZoneArgs {
    /// The zone, by its IANA name.
    #[arg(value_name = "zone")]
    pub(crate) zone: String,
    /// The first day, as YYYY-MM-DD.
    #[arg(long, value_name = "from")]
    pub(crate) from: Option<String>,
    /// The day after the last, as YYYY-MM-DD.
    #[arg(long, value_name = "until")]
    pub(crate) until: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct OfArgs {
    /// The artist or the album, by its ID or by its name.
    #[arg(value_name = "name")]
    pub(crate) name: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct WhenArgs {
    /// First local date to include, as YYYY-MM-DD.
    #[arg(long, value_name = "date")]
    pub(crate) from: Option<String>,
    /// Last local date to include, as YYYY-MM-DD.
    #[arg(long, value_name = "date")]
    pub(crate) to: Option<String>,
    /// Local weekdays: comma-separated names (sun..sat), `weekend`, or `weekday`.
    #[arg(long, value_name = "days")]
    pub(crate) weekdays: Option<String>,
    /// Local hour range `from-to` in 0..=23 (wraps past midnight when from > to).
    #[arg(long, value_name = "from-to")]
    pub(crate) hours: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct HeardArgs {
    /// The order: plays, first, last, or days.
    #[arg(long, value_parser = ["plays", "first", "last", "days"], value_name = "by")]
    pub(crate) by: Option<String>,
    /// Lifetime filter: new or came-back (both need `--from`), only-then
    /// (needs `--from` or `--to`), or gone-quiet.
    #[arg(
        long,
        value_parser = ["new", "came-back", "only-then", "gone-quiet"],
        value_name = "filter"
    )]
    pub(crate) filter: Option<String>,
    /// Add each row's plays over time to `--json` output, by year, month, day,
    /// day-hour, or hour (day and day-hour need `--from` and `--to`).
    #[arg(
        long,
        value_parser = ["year", "month", "day", "day-hour", "hour"],
        value_name = "by"
    )]
    pub(crate) series_by: Option<String>,
    /// How many.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), value_name = "n")]
    pub(crate) limit: Option<u32>,
    /// How many to skip first.
    #[arg(long, value_name = "n")]
    pub(crate) offset: Option<u32>,
    #[command(flatten)]
    pub(crate) subject: SubjectArgs,
    #[command(flatten)]
    pub(crate) when: WhenArgs,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SubjectArgs {
    /// Scope to one artist, by ID, name, or heard key.
    #[arg(long, conflicts_with_all = ["album", "song"], value_name = "artist")]
    pub(crate) artist: Option<String>,
    /// Scope to one album, by ID, name, or `artistKey::albumKey`.
    #[arg(long, conflicts_with_all = ["artist", "song"], value_name = "album")]
    pub(crate) album: Option<String>,
    /// Scope to one song, by recording ID or `artistKey::titleKey`.
    #[arg(long, conflicts_with_all = ["artist", "album"], value_name = "song")]
    pub(crate) song: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SpanArgs {
    /// Bucket granularity: year, month (the default), day, day-hour, or hour
    /// (day and day-hour need `--from` and `--to`).
    #[arg(long, value_parser = ["year", "month", "day", "day-hour", "hour"], value_name = "by")]
    pub(crate) by: Option<String>,
    /// Include the top subjects per bucket: artists, albums, or songs (needs
    /// `--from` and `--to`, unless by year or hour).
    #[arg(long, value_parser = ["artists", "albums", "songs"], value_name = "kind")]
    pub(crate) top: Option<String>,
    /// How many top subjects per bucket (1 to 5, default 3; requires `--top`).
    #[arg(
        long,
        requires = "top",
        value_parser = clap::value_parser!(u32).range(1..=5),
        value_name = "n"
    )]
    pub(crate) top_limit: Option<u32>,
    /// Split buckets into stacked layers: artist-first-played-year (all music),
    /// albums (artist), or songs (album).
    #[arg(
        long,
        value_parser = ["artist-first-played-year", "albums", "songs"],
        value_name = "layers"
    )]
    pub(crate) layers: Option<String>,
    #[command(flatten)]
    pub(crate) subject: SubjectArgs,
    #[command(flatten)]
    pub(crate) when: WhenArgs,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct PlaysArgs {
    /// Center on one play by its PlayId (not with dates or a cursor).
    #[arg(long, value_name = "play_id")]
    pub(crate) around: Option<String>,
    #[command(flatten)]
    pub(crate) subject: SubjectArgs,
    /// Cursor from a previous page's `Older:` line (`<at_ms>:<play_id>`, or
    /// `undated:<play_id>`).
    #[arg(long, conflicts_with = "after", value_name = "cursor")]
    pub(crate) before: Option<String>,
    /// Cursor from a previous page's `Newer:` line (`<at_ms>:<play_id>`, or
    /// `undated:<play_id>`).
    #[arg(long, conflicts_with = "before", value_name = "cursor")]
    pub(crate) after: Option<String>,
    /// How many plays (1 to 500, default 50).
    #[arg(long, value_name = "n")]
    pub(crate) limit: Option<u32>,
    #[command(flatten)]
    pub(crate) when: WhenArgs,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SessionsArgs {
    /// Center on the session containing this PlayId (not with dates or a
    /// cursor).
    #[arg(long, value_name = "play_id")]
    pub(crate) around: Option<String>,
    #[command(flatten)]
    pub(crate) subject: SubjectArgs,
    /// Cursor from a previous page's `Older:` line (`<at_ms>:<play_id>`, or
    /// `undated:<play_id>`).
    #[arg(long, conflicts_with = "after", value_name = "cursor")]
    pub(crate) before: Option<String>,
    /// Cursor from a previous page's `Newer:` line (`<at_ms>:<play_id>`, or
    /// `undated:<play_id>`).
    #[arg(long, conflicts_with = "before", value_name = "cursor")]
    pub(crate) after: Option<String>,
    /// How many sessions (1 to 50, default 20).
    #[arg(long, value_name = "n")]
    pub(crate) limit: Option<u32>,
    #[command(flatten)]
    pub(crate) when: WhenArgs,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SessionArgs {
    /// Any PlayId belonging to the listening session to open (omit when using
    /// `--before` or `--after`).
    #[arg(value_name = "play_id", conflicts_with_all = ["before", "after", "until"])]
    pub(crate) play_id: Option<String>,
    #[command(flatten)]
    pub(crate) subject: SubjectArgs,
    /// Exclusive upper anchor PlayId (any play in the session or a previous
    /// page's `Older:` PlayId).
    #[arg(long, conflicts_with = "after", value_name = "play_id")]
    pub(crate) before: Option<String>,
    /// Exclusive lower anchor PlayId (any play in the session or a previous
    /// page's `Newer:` PlayId).
    #[arg(long, conflicts_with = "before", value_name = "play_id")]
    pub(crate) after: Option<String>,
    /// Optional exclusive far-side stop PlayId when expanding a middle gap
    /// with `--before` or `--after`.
    #[arg(long, value_name = "play_id")]
    pub(crate) until: Option<String>,
    /// How many plays on this page (1 to 500, the default).
    #[arg(long, value_name = "n")]
    pub(crate) limit: Option<u32>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct NeighborsArgs {
    /// Target song, by recording ID (`recording_...`) or `artistKey::titleKey`.
    #[arg(long, value_name = "song")]
    pub(crate) song: String,
    /// Direction within the session: next or previous.
    #[arg(long, value_parser = ["next", "previous"], value_name = "dir", default_value = "next")]
    pub(crate) direction: String,
    /// The order: transitions, first, last, or days.
    #[arg(long, value_parser = ["transitions", "first", "last", "days"], value_name = "by")]
    pub(crate) by: Option<String>,
    /// How many (1 to 500, default 100).
    #[arg(long, value_name = "n")]
    pub(crate) limit: Option<u32>,
    /// How many to skip first.
    #[arg(long, value_name = "n")]
    pub(crate) offset: Option<u32>,
    #[command(flatten)]
    pub(crate) when: WhenArgs,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct HistorySearchArgs {
    /// Text to search for.
    #[arg(value_name = "query")]
    pub(crate) query: String,
    /// Maximum results per kind (1 to 20, default 5).
    #[arg(long, value_name = "n")]
    pub(crate) limit: Option<u32>,
    #[command(flatten)]
    pub(crate) when: WhenArgs,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct DayArgs {
    /// The day, as MM-DD.
    #[arg(long, value_name = "day")]
    pub(crate) day: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct RebuildArgs {
    /// Say what would change, and change nothing.
    #[arg(long)]
    pub(crate) dry_run: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum LibraryCommand {
    /// Create a library on this server.
    Create(ServerArgs),
    /// Show library contents and scan statistics.
    Stats(ServerArgs),
    /// Turn automatic scans of changed folders on or off.
    Watch(WatchArgs),
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct WatchArgs {
    /// `on` or `off`.
    #[arg(value_name = "state")]
    pub(crate) state: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum CurationCommand {
    /// List disc layouts found beside the music files.
    Discs(DiscsArgs),
    /// Look up the discs of a folder or release.
    ///
    /// This sends only disc IDs to MusicBrainz, and only when you request it.
    /// File paths stay on the server. What the hub looks up by itself is apart:
    /// see `identification lookups`.
    Lookup(LookupArgs),
    /// List proposed disc matches.
    List(ServerArgs),
    /// Show a proposal and its candidates.
    Show(ProposalArgs),
    /// Preview the effect of accepting or undoing answers.
    Preview(PreviewArgs),
    /// Accept the selected proposals.
    Confirm(ConfirmArgs),
    /// Undo answers and the answers that depend on them.
    Undo(UndoArgs),
    /// Reject a candidate for these files.
    Decline(DeclineArgs),
    /// Suppress further proposals for these files.
    StopAsking(ProposalArgs),
    /// Keep two releases, or two artists, apart.
    KeepApart(ApartArgs),
    /// Merge two artists or two releases.
    Merge(MergeArgs),
    /// Split a joined multi-disc release.
    Split(SplitArgs),
    /// List previous answers, newest first.
    Answers(AnswersArgs),
    /// Show the evidence and changes for one answer.
    Answer(AnswerArgs),
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum AlbumCommand {
    /// Show who made an album, as MusicBrainz and Discogs say it.
    ///
    /// What the server has yet to ask about this album, it asks next.
    Credits(AlbumCreditsArgs),
    /// Show and choose which cover an album has here.
    ///
    /// What is copied to a portable player stays the art of the files.
    #[command(subcommand)]
    Cover(AlbumCoverCommand),
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum AlbumCoverCommand {
    /// List the covers that were found, and which one shows.
    Offers(CoverArgs),
    /// Ask every service for the covers of an album now.
    Look(CoverArgs),
    /// Choose the cover that an album shows.
    Choose(CoverChooseArgs),
    /// Take a choice back.
    Undo(CoverUndoArgs),
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct CoverArgs {
    /// The release or its release group, by its ID.
    #[arg(value_name = "album")]
    pub(crate) album: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct CoverChooseArgs {
    /// The release or its release group, by its ID.
    #[arg(value_name = "album")]
    pub(crate) album: String,
    /// The ID that `album cover offers` lists a cover by, `none`, or `automatic` for
    /// what shows without a choice.
    #[arg(value_name = "cover")]
    pub(crate) cover: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct CoverUndoArgs {
    /// The choice, by the ID that `album cover choose` gave.
    #[arg(value_name = "choice")]
    pub(crate) decision: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum ArtistCommand {
    /// Show an artist, with the other names that files give them.
    Show(ArtistPictureArgs),
    /// Show and choose the portrait of an artist.
    #[command(subcommand)]
    Portrait(ArtistPictureCommand),
    /// Show and choose the wide picture across an artist's page.
    #[command(subcommand)]
    Header(ArtistPictureCommand),
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum ArtistPictureCommand {
    /// List the pictures that were found, and which one shows.
    Offers(ArtistPictureArgs),
    /// Ask every service for pictures of an artist now.
    ///
    /// They are asked by the artist's IDs, and never by name.
    Look(ArtistPictureArgs),
    /// Choose the picture that an artist shows.
    Choose(ArtistPictureChooseArgs),
    /// Take a choice back.
    Undo(ArtistPictureUndoArgs),
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ArtistPictureArgs {
    /// The artist, by their ID.
    #[arg(value_name = "artist")]
    pub(crate) artist: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ArtistPictureChooseArgs {
    /// The artist, by their ID.
    #[arg(value_name = "artist")]
    pub(crate) artist: String,
    /// The ID that `offers` lists a picture by, `none`, or `automatic` for what shows
    /// without a choice.
    #[arg(value_name = "picture")]
    pub(crate) picture: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ArtistPictureUndoArgs {
    /// The choice, by the ID that `choose` gave.
    #[arg(value_name = "choice")]
    pub(crate) decision: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct AlbumCreditsArgs {
    /// The release, by its ID, as `identification list` shows it, or its
    /// release group.
    #[arg(value_name = "album")]
    pub(crate) album: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum IdentificationCommand {
    /// List what was found and decided, newest releases first.
    List(IdentificationListArgs),
    /// Compare the files with saved candidates, without an online lookup.
    Compare {
        /// The release ID from `identification list`.
        #[arg(value_name = "release")]
        release: String,
        #[command(flatten)]
        server: ServerArgs,
    },
    /// Accept the album that is listed for a release.
    Accept(MatchArgs),
    /// Refuse the album that is listed for a release.
    ///
    /// The hub does not find that album for its files again.
    Refuse(MatchArgs),
    /// Assign a MusicBrainz release to a library release.
    ///
    /// The hub looks it up, and says if it does not fit the files.
    Replace(ReplaceMatchArgs),
    /// Undo an accept, a refuse or a replace.
    Undo(UndoMatchArgs),
    /// Show whether the hub looks albums up online by itself.
    ///
    /// Lookups send release IDs from your files' tags, disc IDs, the track
    /// lengths of discs, and the titles and artists of albums that those do not
    /// settle. File names and paths stay on the server. `providers set` turns
    /// them off.
    Lookups(ServerArgs),
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum ProvidersCommand {
    /// List the services, what each is asked for, and what keeps one from
    /// being asked.
    List(ServerArgs),
    /// Turn a service on or off, pause it, or give it a credential.
    ///
    /// Without a service, `--enabled` and `--pause` are for all of them.
    ///
    /// What the server's flags, its environment or a file in the data directory
    /// sets is changed there. Last.fm is set with `lastfm scrobbling`.
    Set(SetProvidersArgs),
}

/// `on` or `off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Switch {
    On,
    Off,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SetProvidersArgs {
    /// The service, by its key, as `providers list` shows it.
    #[arg(value_name = "provider")]
    pub(crate) provider: Option<String>,
    /// Whether it is asked at all.
    #[arg(long, value_enum, value_name = "on|off")]
    pub(crate) enabled: Option<Switch>,
    /// Whether to hold off for now. A service that is paused is asked nothing,
    /// for you or by the hub itself.
    #[arg(long, value_enum, value_name = "on|off")]
    pub(crate) pause: Option<Switch>,
    /// Whether iTunes is searched by artist and title.
    #[arg(long, value_enum, value_name = "on|off")]
    pub(crate) search_by_names: Option<Switch>,
    /// The file its token or key is in, or `-` for the standard input.
    #[arg(long, value_name = "path")]
    pub(crate) credential_file: Option<PathBuf>,
    /// Remove the token or key that was set by a call.
    #[arg(long, conflicts_with = "credential_file")]
    pub(crate) clear_credential: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct CoverageArgs {
    /// Only this album, by its ID.
    #[arg(long, value_name = "album", conflicts_with_all = ["artist", "release"])]
    pub(crate) album: Option<String>,
    /// Only this artist and their albums, by the artist's ID.
    #[arg(long, value_name = "artist", conflicts_with = "release")]
    pub(crate) artist: Option<String>,
    /// Only this release, by its ID.
    #[arg(long, value_name = "release")]
    pub(crate) release: Option<String>,
    /// List what is counted under this measure and `--state`:
    /// `identification`, `credits`, `covers`, `portraits` or `headers`.
    #[arg(long, value_name = "measure", requires = "state")]
    pub(crate) measure: Option<String>,
    /// The state to list, such as `failed`, as the counts show it.
    #[arg(long, value_name = "state", requires = "measure")]
    pub(crate) state: Option<String>,
    /// For credits: the state at this service.
    #[arg(long, value_name = "provider", requires = "measure")]
    pub(crate) provider: Option<String>,
    /// Where the next page starts, as the last one said.
    #[arg(long, value_name = "cursor", requires = "measure")]
    pub(crate) cursor: Option<String>,
    /// How many at most, up to 500.
    #[arg(long, value_name = "n", requires = "measure")]
    pub(crate) limit: Option<u32>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct MatchArgs {
    /// The release, by its ID, as `identification list` shows it.
    #[arg(value_name = "release")]
    pub(crate) release: String,
    /// The ID at the service that you saw listed for it. If that is not listed
    /// by now, nothing is changed.
    #[arg(value_name = "id")]
    pub(crate) id: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ReplaceMatchArgs {
    /// The release, by its ID, as `identification list` shows it.
    #[arg(value_name = "release")]
    pub(crate) release: String,
    /// MusicBrainz release ID.
    #[arg(value_name = "musicbrainz-release-id")]
    pub(crate) edition: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct UndoMatchArgs {
    /// The decision, by its ID, as `identification list` shows it.
    #[arg(value_name = "decision")]
    pub(crate) decision: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct IdentificationListArgs {
    /// Only this outcome: `attached`, `suggested`, `tie`, `nothing`, `chosen`
    /// or `pending`.
    #[arg(long, value_name = "outcome")]
    pub(crate) outcome: Option<String>,
    /// Only this release, by its ID.
    #[arg(long, value_name = "release")]
    pub(crate) release: Option<String>,
    /// The releases older than this one, as the last page's `--before`
    /// said; from the newest when left out.
    #[arg(long, value_name = "release")]
    pub(crate) before: Option<String>,
    /// How many at most, up to 500.
    #[arg(long, value_name = "n")]
    pub(crate) limit: Option<u32>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct DeclineArgs {
    /// The proposal, by its ID.
    #[arg(value_name = "proposal")]
    pub(crate) proposal: String,
    /// The candidate to say no to, by its release group ID: the likeliest
    /// when left out.
    #[arg(long, value_name = "candidate")]
    pub(crate) candidate: Option<String>,
    /// For an edition: the release to say no to.
    #[arg(long, value_name = "release")]
    pub(crate) release: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ApartArgs {
    /// Two releases, or two artists, by their IDs.
    #[arg(required = true, num_args = 2, value_name = "id")]
    pub(crate) ids: Vec<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct MergeArgs {
    /// The artist or release to merge, by its ID.
    #[arg(value_name = "from")]
    pub(crate) from: String,
    /// The one it becomes.
    #[arg(value_name = "into")]
    pub(crate) into: String,
    /// Say what would change, and change nothing.
    #[arg(long)]
    pub(crate) dry_run: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SplitArgs {
    /// The release, by its ID.
    #[arg(value_name = "release")]
    pub(crate) release: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct AnswersArgs {
    /// The answers older than this one, as the last page's `--before`
    /// said; from the newest when left out.
    #[arg(long, value_name = "answer")]
    pub(crate) before: Option<String>,
    /// How many at most.
    #[arg(long, value_name = "n")]
    pub(crate) limit: Option<u32>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct AnswerArgs {
    /// The answer, by its ID.
    #[arg(value_name = "answer")]
    pub(crate) answer: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct UndoArgs {
    /// The answers, by their IDs.
    #[arg(required = true, value_name = "answer")]
    pub(crate) answers: Vec<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ProposalArgs {
    /// The proposal, by its ID.
    #[arg(value_name = "proposal")]
    pub(crate) proposal: String,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct PreviewArgs {
    /// The proposals, by their IDs, or with `--undo` the answers.
    #[arg(required = true, value_name = "proposal")]
    pub(crate) proposals: Vec<String>,
    /// The candidate, by its release group ID, for one proposal.
    #[arg(long, value_name = "candidate")]
    pub(crate) candidate: Option<String>,
    /// For one edition: the candidate release, by its ID.
    #[arg(long, value_name = "release")]
    pub(crate) release: Option<String>,
    /// Preview undoing these answers instead.
    #[arg(long)]
    pub(crate) undo: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ConfirmArgs {
    /// The proposals, by their IDs.
    #[arg(required = true, value_name = "proposal")]
    pub(crate) proposals: Vec<String>,
    /// The candidate, by its release group ID, for one proposal.
    #[arg(long, value_name = "candidate")]
    pub(crate) candidate: Option<String>,
    /// For one edition: the candidate release, by its ID.
    #[arg(long, value_name = "release")]
    pub(crate) release: Option<String>,
    /// The fingerprint `curation show` printed, for one proposal: the
    /// answer is refused if the proposal changed since.
    #[arg(long, value_name = "fingerprint")]
    pub(crate) fingerprint: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct LookupArgs {
    /// A folder, by its path under its root.
    #[arg(value_name = "folder")]
    pub(crate) folder: Option<String>,
    /// A release, by its ID.
    #[arg(long, value_name = "album")]
    pub(crate) album: Option<String>,
    /// Ask again about discs that have a reply.
    #[arg(long)]
    pub(crate) again: bool,
    /// The root the folder is in, when more than one has it.
    #[arg(long, value_name = "root")]
    pub(crate) root: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct DiscsArgs {
    /// One folder, by its path under its root.
    #[arg(value_name = "folder")]
    pub(crate) folder: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ScanArgs {
    /// The folder to scan.
    #[arg(value_name = "folder")]
    pub(crate) folder: PathBuf,
    /// The name the folder is added under, if it is not a source yet.
    #[arg(long, value_name = "name")]
    pub(crate) name: Option<String>,
    /// Start the scan and return at once.
    #[arg(long)]
    pub(crate) no_wait: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum ImagesCommand {
    /// Import artist portraits from a folder.
    Import(PicturesArgs),
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct PicturesArgs {
    /// The picture folder.
    #[arg(value_name = "folder")]
    pub(crate) folder: PathBuf,
    /// The name the folder is added under.
    #[arg(long, value_name = "name")]
    pub(crate) name: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct JobsArgs {
    /// The job to show. With none, the jobs are listed.
    #[arg(value_name = "job")]
    pub(crate) job: Option<String>,
    /// Ask the job to stop. Work already recorded stays.
    #[arg(long)]
    pub(crate) cancel: bool,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

/// What every command takes: which server to talk to, and how to print
/// what it answers.
#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ServerArgs {
    /// Server data directory (defaults to RITORNEL_DATA_DIR).
    ///
    /// When unset, use ~/Library/Application Support/Ritornel on macOS,
    /// %LOCALAPPDATA%\Ritornel on Windows, or $XDG_DATA_HOME/ritornel
    /// elsewhere (normally ~/.local/share/ritornel).
    #[arg(long, value_name = "dir")]
    pub(crate) data_dir: Option<PathBuf>,
    /// Print the result as JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

/// What a wrong command line is answered with. The messages are fixed and
/// repeat no argument: clap's own would print back what was typed.
fn usage(error: &clap::Error) -> Error {
    Error::Usage(match error.kind() {
        ErrorKind::UnknownArgument
            if error
                .get(ContextKind::InvalidArg)
                .is_some_and(|arg| arg.to_string() == "--on") =>
        {
            ON_NEEDS_TARGET
        }
        ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand => {
            "unknown argument; try `ritornelctl --help`"
        }
        ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            "expected a command; try `ritornelctl --help`"
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation if names(error, "--data-dir") => {
            "--data-dir needs a directory"
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation if names(error, "--role") => {
            "--role must be satellite or personal"
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation if names(error, "--level") => {
            "--level must be error, warn, info, debug, or trace"
        }
        _ => "the command line is wrong; try `ritornelctl --help`",
    })
}

/// Whether the option an error is about is `option`. The context holds the
/// option as this program declares it, never what was typed.
fn names(error: &clap::Error, option: &str) -> bool {
    error
        .get(ContextKind::InvalidArg)
        .is_some_and(|arg| arg.to_string().starts_with(option))
}

/// Runs the program and returns its exit code. What was asked for goes to
/// `out`, and an error to `err`.
pub(crate) fn run(
    args: impl IntoIterator<Item = OsString>,
    env: Env<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    match try_run(args, env, out, err) {
        Ok(()) => 0,
        Err(error) => {
            // Nothing useful can be done if the terminal is gone.
            let message = crate::server::safe_text(&error.to_string());
            let _ = writeln!(err, "ritornelctl: {message}");
            error.exit_code()
        }
    }
}

/// Parses the arguments after the program name.
fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Cli, clap::Error> {
    Cli::try_parse_from(std::iter::once(OsString::from(env!("CARGO_PKG_NAME"))).chain(args))
}

fn try_run(
    args: impl IntoIterator<Item = OsString>,
    env: Env<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Error> {
    let cli = match parse(args) {
        Ok(cli) => cli,
        Err(error) if error.kind() == ErrorKind::DisplayHelp => {
            return write!(out, "{error}").map_err(Error::Output);
        }
        Err(error) if error.kind() == ErrorKind::DisplayVersion => {
            return writeln!(
                out,
                "{} {}",
                env!("CARGO_PKG_NAME"),
                env!("RITORNEL_VERSION_DISPLAY")
            )
            .map_err(Error::Output);
        }
        Err(error) => return Err(usage(&error)),
    };
    let on = cli.on.as_deref();
    match cli.command {
        Command::Play(args) => playback::play(&args, on, env, out),
        Command::Pause(args) => playback::transport("pause", &args, on, env, out),
        Command::Resume(args) => playback::transport("resume", &args, on, env, out),
        Command::Stop(args) => playback::transport("stop", &args, on, env, out),
        Command::Next(args) => playback::skip(SkipDirection::Next, &args, on, env, out),
        Command::Previous(args) => playback::skip(SkipDirection::Previous, &args, on, env, out),
        Command::Seek(args) => playback::seek(&args, on, env, out),
        Command::Volume(args) => playback::volume(&args, on, env, out),
        Command::Now(args) => playback::now(&args, on, env, out),
        Command::Queue(args) => playback::queue(&args, on, env, out),
        Command::Move(args) => playback::move_playback(&args, on, env, out),
        Command::Ops(OpsCommand::Runtime(args)) => inspect::runtime(&args, on, env, out),
        Command::Ops(OpsCommand::Logs(args)) => logs::logs(&args, on, env, out),
        _ if on.is_some() => Err(Error::Usage(ON_NEEDS_TARGET)),
        Command::Ops(OpsCommand::IdentityReview(args)) => identity::review(&args, env, out),
        Command::Players(args) => players::players(&args, env, out),
        Command::Devices(command) => crate::devices::run(command, env, out),
        Command::Discs(command) => crate::discs::run(command, env, out),
        Command::Status(args) => status::status(&args, env, out),
        Command::Server(ServerCommand::Stop(args)) => crate::server::stop(&args, env, out),
        Command::Transcode(command) => crate::transcode::run(command, env, out),
        Command::Backup(args) => backup::backup(&args, env, out),
        Command::Export(args) => export::export(&args, env, out),
        Command::Library(LibraryCommand::Create(args)) => library::create(&args, env, out),
        Command::Library(LibraryCommand::Stats(args)) => library::stats(&args, env, out),
        Command::Library(LibraryCommand::Watch(args)) => library::watch(&args, env, out),
        Command::Scan(args) => scan::scan(&args, env, out),
        Command::Images(ImagesCommand::Import(args)) => artists::pictures(&args, env, out),
        Command::Jobs(args) => jobs::jobs(&args, env, out),
        Command::Curation(command) => curation(command, env, out),
        Command::Album(command) => crate::album::album(&command, env, out),
        Command::Artist(ArtistCommand::Show(args)) => artists::show(&args, env, out),
        Command::Artist(ArtistCommand::Portrait(command)) => {
            crate::pictures::artist(crate::pictures::Picture::Portrait, &command, env, out)
        }
        Command::Artist(ArtistCommand::Header(command)) => {
            crate::pictures::artist(crate::pictures::Picture::Header, &command, env, out)
        }
        Command::Identification(command) => {
            crate::identification::identification(&command, env, out)
        }
        Command::Providers(command) => crate::providers::providers(&command, env, out),
        Command::Coverage(args) => crate::coverage::coverage(&args, env, out),
        Command::History(args) => history::history(&args, env, out),
        Command::Show(args) => lastfm::show(&args, env, out),
        Command::Lastfm(command) => lastfm::lastfm(&command, env, out, err),
        Command::Link(command) => link::link(&command, env, out),
        Command::Settings(args) | Command::Server(ServerCommand::Settings(args)) => {
            settings::settings(&args, env, out)
        }
        Command::Spotify(SpotifyCommand::Read(args)) => spotify::read_command(&args, out),
        Command::Spotify(SpotifyCommand::Import(args)) => spotify::import(&args, env, out),
        Command::Spotify(SpotifyCommand::Apply(args)) => spotify::apply(&args, env, out),
        Command::Spotify(SpotifyCommand::Undo(args)) => spotify::undo(&args, env, out),
        Command::Spotify(SpotifyCommand::Runs(args)) => spotify::runs(&args, env, out),
    }
}

fn curation(command: CurationCommand, env: Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    match command {
        CurationCommand::Discs(args) => corrections::discs(&args, env, out),
        CurationCommand::Lookup(args) => corrections::lookup(&args, env, out),
        CurationCommand::List(args) => corrections::list(&args, env, out),
        CurationCommand::Show(args) => corrections::show(&args, env, out),
        CurationCommand::Preview(args) => corrections::preview(&args, env, out),
        CurationCommand::Confirm(args) => corrections::confirm(&args, env, out),
        CurationCommand::Undo(args) => corrections::undo(&args, env, out),
        CurationCommand::Decline(args) => corrections::decline(&args, env, out),
        CurationCommand::StopAsking(args) => corrections::stop(&args, env, out),
        CurationCommand::KeepApart(args) => corrections::apart(&args, env, out),
        CurationCommand::Merge(args) => corrections::merge(&args, env, out),
        CurationCommand::Split(args) => corrections::split(&args, env, out),
        CurationCommand::Answer(args) => corrections::answer(&args, env, out),
        CurationCommand::Answers(args) => corrections::answers(&args, env, out),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &[&str]) -> Vec<OsString> {
        line.iter().map(OsString::from).collect()
    }

    /// Runs the program with an empty environment and returns its exit
    /// code, standard output and standard error.
    fn program(line: &[&str]) -> (u8, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(args(line), &|_| None, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn artist_picture_is_named_after_its_kind() {
        type Kind = fn(ArtistPictureCommand) -> ArtistCommand;
        let kinds: [(&str, Kind); 2] = [
            ("portrait", ArtistCommand::Portrait),
            ("header", ArtistCommand::Header),
        ];
        for (kind, command) in kinds {
            let of = || ArtistPictureArgs {
                artist: "a1".to_owned(),
                ..Default::default()
            };
            let choose = ArtistPictureChooseArgs {
                artist: "a1".to_owned(),
                picture: "none".to_owned(),
                server: ServerArgs {
                    data_dir: None,
                    json: true,
                },
            };
            let undo = ArtistPictureUndoArgs {
                decision: "d1".to_owned(),
                ..Default::default()
            };
            for (line, act) in [
                (&["offers", "a1"][..], ArtistPictureCommand::Offers(of())),
                (&["look", "a1"], ArtistPictureCommand::Look(of())),
                (
                    &["choose", "a1", "none", "--json"],
                    ArtistPictureCommand::Choose(choose),
                ),
                (&["undo", "d1"], ArtistPictureCommand::Undo(undo)),
            ] {
                let line = [&["artist", kind], line].concat();
                let parsed = parse(args(&line)).unwrap().command;
                assert_eq!(parsed, Command::Artist(command(act)), "{line:?}");
            }
            for short in [&["artist", kind][..], &["artist", kind, "choose", "a1"]] {
                assert!(parse(args(short)).is_err(), "{short:?}");
            }
        }
    }

    #[test]
    fn discs_accepts_each_command_with_json() {
        for line in [
            "list",
            "info --drive d",
            "info --rip r",
            "rip --drive d --edition e --mode test-and-copy --format flac --compression best \
             --gaps leave-out --tracks 1,3 --deemphasize --offline --no-cue --no-log \
             --no-replaygain --strict-edges --eject --detach",
            "rip --rip r --drive d",
            "stop --drive d",
            "stop --job job_0190d5a41c2b70008000000000000001",
            "keep --rip r --edition e --detach",
            "keep --drive d",
            "discard --rip r",
            "eject --drive d",
            "log --drive d",
            "lookup --drive d --refresh",
            "lookup --fuzzy",
            "lookup --release r --source musicbrainz --detach",
            "lookup --release r --source discogs",
            "calibrate --drive d --checks cache,accurate-stream,c2,offset --detach",
            "profile --drive d",
            "profile --drive-key k --reset",
            "profile --drive d --offset -6 --c2 force-on --defeat-cache false \
             --overread-lead-in true --overread-lead-out false --speed-limit 8 \
             --gaps single-file --mode secure",
            "profile --clear-offset --clear-c2 --clear-defeat-cache --clear-overread-lead-in \
             --clear-overread-lead-out --clear-speed-limit --clear-gaps --clear-mode",
            "verify --rip r --offline --detach",
            "verify --release release_0190d5a41c2b70008000000000000001",
            "settings",
            "settings --output-dir /music --mode burst --format wav --compression fast \
             --gaps append --replaygain true --deemphasize false --cue true --log false \
             --strict-edges false --auto-lookup true --eject true --naming-template name",
            "settings --clear-output-dir",
        ] {
            let words = format!("discs {line} --json");
            let cli = parse(words.split_whitespace().map(OsString::from))
                .unwrap_or_else(|e| panic!("{words}: {e}"));
            assert!(matches!(cli.command, Command::Discs(_)));
        }
        assert!(matches!(
            parse(args(&["server", "settings", "--json"]))
                .unwrap()
                .command,
            Command::Server(ServerCommand::Settings(SettingsArgs {
                server: ServerArgs { json: true, .. },
                ..
            }))
        ));
    }

    #[test]
    fn discs_rejects_ambiguous_actions_before_connecting() {
        for line in [
            "info --rip r --drive d",
            "keep --rip r --drive d",
            "log --rip r --drive d",
            "discard --drive d --rip r",
            "stop --drive d --job job_0190d5a41c2b70008000000000000001",
            "rip --rip r --edition e",
            "rip --rip r --mode burst",
            "rip --rip r --no-cue",
            "rip --rip r --eject",
            "rip --tracks 0,1",
            "rip --tracks 1,,2",
            "rip --mode fast",
            "lookup --refresh --fuzzy",
            "lookup --release r --source discogs --fuzzy",
            "lookup --release r --source musicbrainz --refresh",
            "lookup --source discogs",
            "lookup --release r",
            "calibrate --checks cache,unknown",
            "profile --drive d --drive-key k",
            "profile --reset --offset -6",
            "profile --reset --clear-c2",
            "profile --mode secure --clear-mode",
            "profile --c2 force-off --clear-c2",
            "profile --clear-offset --offset 0",
            "profile --clear-speed-limit --speed-limit 4",
            "profile --clear-defeat-cache --defeat-cache false",
            "profile --clear-overread-lead-in --overread-lead-in false",
            "profile --clear-overread-lead-out --overread-lead-out true",
            "profile --clear-gaps --gaps prepend",
            "verify",
            "verify --rip r --release release_0190d5a41c2b70008000000000000001",
            "settings --output-dir /music --clear-output-dir",
        ] {
            let words = format!("discs {line}");
            assert!(
                parse(words.split_whitespace().map(OsString::from)).is_err(),
                "{words}"
            );
        }
    }

    #[test]
    fn a_command_is_parsed_with_its_options_in_any_order() {
        assert_eq!(
            parse(args(&["status"])).unwrap().command,
            Command::Status(StatusArgs::default())
        );
        let given = || ServerArgs {
            data_dir: Some(PathBuf::from("/srv/ritornel")),
            json: true,
        };
        for line in [
            &["status", "--data-dir", "/srv/ritornel", "--json"][..],
            &["status", "--json", "--data-dir", "/srv/ritornel"],
            &["status", "--json", "--data-dir=/srv/ritornel"],
        ] {
            assert_eq!(
                parse(args(line)).unwrap().command,
                Command::Status(StatusArgs {
                    dismiss: false,
                    server: given()
                }),
                "{line:?}"
            );
        }
        let line = ["status", "--dismiss", "--json"];
        assert_eq!(
            parse(args(&line)).unwrap().command,
            Command::Status(StatusArgs {
                dismiss: true,
                server: ServerArgs {
                    data_dir: None,
                    json: true
                },
            })
        );
        assert_eq!(
            parse(args(&["library", "create"])).unwrap().command,
            Command::Library(LibraryCommand::Create(ServerArgs::default()))
        );
        assert_eq!(
            parse(args(&[
                "library",
                "create",
                "--json",
                "--data-dir",
                "/srv/ritornel"
            ]))
            .unwrap()
            .command,
            Command::Library(LibraryCommand::Create(given()))
        );
    }

    #[test]
    fn scan_and_jobs_take_what_they_work_on_and_their_own_options() {
        assert_eq!(
            parse(args(&[
                "scan",
                "/music",
                "--no-wait",
                "--name",
                "main",
                "--json"
            ]))
            .unwrap()
            .command,
            Command::Scan(ScanArgs {
                folder: PathBuf::from("/music"),
                name: Some("main".to_owned()),
                no_wait: true,
                server: ServerArgs {
                    data_dir: None,
                    json: true
                },
            })
        );
        assert_eq!(
            parse(args(&["images", "import", "/pictures", "--name", "faces"]))
                .unwrap()
                .command,
            Command::Images(ImagesCommand::Import(PicturesArgs {
                folder: PathBuf::from("/pictures"),
                name: Some("faces".to_owned()),
                server: ServerArgs::default(),
            }))
        );
        assert_eq!(
            parse(args(&["jobs"])).unwrap().command,
            Command::Jobs(JobsArgs::default())
        );
        assert_eq!(
            parse(args(&["jobs", "abc", "--cancel"])).unwrap().command,
            Command::Jobs(JobsArgs {
                job: Some("abc".to_owned()),
                cancel: true,
                server: ServerArgs::default(),
            })
        );
        assert_eq!(
            parse(args(&["library", "stats", "--json"]))
                .unwrap()
                .command,
            Command::Library(LibraryCommand::Stats(ServerArgs {
                data_dir: None,
                json: true
            }))
        );
        assert_eq!(
            parse(args(&["library", "watch", "off", "--json"]))
                .unwrap()
                .command,
            Command::Library(LibraryCommand::Watch(WatchArgs {
                state: "off".to_owned(),
                server: ServerArgs {
                    data_dir: None,
                    json: true
                }
            }))
        );
        // What is wrong with these is known before any server is looked
        // for.
        for (line, message) in [
            (
                &["scan"][..],
                "the command line is wrong; try `ritornelctl --help`",
            ),
            (
                &["scan", "a", "b"],
                "unknown argument; try `ritornelctl --help`",
            ),
            (&["jobs", "--cancel"], "--cancel needs a job's ID"),
            (&["jobs", "not-an-id"], "that is not a job's ID"),
            (&["library", "watch", "maybe"], "watch is `on` or `off`"),
        ] {
            let (code, out, err) = program(line);
            assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{line:?}");
            assert_eq!(err, format!("ritornelctl: {message}\n"), "{line:?}");
        }
        let (code, _, err) = program(&["scan", "/there/is/no/such/folder"]);
        assert_eq!(code, EXIT_FAILED);
        assert!(
            err.starts_with("ritornelctl: cannot scan that folder: "),
            "{err}"
        );
        let (code, _, err) = program(&["images", "import", "/there/is/no/such/folder"]);
        assert_eq!(code, EXIT_FAILED);
        assert!(
            err.starts_with("ritornelctl: cannot read the artist picture folder: "),
            "{err}"
        );
    }

    #[test]
    fn curation_confirm_takes_a_candidate_and_the_fingerprint_shown() {
        assert_eq!(
            parse(args(&[
                "curation",
                "confirm",
                "proposal",
                "--candidate",
                "group",
                "--fingerprint",
                "shown",
            ]))
            .unwrap()
            .command,
            Command::Curation(CurationCommand::Confirm(ConfirmArgs {
                proposals: vec!["proposal".to_owned()],
                candidate: Some("group".to_owned()),
                release: None,
                fingerprint: Some("shown".to_owned()),
                server: ServerArgs::default(),
            }))
        );
    }

    #[test]
    fn curation_answers_pages_and_answer_opens_one_and_preview_takes_an_undo() {
        assert_eq!(
            parse(args(&[
                "curation", "answers", "--before", "earlier", "--limit", "10",
            ]))
            .unwrap()
            .command,
            Command::Curation(CurationCommand::Answers(AnswersArgs {
                before: Some("earlier".to_owned()),
                limit: Some(10),
                server: ServerArgs::default(),
            }))
        );
        assert_eq!(
            parse(args(&["curation", "answer", "one"])).unwrap().command,
            Command::Curation(CurationCommand::Answer(AnswerArgs {
                answer: "one".to_owned(),
                server: ServerArgs::default(),
            }))
        );
        assert_eq!(
            parse(args(&["curation", "preview", "--undo", "one"]))
                .unwrap()
                .command,
            Command::Curation(CurationCommand::Preview(PreviewArgs {
                proposals: vec!["one".to_owned()],
                candidate: None,
                release: None,
                undo: true,
                server: ServerArgs::default(),
            }))
        );
    }

    #[test]
    fn curation_says_no_three_ways() {
        assert_eq!(
            parse(args(&[
                "curation",
                "decline",
                "one",
                "--candidate",
                "group"
            ]))
            .unwrap()
            .command,
            Command::Curation(CurationCommand::Decline(DeclineArgs {
                proposal: "one".to_owned(),
                candidate: Some("group".to_owned()),
                release: None,
                server: ServerArgs::default(),
            }))
        );
        assert_eq!(
            parse(args(&["curation", "stop-asking", "one"]))
                .unwrap()
                .command,
            Command::Curation(CurationCommand::StopAsking(ProposalArgs {
                proposal: "one".to_owned(),
                server: ServerArgs::default(),
            }))
        );
        assert_eq!(
            parse(args(&["curation", "keep-apart", "a", "b"]))
                .unwrap()
                .command,
            Command::Curation(CurationCommand::KeepApart(ApartArgs {
                ids: vec!["a".to_owned(), "b".to_owned()],
                server: ServerArgs::default(),
            }))
        );
        assert!(parse(args(&["curation", "keep-apart", "a"])).is_err());
        assert_eq!(
            parse(args(&["curation", "merge", "a", "b", "--dry-run"]))
                .unwrap()
                .command,
            Command::Curation(CurationCommand::Merge(MergeArgs {
                from: "a".to_owned(),
                into: "b".to_owned(),
                dry_run: true,
                server: ServerArgs::default(),
            }))
        );
        assert!(parse(args(&["curation", "merge", "a"])).is_err());
        assert!(parse(args(&["curation", "split"])).is_err());
    }

    #[test]
    fn an_option_before_a_history_command_is_refused_and_never_dropped() {
        // `history` takes options of its own for the recent plays. Placed
        // before one of its commands they were once read and then
        // ignored, so `time-zones clear` acted on the default data
        // directory.
        for line in [
            &[
                "history",
                "--data-dir",
                "/srv/ritornel",
                "time-zones",
                "clear",
            ][..],
            &["history", "--data-dir", "/srv/ritornel", "rebuild"],
            &[
                "history",
                "--data-dir",
                "/srv/ritornel",
                "time-zones",
                "add",
                "UTC",
            ],
            &[
                "history",
                "time-zones",
                "--data-dir",
                "/srv/ritornel",
                "clear",
            ],
            &["history", "--json", "time-zones"],
            &["history", "--limit", "5", "on-this-day"],
        ] {
            assert!(parse(args(line)).is_err(), "{line:?}");
            let (code, out, _) = program(line);
            assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{line:?}");
        }
        // After the command, or with no command, they are read as before.
        let given = ServerArgs {
            data_dir: Some(PathBuf::from("/srv/ritornel")),
            json: false,
        };
        assert_eq!(
            parse(args(&[
                "history",
                "time-zones",
                "clear",
                "--data-dir",
                "/srv/ritornel"
            ]))
            .unwrap()
            .command,
            Command::History(HistoryArgs {
                command: Some(HistoryCommand::TimeZones(TimeZonesArgs {
                    command: Some(ZoneCommand::Clear(ServerArgs {
                        data_dir: Some(PathBuf::from("/srv/ritornel")),
                        json: false,
                    })),
                    server: ServerArgs::default(),
                })),
                limit: None,
                server: ServerArgs::default(),
            })
        );
        assert_eq!(
            parse(args(&[
                "history",
                "--data-dir",
                "/srv/ritornel",
                "--limit",
                "5"
            ]))
            .unwrap()
            .command,
            Command::History(HistoryArgs {
                command: None,
                limit: Some(5),
                server: given,
            })
        );
    }

    #[test]
    fn settings_takes_its_options_after_its_command() {
        let line = ["settings", "--data-dir", "/srv/ritornel", "awake", "never"];
        assert!(parse(args(&line)).is_err());
        assert_eq!(
            parse(args(&[
                "settings",
                "awake",
                "while-active",
                "45",
                "--data-dir",
                "/srv/ritornel"
            ]))
            .unwrap()
            .command,
            Command::Settings(SettingsArgs {
                command: Some(SettingsCommand::Awake(AwakeArgs {
                    mode: "while-active".to_owned(),
                    minutes: Some("45".to_owned()),
                    server: ServerArgs {
                        data_dir: Some(PathBuf::from("/srv/ritornel")),
                        json: false,
                    },
                })),
                server: ServerArgs::default(),
            })
        );
        assert_eq!(
            parse(args(&["settings", "--json"])).unwrap().command,
            Command::Settings(SettingsArgs {
                command: None,
                server: ServerArgs {
                    data_dir: None,
                    json: true,
                },
            })
        );
    }

    #[test]
    fn play_start_counts_from_one() {
        assert!(parse(args(&["play", "--start", "0", "track"])).is_err());
    }

    #[test]
    fn a_wrong_command_line_is_refused_with_the_usage_exit_code() {
        for line in [
            &["--json"][..],
            &["--data-dir", "/srv/ritornel", "status"],
            &["status", "status"],
            &["status", "--data-dir", "--json"],
            &["status", "--data-dir", "-x"],
            &["library", "--json"],
            &["library", "destroy"],
            &["library", "create", "now"],
            &["library", "create", "--data-dir"],
            &["help"],
        ] {
            let (code, out, err) = program(line);
            assert_eq!(code, EXIT_USAGE, "{line:?}");
            assert_eq!(out, "", "{line:?}");
            assert!(err.starts_with("ritornelctl: "), "{line:?}: {err}");
            assert_eq!(err.lines().count(), 1, "{line:?}: {err}");
        }
    }

    #[test]
    fn each_way_of_being_wrong_has_its_own_fixed_message() {
        for (line, message) in [
            (&["serve"][..], "unknown argument; try `ritornelctl --help`"),
            (
                &["status", "--yaml"],
                "unknown argument; try `ritornelctl --help`",
            ),
            (&[], "expected a command; try `ritornelctl --help`"),
            (&["library"], "expected a command; try `ritornelctl --help`"),
            (&["status", "--data-dir"], "--data-dir needs a directory"),
            (
                &["status", "--data-dir", ""],
                "--data-dir needs a directory",
            ),
            (
                &["library", "create", "--data-dir", "--json"],
                "--data-dir needs a directory",
            ),
            (
                &["status", "--json", "--json"],
                "the command line is wrong; try `ritornelctl --help`",
            ),
        ] {
            let (code, out, err) = program(line);
            assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{line:?}");
            assert_eq!(err, format!("ritornelctl: {message}\n"), "{line:?}");
        }
    }

    #[test]
    fn an_error_message_repeats_no_argument() {
        for line in [
            &["status", "--tokne", "SENTINEL_ARGUMENT_0001"][..],
            &["status", "SENTINEL_ARGUMENT_0001"],
            &["SENTINEL_ARGUMENT_0001"],
            &["status", "--SENTINEL_ARGUMENT_0001"],
            &["status", "--json=SENTINEL_ARGUMENT_0001"],
            &["library", "create", "--data-dir", "-SENTINEL_ARGUMENT_0001"],
        ] {
            let (code, _, err) = program(line);
            assert_eq!(code, EXIT_USAGE, "{line:?}");
            assert!(!err.contains("SENTINEL"), "{err}");
        }
    }

    #[test]
    fn spotify_read_takes_an_archive_and_json_and_no_data_directory() {
        assert_eq!(
            parse(args(&["spotify", "read", "/archive.zip", "--json"]))
                .unwrap()
                .command,
            Command::Spotify(SpotifyCommand::Read(SpotifyReadArgs {
                archive: PathBuf::from("/archive.zip"),
                json: true,
            }))
        );
        for line in [
            &["spotify", "read"][..],
            &[
                "spotify",
                "read",
                "/archive.zip",
                "--data-dir",
                "/srv/ritornel",
            ],
            &["spotify"],
        ] {
            let (code, out, _) = program(line);
            assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{line:?}");
        }
        // It needs no server: a folder with no history says so.
        let (code, _, err) = program(&["spotify", "read", "/there/is/no/such/archive"]);
        assert_eq!(code, EXIT_FAILED);
        assert!(
            err.starts_with("ritornelctl: cannot read that archive: "),
            "{err}"
        );
    }

    #[test]
    fn on_accepts_prefix_and_command_forms_and_rejects_an_unsupported_command() {
        for line in [
            &["--on", "Desk", "now"][..],
            &["now", "--on", "Desk"],
            &["--on", "Desk", "ops", "logs"],
            &["ops", "runtime", "--on", "Desk"],
        ] {
            assert_eq!(
                parse(args(line)).unwrap().on.as_deref(),
                Some("Desk"),
                "{line:?}"
            );
        }
        for line in [
            &["--on", "private-name", "status"][..],
            &["status", "--on", "private-name"],
            &["--on", "private-name", "ops", "identity-review"],
        ] {
            let (code, out, err) = program(line);
            assert_eq!((code, out.as_str()), (EXIT_USAGE, ""));
            assert_eq!(err, format!("ritornelctl: {ON_NEEDS_TARGET}\n"));
        }
    }

    #[test]
    fn every_operand_has_help_and_only_targetable_commands_advertise_on() {
        use clap::CommandFactory;

        fn check(command: &clap::Command, path: &str) {
            let mut offers_on = false;
            for arg in command.get_arguments() {
                let id = arg.get_id().as_str();
                if matches!(id, "help" | "version") {
                    continue;
                }
                assert!(
                    arg.get_help()
                        .is_some_and(|text| !text.to_string().trim().is_empty()),
                    "{path} {id}"
                );
                offers_on |= id == "on" && !arg.is_hide_set();
                if id == "on" && !arg.is_hide_set() {
                    let help = arg.get_help().unwrap().to_string();
                    assert!(
                        help.contains("name or ID"),
                        "{path} --on help should advertise name or ID: {help}"
                    );
                    assert_eq!(
                        arg.get_value_names().map(|names| names
                            .iter()
                            .map(|name| name.as_str())
                            .collect::<Vec<_>>()),
                        Some(vec!["name|id"]),
                        "{path} --on value_name"
                    );
                }
                if !arg.get_action().takes_values() {
                    continue;
                }
                for label in arg.get_value_names().unwrap_or_default() {
                    assert_eq!(label.as_str().to_lowercase(), label.as_str(), "{path} {id}");
                }
            }
            let targetable = matches!(
                path,
                "play"
                    | "pause"
                    | "resume"
                    | "stop"
                    | "next"
                    | "previous"
                    | "seek"
                    | "volume"
                    | "now"
                    | "queue"
                    | "move"
                    | "ops runtime"
                    | "ops logs"
            );
            assert_eq!(offers_on, targetable, "{path}");
            for sub in command.get_subcommands() {
                check(sub, format!("{path} {}", sub.get_name()).trim_start());
            }
        }
        let mut cli = Cli::command();
        cli.build();
        check(&cli, "");
    }

    #[test]
    fn long_help_explains_privacy_prerequisites_and_job_lifetime() {
        for (path, promised) in [
            (
                "spotify read",
                &[
                    "IP address",
                    "user agent",
                    "account name",
                    "country",
                    "stores and sends nothing",
                ][..],
            ),
            (
                "curation lookup",
                &["only disc IDs", "File paths stay", "only when you request"],
            ),
            (
                "providers set",
                &["for all of them", "lastfm scrobbling", "standard input"],
            ),
            ("link invite", &["--listen private:<port>"]),
            (
                "lastfm signin",
                &[
                    "RITORNEL_LASTFM_API_KEY",
                    "RITORNEL_LASTFM_API_SECRET",
                    "lastfm.env",
                ],
            ),
            ("backup", &["--backup-dir"]),
            ("scan", &["continues the scan"]),
            ("devices sync", &["continues the sync"]),
            ("discs rip", &["continues the rip"]),
            ("lastfm sync", &["continues the sync"]),
            (
                "jobs",
                &[
                    "Work already recorded stays",
                    "RITORNEL_DATA_DIR",
                    "Application Support/Ritornel",
                    "%LOCALAPPDATA%",
                    "$XDG_DATA_HOME/ritornel",
                    "~/.local/share/ritornel",
                ],
            ),
        ] {
            let args: Vec<_> = path.split_whitespace().chain(["--help"]).collect();
            let (code, out, err) = program(&args);
            assert_eq!((code, err.as_str()), (0, ""), "{path}");
            for expected in promised {
                assert!(out.contains(expected), "{path} missing {expected}: {out}");
            }
        }
    }

    #[test]
    fn help_and_version_print_and_succeed() {
        let (code, out, err) = program(&["--help"]);
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.contains("Usage: ritornelctl"), "{out}");
        assert!(out.contains("Exit codes:"), "{out}");
        for (args, usage, option) in [
            (
                &["status", "--json", "-h"][..],
                "ritornelctl status",
                "--dismiss",
            ),
            (&["library", "--help"], "ritornelctl library", "create"),
            (
                &["library", "create", "-h"],
                "ritornelctl library create",
                "--data-dir",
            ),
        ] {
            let (code, out, err) = program(args);
            assert_eq!((code, err.as_str()), (0, ""));
            assert!(out.contains(usage) && out.contains(option), "{out}");
        }

        for line in [&["--version"][..], &["-V"], &["status", "-V"]] {
            let (code, out, _) = program(line);
            assert_eq!(code, 0, "{line:?}");
            assert_eq!(
                out,
                concat!("ritornelctl ", env!("RITORNEL_VERSION_DISPLAY"), "\n")
            );
        }
    }

    #[test]
    fn with_no_data_directory_to_use_it_says_how_to_name_one() {
        for line in [&["status"][..], &["library", "create"]] {
            let (code, out, err) = program(line);
            assert_eq!(code, EXIT_FAILED, "{line:?}");
            assert_eq!(out, "");
            assert_eq!(
                err,
                "ritornelctl: no data directory: give --data-dir or set RITORNEL_DATA_DIR\n"
            );
        }
    }

    #[test]
    fn with_no_server_it_says_so_and_exits_with_the_code_kept_for_that() {
        // A folder that is not there, inside one that is this test's own.
        let scratch = tempfile::Builder::new()
            .prefix("ritornelctl-unit-")
            .tempdir()
            .unwrap();
        let dir = scratch.path().join("absent");
        for line in [&["status"][..], &["library", "create"]] {
            let mut line = line.to_vec();
            line.extend(["--data-dir", dir.to_str().unwrap()]);
            let (code, out, err) = program(&line);
            assert_eq!(code, EXIT_NO_SERVER, "{line:?}");
            assert_eq!(out, "");
            assert_eq!(
                err,
                format!("ritornelctl: no server is running on {}\n", dir.display())
            );
        }
        // Looking made nothing.
        assert!(!dir.exists());
    }

    #[test]
    fn link_join_takes_a_link_or_a_file_and_not_both() {
        let join = |line: &[&str]| parse(args(&[&["link", "join"], line].concat()));
        assert_eq!(
            join(&["--link-file", "-"]).unwrap().command,
            Command::Link(LinkCommand::Join(JoinArgs {
                link_file: Some("-".into()),
                ..JoinArgs::default()
            }))
        );
        assert_eq!(
            join(&["ritornel://a"]).unwrap().command,
            Command::Link(LinkCommand::Join(JoinArgs {
                link: Some("ritornel://a".to_owned()),
                ..JoinArgs::default()
            }))
        );
        for wrong in [&[][..], &["ritornel://a", "--link-file", "invite"]] {
            let (code, _, err) = program(&[&["link", "join"], wrong].concat());
            assert_eq!(code, EXIT_USAGE, "{err}");
            // What was typed, which may be a secret, is not said back.
            assert!(!err.contains("ritornel://"), "{err}");
        }
    }

    #[test]
    fn link_invite_accepts_role_override_and_rejects_unknown_roles() {
        for (raw, expected) in [
            ("satellite", InviteRole::Satellite),
            ("personal", InviteRole::Personal),
        ] {
            let parsed = parse(args(&["link", "invite", "--role", raw])).unwrap();
            assert_eq!(
                parsed.command,
                Command::Link(LinkCommand::Invite(InviteArgs {
                    route: Vec::new(),
                    role: Some(expected),
                    server: ServerArgs::default(),
                }))
            );
        }
        for rejected in ["player", "guest", "monitor", "owner"] {
            let (code, _, err) = program(&["link", "invite", "--role", rejected]);
            assert_eq!(code, EXIT_USAGE);
            assert_eq!(err, "ritornelctl: --role must be satellite or personal\n");
        }
    }

    #[test]
    fn ops_runtime_and_logs_parse_their_options() {
        let parsed = parse(args(&["ops", "runtime", "--on", "living-room", "--json"])).unwrap();
        assert_eq!(parsed.on.as_deref(), Some("living-room"));
        assert_eq!(
            parsed.command,
            Command::Ops(OpsCommand::Runtime(ServerArgs {
                data_dir: None,
                json: true,
            }))
        );

        let parsed = parse(args(&[
            "ops",
            "logs",
            "--on",
            "desk",
            "--limit",
            "50",
            "--level",
            "warn",
            "--since",
            "1763744462000",
            "--json",
        ]))
        .unwrap();
        assert_eq!(parsed.on.as_deref(), Some("desk"));
        assert_eq!(
            parsed.command,
            Command::Ops(OpsCommand::Logs(LogsArgs {
                limit: Some(50),
                level: Some(LogLevelArg::Warn),
                since: Some(1_763_744_462_000),
                server: ServerArgs {
                    data_dir: None,
                    json: true,
                },
            }))
        );

        for (line, expected) in [
            (
                &["ops", "logs", "--limit", "0"][..],
                "--limit must be between 1 and 500",
            ),
            (
                &["ops", "logs", "--limit", "501"],
                "--limit must be between 1 and 500",
            ),
            (
                &["history", "songs", "--limit", "501"],
                "--limit must be between 1 and 500",
            ),
            (
                &["history", "plays", "--limit", "0"],
                "--limit must be between 1 and 500",
            ),
            (
                &["history", "plays", "--limit", "501"],
                "--limit must be between 1 and 500",
            ),
            (
                &["history", "sessions", "--limit", "0"],
                "--limit must be between 1 and 50",
            ),
            (
                &["history", "sessions", "--limit", "51"],
                "--limit must be between 1 and 50",
            ),
            (
                &["history", "session", "play_1", "--limit", "0"],
                "--limit must be between 1 and 500",
            ),
            (
                &["history", "session", "play_1", "--limit", "501"],
                "--limit must be between 1 and 500",
            ),
            (
                &["history", "neighbors", "--song", "a::b", "--limit", "0"],
                "--limit must be between 1 and 500",
            ),
            (
                &["history", "neighbors", "--song", "a::b", "--limit", "501"],
                "--limit must be between 1 and 500",
            ),
            (
                &["history", "search", "a", "--limit", "0"],
                "--limit must be between 1 and 20",
            ),
            (
                &["history", "search", "a", "--limit", "21"],
                "--limit must be between 1 and 20",
            ),
            (
                &["ops", "logs", "--level", "verbose"],
                "--level must be error, warn, info, debug, or trace",
            ),
        ] {
            let (code, _, err) = program(line);
            assert_eq!(code, EXIT_USAGE, "{line:?}");
            assert_eq!(err, format!("ritornelctl: {expected}\n"), "{line:?}");
        }
    }

    mod move_ {
        use super::*;

        #[test]
        fn parses_target() {
            let parsed = parse(args(&[
                "move",
                "Living Room",
                "--json",
                "--data-dir",
                "/srv/ritornel",
            ]))
            .unwrap();
            assert_eq!(parsed.on, None);
            assert_eq!(
                parsed.command,
                Command::Move(MoveArgs {
                    to: "Living Room".to_owned(),
                    server: ServerArgs {
                        data_dir: Some(PathBuf::from("/srv/ritornel")),
                        json: true,
                    },
                })
            );
        }

        #[test]
        fn rejects_wrong_arity() {
            for line in [&["move"][..], &["move", "Desk", "Living Room"]] {
                let (code, out, _) = program(line);
                assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{line:?}");
            }
        }
    }

    #[test]
    fn errors_escape_bidi_and_control_characters_on_stderr() {
        let (code, out, err) = program(&["status", "--data-dir", "unavailable\u{202e}INVENTED"]);
        assert_eq!((code, out.as_str()), (EXIT_NO_SERVER, ""));
        assert!(!err.contains('\u{202e}'), "{err}");
        assert!(err.contains("unavailable\\u{202e}INVENTED"), "{err}");
    }

    #[test]
    fn preparing_summary_names_each_phase_and_count() {
        use ritornel_client::contract::local::{Preparing, PreparingPhase, PreparingStatus};

        let status = |step, phase, done, total| PreparingStatus {
            step,
            phase,
            done,
            total,
        };
        assert_eq!(
            preparing_summary(&status(
                Preparing::Backup,
                PreparingPhase::Backup,
                None,
                None
            )),
            "backing up the library"
        );
        assert_eq!(
            preparing_summary(&status(
                Preparing::Migration,
                PreparingPhase::Migration,
                None,
                None
            )),
            "updating the library"
        );
        assert_eq!(
            preparing_summary(&status(
                Preparing::History,
                PreparingPhase::Unrecognized("future".into()),
                Some(10),
                Some(20)
            )),
            "updating listening history"
        );
        assert_eq!(
            preparing_summary(&status(
                Preparing::Migration,
                PreparingPhase::Catalog,
                Some(420),
                Some(1200)
            )),
            "rebuilding the catalog: 420 of 1200 tracks"
        );
        assert_eq!(
            preparing_summary(&status(
                Preparing::History,
                PreparingPhase::History,
                Some(500),
                Some(9500)
            )),
            "updating listening history: 500 of 9500 plays"
        );
        assert_eq!(
            preparing_summary(&status(
                Preparing::Migration,
                PreparingPhase::Gain,
                Some(200),
                Some(1400)
            )),
            "reading volume levels: 200 of 1400 tracks"
        );
    }
}
