//! What the Devices page says: sizes and times, what state a device is in,
//! and text for every word the contract leaves to a client ("Devices" in
//! docs/internals/contract.md). A word this client does not know still says
//! something, and never hides that there is a problem.

use ritornel_client::Error;
use ritornel_contract::transcode::{Mp3, Target};
use ritornel_contract::{
    Filter, Format, ListKind, Predicate, Query, RecordType, SortKey, SyncDevice,
    SyncDeviceActionKind, SyncDeviceActionReason, SyncDeviceActionState, SyncDeviceActivity,
    SyncDeviceAmount, SyncDeviceAttentionLevel, SyncDeviceDelivery, SyncDeviceDetail,
    SyncDeviceFormat, SyncDeviceGroupBy, SyncDeviceHiRes, SyncDeviceHow, SyncDeviceKind,
    SyncDeviceLossless, SyncDeviceMode, SyncDeviceNotSent, SyncDeviceOnConnect,
    SyncDeviceOnLibraryChange, SyncDeviceOutcome, SyncDeviceProblemReason, SyncDevicePurpose,
    SyncDeviceRun, SyncDeviceRunState, SyncDeviceSetup, SyncDeviceSourceSpec, SyncDeviceSpeed,
    SyncDeviceStepName, SyncDeviceUnit, SyncDeviceWhenFull,
};

use crate::marks::Mark;
use crate::settings::words::{Clock, when};
use crate::theme::Status;
use crate::words::{plural, thousands};

// ------------------------------------------------------ sizes and times

/// A size, as a file manager says one: "312 MB", "2.6 GB", "178 GB".
pub(crate) fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    if bytes == 1 {
        return "1 byte".to_owned();
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    // What would round up to a thousand is one of the next unit.
    while value >= 999.5 && unit + 1 < UNITS.len() {
        value /= 1000.;
        unit += 1;
    }
    let name = UNITS.get(unit).copied().unwrap_or_default();
    // A part only where it says something: 2.6 GB and 9.3 MB, but 4 GB and
    // 312 MB.
    if unit >= 3 && value < 99.95 || unit == 2 && value < 9.95 {
        let said = format!("{value:.1}");
        return format!("{} {name}", said.strip_suffix(".0").unwrap_or(&said));
    }
    format!("{value:.0} {name}")
}

/// How long something takes: "<1 min", "4 min", "2 h 40 min".
pub(crate) fn span(ms: u64) -> String {
    if ms == 0 {
        "0 min".to_owned()
    } else if ms < 60_000 {
        "<1 min".to_owned()
    } else {
        crate::words::length(ms)
    }
}

/// Albums and tracks: "12 albums", or the tracks of what is cut by tracks.
pub(crate) fn amount(amount: &SyncDeviceAmount, unit: SyncDeviceUnit) -> String {
    match unit {
        SyncDeviceUnit::Albums => plural(amount.albums, "album"),
        SyncDeviceUnit::Tracks => plural(amount.tracks, "track"),
    }
}

/// The day a moment falls on, without its time: "today", "28 Nov".
pub(crate) fn day(ms: i64, clock: &Clock) -> String {
    let said = when(ms, clock);
    match said.split_once(" at ") {
        Some((day, _)) => day.to_owned(),
        None => said,
    }
}

// --------------------------------------------------------- a device's state

/// What a device is doing or waiting for, on one line: its mark and words.
pub(crate) fn state(device: &SyncDevice, clock: &Clock) -> (Mark, String) {
    let here = device.connection.attached;
    let mark = |status| Mark { status, here };
    match device.activity {
        SyncDeviceActivity::Syncing => {
            return (Mark::here(Status::Working), "Syncing…".to_owned());
        }
        SyncDeviceActivity::Reading => {
            return (Mark::here(Status::Working), "Reading…".to_owned());
        }
        SyncDeviceActivity::Ejecting => {
            return (Mark::here(Status::Working), "Ejecting…".to_owned());
        }
        SyncDeviceActivity::Idle => {}
    }
    if device.setup == SyncDeviceSetup::Ignored {
        return (mark(Status::Quiet), "Ignored".to_owned());
    }
    if let Some(problem) = &device.connection.problem {
        return (mark(Status::Need), problem_state(problem.reason).to_owned());
    }
    let first = device.attention.reasons.first();
    match device.attention.level {
        SyncDeviceAttentionLevel::Failed => {
            let said = first.map_or("Something went wrong", |one| attention_state(&one.reason));
            // What went wrong is wrong whether or not the device is here,
            // so it keeps its dot.
            return (Mark::here(Status::Fail), said.to_owned());
        }
        SyncDeviceAttentionLevel::NeedsYou => {
            let said = first.map_or("Needs you", |one| attention_state(&one.reason));
            return (mark(Status::Need), said.to_owned());
        }
        SyncDeviceAttentionLevel::None => {}
    }
    if device.setup == SyncDeviceSetup::New {
        return (mark(Status::Quiet), "Not set up".to_owned());
    }
    if !here {
        return match device.connect_by_ms {
            Some(by) if by > clock.now => {
                (mark(Status::Need), format!("Connect by {}", day(by, clock)))
            }
            _ => (mark(Status::Quiet), "Not connected".to_owned()),
        };
    }
    let said = match device.to_copy_bytes {
        // There may be something to remove, which the list does not say.
        Some(0) => "Nothing to copy".to_owned(),
        Some(bytes) => format!("{} to sync", size(bytes)),
        None => "Connected".to_owned(),
    };
    (mark(Status::Ok), said)
}

