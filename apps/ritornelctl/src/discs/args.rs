//! Parse flags directly into the contract's closed option types.

use clap::{Args, Subcommand};
use ritornel_client::contract::{
    CommandId, DiscC2Mode, DiscCalibrateCheck, DiscFlacCompression, DiscGapMode, DiscLookupSource,
    DiscOutputFormat, DiscRipMode, DiscSetProfileParams, JobId, Patch, ReleaseId,
    SetRippingSettingsParams,
};

use crate::cli::ServerArgs;

pub(crate) trait Choice: Sized {
    fn parse(value: &str) -> Result<Self, &'static str>;
    fn name(self) -> &'static str;
}

macro_rules! choices {
    ($ty:ident, $($variant:ident => $name:literal),+) => {
        impl Choice for $ty {
            fn parse(value: &str) -> Result<Self, &'static str> {
                match value {
                    $($name => Ok(Self::$variant),)+
                    _ => Err("unknown option"),
                }
            }
            fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }
    };
}

choices!(DiscRipMode, Secure => "secure", TestAndCopy => "test-and-copy", Burst => "burst");
choices!(DiscOutputFormat, Flac => "flac", Wav => "wav");
choices!(DiscFlacCompression, Fast => "fast", Standard => "standard", Best => "best");
choices!(DiscGapMode, Append => "append", Prepend => "prepend", LeaveOut => "leave-out",
    SingleFile => "single-file");
choices!(DiscC2Mode, Auto => "auto", ForceOn => "force-on", ForceOff => "force-off");
choices!(DiscLookupSource, MusicBrainz => "musicbrainz", Discogs => "discogs");
choices!(DiscCalibrateCheck, Cache => "cache", AccurateStream => "accurate-stream", C2 => "c2",
    Offset => "offset");

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum DiscsCommand {
    /// List drives, discs and recoverable rips.
    List(ServerArgs),
    /// Show a disc's editions, tracks and verification evidence.
    Info(Target),
    /// Rip a disc, or retry uncertain tracks with the original settings.
    ///
    /// The hub continues the rip if this program stops.
    Rip(Rip),
    /// Ask a running job to stop.
    Stop(Stop),
    /// Add a held rip as it is, or retry importing a saved rip.
    Keep(Keep),
    /// Discard a held rip. Published files are left alone.
    Discard(Target),
    /// Eject a disc.
    Eject(Drive),
    /// Read a complete rip log and check its integrity.
    Log(Target),
    /// Look up editions of a disc.
    Lookup(Lookup),
    /// Measure the drive with the disc in it.
    Calibrate(Calibrate),
    /// Show a drive profile or change its overrides.
    Profile(Profile),
    /// Check a saved rip or a library release without changing its files.
    Verify(Verify),
    /// Show or change the hub's defaults for new rips.
    Settings(Defaults),
}

