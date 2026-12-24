//! `ritornelctl discs`: the CD drives of the hub's machine, and ripping what
//! is in them. See docs/internals/ripping.md.
//!
//! A rip is the server's, not this program's: it carries on if this program is
//! stopped, and `ritornelctl discs stop` stops it.

use std::io::Write;
use std::time::Duration;

use clap::{Args, Subcommand};
use ritornel_client::Client;
use ritornel_client::contract::methods::{
    DiscsEject, DiscsKeep, DiscsList, DiscsRip, DiscsStop, Method,
};
use ritornel_client::contract::{
    DiscCommandParams, DiscDrive, DiscDriveState, DiscEdition, DiscInDrive, DiscRipParams,
    DiscTrack, DiscTrackState, ErrorCode, NoParams, Receipt, RpcError,
};
use ritornel_client::local;
use tokio::time::Instant;

use crate::cli::{Error, ServerArgs};
use crate::server::{self, safe_text};

/// How long between two looks at a drive.
const LOOK: Duration = Duration::from_millis(500);
/// How long a server has to look at its drives, which it does once it is asked,
/// and then to look up the discs in them.
const IDENTIFY: Duration = Duration::from_secs(45);
/// Letting go of a disc can wait on the system.
const EJECT: Duration = Duration::from_secs(90);
/// What is said while a rip waits for its drive.
const AWAY: &str = "The drive disconnected. Waiting for it to come back.\n";

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum DiscsCommand {
    /// List CD drives and the discs in them.
    List(ServerArgs),
    /// Rip a disc into the library and follow its progress.
    ///
    /// The server continues the rip if this program stops. A rip with
    /// uncertain tracks is held: run this again to read them again.
    Rip(RipArgs),
    /// Stop a rip, or drop one that is held.
    Stop(DriveArgs),
    /// Add a held rip to the library as it is.
    Keep(DriveArgs),
    /// Eject a disc.
    Eject(DriveArgs),
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct DriveArgs {
    /// The drive, by its name or its ID. The one with a disc if not given.
    #[arg(long, value_name = "drive")]
    pub(crate) drive: Option<String>,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct RipArgs {
    /// The release to rip it as, by its MusicBrainz ID. The likeliest if not
    /// given.
    #[arg(long, value_name = "id")]
    pub(crate) edition: Option<String>,
    #[command(flatten)]
    pub(crate) drive: DriveArgs,
}

pub(crate) fn run(
    command: DiscsCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        DiscsCommand::List(args) => {
            let drives = server::ask_for(&args, env, None, async |client| drives(client).await)?;
            server::print(&args, out, &drives, |drives| match drives.as_slice() {
                [] => "No CD drive is attached.\n".to_owned(),
                drives => drives.iter().map(describe).collect(),
            })
        }
        DiscsCommand::Rip(args) => rip(&args, env, out),
        DiscsCommand::Stop(args) => send::<DiscsStop>(&args, env, out, "Stopped.\n"),
        DiscsCommand::Keep(args) => {
            send::<DiscsKeep>(&args, env, out, "The album is being added.\n")
        }
        DiscsCommand::Eject(args) => send::<DiscsEject>(&args, env, out, "Ejected.\n"),
    }
}

fn send<M: Method<Params = DiscCommandParams, Result = Receipt>>(
    args: &DriveArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
    done: &str,
) -> Result<(), Error> {
    let receipt = server::ask_for(&args.server, env, None, async |client| {
        let params = DiscCommandParams {
            drive: find(client, args.drive.as_deref()).await?.drive,
            command_id: ritornel_client::idempotency_key()?.into(),
        };
        client.call_with_timeout::<M>(&params, Some(EJECT)).await
    })?;
    server::print(&args.server, out, &receipt, |_| done.to_owned())
}

/// Every drive as it stands, once the server has looked and knows what is in it.
async fn drives(client: &Client) -> Result<Vec<DiscDrive>, ritornel_client::Error> {
    let began = Instant::now();
    loop {
        let seen = client.call::<DiscsList>(&NoParams {}).await?;
        let identifying = seen
            .drives
            .iter()
            .any(|drive| drive.state == DiscDriveState::Identifying);
        if !(seen.looking || identifying) || began.elapsed() >= IDENTIFY {
            return Ok(seen.drives);
        }
        tokio::time::sleep(LOOK).await;
    }
}

/// The drive that is meant: the one named, or the first with a disc in it.
async fn find(client: &Client, named: Option<&str>) -> Result<DiscDrive, ritornel_client::Error> {
    let drives = drives(client).await?;
    choose(&drives, named).cloned().ok_or_else(|| {
        let missing = RpcError::new(ErrorCode::NotFound, "no such CD drive, or no disc in it");
        ritornel_client::Error::Call(Box::new(missing))
    })
}

fn choose<'a>(drives: &'a [DiscDrive], named: Option<&str>) -> Option<&'a DiscDrive> {
    let Some(named) = named else {
        return drives.iter().find(|drive| drive.disc.is_some());
    };
    drives
        .iter()
        .find(|drive| drive.drive == named || drive.name.eq_ignore_ascii_case(named))
}

