//! Logs: one JSON object a line, in a file a day under `logs/`. Every line
//! carries the boot ID of the run that wrote it. See "Configuration and
//! logging" in docs/internals/server.md.
//!
//! ```text
//! {"ts":"2026-11-15T22:33:02.123Z","level":"info","boot_id":"019a…","target":"ritornel_server::serve","message":"ready","pid":4312}
//! ```
//!
//! Code logs through `tracing`, and this is where those events end up. A
//! secret stays out of a line because its type cannot be printed: the
//! `Debug` of a token or a key is a fixed redaction.

use std::collections::BTreeMap;
use std::fmt::{Debug, Write as _};
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use ritornel_contract::{BootId, LogEntry, LogLevel};
use ritornel_engine::{Clock, Id};
use tracing::field::{Field, Visit};
use tracing::span;
use tracing::{Event, Level, Metadata, Subscriber};

use crate::Error;
use crate::error::io_error;
use crate::platform::{close_to_others, create_owner_only};

/// The keys every line has. A field of an event that uses one of these names
/// is written as `field.<name>`.
const RESERVED: [&str; 5] = ["ts", "level", "boot_id", "target", "message"];

/// Sends every `tracing` event in this process, at `level` or more severe,
/// to the day's file in `dir`.
pub(crate) fn init(
    dir: &Path,
    boot_id: Id,
    level: Level,
    clock: Arc<dyn Clock>,
) -> Result<(), Error> {
    let logger = JsonLines::new(dir, boot_id, level, Arc::clone(&clock))?;
    tracing::subscriber::set_global_default(logger).map_err(|_| Error::LoggerSet)?;
    let dir = dir.to_owned();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("unnamed");
        let payload = info.payload_as_str().unwrap_or("non-string panic payload");
        let location = info.location().map(|at| at.to_string());
        let backtrace = std::backtrace::Backtrace::force_capture();
        let _ = writeln!(
            std::io::stderr(),
            "thread {thread} panicked at {}: {payload}\n{backtrace}",
            location.as_deref().unwrap_or("unknown")
        );
        // The panicking thread may already hold the subscriber's file lock.
        let timestamp = utc(clock.now_ms());
        let path = log_path(&dir, date_of(&timestamp));
        if let Ok(mut file) = open_log(&path) {
            let record = serde_json::json!({
                "ts": timestamp, "level": "error", "boot_id": boot_id.to_string(),
                "target": module_path!(), "message": "thread panicked",
                "thread": thread, "payload": payload, "location": location,
                "backtrace": backtrace.to_string(),
            });
            let _ = file.write_all(format!("{record}\n").as_bytes());
        }
    }));
    Ok(())
}

/// Where `tracing` events are written.
///
/// It keeps no spans: an event's own fields are all a line holds beyond the
/// fixed keys. The IDs of a command, a job and a client join them when those
/// exist.
#[derive(Debug)]
struct JsonLines {
    boot_id: String,
    level: Level,
    clock: Arc<dyn Clock>,
    file: Mutex<DailyFile>,
}

impl JsonLines {
    /// Opens the day's file, so a log that cannot be written stops the
    /// server at its start and not silently some time after it.
    fn new(dir: &Path, boot_id: Id, level: Level, clock: Arc<dyn Clock>) -> Result<Self, Error> {
        let mut file = DailyFile {
            dir: dir.to_owned(),
            open: None,
            failing: false,
        };
        let now_ms = clock.now_ms();
        let today = utc(now_ms);
        let date = date_of(&today);
        let path = log_path(dir, date);
        file.open(date, now_ms).map_err(io_error("open", &path))?;
        Ok(Self {
            boot_id: boot_id.to_string(),
            level,
            clock,
            file: Mutex::new(file),
        })
    }
}

impl Subscriber for JsonLines {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        // In `tracing`, a more severe level compares as less.
        *metadata.level() <= self.level
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(self.level.into())
    }

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields::default();
        event.record(&mut fields);

        let metadata = event.metadata();
        let body = format!(
            "\"level\":{},\"boot_id\":{},\"target\":{},\"message\":{}{}",
            json(&metadata.level().as_str().to_ascii_lowercase()),
            json(&self.boot_id),
            json(metadata.target()),
            json(&fields.message),
            fields.rest,
        );
        // Stamp in write order so a delayed event cannot rotate back into yesterday.
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let now_ms = self.clock.now_ms();
        let timestamp = utc(now_ms);
        let line = format!("{{\"ts\":\"{timestamp}\",{body}}}\n");
        file.write_or_complain(date_of(&timestamp), now_ms, &line);
    }

    // Spans are not kept, so every span is the same one.
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

