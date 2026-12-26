//! What the Devices page says: sizes and times, what state a device is in,
//! and text for every contract enum ("Devices" in docs/internals/contract.md).

use ritornel_client::Error;
use ritornel_contract::ErrorReason;
use ritornel_contract::transcode::Mp3;
use ritornel_contract::{
    Device, DeviceActivity, DeviceAmount, DeviceAttentionCode, DeviceAttentionLevel, DeviceCounts,
    DeviceDelivery, DeviceDetail, DeviceFamily, DeviceFigures, DeviceFormat, DeviceGroupBy,
    DeviceHiRes, DeviceHow, DeviceKind, DeviceLogClock, DeviceLossyTarget, DeviceMode,
    DeviceNotSent, DeviceOnConnect, DeviceOnLibraryChange, DeviceOutcome, DevicePendingChange,
    DevicePlay, DeviceProbeNote, DeviceProblemReason, DevicePurpose, DeviceSetup, DeviceSpeed,
    DeviceUnit, DeviceWhenFull, Filter, Format, ListKind, OpenValue, Predicate, Query, RecordType,
    SortKey, SyncActionErrorCode, SyncActionKind, SyncActionReason, SyncActionState, SyncRuleSpec,
    SyncRun, SyncRunErrorCode, SyncStepName, SyncStepState,
};

use crate::marks::Mark;
use crate::settings::words::{Clock, day_range, when, when_capital};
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

fn amount_parts(amount: &DeviceAmount, unit: DeviceUnit) -> (u64, &'static str) {
    match unit {
        DeviceUnit::Albums if amount.albums > 0 || amount.tracks == 0 => (amount.albums, "album"),
        DeviceUnit::Albums | DeviceUnit::Tracks => (amount.tracks, "track"),
    }
}

/// Albums and tracks: "12 albums", or the tracks of what is cut by tracks.
/// Falls back to tracks when an album-unit amount contains only loose tracks.
pub(crate) fn amount(amount: &DeviceAmount, unit: DeviceUnit) -> String {
    let (count, noun) = amount_parts(amount, unit);
    plural(count, noun)
}

/// Grammatical "1 album doesn’t fit" vs "3 albums don’t fit".
pub(crate) fn doesnt_fit(cut: &DeviceAmount, unit: DeviceUnit) -> String {
    let (count, noun) = amount_parts(cut, unit);
    let verb = if count == 1 {
        "doesn’t fit"
    } else {
        "don’t fit"
    };
    format!("{} {verb}", plural(count, noun))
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

/// How long a device that was ejected is said to be safe to unplug: long
/// enough to see it and pull the cable. After that it is only not connected.
pub(crate) const SAFE_TO_UNPLUG_MS: i64 = 5 * 60 * 1000;

/// What a device is doing or waiting for, in a word or two after its mark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) mark: Mark,
    pub(crate) words: String,
    /// What the column says in their place, which has no tiles to say how
    /// much there is to do.
    column: Option<String>,
    /// Whether it was ejected a moment ago, and wears the eject mark.
    pub(crate) ejected: bool,
}

impl State {
    fn new(mark: Mark, words: &str) -> Self {
        Self {
            mark,
            words: words.to_owned(),
            column: None,
            ejected: false,
        }
    }

    /// What the column of devices says.
    pub(crate) fn column(&self) -> &str {
        self.column.as_deref().unwrap_or(&self.words)
    }
}

/// Until when a device is said to be safe to unplug: it was ejected, and has
/// not been attached since.
pub(crate) fn safe_until(device: &Device) -> Option<i64> {
    let ejected = device.connection.ejected_at_ms?;
    (!device.connection.attached).then_some(ejected.saturating_add(SAFE_TO_UNPLUG_MS))
}

/// What a device is doing, or what is wrong with it or keeps it away:
/// what is being done, then whether it was just ejected, then what is wrong,
/// then where it is. `None` for one that is here with nothing wrong, whose
/// plan says how it stands.
fn standing(device: &Device, clock: &Clock) -> Option<State> {
    let here = device.connection.attached;
    let mark = |status| Mark { status, here };
    let working = |words| Some(State::new(Mark::here(Status::Working), words));
    match device.activity {
        DeviceActivity::Syncing => return working("Syncing…"),
        DeviceActivity::Reading => return working("Reading…"),
        DeviceActivity::Ejecting => return working("Ejecting…"),
        DeviceActivity::Idle => {}
    }
    if safe_until(device).is_some_and(|until| clock.now < until) {
        return Some(State {
            ejected: true,
            ..State::new(Mark::here(Status::Ok), "Safe to unplug")
        });
    }
    if device.setup == DeviceSetup::Ignored {
        return Some(State::new(mark(Status::Quiet), "Ignored"));
    }
    if let Some(problem) = &device.connection.problem {
        return Some(State::new(
            mark(Status::Need),
            problem_state(&problem.reason),
        ));
    }
    let first = device.attention.reasons.first();
    match device.attention.level {
        DeviceAttentionLevel::Failed => {
            let said = first.map_or("Something went wrong", |one| attention_state(&one.reason));
            // What went wrong is wrong whether or not the device is here,
            // so it keeps its dot.
            return Some(State::new(Mark::here(Status::Fail), said));
        }
        DeviceAttentionLevel::NeedsYou => {
            let said = first.map_or("Needs you", |one| attention_state(&one.reason));
            return Some(State::new(mark(Status::Need), said));
        }
        DeviceAttentionLevel::None => {
            // Neutral explanations (such as waiting for ReplayGain analysis)
            // stay calm without an amber badge.
            if let Some(one) = first {
                return Some(State::new(
                    mark(Status::Quiet),
                    attention_state(&one.reason),
                ));
            }
        }
    }
    if device.setup == DeviceSetup::New {
        return Some(State::new(mark(Status::Quiet), "Not set up"));
    }
    if here {
        return None;
    }
    Some(match device.connect_by_at_ms {
        Some(by) if by > clock.now => State::new(
            mark(Status::Need),
            &format!("Connect by {}", day(by, clock)),
        ),
        Some(_) => State::new(
            mark(Status::Need),
            attention_state(&DeviceAttentionCode::Connect),
        ),
        None => State::new(mark(Status::Quiet), "Not connected"),
    })
}