/// The same of a device that has been read, whose plan says all it would do.
pub(crate) fn state_read(detail: &SyncDeviceDetail, clock: &Clock) -> (Mark, String) {
    let (mark, said) = state(&detail.device, clock);
    if mark != Mark::here(Status::Ok) || detail.device.to_copy_bytes != Some(0) {
        return (mark, said);
    }
    let removes = detail
        .plan
        .as_ref()
        .map_or(0, |plan| plan.counts.remove.tracks);
    let said = if removes > 0 {
        format!("{} to remove", plural(removes, "track"))
    } else {
        "Up to date".to_owned()
    };
    (mark, said)
}

/// A problem of the connection, on a device's tab.
fn problem_state(reason: SyncDeviceProblemReason) -> &'static str {
    match reason {
        SyncDeviceProblemReason::NotMounted => "Can’t be opened",
        SyncDeviceProblemReason::HelperNotInstalled => "Needs a helper",
        SyncDeviceProblemReason::HelperNeedsBackgroundApproval
        | SyncDeviceProblemReason::HelperNeedsFullDiskAccess => "Needs permission",
        SyncDeviceProblemReason::RootUnbound => "Folder not found",
    }
}

/// A problem of the connection on the page: what it is, and what to do.
pub(crate) fn problem(
    reason: SyncDeviceProblemReason,
    kind: SyncDeviceKind,
) -> (&'static str, &'static str) {
    match reason {
        SyncDeviceProblemReason::NotMounted => (
            "It is connected, but its storage can’t be opened.",
            "The system didn’t mount it. A large FAT32 card can take too long for it to check. Unplug the device and plug it in again.",
        ),
        SyncDeviceProblemReason::HelperNotInstalled => (
            "Its storage needs Ritornel’s helper to be opened.",
            "The system can’t mount a FAT32 card this large by itself, and the helper that can isn’t installed.",
        ),
        SyncDeviceProblemReason::HelperNeedsBackgroundApproval => (
            "Ritornel’s helper waits to be allowed.",
            "In System Settings, under Login Items & Extensions, turn on Ritornel in Allow in the Background. Then plug the device in again.",
        ),
        SyncDeviceProblemReason::HelperNeedsFullDiskAccess => (
            "Ritornel’s helper needs full disk access.",
            "In System Settings, under Privacy & Security, turn on Ritornel in Full Disk Access. Then plug the device in again.",
        ),
        SyncDeviceProblemReason::RootUnbound => match kind {
            SyncDeviceKind::Folder => (
                "The folder isn’t where it was.",
                "It was moved, or the library now lives on another machine. Choose the folder again, and Ritornel knows it by what it left there.",
            ),
            SyncDeviceKind::Player => (
                "Its storage isn’t known here.",
                "Plug it in again to have it read.",
            ),
        },
    }
}

/// An attention reason, on a device's tab.
fn attention_state(reason: &str) -> &'static str {
    match reason {
        "does_not_fit" => "Doesn’t all fit",
        "conflict" => "Files need a choice",
        "many_changes" => "A lot would change",
        "record_behind" => "Synced elsewhere since",
        "storage_changed" => "Storage changed",
        "another_devices" => "Another device’s storage",
        "ask_to_sync" => "Ready to sync",
        "connect" => "Time to connect it",
        "root_unbound" => "Folder not found",
        "replay_gain_unread" => "Waiting for the library",
        "log_too_long" => "Play log is too long",
        "sync_failed" => "Last sync failed",
        "sync_failed_in_part" => "Some files failed",
        "sync_cut_off" => "Last sync was cut off",
        "read_failed" => "Couldn’t be read",
        "bad_source" => "A rule can’t be read",
        "logging_off" => "Plays are being lost",
        _ => "Needs a look",
    }
}

