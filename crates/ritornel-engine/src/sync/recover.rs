//! What the last run left: which run a device's marker names, and what became
//! of each action it was asked for.

use ritornel_device::{RootMarker, Signature, Token};

/// A run the library holds, as a marker's is looked up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownRun {
    /// Whether it ended complete.
    pub complete: bool,
    /// The marker it said it was about to write.
    pub expected_marker: Option<String>,
}

/// What a device's marker says of the library's record of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerState {
    /// It was never adopted.
    New,
    /// It is as the library has it.
    Current,
    /// It names a run that wrote it and crashed before that was recorded:
    /// the run is complete.
    Finished(Token),
    /// The storage is another, or was made anew: the epoch has ended, and
    /// everything is added again.
    EpochEnded,
    /// It is another target's.
    Foreign(Token),
    /// The device was synced by a library that knew more than this one, as
    /// after a restore. Nothing is written until a person says so.
    RecordBehind,
}

impl MarkerState {
    /// Whether a sync of the device begins a new epoch of its storage, in
    /// which everything on it now is a file Ritornel did not write: its
    /// record is of none of it. Nothing is written to it until a person says
    /// so, and no sync of it starts by itself.
    pub const fn needs_adopting(self) -> bool {
        match self {
            Self::New | Self::EpochEnded | Self::Foreign(_) | Self::RecordBehind => true,
            Self::Current | Self::Finished(_) => false,
        }
    }
}

/// Why `adopt` is not as the device needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadAdopt {
    /// The device is new, its marker is gone or is another's, or the record
    /// is behind it: a sync has to say that it begins again.
    Required,
    /// The library's record is of this storage, and beginning again would
    /// give up every file on it.
    Refused,
}

impl std::fmt::Display for BadAdopt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Required => "the device is not this library's yet: adopt is required",
            Self::Refused => "the device is this library's already: adopt is refused",
        })
    }
}

impl std::error::Error for BadAdopt {}

/// Checks what a sync says of adopting a device. `set_up` is whether it was
/// set up before.
pub fn check_adopt(adopt: bool, set_up: bool, state: MarkerState) -> Result<(), BadAdopt> {
    match (adopt, !set_up || state.needs_adopting()) {
        (false, true) => Err(BadAdopt::Required),
        (true, false) => Err(BadAdopt::Refused),
        _ => Ok(()),
    }
}

/// What the marker `text` on a device says of `target`, whose open epoch is
/// `epoch` (its number and root). `run` finds a run the library holds.
pub fn marker_state(
    target: Token,
    epoch: Option<(u64, Token)>,
    text: Option<&str>,
    run: impl FnOnce(Token) -> Option<KnownRun>,
) -> MarkerState {
    let marker = text.and_then(|text| RootMarker::parse(text).ok());
    let Some(marker) = marker else {
        return match epoch {
            Some(_) => MarkerState::EpochEnded,
            None => MarkerState::New,
        };
    };
    if marker.target != target {
        return MarkerState::Foreign(marker.target);
    }
    let Some((number, root)) = epoch else {
        return MarkerState::RecordBehind;
    };
    if marker.epoch != number || marker.root != root {
        // An epoch the library does not know yet is one it has forgotten.
        return if marker.epoch >= number {
            MarkerState::RecordBehind
        } else {
            MarkerState::EpochEnded
        };
    }
    let Some(last) = marker.run else {
        return MarkerState::Current;
    };
    match run(last) {
        Some(known) if known.complete => MarkerState::Current,
        Some(known) if known.expected_marker.as_deref() == text => MarkerState::Finished(last),
        _ => MarkerState::RecordBehind,
    }
}

/// What an issued action was to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssuedKind {
    Add,
    Replace,
    Remove,
}

/// An action a device was asked for, and what came of it was not recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issued {
    /// What it was to do.
    pub kind: IssuedKind,
    /// Whether what it writes goes where what it destroys was.
    pub same_path: bool,
    /// What it might destroy.
    pub expect_old: Option<Signature>,
    /// What it was to leave.
    pub expect_new: Option<Signature>,
}

