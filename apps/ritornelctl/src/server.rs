//! Talking to the running server: what every command starts with.
//!
//! It does steps 1 and 2 of "Process lifecycle" in
//! docs/internals/server.md and no more: it finds the server through
//! `server.json` and, with no server, says so. It never starts one.

use std::io::Write;
use std::time::Duration;

use ritornel_client::contract::{
    CONTRACT_VERSION, ClientKind, EntityId, HelloParams, IdKind, MIN_CONTRACT_VERSION,
};
use ritornel_client::{Client, EventError, local};

use crate::cli::{Error, ServerArgs};

/// How long finding the server and saying hello may take. A server on this
/// machine answers them in milliseconds.
const FIND_WAIT: Duration = Duration::from_secs(10);

/// How long a whole command may take. Most calls are answered in
/// milliseconds, but one that writes, such as creating the library, does real
/// work, and a slow machine such as a Raspberry Pi, or a busy one, can take
/// many seconds over it. The bound is there so that a server that never
/// answers cannot hold the command for ever, not to give up on one that is
/// working. Commands whose work scales with library size (such as `backup`,
/// `export`, and `history rebuild`) pass `None` to [`ask_for`] instead and
/// rely on the WebSocket heartbeat.
pub(crate) const ANSWER_WAIT: Duration = Duration::from_secs(120);

/// `ritornelctl server stop`: asks the server on the data directory to
/// stop, and waits for it to have stopped. One still stopping when the
/// wait ends is a failure, so that what runs next does not find it.
pub(crate) fn stop(
    args: &ServerArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let data_dir = local::data_dir(args.data_dir.as_deref(), env)?;
    let stopped = local::stop(&data_dir, ritornel_client::launch::STOP_WAIT)?;
    let printed = print(
        args,
        out,
        &serde_json::json!({ "stopped": stopped }),
        |_| {
            if stopped {
                "The server has stopped.\n".to_owned()
            } else {
                "The server was asked to stop, and is still stopping.\n".to_owned()
            }
        },
    );
    match (printed, stopped) {
        (Ok(()), false) => Err(Error::StillStopping),
        (printed, _) => printed,
    }
}

/// Finds the server the arguments name, says hello, and makes one call.
pub(crate) fn ask<T>(
    args: &ServerArgs,
    env: local::Env<'_>,
    call: impl AsyncFnOnce(&mut Client) -> Result<T, ritornel_client::Error>,
) -> Result<T, Error> {
    ask_for(args, env, Some(ANSWER_WAIT), call)
}

/// As [`ask`], for at most `wait`. With none, the command takes as long as
/// what it waits for: a scan that is watched to its end.
pub(crate) fn ask_for<T>(
    args: &ServerArgs,
    env: local::Env<'_>,
    wait: Option<Duration>,
    call: impl AsyncFnOnce(&mut Client) -> Result<T, ritornel_client::Error>,
) -> Result<T, Error> {
    let data_dir = local::data_dir(args.data_dir.as_deref(), env)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Runtime)?;
    let answer = runtime.block_on(async {
        let asked = async {
            // Finding the server and saying hello never take long.
            let mut client = tokio::time::timeout(FIND_WAIT, async {
                let client = local::find(&data_dir)
                    .await?
                    .connect()
                    .await?
                    .with_call_timeout(wait);
                client
                    .hello(&HelloParams {
                        presence: None,
                        name: env!("CARGO_PKG_NAME").to_owned(),
                        kind: ClientKind::Cli,
                        version: env!("RITORNEL_VERSION_DISPLAY").to_owned(),
                        contract_version: CONTRACT_VERSION,
                        min_contract_version: MIN_CONTRACT_VERSION,
                    })
                    .await?;
                Ok::<_, ritornel_client::Error>(client)
            })
            .await
            .map_err(|_| None)?
            .map_err(Some)?;
            call(&mut client).await.map_err(Some)
        };
        match wait {
            Some(wait) => tokio::time::timeout(wait, asked).await.unwrap_or(Err(None)),
            None => asked.await,
        }
    });
    answer.map_err(|failed| failed.map_or(Error::TimedOut, Error::Client))
}

