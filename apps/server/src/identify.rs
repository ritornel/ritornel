//! `ritornel-server identify`: developer-only, and in no shipped build. Tries
//! to identify every release of a library at MusicBrainz, and says what came
//! of each, so that a test run can score identification before the server
//! keeps what it finds or does it by itself.
//!
//! ```text
//! ritornel-server identify --data-dir <dir>
//! ```
//!
//! It takes the data directory's lock, as `serve` does, so it runs while no
//! server does. It changes nothing in the library. What it writes beside it is
//! the lock file, and the `-shm` index that SQLite needs to read a database
//! left with a pending log. Each run asks MusicBrainz again, at the pace of
//! work nobody waits for. What it sends is disc IDs, tables of contents and
//! the release IDs that files are tagged with.
//!
//! Each release with files gives one line of JSON:
//!
//! ```json
//! {"release":"…","step":"disc_id","outcome":"attached","reason":null,
//!  "album":{"scheme":"musicbrainz:release-group","value":"…"},
//!  "edition":{"scheme":"musicbrainz:release","value":"…"},"owned":false}
//! ```
//!
//! `outcome` is `attached`, `asked` (a match that is left to the listener),
//! `tie`, `nothing`, or `failed` when MusicBrainz gave no answer, and `reason`
//! is why for the last two. A match is `asked` for the reason
//! `incomplete_answer` when another that may be as good was not looked at, and
//! without a reason when the policy says to. Of `nothing`, `no_candidate` means
//! that MusicBrainz was asked and named no release, and `no_evidence` that
//! there was nothing to ask by. `step` is the step of the policy that decided
//! or failed, or null without evidence. See docs/internals/identification.md.

use std::io::Write;
use std::path::PathBuf;

use clap::Args;
use ritornel_contract::ReleaseId;
use ritornel_engine::identification::{
    Decision, Failed, Identified, Identifier, Match, Policy, Releases, Services, identify,
};
use ritornel_musicbrainz::MusicBrainz;
use serde::Serialize;

use crate::data_dir::{self, HeldDir};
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
    step: Option<&'static str>,
    outcome: &'static str,
    reason: Option<String>,
    album: Option<Identifier>,
    edition: Option<Identifier>,
    owned: bool,
}

/// Identifies every release in the library on the data directory, and says
/// what came of each on `out`.
pub(crate) fn run(args: &IdentifyArgs, env: Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let held = HeldDir::take_existing(data_dir::resolve(Some(&args.data_dir), env)?)?;
    let releases = Releases::open(&held.dir().library_db()).map_err(Error::Library)?;
    let policy = Policy::shipped().map_err(|error| other(&error))?;
    let musicbrainz = MusicBrainz::new(test_url(env).as_deref()).map_err(|error| other(&error))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Runtime)?;
    for release in releases.ids() {
        let Some(evidence) = releases.evidence(release) else {
            continue;
        };
        let services = Services {
            releases: &[&musicbrainz],
            discs: &musicbrainz,
        };
        let found = runtime.block_on(identify(&evidence, &policy, services));
        let mut line = Line {
            release: release.into(),
            step: None,
            outcome: "failed",
            reason: None,
            album: None,
            edition: None,
            owned: false,
        };
        match found {
            Ok(Identified { step, decision }) => {
                line.step = step;
                line.say(decision);
            }
            Err(Failed { step, error }) => {
                line.step = Some(step);
                line.reason = Some(error.to_string());
            }
        }
        let text = serde_json::to_string(&line).map_err(|error| other(&error))?;
        writeln!(out, "{text}").map_err(Error::Output)?;
    }
    Ok(())
}

impl Line {
    fn say(&mut self, decision: Decision) {
        let found = match decision {
            Decision::Attach(found) => {
                self.outcome = "attached";
                found
            }
            Decision::Ask(found) => {
                self.outcome = "asked";
                self.reason = (!found.complete).then(|| "incomplete_answer".to_owned());
                found
            }
            Decision::Tie => {
                self.outcome = "tie";
                return;
            }
            Decision::Nothing(misfit) => {
                self.outcome = "nothing";
                self.reason = Some(misfit.name().to_owned());
                return;
            }
        };
        let Match {
            album,
            edition,
            owned,
            ..
        } = found;
        (self.album, self.edition, self.owned) = (album, Some(edition.id), owned);
    }
}

/// A failure that nothing in the data directory caused.
fn other(error: &dyn std::fmt::Display) -> Error {
    Error::Runtime(std::io::Error::other(error.to_string()))
}

