//! The library section: whether the listening record advances, the music
//! folders it reads and their scans, the folder of artist pictures, and
//! whether the server watches them for changes. Removing a folder waits on
//! the server: it has no call that forgets one yet.

use gpui::{
    App, Entity, InteractiveElement, IntoElement, ParentElement, Styled, div,
    prelude::FluentBuilder, px,
};
use ritornel_client::record;
use ritornel_contract::{
    HealthProblem, HealthReport, JobState, WatchState, WatchedFolder, WatchedKind,
};

use super::act;
use super::controls::{
    actions, boxed, folder_icon, group, grow, heading, note, problem, progress, push, row, sub,
    sub_wraps, switch_row, working,
};
use super::model::{Busy, Group, Model};
use super::words::{
    Clock, is_ended, last_auto, managed_on_hub, pictures_found, scan_ended, scan_progress,
    unbroken_paths, watch_state, when,
};
use crate::marks::{Mark, said};
use crate::theme::{self, Status};
use crate::words::thousands;

/// How the server watches a folder, at the right of its row, while it
/// watches. Nothing when there is nothing to say, so no empty box adds a gap.
fn watching(folder: Option<&WatchedFolder>, on: bool, clock: &Clock) -> Option<impl IntoElement> {
    let folder = folder.filter(|_| on)?;
    let state = watch_state(folder);
    let last = last_auto(folder, clock);
    if state.is_none() && last.is_none() {
        return None;
    }
    Some(
        div()
            .flex_none()
            .text_color(theme::dim())
            .text_right()
            .children(state.map(|state| {
                if folder.state == WatchState::Offline {
                    // A disk that comes and goes: a ring while it is gone.
                    said(Mark::away(Status::Need), state).justify_end()
                } else {
                    div().child(state)
                }
            }))
            .children(last.map(|said| {
                let failed = folder
                    .last_auto
                    .as_ref()
                    .is_some_and(|run| run.state == JobState::Failed);
                sub(said).when(failed, |said| said.text_color(theme::fail_text()))
            })),
    )
}

/// The colour of a thing that stops the record advancing ("Status" in
/// docs/internals/desktop.md): red when the hub says something failed,
/// amber while it waits on someone. The notes are said quietly.
fn record_status(problem: &HealthProblem) -> Status {
    if problem.failed {
        Status::Fail
    } else {
        Status::Need
    }
}

/// Whether the listening record advances: a quiet line while it does, and
/// a row for each thing that stops it, with since when, while it does not.
/// Music can go on playing all the while, which is why this is said.
fn record(
    record: &HealthReport,
    model: &Model,
    entity: &Entity<Model>,
    clock: &Clock,
    cx: &App,
) -> impl IntoElement {
    let words = if model.link(cx).quitting_stops_the_server() {
        WORDS
    } else {
        record::Words {
            restart: "restart Ritornel’s server",
            ..WORDS
        }
    };
    let mut rows = Vec::new();
    if record.problems.is_empty() {
        rows.push(
            row()
                .text_color(theme::dim())
                .child("Every listen is being recorded"),
        );
    }
    let dismissing = model.is_busy(Busy::Dismissing);
    let can_dismiss = model.server(cx).is_some_and(|net| net.changes_library);
    // The warnings, then the notes: what no one can act on, said quietly.
    let all: Vec<(&HealthProblem, bool)> = record
        .problems
        .iter()
        .map(|problem| (problem, true))
        .chain(record.notes.iter().map(|note| (note, false)))
        .collect();
    // One button sets every such scrobble aside, so one is shown.
    let dismiss_at = all.iter().position(|(problem, _)| problem.dismissable);
    for (n, (problem, warning)) in all.iter().enumerate() {
        // What is wrong or what happened, since when and why, and what to
        // do or what Ritornel does, in the words `ritornelctl status` says
        // too.
        let since = format!("Since {}", when(problem.began_at_ms, clock));
        let said = match &problem.detail {
            Some(detail) => format!("{since}: {detail}"),
            None => since,
        };
        let then = record::then(problem, words);
        rows.push(
            row()
                .child(
                    grow()
                        .child(
                            div()
                                .when(*warning, |what| {
                                    what.text_color(record_status(problem).text())
                                })
                                .child(record::what(problem)),
                        )
                        .child(sub_wraps(said))
                        .children(then.map(sub_wraps)),
                )
                .when(dismiss_at == Some(n), |row| {
                    row.child(actions().child(push(
                        "dismiss-record",
                        "Dismiss",
                        can_dismiss && !dismissing,
                        act(entity, |model, _, cx| model.dismiss_record(cx)),
                    )))
                }),
        );
    }
    let said =
        (!record.problems.is_empty()).then_some("Music plays on while the record has stopped.");
    group(true)
        .child(heading("Listening record"))
        .child(boxed(rows))
        .children(model.problems.get(&Group::Record).cloned().map(problem))
        .children(said.map(note))
}