/// Reads the next server event, returning `Ok(None)` if the event stream lagged
/// or skipped a malformed event so callers can re-read current state and keep
/// waiting.
pub(crate) async fn next_event(
    client: &mut Client,
) -> Result<Option<ritornel_client::contract::Event>, ritornel_client::Error> {
    match client.next_event().await {
        Some(Ok(event)) => Ok(Some(event)),
        Some(Err(EventError::Lagged { .. } | EventError::MalformedFrame { .. })) => Ok(None),
        None => Err(ritornel_client::Error::Transport(
            "the connection closed".into(),
        )),
    }
}

/// Escapes control characters and Unicode bidirectional/line-separator
/// controls so untrusted text from a server stays on one line and cannot inject
/// terminal escape sequences.
pub(crate) fn safe_text(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control()
            || matches!(
                c,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
        {
            let _ = write!(out, "{}", c.escape_debug());
        } else {
            out.push(c);
        }
    }
    out
}

/// Returns whether `c` occupies zero terminal columns (combining marks and
/// zero-width format characters).
fn is_zero_width(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{0483}'..='\u{0489}'
            | '\u{0591}'..='\u{05BD}'
            | '\u{05BF}'
            | '\u{05C1}'..='\u{05C2}'
            | '\u{05C4}'..='\u{05C5}'
            | '\u{05C7}'
            | '\u{0610}'..='\u{061A}'
            | '\u{061C}'
            | '\u{064B}'..='\u{065F}'
            | '\u{0670}'
            | '\u{06D6}'..='\u{06DC}'
            | '\u{06DF}'..='\u{06E4}'
            | '\u{06E7}'..='\u{06E8}'
            | '\u{06EA}'..='\u{06ED}'
            | '\u{0900}'..='\u{0902}'
            | '\u{093A}'
            | '\u{093C}'
            | '\u{0941}'..='\u{0948}'
            | '\u{094D}'
            | '\u{0951}'..='\u{0957}'
            | '\u{0962}'..='\u{0963}'
            | '\u{0E31}'
            | '\u{0E34}'..='\u{0E3A}'
            | '\u{0E47}'..='\u{0E4E}'
            | '\u{1160}'..='\u{11FF}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{3099}'..='\u{309A}'
            | '\u{D7B0}'..='\u{D7FF}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FE20}'..='\u{FE2F}'
            | '\u{FEFF}'
            | '\u{E0100}'..='\u{E01EF}'
    )
}

/// Returns whether `c` occupies two terminal columns (East Asian Wide /
/// Fullwidth characters and wide emoji blocks).
fn is_wide(c: char) -> bool {
    matches!(
        c,
        '\u{1100}'..='\u{115F}'
            | '\u{231A}'..='\u{231B}'
            | '\u{2329}'..='\u{232A}'
            | '\u{23E9}'..='\u{23EC}'
            | '\u{23F0}'
            | '\u{23F3}'
            | '\u{25FD}'..='\u{25FE}'
            | '\u{2614}'..='\u{2615}'
            | '\u{2648}'..='\u{2653}'
            | '\u{267F}'
            | '\u{2693}'
            | '\u{26A1}'
            | '\u{26AA}'..='\u{26AB}'
            | '\u{26BD}'..='\u{26BE}'
            | '\u{26C4}'..='\u{26C5}'
            | '\u{26CE}'
            | '\u{26D4}'
            | '\u{26EA}'
            | '\u{26F2}'..='\u{26F3}'
            | '\u{26F5}'
            | '\u{26FA}'
            | '\u{26FD}'
            | '\u{2705}'
            | '\u{270A}'..='\u{270B}'
            | '\u{2728}'
            | '\u{274C}'
            | '\u{274E}'
            | '\u{2753}'..='\u{2755}'
            | '\u{2757}'
            | '\u{2795}'..='\u{2797}'
            | '\u{27B0}'
            | '\u{27BF}'
            | '\u{2B1B}'..='\u{2B1C}'
            | '\u{2B50}'
            | '\u{2B55}'
            | '\u{2E80}'..='\u{303E}'
            | '\u{3041}'..='\u{3247}'
            | '\u{3250}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{A4C6}'
            | '\u{A960}'..='\u{A97C}'
            | '\u{AC00}'..='\u{D7A3}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FE10}'..='\u{FE19}'
            | '\u{FE30}'..='\u{FE6B}'
            | '\u{FF01}'..='\u{FF60}'
            | '\u{FFE0}'..='\u{FFE6}'
            | '\u{1F004}'
            | '\u{1F0CF}'
            | '\u{1F18E}'
            | '\u{1F191}'..='\u{1F19A}'
            | '\u{1F200}'..='\u{1F251}'
            | '\u{1F300}'..='\u{1F64F}'
            | '\u{1F680}'..='\u{1F6FF}'
            | '\u{1F900}'..='\u{1FAFF}'
            | '\u{20000}'..='\u{2FFFD}'
            | '\u{30000}'..='\u{3FFFD}'
    )
}