/// Where the tests' MusicBrainz is: a loopback address that every request
/// goes to instead.
#[cfg(any(test, feature = "test-hooks"))]
fn test_url(env: Env<'_>) -> Option<String> {
    env("RITORNEL_TEST_MUSICBRAINZ_URL")?.into_string().ok()
}

#[cfg(not(any(test, feature = "test-hooks")))]
fn test_url(_: Env<'_>) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ritornel_engine::SystemClock;
    use ritornel_musicbrainz::fake::FakeMusicBrainz;
    use serde_json::{Value, json};

    use super::*;
    use crate::dispatch::corrections::tests::{DISC, REPLY, aiff, scanned, write_disc_as};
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

    /// The recorded reply, its tracks titled as the files are.
    fn reply() -> Value {
        let mut reply: Value = serde_json::from_str(REPLY).unwrap();
        for release in reply["releases"].as_array_mut().unwrap() {
            for medium in release["media"].as_array_mut().unwrap() {
                for track in medium["tracks"].as_array_mut().unwrap() {
                    track["title"] = json!("A Song");
                }
            }
        }
        reply
    }

    /// Runs the command as the program does, against `fake`.
    fn identified(data: &std::path::Path, fake: &FakeMusicBrainz) -> Vec<Value> {
        let url = fake.base_url();
        let args = ["identify", "--data-dir", data.to_str().unwrap()];
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = crate::run(
            args.map(Into::into),
            &env(&[("RITORNEL_TEST_MUSICBRAINZ_URL", &url)]),
            &mut out,
            &mut err,
        );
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
                "owned": true,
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
            .map(|line| (line["outcome"].to_string(), &line["reason"], &line["owned"]))
            .collect();
        said.sort_by(|a, b| a.0.cmp(&b.0));
        let (album, no) = (json!("album"), json!(false));
        let attached = ("\"attached\"".to_owned(), &Value::Null, &no);
        let nothing = ("\"nothing\"".to_owned(), &album, &no);
        assert_eq!(said, [attached, nothing.clone(), nothing]);
        let releases: std::collections::HashSet<_> = lines
            .iter()
            .map(|line| line["release"].to_string())
            .collect();
        assert_eq!(releases.len(), 3);
    }

    #[test]
    fn line_says_what_kept_a_release_from_an_album() {
        let (_scratch, data) = library(&["Tin Weather"]);
        let fake = FakeMusicBrainz::start();
        let said = |step: &str, outcome: &str, reason: Value| {
            json!({"step": step, "outcome": outcome, "reason": reason, "album": null,
                   "edition": null, "owned": false})
        };
        let none = json!({"release-count": 0, "release-offset": 0, "releases": []});
        fake.reply("-", 200, &none.to_string());
        let unknown = said("toc", "nothing", json!("no_candidate"));
        assert_eq!(only(identified(&data, &fake)), unknown);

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
            (&Value::Null, &json!("no_evidence"))
        );
        assert!(fake.seen().is_empty());
    }

    #[test]
    fn disc_that_is_not_known_is_looked_up_by_its_toc() {
        let (_scratch, data) = library(&["Tin Weather"]);
        let fake = FakeMusicBrainz::start();
        let releases = reply()["releases"].take();
        let close = json!({"release-count": 2, "release-offset": 0, "releases": releases});
        fake.reply("-", 200, &close.to_string());
        let line = only(identified(&data, &fake));
        assert_eq!(
            (&line["step"], &line["outcome"]),
            (&json!("toc"), &json!("attached"))
        );
        assert_eq!(
            line["edition"]["value"],
            "00000000-0000-4000-8000-0000000000c1"
        );
        assert_eq!(line["owned"], false);
    }

    #[test]
    fn match_in_an_answer_that_was_cut_off_is_asked_about() {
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
        let line = only(identified(&data, &fake));
        assert_eq!(
            (&line["step"], &line["outcome"]),
            (&json!("toc"), &json!("asked"))
        );
        assert_eq!(line["reason"], "incomplete_answer");
        assert_eq!(
            line["album"]["value"],
            "00000000-0000-4000-8000-0000000000b1"
        );
    }

    #[test]
    fn release_without_a_log_has_no_evidence() {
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
            (&Value::Null, &json!("no_evidence"))
        );
        assert!(fake.seen().is_empty());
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
        assert!(
            help.contains("before a server stores what it finds"),
            "{help}"
        );
        // And what it writes.
        for written in ["lock file", "-shm"] {
            assert!(help.contains(written), "{written}: {help}");
        }
    }
}