/// An attention reason on the page: what it is, and what to do about it.
pub(crate) fn attention(reason: &str, level: SyncDeviceAttentionLevel) -> (String, String) {
    let (what, then) = match reason {
        "does_not_fit" => (
            "What’s chosen doesn’t all fit.",
            "Sync what fits, in order, or choose less or a smaller format under Music.",
        ),
        "conflict" => (
            "Some files need a choice.",
            "They aren’t as Ritornel left them, or it can’t make them again. Nothing is done to them until you choose.",
        ),
        "many_changes" => (
            "A lot would change at once.",
            "More files than usual are missing from it or no longer wanted, so a sync won’t start by itself. Look through the list, then press Sync.",
        ),
        "record_behind" => (
            "It has been synced since this library’s record of it.",
            "The library may have been restored from a backup. Setting it up again keeps its settings and music choices. Files on it now are left alone, as files Ritornel didn’t write.",
        ),
        "storage_changed" => (
            "Its storage was erased or replaced.",
            "Setting it up again keeps its settings and music choices, and copies everything afresh. Files on it now are left alone.",
        ),
        "another_devices" => (
            "This storage was set up as another device.",
            "Setting it up again makes it this one’s. Files on it now are left alone.",
        ),
        "ask_to_sync" => (
            "It’s ready to sync.",
            "Look through what would change, then press Sync.",
        ),
        "connect" => (
            "It hasn’t been connected for a while.",
            "Connect it to read its plays and bring it up to date.",
        ),
        "root_unbound" => (
            "The folder isn’t where it was.",
            "Choose it again, and Ritornel knows it by what it left there.",
        ),
        "log_too_long" => (
            "Its play log is too long to read.",
            "A sync would lose the plays in it, so none can start. Move the log off the device and connect it again, or turn off Read plays under Plays.",
        ),
        "replay_gain_unread" => (
            "The library’s volume levels are still being read.",
            "They’re part of every file’s tags. What a sync would do is worked out once they’re read, which needs nothing from you.",
        ),
        "sync_failed" => (
            "The last sync failed.",
            "Nothing that was verified is lost. Press Sync to try again.",
        ),
        "sync_failed_in_part" => (
            "Some files weren’t synced.",
            "Everything else is done. Failed, under Sync, says why for each.",
        ),
        "sync_cut_off" => (
            "The last sync was cut off.",
            "Its plays were saved first, and every verified file was kept. Sync again to finish.",
        ),
        "read_failed" => (
            "It couldn’t be read.",
            "Unplug it and plug it in again. If it keeps failing, its storage may need to be repaired.",
        ),
        "bad_source" => (
            "One of its rules can’t be read by this version.",
            "Remove or change it under Music. Nothing is synced until then.",
        ),
        "logging_off" => (
            "Plays on it are being lost.",
            "Playback logging is off. On the player, open Settings, Playback Settings, Logging, and turn it on. Then connect it again.",
        ),
        word => {
            let what = match level {
                SyncDeviceAttentionLevel::Failed => "Something went wrong.",
                _ => "It needs a look.",
            };
            return (
                what.to_owned(),
                format!("The server calls it “{}”.", word.replace('_', " ")),
            );
        }
    };
    (what.to_owned(), then.to_owned())
}

/// Whether a reason is a thing that went wrong, or waits on someone. Each is
/// said as what it is, though a device has one level for all of them.
pub(crate) fn reason_status(reason: &str, level: SyncDeviceAttentionLevel) -> Status {
    match reason {
        "does_not_fit" | "conflict" | "many_changes" | "record_behind" | "storage_changed"
        | "another_devices" | "ask_to_sync" | "connect" | "root_unbound" | "replay_gain_unread"
        | "log_too_long" => Status::Need,
        "sync_failed"
        | "sync_failed_in_part"
        | "sync_cut_off"
        | "read_failed"
        | "bad_source"
        | "logging_off" => Status::Fail,
        _ if level == SyncDeviceAttentionLevel::Failed => Status::Fail,
        _ => Status::Need,
    }
}

/// Whether a device is set up afresh by its next sync, so that the sync says
/// `adopt`: it is new, or what it holds is no longer what the library knows.
pub(crate) fn needs_adopting(detail: &SyncDeviceDetail) -> bool {
    let word = |reason: &str| {
        matches!(
            reason,
            "record_behind" | "storage_changed" | "another_devices"
        )
    };
    detail.device.setup == SyncDeviceSetup::New
        || detail
            .plan
            .iter()
            .flat_map(|plan| &plan.needs_you)
            .any(|one| word(&one.reason))
}