/// A device's state from its standing and plan summary, shared by the column
/// (`column()`, which says how much there is to do) and the pill beside its
/// name (`words`, which says a word since the tiles say how much).
fn state_with(
    device: &Device,
    counts: Option<&DeviceCounts>,
    to_copy_bytes: Option<u64>,
    skip_retags: bool,
    clock: &Clock,
) -> State {
    if let Some(said) = standing(device, clock) {
        if device.activity == DeviceActivity::Syncing {
            return State {
                column: Some(said.words),
                ..State::new(said.mark, "Syncing")
            };
        }
        return said;
    }
    let Some(counts) = counts else {
        return match to_copy_bytes {
            // Only when a server omits `counts`, so removals cannot be told
            // from up to date.
            Some(0) => State::new(Mark::here(Status::Quiet), "Nothing to copy"),
            Some(bytes) => State {
                column: Some(format!("{} to sync", size(bytes))),
                ..State::new(Mark::here(Status::Need), "Changes pending")
            },
            None => State::new(Mark::here(Status::Quiet), "Connected"),
        };
    };
    if super::changes::all(counts) == 0 {
        return State::new(Mark::here(Status::Ok), "Up to date");
    }
    if skip_retags && super::changes::only_retags(counts) {
        return State::new(Mark::here(Status::Quiet), "Retags skipped");
    }
    let removes = counts.remove.tracks;
    let retags = counts.retag.tracks;
    let column = if let Some(bytes) = to_copy_bytes.filter(|bytes| *bytes > 0) {
        Some(format!("{} to sync", size(bytes)))
    } else if removes > 0 {
        Some(format!("{} to remove", plural(removes, "track")))
    } else if retags > 0 {
        Some(format!("{} to retag", plural(retags, "track")))
    } else {
        None
    };
    State {
        column,
        ..State::new(Mark::here(Status::Need), "Changes pending")
    }
}

/// A device's state as the column of devices says it, from what `devices.list`
/// carries (`to_copy_bytes` and `counts`). Green is for what is done and amber
/// for what waits.
pub(crate) fn state(device: &Device, clock: &Clock) -> State {
    state_with(
        device,
        device.counts.as_ref(),
        device.to_copy_bytes,
        false,
        clock,
    )
}

/// A device's state once its detail has been read, as the pill beside its name
/// says it: a word for how it stands, since the tiles say how much there is to
/// do.
pub(crate) fn state_read(detail: &DeviceDetail, skip_retags: bool, clock: &Clock) -> State {
    let Some(plan) = &detail.plan else {
        return state_with(
            &detail.device,
            None,
            detail.device.to_copy_bytes,
            false,
            clock,
        );
    };
    let to_copy = if skip_retags {
        plan.figures_skipping_retags.to_copy_bytes
    } else {
        plan.figures.to_copy_bytes
    };
    state_with(
        &detail.device,
        Some(&plan.counts),
        Some(to_copy),
        skip_retags,
        clock,
    )
}

/// Where a device that is not here went, beside its state: when it was
/// ejected, or since when it has been away.
pub(crate) fn away(device: &Device, state: &State, clock: &Clock) -> Option<String> {
    let connection = &device.connection;
    if connection.attached {
        return None;
    }
    if let Some(ejected) = connection.ejected_at_ms {
        return Some(format!("Ejected {}", when(ejected, clock)));
    }
    let since = connection.since_at_ms.map(|since| when(since, clock));
    match (state.words == "Not connected", since) {
        (true, since) => since.map(|since| format!("since {since}")),
        (false, Some(since)) => Some(format!("Not connected since {since}")),
        (false, None) => Some("Not connected".to_owned()),
    }
}

/// How a device that is syncing is said in the column: how far it has come,
/// once it is known how much there is to write.
pub(crate) fn syncing(percent: Option<u64>) -> String {
    match percent {
        Some(percent) => format!("Syncing · {percent}%"),
        None => "Syncing…".to_owned(),
    }
}

/// A problem of the connection, on a device's tab.
fn problem_state(reason: &DeviceProblemReason) -> &'static str {
    match reason {
        DeviceProblemReason::RootUnbound => "Folder not found",
        DeviceProblemReason::UnsupportedDriver => "Needs a USB driver",
        DeviceProblemReason::Unrecognized(_) => "Can’t be reached",
    }
}