/// What is on the device now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Found {
    /// At the path it writes.
    pub new: Option<Signature>,
    /// At the path of what it destroys.
    pub old: Option<Signature>,
}

/// What became of an issued action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// It was done. The old file may be there still, under another name.
    Done { old_remains: bool },
    /// It was not: the next plan takes it up.
    NotDone,
    /// The old file was deleted and the new one never landed.
    OldGone,
    /// Something else is there. Nothing is touched.
    Conflict(Option<Signature>),
}

/// What became of an action, from what the device shows.
pub fn settle(issued: &Issued, found: Found) -> Settled {
    let is = |found: Option<Signature>, expected: Option<Signature>| {
        found.is_some() && found == expected
    };
    match issued.kind {
        IssuedKind::Add => match found.new {
            _ if is(found.new, issued.expect_new) => Settled::Done { old_remains: false },
            None => Settled::NotDone,
            other => Settled::Conflict(other),
        },
        IssuedKind::Remove => match found.old {
            None => Settled::Done { old_remains: false },
            _ if is(found.old, issued.expect_old) => Settled::NotDone,
            other => Settled::Conflict(other),
        },
        IssuedKind::Replace if issued.same_path => match found.new {
            _ if is(found.new, issued.expect_new) => Settled::Done { old_remains: false },
            _ if is(found.new, issued.expect_old) => Settled::NotDone,
            None => Settled::OldGone,
            other => Settled::Conflict(other),
        },
        IssuedKind::Replace => match (found.new, found.old) {
            (new, None) if is(new, issued.expect_new) => Settled::Done { old_remains: false },
            (new, old) if is(new, issued.expect_new) && is(old, issued.expect_old) => {
                Settled::Done { old_remains: true }
            }
            (None, old) if is(old, issued.expect_old) => Settled::NotDone,
            (None, None) => Settled::OldGone,
            (new, old) => {
                Settled::Conflict(old.filter(|old| Some(*old) != issued.expect_old).or(new))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use ritornel_device::Digest;

    use super::*;

    const TARGET: Token = Token([1; 16]);
    const ROOT: Token = Token([2; 16]);
    const RUN: Token = Token([3; 16]);

    fn marker() -> RootMarker {
        RootMarker {
            target: TARGET,
            root: ROOT,
            epoch: 4,
            run: Some(RUN),
        }
    }

    fn state(
        epoch: Option<(u64, Token)>,
        marker: Option<RootMarker>,
        known: Option<KnownRun>,
    ) -> MarkerState {
        let text = marker.map(|marker| marker.to_text());
        marker_state(TARGET, epoch, text.as_deref(), |run| {
            assert_eq!(run, RUN);
            known
        })
    }

    fn run(complete: bool, expected: Option<RootMarker>) -> Option<KnownRun> {
        Some(KnownRun {
            complete,
            expected_marker: expected.map(|marker| marker.to_text()),
        })
    }

    #[test]
    fn a_marker_tells_a_current_record_from_one_that_is_behind() {
        let here = Some((4, ROOT));
        assert_eq!(state(None, None, None), MarkerState::New);
        assert_eq!(state(here, None, None), MarkerState::EpochEnded);
        assert_eq!(
            marker_state(TARGET, here, Some("not a marker"), |_| None),
            MarkerState::EpochEnded
        );
        assert_eq!(
            state(here, Some(marker()), run(true, None)),
            MarkerState::Current
        );
        let adopted = RootMarker {
            run: None,
            ..marker()
        };
        assert_eq!(state(here, Some(adopted), None), MarkerState::Current);
        // A crash after the marker was written, and before that was recorded.
        assert_eq!(
            state(here, Some(marker()), run(false, Some(marker()))),
            MarkerState::Finished(RUN)
        );
        // It was about to write another.
        assert_eq!(
            state(here, Some(marker()), run(false, Some(adopted))),
            MarkerState::RecordBehind
        );
        for known in [None, run(false, None)] {
            assert_eq!(
                state(here, Some(marker()), known),
                MarkerState::RecordBehind
            );
        }
        // A library from before the target was adopted, or adopted again.
        assert_eq!(state(None, Some(marker()), None), MarkerState::RecordBehind);
        assert_eq!(
            state(Some((3, Token([9; 16]))), Some(marker()), None),
            MarkerState::RecordBehind
        );
        // The card of an older epoch, or of another target.
        assert_eq!(
            state(Some((5, Token([9; 16]))), Some(marker()), None),
            MarkerState::EpochEnded
        );
        let other = RootMarker {
            target: Token([8; 16]),
            ..marker()
        };
        assert_eq!(
            state(here, Some(other), None),
            MarkerState::Foreign(Token([8; 16]))
        );
    }

    #[test]
    fn a_sync_adopts_a_device_that_needs_it_and_no_other() {
        for state in [
            MarkerState::New,
            MarkerState::EpochEnded,
            MarkerState::Foreign(ROOT),
            MarkerState::RecordBehind,
        ] {
            for set_up in [false, true] {
                assert_eq!(check_adopt(true, set_up, state), Ok(()));
                assert_eq!(
                    check_adopt(false, set_up, state),
                    Err(BadAdopt::Required),
                    "{state:?}"
                );
            }
        }
        for state in [MarkerState::Current, MarkerState::Finished(RUN)] {
            assert_eq!(check_adopt(false, true, state), Ok(()));
            assert_eq!(check_adopt(true, true, state), Err(BadAdopt::Refused));
        }
        // One that was never set up is new, whatever is on it.
        assert_eq!(
            check_adopt(false, false, MarkerState::Current),
            Err(BadAdopt::Required)
        );
    }

    fn signature(n: u8) -> Signature {
        Signature {
            bytes: u64::from(n),
            sampled: Digest([n; 32]),
        }
    }

    #[test]
    fn what_a_device_shows_settles_every_issued_action() {
        use IssuedKind::{Add, Remove, Replace};
        const OLD: u8 = 1;
        const NEW: u8 = 2;
        const ODD: u8 = 3;
        let done = Settled::Done { old_remains: false };
        let conflict = Settled::Conflict(Some(signature(ODD)));
        for (kind, same_path, new, old, settled) in [
            (Add, true, Some(NEW), None, done),
            (Add, true, None, None, Settled::NotDone),
            (Add, true, Some(ODD), None, conflict),
            (Remove, true, None, None, done),
            (Remove, true, None, Some(OLD), Settled::NotDone),
            (Remove, true, None, Some(ODD), conflict),
            (Replace, true, Some(NEW), Some(NEW), done),
            (Replace, true, Some(OLD), Some(OLD), Settled::NotDone),
            (Replace, true, None, None, Settled::OldGone),
            (Replace, true, Some(ODD), Some(ODD), conflict),
            (Replace, false, Some(NEW), None, done),
            (
                Replace,
                false,
                Some(NEW),
                Some(OLD),
                Settled::Done { old_remains: true },
            ),
            (Replace, false, None, Some(OLD), Settled::NotDone),
            (Replace, false, None, None, Settled::OldGone),
            (Replace, false, Some(NEW), Some(ODD), conflict),
            (Replace, false, Some(ODD), Some(OLD), conflict),
            (Replace, false, Some(ODD), None, conflict),
            (Replace, false, None, Some(ODD), conflict),
        ] {
            let issued = Issued {
                kind,
                same_path,
                expect_old: (kind != Add).then(|| signature(OLD)),
                expect_new: (kind != Remove).then(|| signature(NEW)),
            };
            let found = Found {
                new: new.map(signature),
                old: old.map(signature),
            };
            assert_eq!(settle(&issued, found), settled, "{kind:?} {found:?}");
        }
    }
}