/// Why an action was not done.
pub(crate) fn error(code: &str) -> &'static str {
    match code {
        "undecided" => "Waiting for a choice.",
        "blocked" => "It can’t be sent.",
        "skip_retags" => "Left for another day.",
        "no_space" => "There was no room left.",
        "path_taken" => "Another file is in its place.",
        "changed_on_device" => "It changed on the device.",
        "master_gone" => "The library no longer has it.",
        "master_unavailable" => "Its file can’t be reached. Its folder may be offline.",
        "no_encoder" => "The hub has no encoder for this format.",
        "cover_unavailable" => "Its cover couldn’t be read.",
        "prepare_failed" => "It couldn’t be made.",
        "write_failed" => "It couldn’t be written.",
        "digest_mismatch" => "What was written didn’t match, so it was discarded.",
        "stopped" => "The sync was stopped first.",
        "cut_off" => "The device went first.",
        _ => "It wasn’t done.",
    }
}

/// What a device said of itself that is worth knowing, where it is a word
/// this client has text for.
pub(crate) fn note(word: &str) -> Option<&'static str> {
    match word {
        // Said as a notice, in red.
        "logging_off" => None,
        "database_manual" => Some(
            "New music won’t show in Rockbox’s database until it’s updated. On the player, open Settings, General Settings, Database, and update it.",
        ),
        "sidecars_present" => Some(
            "Files starting with “._” are on it, which Rockbox shows as broken tracks. Those Ritornel didn’t cause are left alone.",
        ),
        _ => None,
    }
}

// ---------------------------------------------------------------- its facts

/// The speed of a connection.
pub(crate) fn speed(speed: SyncDeviceSpeed) -> &'static str {
    match speed {
        SyncDeviceSpeed::Full => "USB 1",
        SyncDeviceSpeed::High => "USB 2.0",
        SyncDeviceSpeed::Super => "USB 3",
    }
}

fn mode(mode: SyncDeviceMode) -> &'static str {
    match mode {
        SyncDeviceMode::RockboxUsb => "Rockbox USB mode",
        SyncDeviceMode::DiskMode => "Disk Mode",
    }
}

/// The line of facts under a device's name.
pub(crate) fn facts(detail: &SyncDeviceDetail, host: Option<&str>) -> String {
    let facts = &detail.facts;
    let mut parts: Vec<String> = Vec::new();
    let mut add = |part: Option<String>| parts.extend(part.filter(|part| !part.is_empty()));
    match detail.device.kind {
        SyncDeviceKind::Player => {
            add(facts.model.clone());
            add(facts.firmware.clone());
        }
        // Where it is has a line of its own, however long.
        SyncDeviceKind::Folder => {}
    }
    add(facts.filesystem.clone());
    add(facts.capacity_bytes.map(size));
    if facts.tracks > 0 {
        add(Some(plural(facts.albums, "album")));
        add(Some(plural(facts.tracks, "track")));
    }
    add(detail
        .device
        .connection
        .mode
        .map(|one| mode(one).to_owned()));
    add(host.map(|host| format!("on {host}")));
    parts.join(" · ")
}

/// When a device last synced, for the line beside its state.
pub(crate) fn synced(device: &SyncDevice, clock: &Clock) -> Option<String> {
    let last = device.last_sync?;
    Some(match last.outcome {
        SyncDeviceOutcome::Complete | SyncDeviceOutcome::FailedInPart => {
            format!("synced {}", when(last.at, clock))
        }
        _ => format!("last tried {}", when(last.at, clock)),
    })
}

/// How the last run ended and what it did, for the Sync view.
pub(crate) fn last_run(detail: &SyncDeviceDetail, failed: Option<u64>, clock: &Clock) -> String {
    let Some(last) = detail.device.last_sync else {
        return "Not synced yet.".to_owned();
    };
    let at = when(last.at, clock);
    // One under way says how it goes on its own.
    let run = detail
        .run
        .as_ref()
        .filter(|run| run.state == SyncDeviceRunState::Ended);
    let done = run.map(|run| {
        format!(
            "{} of {} done, {} copied",
            thousands(run.actions_done),
            thousands(run.actions_total),
            size(run.bytes_done)
        )
    });
    match last.outcome {
        SyncDeviceOutcome::Complete => match run {
            Some(run) if run.actions_total > 0 => format!(
                "Last synced {at} · {} done, {} copied",
                thousands(run.actions_done),
                size(run.bytes_done)
            ),
            _ => format!("Last synced {at} · nothing to do"),
        },
        SyncDeviceOutcome::FailedInPart => {
            let failed = match failed {
                Some(count) if count > 0 => format!("{} failed", thousands(count)),
                _ => "some failed".to_owned(),
            };
            match done {
                Some(done) => format!("Last synced {at} · {done} · {failed}"),
                None => format!("Last synced {at} · {failed}"),
            }
        }
        SyncDeviceOutcome::Failed if plan_had_changed(detail) => {
            format!("Last tried {at} · the plan had changed, so nothing was written")
        }
        outcome => {
            let how = match outcome {
                SyncDeviceOutcome::CutOff => "Cut off",
                SyncDeviceOutcome::Stopped => "Stopped",
                _ => "Failed",
            };
            match done {
                Some(done) => format!("{how} {at} · {done}"),
                None => format!("{how} {at}"),
            }
        }
    }
}