/// Shared remediation copy for Windows WinUSB driver conflicts on MTP devices.
const WINUSB_DRIVER_HELP: &str =
    "Install a WinUSB driver for it (for example with Zadig), then unplug it and plug it in again.";

/// A problem of the connection on the page: what it is, and what to do.
pub(crate) fn problem(
    reason: &DeviceProblemReason,
    kind: DeviceKind,
) -> (&'static str, &'static str) {
    match reason {
        DeviceProblemReason::RootUnbound => match kind {
            DeviceKind::Folder => (
                "The folder isn’t where it was.",
                "It was moved, or the library now lives on another machine. Choose the \
                    folder again so Ritornel can reconnect to it.",
            ),
            DeviceKind::Portable => (
                "Its storage isn’t known here.",
                "Plug it in again to have it read.",
            ),
        },
        DeviceProblemReason::UnsupportedDriver => (
            "It is connected, but the system driver blocks direct USB access.",
            WINUSB_DRIVER_HELP,
        ),
        // From a newer hub: what it is, this app cannot say.
        DeviceProblemReason::Unrecognized(_) => ("Something keeps it from being reached.", ""),
    }
}

/// What to do about an attention, then since when it has been so: "Since
/// 3 May." alone when there is nothing to do.
pub(crate) fn since(then: &str, when: &str) -> String {
    if then.is_empty() {
        format!("Since {when}.")
    } else {
        format!("{then} Since {when}.")
    }
}

/// An attention reason, on a device's tab or pill.
fn attention_state(reason: &DeviceAttentionCode) -> &'static str {
    use DeviceAttentionCode as Code;
    match reason {
        Code::DoesNotFit => "Not enough space",
        Code::Conflict => "Files need a choice",
        Code::ManyChanges => "A lot would change",
        Code::PathsBlocked => "Files in the way",
        Code::RecordBehind => "Synced elsewhere since",
        Code::StorageChanged => "Storage changed",
        Code::AnotherDevices => "Another device’s storage",
        Code::AskToSync => "Ready to sync",
        Code::Connect => "Time to connect it",
        Code::RootUnbound => "Folder not found",
        Code::UnsupportedDriver => "Needs a USB driver",
        Code::ReplayGainUnread => "Waiting for the library",
        Code::LogTooLong => "Play log is too long",
        Code::SyncFailed => "Last sync failed",
        Code::SyncFailedInPart => "Some files failed",
        Code::SyncCutOff => "Last sync was cut off",
        Code::ReadFailed => "Couldn’t be read",
        Code::BadRule => "A rule can’t be read",
        Code::LoggingOff => "Plays are being lost",
        Code::Unrecognized(_) => "Needs a look",
    }
}

/// An attention reason on the page: what it is, and what to do about it.
pub(crate) fn attention(reason: &DeviceAttentionCode) -> (&'static str, &'static str) {
    use DeviceAttentionCode as Code;
    match reason {
        Code::DoesNotFit => (
            "What’s chosen doesn’t all fit.",
            "Sync what fits, in order, or choose less or a smaller format under Rules.",
        ),
        Code::Conflict => (
            "Some files need a choice.",
            "They aren’t as Ritornel left them, or it can’t make them again. Nothing is \
                done to them until you choose.",
        ),
        Code::ManyChanges => (
            "A lot would change at once.",
            "More files than usual are missing from it or no longer wanted, so a sync won’t \
                start by itself. Look through the list, then press Sync.",
        ),
        Code::PathsBlocked => (
            "Some tracks are blocked by existing files.",
            "Files already on the device use the same paths as tracks Ritornel wants to \
                copy. Move or remove them so Ritornel can copy those tracks.",
        ),
        Code::RecordBehind => (
            "It has been synced since this library’s record of it.",
            "The library may have been restored from a backup. Start fresh keeps your rules \
                and settings. Files already on it are left alone.",
        ),
        Code::StorageChanged => (
            "Its storage was erased or replaced.",
            "Start fresh keeps your rules and settings and syncs from scratch. Files \
                already on it are left alone.",
        ),
        Code::AnotherDevices => (
            "This storage was set up for another device.",
            "Start fresh claims it for this device and keeps your rules and settings. Files \
                already on it are left alone.",
        ),
        Code::AskToSync => (
            "It’s ready to sync.",
            "Look through what would change, then press Sync.",
        ),
        Code::Connect => (
            "It hasn’t been connected for a while.",
            "Connect it to read its plays and bring it up to date.",
        ),
        Code::RootUnbound => (
            "The folder isn’t where it was.",
            "Choose the folder again so Ritornel can reconnect to it.",
        ),
        Code::UnsupportedDriver => (
            "The system USB driver blocks direct access to this device.",
            WINUSB_DRIVER_HELP,
        ),
        Code::LogTooLong => (
            "Its play log is too long to read.",
            "A sync would lose the plays in it, so none can start. Move the log off the \
                device and connect it again, or turn off Import plays under History.",
        ),
        Code::ReplayGainUnread => (
            "The library’s volume levels are still being read.",
            "They’re part of every file’s tags. What a sync would do is worked out once \
                they’re read, which needs nothing from you.",
        ),
        Code::SyncFailed => (
            "The last sync failed.",
            "Files already copied were kept. Press Sync to try again.",
        ),
        Code::SyncFailedInPart => (
            "Some files weren’t synced.",
            "Everything else is done. Failed, under Changes, says why for each.",
        ),
        Code::SyncCutOff => (
            "The last sync was cut off.",
            "Its plays were saved first, and every verified file was kept. Sync again to finish.",
        ),
        Code::ReadFailed => (
            "It couldn’t be read.",
            "Unplug it and plug it in again. If it keeps failing, its storage may need to \
                be repaired.",
        ),
        Code::BadRule => (
            "One of its rules can’t be read by this version.",
            "Remove or change it under Rules. Nothing is synced until then.",
        ),
        Code::LoggingOff => (
            "Plays on it are being lost.",
            "Playback logging is off. On the player, open Settings, Playback Settings, \
                Logging, and turn it on. Then connect it again.",
        ),
        // From a newer hub: its colour says how much it matters.
        Code::Unrecognized(_) => ("Something about it needs a look.", ""),
    }
}

