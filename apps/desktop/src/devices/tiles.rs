//! The four tiles of a device's page: Changes, Rules, History and On device,
//! always in that order and each always about the same thing. They are the
//! page's tabs: a tile says how its part stands in a figure and a few words,
//! and opens it. What is done to a device comes first, then what decides
//! it, then what came of it. Every figure has one home: how much there is to
//! do is Changes', what is wanted Rules', what is there On device's, and
//! bytes and room the bar's.

use ritornel_contract::{
    SyncDeviceDetail, SyncDeviceOutcome, SyncDeviceRole, SyncDeviceRuleSpec, SyncDeviceSettings,
    SyncDeviceStepName,
};

use super::changes;
use super::model::{Open, View};
use super::words::{self, size, span};
use crate::settings::words::{Clock, when};
use crate::theme::Status;
use crate::words::{plural, thousands};

/// What a tile says where there is nothing to count.
const DASH: &str = "—";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Tile {
    pub(super) view: View,
    pub(super) label: &'static str,
    pub(super) value: String,
    pub(super) sub: String,
    /// What the words under the figure say went wrong or waits, after its
    /// mark.
    pub(super) status: Option<Status>,
    /// Whether the figure is as the device was when last seen.
    pub(super) stale: bool,
    /// Whether its part has something waiting to be done, said by a dot
    /// beside its label whichever part is shown.
    pub(super) waits: bool,
}

impl Tile {
    fn new(
        view: View,
        label: &'static str,
        value: impl Into<String>,
        sub: impl Into<String>,
    ) -> Self {
        Self {
            view,
            label,
            value: value.into(),
            sub: sub.into(),
            status: None,
            stale: false,
            waits: false,
        }
    }

    /// Whether the figure says there is nothing, and is drawn quietly.
    pub(super) fn quiet(&self) -> bool {
        self.stale || matches!(self.value.as_str(), "None" | "Off" | DASH)
    }
}

/// The tiles of a device, as it stands. A device with no plays has no
/// History.
pub(super) fn of(
    open: &Open,
    detail: &SyncDeviceDetail,
    settings: &SyncDeviceSettings,
    specs: &[SyncDeviceRuleSpec],
    clock: &Clock,
) -> Vec<Tile> {
    // What was last seen of a device that is away is said, and said quietly.
    let stale = !detail.device.connection.attached && open.running().is_none();
    let mut tiles = vec![
        Tile {
            stale,
            ..changes(open, detail)
        },
        rules(detail, specs),
    ];
    if detail.capabilities.plays {
        tiles.push(history(detail, settings, clock));
    }
    tiles.push(Tile {
        stale,
        ..on_device(detail)
    });
    tiles
}

fn changes(open: &Open, detail: &SyncDeviceDetail) -> Tile {
    let tile = |value: String, sub: String| Tile::new(View::Changes, "Changes", value, sub);
    if let Some(run) = open.running() {
        let step = words::step(run);
        let copying = step == Some(SyncDeviceStepName::Copy);
        let written = copying || step == Some(SyncDeviceStepName::Finish);
        let (value, of) = if run.bytes_total == 0 && run.actions_total > 0 {
            (
                if written {
                    plural(run.actions_done, "change")
                } else {
                    DASH.to_owned()
                },
                format!("of {}", thousands(run.actions_total)),
            )
        } else {
            (
                if written {
                    size(run.bytes_done)
                } else {
                    DASH.to_owned()
                },
                format!("of {}", size(run.bytes_total)),
            )
        };
        if run.actions_failed > 0 {
            return Tile {
                status: Some(Status::Fail),
                ..tile(value, format!("{} failed", thousands(run.actions_failed)))
            };
        }
        let sub = match run.eta_ms.filter(|eta| copying && *eta > 0) {
            Some(eta) => format!("{of} · {} left", span(eta)),
            None => of,
        };
        return tile(value, sub);
    }
    let Some(plan) = &detail.plan else {
        let sub = if detail.device.connection.attached {
            "being worked out"
        } else {
            "worked out when connected"
        };
        return tile(DASH.to_owned(), sub.to_owned());
    };
    let figures = if open.skips_retags() {
        plan.figures_skipping_retags
    } else {
        plan.figures
    };
    let counts = &plan.counts;
    // What the last run left undone is the first thing to know of the next.
    let failed = detail
        .device
        .last_sync
        .filter(|last| last.outcome != SyncDeviceOutcome::Complete)
        .map(|last| last.actions_failed)
        .filter(|failed| *failed > 0);
    // Said in place of what the tile would say, and before how long the
    // next would take, which is still worth knowing.
    let after_failure = |made: Tile, then: Option<&str>| match failed {
        Some(failed) => {
            let failed = format!("{} failed last time", thousands(failed));
            Tile {
                sub: match then {
                    Some(then) => format!("{failed} · {then}"),
                    None => failed,
                },
                status: Some(Status::Fail),
                ..made
            }
        }
        None => made,
    };
    // Something to copy or remove, or a file that needs a choice or cannot
    // be sent, waits on the person.
    let waiting = |made: Tile| Tile {
        waits: true,
        ..made
    };
    if figures.to_copy_bytes > 0 {
        // How long it would take is known of a device that is away too.
        let time = words::copy_time(&figures);
        let sub = match (&time, figures.exact) {
            (Some(time), _) => format!("to copy · {time}"),
            (None, true) => "to copy".to_owned(),
            (None, false) => "to copy, estimated".to_owned(),
        };
        let made = tile(size(figures.to_copy_bytes), sub);
        return waiting(after_failure(made, time.as_deref()));
    }
    if counts.remove.tracks > 0 {
        return waiting(after_failure(
            tile(
                size(counts.remove.bytes),
                format!("to remove · {}", plural(counts.remove.tracks, "track")),
            ),
            None,
        ));
    }
    if counts.retag.tracks > 0 {
        return waiting(after_failure(
            tile(plural(counts.retag.tracks, "track"), "to retag".to_owned()),
            None,
        ));
    }
    if counts.conflict.tracks > 0 {
        let sub = if counts.conflict.tracks == 1 {
            "needs a choice"
        } else {
            "need a choice"
        };
        return waiting(tile(plural(counts.conflict.tracks, "file"), sub.to_owned()));
    }
    if counts.blocked.tracks > 0 {
        return waiting(tile(
            plural(counts.blocked.tracks, "track"),
            "can’t be sent".to_owned(),
        ));
    }
    if changes::all(counts) > 0 {
        // Only what was left for another day.
        return tile("None".to_owned(), "retags skipped".to_owned());
    }
    let sub = match detail.device.last_sync {
        Some(last) if last.actions_done > 0 => {
            format!("last sync {}", plural(last.actions_done, "track"))
        }
        Some(_) => "last sync no changes".to_owned(),
        None => "not synced yet".to_owned(),
    };
    tile("None".to_owned(), sub)
}