impl DiscsCommand {
    pub(super) fn server(&self) -> &ServerArgs {
        match self {
            Self::List(server) => server,
            Self::Info(a) | Self::Log(a) | Self::Discard(a) => &a.drive.server,
            Self::Rip(a) => &a.drive.server,
            Self::Stop(a) => &a.drive.server,
            Self::Keep(a) => &a.target.drive.server,
            Self::Eject(a) => &a.server,
            Self::Lookup(a) => &a.drive.server,
            Self::Calibrate(a) => &a.drive.server,
            Self::Profile(a) => &a.drive.server,
            Self::Verify(a) => &a.server,
            Self::Settings(a) => &a.server,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct Drive {
    /// Select the drive by ID or name.
    #[arg(long, value_name = "drive")]
    pub drive: Option<String>,
    #[command(flatten)]
    pub server: ServerArgs,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct Target {
    #[command(flatten)]
    pub drive: Drive,
    /// Select a rip by ID, even after the disc is out.
    #[arg(long, conflicts_with = "drive", value_name = "rip-id")]
    pub rip: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct Stop {
    #[command(flatten)]
    pub drive: Drive,
    /// Select the job to cancel.
    #[arg(long, conflicts_with = "drive", value_name = "job-id")]
    pub job: Option<JobId>,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct Keep {
    #[command(flatten)]
    pub target: Target,
    /// Choose an edition for a held rip.
    #[arg(long, value_name = "edition-id")]
    pub edition: Option<String>,
    /// Print the job ID and return immediately.
    #[arg(long)]
    pub detach: bool,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct Rip {
    #[command(flatten)]
    pub drive: Drive,
    /// Retry a held rip using its original plan.
    #[arg(long, conflicts_with = "RipPlan", value_name = "rip-id")]
    pub rip: Option<String>,
    /// Suppress network lookups for this rip.
    #[arg(long)]
    pub offline: bool,
    /// Print the job and rip IDs and return immediately.
    #[arg(long)]
    pub detach: bool,
    #[command(flatten)]
    pub plan: RipPlan,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct RipPlan {
    /// Select one of the editions shown by discs info.
    #[arg(long, value_name = "edition-id")]
    pub edition: Option<String>,
    /// Choose how the drive reads audio.
    #[arg(long, value_parser = DiscRipMode::parse, value_name = "secure|test-and-copy|burst")]
    pub mode: Option<DiscRipMode>,
    /// Choose the audio file format.
    #[arg(long, value_parser = DiscOutputFormat::parse, value_name = "flac|wav")]
    pub format: Option<DiscOutputFormat>,
    /// Set FLAC compression effort.
    #[arg(long, value_parser = DiscFlacCompression::parse, value_name = "fast|standard|best")]
    pub compression: Option<DiscFlacCompression>,
    /// Choose where pregaps go.
    #[arg(long, value_parser = DiscGapMode::parse,
        value_name = "append|prepend|leave-out|single-file")]
    pub gaps: Option<DiscGapMode>,
    /// Physical track numbers. Omit to read all audio tracks.
    #[arg(long, value_name = "1,3,...", value_delimiter = ',',
        value_parser = clap::value_parser!(u32).range(1..=99))]
    pub tracks: Option<Vec<u32>>,
    /// Apply de-emphasis to flagged tracks.
    #[arg(long)]
    pub deemphasize: bool,
    /// Omit the cue sheet.
    #[arg(long)]
    pub no_cue: bool,
    /// Omit the rip log.
    #[arg(long)]
    pub no_log: bool,
    /// Skip ReplayGain analysis.
    #[arg(long)]
    pub no_replaygain: bool,
    /// Require the drive to read the edges of the disc.
    #[arg(long)]
    pub strict_edges: bool,
    /// Eject after ripping.
    #[arg(long)]
    pub eject: bool,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct Lookup {
    #[command(flatten)]
    pub drive: Drive,
    /// Ask the services again.
    #[arg(long, conflicts_with_all = ["fuzzy", "release"])]
    pub refresh: bool,
    /// Look for approximate matches.
    #[arg(long, conflicts_with = "release")]
    pub fuzzy: bool,
    /// Look up a release by its provider ID.
    #[arg(long, requires = "source", value_name = "id")]
    pub release: Option<String>,
    /// Name the service that issued the release ID.
    #[arg(long, requires = "release", value_parser = DiscLookupSource::parse,
        value_name = "musicbrainz|discogs")]
    pub source: Option<DiscLookupSource>,
    /// Return without waiting for editions.
    #[arg(long)]
    pub detach: bool,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct Calibrate {
    #[command(flatten)]
    pub drive: Drive,
    /// Comma-separated checks. Omit to run all four.
    #[arg(long, value_name = "checks", value_delimiter = ',',
        value_parser = DiscCalibrateCheck::parse,
        default_value = "cache,accurate-stream,c2,offset")]
    pub checks: Vec<DiscCalibrateCheck>,
    /// Return without waiting for the measurements.
    #[arg(long)]
    pub detach: bool,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct Verify {
    #[command(flatten)]
    pub server: ServerArgs,
    /// Check this saved rip.
    #[arg(
        long,
        value_name = "rip-id",
        required_unless_present = "release",
        conflicts_with = "release"
    )]
    pub rip: Option<String>,
    /// Check this library release.
    #[arg(long, required_unless_present = "rip", value_name = "release-id")]
    pub release: Option<ReleaseId>,
    /// Skip online checks.
    #[arg(long)]
    pub offline: bool,
    /// Return without waiting for verification.
    #[arg(long)]
    pub detach: bool,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct Profile {
    #[command(flatten)]
    pub drive: Drive,
    /// Use the persistent key shown by discs list.
    #[arg(long, value_name = "key", conflicts_with = "drive")]
    pub drive_key: Option<String>,
    /// Remove measurements and overrides.
    #[arg(long, conflicts_with = "Overrides")]
    pub reset: bool,
    #[command(flatten)]
    pub overrides: Overrides,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct Overrides {
    /// Read offset in stereo samples.
    #[arg(
        long,
        value_name = "samples",
        allow_negative_numbers = true,
        conflicts_with = "clear_offset"
    )]
    offset: Option<i32>,
    /// Remove the offset override.
    #[arg(long)]
    clear_offset: bool,
    /// Set how to use C2 error reports.
    #[arg(long, conflicts_with = "clear_c2", value_parser = DiscC2Mode::parse,
        value_name = "auto|force-on|force-off")]
    c2: Option<DiscC2Mode>,
    /// Remove the C2 override.
    #[arg(long)]
    clear_c2: bool,
    /// Bypass the drive cache on rereads.
    #[arg(long, value_name = "true|false", conflicts_with = "clear_defeat_cache")]
    defeat_cache: Option<bool>,
    /// Remove the cache override.
    #[arg(long)]
    clear_defeat_cache: bool,
    /// Allow reads into the lead-in.
    #[arg(
        long,
        value_name = "true|false",
        conflicts_with = "clear_overread_lead_in"
    )]
    overread_lead_in: Option<bool>,
    /// Remove the lead-in override.
    #[arg(long)]
    clear_overread_lead_in: bool,
    /// Allow reads into the lead-out.
    #[arg(
        long,
        value_name = "true|false",
        conflicts_with = "clear_overread_lead_out"
    )]
    overread_lead_out: Option<bool>,
    /// Remove the lead-out override.
    #[arg(long)]
    clear_overread_lead_out: bool,
    /// Limit the drive speed.
    #[arg(long, value_name = "speed", conflicts_with = "clear_speed_limit")]
    speed_limit: Option<u32>,
    /// Remove the speed limit override.
    #[arg(long)]
    clear_speed_limit: bool,
    /// Choose where pregaps go.
    #[arg(long, conflicts_with = "clear_gaps", value_parser = DiscGapMode::parse,
        value_name = "append|prepend|leave-out|single-file")]
    gaps: Option<DiscGapMode>,
    /// Remove the gaps override.
    #[arg(long)]
    clear_gaps: bool,
    /// Choose how the drive reads audio.
    #[arg(long, conflicts_with = "clear_mode", value_parser = DiscRipMode::parse,
        value_name = "secure|test-and-copy|burst")]
    mode: Option<DiscRipMode>,
    /// Remove the mode override.
    #[arg(long)]
    clear_mode: bool,
}

