//! `ritornel-server invent`: developer-only, and not in the help. Fills the
//! library on a data directory with an invented one, for developing and
//! measuring before there is a scan of real music.
//!
//! ```text
//! ritornel-server invent --data-dir <dir> --root <dir> --albums <n>
//!                        [--seed <n>] [--cover-min <px>] [--cover-max <px>]
//!                        [--showcase] [--plays <n> [--years <n>] [--zone <zone>]]
//!                        [--now <ms>]
//! ```
//!
//! `--showcase` adds, after the drawn records, a small library made by hand
//! for judging an artist's page and an album's. `--plays` then invents a
//! listening history of that many plays over `--years` (18 by default), of
//! the library's music and of strangers', imported as a Last.fm account
//! named `invented` would be: see `ritornel_engine::invent::invent_plays`.
//! Its plays are dated in `--zone`, or in this machine's zone. `--now` takes
//! another moment for the present, so that the same library can be made again.
//!
//! It takes the data directory's lock, as `serve` does, so it runs while no
//! server does. It fills a new data directory only: one that has a
//! `server.db` or a `library.db`, or the write-ahead log of either, is
//! refused once the lock is held and before anything else there is
//! touched, so that a data directory named by mistake, or the default one
//! when `--data-dir` is left out, is never migrated, written, tidied or
//! mixed with invented records and plays. The new server is given a
//! library first, as `library.create` would. The covers are written under
//! `--root`, which is recorded as the root named `invented`; nothing else is
//! written there. The same seed makes the same library. See
//! `ritornel_engine::invent`.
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
use crate::{Env, Error, credential};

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
    /// The moment taken for the present, in milliseconds since 1970.
    #[arg(long)]
    now: Option<i64>,
}

fn failed(doing: &'static str, path: &std::path::Path, why: impl std::fmt::Display) -> Error {
    Error::Io {
        doing,
        path: path.to_owned(),
        source: std::io::Error::other(why.to_string()),
    }
}

/// Refuses a data directory that already holds a server or a library: a
/// `server.db` or `library.db`, or the write-ahead log of either. Anything
/// by those names counts, a link to nowhere included: only a name that is
/// not there at all is new. Nothing is opened to find out, so nothing there
/// is migrated or written.
fn refuse_unless_new(dir: &DataDir) -> Result<(), Error> {
    for database in [dir.server_db(), dir.library_db()] {
        let mut log = database.clone().into_os_string();
        log.push("-wal");
        for file in [database, PathBuf::from(log)] {
            let held = match std::fs::symlink_metadata(&file) {
                Ok(_) => true,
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
    let root = data_dir::resolve(args.data_dir.as_deref(), env)?;
    let held = HeldDir::take_if(root, refuse_unless_new)?;
    let dir = held.dir();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let entropy: Arc<dyn Entropy> = Arc::new(OsEntropy);
    let servers = ServerStore::open(&dir.server_db(), Arc::clone(&clock), Arc::clone(&entropy))?;
    let (identity, issued) = servers.ensure_identity(crate::server::DEFAULT_NAME)?;
    credential::ensure(&servers, &dir.credential(), issued)?;
    // The directory is new, so it has no library yet.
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
    let plan = Plan {
        albums: args.albums,
        seed: args.seed,
        root: args.root.clone(),
        now_ms: args.now.unwrap_or_else(|| clock.now_ms()),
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
            zone_name: zone,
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
            now: None,
        }
    }

    /// A file's mode on Unix, where taking a data directory would close its
    /// databases to others. Elsewhere there is none to change.
    #[cfg(unix)]
    fn mode(metadata: &std::fs::Metadata) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode()
    }

    #[cfg(not(unix))]
    fn mode(_: &std::fs::Metadata) -> u32 {
        0
    }

    /// Every entry of `dir` but its lock file: its name, what a file holds
    /// or where a link points, and its mode.
    fn entries(dir: &std::path::Path) -> Vec<(String, Option<Vec<u8>>, u32)> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.file_name() != Some(ritornel_contract::local::SERVER_LOCK.as_ref()))
            .map(|path| {
                let metadata = std::fs::symlink_metadata(&path).unwrap();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                let held = if metadata.is_symlink() {
                    let target = std::fs::read_link(&path).unwrap();
                    Some(target.to_string_lossy().into_owned().into_bytes())
                } else {
                    metadata.is_file().then(|| std::fs::read(&path).unwrap())
                };
                (name, held, mode(&metadata))
            })
            .collect();
        entries.sort();
        entries
    }

    #[test]
    fn refuses_data_dir_holding_a_server_or_library_and_leaves_it_alone() {
        for held in ["server.db", "library.db", "server.db-wal", "library.db-wal"] {
            let scratch = Scratch::new();
            // What a server that stopped uncleanly leaves, which taking a
            // directory to serve would remove, and a database whose mode
            // taking it would tighten.
            for name in [held, "server.json", "preparing.json"] {
                std::fs::write(scratch.path().join(name), b"not touched").unwrap();
            }
            let before = entries(scratch.path());
            let mut out = Vec::new();
            let error = run(&args(scratch.path()), &env(&[]), &mut out).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("invent fills only a new data directory"),
                "{held}: {error}"
            );
            // No `logs/`, no new database, nothing removed, nothing closed.
            assert_eq!(entries(scratch.path()), before, "{held}");
            assert!(out.is_empty(), "{held}");
        }
    }

    /// A link to nowhere by a database's name is refused too: a check that
    /// followed it would take the name as free and go on to tidy the
    /// directory.
    #[cfg(unix)]
    #[test]
    fn refuses_data_dir_with_a_dangling_link_by_a_database_name() {
        for held in ["server.db", "library.db", "server.db-wal", "library.db-wal"] {
            let scratch = Scratch::new();
            std::os::unix::fs::symlink("nowhere", scratch.path().join(held)).unwrap();
            for name in ["server.json", "preparing.json"] {
                std::fs::write(scratch.path().join(name), b"not touched").unwrap();
            }
            let before = entries(scratch.path());
            let mut out = Vec::new();
            let error = run(&args(scratch.path()), &env(&[]), &mut out).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("invent fills only a new data directory"),
                "{held}: {error}"
            );
            assert_eq!(entries(scratch.path()), before, "{held}");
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