/// A string as JSON, quoted and escaped.
fn json(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

/// The fields of one event, as the tail of a JSON object.
#[derive(Default)]
struct Fields {
    message: String,
    /// `,"key":value` for each field but the message.
    rest: String,
}

impl Fields {
    fn text(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            value.clone_into(&mut self.message);
        } else {
            self.value(field, &json(value));
        }
    }

    fn value(&mut self, field: &Field, value: &str) {
        let name = field.name();
        let key = if RESERVED.contains(&name) {
            json(&format!("field.{name}"))
        } else {
            json(name)
        };
        // Writing to a String cannot fail.
        let _ = write!(self.rest, ",{key}:{value}");
    }
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.text(field, &format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.text(field, value);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.value(field, &value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.value(field, &value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.value(field, &value.to_string());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        // JSON has no way to write infinity or not-a-number.
        self.value(field, &serde_json::Value::from(value).to_string());
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.text(field, &value.to_string());
    }
}

/// The log file of the current day, in UTC. A line dated another day closes
/// it and opens that day's.
#[derive(Debug)]
struct DailyFile {
    dir: PathBuf,
    open: Option<(String, File)>,
    /// The last line could not be written, and standard error was told.
    failing: bool,
}

fn log_path(dir: &Path, date: &str) -> PathBuf {
    dir.join(format!("server.{date}.jsonl"))
}

/// New and restored logs are private before any line is written.
fn open_log(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    create_owner_only(&mut options);
    let file = options.open(path)?;
    close_to_others(path)?;
    Ok(file)
}

impl DailyFile {
    /// The file for `date`, opened if it is not the one already open.
    fn open(&mut self, date: &str, now_ms: i64) -> std::io::Result<&mut File> {
        let open = match self.open.take() {
            Some(open) if open.0 == date => open,
            // Another day's file, if there was one, is closed here.
            _ => {
                let file = open_log(&log_path(&self.dir, date))?;
                if let Err(error) = prune(&self.dir, date, now_ms) {
                    let _ = writeln!(std::io::stderr(), "ritornel-server: pruning logs: {error}");
                }
                (date.to_owned(), file)
            }
        };
        Ok(&mut self.open.insert(open).1)
    }

    fn write(&mut self, date: &str, now_ms: i64, line: &str) -> std::io::Result<()> {
        // One write a line, so lines stay whole.
        self.open(date, now_ms)?.write_all(line.as_bytes())
    }

    /// Writes the line. A running server has nowhere but standard error to
    /// say that its log is failing, so it says so there, once for each
    /// stretch of failures and not once a line.
    fn write_or_complain(&mut self, date: &str, now_ms: i64, line: &str) {
        match self.write(date, now_ms, line) {
            Ok(()) => self.failing = false,
            Err(_) if self.failing => {}
            Err(error) => {
                self.failing = true;
                let path = log_path(&self.dir, date);
                // If standard error is gone too, nothing is left to tell.
                let _ = writeln!(
                    std::io::stderr(),
                    "ritornel-server: cannot write the log {}: {error}",
                    path.display()
                );
            }
        }
    }
}

const LOG_BYTES: u64 = 100 * 1024 * 1024;
const DAY_MS: i64 = 86_400_000;

/// Count only regular files with the exact name the logger generates.
fn log_day(name: &str) -> Option<i64> {
    let date = name.strip_prefix("server.")?.strip_suffix(".jsonl")?;
    let number = date.replace('-', "").parse().ok()?;
    let day = ritornel_engine::start_of_day_ms(number, "UTC")?;
    (date_of(&utc(day)) == date).then_some(day)
}

fn prune(dir: &Path, active: &str, now_ms: i64) -> std::io::Result<()> {
    let oldest = now_ms.div_euclid(DAY_MS) - 13;
    let mut closed = Vec::new();
    let mut bytes = 0u64;
    let active = format!("server.{active}.jsonl");
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(day) = name.to_str().and_then(log_day) else {
            continue;
        };
        if !entry.file_type()?.is_file() {
            continue;
        }
        let size = entry.metadata()?.len();
        bytes = bytes.saturating_add(size);
        if name != active.as_str() {
            closed.push((day.div_euclid(DAY_MS), size, entry.path()));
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

/// The date of a timestamp from [`utc`]: `2026-11-15`.
fn date_of(timestamp: &str) -> &str {
    timestamp.split_once('T').map_or("", |(date, _)| date)
}

/// Unix milliseconds as UTC, to the millisecond: `2026-11-15T22:33:02.123Z`.
pub(crate) fn utc(ms: i64) -> String {
    let (days, ms_of_day) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (hour, minute) = (ms_of_day / 3_600_000, ms_of_day % 3_600_000 / 60_000);
    let (second, milli) = (ms_of_day % 60_000 / 1_000, ms_of_day % 1_000);

    // Days since 1970-01-01 to a civil date, counting years from 1 March so
    // that a leap day is the last day of its year.
    let days = days + 719_468;
    let (era, day_of_era) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let (month, carry) = if shifted_month < 10 {
        (shifted_month + 3, 0)
    } else {
        (shifted_month - 9, 1)
    };
    let year = year_of_era + era * 400 + carry;

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z")
}

/// Maximum bytes scanned from disk for one `ops.logs` call.
const MAX_TAIL_SCAN_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum estimated payload bytes returned by one `ops.logs` call, keeping
/// responses well below `MAX_MESSAGE_BYTES`.
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

/// Chunk size used when reading log files backwards from the end.
const TAIL_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum byte length for any individual string field in a returned log entry
/// (for example a captured panic backtrace).
const MAX_FIELD_BYTES: usize = 32 * 1024;

/// Maximum serialized byte size of a single log entry returned by
/// `ops.logs`. Entries exceeding this cap (for example one carrying dozens
/// of large fields) are skipped with `truncated: true` so they cannot hide
/// older entries.
const MAX_ENTRY_BYTES: usize = 64 * 1024;

/// Slack subtracted from `since_ms` before stopping the reverse log scan early,
/// so a brief backward wall-clock step (such as a reboot before NTP sync) does
/// not silently hide newer pre-crash entries written just before it.
const CLOCK_STEP_SLACK_MS: i64 = 60 * 60 * 1_000;

/// Parses a UTC timestamp formatted by [`utc`] (`YYYY-MM-DDTHH:MM:SS.mmmZ`)
/// back into Unix milliseconds.
pub(crate) fn parse_utc(text: &str) -> Option<i64> {
    if text.len() != 24 {
        return None;
    }
    let year: i64 = text.get(0..4)?.parse().ok()?;
    let month: i64 = text.get(5..7)?.parse().ok()?;
    let day: i64 = text.get(8..10)?.parse().ok()?;
    let hour: i64 = text.get(11..13)?.parse().ok()?;
    let minute: i64 = text.get(14..16)?.parse().ok()?;
    let second: i64 = text.get(17..19)?.parse().ok()?;
    let milli: i64 = text.get(20..23)?.parse().ok()?;
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let ms = days
        .checked_mul(DAY_MS)?
        .checked_add(hour * 3_600_000 + minute * 60_000 + second * 1_000 + milli)?;
    // Canonical round-trip enforces separators, field ranges, and calendar validity.
    (utc(ms) == text).then_some(ms)
}

/// Reads up to `limit` recent structured log entries from `dir`, returned in
/// chronological order (oldest to newest), along with whether matching older
/// entries or unread log bytes were truncated by the limit or byte caps.
///
/// Missing or unreadable directories return an empty list without failing.
pub(crate) fn tail(
    dir: &Path,
    limit: usize,
    min_level: Option<LogLevel>,
    since_ms: Option<i64>,
) -> (Vec<LogEntry>, bool) {
    tail_with_caps(
        dir,
        limit,
        min_level,
        since_ms,
        MAX_TAIL_SCAN_BYTES,
        MAX_RESPONSE_BYTES,
    )
}

fn tail_with_caps(
    dir: &Path,
    limit: usize,
    min_level: Option<LogLevel>,
    since_ms: Option<i64>,
    max_scan_bytes: u64,
    max_response_bytes: usize,
) -> (Vec<LogEntry>, bool) {
    tail_with_caps_and_chunk(
        dir,
        limit,
        min_level,
        since_ms,
        max_scan_bytes,
        max_response_bytes,
        TAIL_CHUNK_BYTES,
    )
}

fn tail_with_caps_and_chunk(
    dir: &Path,
    limit: usize,
    min_level: Option<LogLevel>,
    since_ms: Option<i64>,
    max_scan_bytes: u64,
    max_response_bytes: usize,
    chunk_bytes: usize,
) -> (Vec<LogEntry>, bool) {
    if limit == 0 {
        return (Vec::new(), false);
    }
    let read_dir = match fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), false),
        Err(_) => return (Vec::new(), true),
    };
    let mut truncated = false;
    let mut files: Vec<(i64, PathBuf)> = Vec::new();
    for entry in read_dir {
        let Ok(entry) = entry else {
            truncated = true;
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            truncated = true;
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(day) = name.to_str().and_then(log_day) else {
            continue;
        };
        files.push((day, entry.path()));
    }
    // Newest day first.
    files.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));

    let chunk_size = chunk_bytes.max(1);
    let chunk_size_u64 = u64::try_from(chunk_size).unwrap_or(u64::MAX);
    let mut scan_remaining = max_scan_bytes;
    let mut response_bytes = 0usize;
    let mut collected = Vec::new();

    'files: for (day_start_ms, path) in files {
        if since_ms.is_some_and(|since| {
            day_start_ms.saturating_add(DAY_MS) <= since.saturating_sub(CLOCK_STEP_SLACK_MS)
        }) {
            break;
        }
        if scan_remaining == 0 {
            truncated = true;
            break;
        }
        let Ok(mut file) = File::open(&path) else {
            truncated = true;
            continue;
        };
        let Ok(file_len) = file.metadata().map(|m| m.len()) else {
            truncated = true;
            continue;
        };
        if file_len == 0 {
            continue;
        }

        let mut offset = file_len;
        let mut trailing: Vec<u8> = Vec::new();
        let mut hit_scan_cap = false;

        while offset > 0 {
            if scan_remaining == 0 {
                hit_scan_cap = true;
                break;
            }
            let to_read_u64 = offset.min(chunk_size_u64).min(scan_remaining);
            let to_read = usize::try_from(to_read_u64).unwrap_or(chunk_size);
            offset -= to_read_u64;
            scan_remaining -= to_read_u64;

            if file.seek(SeekFrom::Start(offset)).is_err() {
                truncated = true;
                break;
            }
            let mut chunk = vec![0u8; to_read];
            if file.read_exact(&mut chunk).is_err() {
                truncated = true;
                break;
            }
            if !trailing.is_empty() {
                chunk.extend_from_slice(&trailing);
                trailing.clear();
            }

            let mut end = chunk.len();
            while let Some(pos) = chunk
                .get(..end)
                .and_then(|slice| slice.iter().rposition(|&b| b == b'\n'))
            {
                let line = chunk.get(pos + 1..end).unwrap_or_default();
                end = pos;
                match consider_line(
                    line,
                    limit,
                    min_level,
                    since_ms,
                    max_response_bytes,
                    &mut response_bytes,
                    &mut collected,
                    &mut truncated,
                ) {
                    LineAction::Continue => {}
                    LineAction::ReachedSince => break 'files,
                    LineAction::Truncated => {
                        truncated = true;
                        break 'files;
                    }
                }
            }
            if let Some(head) = chunk.get(..end) {
                trailing.extend_from_slice(head);
            }
        }

        if hit_scan_cap {
            truncated = true;
            break 'files;
        }
        if !trailing.is_empty() {
            match consider_line(
                &trailing,
                limit,
                min_level,
                since_ms,
                max_response_bytes,
                &mut response_bytes,
                &mut collected,
                &mut truncated,
            ) {
                LineAction::Continue => {}
                LineAction::ReachedSince => break 'files,
                LineAction::Truncated => {
                    truncated = true;
                    break 'files;
                }
            }
        }
    }

    collected.reverse();
    (collected, truncated)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineAction {
    Continue,
    ReachedSince,
    Truncated,
}

