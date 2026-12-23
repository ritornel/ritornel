//! The command line.
//!
//! ```text
//! ritornel-server serve [--data-dir <dir>] [--listen <address>] [--owned]
//!                       [--log-level <level>] [--output <output>]
//!                       [--backup-dir <dir>] [--name <name>] [--rips-dir <dir>]
//!                       [--cache-budget <size>] [--volume-curve <curve>]
//!                       [--no-volumes] [--no-media-session] [--no-watch]
//!                       [--no-lookups]
//! ritornel-server credential rotate [--data-dir <dir>]
//! ritornel-server service install [--data-dir <dir>]
//! ritornel-server service uninstall | status
//! ritornel-server outbox list | export [--quarantined] [--data-dir <dir>] [--json]
//! ritornel-server outbox discard | retry (<observation-id>... | --quarantined | --all)
//!                        [--data-dir <dir>] [--json]
//! ```
//!
//! clap parses it. The help is [`USAGE`] and the messages are the fixed
//! ones in [`usage`], so nothing a person typed is ever printed back.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;

use clap::builder::NonEmptyStringValueParser;
use clap::error::{ContextKind, ErrorKind};
use clap::{Args, Parser, Subcommand};

use crate::{Env, Error, serve};

const USAGE: &str = "\
The Ritornel server. It owns a data directory and the databases in it.

Usage:
  ritornel-server serve [--data-dir <dir>] [--listen <address>] [--owned]
                        [--log-level <level>] [--output <output>]
                        [--backup-dir <dir>] [--name <name>] [--rips-dir <dir>]
                        [--cache-budget <size>] [--volume-curve <curve>]
                        [--no-volumes] [--no-media-session] [--no-watch]
                        [--no-lookups]
  ritornel-server credential rotate [--data-dir <dir>]
  ritornel-server service install [--data-dir <dir>]
  ritornel-server service uninstall | status
  ritornel-server outbox list [--quarantined] [--data-dir <dir>] [--json]
  ritornel-server outbox export [--quarantined] [--data-dir <dir>]
  ritornel-server outbox discard (<observation-id>... | --quarantined | --all)
                                 [--data-dir <dir>] [--json]
  ritornel-server outbox retry (<observation-id>... | --quarantined | --all)
                               [--data-dir <dir>] [--json]

Commands:
  serve              Run until asked to stop: by SIGINT or SIGTERM, or
                     with --owned by the end of standard input
  credential rotate  Replace the local owner credential while the server is
                     stopped
  service install    Run serve on the data directory in the background,
                     now and at each login, as a launchd user agent on
                     macOS, a systemd user unit on Linux, or a task at
                     sign-in on Windows. The desktop app then uses it and
                     starts no server of its own, and quitting the app
                     leaves it playing. It replaces one installed before
  service uninstall  Stop the background service and remove it
  service status     Say whether it is installed and running
  outbox list        Inspect undelivered listens waiting in server.db
  outbox export      Write undelivered listens as JSON Lines to stdout
  outbox discard     Remove selected listens from the local outbox
  outbox retry       Clear quarantine/backoff on selected listens for retry