/// Whether the last run ended because the plan had changed by the time the
/// device was read again: a failed run that the server asks nothing about.
/// Nothing was written, and the plan shown is the new one.
pub(crate) fn plan_had_changed(detail: &SyncDeviceDetail) -> bool {
    let device = &detail.device;
    device.setup != SyncDeviceSetup::Ignored
        && device
            .last_sync
            .is_some_and(|last| last.outcome == SyncDeviceOutcome::Failed)
        && detail
            .run
            .as_ref()
            .is_some_and(|run| run.outcome == Some(SyncDeviceOutcome::Failed))
        && !device
            .attention
            .reasons
            .iter()
            .any(|one| one.reason == "sync_failed")
}

/// What a step of a run is.
pub(crate) fn step(step: SyncDeviceStepName) -> &'static str {
    match step {
        SyncDeviceStepName::Read => "Read it and save its plays",
        SyncDeviceStepName::Plan => "Check the plan",
        SyncDeviceStepName::Adopt => "Set it up",
        SyncDeviceStepName::Copy => "Copy",
        SyncDeviceStepName::Finish => "Finish",
    }
}

/// How far a run has come.
pub(crate) fn progress(run: &SyncDeviceRun) -> String {
    let mut parts = vec![format!(
        "{} of {}",
        size(run.bytes_done),
        size(run.bytes_total)
    )];
    if let Some(rate) = run.rate_bytes_per_sec {
        parts.push(format!("{}/s", size(rate)));
    }
    if let Some(eta) = run.eta_ms {
        parts.push(format!("{} left", span(eta)));
    }
    parts.join(" · ")
}

// ------------------------------------------------------------- the settings

pub(crate) fn on_connect(choice: SyncDeviceOnConnect) -> &'static str {
    match choice {
        SyncDeviceOnConnect::Nothing => "Do nothing",
        SyncDeviceOnConnect::Ask => "Ask",
        SyncDeviceOnConnect::Sync => "Sync",
    }
}

pub(crate) fn on_library_change(choice: SyncDeviceOnLibraryChange) -> &'static str {
    match choice {
        SyncDeviceOnLibraryChange::Nothing => "Do nothing",
        SyncDeviceOnLibraryChange::Sync => "Sync",
    }
}

pub(crate) fn when_full(choice: SyncDeviceWhenFull) -> &'static str {
    match choice {
        SyncDeviceWhenFull::Ask => "Ask first",
        SyncDeviceWhenFull::Fill => "Sync what fits",
    }
}

pub(crate) fn purpose(purpose: SyncDevicePurpose) -> &'static str {
    match purpose {
        SyncDevicePurpose::CarStereo => "Car stereo",
        SyncDevicePurpose::Phone => "Phone",
        SyncDevicePurpose::OtherPlayer => "Other player",
        SyncDevicePurpose::PlainCopy => "Plain copy",
    }
}

pub(crate) fn group_by(by: SyncDeviceGroupBy) -> &'static str {
    match by {
        SyncDeviceGroupBy::Album => "By album",
        SyncDeviceGroupBy::Artist => "By artist",
        SyncDeviceGroupBy::Track => "By track",
        SyncDeviceGroupBy::Source => "By rule",
    }
}

/// A device's format, as its menu has it.
pub(crate) fn format(format: &SyncDeviceFormat) -> String {
    match format.lossless {
        SyncDeviceLossless::AsIs => match format.hi_res {
            SyncDeviceHiRes::AsIs => "Lossless, as it is",
            SyncDeviceHiRes::Cd => "Lossless, up to 16-bit 44.1 kHz",
        }
        .to_owned(),
        SyncDeviceLossless::Encode { target } => target_name(&target),
    }
}

fn target_name(target: &Target) -> String {
    match target {
        Target::Mp3 { mode: Mp3::V0 } => "MP3 V0".to_owned(),
        Target::Mp3 { mode: Mp3::V2 } => "MP3 V2".to_owned(),
        Target::Mp3 {
            mode: Mp3::Cbr(kbps),
        } => format!("MP3 {kbps}"),
        Target::Opus { bitrate_kbps, .. } => format!("Opus {bitrate_kbps}"),
        Target::Flac {} => "FLAC".to_owned(),
    }
}