/// Colour of a single attention reason from the severity the hub assigned it.
pub(crate) fn attention_status(level: DeviceAttentionLevel) -> Status {
    match level {
        DeviceAttentionLevel::Failed => Status::Fail,
        DeviceAttentionLevel::NeedsYou => Status::Need,
        DeviceAttentionLevel::None => Status::Quiet,
    }
}

/// Why an action was not done.
pub(crate) fn error(code: &SyncActionErrorCode) -> &'static str {
    use SyncActionErrorCode as Code;
    match code {
        Code::Undecided => "Waiting for a choice.",
        Code::Blocked => "It can’t be sent.",
        Code::SkipRetags => "Left for another day.",
        Code::NoSpace => "There was no room left.",
        Code::PathTaken => "Another file is in its place.",
        Code::ChangedOnDevice => "It changed on the device.",
        Code::MasterGone => "The library no longer has it.",
        Code::MasterUnavailable => "Its file can’t be reached. Its folder may be offline.",
        Code::NoEncoder => "The hub has no encoder for this format.",
        Code::CoverUnavailable => "Its cover couldn’t be read.",
        Code::PrepareFailed => "It couldn’t be made.",
        Code::ReadFailed => "Its play count couldn’t be read, so it was left as it was.",
        Code::WriteFailed => "It couldn’t be written.",
        Code::DigestMismatch => "What was written didn’t match, so it was discarded.",
        Code::Stopped => "The sync was stopped first.",
        Code::CutOff => "The device was disconnected.",
        Code::NotAuthorized => "The device wasn’t authorized for writing.",
        Code::NoTrack => "That track isn’t available to send.",
        Code::EpochEnded => "The device was started fresh before this finished.",
        Code::Unrecognized(_) => "It wasn’t done.",
    }
}

/// What a device said of itself that is worth knowing, where this app
/// knows what that is.
pub(crate) fn note(note: &DeviceProbeNote) -> Option<&'static str> {
    match note {
        DeviceProbeNote::DatabaseManual => Some(
            "Rockbox’s database doesn’t show new music until it’s updated: Settings → \
             General Settings → Database → Update Now. Auto Update there does it by itself, \
             with Directory Cache on.",
        ),
        DeviceProbeNote::SidecarsPresent => Some(
            "Files starting with “._” are on it, which Rockbox shows as broken tracks. Those \
             Ritornel didn’t cause are left alone.",
        ),
        DeviceProbeNote::Unrecognized(_) => None,
    }
}

// ---------------------------------------------------------------- its facts

/// The speed of a connection, where this app knows it.
pub(crate) fn speed(speed: &DeviceSpeed) -> Option<&'static str> {
    match speed {
        DeviceSpeed::Full => Some("USB 1"),
        DeviceSpeed::High => Some("USB 2.0"),
        DeviceSpeed::Super => Some("USB 3"),
        DeviceSpeed::Unrecognized(_) => None,
    }
}

fn mode(mode: &DeviceMode) -> Option<&'static str> {
    match mode {
        DeviceMode::RockboxUsb => Some("Rockbox USB mode"),
        DeviceMode::DiskMode => Some("Disk Mode"),
        DeviceMode::Mtpz => Some("MTP"),
        DeviceMode::Unrecognized(_) => None,
    }
}

