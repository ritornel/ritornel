//! `ritornel-server invent`: developer-only, and not in the help. Fills the
//! library on a data directory with an invented one, for developing and
//! measuring before there is a scan of real music.
//!
//! ```text
//! ritornel-server invent --data-dir <dir> --root <dir> --albums <n>
//!                        [--seed <n>] [--cover-min <px>] [--cover-max <px>]
//!                        [--showcase] [--plays <n> [--years <n>] [--zone <zone>]]
//! ```
//!
//! `--showcase` adds, after the drawn records, a small library made by hand
//! for judging an artist's page and an album's. `--plays` then invents a
//! listening history of that many plays over `--years` (18 by default), of
//! the library's music and of strangers', imported as a Last.fm account
//! named `invented` would be: see `ritornel_engine::invent::invent_plays`.
//! Its plays are dated in `--zone`, or in this machine's zone, unless the
//! library has zones already.
//!
//! It takes the data directory's lock, as `serve` does, so it runs while no
//! server does. It fills a new data directory only: one whose `server.db` or
//! `library.db` holds anything is refused before either is opened, so that
//! a data directory named by mistake, or the default one when `--data-dir`
//! is left out, is never migrated, written or mixed with invented records
//! and plays. The new server is given a library first, as `library.create`
//! would. The covers are written under `--root`, which is recorded as the
//! root named `invented`; nothing else is written there. The same seed
//! makes the same library. See `ritornel_engine::invent`.
//!
//! Only a build with the `invent` feature has the command: no shipped one
//! does.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use clap::Args;
use ritornel_engine::invent::{self, Plan, PlaysPlan};
use ritornel_engine::{
    Clock, Entropy, LibraryStore, OsEntropy, ServerStore, SystemClock, WriteRequest,
};
use ritornel_playback::{SystemTimekeeper, Timekeeper};

use crate::data_dir::{self, DataDir, HeldDir};
use crate::{Env, Error, credential, library};

/// The arguments of `ritornel-server invent`.
#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct InventArgs {
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Where the covers are written.
    #[arg(long)]
    root: PathBuf,
    /// How many records.
    #[arg(long)]
    albums: usize,
    /// What the library is made from.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// The smallest side of a cover, in pixels.
    #[arg(long, default_value_t = 600)]
    cover_min: u32,
    /// The largest side of a cover, in pixels.
    #[arg(long, default_value_t = 1500)]
    cover_max: u32,
    /// Adds a small library made by hand, for judging an artist's page and
    /// an album's: see `ritornel_engine::invent::seed_showcase`.
    #[arg(long)]
    showcase: bool,
    /// How many plays of invented history to add.
    #[arg(long, default_value_t = 0)]
    plays: usize,
    /// How many years the invented history runs over.
    #[arg(long, default_value_t = 18)]
    years: u32,
    /// The zone the invented plays are dated in.
    #[arg(long)]
    zone: Option<String>,
}

fn failed(doing: &'static str, path: &std::path::Path, why: impl std::fmt::Display) -> Error {
    Error::Io {
        doing,
        path: path.to_owned(),
        source: std::io::Error::other(why.to_string()),
    }
}

/// Refuses a data directory that already holds a server or a library: a
/// `server.db` or `library.db`, or the write-ahead log of either, with
/// anything in it. Taking the lock leaves an empty `server.db`, so empty
/// files are new. Nothing is opened to find out, so nothing there is
/// migrated or written.
fn refuse_unless_new(dir: &DataDir) -> Result<(), Error> {
    for database in [dir.server_db(), dir.library_db()] {
        let mut log = database.clone().into_os_string();
        log.push("-wal");
        for file in [database, PathBuf::from(log)] {
            let held = match std::fs::metadata(&file) {
                Ok(metadata) => metadata.len() > 0,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(failed("check", &file, error)),
            };
            if held {
                return Err(failed(
                    "invent into",
                    dir.root(),
                    "it already holds a server or a library, and invent fills only a new \
                     data directory: give --data-dir an empty folder",
                ));
            }
        }
    }
    Ok(())
}