/// Terminal column width of `text`, summing per-scalar `wcwidth`-style widths
/// (wide East Asian / emoji scalars count as 2; combining marks and controls
/// count as 0; multi-scalar emoji ZWJ sequences are summed per scalar).
pub(crate) fn display_width(text: &str) -> usize {
    text.chars()
        .map(|c| {
            if c.is_control() || is_zero_width(c) {
                0
            } else if is_wide(c) {
                2
            } else {
                1
            }
        })
        .sum()
}

/// Pads `text` on the right with ASCII spaces to at least `width` terminal
/// columns, measured by [`display_width`].
pub(crate) fn pad_right(text: &str, width: usize) -> String {
    let pad = width.saturating_sub(display_width(text));
    format!("{text}{:pad$}", "")
}

/// Outcome of resolving a user-supplied name against a set of items.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NameMatch<'a, T> {
    One(&'a T),
    NotFound,
    Ambiguous,
}

/// Outcome of resolving a user-supplied target (`name` or `ID`) against a
/// list of named candidates.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TargetMatch<'a, T> {
    One(&'a T),
    NotFound,
    NoSuchId,
    Ambiguous,
    IdNameConflict,
}

/// Resolves `target` against `items` by ASCII case-insensitive name, breaking
/// ties with an exact-case match.
pub(crate) fn match_name<'a, T>(
    items: &'a [T],
    target: &str,
    name: impl Fn(&T) -> &str,
) -> NameMatch<'a, T> {
    let matched: Vec<&T> = items
        .iter()
        .filter(|item| name(item).eq_ignore_ascii_case(target))
        .collect();
    match matched.as_slice() {
        [] => NameMatch::NotFound,
        [one] => NameMatch::One(one),
        many => {
            let exact: Vec<&T> = many
                .iter()
                .copied()
                .filter(|item| name(item) == target)
                .collect();
            match exact.as_slice() {
                [one] => NameMatch::One(one),
                _ => NameMatch::Ambiguous,
            }
        }
    }
}

/// Resolves `target` against `items` by exact [`EntityId`] or ASCII
/// case-insensitive name (with an exact-case tie-break).
///
/// If `target` parses as an [`EntityId`] and matches an item's ID, any other item
/// whose name also matches `target` (ASCII case-insensitively) produces
/// [`TargetMatch::IdNameConflict`] rather than silently routing to either item.
/// If no item has that ID, lookup falls back to [`match_name`] so items whose
/// name happens to look like an ID remain reachable; if neither matches,
/// returns [`TargetMatch::NoSuchId`].
pub(crate) fn match_target<'a, T, K: IdKind>(
    items: &'a [T],
    target: &str,
    id: impl Fn(&T) -> EntityId<K>,
    name: impl Fn(&T) -> &str,
) -> TargetMatch<'a, T> {
    let wanted = target.parse::<EntityId<K>>().ok();
    if let Some(wanted) = wanted
        && let Some(found) = items.iter().find(|item| id(item) == wanted)
    {
        let name_collision = items
            .iter()
            .any(|item| id(item) != wanted && name(item).eq_ignore_ascii_case(target));
        return if name_collision {
            TargetMatch::IdNameConflict
        } else {
            TargetMatch::One(found)
        };
    }
    match match_name(items, target, name) {
        NameMatch::One(item) => TargetMatch::One(item),
        NameMatch::Ambiguous => TargetMatch::Ambiguous,
        NameMatch::NotFound if wanted.is_some() => TargetMatch::NoSuchId,
        NameMatch::NotFound => TargetMatch::NotFound,
    }
}