fn rip(args: &RipArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let server = &args.drive.server;
    let mut said = Ok(());
    let drive = server::ask_for(server, env, None, async |client| {
        let drive = find(client, args.drive.drive.as_deref()).await?;
        let Some(disc) = &drive.disc else {
            return Ok(drive);
        };
        let params = DiscRipParams {
            command_id: ritornel_client::idempotency_key()?.into(),
            drive: drive.drive.clone(),
            disc_id: disc.disc_id.clone(),
            edition: args.edition.clone(),
        };
        client.call::<DiscsRip>(&params).await?;
        let mut told = Told::default();
        loop {
            tokio::time::sleep(LOOK).await;
            let drives = client.call::<DiscsList>(&NoParams {}).await?.drives;
            let Some(now) = choose(&drives, Some(&drive.drive)).cloned() else {
                return Ok(drive);
            };
            if !server.json && said.is_ok() {
                said = out
                    .write_all(told.of(&now).as_bytes())
                    .and_then(|()| out.flush());
            }
            if !matches!(now.state, DiscDriveState::Ripping | DiscDriveState::Adding) {
                return Ok(now);
            }
        }
    })?;
    said.map_err(Error::Output)?;
    server::print(server, out, &drive, |drive| match drive.state {
        DiscDriveState::Added => "The album is in the library.\n".to_owned(),
        _ => drive
            .problem
            .as_deref()
            .map_or_else(String::new, |problem| format!("{}\n", safe_text(problem))),
    })?;
    match drive.state {
        DiscDriveState::Added => Ok(()),
        DiscDriveState::Held => Err(Error::RipHeld),
        _ => Err(Error::NotRipped),
    }
}

/// What has been said of a rip so far.
#[derive(Debug, Default)]
struct Told {
    away: bool,
    tracks: Vec<DiscTrackState>,
}

impl Told {
    /// What is new since the last look, a line for each thing.
    fn of(&mut self, drive: &DiscDrive) -> String {
        let mut text = String::new();
        if drive.away != self.away {
            text.push_str(if drive.away {
                AWAY
            } else {
                "The drive is back.\n"
            });
        }
        self.away = drive.away;
        let Some(disc) = &drive.disc else { return text };
        let edition = edition(disc);
        self.tracks
            .resize(disc.tracks.len(), DiscTrackState::Waiting);
        for (at, (track, told)) in disc.tracks.iter().zip(&mut self.tracks).enumerate() {
            if let Some(verdict) = verdict(track).filter(|_| track.state != *told) {
                let title = edition.and_then(|edition| edition.titles.get(at));
                text.push_str(&format!(
                    "{:>2}  {}: {verdict}\n",
                    track.number,
                    server::safe_or(title.map(String::as_str), "Unknown title")
                ));
            }
            *told = track.state.clone();
        }
        text
    }
}

fn count(number: u32, of: &str) -> String {
    format!("{number} {of}{}", if number == 1 { "" } else { "s" })
}

/// What came of a track, once that is known.
fn verdict(track: &DiscTrack) -> Option<String> {
    Some(match track.state {
        DiscTrackState::Verified => format!(
            "verified by {}",
            count(track.accurate_rip.max(track.ctdb), "rip")
        ),
        DiscTrackState::Consistent => "matched on a second read".to_owned(),
        DiscTrackState::Repaired => "damaged, and repaired".to_owned(),
        DiscTrackState::Uncertain if track.damaged_duration_ms == 0 => {
            "uncertain, it differs from other rips".to_owned()
        }
        DiscTrackState::Uncertain => {
            format!("uncertain, {} ms unreadable", track.damaged_duration_ms)
        }
        _ => return None,
    })
}

/// The release a disc is taken for.
fn edition(disc: &DiscInDrive) -> Option<&DiscEdition> {
    disc.editions
        .iter()
        .find(|one| Some(&one.mb_release_id) == disc.edition.as_ref())
}