/// What is known of a device, behind its name: each fact that is known,
/// under what it is a fact of. Where a folder is has a line of its own.
pub(crate) fn about(detail: &DeviceDetail, host: Option<&str>) -> Vec<(&'static str, String)> {
    let facts = &detail.facts;
    let connection = &detail.device.connection;
    let mut rows: Vec<(&'static str, String)> = Vec::new();
    let mut add = |what, fact: Option<String>| {
        rows.extend(
            fact.filter(|fact| !fact.is_empty())
                .map(|fact| (what, fact)),
        );
    };
    if detail.device.kind == DeviceKind::Portable {
        add("Player", facts.model.clone());
        add("Firmware", facts.firmware.clone());
    }
    add("Folder", facts.path.clone());
    add("File system", facts.filesystem.clone());
    add("Capacity", facts.capacity_bytes.map(size));
    add("Layout", layout(&detail.device.family, &facts.music_root));
    let how: Vec<&str> = (connection.speed.as_ref().and_then(speed).into_iter())
        .chain(connection.mode.as_ref().and_then(mode))
        .collect();
    add("Connection", Some(how.join(" · ")));
    add("Connected to", host.map(str::to_owned));
    rows
}

/// How a device's last run ended, under its name: when, and how far it came
/// where that was not all the way. What it did when it did everything is
/// the Changes tile's to say.
pub(crate) fn last_run(detail: &DeviceDetail, clock: &Clock) -> String {
    let Some(last) = detail.device.last_sync else {
        return "Not synced yet".to_owned();
    };
    let at = when(last.at_ms, clock);
    let done = (last.actions_total > 0).then(|| {
        let mut done = format!(
            "{} of {} done",
            thousands(last.actions_done),
            thousands(last.actions_total)
        );
        if last.actions_failed > 0 {
            done.push_str(&format!(", {} failed", thousands(last.actions_failed)));
        }
        done
    });
    let how = match last.outcome {
        DeviceOutcome::Complete => return format!("Last synced {at}"),
        DeviceOutcome::NotStarted => return format!("Last tried {at}"),
        DeviceOutcome::FailedInPart => "Last synced",
        DeviceOutcome::CutOff => "Cut off",
        DeviceOutcome::Stopped => "Stopped",
        DeviceOutcome::Failed => "Failed",
    };
    match done {
        Some(done) => format!("{how} {at} · {done}"),
        None => format!("{how} {at}"),
    }
}

/// What is left to do on the player after a sync: its database is updated by
/// hand, and a run `wrote` something since it was connected.
pub(crate) fn after_sync(detail: &DeviceDetail, wrote: bool) -> Option<&'static str> {
    let manual = detail
        .probe
        .as_ref()
        .is_some_and(|probe| probe.notes.contains(&DeviceProbeNote::DatabaseManual));
    (manual && wrote && super::model::active_run(detail).is_none())
        .then_some("On the player: Database → Update Now")
}

/// Whether the last run did not start because the plan had changed before the
/// device was read again. Nothing was written, and the plan shown is the new one.
pub(crate) fn plan_had_changed(detail: &DeviceDetail) -> bool {
    detail.device.setup != DeviceSetup::Ignored
        && detail.run.as_ref().is_some_and(|run| {
            run.outcome == Some(DeviceOutcome::NotStarted)
                && run
                    .error
                    .as_ref()
                    .is_some_and(|err| err.code == SyncRunErrorCode::PlanStale)
        })
}

/// The step a run is at.
pub(crate) fn step(run: &SyncRun) -> Option<&SyncStepName> {
    let running = |state| run.steps.iter().find(move |step| step.state == state);
    running(SyncStepState::Running)
        // Between two steps, it is about to begin the next.
        .or_else(|| running(SyncStepState::ToCome))
        .map(|step| &step.step)
}

/// What a run is doing at a step other than its copy, which names its track.
pub(crate) fn step_words(step: Option<&SyncStepName>, stopping: bool) -> &'static str {
    if stopping {
        return "Stopping";
    }
    match step {
        Some(SyncStepName::Read) => "Reading the device and saving its plays",
        Some(SyncStepName::Plan) => "Checking the plan",
        Some(SyncStepName::BeginAgain) => "Setting up the device",
        Some(SyncStepName::Copy) => "Copying",
        Some(SyncStepName::Finish) | None => "Finishing",
        Some(SyncStepName::Unrecognized(_)) => "Syncing",
    }
}

/// How far a run's copy has come: its changes and its bytes, each as done of
/// all, and how fast it goes and how long is left once those are known. A
/// part with nothing to say is left out, so that none is ever a zero.
pub(crate) fn progress(run: &SyncRun) -> String {
    let mut parts = vec![format!(
        "{} of {}",
        thousands(run.actions_done),
        plural(run.actions_total, "change")
    )];
    // A run that only removes has no bytes to count.
    if run.bytes_total > 0 {
        parts.push(format!(
            "{} of {}",
            size(run.bytes_done.min(run.bytes_total)),
            size(run.bytes_total)
        ));
    }
    if let Some(rate) = run.rate_bytes_per_sec.filter(|rate| *rate > 0) {
        parts.push(format!("{}/s", size(rate)));
    }
    if let Some(eta) = run.eta_ms.filter(|eta| *eta > 0) {
        parts.push(format!("{} left", span(eta)));
    }
    parts.join(" · ")
}

/// How far a run has come as `(done, total)`: bytes when the run writes
/// bytes, or actions once its copy step begins on a zero-byte run (removals
/// or in-place retags).
pub(crate) fn run_progress(run: &SyncRun) -> (u64, u64) {
    if run.bytes_total > 0 {
        (run.bytes_done, run.bytes_total)
    } else if matches!(step(run), Some(SyncStepName::Copy | SyncStepName::Finish))
        && run.actions_total > 0
    {
        (run.actions_done, run.actions_total)
    } else {
        (0, 0)
    }
}

/// How long a plan's copy would take, where there is one and that is known:
/// "4 min", or "about 4 min" of figures that are estimated.
pub(crate) fn copy_time(figures: &DeviceFigures) -> Option<String> {
    (figures.to_copy_bytes > 0 && figures.estimated_ms > 0).then(|| {
        let time = span(figures.estimated_ms);
        if figures.exact {
            time
        } else {
            format!("about {time}")
        }
    })
}