/// Whether a format makes MP3s, which may end in an ID3v1 tag.
pub(crate) fn makes_mp3(format: &SyncDeviceFormat) -> bool {
    matches!(
        format.lossless,
        SyncDeviceLossless::Encode {
            target: Target::Mp3 { .. }
        }
    )
}

/// A picture's size in a file, as its menu has it.
pub(crate) fn cover(px: Option<u32>) -> String {
    px.map_or_else(|| "None".to_owned(), |px| format!("Embedded, {px} px"))
}

/// How files are laid out on a device.
pub(crate) fn layout(layout: &str, music_root: &str) -> String {
    // One layout so far, whatever it is called.
    let said = match layout {
        "artist_album" => "Artist / Album / 01 Title",
        other => other,
    };
    match music_root.trim_matches('/') {
        "" => said.to_owned(),
        root => format!("{said}, in {root}"),
    }
}

// ----------------------------------------------------------------- sources

/// What a source names, in a few words. `name` is what its one artist,
/// record or song is called, where that is known.
pub(crate) fn source(spec: &SyncDeviceSourceSpec, name: Option<&str>) -> String {
    let what = query(&spec.query, name);
    match spec.limit {
        Some(limit) => {
            let one = match spec.list {
                ListKind::Albums => "album",
                ListKind::Artists => "artist",
                ListKind::Songs => "track",
            };
            format!("{what}, the first {}", plural(u64::from(limit), one))
        }
        None => what,
    }
}

fn query(query: &Query, name: Option<&str>) -> String {
    let order = query
        .sort
        .as_deref()
        .and_then(<[_]>::first)
        .map(|sort| sort.key);
    let filter = query.filter.as_ref().map(|filter| filtered(filter, name));
    let text = query
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| format!("“{text}”"));
    let lead = match order {
        Some(SortKey::Plays) => Some("Most played"),
        Some(SortKey::Added) => Some("Newest here"),
        _ => None,
    };
    let parts: Vec<String> = lead
        .map(str::to_owned)
        .into_iter()
        .chain(filter)
        .chain(text)
        .collect();
    match parts.as_slice() {
        [] => "Everything".to_owned(),
        parts => parts.join(", "),
    }
}

fn filtered(filter: &Filter, name: Option<&str>) -> String {
    if filter.version != ritornel_contract::FILTER_VERSION {
        return "A saved rule from another version".to_owned();
    }
    predicate(&filter.predicate, name)
}

/// Several things a source names: what the first is called and how many
/// more, or only how many.
fn named(count: usize, one: &str, name: Option<&str>) -> String {
    match (name, count) {
        (Some(name), 1) => name.to_owned(),
        (Some(name), count) if count > 1 => format!("{name} and {} more", count - 1),
        (_, count) => plural(count as u64, one),
    }
}

fn predicate(is: &Predicate, name: Option<&str>) -> String {
    match is {
        Predicate::ByArtist { .. } => named(1, "artist", name),
        Predicate::WithArtist { .. } => format!("With {}", named(1, "artist", name)),
        Predicate::NoRecord => "On no album".to_owned(),
        Predicate::RatedAtLeast { rating } => {
            let stars = usize::from(rating.div_ceil(20).clamp(1, 5));
            if stars == 5 {
                "★★★★★".to_owned()
            } else {
                format!("{} or higher", "★".repeat(stars))
            }
        }
        Predicate::AddedWithin { days } => format!("Added in the last {}", days_said(*days)),
        Predicate::PlayedWithin { days } => format!("Played in the last {}", days_said(*days)),
        Predicate::OfKind { kind } => kind_name(*kind).to_owned(),
        Predicate::Artists { artist_ids } => named(artist_ids.len(), "artist", name),
        Predicate::Albums { albums } => named(albums.len(), "album", name),
        Predicate::Tracks { appearance_ids } => named(appearance_ids.len(), "track", name),
        Predicate::All { of } => of
            .iter()
            .map(|one| predicate(one, name))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// A stretch of days: "30 days", "3 months", "year".
pub(crate) fn days_said(days: u32) -> String {
    match days {
        365 => "year".to_owned(),
        days if days > 0 && days.is_multiple_of(365) => plural(u64::from(days / 365), "year"),
        days if days > 31 && days.is_multiple_of(30) => plural(u64::from(days / 30), "month"),
        days => plural(u64::from(days), "day"),
    }
}

pub(crate) fn kind_name(kind: RecordType) -> &'static str {
    match kind {
        RecordType::Album => "Albums",
        RecordType::Ep => "EPs",
        RecordType::Single => "Singles",
        RecordType::Broadcast => "Broadcasts",
        RecordType::Other => "Other records",
    }
}

// ------------------------------------------------------------------- rows

/// What an action does, at the head of its row. A file sent again for its
/// tags or cover alone is a retag, which a sync can leave for another day.
pub(crate) fn kind(
    kind: SyncDeviceActionKind,
    reason: Option<SyncDeviceActionReason>,
) -> &'static str {
    match kind {
        SyncDeviceActionKind::Add => "Add",
        SyncDeviceActionKind::Replace => match reason {
            Some(SyncDeviceActionReason::Tags | SyncDeviceActionReason::Cover) => "Retag",
            _ => "Replace",
        },
        SyncDeviceActionKind::Remove => "Remove",
        SyncDeviceActionKind::Conflict => "Conflict",
        SyncDeviceActionKind::Blocked => "Can’t send",
    }
}