/// How the app says what the person does: its own button, and quitting
/// it, which stops the server it started.
const WORDS: record::Words<'static> = record::Words {
    dismiss: "Dismiss",
    restart: "quit and reopen Ritornel",
    sign_in: "Sign in again in Settings → Last.fm.",
};

pub(super) fn render(
    model: &Model,
    entity: &Entity<Model>,
    clock: &Clock,
    active: bool,
    cx: &App,
) -> impl IntoElement {
    let net = model.server(cx);
    let is_satellite = net.as_ref().is_some_and(|net| net.is_satellite());
    let hub_name = net.as_ref().map_or("the hub", |net| net.hub_name());
    let can_manage_folders = net.as_ref().is_some_and(|net| net.can_manage_folders());
    let can_add_folder = net.as_ref().is_some_and(|net| net.can_add_folder());
    let can_change_library = net.as_ref().is_some_and(|net| net.changes_library);
    let sources = model.sources.as_deref().unwrap_or_default();
    let here = sources
        .iter()
        .filter(|source| source.path.is_some())
        .count();
    let running: Vec<_> = model.scans.values().filter(|job| !is_ended(job)).collect();
    // The scan that ended last, of any folder.
    let last = model
        .scans
        .values()
        .filter(|job| job.finished_at_ms.is_some())
        .max_by_key(|job| job.finished_at_ms);
    let total: u64 = running.iter().filter_map(|job| job.total).sum();
    let done: u64 = running.iter().map(|job| job.done).sum();
    let known = running.iter().all(|job| job.total.is_some()) && total > 0;
    let picture = model.picture_folder();
    let pictures = model.pictures.as_ref();
    let portraits = picture
        .as_ref()
        .and_then(|(name, _)| {
            pictures?
                .folders
                .iter()
                .find(|folder| &folder.name == name)
                .map(|folder| folder.portraits)
        })
        .unwrap_or(0);
    let watch = model
        .status
        .as_ref()
        .and_then(|status| status.watch.as_ref());
    let watch_on = watch.is_some_and(|watch| watch.on);
    // Before the first folder there is no library, and nothing to watch.
    let holds = model
        .status
        .as_ref()
        .is_some_and(|status| status.library.is_some());
    let watched = |name: &str, kind: WatchedKind| {
        watch.and_then(|watch| {
            watch
                .folders
                .iter()
                .find(|folder| folder.name == name && folder.kind == kind)
        })
    };
    let busy = |what: Busy| model.is_busy(what);

    // ---- Music folders
    let mut rows = Vec::new();
    if model.sources.is_none() {
        rows.push(row().text_color(theme::dim()).child("Reading…"));
    } else if sources.is_empty() {
        rows.push(row().text_color(theme::dim()).child(if can_add_folder {
            "No folders yet. Add the folder your music is in."
        } else {
            "No folders yet."
        }));
    }
    for source in sources {
        rows.push(
            row()
                .child(folder_icon())
                .child(
                    grow().child(source.name.clone()).child(sub(source
                        .path
                        .clone()
                        .unwrap_or_else(|| "On another server".to_owned()))),
                )
                .children(watching(
                    watched(&source.name, WatchedKind::Music),
                    watch_on,
                    clock,
                )),
        );
    }
    let status = if !running.is_empty() {
        let said = match running.as_slice() {
            [one] => scan_progress(one),
            many => format!("Scanning {} folders", many.len()),
        };
        Some(
            div()
                .child(progress("scanning", known.then_some((done, total))))
                .child(sub(said))
                .into_any_element(),
        )
    } else if let Some(last) = last {
        // A scan's failure can be long: two lines of it.
        let failed = last.state == JobState::Failed;
        Some(
            div()
                .text_color(if failed {
                    theme::fail_text()
                } else {
                    theme::dim()
                })
                .line_clamp(2)
                .text_ellipsis()
                .child(unbroken_paths(&scan_ended(last, clock)))
                .into_any_element(),
        )
    } else if here > 0 {
        Some(
            div()
                .text_color(theme::dim())
                .child("Not scanned yet")
                .into_any_element(),
        )
    } else {
        None
    };
    let scan_button = if running.is_empty() {
        push(
            "scan",
            "Scan Now",
            can_change_library && here > 0,
            act(entity, |model, _, cx| model.scan_all(cx)),
        )
        .into_any_element()
    } else {
        push(
            "stop",
            "Stop",
            can_change_library,
            act(entity, |model, _, cx| model.stop_scans(cx)),
        )
        .into_any_element()
    };
    rows.push(
        row().child(grow().children(status)).child(
            actions()
                .child(push(
                    "add-folder",
                    "Add Folder…",
                    can_add_folder && !busy(Busy::Adding),
                    act(entity, |model, window, cx| {
                        model.choose_folder(window.window_handle(), cx);
                    }),
                ))
                .child(scan_button),
        ),
    );
    if let Some(status) = &model.lookups {
        rows.push(
            row().child(grow().child("Album lookups")).child(
                div()
                    .text_color(theme::dim())
                    .child(super::words::lookups(status, clock)),
            ),
        );
    }
    if is_satellite {
        rows.push(
            row()
                .debug_selector(|| "watch-hub-only".into())
                .child(grow().child("Watch for changes"))
                .child(
                    div()
                        .text_color(theme::dim())
                        .child(managed_on_hub(hub_name)),
                ),
        );
    } else if let Some(watch) = watch {
        let enabled = can_manage_folders && !busy(Busy::Watching);
        let to = !watch.enabled;
        let toggle = act(entity, move |model, _, cx| model.set_watching(to, cx));
        rows.push(switch_row(
            "watching",
            grow().child("Watch for changes").child(sub_wraps(
                "Picks up added, changed and removed files, and new artist pictures, by itself. A disk that is unplugged is never taken as deleted.",
            )),
            watch.enabled,
            enabled,
            active,
            toggle,
        ));
    }
    let record = model
        .status
        .as_ref()
        .and_then(|status| status.record.as_ref())
        .map(|found| record(found, model, entity, clock, cx));
    let music = group(record.is_none())
        .child(heading("Music folders"))
        .child(boxed(rows))
        .when_some(
            watch.filter(|watch| holds && watch.enabled && !watch.on),
            |group, watch| {
                group.children(
                    watch
                        .off
                        .as_ref()
                        .map(|off| super::controls::note(format!("Not watching now: {off}."))),
                )
            },
        )
        .children(model.problems.get(&Group::Library).cloned().map(problem))
        .child(note(
            "Ritornel reads these folders and never changes the files in them.",
        ));

    // ---- Artist pictures
    let picture_status = if is_satellite {
        managed_on_hub(hub_name)
    } else if !can_manage_folders {
        "No permission to manage folders".to_owned()
    } else if pictures.is_none() {
        "Reading…".to_owned()
    } else {
        "No picture folder".to_owned()
    };
    let mut rows = vec![
        row()
            .child(folder_icon())
            .child(match &picture {
                Some((name, path)) => grow().child(name.clone()).child(sub(path.clone())),
                None => grow().child(div().text_color(theme::dim()).child(picture_status)),
            })
            .children(picture.as_ref().and_then(|(name, _)| {
                watching(watched(name, WatchedKind::Images), watch_on, clock)
            }))
            .child(actions().child(push(
                "choose-pictures",
                "Choose…",
                can_manage_folders && !busy(Busy::Pictures),
                act(entity, |model, window, cx| {
                    model.choose_pictures(window.window_handle(), cx);
                }),
            ))),
    ];
    if picture.is_some() {
        let said = if busy(Busy::Pictures) {
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .text_color(theme::dim())
                .child(working())
                .child("Importing pictures…")
        } else {
            // An import started on its own keeps no counts: what the folder
            // holds now is said instead.
            let counted = pictures
                .and_then(|pictures| pictures.last_import.as_ref())
                .map_or_else(
                    || {
                        format!(
                            "{} {} a picture",
                            thousands(portraits),
                            if portraits == 1 {
                                "artist has"
                            } else {
                                "artists have"
                            }
                        )
                    },
                    pictures_found,
                );
            div().child(counted).children(
                pictures
                    .and_then(|pictures| pictures.last_import_at_ms)
                    .map(|at| sub(format!("Imported {}", when(at, clock)))),
            )
        };
        rows.push(row().child(grow().child(said)).child(actions().child(push(
            "import-pictures",
            "Import Now",
            can_manage_folders && !busy(Busy::Pictures),
            act(entity, |model, _, cx| model.import_pictures(None, cx)),
        ))));
    }
    let artists = group(false)
        .child(heading("Artist pictures"))
        .child(boxed(rows))
        .children(model.problems.get(&Group::Pictures).cloned().map(problem))
        .child(note(
            "A folder of portraits kept apart from the music, one folder for each artist. Import again after it changes.",
        ));

    div()
        .id("library")
        .flex()
        .flex_col()
        .children(record)
        .child(music)
        .child(artists)
}

#[cfg(test)]
mod tests {
    use ritornel_contract::HealthProblemKind;

    use super::*;

    #[test]
    fn what_stops_the_record_is_red_when_the_hub_says_it_failed() {
        let mut problem = HealthProblem {
            kind: HealthProblemKind::parse("disk_on_fire"),
            began_at_ms: 0,
            count: 1,
            detail: None,
            dismissable: false,
            failed: false,
        };
        assert_eq!(record_status(&problem), Status::Need);
        problem.failed = true;
        assert_eq!(record_status(&problem), Status::Fail);
    }
}