fn patch<T>(value: Option<T>, clear: bool) -> Patch<T> {
    if clear {
        Patch::Clear
    } else {
        value.map_or(Patch::Omit, Patch::Set)
    }
}

impl Profile {
    pub(super) fn change(&self, command_id: CommandId, drive_key: String) -> DiscSetProfileParams {
        let a = &self.overrides;
        DiscSetProfileParams {
            command_id,
            drive_key,
            reset: self.reset.then_some(true),
            read_offset: patch(a.offset, a.clear_offset),
            c2_mode: patch(a.c2, a.clear_c2),
            defeat_cache: patch(a.defeat_cache, a.clear_defeat_cache),
            overread_lead_in: patch(a.overread_lead_in, a.clear_overread_lead_in),
            overread_lead_out: patch(a.overread_lead_out, a.clear_overread_lead_out),
            speed_limit: patch(a.speed_limit, a.clear_speed_limit),
            gap_mode: patch(a.gaps, a.clear_gaps),
            rip_mode: patch(a.mode, a.clear_mode),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct Defaults {
    #[command(flatten)]
    pub server: ServerArgs,
    /// Save new rips under this folder on the hub.
    #[arg(long, value_name = "folder", conflicts_with = "clear_output_dir")]
    output_dir: Option<String>,
    /// Return to the default output folder.
    #[arg(long)]
    clear_output_dir: bool,
    /// Choose how the drive reads audio.
    #[arg(long, value_parser = DiscRipMode::parse, value_name = "secure|test-and-copy|burst")]
    mode: Option<DiscRipMode>,
    /// Choose the audio file format.
    #[arg(long, value_parser = DiscOutputFormat::parse, value_name = "flac|wav")]
    format: Option<DiscOutputFormat>,
    /// Set FLAC compression effort.
    #[arg(long, value_parser = DiscFlacCompression::parse, value_name = "fast|standard|best")]
    compression: Option<DiscFlacCompression>,
    /// Choose where pregaps go.
    #[arg(long, value_parser = DiscGapMode::parse,
        value_name = "append|prepend|leave-out|single-file")]
    gaps: Option<DiscGapMode>,
    /// Calculate ReplayGain.
    #[arg(long, value_name = "true|false")]
    replaygain: Option<bool>,
    /// Apply de-emphasis to flagged tracks.
    #[arg(long, value_name = "true|false")]
    deemphasize: Option<bool>,
    /// Write a cue sheet.
    #[arg(long, value_name = "true|false")]
    cue: Option<bool>,
    /// Write a rip log.
    #[arg(long, value_name = "true|false")]
    log: Option<bool>,
    /// Require the drive to read the edges of the disc.
    #[arg(long, value_name = "true|false")]
    strict_edges: Option<bool>,
    /// Look up discs automatically.
    #[arg(long, value_name = "true|false")]
    auto_lookup: Option<bool>,
    /// Eject after ripping.
    #[arg(long, value_name = "true|false")]
    eject: Option<bool>,
    /// Set the template for naming output files.
    #[arg(long, value_name = "template")]
    naming_template: Option<String>,
}

impl Defaults {
    pub(super) fn changes(&self) -> SetRippingSettingsParams {
        SetRippingSettingsParams {
            output_dir: patch(self.output_dir.clone(), self.clear_output_dir),
            rip_mode: self.mode,
            output_format: self.format,
            flac_compression: self.compression,
            gap_mode: self.gaps,
            compute_replaygain: self.replaygain,
            deemphasize: self.deemphasize,
            write_cue: self.cue,
            write_log: self.log,
            strict_edges: self.strict_edges,
            auto_lookup: self.auto_lookup,
            eject_after_rip: self.eject,
            naming_template: self.naming_template.clone(),
        }
    }
}