/// Why an action is there, where that says more than what it does.
pub(crate) fn reason(reason: SyncDeviceActionReason) -> Option<&'static str> {
    match reason {
        SyncDeviceActionReason::Source => None,
        SyncDeviceActionReason::Tags => Some("tags changed"),
        SyncDeviceActionReason::Cover => Some("cover changed"),
        SyncDeviceActionReason::Audio => Some("audio changed"),
        SyncDeviceActionReason::Format => Some("format changed"),
        SyncDeviceActionReason::NotWanted => Some("no longer wanted"),
        SyncDeviceActionReason::ChangedOnDevice => Some("changed on the device"),
        SyncDeviceActionReason::MasterGone => Some("no longer in the library"),
        SyncDeviceActionReason::PathTaken => Some("another file is in its place"),
        SyncDeviceActionReason::NoSource => Some("no file to send"),
        SyncDeviceActionReason::NoFormat => Some("not in a format it plays"),
        SyncDeviceActionReason::MasterUnavailable => Some("its folder is offline"),
    }
}

/// Where an action of a run is.
pub(crate) fn action_state(state: SyncDeviceActionState) -> &'static str {
    match state {
        SyncDeviceActionState::Waiting => "Waiting",
        SyncDeviceActionState::Preparing => "Preparing",
        SyncDeviceActionState::Copying => "Copying",
        SyncDeviceActionState::Verifying => "Checking",
        SyncDeviceActionState::Done => "Done",
        SyncDeviceActionState::InDoubt => "Checked next time",
        SyncDeviceActionState::Failed => "Failed",
        SyncDeviceActionState::Skipped => "Skipped",
    }
}

pub(crate) fn action_status(state: SyncDeviceActionState) -> Status {
    match state {
        SyncDeviceActionState::Waiting | SyncDeviceActionState::Skipped => Status::Quiet,
        SyncDeviceActionState::Preparing
        | SyncDeviceActionState::Copying
        | SyncDeviceActionState::Verifying => Status::Working,
        SyncDeviceActionState::Done => Status::Ok,
        SyncDeviceActionState::InDoubt => Status::Need,
        SyncDeviceActionState::Failed => Status::Fail,
    }
}

/// A codec and its numbers: "FLAC 24/96", "MP3 245".
pub(crate) fn codec(format: &Format) -> String {
    let name = match format.codec.as_str() {
        "opus" => "Opus".to_owned(),
        "vorbis" => "Vorbis".to_owned(),
        other => other.to_uppercase(),
    };
    if !format.lossless {
        return match format.bitrate_kbps {
            Some(kbps) => format!("{name} {kbps}"),
            None => name,
        };
    }
    let khz = f64::from(format.sample_rate_hz) / 1000.;
    let khz = format!("{khz:.1}");
    let khz = khz.strip_suffix(".0").unwrap_or(&khz);
    match format.bit_depth {
        Some(bits) => format!("{name} {bits}/{khz}"),
        None => format!("{name} {khz}"),
    }
}

/// A master and what is sent of it: "FLAC 24/96 → FLAC 16/44.1".
pub(crate) fn made(
    from: Option<&Format>,
    to: Option<&Format>,
    how: Option<SyncDeviceHow>,
) -> Option<String> {
    match (from, to, how) {
        (Some(from), _, Some(SyncDeviceHow::AsIs)) => Some(codec(from)),
        (Some(from), Some(to), _) if codec(from) != codec(to) => {
            Some(format!("{} → {}", codec(from), codec(to)))
        }
        (Some(one), _, _) | (None, Some(one), _) => Some(codec(one)),
        (None, None, _) => None,
    }
}

// ------------------------------------------------------------------- plays