fn on_device(detail: &SyncDeviceDetail) -> Tile {
    let facts = &detail.facts;
    if facts.albums > 0 {
        Tile::new(
            View::OnDevice,
            "On device",
            plural(facts.albums, "album"),
            plural(facts.tracks, "track"),
        )
    } else if facts.tracks > 0 {
        Tile::new(
            View::OnDevice,
            "On device",
            plural(facts.tracks, "track"),
            "",
        )
    } else {
        Tile::new(View::OnDevice, "On device", "None", "0 tracks")
    }
}

fn rules(detail: &SyncDeviceDetail, specs: &[SyncDeviceRuleSpec]) -> Tile {
    let rules = specs
        .iter()
        .filter(|spec| spec.role != SyncDeviceRole::Exclude)
        .count() as u64;
    let value = if rules > 0 {
        plural(rules, "rule")
    } else {
        "None".to_owned()
    };
    let tile = |sub: String| Tile::new(View::Rules, "Rules", value.clone(), sub);
    let Some(plan) = &detail.plan else {
        return tile(if rules > 0 {
            String::new()
        } else {
            "nothing chosen".to_owned()
        });
    };
    if !plan.fits {
        let over = detail.room.as_ref().and_then(|room| room.over_bytes);
        return Tile {
            status: Some(Status::Need),
            ..tile(match over {
                Some(over) => format!("{} too much", size(over)),
                None => "doesn’t all fit".to_owned(),
            })
        };
    }
    if plan.wanted.tracks == 0 {
        return tile("nothing chosen".to_owned());
    }
    let count = if plan.wanted.albums > 0 {
        plural(plan.wanted.albums, "album")
    } else {
        plural(plan.wanted.tracks, "track")
    };
    tile(format!("{count} · {}", size(plan.wanted.bytes)))
}

fn history(detail: &SyncDeviceDetail, settings: &SyncDeviceSettings, clock: &Clock) -> Tile {
    let tile = |value: String, sub: String| Tile::new(View::History, "History", value, sub);
    if !settings.read_plays {
        return tile("Off".to_owned(), "plays not imported".to_owned());
    }
    let plays = detail.plays.as_ref();
    let read = plays.and_then(|plays| plays.last_read_ms);
    let count = plays.map_or(0, |plays| plays.count);
    let value = match read {
        Some(_) => plural(count, "play"),
        None if count > 0 => plural(count, "play"),
        None => "None".to_owned(),
    };
    let sub = match read {
        // Today's is told by its time alone, which is all a tile has room
        // for.
        Some(read) => {
            let at = when(read, clock);
            format!("imported {}", at.strip_prefix("today at ").unwrap_or(&at))
        }
        None => "not imported yet".to_owned(),
    };
    tile(value, sub)
}