// ------------------------------------------------------------- the settings

pub(crate) fn on_connect(choice: DeviceOnConnect) -> &'static str {
    match choice {
        DeviceOnConnect::Nothing => "Do Nothing",
        DeviceOnConnect::Ask => "Ask to Sync",
        DeviceOnConnect::Sync => "Sync",
    }
}

pub(crate) fn on_library_change(choice: DeviceOnLibraryChange) -> &'static str {
    match choice {
        DeviceOnLibraryChange::Nothing => "Do nothing",
        DeviceOnLibraryChange::Sync => "Sync",
    }
}

/// The clock a player writes its play log in, as its menu has it.
pub(crate) fn log_clock(clock: DeviceLogClock) -> &'static str {
    match clock {
        DeviceLogClock::Local => "Local Time",
        DeviceLogClock::Utc => "UTC",
    }
}

pub(crate) fn when_full(choice: DeviceWhenFull) -> &'static str {
    match choice {
        DeviceWhenFull::Ask => "Ask first",
        DeviceWhenFull::Fill => "Sync what fits",
    }
}

pub(crate) fn purpose(purpose: DevicePurpose) -> &'static str {
    match purpose {
        DevicePurpose::CarStereo => "Car stereo",
        DevicePurpose::Phone => "Phone",
        DevicePurpose::OtherPlayer => "Other player",
        DevicePurpose::PlainCopy => "Plain copy",
    }
}

pub(crate) fn group_by(by: DeviceGroupBy) -> &'static str {
    match by {
        DeviceGroupBy::Album => "By album",
        DeviceGroupBy::Artist => "By artist",
        DeviceGroupBy::Track => "By track",
        DeviceGroupBy::Rule => "By rule",
    }
}

/// A device's format, as its menu has it.
pub(crate) fn format(format: &DeviceFormat) -> String {
    match format {
        DeviceFormat::Lossless {
            hi_res: DeviceHiRes::AsIs,
        } => "Lossless, as it is".to_owned(),
        DeviceFormat::Lossless {
            hi_res: DeviceHiRes::Cd,
        } => "Lossless, up to 16-bit 44.1 kHz".to_owned(),
        DeviceFormat::Encode { target } => target_name(target),
    }
}

/// A device's format as the hub says it, which a newer hub may name in a way
/// this version cannot read.
pub(crate) fn open_format(format: &OpenValue<DeviceFormat>) -> String {
    format
        .known()
        .map_or_else(|| "Not known to this version".to_owned(), self::format)
}

/// What a rule a newer hub holds, and this version cannot read, is shown as.
pub(crate) const UNREADABLE_RULE: &str = "A rule this version of the app can’t show";

fn target_name(target: &DeviceLossyTarget) -> String {
    match target {
        DeviceLossyTarget::Mp3 { mode: Mp3::V0 } => "MP3 V0".to_owned(),
        DeviceLossyTarget::Mp3 { mode: Mp3::V2 } => "MP3 V2".to_owned(),
        DeviceLossyTarget::Mp3 {
            mode: Mp3::Cbr { bitrate_kbps },
        } => format!("MP3 {bitrate_kbps} kbps"),
        DeviceLossyTarget::Opus { bitrate_kbps, .. } => format!("Opus {bitrate_kbps} kbps"),
    }
}

/// Whether a format makes MP3s, which may end in an ID3v1 tag.
pub(crate) fn makes_mp3(format: &DeviceFormat) -> bool {
    matches!(
        format,
        DeviceFormat::Encode {
            target: DeviceLossyTarget::Mp3 { .. }
        }
    )
}

/// A picture's size in a file or on a device, as its menu has it.
pub(crate) fn cover(px: Option<u32>, embedded: bool) -> String {
    match (px, embedded) {
        (None, _) => "None".to_owned(),
        (Some(px), true) => format!("Embedded, {px} px"),
        (Some(px), false) => format!("{px} px"),
    }
}

/// How files are laid out on a device, where this app knows its family.
pub(crate) fn layout(family: &DeviceFamily, music_root: &str) -> Option<String> {
    let said = match family {
        DeviceFamily::Zune => "Managed by the device",
        DeviceFamily::Folder | DeviceFamily::Rockbox => "Artist / Album / 01 Title",
        DeviceFamily::Unrecognized(_) => return None,
    };
    Some(match music_root.trim_matches('/') {
        "" => said.to_owned(),
        root => format!("{said}, in {root}"),
    })
}

// ----------------------------------------------------------------- rules