Options:
  --data-dir <dir>      Where the server keeps everything it owns, created
                        if it is missing. One server runs on a directory
  --listen <address>    Where to listen: 127.0.0.1 and a port. The default is
                        127.0.0.1:4747, or a port the system picks if that
                        one is taken. A port given here is used or the
                        server does not start, and port 0 asks the system
                        for one. Clients read the port from server.json in
                        the data directory. private and a port, such as
                        private:4747, listens on every interface and takes
                        connections from private networks only, for other
                        machines' servers to link to this one
  --owned               Stop when standard input closes. A program that
                        starts the server holds the other end of that pipe,
                        so the server cannot outlive it
  --log-level <level>   error, warn, info, debug or trace. The default is
                        info
  --output <output>     Where the player plays: default, the system's
                        default output; null, which plays at real-time
                        speed into nothing and makes no sound; or none, for
                        a server with no player. The default is default
                        where this build has an audio output, and none
                        elsewhere. The device is opened when something is
                        first played
  --backup-dir <dir>    The folder backups are written to, outside the data
                        directory: on another disk where there is one. It
                        must already exist. Each backup is a folder of its
                        own in it, taken by `ritornelctl backup` and before
                        a database is migrated. With none named there is no
                        backup, and `ritornelctl status` says so
  --rips-dir <dir>      The folder CDs are ripped into, which the first rip
                        adds to the library. The default is Ritornel Rips in
                        your Music folder
  --name <name>         What this server is called where it is listed, such
                        as the room its speakers are in. Given, it replaces
                        the name the server has stored at every start; the
                        stored name is kept when none is given
  --transcode-workers <n>       Maximum simultaneous encodes or tagged copies (1 to 1024).
                        Defaults to available cores minus one, minimum one
  --transcode-cache-budget <size> Budget for cached transcodes, in MiB or GiB (default 10 GiB)
  --transcode-profiles <json>   JSON object adding to or overriding the built-in profiles
  --cache-budget <size> The most a satellite keeps of the music it pulls
                        from its hub, in MiB or GiB, such as 8 GiB. The
                        oldest goes first once it holds more. The default
                        is 2 GiB
  --volume-curve <curve>
                        How player volume maps to output gain: cubic or
                        log. The default is cubic
  --no-watch            Skip automatic folder watching and rescans for this run
  --no-lookups          Look no album up at MusicBrainz or Discogs by itself in
                        this run, whatever config.toml says. For a server run on a copy
                        of a library, such as one from a backup
  --no-volumes          Leave this machine's mounted players, cards and
                        USB players alone: none is watched, listed or
                        synced to. For a server run beside another on the
                        same machine, such as one on a copy of a library
  --no-media-session    Keep the player out of the system's media session:
                        Now Playing and the media keys on macOS, MPRIS on
                        Linux and the media transport controls on Windows
  -h, --help            Show this help
  -V, --version         Show the version

Environment:
  RITORNEL_DATA_DIR     The data directory, when --data-dir is not given.
                        With neither it is
                        ~/Library/Application Support/Ritornel on macOS,
                        %LOCALAPPDATA%\\Ritornel on Windows, and otherwise
                        $XDG_DATA_HOME/ritornel, which is
                        ~/.local/share/ritornel unless you moved it
  RITORNEL_LISTEN       The listen address, when --listen is not given
  RITORNEL_LOG_LEVEL    The log level, when --log-level is not given
  RITORNEL_BACKUP_DIR   The backup folder, when --backup-dir is not given
  RITORNEL_RIPS_DIR     The folder for rips, when --rips-dir is not given
  RITORNEL_NAME         The server's name, when --name is not given
  RITORNEL_TRANSCODE_WORKERS     Worker count when --transcode-workers is not given
  RITORNEL_TRANSCODE_CACHE_BUDGET  Cache budget when --transcode-cache-budget is not given
  RITORNEL_TRANSCODE_PROFILES    Named profiles when --transcode-profiles is not given
  RITORNEL_CACHE_BUDGET The cache budget, when --cache-budget is not given
  RITORNEL_VOLUME_CURVE The volume curve, when --volume-curve is not given
  RITORNEL_NO_WATCH     1 or true for --no-watch, when it is not given
  RITORNEL_NO_LOOKUPS   1 or true for --no-lookups, when it is not given
  RITORNEL_NO_VOLUMES   1 or true for --no-volumes, when it is not given
  RITORNEL_NO_MEDIA_SESSION
                        1 or true for --no-media-session, when it is not
                        given
  RITORNEL_DISCOGS_TOKEN
                        Your personal access token for Discogs. It can be in
                        the file discogs.token in the data directory instead

A setting is read from its flag, then its environment variable, then
config.toml in the data directory, then its default. The isolation switches
--no-volumes, --no-media-session, --no-watch and --no-lookups apply only to
this run.

A hub looks its albums up at MusicBrainz in the background to find out which
each is. It sends the release IDs in your files' tags, disc IDs, and the track
lengths of discs, and no file name or path. It then asks who made each album,
there and, with a token of yours, at Discogs. To stop all of it, put this in
config.toml and start the server again:

  [lookups]
  enabled = false

Exit codes:
  0    Stopped cleanly
  1    Failed
  2    The command line was wrong
  3    The data directory is in use by another server
";