/// Prints an answer: as JSON, in the shape the server sent it in, or as
/// `render` writes it for a person.
pub(crate) fn print<T: serde::Serialize>(
    args: &ServerArgs,
    out: &mut dyn Write,
    answer: &T,
    render: impl FnOnce(&T) -> String,
) -> Result<(), Error> {
    write_output(args.json, out, answer, render)
}

/// Writes `answer` as pretty JSON when `json` is set, or as `render` writes it
/// for a person.
pub(crate) fn write_output<T: serde::Serialize>(
    json: bool,
    out: &mut dyn Write,
    answer: &T,
    render: impl FnOnce(&T) -> String,
) -> Result<(), Error> {
    let text = if json {
        let mut text =
            serde_json::to_string_pretty(answer).map_err(|error| Error::Output(error.into()))?;
        text.push('\n');
        text
    } else {
        render(answer)
    };
    out.write_all(text.as_bytes())
        .and_then(|()| out.flush())
        .map_err(Error::Output)
}

/// A number of bytes in the largest binary unit, up to TiB, that keeps it
/// at one or more, in tenths cut and not rounded so that free space is not
/// overstated.
pub(crate) fn size(bytes: u64) -> String {
    const UNITS: [(u32, &str); 4] = [(40, "TiB"), (30, "GiB"), (20, "MiB"), (10, "KiB")];
    for (shift, name) in UNITS {
        if bytes >> shift == 0 {
            continue;
        }
        let tenths = (u128::from(bytes) * 10) >> shift;
        return format!("{}.{} {name}", tenths / 10, tenths % 10);
    }
    if bytes == 1 {
        "1 byte".to_owned()
    } else {
        format!("{bytes} bytes")
    }
}

/// Facts as a person reads them: one a line, the values in a column.
pub(crate) fn facts(lines: &[(&str, String)]) -> String {
    lines
        .iter()
        .map(|(label, value)| format!("{label:<18}{value}\n"))
        .collect()
}

