//! `ritornelctl ops logs`: bounded tail of structured server logs, locally or from
//! a linked satellite through the hub. See "Runtime and log diagnostics" in
//! docs/internals/server.md.

use std::fmt::Write as _;
use std::io::Write;

use ritornel_client::contract::methods::OpsLogsCall;
use ritornel_client::contract::{LogLevel, MAX_LOG_LIMIT, OpsLogs, OpsLogsParams};
use ritornel_client::local;

use crate::cli::{Error, LogLevelArg, LogsArgs};
use crate::inspect::resolve_server;
use crate::server;

fn map_level(level: LogLevelArg) -> LogLevel {
    match level {
        LogLevelArg::Error => LogLevel::Error,
        LogLevelArg::Warn => LogLevel::Warn,
        LogLevelArg::Info => LogLevel::Info,
        LogLevelArg::Debug => LogLevel::Debug,
        LogLevelArg::Trace => LogLevel::Trace,
    }
}

pub(crate) fn logs(
    args: &LogsArgs,
    on: Option<&str>,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    if let Some(limit) = args.limit
        && (limit == 0 || limit > MAX_LOG_LIMIT)
    {
        return Err(Error::Usage("--limit must be between 1 and 500"));
    }
    let min_level = args.level.map(map_level);
    let limit = args.limit;
    let since_ms = args.since;
    let result = server::ask(&args.server, env, async |client| {
        let server_id = match resolve_server(client, on).await? {
            Ok(id) => id,
            Err(error) => return Ok(Err(error)),
        };
        let logs = client
            .call::<OpsLogsCall>(&OpsLogsParams {
                server_id: server_id.map(Into::into),
                limit,
                min_level,
                since_at_ms: since_ms,
            })
            .await?;
        Ok(Ok(logs))
    })??;
    server::print(&args.server, out, &result, render_logs)
}

/// When a line was logged, as UTC ISO 8601 to the millisecond.
fn logged_at(at_ms: i64) -> String {
    jiff::Timestamp::from_millisecond(at_ms)
        .map_or_else(|_| at_ms.to_string(), |at| format!("{at:.3}"))
}

fn render_logs(logs: &OpsLogs) -> String {
    if logs.entries.is_empty() {
        return if logs.truncated {
            "No matching log entries (log tail was truncated by scan limits, skipped oversized entries, or read errors).\n".to_owned()
        } else {
            "No log entries.\n".to_owned()
        };
    }
    let mut out = String::new();
    for entry in &logs.entries {
        let level = entry.level.as_str().to_ascii_uppercase();
        let target = entry.target.as_deref().unwrap_or("-");
        let _ = write!(
            out,
            "{} {:<5} {}: {}",
            logged_at(entry.logged_at_ms),
            level,
            server::safe_text(target),
            server::safe_text(&entry.message),
        );
        for (key, value) in &entry.fields {
            let formatted = match value {
                serde_json::Value::String(text) => server::safe_text(text),
                other => server::safe_text(&other.to_string()),
            };
            let _ = write!(out, " {}={formatted}", server::safe_text(key));
        }
        out.push('\n');
    }
    if logs.truncated {
        out.push_str(
            "(entries truncated by limit, bounded tail scan, skipped oversized entries, or read errors)\n",
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ritornel_client::contract::{Id, LogEntry};
    use serde_json::json;

    use super::*;

    #[test]
    fn renders_empty_truncated_and_populated_log_tails() {
        let empty = OpsLogs {
            server_id: (Id::from_bytes([1; 16])).into(),
            name: "desk".to_owned(),
            entries: Vec::new(),
            truncated: false,
        };
        assert_eq!(render_logs(&empty), "No log entries.\n");

        let empty_truncated = OpsLogs {
            truncated: true,
            ..empty
        };
        assert_eq!(
            render_logs(&empty_truncated),
            "No matching log entries (log tail was truncated by scan limits, skipped oversized entries, or read errors).\n"
        );

        let mut fields = BTreeMap::new();
        fields.insert("pid".to_owned(), json!(4312));
        fields.insert("name".to_owned(), json!("desk"));
        let logs = OpsLogs {
            server_id: (Id::from_bytes([1; 16])).into(),
            name: "desk".to_owned(),
            entries: vec![LogEntry {
                logged_at_ms: 1_794_781_982_123,
                level: LogLevel::Warn,
                boot_id: Some(Id::from_bytes([0xb0; 16]).into()),
                target: Some("ritornel_server::serve".to_owned()),
                message: "ready".to_owned(),
                fields,
            }],
            truncated: true,
        };
        let rendered = render_logs(&logs);
        assert_eq!(
            rendered,
            "2026-11-15T22:33:02.123Z WARN  ritornel_server::serve: ready name=desk pid=4312\n\
             (entries truncated by limit, bounded tail scan, skipped oversized entries, or read errors)\n"
        );
    }

    #[test]
    fn log_renderer_escapes_control_ansi_and_bidi_sequences() {
        let mut fields = BTreeMap::new();
        fields.insert("bad\nkey".to_owned(), json!("val\x1b[31m\u{202e}x"));
        let logs = OpsLogs {
            server_id: (Id::from_bytes([1; 16])).into(),
            name: "desk".to_owned(),
            entries: vec![LogEntry {
                logged_at_ms: 1_794_781_982_123,
                level: LogLevel::Error,
                boot_id: None,
                target: Some("mod\x1b[2J".to_owned()),
                message: "line1\nline2\x1b[0m".to_owned(),
                fields,
            }],
            truncated: false,
        };
        let rendered = render_logs(&logs);
        assert_eq!(rendered.lines().count(), 1, "{rendered}");
        assert!(!rendered.contains('\x1b'), "{rendered}");
        assert!(!rendered.contains('\u{202e}'), "{rendered}");
        assert!(rendered.contains("line1\\nline2\\u{1b}[0m"), "{rendered}");
        assert!(
            rendered.contains("bad\\nkey=val\\u{1b}[31m\\u{202e}x"),
            "{rendered}"
        );
    }
}