/// What a rule names, in a few words. `name` is what its one artist,
/// record or song is called, where that is known.
pub(crate) fn rule(spec: &SyncRuleSpec, name: Option<&str>) -> String {
    let what = query(&spec.query, name);
    match spec.limit {
        Some(limit) => {
            let one = match spec.list {
                ListKind::Albums => "album",
                ListKind::Artists => "artist",
                ListKind::Tracks => "track",
                ListKind::Unrecognized(_) => "item",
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
        .map(|sort| &sort.key);
    let text = query
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| format!("“{text}”"));
    // Avoid doubled phrasing when a built-in rule pairs a recency filter with
    // its matching sort order.
    if let Some(filter) = &query.filter
        && filter.version == ritornel_contract::FILTER_VERSION
    {
        match (order, &filter.predicate) {
            (Some(SortKey::Added), Predicate::AddedWithin { days }) => {
                let mut parts = vec![format!("Added in the last {}", days_said(*days))];
                parts.extend(text);
                return parts.join(", ");
            }
            (Some(SortKey::Plays), Predicate::PlayedWithin { days }) => {
                let mut parts = vec![format!("Most played in the last {}", days_said(*days))];
                parts.extend(text);
                return parts.join(", ");
            }
            _ => {}
        }
    }
    let filter = query.filter.as_ref().map(|filter| filtered(filter, name));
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

/// Several things a rule names: what the first is called and how many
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
        Predicate::Plays { .. } | Predicate::PlayedDuring { .. } | Predicate::Released { .. } => {
            "Library filter unavailable for devices".to_owned()
        }
        Predicate::OfKind { kind } => kind_name(*kind).to_owned(),
        Predicate::Artists { artist_ids } => named(artist_ids.len(), "artist", name),
        Predicate::Albums { albums } => named(albums.len(), "album", name),
        Predicate::Tracks {
            track_ids: appearance_ids,
        } => named(appearance_ids.len(), "track", name),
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
pub(crate) fn kind(kind: SyncActionKind, reason: Option<&SyncActionReason>) -> &'static str {
    match kind {
        SyncActionKind::Add => "Add",
        SyncActionKind::Replace => match reason {
            Some(SyncActionReason::Tags | SyncActionReason::Cover) => "Retag",
            _ => "Replace",
        },
        SyncActionKind::Retag => "Retag",
        SyncActionKind::Remove => "Remove",
        SyncActionKind::Conflict => "Conflict",
        SyncActionKind::Blocked => "Can’t send",
    }
}

/// Why an action is there, where that says more than what it does.
pub(crate) fn reason(reason: &SyncActionReason) -> Option<&'static str> {
    match reason {
        SyncActionReason::Rule => None,
        SyncActionReason::Tags => Some("tags changed"),
        SyncActionReason::Cover => Some("cover changed"),
        SyncActionReason::Audio => Some("audio changed"),
        SyncActionReason::Format => Some("format changed"),
        SyncActionReason::NotWanted => Some("no longer wanted"),
        SyncActionReason::ChangedOnDevice => Some("changed on the device"),
        SyncActionReason::MasterGone => Some("no longer in the library"),
        SyncActionReason::PathTaken => Some("another file is in its place"),
        SyncActionReason::NoMaster => Some("no file to send"),
        SyncActionReason::NoFormat => Some("not in a format it plays"),
        SyncActionReason::MasterUnavailable => Some("its folder is offline"),
        SyncActionReason::Unrecognized(_) => None,
    }
}

/// What is still to be done to a row of the music on a device, where its
/// pill does not say it all: how many of an album's tracks are to come or
/// go, or why. `tracks` is how many of the row's are on the device.
pub(crate) fn pending(pending: &DevicePendingChange, tracks: u64) -> Option<String> {
    let some = thousands(pending.tracks);
    match pending.kind {
        // What is to be added to an album is not on it yet.
        Some(SyncActionKind::Add) => Some(format!("{some} to add")),
        Some(k @ (SyncActionKind::Remove | SyncActionKind::Replace | SyncActionKind::Retag))
            if pending.tracks < tracks =>
        {
            Some(format!(
                "{some} to {}",
                kind(k, pending.reason.as_ref()).to_lowercase()
            ))
        }
        None => Some(format!("{} to change", plural(pending.tracks, "track"))),
        Some(_) => pending.reason.as_ref().and_then(reason).map(str::to_owned),
    }
}

/// Where an action of a run is.
pub(crate) fn action_state(state: SyncActionState) -> &'static str {
    match state {
        SyncActionState::Waiting => "Waiting",
        SyncActionState::Preparing => "Preparing",
        SyncActionState::Copying => "Copying",
        SyncActionState::Verifying => "Checking",
        SyncActionState::Done => "Done",
        SyncActionState::InDoubt => "Checked next time",
        SyncActionState::Failed => "Failed",
        SyncActionState::Skipped => "Skipped",
    }
}