enum ParsedLine {
    Entry(LogEntry),
    OlderThanSince,
    Skip,
}

#[allow(clippy::too_many_arguments)]
fn consider_line(
    raw: &[u8],
    limit: usize,
    min_level: Option<LogLevel>,
    since_ms: Option<i64>,
    max_response_bytes: usize,
    response_bytes: &mut usize,
    collected: &mut Vec<LogEntry>,
    truncated: &mut bool,
) -> LineAction {
    let trimmed = raw.strip_suffix(b"\r").unwrap_or(raw);
    if trimmed.is_empty() {
        return LineAction::Continue;
    }
    let entry = match parse_log_line(trimmed, min_level, since_ms) {
        ParsedLine::Entry(entry) => entry,
        ParsedLine::OlderThanSince => return LineAction::ReachedSince,
        ParsedLine::Skip => return LineAction::Continue,
    };
    if collected.len() >= limit {
        return LineAction::Truncated;
    }
    let entry_bytes = serde_json::to_vec(&entry)
        .map(|bytes| bytes.len())
        .unwrap_or(trimmed.len());
    if entry_bytes > MAX_ENTRY_BYTES || entry_bytes > max_response_bytes {
        *truncated = true;
        return LineAction::Continue;
    }
    if *response_bytes + entry_bytes > max_response_bytes {
        return LineAction::Truncated;
    }
    *response_bytes += entry_bytes;
    collected.push(entry);
    LineAction::Continue
}