/// The end of the help in a build with the `identify` command, which no
/// shipped one is.
#[cfg(all(feature = "invent", feature = "musicbrainz"))]
const DEVELOPER_USAGE: &str = "
For developers, and in no shipped build:
  ritornel-server identify --data-dir <dir>
                     Try to identify every release of the library there at
                     MusicBrainz, and print what came of each as a line of
                     JSON, decided as the server's background job does by the
                     policy in config.toml there, whether or not online
                     lookups are on. It keeps nothing, so that a test run can
                     score identification. It runs while no server does, and
                     changes nothing in the library. In the data directory it
                     writes the lock file, and SQLite may make an index (-shm)
                     beside a database with a pending log
";

/// The command line, as clap reads it.
#[derive(Debug, PartialEq, Parser)]
#[command(name = "ritornel-server", version = env!("RITORNEL_VERSION_DISPLAY"), propagate_version = true)]
#[command(disable_help_subcommand = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, PartialEq, Subcommand)]
enum Command {
    /// Boxed: the other commands are far smaller.
    Serve(Box<ServeArgs>),
    #[command(subcommand)]
    Credential(CredentialCommand),
    Service(crate::service::ServiceArgs),
    Outbox(crate::outbox::OutboxArgs),
    /// Developer-only, and not in the help: fills a library with an
    /// invented one. Only a build with the `invent` feature has it. See
    /// `crate::invent`.
    #[cfg(feature = "invent")]
    #[command(hide = true)]
    Invent(crate::invent::InventArgs),
    /// Developer-only: says what identifying each release finds. See
    /// `crate::identify`.
    #[cfg(all(feature = "invent", feature = "musicbrainz"))]
    #[command(hide = true)]
    Identify(crate::identify::IdentifyArgs),
}

#[derive(Debug, PartialEq, Subcommand)]
enum CredentialCommand {
    Rotate {
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
}

/// The arguments of `ritornel-server serve`.
///
/// A token that looks like an option is never the value of one: `--data-dir
/// --owned` is a missing directory and not a directory named `--owned`,
/// which would start a server that no longer stops with its owner. A
/// directory whose name does begin with a hyphen is written `./-name`. An
/// empty value is a missing one too.
#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct ServeArgs {
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
    #[arg(long)]
    pub(crate) owned: bool,
    #[arg(long, value_parser = NonEmptyStringValueParser::new())]
    pub(crate) listen: Option<String>,
    #[arg(long, value_parser = NonEmptyStringValueParser::new())]
    pub(crate) log_level: Option<String>,
    /// Developer-only, and not in the help: writes to an invented library
    /// this many times a second while serving, as a scan would. Only a
    /// build with the `invent` feature has it.
    #[cfg(feature = "invent")]
    #[arg(long, hide = true)]
    pub(crate) invent_churn: Option<u32>,
    #[arg(long, value_parser = ["default", "null", "none"])]
    pub(crate) output: Option<String>,
    #[arg(long, value_parser = NonEmptyStringValueParser::new())]
    pub(crate) backup_dir: Option<String>,
    #[arg(long, value_parser = NonEmptyStringValueParser::new())]
    pub(crate) rips_dir: Option<String>,
    #[arg(long, value_parser = NonEmptyStringValueParser::new())]
    pub(crate) name: Option<String>,
    #[arg(long, value_parser = NonEmptyStringValueParser::new())]
    pub(crate) cache_budget: Option<String>,
    #[arg(long, value_parser = NonEmptyStringValueParser::new())]
    pub(crate) volume_curve: Option<String>,
    #[arg(long)]
    pub(crate) transcode_workers: Option<String>,
    #[arg(long)]
    pub(crate) transcode_cache_budget: Option<String>,
    #[arg(long)]
    pub(crate) transcode_profiles: Option<String>,
    #[arg(long)]
    pub(crate) no_volumes: bool,
    #[arg(long)]
    pub(crate) no_media_session: bool,
    #[arg(long)]
    pub(crate) no_watch: bool,
    #[arg(long)]
    pub(crate) no_lookups: bool,
}

