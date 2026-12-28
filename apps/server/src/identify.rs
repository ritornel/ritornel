//! `ritornel-server identify`: developer-only, and in no shipped build. Tries
//! to identify every release of a library at MusicBrainz, and says what came
//! of each, so that a test run can score identification without a server that
//! keeps what it finds.
//!
//! ```text
//! ritornel-server identify --data-dir <dir>
//! ```
//!
//! It decides as a hub does by itself (`identifying.rs`), by the
//! policy in the directory's `config.toml`, whether or not online lookups are
//! on there. It takes the data directory's lock, as `serve` does, so it runs
//! while no server does. It changes nothing in the library. What it writes
//! beside it is the lock file, and the `-shm` index that SQLite needs to read
//! a database left with a pending log. Each run asks MusicBrainz again, at the
//! pace of work nobody waits for. What it sends is disc IDs, tables of
//! contents, the release IDs that files are tagged with, and the names of albums
//! and their artists.
//!
//! Each release of the library gives one line of JSON, so that none is missing unseen:
//!
//! ```json
//! {"release":"…","step":"disc_id","outcome":"attached","reason":null,
//!  "album":{"scheme":"musicbrainz:release-group","value":"…"},
//!  "edition":{"scheme":"musicbrainz:release","value":"…"}}
//! ```
//!
//! `outcome` is `attached`, `suggested` (a match that is left to the
//! listener), `tie`, `nothing`, `failed` when MusicBrainz gave no answer, or `skipped`
//! where a track has no file that is there (`missing_files`), as nothing is looked up
//! then. `reason` is why for the last three. A match is `suggested` for the reason
//! `incomplete_answer` when another that may be as good was not looked at, and
//! without a reason when the policy says to. Of `nothing`, `no_candidate` means
//! that MusicBrainz was asked and named no release, and `no_evidence` that
//! there was nothing to ask by. `step` is the step of the policy that decided
//! or failed, or null without evidence. See docs/internals/identification.md.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Args;
use ritornel_contract::ReleaseId;
use ritornel_engine::identification::{Failed, Identifier, Releases, StoredDecision};
use ritornel_musicbrainz::MusicBrainz;
use serde::Serialize;

use crate::config::{self, Flags};
use crate::data_dir::{self, HeldDir};
use crate::providers::services_over;
use crate::{Env, Error};

/// The arguments of `ritornel-server identify`. The data directory has no
/// default, so that nobody's own library is asked about by mistake.
#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct IdentifyArgs {
    #[arg(long)]
    data_dir: PathBuf,
}

/// What came of one release.
#[derive(Debug, Serialize)]
struct Line {
    release: ReleaseId,
    step: Option<String>,
    outcome: &'static str,
    reason: Option<String>,
    album: Option<Identifier>,
    edition: Option<Identifier>,
}

/// Identifies every release in the library on the data directory, and says
/// what came of each on `out`.
pub(crate) fn run(args: &IdentifyArgs, env: Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let held = HeldDir::take_existing(data_dir::resolve(Some(&args.data_dir), env)?)?;
    let releases = Releases::open(&held.dir().library_db()).map_err(Error::Library)?;
    let settings = config::load(held.dir().root(), &Flags::default(), env)?;
    let policy = Arc::new(settings.identification.policy()?);
    if !settings.lookups.musicbrainz {
        return Err(other(&"MusicBrainz is off in config.toml"));
    }
    let musicbrainz = MusicBrainz::new(&settings.musicbrainz).map_err(|error| other(&error))?;
    let (_, online) = services_over(musicbrainz, policy);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Runtime)?;
    for release in releases.ids() {
        let Some(evidence) = releases.evidence(release) else {
            continue;
        };
        let line = match runtime.block_on(online.identify(
            &evidence,
            &mut Vec::new(),
            ritornel_source::Priority::Background,
        )) {
            Ok(Ok(decision)) => Line::of(release.into(), decision),
            Err(error) => return Err(Error::Library(error)),
            Ok(Err(Failed { step, error })) => Line {
                release: release.into(),
                step: Some(step.to_owned()),
                outcome: "failed",
                reason: Some(error.to_string()),
                album: None,
                edition: None,
            },
        };
        line.write(out)?;
    }
    for release in releases.incomplete() {
        let line = Line {
            release: release.into(),
            step: None,
            outcome: "skipped",
            reason: Some("missing_files".to_owned()),
            album: None,
            edition: None,
        };
        line.write(out)?;
    }
    Ok(())
}