fn truncate_string(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("... [truncated]");
}

fn cap_value_strings(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => truncate_string(text, MAX_FIELD_BYTES),
        serde_json::Value::Array(items) => {
            for item in items {
                cap_value_strings(item);
            }
        }
        serde_json::Value::Object(map) => {
            for val in map.values_mut() {
                cap_value_strings(val);
            }
        }
        _ => {}
    }
}

fn parse_log_line(raw: &[u8], min_level: Option<LogLevel>, since_ms: Option<i64>) -> ParsedLine {
    let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_slice::<serde_json::Value>(raw)
    else {
        return ParsedLine::Skip;
    };
    let Some(serde_json::Value::String(ts)) = obj.remove("ts") else {
        return ParsedLine::Skip;
    };
    let Some(ts_ms) = parse_utc(&ts) else {
        return ParsedLine::Skip;
    };
    if let Some(since) = since_ms {
        if ts_ms < since.saturating_sub(CLOCK_STEP_SLACK_MS) {
            return ParsedLine::OlderThanSince;
        }
        if ts_ms < since {
            return ParsedLine::Skip;
        }
    }
    let Some(serde_json::Value::String(level_str)) = obj.remove("level") else {
        return ParsedLine::Skip;
    };
    let Some(parsed_level) = LogLevel::parse(&level_str) else {
        return ParsedLine::Skip;
    };
    if min_level.is_some_and(|min| parsed_level.severity() < min.severity()) {
        return ParsedLine::Skip;
    }
    // A line keeps the bare hyphenated form it was always written in; the
    // wire gives it its `boot_` prefix.
    let boot_id = match obj.remove("boot_id") {
        Some(serde_json::Value::String(id)) => id.parse::<Id>().ok().map(BootId::from),
        _ => None,
    };
    let target = match obj.remove("target") {
        Some(serde_json::Value::String(target)) => Some(target),
        _ => None,
    };
    let mut message = match obj.remove("message") {
        Some(serde_json::Value::String(msg)) => msg,
        _ => String::new(),
    };
    truncate_string(&mut message, MAX_FIELD_BYTES);
    let mut fields = BTreeMap::new();
    for (k, mut v) in obj {
        cap_value_strings(&mut v);
        fields.insert(k, v);
    }
    ParsedLine::Entry(LogEntry {
        logged_at_ms: ts_ms,
        level: parsed_level,
        boot_id,
        target,
        message,
        fields,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    use ritornel_engine::SessionToken;
    use serde_json::{Value, json};
    use tracing::{debug, error, info, warn};

    use super::*;
    use crate::testing::Scratch;

    /// 2026-11-15T22:33:02.123Z.
    const T0: i64 = 1_794_781_982_123;
    const DAY: i64 = 86_400_000;

    #[derive(Debug)]
    struct TestClock(AtomicI64);

    impl Clock for TestClock {
        fn now_ms(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    /// A dispatcher registered for the whole run. While tracing knows of only
    /// one, it asks the default of whichever thread meets a callsite first
    /// whether the callsite is wanted, so a test with no logger could switch
    /// off an event that a test running beside it is logging. With this one
    /// too, tracing asks every live dispatcher instead.
    static ANOTHER: std::sync::LazyLock<tracing::Dispatch> = std::sync::LazyLock::new(|| {
        tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default())
    });

    /// Runs `body` with its events going to `dir`, and returns the clock so
    /// the body can move it.
    fn logging(dir: &Path, level: Level, body: impl FnOnce(&TestClock)) {
        std::sync::LazyLock::force(&ANOTHER);
        let clock = Arc::new(TestClock(AtomicI64::new(T0)));
        let logger = JsonLines::new(dir, Id::from_bytes([0xb0; 16]), level, clock.clone()).unwrap();
        tracing::subscriber::with_default(logger, || body(&clock));
    }

    pub(crate) fn events(dir: &Path, body: impl FnOnce()) -> Vec<Value> {
        logging(dir, Level::INFO, |_| body());
        lines(&dir.join("server.2026-11-15.jsonl"))
    }

    fn lines(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn a_line_is_one_json_object_with_the_boot_id_and_the_events_fields() {
        let scratch = Scratch::new();
        logging(scratch.path(), Level::INFO, |_| {
            info!(
                pid = 4312_u32,
                owned = true,
                name = "desk",
                ratio = 0.5,
                "ready"
            );
        });
        assert_eq!(
            lines(&scratch.path().join("server.2026-11-15.jsonl")),
            [json!({
                "ts": "2026-11-15T22:33:02.123Z",
                "level": "info",
                "boot_id": "b0b0b0b0-b0b0-b0b0-b0b0-b0b0b0b0b0b0",
                "target": "ritornel_server::logs::tests",
                "message": "ready",
                "pid": 4312,
                "owned": true,
                "name": "desk",
                "ratio": 0.5,
            })]
        );
    }

    #[test]
    fn text_is_escaped_so_a_line_stays_one_line() {
        let scratch = Scratch::new();
        logging(scratch.path(), Level::INFO, |_| {
            let path = Path::new("/music/\"Live\"\n1999");
            warn!(path = %path.display(), shown = ?path, "a \"quoted\"\nmessage");
        });
        let text = std::fs::read_to_string(scratch.path().join("server.2026-11-15.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 1);
        let [line] = lines(&scratch.path().join("server.2026-11-15.jsonl"))
            .try_into()
            .unwrap();
        assert_eq!(line["level"], "warn");
        assert_eq!(line["message"], "a \"quoted\"\nmessage");
        assert_eq!(line["path"], "/music/\"Live\"\n1999");
        assert_eq!(line["shown"], "\"/music/\\\"Live\\\"\\n1999\"");
    }

    #[test]
    fn a_level_less_severe_than_the_setting_is_not_written() {
        let scratch = Scratch::new();
        logging(scratch.path(), Level::WARN, |_| {
            debug!("too quiet");
            info!("still too quiet");
            warn!("heard");
            error!("heard too");
        });
        let written = lines(&scratch.path().join("server.2026-11-15.jsonl"));
        let messages: Vec<_> = written.iter().map(|line| &line["message"]).collect();
        assert_eq!(messages, ["heard", "heard too"]);
    }

    #[test]
    fn retention_runs_on_open_and_rollover_and_only_prunes_server_logs() {
        let scratch = Scratch::new();
        let dir = scratch.path();
        for name in [
            "server.2026-11-01.jsonl",
            "server.2026-11-02.jsonl",
            "server.2026-11-03.jsonl",
            "desktop.2025-01-01.jsonl",
            "server.2026-02-31.jsonl",
            "notes.jsonl",
        ] {
            fs::write(dir.join(name), "").unwrap();
        }
        logging(dir, Level::INFO, |clock| {
            assert!(!dir.join("server.2026-11-01.jsonl").exists());
            assert!(dir.join("server.2026-11-02.jsonl").exists());
            clock.0.store(T0 + DAY, Ordering::SeqCst);
            info!("new day");
        });
        assert!(!dir.join("server.2026-11-02.jsonl").exists());
        for name in [
            "server.2026-11-03.jsonl",
            "desktop.2025-01-01.jsonl",
            "server.2026-02-31.jsonl",
            "notes.jsonl",
        ] {
            assert!(dir.join(name).exists(), "{name}");
        }
    }

    #[test]
    fn size_limit_removes_oldest_first_and_protects_the_open_file() {
        let scratch = Scratch::new();
        let dir = scratch.path();
        let file = |day| dir.join(format!("server.2026-11-{day}.jsonl"));
        for (day, size) in [(12, LOG_BYTES), (13, 1), (15, LOG_BYTES - 1)] {
            File::create(file(day)).unwrap().set_len(size).unwrap();
        }
        logging(dir, Level::INFO, |_| {});
        assert!(!file(12).exists());
        assert!(file(13).exists());
        File::create(file(15))
            .unwrap()
            .set_len(LOG_BYTES + 1)
            .unwrap();
        logging(dir, Level::INFO, |_| {});
        assert!(!file(13).exists());
        assert!(file(15).exists());
    }

    #[test]
    fn each_day_gets_a_file_of_its_own() {
        let scratch = Scratch::new();
        logging(scratch.path(), Level::INFO, |clock| {
            info!("before midnight");
            clock.0.store(T0 + DAY, Ordering::SeqCst);
            info!("the next day");
            info!("and again");
        });
        let first = lines(&scratch.path().join("server.2026-11-15.jsonl"));
        let second = lines(&scratch.path().join("server.2026-11-16.jsonl"));
        assert_eq!((first.len(), second.len()), (1, 2));
        assert_eq!(second[0]["ts"], "2026-11-16T22:33:02.123Z");
        // One run, one boot ID, whichever file a line is in.
        assert_eq!(first[0]["boot_id"], second[1]["boot_id"]);
    }

    #[test]
    fn a_days_log_is_closed_to_other_users_whether_it_is_new_or_was_there() {
        use crate::platform::assert_private_mode;
        let scratch = Scratch::new();
        let first = scratch.path().join("server.2026-11-15.jsonl");
        let second = scratch.path().join("server.2026-11-16.jsonl");
        // As after a restore that did not keep modes.
        std::fs::write(&first, "").unwrap();
        crate::platform::set_shared_mode(&first);
        logging(scratch.path(), Level::INFO, |clock| {
            info!("before midnight");
            clock.0.store(T0 + DAY, Ordering::SeqCst);
            info!("the next day");
        });
        assert_private_mode(&first);
        assert_private_mode(&second);
    }

    #[test]
    fn a_log_that_cannot_be_opened_stops_the_start() {
        let scratch = Scratch::new();
        // Something that is not a file sits where the day's log goes.
        std::fs::create_dir(scratch.path().join("server.2026-11-15.jsonl")).unwrap();
        let clock = Arc::new(TestClock(AtomicI64::new(T0)));

        let error = JsonLines::new(
            scratch.path(),
            Id::from_bytes([0xb0; 16]),
            Level::INFO,
            clock,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("server.2026-11-15.jsonl"),
            "{error}"
        );
    }

    #[test]
    fn a_day_whose_file_cannot_be_opened_does_not_stop_the_days_after() {
        let scratch = Scratch::new();
        std::fs::create_dir(scratch.path().join("server.2026-11-16.jsonl")).unwrap();
        logging(scratch.path(), Level::INFO, |clock| {
            info!("before midnight");
            clock.0.store(T0 + DAY, Ordering::SeqCst);
            info!("lost: the day's file cannot be opened");
            info!("lost too");
            clock.0.store(T0 + 2 * DAY, Ordering::SeqCst);
            info!("written again");
        });
        assert_eq!(
            lines(&scratch.path().join("server.2026-11-15.jsonl")).len(),
            1
        );
        let after = lines(&scratch.path().join("server.2026-11-17.jsonl"));
        assert_eq!(after[0]["message"], "written again");
    }

    #[test]
    fn a_second_run_on_the_same_day_adds_to_the_file() {
        let scratch = Scratch::new();
        logging(scratch.path(), Level::INFO, |_| info!("first run"));
        logging(scratch.path(), Level::INFO, |_| info!("second run"));
        assert_eq!(
            lines(&scratch.path().join("server.2026-11-15.jsonl")).len(),
            2
        );
    }

    #[test]
    fn a_secret_cannot_be_logged_by_accident() {
        const SENTINEL: &str = "SENTINEL_SESSION_TOKEN_0001";
        let scratch = Scratch::new();
        logging(scratch.path(), Level::INFO, |_| {
            let token = SessionToken::new(SENTINEL);
            info!(?token, "issued");
        });
        let text = std::fs::read_to_string(scratch.path().join("server.2026-11-15.jsonl")).unwrap();
        assert!(!text.contains(SENTINEL), "{text}");
        assert!(text.contains("SessionToken(<redacted>)"), "{text}");
    }

    #[test]
    fn a_field_named_like_a_fixed_key_does_not_replace_it() {
        let scratch = Scratch::new();
        logging(scratch.path(), Level::INFO, |_| {
            info!(level = "eleven", ts = 7, "loud");
        });
        let [line] = lines(&scratch.path().join("server.2026-11-15.jsonl"))
            .try_into()
            .unwrap();
        assert_eq!(line["level"], "info");
        assert_eq!(line["field.level"], "eleven");
        assert_eq!(line["field.ts"], 7);
    }

    #[test]
    fn a_panic_while_holding_the_log_lock_reaches_the_file_and_stderr() {
        const DIR: &str = "RITORNEL_TEST_SERVER_PANIC_DIR";
        const MESSAGE: &str = "invented worker panic";
        if let Some(dir) = std::env::var_os(DIR) {
            init(
                Path::new(&dir),
                Id::from_bytes([1; 16]),
                Level::ERROR,
                Arc::new(TestClock(AtomicI64::new(T0))),
            )
            .unwrap();
            // Bound the child process if the hook ever waits for this lock again.
            let (_keep, deadline) = std::sync::mpsc::channel::<()>();
            std::thread::spawn(move || {
                if matches!(
                    deadline.recv_timeout(std::time::Duration::from_secs(60)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    std::process::exit(124);
                }
            });
            tracing::dispatcher::get_default(|dispatch| {
                let logger = dispatch.downcast_ref::<JsonLines>().unwrap();
                let _locked = logger.file.lock().unwrap();
                panic!("{MESSAGE}");
            });
            return;
        }
        let scratch = Scratch::new();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "logs::tests::a_panic_while_holding_the_log_lock_reaches_the_file_and_stderr",
                "--nocapture",
            ])
            .env(DIR, scratch.path())
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "panic hook deadlocked");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(MESSAGE));
        let records = lines(&scratch.path().join("server.2026-11-15.jsonl"));
        let record = records.last().unwrap();
        assert_eq!(record["boot_id"], Id::from_bytes([1; 16]).to_string());
        assert_eq!(record["message"], "thread panicked");
        assert_eq!(record["payload"], MESSAGE);
        assert_eq!(record["level"], "error");
        for field in ["location", "thread", "backtrace"] {
            assert!(!record[field].as_str().unwrap().is_empty());
        }
    }

    #[test]
    fn formats_known_instants() {
        for (ms, text) in [
            (0, "1970-01-01T00:00:00.000Z"),
            (-1, "1969-12-31T23:59:59.999Z"),
            (951_782_400_000, "2000-02-29T00:00:00.000Z"),
            (951_868_799_999, "2000-02-29T23:59:59.999Z"),
            (1_709_251_199_000, "2024-02-29T23:59:59.000Z"),
            (1_735_689_600_000, "2025-01-01T00:00:00.000Z"),
            (4_102_444_799_999, "2099-12-31T23:59:59.999Z"),
            (T0, "2026-11-15T22:33:02.123Z"),
        ] {
            assert_eq!(utc(ms), text);
            assert_eq!(parse_utc(text), Some(ms));
        }
        assert_eq!(parse_utc("2026-02-31T00:00:00.000Z"), None);
        assert_eq!(parse_utc("not-a-timestamp"), None);
    }

    #[test]
    fn parse_utc_rejects_noncanonical_separators_signs_ranges_and_utf8() {
        for invalid in [
            "2026/11/15T22:33:02.123Z",
            "2026-11-15 22:33:02.123Z",
            "2026-11-15T22-33-02.123Z",
            "2026-11-15T22:33:02,123Z",
            "2026-11-15T22:33:02.123z",
            "2026-00-01T00:00:00.000Z",
            "2026-13-01T00:00:00.000Z",
            "2026-01-00T00:00:00.000Z",
            "2026-04-31T00:00:00.000Z",
            "2026-02-29T00:00:00.000Z",
            "2026-01-01T24:00:00.000Z",
            "2026-01-01T23:60:00.000Z",
            "2026-01-01T23:59:60.000Z",
            "2026-01-01T-1:00:00.000Z",
            "2026--1-01T00:00:00.000Z",
            "2026-+1-01T00:00:00.000Z",
            "+026-01-01T00:00:00.000Z",
            "-000-01-01T00:00:00.000Z",
            "2026-01-01T00:00:00.00é",
            "2026-11-15T22:33:02.123Z ",
            "2026-11-15T22:33:02.12Z",
        ] {
            assert_eq!(parse_utc(invalid), None, "expected None for {invalid:?}");
        }
    }

    #[test]
    fn tail_handles_missing_and_empty_dirs() {
        let scratch = Scratch::new();
        assert_eq!(
            tail(&scratch.path().join("missing"), 100, None, None),
            (Vec::new(), false)
        );
        assert_eq!(tail(scratch.path(), 100, None, None), (Vec::new(), false));
    }

    #[test]
    fn tail_returns_chronological_entries_across_days_with_filters_and_caps() {
        let scratch = Scratch::new();
        let dir = scratch.path();
        logging(dir, Level::DEBUG, |clock| {
            debug!("day1-debug");
            clock.0.store(T0 + 1_000, Ordering::SeqCst);
            info!(step = 1_u32, "day1-info");
            clock.0.store(T0 + 2_000, Ordering::SeqCst);
            warn!("day1-warn");
            clock.0.store(T0 + DAY, Ordering::SeqCst);
            info!("day2-info");
            clock.0.store(T0 + DAY + 1_000, Ordering::SeqCst);
            error!(code = 42_u32, "day2-error");
        });
        // Non-server files and malformed lines are ignored.
        fs::write(
            dir.join("notes.jsonl"),
            "{\"ts\":\"2026-11-16T22:33:05.000Z\",\"level\":\"error\",\"message\":\"ignored\"}\n",
        )
        .unwrap();
        let mut day2 = OpenOptions::new()
            .append(true)
            .open(dir.join("server.2026-11-16.jsonl"))
            .unwrap();
        writeln!(day2, "not-valid-json").unwrap();

        let (all, truncated) = tail(dir, 10, None, None);
        assert!(!truncated);
        let msgs: Vec<&str> = all.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            msgs,
            [
                "day1-debug",
                "day1-info",
                "day1-warn",
                "day2-info",
                "day2-error"
            ]
        );
        assert_eq!(all[4].fields.get("code"), Some(&json!(42)));

        // Limit truncates older entries and preserves chronological order.
        let (last_two, truncated) = tail(dir, 2, None, None);
        assert!(truncated);
        let msgs: Vec<&str> = last_two.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["day2-info", "day2-error"]);

        // Minimum severity filter.
        let (warns, truncated) = tail(dir, 10, Some(LogLevel::Warn), None);
        assert!(!truncated);
        let msgs: Vec<&str> = warns.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["day1-warn", "day2-error"]);

        // Since timestamp filter skips older day files and entries.
        let (recent, truncated) = tail(dir, 10, None, Some(T0 + DAY));
        assert!(!truncated);
        let msgs: Vec<&str> = recent.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["day2-info", "day2-error"]);

        // Byte-scan cap truncates cleanly without loading entire large files.
        let (capped, truncated) = tail_with_caps(dir, 100, None, None, 200, MAX_RESPONSE_BYTES);
        assert!(truncated);
        assert!(capped.len() <= 2);

        // Response-byte cap bounds payload size.
        let (resp_capped, truncated) =
            tail_with_caps(dir, 100, None, None, MAX_TAIL_SCAN_BYTES, 250);
        assert!(truncated);
        assert!(resp_capped.len() < 5);
    }

    #[test]
    fn tail_handles_chunk_boundaries_splitting_multibyte_utf8() {
        let scratch = Scratch::new();
        let dir = scratch.path();
        logging(dir, Level::INFO, |clock| {
            info!("café ♫ première");
            clock.0.store(T0 + 1_000, Ordering::SeqCst);
            info!("日本語テスト — résumé");
            clock.0.store(T0 + 2_000, Ordering::SeqCst);
            info!("über ♪ finale");
        });
        // Tiny chunk sizes force reads to cut across multi-byte UTF-8 sequences
        // and JSON lines repeatedly.
        for chunk in [7usize, 13, 29, 37] {
            let (entries, truncated) = tail_with_caps_and_chunk(
                dir,
                10,
                None,
                None,
                MAX_TAIL_SCAN_BYTES,
                MAX_RESPONSE_BYTES,
                chunk,
            );
            assert!(!truncated, "chunk={chunk}");
            let msgs: Vec<&str> = entries.iter().map(|e| e.message.as_str()).collect();
            assert_eq!(
                msgs,
                ["café ♫ première", "日本語テスト — résumé", "über ♪ finale"],
                "chunk={chunk}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn tail_skips_symlinked_log_files() {
        let scratch = Scratch::new();
        let dir = scratch.path();
        let outside = scratch.path().join("outside.jsonl");
        fs::write(
            &outside,
            format!(
                "{{\"ts\":\"{}\",\"level\":\"error\",\"message\":\"secret-outside\"}}\n",
                utc(T0)
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("server.2026-11-15.jsonl")).unwrap();

        let (entries, truncated) = tail(dir, 10, None, None);
        assert!(entries.is_empty());
        assert!(!truncated);
    }

    #[test]
    fn tail_handles_partial_and_unterminated_last_lines() {
        let scratch = Scratch::new();
        let dir = scratch.path();
        let path = dir.join("server.2026-11-15.jsonl");
        let boot = Id::from_bytes([2; 16]);
        let valid_first = format!(
            "{{\"ts\":\"{}\",\"level\":\"info\",\"boot_id\":\"{boot}\",\"message\":\"first\"}}\n",
            utc(T0)
        );
        // A boot ID that is no ID is left out, and the line still read.
        let valid_unterminated = format!(
            "{{\"ts\":\"{}\",\"level\":\"warn\",\"boot_id\":\"b0b0\",\"message\":\"no-newline\"}}",
            utc(T0 + 1_000)
        );
        fs::write(&path, format!("{valid_first}{valid_unterminated}")).unwrap();
        let (entries, truncated) = tail(dir, 10, None, None);
        assert!(!truncated);
        let msgs: Vec<&str> = entries.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["first", "no-newline"]);
        assert_eq!(entries[0].boot_id, Some(BootId::from(boot)));
        assert_eq!(entries[1].boot_id, None);

        // Now append a torn JSON fragment at EOF (simulating a mid-write crash).
        fs::write(
            &path,
            format!("{valid_first}{valid_unterminated}\n{{\"ts\":\"2026-11-15T22:33:05.000Z\",\"level\":\"err"),
        )
        .unwrap();
        let (entries, truncated) = tail(dir, 10, None, None);
        assert!(!truncated);
        let msgs: Vec<&str> = entries.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["first", "no-newline"]);
    }

    #[test]
    fn tail_stops_cleanly_at_since_ms_without_false_truncation() {
        let scratch = Scratch::new();
        let dir = scratch.path();
        let path = dir.join("server.2026-11-15.jsonl");
        let mut content = String::new();
        // Write ~2 KiB of older entries (> 2 hours before cutoff, past the
        // clock-step slack window), followed by two recent entries.
        let old_base = T0 - 2 * CLOCK_STEP_SLACK_MS;
        for i in 0..30_i64 {
            content.push_str(&format!(
                "{{\"ts\":\"{}\",\"level\":\"info\",\"message\":\"old-{i:02}-{}\"}}\n",
                utc(old_base + i * 1_000),
                "x".repeat(40)
            ));
        }
        let cutoff = T0;
        content.push_str(&format!(
            "{{\"ts\":\"{}\",\"level\":\"info\",\"message\":\"recent-1\"}}\n",
            utc(cutoff)
        ));
        content.push_str(&format!(
            "{{\"ts\":\"{}\",\"level\":\"warn\",\"message\":\"recent-2\"}}\n",
            utc(cutoff + 1_000)
        ));
        fs::write(&path, content).unwrap();

        // Scan cap is much smaller than the file (400 bytes vs ~2.5 KiB), but
        // large enough to cover the recent entries plus the first older line.
        let (entries, truncated) =
            tail_with_caps_and_chunk(dir, 100, None, Some(cutoff), 400, MAX_RESPONSE_BYTES, 128);
        assert!(
            !truncated,
            "stopping at since_ms must not falsely report truncation"
        );
        let msgs: Vec<&str> = entries.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["recent-1", "recent-2"]);
    }

    #[test]
    fn tail_tolerates_backward_clock_step_within_slack_window() {
        let scratch = Scratch::new();
        let dir = scratch.path();
        let path = dir.join("server.2026-11-15.jsonl");
        // Base at 20:00:00Z so all minute offsets stay on 2026-11-15.
        let base = parse_utc("2026-11-15T20:00:00.000Z").unwrap();
        let min = 60_000_i64;
        let mut content = String::new();
        for (offset_min, msg) in [(0, "m00"), (40, "m40"), (10, "m10"), (50, "m50")] {
            content.push_str(&format!(
                "{{\"ts\":\"{}\",\"level\":\"info\",\"message\":\"{msg}\"}}\n",
                utc(base + offset_min * min),
            ));
        }
        fs::write(&path, content).unwrap();

        let (entries, truncated) = tail(dir, 100, None, Some(base + 30 * min));
        assert!(!truncated);
        let msgs: Vec<&str> = entries.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["m40", "m50"]);
    }

    #[test]
    fn tail_skips_oversized_single_entry_and_still_returns_older_entries() {
        let scratch = Scratch::new();
        let dir = scratch.path();
        let path = dir.join("server.2026-11-15.jsonl");
        let older = format!(
            "{{\"ts\":\"{}\",\"level\":\"info\",\"message\":\"older-normal\"}}\n",
            utc(T0)
        );
        // Build one giant entry carrying 20 × 30 KiB fields (~600 KiB total),
        // well past MAX_ENTRY_BYTES and MAX_RESPONSE_BYTES.
        let mut giant = serde_json::Map::new();
        giant.insert("ts".to_owned(), json!(utc(T0 + 1_000)));
        giant.insert("level".to_owned(), json!("error"));
        giant.insert("message".to_owned(), json!("giant-entry"));
        for i in 0..20 {
            giant.insert(format!("f{i:02}"), json!("a".repeat(30 * 1024)));
        }
        let giant_line = format!("{}\n", serde_json::Value::Object(giant));
        let newer = format!(
            "{{\"ts\":\"{}\",\"level\":\"warn\",\"message\":\"newer-normal\"}}\n",
            utc(T0 + 2_000)
        );
        fs::write(&path, format!("{older}{giant_line}{newer}")).unwrap();

        let (entries, truncated) = tail(dir, 10, None, None);
        assert!(truncated, "skipping an oversized entry must set truncated");
        let msgs: Vec<&str> = entries.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["older-normal", "newer-normal"]);
    }
}
