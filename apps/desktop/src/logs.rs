//! Local process and connection diagnostics, one JSON object per line.
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use jiff::{Timestamp, ToSpan as _, civil::Date, tz::TimeZone};
use ritornel_client::Error;
use ritornel_contract::ErrorCode;
use serde_json::{Value, json};

use crate::platform;

const LOG_BYTES: u64 = 100 * 1024 * 1024;
static LOG: OnceLock<Mutex<Log>> = OnceLock::new();

struct Log {
    dir: PathBuf,
    file: Option<(Date, File)>,
}

impl Log {
    fn write(&mut self, day: Date, record: &str) -> io::Result<()> {
        let file = match self.file.as_mut() {
            Some((date, file)) if *date == day => file,
            _ => {
                let file = open_log(&self.dir, day)?;
                self.file = None;
                if let Err(error) = prune(&self.dir, day) {
                    let _ = writeln!(io::stderr(), "ritornel-gpui: pruning logs: {error}");
                }
                &mut self.file.insert((day, file)).1
            }
        };
        file.write_all(record.as_bytes())
    }
}

fn open_log(dir: &Path, day: Date) -> io::Result<File> {
    platform::create_log_dir(dir)?;
    platform::open_log(&dir.join(format!("desktop.{day}.jsonl")))
}

fn line(stamp: Timestamp, level: &str, message: &str, fields: Value) -> String {
    let mut record = match fields {
        Value::Object(fields) => fields,
        _ => serde_json::Map::new(),
    };
    record.insert("ts".into(), json!(stamp.to_string()));
    record.insert("level".into(), json!(level));
    record.insert("message".into(), json!(message));
    format!("{}\n", Value::Object(record))
}

fn prune(dir: &Path, active: Date) -> io::Result<()> {
    let oldest = active.saturating_sub(13.days());
    let mut bytes = 0u64;
    let mut closed = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(date) = name
            .to_str()
            .and_then(|s| s.strip_prefix("desktop.")?.strip_suffix(".jsonl"))
        else {
            continue;
        };
        let Ok(day) = date.parse::<Date>() else {
            continue;
        };
        if date != day.to_string() || !entry.file_type()?.is_file() {
            continue;
        }
        let size = entry.metadata()?.len();
        bytes = bytes.saturating_add(size);
        if day != active {
            closed.push((day, size, entry.path()));
        }
    }
    closed.sort_unstable();
    for (day, size, path) in closed {
        if day >= oldest && bytes <= LOG_BYTES {
            break;
        }
        fs::remove_file(path)?;
        bytes -= size;
    }
    Ok(())
}

pub(crate) fn init(flag: Option<&Path>) {
    let dir = ritornel_client::local::data_dir(flag, &|name| std::env::var_os(name))
        .ok()
        .map(|data| data.join("logs"));
    if let Some(dir) = &dir {
        let _ = LOG.set(Mutex::new(Log {
            dir: dir.clone(),
            file: None,
        }));
    }
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("unnamed");
        let payload = info.payload_as_str().unwrap_or("non-string panic payload");
        let location = info.location().map(|at| at.to_string());
        let backtrace = std::backtrace::Backtrace::force_capture();
        let _ = writeln!(
            io::stderr(),
            "thread {thread} panicked at {}: {payload}\n{backtrace}",
            location.as_deref().unwrap_or("unknown")
        );
        let stamp = Timestamp::now();
        // A panic can interrupt the logger itself. Append independently.
        if let Some(dir) = &dir
            && let Ok(mut file) = open_log(dir, stamp.to_zoned_datetime(TimeZone::UTC).date())
        {
            let record = line(
                stamp,
                "error",
                "thread panicked",
                json!({
                    "thread": thread, "payload": payload, "location": location,
                    "backtrace": backtrace.to_string(),
                }),
            );
            let _ = file.write_all(record.as_bytes());
        }
    }));
    lifecycle("desktop started");
}

pub(crate) fn lifecycle(message: &'static str) {
    event(
        "info",
        message,
        json!({
            "version": env!("RITORNEL_VERSION_DISPLAY"),
            "commit": env!("RITORNEL_VERSION_COMMIT"),
            "pid": std::process::id()
        }),
    );
}

