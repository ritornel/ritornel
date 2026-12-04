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
    PictureFolder(std::io::Error),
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
    /// A sync ended with some of it not done.
    SyncInPart,
    /// There was nothing to do it to.
    Nothing(&'static str),
    /// The file a link is in could not be read.
    LinkFile(std::io::Error),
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
            Self::Client(error) => write!(f, "{error}"),
            Self::TimedOut => f.write_str("the server did not answer in time"),
            Self::Runtime(error) => write!(f, "cannot start: {error}"),
            Self::Output(error) => write!(f, "cannot write to standard output: {error}"),
            Self::Folder(error) => write!(f, "cannot scan that folder: {error}"),
            Self::PictureFolder(error) => {
                write!(f, "cannot read the artist picture folder: {error}")
            }
            Self::Archive(error) => write!(f, "{error}"),
            Self::PlayFolder(error) => write!(f, "cannot play that folder: {error}"),
            Self::Job(state) => write!(f, "the job {state}"),
            Self::Transcodes(1) => f.write_str("1 track was blocked or failed"),
            Self::Transcodes(count) => write!(f, "{count} tracks were blocked or failed"),
            Self::DeviceFolder(error) => write!(f, "cannot sync to that folder: {error}"),
            Self::RulesFile(error) => write!(f, "cannot read the rules: {error}"),
            Self::SyncInPart => f.write_str("some of it was not done"),
            Self::Nothing(what) => f.write_str(what),
            Self::LinkFile(error) => write!(f, "cannot read the link: {error}"),
            Self::StillStopping => f.write_str("the server was asked to stop and has not yet"),
        }
    }
}