#[cfg(test)]
mod tests {
    use ritornel_client::contract::{Id, PlayerId};

    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct Item<'a>(PlayerId, &'a str);

    fn id(byte: u8) -> PlayerId {
        Id::from_bytes([byte; 16]).into()
    }

    #[test]
    fn size_is_binary_and_cut_to_a_tenth_of_its_unit() {
        assert_eq!(size(0), "0 bytes");
        assert_eq!(size(1), "1 byte");
        assert_eq!(size(1023), "1023 bytes");
        assert_eq!(size(1024), "1.0 KiB");
        assert_eq!(size(1025), "1.0 KiB");
        assert_eq!(size(2047), "1.9 KiB");
        assert_eq!(size(512 << 20), "512.0 MiB");
        assert_eq!(size((2 << 30) - 1), "1.9 GiB");
        assert_eq!(size(412_345_678_901), "384.0 GiB");
        assert_eq!(size(8 << 40), "8.0 TiB");
        assert_eq!(size(u64::MAX), "16777215.9 TiB");
    }

    #[test]
    fn match_target_resolves_uuid_or_ascii_case_insensitive_name_with_exact_tie_break() {
        let missing_id = id(99).to_string();
        let colliding_id = id(4).to_string();
        let self_named_id = id(7).to_string();
        let items = [
            Item(id(1), "Living Room"),
            Item(id(2), "Desk"),
            Item(id(3), "desk"),
            Item(id(4), "Shelf"),
            Item(id(5), "Shelf"),
            Item(id(6), "Café"),
            Item(id(7), &self_named_id),
            Item(id(8), &missing_id),
        ];
        let lookup = |target: &str| match_target(&items, target, |item| item.0, |item| item.1);

        assert_eq!(lookup(&colliding_id), TargetMatch::One(&items[3]));
        assert_eq!(lookup(&id(98).to_string()), TargetMatch::NoSuchId);
        // An ID-shaped name stays reachable when no item carries that ID.
        assert_eq!(lookup(&missing_id), TargetMatch::One(&items[7]));
        // An item whose own name equals its own ID does not conflict with itself.
        assert_eq!(lookup(&self_named_id), TargetMatch::One(&items[6]));
        assert_eq!(lookup("living room"), TargetMatch::One(&items[0]));
        // ASCII characters fold while non-ASCII characters stay exact.
        assert_eq!(lookup("café"), TargetMatch::One(&items[5]));
        assert_eq!(lookup("CAFÉ"), TargetMatch::NotFound);
        // Exact-case match breaks an ASCII case-insensitive tie.
        assert_eq!(lookup("Desk"), TargetMatch::One(&items[1]));
        assert_eq!(lookup("desk"), TargetMatch::One(&items[2]));
        assert_eq!(lookup("DESK"), TargetMatch::Ambiguous);
        assert_eq!(lookup("shelf"), TargetMatch::Ambiguous);
        assert_eq!(lookup("Shelf"), TargetMatch::Ambiguous);
        assert_eq!(lookup("Attic"), TargetMatch::NotFound);

        // An ID matching one item and a name matching another fails closed.
        let conflicting = [Item(id(10), &colliding_id), Item(id(4), "Shelf")];
        assert_eq!(
            match_target(&conflicting, &colliding_id, |item| item.0, |item| item.1),
            TargetMatch::IdNameConflict
        );
    }

    #[test]
    fn match_name_keeps_non_ascii_and_compatibility_characters_exact() {
        let sigma = [Item(id(1), "ΟΣ"), Item(id(2), "Οσ")];
        let lookup_sigma = |target: &str| match_name(&sigma, target, |item| item.1);
        assert_eq!(lookup_sigma("οσ"), NameMatch::NotFound);
        assert_eq!(lookup_sigma("ΟΣ"), NameMatch::One(&sigma[0]));
        assert_eq!(lookup_sigma("Οσ"), NameMatch::One(&sigma[1]));

        let compat = [Item(id(3), "Room \u{2460}"), Item(id(4), "Room \u{00B2}")];
        assert_eq!(
            match_name(&compat, "Room 1", |item| item.1),
            NameMatch::NotFound
        );
        assert_eq!(
            match_name(&compat, "Room 2", |item| item.1),
            NameMatch::NotFound
        );
        assert_eq!(
            match_name(&compat, "room \u{2460}", |item| item.1),
            NameMatch::One(&compat[0])
        );
    }

    #[test]
    fn display_width_counts_wide_and_combining_scalars_for_terminal_columns() {
        assert_eq!(display_width("Desk"), 4);
        // CJK ideographs, Hiragana/Katakana, Hangul, and fullwidth forms are 2 columns each.
        assert_eq!(display_width("東京"), 4);
        assert_eq!(display_width("坂本龍一"), 8);
        assert_eq!(display_width("한국어"), 6);
        assert_eq!(display_width("ＡＢ"), 4);
        // NFD combining marks take 0 columns, matching NFC display width.
        assert_eq!(display_width("Cafe\u{0301}"), 4);
        assert_eq!(display_width("Café"), 4);
        // Combining Japanese voiced sound mark (U+3099) takes 0 columns, not 2.
        assert_eq!(display_width("か\u{3099}"), 2);
        // Wide emoji take 2 columns.
        assert_eq!(display_width("🎵"), 2);
        // `pad_right` pads to terminal column width, not scalar count.
        assert_eq!(pad_right("東京", 6), "東京  ");
        assert_eq!(pad_right("Cafe\u{0301}", 6), "Cafe\u{0301}  ");
        assert_eq!(pad_right("坂本龍一", 6), "坂本龍一");
    }

    #[test]
    fn safe_text_escapes_controls_newlines_and_bidi_overrides() {
        let dirty = "Hi\x1b[31m\n\r\u{202e}evil\u{2066}";
        let clean = safe_text(dirty);
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\r'));
        assert!(!clean.contains('\u{202e}'));
        assert!(!clean.contains('\u{2066}'));
        assert!(clean.contains("\\u{1b}"));
        assert!(clean.contains("\\u{202e}"));
    }
}