impl Line {
    fn write(&self, out: &mut dyn Write) -> Result<(), Error> {
        let text = serde_json::to_string(self).map_err(|error| other(&error))?;
        writeln!(out, "{text}").map_err(Error::Output)
    }

    fn of(release: ReleaseId, decision: StoredDecision) -> Self {
        let ids = decision.matched.map(|of| (of.album, of.edition));
        let (album, edition) = ids.unwrap_or_default();
        Self {
            release,
            step: decision.step,
            outcome: decision.outcome.as_str(),
            reason: decision.reason,
            album,
            edition,
        }
    }
}

/// A failure that nothing in the data directory caused.
fn other(error: &dyn std::fmt::Display) -> Error {
    Error::Runtime(std::io::Error::other(error.to_string()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ritornel_engine::SystemClock;
    use ritornel_musicbrainz::fake::FakeMusicBrainz;
    use serde_json::{Value, json};

    use super::*;
    use crate::dispatch::corrections::tests::{
        DISC, aiff, fitting_reply as reply, scanned, write_disc_as,
    };
    use crate::testing::{Scratch, env};

    /// A data directory whose library is the invented disc and its log, as
    /// each of these albums.
    fn library(albums: &[&str]) -> (Scratch, PathBuf) {
        let scratch = Scratch::new();
        for album in albums {
            write_disc_as(&scratch.path().join("music").join(album), album);
        }
        let (core, scratch, session) = scanned(scratch, None, Arc::new(SystemClock));
        drop((core, session));
        let data = scratch.path().join("data");
        (scratch, data)
    }

    /// Runs the command as the program does, against `fake`.
    fn identified(data: &std::path::Path, fake: &FakeMusicBrainz) -> Vec<Value> {
        let config = format!(
            "[musicbrainz]\nurl = \"{}\"\npace_ms = 0\n",
            fake.base_url()
        );
        std::fs::write(data.join("config.toml"), config).unwrap();
        let args = ["identify", "--data-dir", data.to_str().unwrap()];
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = crate::run(args.map(Into::into), &env(&[]), &mut out, &mut err);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        let lines = std::str::from_utf8(&out).unwrap().lines();
        lines
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The only line, without the release's ID, which is drawn at random.
    fn only(mut lines: Vec<Value>) -> Value {
        assert_eq!(lines.len(), 1, "{lines:?}");
        let mut line = lines.remove(0);
        let release = line.as_object_mut().unwrap().remove("release").unwrap();
        assert!(
            release.as_str().unwrap().starts_with("release_"),
            "{release}"
        );
        line
    }

    #[test]
    fn each_release_is_one_line() {
        let (_scratch, data) = library(&["Tin Weather"]);
        let fake = FakeMusicBrainz::start();
        fake.reply(DISC, 200, &reply().to_string());
        let before = std::fs::read(data.join("library.db")).unwrap();
        assert_eq!(
            only(identified(&data, &fake)),
            json!({
                "step": "disc_id", "outcome": "attached", "reason": null,
                "album": {"scheme": "musicbrainz:release-group",
                          "value": "00000000-0000-4000-8000-0000000000b1"},
                "edition": {"scheme": "musicbrainz:release",
                            "value": "00000000-0000-4000-8000-0000000000c1"},
            })
        );
        assert_eq!(std::fs::read(data.join("library.db")).unwrap(), before);
        // It lets the directory go again.
        HeldDir::take_existing(data).unwrap();
    }

    #[test]
    fn every_release_has_its_line() {
        let (_scratch, data) = library(&["Tin Weather", "Copper Hours", "Quarry Road"]);
        let fake = FakeMusicBrainz::start();
        // Two pressings of one album.
        let mut pressings = reply();
        let mut other = pressings["releases"][0].clone();
        other["id"] = json!("00000000-0000-4000-8000-0000000000c3");
        pressings["releases"].as_array_mut().unwrap().push(other);
        fake.reply(DISC, 200, &pressings.to_string());
        let lines = identified(&data, &fake);
        let mut said: Vec<_> = lines
            .iter()
            .map(|line| (line["outcome"].to_string(), &line["reason"]))
            .collect();
        said.sort_by(|a, b| a.0.cmp(&b.0));
        let album = json!("album");
        let attached = ("\"attached\"".to_owned(), &Value::Null);
        let nothing = ("\"nothing\"".to_owned(), &album);
        assert_eq!(said, [attached, nothing.clone(), nothing]);
        let releases: std::collections::HashSet<_> = lines
            .iter()
            .map(|line| line["release"].to_string())
            .collect();
        assert_eq!(releases.len(), 3);
    }

    /// Nothing is looked up for it, and a run that counts its lines sees that.
    #[test]
    fn release_that_misses_a_file_has_its_line() {
        let (_scratch, data) = library(&["Tin Weather", "Copper Hours"]);
        let db = rusqlite::Connection::open(data.join("library.db")).unwrap();
        let missing = "UPDATE source_item SET missing_since_ms = 1
             WHERE id = (SELECT min(source_item_id) FROM placement)";
        assert_eq!(db.execute(missing, []).unwrap(), 1);
        drop(db);
        let fake = FakeMusicBrainz::start();
        fake.reply(DISC, 200, &reply().to_string());
        let lines = identified(&data, &fake);
        let said: Vec<_> = lines
            .iter()
            .map(|line| (line["outcome"] == "skipped", &line["reason"]))
            .collect();
        assert_eq!(said.len(), 2);
        assert!(!said[0].0);
        assert_eq!(said[1], (true, &json!("missing_files")));
    }

    #[test]
    fn line_says_what_kept_a_release_from_an_album() {
        let (_scratch, data) = library(&["Tin Weather"]);
        let fake = FakeMusicBrainz::start();
        let said = |step: &str, outcome: &str, reason: Value| {
            json!({"step": step, "outcome": outcome, "reason": reason, "album": null,
                   "edition": null})
        };
        let none = json!({"release-count": 0, "release-offset": 0, "releases": []});
        fake.reply("-", 200, &none.to_string());
        // An empty name search adds nothing to the earlier TOC result.
        let unknown = said("toc", "nothing", json!("no_candidate"));
        assert_eq!(only(identified(&data, &fake)), unknown);
        assert!(fake.seen().last().unwrap().path.contains("?query="));

        let mut tie = reply();
        let mut other = tie["releases"][0].clone();
        other["id"] = json!("00000000-0000-4000-8000-0000000000c3");
        other["release-group"]["id"] = json!("00000000-0000-4000-8000-0000000000b2");
        tie["releases"].as_array_mut().unwrap().push(other);
        fake.reply(DISC, 200, &tie.to_string());
        let tie = said("disc_id", "tie", Value::Null);
        assert_eq!(only(identified(&data, &fake)), tie);

        fake.reply(DISC, 400, "bad");
        let failed = only(identified(&data, &fake));
        assert_eq!(
            (&failed["step"], &failed["outcome"]),
            (&json!("disc_id"), &json!("failed"))
        );
        assert_eq!(
            failed["reason"],
            "MusicBrainz will not take this request (400)"
        );
    }

    #[test]
    fn log_in_another_order_than_the_files_is_not_asked_about() {
        let scratch = Scratch::new();
        let folder = scratch.path().join("music/Tin Weather");
        std::fs::create_dir_all(&folder).unwrap();
        // Without numbers, the library has the files by name.
        for (seed, (name, sectors)) in (1..).zip([("a", 75), ("b", 120), ("c", 90)]) {
            let tags = [
                ("TIT2", name),
                ("TPE1", "Moss Arcade"),
                ("TALB", "Tin Weather"),
            ];
            let bytes = aiff(sectors, seed, &tags);
            std::fs::write(folder.join(name).with_extension("aiff"), bytes).unwrap();
        }
        let log = "Exact Audio Copy\n 1 | 0:00.00 | 0:01.00 | 0 | 74\n \
                   2 | 0:01.00 | 0:01.15 | 75 | 164\n 3 | 0:02.15 | 0:01.45 | 165 | 284\n";
        std::fs::write(folder.join("rip.log"), log).unwrap();
        let (core, scratch, session) = scanned(scratch, None, Arc::new(SystemClock));
        drop((core, session));
        let fake = FakeMusicBrainz::start();
        let line = only(identified(&scratch.path().join("data"), &fake));
        assert_eq!(
            (&line["step"], &line["reason"]),
            (&json!("search"), &json!("no_candidate"))
        );
        // Its names are all there is to ask by.
        let [seen] = &fake.seen()[..] else {
            panic!("not one request");
        };
        let query = "query=release%3A%22Tin+Weather%22+AND+artist%3A%22Moss+Arcade%22";
        assert!(seen.path.contains(query), "{seen:?}");
    }

    #[test]
    fn match_in_an_answer_that_was_cut_off_says_so() {
        let (_scratch, data) = library(&["Tin Weather"]);
        let fake = FakeMusicBrainz::start();
        let one = &reply()["releases"][0];
        let pressings = (0..25).map(|number| {
            let mut release = one.clone();
            release["id"] = json!(format!("{number:08}-0000-4000-8000-0000000000c1"));
            release
        });
        let pressings: Vec<Value> = pressings.collect();
        let close = json!({"release-count": 25, "release-offset": 0, "releases": pressings});
        fake.reply("-", 200, &close.to_string());
        // The full page calls for a probe. Its reply exceeds the remaining
        // share of the 16 MiB allowance, leaving the first page incomplete.
        let end = json!({"release-count": 25, "release-offset": 25, "releases": []});
        let end = end.to_string();
        let mut padded = " ".repeat(16 * 1024 * 1024 - end.len());
        padded.push_str(&end);
        fake.reply_page("-", 25, 200, &padded);
        let line = only(identified(&data, &fake));
        assert_eq!(
            (&line["step"], &line["outcome"]),
            (&json!("toc"), &json!("suggested"))
        );
        assert_eq!(line["reason"], "incomplete_answer");
        assert_eq!(
            line["album"]["value"],
            "00000000-0000-4000-8000-0000000000b1"
        );
    }

    #[test]
    fn release_without_a_log_is_searched_for_by_name() {
        let scratch = Scratch::new();
        let folder = scratch.path().join("music/Tin Weather");
        write_disc_as(&folder, "Tin Weather");
        std::fs::remove_file(folder.join("Tin Weather.log")).unwrap();
        let (core, scratch, session) = scanned(scratch, None, Arc::new(SystemClock));
        drop((core, session));
        let fake = FakeMusicBrainz::start();
        let line = only(identified(&scratch.path().join("data"), &fake));
        assert_eq!(
            (&line["step"], &line["reason"]),
            (&json!("search"), &json!("no_candidate"))
        );
        // Its names are all there is to ask by.
        let [seen] = &fake.seen()[..] else {
            panic!("not one request");
        };
        let query = "query=release%3A%22Tin+Weather%22+AND+artist%3A%22Moss+Arcade%22";
        assert!(seen.path.contains(query), "{seen:?}");
    }

    #[test]
    fn data_directory_is_named_and_not_in_use() {
        let run = |line: &[&str]| {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let args = line.iter().map(Into::into);
            let code = crate::run(args, &env(&[]), &mut out, &mut err);
            (code, String::from_utf8(err).unwrap())
        };
        assert_eq!(run(&["identify"]).0, crate::EXIT_USAGE);
        let scratch = Scratch::new();
        let data = scratch.path().to_str().unwrap();
        let line = ["identify", "--data-dir", data];
        let (code, err) = run(&line);
        assert_eq!(code, crate::EXIT_FAILED);
        assert!(err.contains("library.db"), "{err}");
        assert!(!scratch.path().join("library.db").exists());
        let _held = HeldDir::take_existing(scratch.path().to_owned()).unwrap();
        assert_eq!(run(&line).0, crate::EXIT_IN_USE);
    }

    #[test]
    fn help_says_what_it_is_for() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let args = ["identify", "--help"].map(Into::into);
        assert_eq!(crate::run(args, &env(&[]), &mut out, &mut err), 0);
        let help = String::from_utf8(out).unwrap();
        assert!(
            help.contains("ritornel-server identify --data-dir <dir>"),
            "{help}"
        );
        assert!(help.contains("It keeps nothing"), "{help}");
        // And what it writes.
        for written in ["lock file", "-shm"] {
            assert!(help.contains(written), "{written}: {help}");
        }
    }
}