fn describe(drive: &DiscDrive) -> String {
    let mut text = format!(
        "{} ({}): {}\n",
        safe_text(&drive.name),
        safe_text(&drive.drive),
        safe_text(drive.state.as_str())
    );
    if drive.away {
        text.push_str(&format!("  {AWAY}"));
    }
    if let Some(problem) = &drive.problem {
        text.push_str(&format!("  {}\n", safe_text(problem)));
    }
    let Some(disc) = &drive.disc else {
        return text;
    };
    let library = if disc.in_library {
        "in the library"
    } else {
        "not in the library"
    };
    text.push_str(&format!(
        "  {}, {} known, {library}\n",
        count(disc.tracks.len() as u32, "track"),
        count(disc.known_rips, "other rip")
    ));
    if disc.editions.is_empty() {
        text.push_str("  Unknown album\n");
    }
    for one in &disc.editions {
        let chosen = Some(&one.mb_release_id) == disc.edition.as_ref();
        let facts: Vec<String> = [&one.date, &one.country, &one.barcode]
            .into_iter()
            .flatten()
            .map(|fact| safe_text(fact))
            .collect();
        let line = format!(
            "{} {}  {} / {}  {}",
            if chosen { " *" } else { "  " },
            safe_text(&one.mb_release_id),
            safe_text(&one.artist),
            safe_text(&one.title),
            facts.join(", ")
        );
        text.push_str(line.trim_end());
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(id: &str, tracks: &[(DiscTrackState, u64)]) -> DiscDrive {
        let tracks = (1..)
            .zip(tracks)
            .map(|(number, (state, damage))| DiscTrack {
                number,
                duration_ms: 1000,
                read_duration_ms: 0,
                state: state.clone(),
                accurate_rip: 3,
                ctdb: 4,
                damaged_duration_ms: *damage,
            });
        let tracks: Vec<DiscTrack> = tracks.collect();
        DiscDrive {
            drive: id.to_owned(),
            name: "Acme X1".to_owned(),
            state: DiscDriveState::Ripping,
            away: false,
            problem: None,
            loaded: !tracks.is_empty(),
            disc: (!tracks.is_empty()).then(|| DiscInDrive {
                disc_id: "d".to_owned(),
                editions: vec![DiscEdition {
                    mb_release_id: "r".to_owned(),
                    title: "Tides".to_owned(),
                    artist: "Orla Finch".to_owned(),
                    date: Some("2001".to_owned()),
                    country: None,
                    barcode: None,
                    titles: vec!["Low".to_owned(), "High".to_owned()],
                }],
                edition: Some("r".to_owned()),
                in_library: false,
                known_rips: 7,
                has_cover: false,
                tracks,
                phase: None,
                remaining_duration_ms: None,
            }),
        }
    }

    #[test]
    fn drive_with_a_disc_is_chosen_where_none_is_named() {
        let drives = [
            drive("drive-0", &[]),
            drive("drive-1", &[(DiscTrackState::Waiting, 0)]),
        ];
        let chosen = |named| choose(&drives, named).map(|drive| drive.drive.as_str());
        assert_eq!(chosen(None), Some("drive-1"));
        assert_eq!(chosen(Some("drive-0")), Some("drive-0"));
        assert_eq!(chosen(Some("acme x1")), Some("drive-0"));
        assert_eq!(chosen(Some("other")), None);
    }

    #[test]
    fn each_thing_that_comes_of_a_rip_is_said_once() {
        let mut told = Told::default();
        let reading = drive(
            "drive-0",
            &[(DiscTrackState::Reading, 0), (DiscTrackState::Waiting, 0)],
        );
        assert_eq!(told.of(&reading), "");
        let mut done = drive(
            "drive-0",
            &[
                (DiscTrackState::Verified, 0),
                (DiscTrackState::Uncertain, 40),
            ],
        );
        done.away = true;
        assert_eq!(
            told.of(&done),
            "The drive disconnected. Waiting for it to come back.\n \
             1  Low: verified by 4 rips\n 2  High: uncertain, 40 ms unreadable\n"
        );
        assert_eq!(told.of(&done), "");
        done.away = false;
        assert_eq!(told.of(&done), "The drive is back.\n");
    }

    #[test]
    fn list_says_when_a_rip_waits_for_its_drive() {
        let mut drive = drive("drive-0", &[(DiscTrackState::Reading, 0)]);
        drive.away = true;
        let text = describe(&drive);
        let expected = format!("Acme X1 (drive-0): ripping\n  {AWAY}");
        assert!(text.starts_with(&expected), "{text}");
    }

    #[test]
    fn list_marks_the_release_a_disc_is_taken_for() {
        let text = describe(&drive("drive-0", &[(DiscTrackState::Waiting, 0)]));
        assert_eq!(
            text,
            "Acme X1 (drive-0): ripping\n  1 track, 7 other rips known, not in the library\n \
             * r  Orla Finch / Tides  2001\n"
        );
    }
}