impl From<ritornel_client::Error> for Error {
    fn from(error: ritornel_client::Error) -> Self {
        Self::Client(error)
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
const ON_NEEDS_TARGET: &str = "--on needs a playback, queue, inspect, or logs command";

// A target belongs to this command and its children. Clap propagates the
// selected value back to Cli::on, including when it follows "inspect runtime".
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
    /// Inspect a server's runtime.
    #[command(subcommand, arg = on_arg(SERVER_TARGET))]
    Inspect(InspectCommand),
    /// Show recent server log entries.
    #[command(arg = on_arg(SERVER_TARGET))]
    Logs(LogsArgs),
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
    Artists(ArtistsCommand),
    /// List jobs, inspect a job or cancel it.
    Jobs(JobsArgs),
    /// Inspect how files match recordings.
    #[command(subcommand)]
    Identity(IdentityCommand),
    /// Review and correct album matches.
    #[command(subcommand)]
    Corrections(CorrectionsCommand),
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
    /// List available players.
    Players(ServerArgs),
    /// Manage portable players and synced folders.
    #[command(subcommand)]
    Devices(crate::devices::DevicesCommand),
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
pub(crate) enum InspectCommand {
    /// Show process, playback and connection diagnostics.
    Runtime(ServerArgs),
}

/// Minimum log severity accepted by `ritornelctl logs --level`.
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
    Player,
    Personal,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct InviteArgs {
    /// Where the hub is reached, in order.
    #[arg(long, value_name = "route")]
    pub(crate) route: Vec<String>,
    /// Role to grant the joining satellite (default: player).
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
    /// Set SCROBL_API_KEY and SCROBL_API_SECRET for the server, or put them in lastfm.env in its data directory.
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
    /// Show plays on this date across the years.
    OnThisDay(DayArgs),
    /// Rebuild plays from recorded listens.
    Rebuild(RebuildArgs),
    /// List the time zones used to date plays.
    Zones(ServerArgs),
    /// Change the time zones used to date plays.
    #[command(subcommand)]
    Zone(ZoneCommand),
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
pub(crate) struct HeardArgs {
    /// The order: plays, first or last.
    #[arg(long, value_parser = ["plays", "first", "last"], value_name = "by")]
    pub(crate) by: Option<String>,
    /// How many.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), value_name = "n")]
    pub(crate) limit: Option<u32>,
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
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum CorrectionsCommand {
    /// List disc layouts found beside the music files.
    Discs(DiscsArgs),
    /// Allow or disable disc lookups on MusicBrainz.
    ///
    /// Lookups send only disc IDs. File paths stay on the server, and a lookup runs only when you request one.
    Musicbrainz(SwitchArgs),
    /// Look up the discs of a folder or release.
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
    Stop(ProposalArgs),
    /// Keep two releases apart.
    Apart(ApartArgs),
    /// List previous answers, newest first.
    Answers(AnswersArgs),
    /// Show the evidence and changes for one answer.
    Answer(AnswerArgs),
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
    /// Two releases, by their IDs.
    #[arg(required = true, num_args = 2, value_name = "release")]
    pub(crate) releases: Vec<String>,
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
    /// The fingerprint `corrections show` printed, for one proposal: the
    /// answer is refused if the proposal changed since.
    #[arg(long, value_name = "fingerprint")]
    pub(crate) fingerprint: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct SwitchArgs {
    /// `on` or `off`.
    #[arg(value_name = "state")]
    pub(crate) state: String,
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

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum IdentityCommand {
    /// Preview how the resolver would match stored files.
    ///
    /// Each policy switch accepts on or off. Giving a switch without a value turns it on.
    ReResolve(Box<ReResolveArgs>),
    /// List uncertain matches and why they need review.
    Review(ServerArgs),
}

/// What `identity re-resolve` takes. The thresholds are text here and read
/// by [`identity`], so that a wrong one is told with a fixed message.
#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ReResolveArgs {
    /// Say what would change and write nothing: the only way it runs.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// List every file that is not unchanged.
    #[arg(long)]
    pub(crate) detail: bool,
    /// The named policy to start from: 1, 2 or 3. The one scans use when it
    /// is left out.
    #[arg(long, value_name = "policy")]
    pub(crate) policy: Option<String>,
    /// Maximum tag distance for accepting a match.
    #[arg(long, value_name = "distance")]
    pub(crate) bind_max: Option<String>,
    /// Minimum distance advantage over the next candidate.
    #[arg(long, value_name = "distance")]
    pub(crate) min_gap: Option<String>,
    /// Flag a new recording for review if a candidate was closer than this.
    #[arg(long, value_name = "distance")]
    pub(crate) review_below: Option<String>,
    /// Ignore duration differences up to this many milliseconds.
    #[arg(long, value_name = "ms")]
    pub(crate) duration_grace_ms: Option<String>,
    /// Allow cross-album matches within this duration difference (0 disables the exception).
    #[arg(long, value_name = "ms")]
    pub(crate) across_albums_within_ms: Option<String>,
    /// Ignore accents when comparing names.
    #[arg(long, num_args = 0..=1, default_missing_value = "on", value_name = "on-or-off")]
    pub(crate) fold_accents: Option<String>,
    /// Infer disc numbers from sibling folders with conflicting track numbers.
    #[arg(long, num_args = 0..=1, default_missing_value = "on", value_name = "on-or-off")]
    pub(crate) discs_from_folders: Option<String>,
    /// Read a trailing disc number from the album title.
    #[arg(long, num_args = 0..=1, default_missing_value = "on", value_name = "on-or-off")]
    pub(crate) disc_from_album_title: Option<String>,
    /// Allow tags and duration alone to match tracks across albums.
    #[arg(long, num_args = 0..=1, default_missing_value = "on", value_name = "on-or-off")]
    pub(crate) tags_across_albums: Option<String>,
    /// Keep different tracks of the same release from matching by tags.
    #[arg(long, num_args = 0..=1, default_missing_value = "on", value_name = "on-or-off")]
    pub(crate) tracks_of_one_release_differ: Option<String>,
    /// Choose marker list 1 or 2. List 2 includes part numbers and a cappella variants.
    #[arg(long, value_name = "version")]
    pub(crate) marker_list: Option<String>,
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
pub(crate) enum ArtistsCommand {
    /// Import artist portraits from a folder.
    Pictures(PicturesArgs),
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
            "--role must be player or personal"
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
            let _ = writeln!(err, "ritornelctl: {error}");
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
        Command::Inspect(command) => inspect::inspect(&command, on, env, out),
        Command::Logs(args) => logs::logs(&args, on, env, out),
        _ if on.is_some() => Err(Error::Usage(ON_NEEDS_TARGET)),
        Command::Players(args) => players::players(&args, env, out),
        Command::Devices(command) => crate::devices::run(command, env, out),
        Command::Status(args) => status::status(&args, env, out),
        Command::Server(ServerCommand::Stop(args)) => crate::server::stop(&args, env, out),
        Command::Transcode(command) => crate::transcode::run(command, env, out),
        Command::Backup(args) => backup::backup(&args, env, out),
        Command::Export(args) => export::export(&args, env, out),
        Command::Library(LibraryCommand::Create(args)) => library::create(&args, env, out),
        Command::Library(LibraryCommand::Stats(args)) => library::stats(&args, env, out),
        Command::Scan(args) => scan::scan(&args, env, out),
        Command::Artists(ArtistsCommand::Pictures(args)) => artists::pictures(&args, env, out),
        Command::Jobs(args) => jobs::jobs(&args, env, out),
        Command::Identity(IdentityCommand::ReResolve(args)) => {
            identity::re_resolve(&args, env, out)
        }
        Command::Identity(IdentityCommand::Review(args)) => identity::review(&args, env, out),
        Command::Corrections(CorrectionsCommand::Discs(args)) => {
            corrections::discs(&args, env, out)
        }
        Command::Corrections(CorrectionsCommand::Musicbrainz(args)) => {
            corrections::musicbrainz(&args, env, out)
        }
        Command::Corrections(CorrectionsCommand::Lookup(args)) => {
            corrections::lookup(&args, env, out)
        }
        Command::Corrections(CorrectionsCommand::List(args)) => corrections::list(&args, env, out),
        Command::Corrections(CorrectionsCommand::Show(args)) => corrections::show(&args, env, out),
        Command::Corrections(CorrectionsCommand::Preview(args)) => {
            corrections::preview(&args, env, out)
        }
        Command::Corrections(CorrectionsCommand::Confirm(args)) => {
            corrections::confirm(&args, env, out)
        }
        Command::Corrections(CorrectionsCommand::Undo(args)) => corrections::undo(&args, env, out),
        Command::Corrections(CorrectionsCommand::Decline(args)) => {
            corrections::decline(&args, env, out)
        }
        Command::Corrections(CorrectionsCommand::Stop(args)) => corrections::stop(&args, env, out),
        Command::Corrections(CorrectionsCommand::Apart(args)) => {
            corrections::apart(&args, env, out)
        }
        Command::Corrections(CorrectionsCommand::Answer(args)) => {
            corrections::answer(&args, env, out)
        }
        Command::Corrections(CorrectionsCommand::Answers(args)) => {
            corrections::answers(&args, env, out)
        }
        Command::History(args) => history::history(&args, env, out),
        Command::Show(args) => lastfm::show(&args, env, out),
        Command::Lastfm(command) => lastfm::lastfm(&command, env, out, err),
        Command::Link(command) => link::link(&command, env, out),
        Command::Settings(args) => settings::settings(&args, env, out),
        Command::Spotify(SpotifyCommand::Read(args)) => spotify::read_command(&args, out),
        Command::Spotify(SpotifyCommand::Import(args)) => spotify::import(&args, env, out),
        Command::Spotify(SpotifyCommand::Apply(args)) => spotify::apply(&args, env, out),
        Command::Spotify(SpotifyCommand::Undo(args)) => spotify::undo(&args, env, out),
        Command::Spotify(SpotifyCommand::Runs(args)) => spotify::runs(&args, env, out),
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
            parse(args(&[
                "artists",
                "pictures",
                "/pictures",
                "--name",
                "faces"
            ]))
            .unwrap()
            .command,
            Command::Artists(ArtistsCommand::Pictures(PicturesArgs {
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
        let (code, _, err) = program(&["artists", "pictures", "/there/is/no/such/folder"]);
        assert_eq!(code, EXIT_FAILED);
        assert!(
            err.starts_with("ritornelctl: cannot read the artist picture folder: "),
            "{err}"
        );
    }

    #[test]
    fn corrections_confirm_takes_a_candidate_and_the_fingerprint_shown() {
        assert_eq!(
            parse(args(&[
                "corrections",
                "confirm",
                "proposal",
                "--candidate",
                "group",
                "--fingerprint",
                "shown",
            ]))
            .unwrap()
            .command,
            Command::Corrections(CorrectionsCommand::Confirm(ConfirmArgs {
                proposals: vec!["proposal".to_owned()],
                candidate: Some("group".to_owned()),
                release: None,
                fingerprint: Some("shown".to_owned()),
                server: ServerArgs::default(),
            }))
        );
    }

    #[test]
    fn corrections_answers_pages_and_answer_opens_one_and_preview_takes_an_undo() {
        assert_eq!(
            parse(args(&[
                "corrections",
                "answers",
                "--before",
                "earlier",
                "--limit",
                "10",
            ]))
            .unwrap()
            .command,
            Command::Corrections(CorrectionsCommand::Answers(AnswersArgs {
                before: Some("earlier".to_owned()),
                limit: Some(10),
                server: ServerArgs::default(),
            }))
        );
        assert_eq!(
            parse(args(&["corrections", "answer", "one"]))
                .unwrap()
                .command,
            Command::Corrections(CorrectionsCommand::Answer(AnswerArgs {
                answer: "one".to_owned(),
                server: ServerArgs::default(),
            }))
        );
        assert_eq!(
            parse(args(&["corrections", "preview", "--undo", "one"]))
                .unwrap()
                .command,
            Command::Corrections(CorrectionsCommand::Preview(PreviewArgs {
                proposals: vec!["one".to_owned()],
                candidate: None,
                release: None,
                undo: true,
                server: ServerArgs::default(),
            }))
        );
    }

    #[test]
    fn corrections_says_no_three_ways() {
        assert_eq!(
            parse(args(&[
                "corrections",
                "decline",
                "one",
                "--candidate",
                "group"
            ]))
            .unwrap()
            .command,
            Command::Corrections(CorrectionsCommand::Decline(DeclineArgs {
                proposal: "one".to_owned(),
                candidate: Some("group".to_owned()),
                release: None,
                server: ServerArgs::default(),
            }))
        );
        assert_eq!(
            parse(args(&["corrections", "stop", "one"]))
                .unwrap()
                .command,
            Command::Corrections(CorrectionsCommand::Stop(ProposalArgs {
                proposal: "one".to_owned(),
                server: ServerArgs::default(),
            }))
        );
        assert_eq!(
            parse(args(&["corrections", "apart", "a", "b"]))
                .unwrap()
                .command,
            Command::Corrections(CorrectionsCommand::Apart(ApartArgs {
                releases: vec!["a".to_owned(), "b".to_owned()],
                server: ServerArgs::default(),
            }))
        );
        assert!(parse(args(&["corrections", "apart", "a"])).is_err());
    }

    #[test]
    fn identity_takes_its_dry_run_and_the_values_to_ask_about() {
        assert_eq!(
            parse(args(&[
                "identity",
                "re-resolve",
                "--dry-run",
                "--fold-accents",
                "--duration-grace-ms",
                "3000",
                "--detail",
                "--json"
            ]))
            .unwrap()
            .command,
            Command::Identity(IdentityCommand::ReResolve(Box::new(ReResolveArgs {
                dry_run: true,
                detail: true,
                duration_grace_ms: Some("3000".to_owned()),
                fold_accents: Some("on".to_owned()),
                server: ServerArgs {
                    data_dir: None,
                    json: true
                },
                ..ReResolveArgs::default()
            })))
        );
        assert_eq!(
            parse(args(&[
                "identity",
                "re-resolve",
                "--dry-run",
                "--policy",
                "1",
                "--tags-across-albums",
                "off",
                "--disc-from-album-title",
            ]))
            .unwrap()
            .command,
            Command::Identity(IdentityCommand::ReResolve(Box::new(ReResolveArgs {
                dry_run: true,
                policy: Some("1".to_owned()),
                tags_across_albums: Some("off".to_owned()),
                disc_from_album_title: Some("on".to_owned()),
                ..ReResolveArgs::default()
            })))
        );
        assert_eq!(
            parse(args(&["identity", "review"])).unwrap().command,
            Command::Identity(IdentityCommand::Review(ServerArgs::default()))
        );
        // Without --dry-run nothing is asked of a server.
        let (code, out, err) = program(&["identity", "re-resolve"]);
        assert_eq!((code, out.as_str()), (EXIT_USAGE, ""));
        assert_eq!(
            err,
            "ritornelctl: re-resolve only runs with --dry-run: a scan resolves the library at its end\n"
        );
    }

    #[test]
    fn an_option_before_a_history_command_is_refused_and_never_dropped() {
        // `history` takes options of its own for the recent plays. Placed
        // before one of its commands they were once read and then
        // ignored, so `zone clear` acted on the default data directory.
        for line in [
            &["history", "--data-dir", "/srv/ritornel", "zone", "clear"][..],
            &["history", "--data-dir", "/srv/ritornel", "rebuild"],
            &[
                "history",
                "--data-dir",
                "/srv/ritornel",
                "zone",
                "add",
                "UTC",
            ],
            &["history", "--json", "zones"],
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
                "zone",
                "clear",
                "--data-dir",
                "/srv/ritornel"
            ]))
            .unwrap()
            .command,
            Command::History(HistoryArgs {
                command: Some(HistoryCommand::Zone(ZoneCommand::Clear(ServerArgs {
                    data_dir: Some(PathBuf::from("/srv/ritornel")),
                    json: false,
                }))),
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
    fn status_takes_dismiss_before_or_after_its_other_options() {
        for line in [
            &["status", "--dismiss", "--json"][..],
            &["status", "--json", "--dismiss"],
        ] {
            assert_eq!(
                parse(args(line)).unwrap().command,
                Command::Status(StatusArgs {
                    dismiss: true,
                    server: ServerArgs {
                        data_dir: None,
                        json: true
                    },
                }),
                "{line:?}"
            );
        }
    }

    #[test]
    fn play_start_counts_from_one() {
        assert!(parse(args(&["play", "--start", "0", "track"])).is_err());
    }

    #[test]
    fn a_wrong_command_line_is_refused_with_the_usage_exit_code() {
        for line in [
            &[][..],
            &["--json"],
            &["--data-dir", "/srv/ritornel", "status"],
            &["status", "status"],
            &["status", "--data-dir"],
            &["status", "--data-dir", ""],
            &["status", "--data-dir", "--json"],
            &["status", "--data-dir", "-x"],
            &["status", "--json", "--json"],
            &["status", "--yaml"],
            &["serve"],
            &["library"],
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
            let (_, _, err) = program(line);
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
            &["inspect", "--on", "Desk", "runtime"],
            &["inspect", "runtime", "--on", "Desk"],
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
                    | "inspect"
                    | "inspect runtime"
                    | "logs"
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
                "corrections musicbrainz",
                &["only disc IDs", "File paths stay", "only when you request"],
            ),
            ("link invite", &["--listen private:<port>"]),
            (
                "lastfm signin",
                &["SCROBL_API_KEY", "SCROBL_API_SECRET", "lastfm.env"],
            ),
            ("backup", &["--backup-dir"]),
            ("scan", &["continues the scan"]),
            ("devices sync", &["continues the sync"]),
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
            (
                "identity re-resolve",
                &["Each policy switch accepts on or off"],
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
            ("player", InviteRole::Player),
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
        for rejected in ["guest", "monitor", "owner"] {
            let (code, _, err) = program(&["link", "invite", "--role", rejected]);
            assert_eq!(code, EXIT_USAGE);
            assert_eq!(err, "ritornelctl: --role must be player or personal\n");
        }
    }

    #[test]
    fn inspect_runtime_and_logs_parse_their_options() {
        let parsed = parse(args(&[
            "inspect",
            "runtime",
            "--on",
            "living-room",
            "--json",
        ]))
        .unwrap();
        assert_eq!(parsed.on.as_deref(), Some("living-room"));
        assert_eq!(
            parsed.command,
            Command::Inspect(InspectCommand::Runtime(ServerArgs {
                data_dir: None,
                json: true,
            }))
        );

        let parsed = parse(args(&[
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
            Command::Logs(LogsArgs {
                limit: Some(50),
                level: Some(LogLevelArg::Warn),
                since: Some(1_763_744_462_000),
                server: ServerArgs {
                    data_dir: None,
                    json: true,
                },
            })
        );

        for (line, expected) in [
            (
                &["logs", "--limit", "0"][..],
                "--limit must be between 1 and 500",
            ),
            (
                &["logs", "--limit", "501"],
                "--limit must be between 1 and 500",
            ),
            (
                &["logs", "--level", "verbose"],
                "--level must be error, warn, info, debug, or trace",
            ),
        ] {
            let (code, _, err) = program(line);
            assert_eq!(code, EXIT_USAGE, "{line:?}");
            assert_eq!(err, format!("ritornelctl: {expected}\n"), "{line:?}");
        }
    }
}