pub(crate) fn event(level: &'static str, message: &'static str, fields: Value) {
    let mut log = LOG
        .get()
        .map(|log| log.lock().unwrap_or_else(PoisonError::into_inner));
    let stamp = Timestamp::now();
    let record = line(stamp, level, message, fields);
    if let Some(log) = log.as_mut()
        && log
            .write(stamp.to_zoned_datetime(TimeZone::UTC).date(), &record)
            .is_ok()
    {
        return;
    }
    drop(log);
    let _ = io::stderr().write_all(record.as_bytes());
}

/// Report changes of failure reason once while discovery keeps retrying.
pub(crate) fn connection_failure(error: &Error, previous: &mut Option<&'static str>) {
    let reason = match error {
        Error::Start(_) => "server launch failed",
        Error::NotRunning { why, .. } => match why {
            ritornel_client::NotRunning::Starting => "starting",
            ritornel_client::NotRunning::Killed => "server exited",
            ritornel_client::NotRunning::NoServerJson => "no server",
            _ => "server unreachable",
        },
        Error::ContractVersion { .. } => "incompatible contract",
        Error::Call(rpc) => rpc.known_kind().known_str().unwrap_or_default(),
        Error::Protocol(_) => "protocol",
        Error::Refused { .. } => "refused",
        Error::Timeout { .. } => "timed out",
        Error::Transport(_) => "transport",
        _ => "discovery failed",
    };
    if previous.replace(reason) != Some(reason) {
        event("warn", "session unavailable", json!({"reason": reason}));
    }
}

pub(crate) fn server_exit(result: std::io::Result<std::process::ExitStatus>) {
    match result {
        Ok(status) if status.success() => event("info", "server exited cleanly", json!({})),
        Ok(status) => event(
            "warn",
            "server exited unsuccessfully",
            json!({"status": status.to_string()}),
        ),
        Err(error) => event(
            "warn",
            "waiting for server exit failed",
            json!({"kind": error.kind().to_string()}),
        ),
    }
}

fn rpc_code(error: &Error) -> Option<&'static str> {
    match error {
        Error::Call(rpc) => match rpc.known_kind() {
            code @ (ErrorCode::Internal | ErrorCode::Invalid | ErrorCode::IdempotencyMismatch) => {
                code.known_str()
            }
            _ => None,
        },
        Error::Protocol(_) => Some("protocol"),
        _ => None,
    }
}