/// What became of sending a play, and its status.
pub(crate) fn delivery(delivery: SyncDeviceDelivery) -> (&'static str, Status) {
    match delivery {
        SyncDeviceDelivery::Pending => ("Waiting to be sent", Status::Quiet),
        SyncDeviceDelivery::Sending => ("Being sent", Status::Working),
        SyncDeviceDelivery::Accepted => ("Sent to Last.fm", Status::Ok),
        SyncDeviceDelivery::Ignored => ("Last.fm didn’t count it", Status::Quiet),
        SyncDeviceDelivery::Refused => ("Last.fm refused it", Status::Fail),
        SyncDeviceDelivery::Unknown => ("Sent, no answer", Status::Quiet),
        SyncDeviceDelivery::Withdrawn => ("Taken back", Status::Quiet),
        SyncDeviceDelivery::NotSent { why } => (
            match why {
                SyncDeviceNotSent::TooOld => "History only, too old to send",
                SyncDeviceNotSent::Undated => "History only, no time to trust",
                SyncDeviceNotSent::ClockUnchecked => "History only, clock not checked",
                SyncDeviceNotSent::ScrobblingOff => "History only, scrobbling is off",
                SyncDeviceNotSent::Unmatched => "Not matched to your library",
            },
            Status::Quiet,
        ),
    }
}

/// How many plays came to one delivery, in a few words.
pub(crate) fn delivered(delivery: SyncDeviceDelivery, count: u64) -> String {
    let words = match delivery {
        SyncDeviceDelivery::Pending => "waiting to be sent",
        SyncDeviceDelivery::Sending => "being sent",
        SyncDeviceDelivery::Accepted => "sent to Last.fm",
        SyncDeviceDelivery::Ignored => "not counted by Last.fm",
        SyncDeviceDelivery::Refused => "refused by Last.fm",
        SyncDeviceDelivery::Unknown => "sent with no answer",
        SyncDeviceDelivery::Withdrawn => "taken back",
        SyncDeviceDelivery::NotSent { why } => match why {
            SyncDeviceNotSent::TooOld => "too old to send",
            SyncDeviceNotSent::Undated => "with no time to trust",
            SyncDeviceNotSent::ClockUnchecked => "with the clock not checked",
            SyncDeviceNotSent::ScrobblingOff => "kept while scrobbling is off",
            SyncDeviceNotSent::Unmatched => "not matched to your library",
        },
    };
    format!("{} {words}", thousands(count))
}

/// The name of a file or folder in a path a device wrote.
pub(crate) fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(path)
}

// ---------------------------------------------------------------- refusals

/// The word a refusal carries for a client to go by, where it has one.
pub(crate) fn refused_for(error: &Error) -> Option<&str> {
    match error {
        Error::Call(rpc) => rpc.data.details.get("reason")?.as_str(),
        _ => None,
    }
}

/// What is said of a refusal, by the word it carries.
pub(crate) fn refused(word: &str) -> Option<&'static str> {
    Some(match word {
        "busy" => "It’s busy. Try again in a moment.",
        "not_attached" => "It isn’t connected.",
        "not_read" => "It hasn’t been read yet. Try again in a moment.",
        "ignored" => "It’s ignored.",
        "folder_taken" => "Another device already uses that folder.",
        "eject_failed" => "It couldn’t be ejected, and isn’t safe to unplug.",
        "disk_unknown" => {
            "It wasn’t ejected. What else is on its disk can’t be told, and would go with it."
        }
        "attached_again" => {
            "It wasn’t ejected. It may have been connected again since. Press Eject again."
        }
        "log_too_long" => {
            "Its play log is too long to read. Move it off the device, or turn off Read plays."
        }
        "signature" => "The file changed since it was shown.",
        "replay_gain_unread" => "The library’s volume levels are still being read.",
        "hub_unreachable" => "The hub doesn’t answer.",
        "no_devices" => "This server syncs no devices.",
        _ => return None,
    })
}

/// Why something asked of a device was not done.
pub(crate) fn refusal(error: &Error) -> String {
    match (refused_for(error).and_then(refused), error) {
        (Some(said), _) => said.to_owned(),
        (None, Error::Call(rpc)) => capital_stop(&rpc.message),
        (None, other) => capital_stop(&other.to_string()),
    }
}

/// Why a device was not ejected. It goes with everything on its disk, so
/// what is busy may be another.
pub(crate) fn eject_refusal(error: &Error) -> String {
    if refused_for(error) == Some("busy") {
        return "It wasn’t ejected. It’s busy, or another device on its disk is. Try again in a moment."
            .to_owned();
    }
    refusal(error)
}

/// The server's words as a sentence.
fn capital_stop(message: &str) -> String {
    let said = crate::settings::words::capital(message.trim());
    if said.ends_with(['.', '!', '?', '…']) {
        said
    } else {
        format!("{said}.")
    }
}