/// Invents a library on the data directory, and says how it went on `out`.
pub(crate) fn run(args: &InventArgs, env: Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let held = HeldDir::take(data_dir::resolve(args.data_dir.as_deref(), env)?)?;
    let dir = held.dir();
    refuse_unless_new(dir)?;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let entropy: Arc<dyn Entropy> = Arc::new(OsEntropy);
    let servers = ServerStore::open(&dir.server_db(), Arc::clone(&clock), Arc::clone(&entropy))?;
    let (identity, issued) = servers.ensure_identity(crate::server::DEFAULT_NAME)?;
    credential::ensure(&servers, &dir.credential(), issued)?;
    let (identity, library) = library::open(dir, &servers, identity, &clock, &entropy)?;
    let library = match library {
        Some(library) => library,
        None => {
            let request = WriteRequest {
                method: "invent.create",
                command: None,
                client: None,
            };
            let (library, _) = LibraryStore::create(
                &dir.private_library_db()?,
                &identity,
                request,
                |_| String::new(),
                Arc::clone(&clock),
                Arc::clone(&entropy),
            )
            .map_err(Error::Library)?;
            servers.claim_library(library.library_id())?;
            library
        }
    };
    let plan = Plan {
        albums: args.albums,
        seed: args.seed,
        root: args.root.clone(),
        now_ms: clock.now_ms(),
        cover_sides: (args.cover_min, args.cover_max.max(args.cover_min)),
    };
    let started = Instant::now();
    let invented = invent::seed(&library, &servers, &plan, |done, of| {
        // Progress is for a person watching; there may be none.
        let _ = writeln!(out, "invented {done} of {of} records");
    })
    .map_err(|error| failed("invent", &args.root, error))?;
    if args.showcase {
        let shown = invent::seed_showcase(&library, &servers, &args.root, plan.now_ms)
            .map_err(|error| failed("invent", &args.root, error))?;
        writeln!(
            out,
            "added a showcase of {} artists, {} records and {} tracks",
            shown.artists, shown.groups, shown.tracks
        )
        .map_err(Error::Output)?;
    }
    writeln!(
        out,
        "invented {} artists, {} records ({} releases), {} tracks and {} covers ({} MB) in {:.1} s",
        invented.artists,
        invented.groups,
        invented.releases,
        invented.tracks,
        invented.covers,
        invented.cover_bytes / 1_000_000,
        started.elapsed().as_secs_f64()
    )
    .map_err(Error::Output)?;
    if args.plays > 0 {
        let started = Instant::now();
        let zone = args
            .zone
            .clone()
            .or_else(|| SystemTimekeeper.zone())
            .unwrap_or_else(|| "UTC".to_owned());
        let plan = PlaysPlan {
            plays: args.plays,
            seed: args.seed,
            now_ms: plan.now_ms,
            years: args.years,
            zone,
        };
        let stored = invent::invent_plays(&library, &plan, |done, of| {
            let _ = writeln!(out, "invented {} of {of} plays", done.min(of));
        })
        .map_err(|error| failed("invent", &args.root, error))?;
        writeln!(
            out,
            "invented a history of {stored} plays over {} years in {:.1} s",
            args.years,
            started.elapsed().as_secs_f64()
        )
        .map_err(Error::Output)?;
    }
    library.close().map_err(Error::Library)?;
    servers.close()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, env};

    fn args(data_dir: &std::path::Path) -> InventArgs {
        InventArgs {
            data_dir: Some(data_dir.to_owned()),
            root: data_dir.join("invented"),
            albums: 1,
            seed: 1,
            cover_min: 100,
            cover_max: 140,
            showcase: false,
            plays: 0,
            years: 18,
            zone: None,
        }
    }

    #[test]
    fn refuses_data_dir_holding_a_server_or_library() {
        for held in ["server.db", "library.db", "server.db-wal", "library.db-wal"] {
            let scratch = Scratch::new();
            let database = scratch.path().join(held);
            std::fs::write(&database, b"not touched").unwrap();
            let mut out = Vec::new();
            let error = run(&args(scratch.path()), &env(&[]), &mut out).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("invent fills only a new data directory"),
                "{held}: {error}"
            );
            assert_eq!(std::fs::read(&database).unwrap(), b"not touched", "{held}");
            if !held.starts_with("library.db") {
                assert!(!scratch.path().join("library.db").exists(), "{held}");
            }
            assert!(out.is_empty(), "{held}");
        }
    }

    #[test]
    fn refuses_to_run_twice_on_one_data_dir() {
        let scratch = Scratch::new();
        let mut out = Vec::new();
        run(&args(scratch.path()), &env(&[]), &mut out).unwrap();
        let error = run(&args(scratch.path()), &env(&[]), &mut out).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("invent fills only a new data directory"),
            "{error}"
        );
    }
}