pub(crate) fn rpc_error(method: &str, error: &Error) {
    if let Some(code) = rpc_code(error) {
        let method =
            ritornel_contract::methods::method(method).map_or("unknown", |known| known.name);
        event(
            "warn",
            "RPC failed",
            json!({"method": method, "code": code}),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_json_and_prunes_only_closed_desktop_files_on_open_and_rollover() -> gpui::Result<()> {
        let scratch = tempfile::tempdir()?;
        let mut log = Log {
            dir: scratch.path().to_owned(),
            file: None,
        };
        for name in [
            "desktop.2026-01-01.jsonl",
            "desktop.2026-01-02.jsonl",
            "server.2026-01-01.jsonl",
            "desktop.2026-02-31.jsonl",
        ] {
            fs::write(scratch.path().join(name), "")?;
        }
        let mut write = |stamp: Timestamp| {
            let record = line(stamp, "warn", "first\nsecond", json!({"count": 2}));
            log.write(stamp.to_zoned_datetime(TimeZone::UTC).date(), &record)
        };
        write("2026-01-15T23:59:59Z".parse()?)?;
        assert!(!scratch.path().join("desktop.2026-01-01.jsonl").exists());
        assert!(scratch.path().join("desktop.2026-01-02.jsonl").exists());
        write("2026-01-16T00:00:00Z".parse()?)?;
        assert!(!scratch.path().join("desktop.2026-01-02.jsonl").exists());
        assert!(scratch.path().join("server.2026-01-01.jsonl").exists());
        assert!(scratch.path().join("desktop.2026-02-31.jsonl").exists());
        let text = fs::read_to_string(scratch.path().join("desktop.2026-01-16.jsonl"))?;
        assert_eq!(text.lines().count(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&text)?,
            json!({"ts":"2026-01-16T00:00:00Z","level":"warn","message":"first\nsecond","count":2})
        );
        Ok(())
    }

    #[test]
    fn size_pressure_keeps_the_active_file() -> gpui::Result<()> {
        let scratch = tempfile::tempdir()?;
        let dir = scratch.path();
        let path = |day| dir.join(format!("desktop.2026-01-{day}.jsonl"));
        for (day, size) in [(13, LOG_BYTES), (14, 1), (15, LOG_BYTES - 1)] {
            File::create(path(day))?.set_len(size)?;
        }
        let active = "2026-01-15".parse()?;
        prune(dir, active)?;
        assert!(!path(13).exists());
        assert!(path(14).exists());
        File::create(path(15))?.set_len(LOG_BYTES + 1)?;
        prune(dir, active)?;
        assert!(!path(14).exists());
        assert!(path(15).exists());
        Ok(())
    }

    #[test]
    #[allow(clippy::panic, reason = "the child process exercises the panic hook")]
    fn a_panic_reaches_the_log_and_stderr() -> gpui::Result<()> {
        const DIR: &str = "RITORNEL_TEST_DESKTOP_PANIC_DIR";
        const MESSAGE: &str = "invented desktop panic";
        if let Some(dir) = std::env::var_os(DIR) {
            init(Some(Path::new(&dir)));
            panic!("{MESSAGE}");
        }
        let scratch = tempfile::tempdir()?;
        let run = |dir: &Path| -> gpui::Result<String> {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "logs::tests::a_panic_reaches_the_log_and_stderr",
                    "--nocapture",
                ])
                .env(DIR, dir)
                .output()?;
            assert!(!output.status.success());
            let stderr = String::from_utf8(output.stderr)?;
            assert!(stderr.contains(MESSAGE));
            Ok(stderr)
        };
        run(scratch.path())?;
        let mut records = Vec::new();
        for entry in fs::read_dir(scratch.path().join("logs"))? {
            let path = entry?.path();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
            }
            let text = fs::read_to_string(path)?;
            for line in text.lines() {
                records.push(serde_json::from_str::<Value>(line)?);
            }
        }
        assert!(
            records
                .iter()
                .any(|r| r["message"] == "desktop started" && r["version"].is_string())
        );
        let panic = records.iter().find(|r| r["payload"] == MESSAGE);
        assert!(panic.is_some());
        for field in ["location", "thread", "backtrace"] {
            assert!(
                panic
                    .and_then(|r| r[field].as_str())
                    .is_some_and(|value| !value.is_empty())
            );
        }
        // Failure to create logs still lets startup and the panic reach stderr.
        let file = scratch.path().join("regular-file");
        File::create(&file)?;
        assert!(run(&file)?.contains("desktop started"));
        Ok(())
    }

    #[test]
    fn rpc_diagnostics_keep_only_unexpected_codes() {
        let call = |code| {
            Error::Call(Box::new(ritornel_contract::RpcError::new(
                code,
                "private reply",
            )))
        };
        assert_eq!(rpc_code(&call(ErrorCode::Internal)), Some("internal"));
        assert_eq!(rpc_code(&call(ErrorCode::Conflict)), None);
        assert_eq!(
            rpc_code(&Error::Protocol("private reply".into())),
            Some("protocol")
        );
    }

    #[test]
    fn rpc_diagnostics_read_newer_codes_by_retryable() {
        let later = |retryable| {
            let mut rpc =
                ritornel_contract::RpcError::new(ErrorCode::parse("quota_spent"), "later");
            rpc.data.retryable = retryable;
            Error::Call(Box::new(rpc))
        };
        assert_eq!(rpc_code(&later(false)), Some("internal"));
        assert_eq!(rpc_code(&later(true)), None);
        let mut previous = None;
        connection_failure(&later(true), &mut previous);
        assert_eq!(previous, Some("unavailable"));
    }
}
