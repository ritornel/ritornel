//! Interpret legacy payloads alongside their typed rows, one record at a time.

use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, Error};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

type Object = Map<String, Value>;

fn json<T: DeserializeOwned>(ctx: &Context<'_>, at: usize) -> rusqlite::Result<T> {
    serde_json::from_str(ctx.get_raw(at).as_str()?).map_err(|e| Error::UserFunctionError(e.into()))
}

fn canonical(mut record: Value) -> String {
    record.sort_all_objects();
    record.to_string()
}

pub(super) fn register_reader(db: &Connection, flags: FunctionFlags) -> rusqlite::Result<()> {
    db.create_scalar_function("canonical_record", 1, flags, |ctx| {
        Ok(canonical(json(ctx, 0)?))
    })
}

pub(super) fn register_legacy(db: &Connection, flags: FunctionFlags) -> rusqlite::Result<()> {
    db.create_scalar_function("log_host_zone", 1, flags, |ctx| {
        let payload: Object = json(ctx, 0)?;
        Ok(payload
            .get("hostZone")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned))
    })?;
    db.create_scalar_function("legacy_record", 3, flags, |ctx| {
        let kind = ctx.get_raw(0).as_str()?;
        if matches!(kind, "correction" | "capture") {
            return ctx.get(1);
        }
        let mut fields: Object = json(ctx, 2)?;
        fields.retain(|_, v| !v.is_null());
        match kind {
            "stream_import" => {
                let mut payload: Object = json(ctx, 1)?;
                fields.insert(
                    "trackUri".into(),
                    payload.remove("trackUri").unwrap_or(Value::Null),
                );
            }
            "device_log" => {
                let mut payload: Object = json(ctx, 1)?;
                let line = match payload.remove("line") {
                    None => Value::String(String::new()),
                    Some(line @ Value::String(_)) => line,
                    Some(_) => return Err(Error::UserFunctionError("log line is not text".into())),
                };
                fields.insert("line".into(), line);
            }
            "device_counter" => {
                let mut payload: Object = json(ctx, 1)?;
                payload.extend(fields);
                fields = payload;
            }
            "scrobble_import" => {}
            other => {
                return Err(Error::UserFunctionError(
                    format!("unknown observation kind: {other}").into(),
                ));
            }
        }
        Ok(canonical(Value::Object(fields)))
    })?;
    db.create_scalar_function("observation_uuid", 2, flags, |ctx| {
        let ep: [u8; 16] = ctx
            .get_raw(0)
            .as_blob()?
            .try_into()
            .map_err(|_| Error::UserFunctionError("invalid endpoint uuid".into()))?;
        let key = ctx.get_raw(1).as_blob()?;
        Ok(ritornel_store::observation_uuid(ep, key).to_vec())
    })?;
    db.create_scalar_function("revision_scalar", 2, flags, |ctx| {
        let payload: Value = json(ctx, 0)?;
        let path = ctx.get_raw(1).as_str()?;
        let field = payload.pointer(path);
        Ok(if path == "/audio/opus_output_gain_q8" {
            SqlValue::from(field.and_then(Value::as_i64))
        } else {
            SqlValue::from(field.and_then(Value::as_str).map(str::to_owned))
        })
    })
}