pub(crate) fn action_status(state: SyncActionState) -> Status {
    match state {
        SyncActionState::Waiting | SyncActionState::Skipped => Status::Quiet,
        SyncActionState::Preparing | SyncActionState::Copying | SyncActionState::Verifying => {
            Status::Working
        }
        SyncActionState::Done => Status::Ok,
        SyncActionState::InDoubt => Status::Need,
        SyncActionState::Failed => Status::Fail,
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
    how: Option<DeviceHow>,
) -> Option<String> {
    match (from, to, how) {
        (Some(from), _, Some(DeviceHow::AsIs)) => Some(codec(from)),
        (Some(from), Some(to), _) if codec(from) != codec(to) => {
            Some(format!("{} → {}", codec(from), codec(to)))
        }
        (Some(one), _, _) | (None, Some(one), _) => Some(codec(one)),
        (None, None, _) => None,
    }
}

// ------------------------------------------------------------------- plays

/// When a play happened: its timestamp, the window it fell within for a
/// counter-based player, or "No time".
pub(crate) fn play_when(play: &DevicePlay, clock: &Clock) -> String {
    if let Some(at) = play.at_ms {
        return when_capital(at, clock);
    }
    match (play.not_before_at_ms, play.not_after_at_ms) {
        (Some(from), Some(to)) => day_range(from, to, clock),
        (None, Some(to)) => format!("Up to {}", day(to, clock)),
        (Some(from), None) => format!("Since {}", day(from, clock)),
        (None, None) => "No time".to_owned(),
    }
}

/// What became of sending a play, and its status.
pub(crate) fn delivery(delivery: &DeviceDelivery) -> (&'static str, Status) {
    match delivery {
        DeviceDelivery::Pending => ("Waiting to be sent", Status::Quiet),
        DeviceDelivery::Sending => ("Being sent", Status::Working),
        DeviceDelivery::Accepted => ("Sent to Last.fm", Status::Ok),
        DeviceDelivery::Ignored => ("Last.fm didn’t count it", Status::Quiet),
        DeviceDelivery::Refused => ("Last.fm refused it", Status::Fail),
        DeviceDelivery::Unknown => ("Sent, no answer", Status::Quiet),
        DeviceDelivery::Withdrawn => ("Taken back", Status::Quiet),
        DeviceDelivery::NotSent { why } => (
            match why {
                DeviceNotSent::TooOld => "History only, too old to send",
                DeviceNotSent::Undated => "History only, no time to trust",
                DeviceNotSent::ClockWrong => "History only, clock was wrong",
                DeviceNotSent::ScrobblingOff => "History only, scrobbling is off",
                DeviceNotSent::Unmatched => "Not matched to your library",
                DeviceNotSent::Unrecognized(_) => "History only",
            },
            Status::Quiet,
        ),
    }
}

/// How many plays came to one delivery, in a few words.
pub(crate) fn delivered(delivery: &DeviceDelivery, count: u64) -> String {
    let words = match delivery {
        DeviceDelivery::Pending => "waiting to be sent",
        DeviceDelivery::Sending => "being sent",
        DeviceDelivery::Accepted => "sent to Last.fm",
        DeviceDelivery::Ignored => "not counted by Last.fm",
        DeviceDelivery::Refused => "refused by Last.fm",
        DeviceDelivery::Unknown => "sent with no answer",
        DeviceDelivery::Withdrawn => "taken back",
        DeviceDelivery::NotSent { why } => match why {
            DeviceNotSent::TooOld => "too old to send",
            DeviceNotSent::Undated => "with no time to trust",
            DeviceNotSent::ClockWrong => "with the clock wrong",
            DeviceNotSent::ScrobblingOff => "kept while scrobbling is off",
            DeviceNotSent::Unmatched => "not matched to your library",
            DeviceNotSent::Unrecognized(_) => "kept in history only",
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

/// The reason a refusal carries for a client to go by, where it has one.
pub(crate) fn refused_for(error: &Error) -> Option<ErrorReason> {
    match error {
        Error::Call(rpc) => rpc.reason(),
        _ => None,
    }
}

/// What is said of a refusal, by the reason it carries.
pub(crate) fn refused(reason: ErrorReason) -> Option<&'static str> {
    Some(match reason {
        ErrorReason::Busy => "It’s busy. Try again in a moment.",
        ErrorReason::NotAttached => "It isn’t connected.",
        ErrorReason::NotRead => "It hasn’t been read yet. Try again in a moment.",
        ErrorReason::Ignored => "It’s ignored.",
        ErrorReason::FolderTaken => "Another device already uses that folder.",
        ErrorReason::LogTooLong => {
            "Its play log is too long to read. Move it off the device, or turn off Import plays."
        }
        ErrorReason::Signature => "The file changed since it was shown.",
        ErrorReason::RulesStale => "Its rules were changed elsewhere. They’ve been refreshed.",
        ErrorReason::ActionsExpired => "That run’s details are no longer kept.",
        ErrorReason::ReplayGainUnread => "The library’s volume levels are still being read.",
        ErrorReason::HubUnreachable => "The hub doesn’t answer.",
        ErrorReason::NoDevices => "This server syncs no devices.",
        ErrorReason::NotBuilt => "This server was built without device sync.",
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

/// Why the device named was not ejected. It goes with everything on its
/// disk, so what is busy may be another.
pub(crate) fn eject_refusal(name: &str, error: &Error) -> String {
    let why = match refused_for(error) {
        Some(ErrorReason::EjectFailed) => {
            return format!("{name} couldn’t be ejected, and isn’t safe to unplug.");
        }
        Some(ErrorReason::NotRemovable) => return format!("{name} can’t be ejected."),
        Some(ErrorReason::NotEjectable) => {
            return format!("{name} doesn’t need ejecting. Unplug it once it’s idle.");
        }
        Some(ErrorReason::Busy) => {
            "It’s busy, or another device on its disk is. Try again in a moment."
        }
        Some(ErrorReason::DiskUnknown) => {
            "What else is on its disk can’t be told, and would go with it."
        }
        Some(ErrorReason::AttachedAgain) => {
            "It may have been connected again since. Press Eject again."
        }
        _ => return format!("{name} wasn’t ejected. {}", refusal(error)),
    };
    format!("{name} wasn’t ejected. {why}")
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
