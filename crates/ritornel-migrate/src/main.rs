//! `ritornel-migrate`: imports a stopped `v0.1` install's databases into new
//! `v0.2` ones, leaving the old databases as they were.
//!
//! ```text
//! ritornel-migrate satellite --src <v0.1 server.db> --dst <new v0.2 server.db>
//! ritornel-migrate hub --src <v0.1 data folder> --dst <v0.2 data folder>
//! ```

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use ritornel_migrate::Error;
use ritornel_migrate::library_db::import_hub;
use ritornel_migrate::server_db::{V01Server, import_satellite};

const USAGE: &str =
    "usage: ritornel-migrate satellite --src <v0.1 server.db> --dst <new v0.2 server.db>
       ritornel-migrate hub --src <v0.1 data folder> --dst <v0.2 data folder>";

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Nothing is left to do if the terminal is gone, so a failed write is
    // not reported.
    match run(&args) {
        Ok(said) => {
            let _ = write!(std::io::stdout(), "{said}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "ritornel-migrate: {error}");
            ExitCode::FAILURE
        }
    }
}

/// What was imported, as the ledgers say it.
fn run(args: &[OsString]) -> Result<String, Error> {
    let usage = || Error::Refused(USAGE.to_owned());
    let [command, flags @ ..] = args else {
        return Err(usage());
    };
    let (src, dst) = paths(flags).ok_or_else(usage)?;
    match command.to_str() {
        Some("satellite") => Ok(import_satellite(&V01Server::open(&src)?, &dst)?.to_string()),
        Some("hub") => {
            let (library, server) = import_hub(&src, &dst)?;
            Ok(format!("{library}\n{server}"))
        }
        _ => Err(usage()),
    }
}

/// `--src` and `--dst`, each given once, in either order.
fn paths(flags: &[OsString]) -> Option<(PathBuf, PathBuf)> {
    let (mut src, mut dst) = (None, None);
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        let slot = match flag.to_str()? {
            "--src" => &mut src,
            "--dst" => &mut dst,
            _ => return None,
        };
        if slot.replace(PathBuf::from(flags.next()?)).is_some() {
            return None;
        }
    }
    Some((src?, dst?))
}