/// What a wrong command line is answered with. The messages are fixed and
/// repeat no argument: clap's own would print back what was typed.
fn usage(error: &clap::Error) -> Error {
    // The context holds the option as this program declares it, never what
    // was typed.
    let option = error
        .get(ContextKind::InvalidArg)
        .map(ToString::to_string)
        .unwrap_or_default();
    Error::Usage(match error.kind() {
        ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand => {
            "unknown argument; try `ritornel-server --help`"
        }
        ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            "expected `ritornel-server serve`, `credential`, `service`, or `outbox`; try `ritornel-server --help`"
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation
            if option.starts_with("--data-dir") =>
        {
            "--data-dir needs a directory"
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation if option.starts_with("--listen") => {
            "--listen needs an address"
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation
            if option.starts_with("--log-level") =>
        {
            "--log-level needs a level"
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation if option.starts_with("--output") => {
            "--output is default, null or none"
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation
            if option.starts_with("--backup-dir") =>
        {
            "--backup-dir needs a folder"
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation
            if option.starts_with("--rips-dir") =>
        {
            "--rips-dir needs a folder"
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation if option.starts_with("--name") => {
            "--name needs a name"
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation
            if option.starts_with("--cache-budget") =>
        {
            "--cache-budget needs a size"
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation
            if option.starts_with("--volume-curve") =>
        {
            "--volume-curve needs a curve"
        }
        _ => "the command line is wrong; try `ritornel-server --help`",
    })
}

/// Parses the arguments after the program name.
fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Cli, clap::Error> {
    Cli::try_parse_from(std::iter::once(OsString::from(env!("CARGO_PKG_NAME"))).chain(args))
}

/// Runs the program and returns its exit code. The ready line, the help and
/// the version go to `out`, and an error to `err`.
///
/// `serve` blocks the thread it is called on until the server stops, and
/// that must be the process's main thread.
pub fn run(
    args: impl IntoIterator<Item = OsString>,
    env: Env<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    match try_run(args, env, out, err) {
        Ok(()) => 0,
        Err(error) => {
            // Nothing useful can be done if the terminal is gone.
            let _ = writeln!(err, "ritornel-server: {error}");
            error.exit_code()
        }
    }
}

fn try_run(
    args: impl IntoIterator<Item = OsString>,
    env: Env<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Error> {
    match parse(args) {
        Ok(Cli {
            command: Command::Serve(args),
        }) => serve::serve(&args, env, out),
        Ok(Cli {
            command: Command::Credential(CredentialCommand::Rotate { data_dir }),
        }) => crate::credential::rotate(data_dir.as_deref(), env, out),
        Ok(Cli {
            command: Command::Service(args),
        }) => crate::service::run(&args, env, out),
        Ok(Cli {
            command: Command::Outbox(args),
        }) => crate::outbox::run(&args, env, out, err),
        #[cfg(feature = "invent")]
        Ok(Cli {
            command: Command::Invent(args),
        }) => crate::invent::run(&args, env, out),
        #[cfg(all(feature = "invent", feature = "musicbrainz"))]
        Ok(Cli {
            command: Command::Identify(args),
        }) => crate::identify::run(&args, env, out),
        // Help wins wherever it is, and it is the same help.
        Err(error) if error.kind() == ErrorKind::DisplayHelp => {
            out.write_all(USAGE.as_bytes()).map_err(Error::Output)?;
            #[cfg(all(feature = "invent", feature = "musicbrainz"))]
            out.write_all(DEVELOPER_USAGE.as_bytes())
                .map_err(Error::Output)?;
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::DisplayVersion => writeln!(
            out,
            "{} {}",
            env!("CARGO_PKG_NAME"),
            env!("RITORNEL_VERSION_DISPLAY")
        )
        .map_err(Error::Output),
        Err(error) => Err(usage(&error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::env;
    use crate::{EXIT_FAILED, EXIT_USAGE};

    fn args(line: &[&str]) -> Vec<OsString> {
        line.iter().map(OsString::from).collect()
    }

    /// Runs the program and returns its exit code, standard output and
    /// standard error.
    fn program(line: &[&str], variables: &[(&str, &str)]) -> (u8, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(args(line), &env(variables), &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn serve_is_parsed_with_its_options_in_any_order() {
        assert_eq!(
            parse(args(&["serve"])).unwrap().command,
            Command::Serve(Box::default())
        );
        let expected = Command::Serve(Box::new(ServeArgs {
            data_dir: Some(PathBuf::from("/srv/ritornel")),
            owned: true,
            listen: Some("127.0.0.1:5000".to_owned()),
            log_level: Some("debug".to_owned()),
            invent_churn: None,
            output: None,
            backup_dir: None,
            rips_dir: None,
            name: Some("Workbench Speakers".to_owned()),
            cache_budget: Some("8 GiB".to_owned()),
            volume_curve: Some("log".to_owned()),
            transcode_workers: None,
            transcode_cache_budget: None,
            transcode_profiles: None,
            no_volumes: true,
            no_media_session: true,
            no_watch: true,
            no_lookups: true,
        }));
        for line in [
            &[
                "serve",
                "--data-dir",
                "/srv/ritornel",
                "--owned",
                "--listen",
                "127.0.0.1:5000",
                "--log-level",
                "debug",
                "--name",
                "Workbench Speakers",
                "--cache-budget",
                "8 GiB",
                "--volume-curve",
                "log",
                "--no-volumes",
                "--no-media-session",
                "--no-watch",
                "--no-lookups",
            ][..],
            &[
                "serve",
                "--log-level",
                "debug",
                "--owned",
                "--data-dir",
                "/srv/ritornel",
                "--name",
                "Workbench Speakers",
                "--cache-budget",
                "8 GiB",
                "--no-media-session",
                "--no-lookups",
                "--no-watch",
                "--volume-curve",
                "log",
                "--no-volumes",
                "--listen",
                "127.0.0.1:5000",
            ],
            &[
                "serve",
                "--log-level=debug",
                "--owned",
                "--data-dir=/srv/ritornel",
                "--listen=127.0.0.1:5000",
                "--name=Workbench Speakers",
                "--cache-budget=8 GiB",
                "--volume-curve=log",
                "--no-volumes",
                "--no-media-session",
                "--no-watch",
                "--no-lookups",
            ],
        ] {
            assert_eq!(parse(args(line)).unwrap().command, expected, "{line:?}");
        }
        assert_eq!(
            parse(args(&["credential", "rotate"])).unwrap().command,
            Command::Credential(CredentialCommand::Rotate { data_dir: None })
        );
        assert_eq!(
            parse(args(&[
                "credential",
                "rotate",
                "--data-dir",
                "/srv/ritornel"
            ]))
            .unwrap()
            .command,
            Command::Credential(CredentialCommand::Rotate {
                data_dir: Some(PathBuf::from("/srv/ritornel")),
            })
        );
    }

    #[test]
    fn a_wrong_command_line_is_refused_with_the_usage_exit_code() {
        for line in [
            &[][..],
            &["credential"],
            &["credential", "rotate", "--data-dir"],
            &["credential", "rotate", "--data-dir", ""],
            &["--owned"],
            &["--data-dir", "/srv/ritornel", "serve"],
            &["serve", "serve"],
            &["serve", "--data-dir"],
            &["serve", "--data-dir", ""],
            &["serve", "--data-dir", "--owned"],
            &["serve", "--data-dir", "-x"],
            &["serve", "--log-level"],
            &["serve", "--log-level", ""],
            &["serve", "--log-level", "--owned"],
            &["serve", "--listen"],
            &["serve", "--listen", ""],
            &["serve", "--listen", "--owned"],
            &["serve", "--owned", "--owned"],
            &["serve", "--no-volumes=1"],
            &["serve", "--port", "4747"],
            &["status"],
            &["help"],
        ] {
            let (code, out, err) = program(line, &[]);
            assert_eq!(code, EXIT_USAGE, "{line:?}");
            assert_eq!(out, "", "{line:?}");
            assert!(err.starts_with("ritornel-server: "), "{line:?}: {err}");
            assert_eq!(err.lines().count(), 1, "{line:?}: {err}");
        }
    }

    #[test]
    fn each_way_of_being_wrong_has_its_own_fixed_message() {
        for (line, message) in [
            (
                &["status"][..],
                "unknown argument; try `ritornel-server --help`",
            ),
            (
                &["serve", "--port", "4747"],
                "unknown argument; try `ritornel-server --help`",
            ),
            (
                &[],
                "expected `ritornel-server serve`, `credential`, `service`, or `outbox`; try `ritornel-server --help`",
            ),
            (&["serve", "--data-dir"], "--data-dir needs a directory"),
            (&["serve", "--data-dir", ""], "--data-dir needs a directory"),
            (
                &["serve", "--data-dir", "--owned"],
                "--data-dir needs a directory",
            ),
            (&["serve", "--listen"], "--listen needs an address"),
            (&["serve", "--listen", ""], "--listen needs an address"),
            (&["serve", "--name", ""], "--name needs a name"),
            (&["serve", "--name", "--owned"], "--name needs a name"),
            (
                &["serve", "--cache-budget", ""],
                "--cache-budget needs a size",
            ),
            (
                &["serve", "--volume-curve", ""],
                "--volume-curve needs a curve",
            ),
            (
                &["serve", "--log-level", "--owned"],
                "--log-level needs a level",
            ),
            (
                &["serve", "--owned", "--owned"],
                "the command line is wrong; try `ritornel-server --help`",
            ),
        ] {
            let (_, _, err) = program(line, &[]);
            assert_eq!(err, format!("ritornel-server: {message}\n"), "{line:?}");
        }
    }

    #[test]
    fn old_cache_size_flag_is_refused() {
        let (code, _, err) = program(&["serve", "--cache-size", "8 GiB"], &[]);
        assert_eq!(code, EXIT_USAGE);
        assert_eq!(
            err,
            "ritornel-server: unknown argument; try `ritornel-server --help`\n"
        );
    }

    #[test]
    fn old_transcode_cache_size_flag_is_refused() {
        let (code, _, err) = program(&["serve", "--transcode-cache-size", "8 GiB"], &[]);
        assert_eq!(code, EXIT_USAGE);
        assert_eq!(
            err,
            "ritornel-server: unknown argument; try `ritornel-server --help`\n"
        );
    }

    #[test]
    fn an_error_message_repeats_no_argument() {
        for line in [
            &["serve", "--tokne", "SENTINEL_ARGUMENT_0001"][..],
            &["serve", "SENTINEL_ARGUMENT_0001"],
            &["SENTINEL_ARGUMENT_0001"],
            &["serve", "--SENTINEL_ARGUMENT_0001"],
            &["serve", "--owned=SENTINEL_ARGUMENT_0001"],
            &["serve", "--data-dir", "-SENTINEL_ARGUMENT_0001"],
        ] {
            let (code, _, err) = program(line, &[]);
            assert_eq!(code, EXIT_USAGE, "{line:?}");
            assert!(!err.contains("SENTINEL"), "{err}");
        }
    }

    #[test]
    fn help_and_version_print_and_succeed() {
        let (code, out, err) = program(&["--help"], &[]);
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.contains("ritornel-server serve"), "{out}");
        assert!(out.contains("3    The data directory is in use"), "{out}");
        // Help wins wherever it is.
        assert_eq!(program(&["serve", "--owned", "-h"], &[]).1, out);

        for line in [&["--version"][..], &["-V"], &["serve", "-V"]] {
            let (code, out, _) = program(line, &[]);
            assert_eq!(code, 0, "{line:?}");
            assert_eq!(
                out,
                concat!("ritornel-server ", env!("RITORNEL_VERSION_DISPLAY"), "\n")
            );
        }
    }

    #[test]
    fn a_bad_setting_stops_the_server_before_it_starts() {
        let scratch = crate::testing::Scratch::new();
        let dir = scratch.path().to_str().unwrap();
        let (code, out, err) = program(&["serve", "--data-dir", dir, "--log-level", "loud"], &[]);
        assert_eq!(code, EXIT_FAILED);
        assert_eq!(out, "");
        assert_eq!(
            err,
            "ritornel-server: --log-level must be error, warn, info, debug or trace\n"
        );
        let (code, out, err) = program(
            &["serve", "--data-dir", dir, "--volume-curve", "linear"],
            &[],
        );
        assert_eq!(code, EXIT_FAILED);
        assert_eq!(out, "");
        assert_eq!(
            err,
            "ritornel-server: --volume-curve must be cubic or log\n"
        );
        // It got as far as the lock and let it go again.
        assert!(!scratch.path().join("server.json").exists());
        crate::HeldDir::take(scratch.path().to_owned()).unwrap();
    }

    #[test]
    fn an_address_beyond_loopback_stops_the_server_before_it_starts() {
        let scratch = crate::testing::Scratch::new();
        let dir = scratch.path().to_str().unwrap();
        let (code, out, err) =
            program(&["serve", "--data-dir", dir, "--listen", "0.0.0.0:80"], &[]);
        assert_eq!(code, EXIT_FAILED);
        assert_eq!(out, "");
        assert_eq!(
            err,
            "ritornel-server: --listen must be 127.0.0.1 and a port, such as 127.0.0.1:4747, \
             or private and a port, such as private:4747: the server listens on loopback or \
             the private network only\n"
        );
        assert!(!scratch.path().join("server.json").exists());
        assert!(!scratch.path().join("server.db-wal").exists());
    }

    #[test]
    fn with_no_data_directory_to_use_it_says_how_to_name_one() {
        let (code, _, err) = program(&["serve"], &[]);
        assert_eq!(code, EXIT_FAILED);
        assert_eq!(
            err,
            "ritornel-server: no data directory: give --data-dir or set RITORNEL_DATA_DIR\n"
        );
    }

    /// Every path under `root`, with each file's SHA-256, where each link
    /// points, and each entry's mode (on Windows, whether it is read-only).
    fn snapshot(root: &std::path::Path) -> Vec<(std::path::PathBuf, Option<String>, u32)> {
        let mut found = Vec::new();
        let mut folders = vec![root.to_owned()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                #[cfg(unix)]
                let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions());
                #[cfg(not(unix))]
                let mode = u32::from(meta.permissions().readonly());
                let digest = if meta.is_dir() {
                    folders.push(path.clone());
                    None
                } else if meta.is_symlink() {
                    Some(std::fs::read_link(&path).unwrap().display().to_string())
                } else {
                    Some(ritornel_engine::backup::sha256_file(&path).unwrap())
                };
                found.push((path, digest, mode));
            }
        }
        found.sort();
        found
    }

    /// Makes `data` hold what a stopped server leaves, has `make` put its
    /// databases there, and starts `serve` on it: it must refuse with an
    /// error that contains `says`, and leave every file it found, in the
    /// data directory and in the backup folder beside it, as it was. Only
    /// the lock file, and the `-shm` index beside a database with a
    /// non-empty `-wal`, may be new or changed.
    fn refuses_unchanged(make: impl FnOnce(&std::path::Path), says: &str) {
        let scratch = tempfile::Builder::new()
            .prefix("ritornel-server-refused-")
            .tempdir()
            .unwrap();
        let (data, backups) = (scratch.path().join("data"), scratch.path().join("backups"));
        for folder in [data.join("backups/old"), data.join("logs"), backups.clone()] {
            std::fs::create_dir_all(folder).unwrap();
        }
        for (name, text) in [
            ("server.json", "left behind"),
            ("preparing.json", "left behind"),
            ("config.toml", "name = \"Den\"\n"),
            ("backups/old/server.db", "an old copy"),
            ("logs/2026-01-01.jsonl", "{}\n"),
        ] {
            std::fs::write(data.join(name), text).unwrap();
        }
        std::fs::write(backups.join("kept"), "an old backup").unwrap();
        make(&data);
        let mut allowed = vec![data.join(ritornel_contract::local::SERVER_LOCK)];
        for (path, ..) in snapshot(scratch.path()) {
            let logged = std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 0);
            if let Some(db) = path.to_str().and_then(|path| path.strip_suffix("-wal"))
                && logged
            {
                allowed.push(format!("{db}-shm").into());
            }
        }
        let kept = |found: Vec<(std::path::PathBuf, Option<String>, u32)>| -> Vec<_> {
            found
                .into_iter()
                .filter(|(path, ..)| !allowed.contains(path))
                .collect()
        };
        let before = kept(snapshot(scratch.path()));

        let (code, out, err) = program(
            &[
                "serve",
                "--data-dir",
                data.to_str().unwrap(),
                "--backup-dir",
                backups.to_str().unwrap(),
                "--listen",
                "127.0.0.1:0",
                "--output",
                "null",
            ],
            &[],
        );
        assert_eq!((code, out.as_str()), (EXIT_FAILED, ""), "{err}");
        assert!(err.contains(says), "{err}");
        assert_eq!(kept(snapshot(scratch.path())), before);
    }

    /// Writes a database at `path` with `sql` committed to its write-ahead
    /// log, and copies it there with its `-wal` and `-shm` while the writer
    /// still holds them, as a server that was killed leaves them.
    fn killed_writer(path: &std::path::Path, sql: &str) {
        let staging = tempfile::Builder::new()
            .prefix("ritornel-server-wal-")
            .tempdir()
            .unwrap();
        let db = rusqlite::Connection::open(staging.path().join("db")).unwrap();
        db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
            .unwrap();
        db.execute_batch(sql).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let to = format!("{}{suffix}", path.display());
            std::fs::copy(staging.path().join(format!("db{suffix}")), to).unwrap();
        }
    }

    /// A ledger with migrations this build never shipped, as another
    /// release writes.
    const LATER_LEDGER: &str = "
        CREATE TABLE schema_migration (version INTEGER PRIMARY KEY, name TEXT NOT NULL,
          checksum BLOB NOT NULL, applied_at_ms INTEGER NOT NULL);
        INSERT INTO schema_migration VALUES
          (1, 'first', zeroblob(32), 1), (2, 'second', zeroblob(32), 2),
          (40, 'later', zeroblob(32), 3);";

    #[test]
    fn serve_refuses_an_unknown_ledger_before_changing_the_data_directory() {
        refuses_unchanged(
            |data| killed_writer(&data.join("server.db"), LATER_LEDGER),
            "server.db: the database is at schema version 40",
        );
    }

    #[test]
    fn serve_refuses_an_unknown_library_ledger_beside_a_current_server_db() {
        refuses_unchanged(
            |data| {
                drop(
                    ritornel_engine::ServerStore::open(
                        &data.join("server.db"),
                        std::sync::Arc::new(ritornel_engine::SystemClock),
                        std::sync::Arc::new(ritornel_engine::OsEntropy),
                    )
                    .unwrap(),
                );
                killed_writer(&data.join("library.db"), LATER_LEDGER);
            },
            "library.db: the database is at schema version 40",
        );
    }

    #[test]
    fn serve_refuses_an_unreadable_ledger_before_changing_the_data_directory() {
        refuses_unchanged(
            |data| {
                let db = rusqlite::Connection::open(data.join("server.db")).unwrap();
                db.execute_batch(
                    "PRAGMA journal_mode = WAL;
                     CREATE TABLE schema_migration (version INTEGER PRIMARY KEY, name TEXT);
                     INSERT INTO schema_migration VALUES (1, 'first');",
                )
                .unwrap();
            },
            "server.db: ",
        );
    }

    /// SQLite puts a database's `-wal` and `-shm` beside the file a link
    /// names, so what is there is left alone too.
    #[cfg(unix)]
    #[test]
    fn serve_refuses_an_unknown_ledger_behind_a_link() {
        refuses_unchanged(
            |data| {
                let elsewhere = data.parent().unwrap().join("elsewhere");
                std::fs::create_dir(&elsewhere).unwrap();
                let db = rusqlite::Connection::open(elsewhere.join("server.db")).unwrap();
                db.execute_batch(&format!("PRAGMA journal_mode = WAL; {LATER_LEDGER}"))
                    .unwrap();
                drop(db);
                std::os::unix::fs::symlink(elsewhere.join("server.db"), data.join("server.db"))
                    .unwrap();
            },
            "server.db: the database is at schema version 40",
        );
    }

    /// A log that cannot be looked at is not taken to be missing: here it
    /// is a link that names itself.
    #[cfg(unix)]
    #[test]
    fn serve_refuses_a_log_it_cannot_inspect() {
        refuses_unchanged(
            |data| {
                killed_writer(&data.join("server.db"), LATER_LEDGER);
                let wal = data.join("server.db-wal");
                std::fs::remove_file(&wal).unwrap();
                std::os::unix::fs::symlink(&wal, &wal).unwrap();
            },
            "server.db: ",
        );
    }
}
