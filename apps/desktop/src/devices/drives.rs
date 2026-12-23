//! The CD drives: what is in them, and a drive's page ("Devices" in
//! docs/internals/desktop.md).
//!
//! A drive tells no one when a disc goes in, so the server is asked again and
//! again while the page is seen, and never otherwise. A rip goes on without
//! being watched.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Div, Entity, FontWeight, Image, ImageFormat, InteractiveElement,
    IntoElement, KeyDownEvent, ObjectFit, ParentElement, Role as A11yRole, SharedString, Stateful,
    StatefulInteractiveElement, Styled, StyledImage as _, Subscription, Task, div, img, px,
    relative,
};
use ritornel_client::{Client, idempotency_key};
use ritornel_contract::methods::{
    DiscsCover, DiscsEject, DiscsKeep, DiscsList, DiscsRip, DiscsStop, Method,
};
use ritornel_contract::{
    CommandId, DiscCommandParams, DiscCoverParams, DiscDrive, DiscDriveState, DiscEdition,
    DiscInDrive, DiscRipParams, DiscTrack, DiscTrackState, NoParams, hex,
};
use ritornel_ui::{InteractiveExt as _, step_focus};

use super::{DevicesPage, drawings, lit_edge, rows};
use crate::button::{Button, Role};
use crate::link::{Link, LinkEvent};
use crate::marks::{Mark, SAID, said};
use crate::net::Net;
use crate::notices::Notices;
use crate::theme::{self, Status};
use crate::words::{plural, thousands};

/// How long between two reads of the drives: while one is at work, and while
/// none is.
const WORKING: Duration = Duration::from_millis(400);
const RESTING: Duration = Duration::from_secs(1);
/// Letting go of a disc can wait on the system.
const EJECTING: Duration = Duration::from_secs(60);

/// The three parts of a drive's page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum View {
    #[default]
    Tracks,
    Edition,
    Verified,
}

pub(super) struct Drives {
    net: Option<Arc<Net>>,
    notices: Entity<Notices>,
    pub(super) list: Vec<DiscDrive>,
    /// The drive whose page is open, over the device's.
    pub(super) open: Option<String>,
    pub(super) view: View,
    /// The release chosen for a disc, by its disc ID, until it is ripped.
    chosen: HashMap<String, String>,
    /// The cover of each disc that has one, by its disc ID: `None` until it is
    /// read.
    covers: HashMap<String, Option<Arc<Image>>>,
    /// Whether a command is on its way.
    asking: bool,
    watching: Option<Task<()>>,
    _link: Subscription,
}

impl Drives {
    pub(super) fn new(
        link: &Entity<Link>,
        notices: Entity<Notices>,
        cx: &mut Context<Self>,
    ) -> Self {
        let followed = cx.subscribe(link, |drives: &mut Self, _, event: &LinkEvent, cx| {
            match event {
                LinkEvent::Connected(net) | LinkEvent::Restated(net) => {
                    drives.net = Some(Arc::clone(net));
                    if drives.watching.is_some() {
                        drives.watch(true, cx);
                    }
                }
                LinkEvent::Away => {
                    drives.net = None;
                    drives.asking = false;
                }
                LinkEvent::Server(_) => return,
            }
            cx.notify();
        });
        Self {
            net: link.read(cx).net(),
            notices,
            list: Vec::new(),
            open: None,
            view: View::default(),
            chosen: HashMap::new(),
            covers: HashMap::new(),
            asking: false,
            watching: None,
            _link: followed,
        }
    }

    fn disc_net(&self) -> Option<Arc<Net>> {
        self.net.clone().filter(|net| net.discs)
    }

    /// Reads the drives for as long as the page is seen.
    pub(super) fn watch(&mut self, watched: bool, cx: &mut Context<Self>) {
        self.watching = None;
        let Some(net) = self.disc_net().filter(|_| watched) else {
            if watched {
                // What an earlier server had is not this one's.
                self.list.clear();
                // Asked again when a server that has drives answers.
                self.watching = Some(Task::ready(()));
            }
            return;
        };
        self.watching = Some(cx.spawn(async move |this, cx| {
            loop {
                let client = Arc::clone(&net.client);
                let read = net
                    .rt()
                    .spawn(async move { client.call::<DiscsList>(&NoParams {}).await })
                    .await;
                let Ok(rest) = this.update(cx, |drives, cx| {
                    if let Ok(Ok(read)) = read {
                        drives.read(read.drives, cx);
                    }
                    let busy = drives.list.iter().any(|drive| works(&drive.state));
                    if busy { WORKING } else { RESTING }
                }) else {
                    return;
                };
                cx.background_executor().timer(rest).await;
            }
        }));
    }

    fn read(&mut self, list: Vec<DiscDrive>, cx: &mut Context<Self>) {
        if self.list == list {
            return;
        }
        self.list = list;
        let with_covers: Vec<(String, String)> = self
            .list
            .iter()
            .filter_map(|drive| {
                let disc = drive.disc.as_ref().filter(|disc| disc.has_cover)?;
                Some((drive.drive.clone(), disc.disc_id.clone()))
            })
            .collect();
        self.covers
            .retain(|had, _| with_covers.iter().any(|(_, disc)| disc == had));
        for (drive, disc) in with_covers {
            if !self.covers.contains_key(&disc) {
                self.read_cover(drive, disc, cx);
            }
        }
        cx.notify();
    }

    fn read_cover(&mut self, drive: String, disc: String, cx: &mut Context<Self>) {
        let Some(net) = self.disc_net() else { return };
        self.covers.insert(disc, None);
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<DiscsCover>(&DiscCoverParams { drive }).await });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(cover)) = read.await else { return };
            let format = match cover.mime.as_str() {
                "image/png" => ImageFormat::Png,
                _ => ImageFormat::Jpeg,
            };
            let Some(bytes) = hex::decode(&cover.hex) else {
                return;
            };
            let _ = this.update(cx, |drives, cx| {
                let image = Arc::new(Image::from_bytes(format, bytes));
                drives.covers.insert(cover.disc_id, Some(image));
                cx.notify();
            });
        })
        .detach();
    }

    /// The drive whose page is open: the one chosen, or the first where there
    /// is no device to show in its place.
    pub(super) fn shown(&self, no_devices: bool) -> Option<&DiscDrive> {
        let open = self.open.as_deref();
        self.list
            .iter()
            .find(|drive| Some(drive.drive.as_str()) == open)
            .or_else(|| self.list.first().filter(|_| no_devices))
    }

    /// The release a disc is taken as: the one chosen, or the server's.
    fn edition<'a>(&self, disc: &'a DiscInDrive) -> Option<&'a DiscEdition> {
        let wanted = self.chosen.get(&disc.disc_id).or(disc.edition.as_ref())?;
        disc.editions
            .iter()
            .find(|one| one.mb_release_id == *wanted)
    }

    fn send<M: Method>(
        &mut self,
        failed: &'static str,
        params: impl FnOnce(CommandId) -> M::Params,
        cx: &mut Context<Self>,
    ) where
        M::Params: Send + Sync + 'static,
        M::Result: Send + 'static,
    {
        let (Some(net), false) = (self.disc_net(), self.asking) else {
            return;
        };
        let Ok(key) = idempotency_key() else { return };
        let params = params(key.into());
        self.asking = true;
        let client: Arc<Client> = Arc::clone(&net.client);
        let sent = net
            .rt()
            .spawn(async move { client.call_with_timeout::<M>(&params, Some(EJECTING)).await });
        cx.spawn(async move |this, cx| {
            let answer = sent.await;
            let _ = this.update(cx, |drives, cx| {
                drives.asking = false;
                if let Ok(Err(error)) = answer {
                    drives.notices.update(cx, |notices, cx| {
                        notices.say_status(Status::Fail, format!("{failed} {error}"), cx);
                    });
                }
                // What came of it is seen at once.
                drives.watch(drives.watching.is_some(), cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn rip(&mut self, drive: &str, cx: &mut Context<Self>) {
        let Some(disc) = self
            .list
            .iter()
            .find(|one| one.drive == drive)
            .and_then(|one| one.disc.as_ref())
        else {
            return;
        };
        let edition = self.edition(disc).map(|one| one.mb_release_id.clone());
        let (drive, disc_id) = (drive.to_owned(), disc.disc_id.clone());
        self.send::<DiscsRip>(
            "The disc could not be ripped:",
            |command_id| DiscRipParams {
                command_id,
                drive,
                disc_id,
                edition,
            },
            cx,
        );
    }

    fn command<M: Method<Params = DiscCommandParams>>(
        &mut self,
        failed: &'static str,
        drive: &str,
        cx: &mut Context<Self>,
    ) where
        M::Result: Send + 'static,
    {
        let drive = drive.to_owned();
        self.send::<M>(
            failed,
            |command_id| DiscCommandParams { command_id, drive },
            cx,
        );
    }
}

fn works(state: &DiscDriveState) -> bool {
    matches!(state, DiscDriveState::Ripping | DiscDriveState::Adding)
}

/// How many of a disc's tracks are uncertain.
fn uncertain(disc: &DiscInDrive) -> usize {
    let count = |track: &&DiscTrack| track.state == DiscTrackState::Uncertain;
    disc.tracks.iter().filter(count).count()
}

fn share(disc: &DiscInDrive) -> u64 {
    let of = |ms: fn(&DiscTrack) -> u64| disc.tracks.iter().map(ms).sum::<u64>();
    of(|track| track.read_duration_ms) * 100 / of(|track| track.duration_ms).max(1)
}

/// How a drive stands, as the column says it.
pub(super) fn state(drive: &DiscDrive) -> (Mark, String) {
    let disc = drive.disc.as_ref();
    let says = |status, words: &str| (Mark::here(status), words.to_owned());
    if drive.away {
        return says(Status::Need, "Waiting for the drive");
    }
    match &drive.state {
        DiscDriveState::Empty if drive.problem.is_some() => says(Status::Fail, "Not available"),
        DiscDriveState::Empty => (Mark::away(Status::Quiet), "No disc".to_owned()),
        DiscDriveState::Identifying => says(Status::Working, "Identifying"),
        DiscDriveState::Ready => says(Status::Quiet, "Ready to rip"),
        DiscDriveState::Ripping => (
            Mark::here(Status::Working),
            disc.map_or_else(
                || "Ripping".to_owned(),
                |disc| format!("Ripping · {}%", share(disc)),
            ),
        ),
        DiscDriveState::Adding => says(Status::Working, "Adding to library"),
        DiscDriveState::Added => says(Status::Ok, "Ripped"),
        DiscDriveState::Held => {
            let count = disc.map_or(0, uncertain) as u64;
            (
                Mark::here(Status::Need),
                format!("{} uncertain", plural(count, "track")),
            )
        }
        DiscDriveState::Failed | DiscDriveState::Unrecognized(_) => {
            says(Status::Fail, "Not ripped")
        }
    }
}

/// Minutes and seconds.
fn clock(ms: u64) -> String {
    let seconds = (ms + 500) / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// A length of damage, to a tenth of a second.
fn seconds(ms: u64) -> String {
    let tenths = ms.div_ceil(100).max(1);
    if tenths >= 100 {
        format!("{} s", tenths / 10)
    } else {
        format!("{}.{} s", tenths / 10, tenths % 10)
    }
}

/// A date as far as it is known, `2006-10-24` or less of it, in words.
fn day(date: &str) -> String {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let mut parts = date.split('-');
    let year = parts.next().unwrap_or(date);
    let month = parts
        .next()
        .and_then(|month| MONTHS.get(month.parse::<usize>().ok()?.checked_sub(1)?));
    let day = parts.next().and_then(|day| day.parse::<u32>().ok());
    match (month, day) {
        (Some(month), Some(day)) => format!("{day} {month} {year}"),
        (Some(month), None) => format!("{month} {year}"),
        _ => year.to_owned(),
    }
}

/// A country as a release's page names it, for those with most releases.
fn country(code: &str) -> &str {
    match code {
        "GB" => "UK",
        "XE" => "Europe",
        "XW" => "Worldwide",
        "JP" => "Japan",
        "DE" => "Germany",
        "FR" => "France",
        "CA" => "Canada",
        "AU" => "Australia",
        code => code,
    }
}

impl DevicesPage {
    /// A drive's tab in the column.
    pub(super) fn drive_tab(
        &self,
        drive: &DiscDrive,
        chosen: bool,
        at: usize,
        ids: Rc<[String]>,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let (mark, words) = state(drive);
        let quiet = drive.state == DiscDriveState::Empty;
        let id = drive.drive.clone();
        div()
            .id(SharedString::from(format!("cd-{id}")))
            .debug_selector(move || format!("cd-{at}"))
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(9.))
            .py(px(8.))
            .rounded(px(10.))
            .border_1()
            .when(chosen, |tab| {
                tab.bg(theme::fill()).border_color(theme::line())
            })
            .when(!chosen, |tab| {
                tab.border_color(gpui::transparent_black())
                    .hover(theme::hovered)
                    .active(theme::pressed)
            })
            .when(quiet, |tab| tab.text_color(theme::dim()))
            .keyboard_focus(theme::focus_ring())
            .role(A11yRole::ListBoxOption)
            .aria_label(drive.name.clone())
            .aria_selected(chosen)
            .on_key_down(cx.listener(move |page, event: &KeyDownEvent, window, cx| {
                if let Some(next) = step_focus(&event.keystroke, at, ids.len(), false, window, cx)
                    && let Some(target) = ids.get(next)
                {
                    page.open_drive(target.clone(), cx);
                    cx.stop_propagation();
                }
            }))
            .on_click(cx.listener(move |page, _, _, cx| page.open_drive(id.clone(), cx)))
            .child(drawings::draw_keyed(DRAWING, 26.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(13.5))
                            .line_height(px(18.))
                            .font_weight(FontWeight(600.))
                            .child(drive.name.clone()),
                    )
                    .child(
                        div()
                            .mt(px(1.))
                            .text_size(px(12.))
                            .line_height(px(16.))
                            .text_color(theme::dim())
                            .child(said(mark, words)),
                    ),
            )
    }

    fn open_drive(&mut self, id: String, cx: &mut Context<Self>) {
        self.put_away(cx);
        self.drives.update(cx, |drives, cx| {
            drives.open = Some(id);
            drives.view = View::default();
            cx.notify();
        });
    }

    fn show_part(&mut self, view: View, cx: &mut Context<Self>) {
        self.top = 0.;
        self.elastic.reset();
        self.drives.update(cx, |drives, cx| {
            drives.view = view;
            cx.notify();
        });
    }

    /// A drive's header, and the part of its page that is shown under it.
    pub(super) fn drive_page(
        &self,
        drive: &DiscDrive,
        may_change: bool,
        cx: &Context<Self>,
    ) -> (Div, Option<Div>) {
        let drives = self.drives.read(cx);
        let Some(disc) = &drive.disc else {
            let line = match &drive.problem {
                Some(problem) => problem.clone(),
                None => "Insert an audio CD".to_owned(),
            };
            return (
                self.drive_header(drive, None, may_change, cx),
                Some(rows::line(line)),
            );
        };
        let edition = drives.edition(disc);
        let body = div()
            .children(self.asks(drive, disc, may_change, cx))
            .child(match drives.view {
                View::Tracks => tracks(disc, edition),
                View::Edition => self.editions(drive, disc, edition, cx),
                View::Verified => proofs(disc, edition),
            });
        let head = self
            .drive_header(drive, Some((disc, edition)), may_change, cx)
            .child(div().mt(px(18.)).child(bar(disc)))
            .child(legend(drive, disc, edition))
            .child(div().mt(px(16.)).child(self.drive_tiles(
                drive,
                disc,
                edition,
                drives.view,
                cx,
            )));
        (head, Some(body))
    }

    fn drive_header(
        &self,
        drive: &DiscDrive,
        disc: Option<(&DiscInDrive, Option<&DiscEdition>)>,
        may_change: bool,
        cx: &Context<Self>,
    ) -> Div {
        let drives = self.drives.read(cx);
        let cover = disc.and_then(|(disc, _)| drives.covers.get(&disc.disc_id)?.clone());
        let art: AnyElement = match cover {
            Some(cover) => img(cover)
                .size(px(72.))
                .rounded(px(6.))
                .object_fit(ObjectFit::Cover)
                .into_any_element(),
            None => drawings::draw_keyed(DRAWING, 64.).into_any_element(),
        };
        let edition = disc.and_then(|(_, edition)| edition);
        let title = match (disc, edition) {
            (_, Some(edition)) => edition.title.clone(),
            (Some(_), None) if drive.state != DiscDriveState::Identifying => {
                "Unknown album".to_owned()
            }
            _ => drive.name.clone(),
        };
        let facts = match edition {
            Some(edition) => {
                let year = edition.date.as_deref().and_then(|date| date.get(..4));
                let words = [Some(edition.artist.as_str()), year];
                words.into_iter().flatten().collect::<Vec<_>>().join(" · ")
            }
            None => "CD drive".to_owned(),
        };
        let button = |id: &'static str, words: &str, role: Role, act: Act| {
            let drive = drive.drive.clone();
            Button::new(id, words.to_owned(), role)
                .disabled(!may_change || drives.asking)
                .on_click(cx.listener(move |page, _, _, cx| page.act(act, &drive, cx)))
        };
        let eject = button("cd-eject", "Eject", Role::Secondary, Act::Eject);
        let buttons = match (&drive.state, disc) {
            (DiscDriveState::Ripping, _) => {
                vec![button("cd-stop", "Stop", Role::Secondary, Act::Stop)]
            }
            (DiscDriveState::Ready, Some((disc, _))) if !disc.in_library => {
                vec![button("cd-rip", "Rip", Role::Primary, Act::Rip), eject]
            }
            (DiscDriveState::Ready | DiscDriveState::Added, Some(_)) => {
                vec![
                    button("cd-rip", "Rip Again", Role::Secondary, Act::Rip),
                    eject,
                ]
            }
            (DiscDriveState::Failed, Some(_)) => {
                vec![
                    button("cd-rip", "Try Again", Role::Primary, Act::Rip),
                    eject,
                ]
            }
            (DiscDriveState::Held, _) => vec![eject],
            _ => Vec::new(),
        };
        div().child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x(px(24.))
                .gap_y(px(14.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(250.))
                        .flex()
                        .items_center()
                        .gap(px(18.))
                        .child(div().flex_none().child(art))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_x(px(12.))
                                        .gap_y(px(3.))
                                        .child(
                                            div()
                                                .debug_selector(|| "cd-title".into())
                                                .text_size(px(27.))
                                                .line_height(px(34.))
                                                .font_weight(FontWeight::BOLD)
                                                .child(title),
                                        )
                                        .child(drive_pill(drive, disc.map(|(disc, _)| disc))),
                                )
                                .child(
                                    div()
                                        .mt(px(3.))
                                        .truncate()
                                        .text_size(px(12.5))
                                        .line_height(px(20.))
                                        .text_color(theme::dim())
                                        .child(facts),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(8.))
                        .children(buttons),
                ),
        )
    }

    /// `devices drive <what>` of a script: a part of the page, or a button.
    #[cfg(feature = "dev-tools")]
    pub(super) fn scripted_drive(&mut self, what: &str, cx: &mut Context<Self>) {
        let Some(drive) = self
            .drives
            .read(cx)
            .list
            .first()
            .map(|one| one.drive.clone())
        else {
            return;
        };
        match what {
            "open" => self.open_drive(drive, cx),
            "tracks" => self.show_part(View::Tracks, cx),
            "edition" => self.show_part(View::Edition, cx),
            "verified" => self.show_part(View::Verified, cx),
            "rip" => self.act(Act::Rip, &drive, cx),
            "stop" => self.act(Act::Stop, &drive, cx),
            "keep" => self.act(Act::Keep, &drive, cx),
            "eject" => self.act(Act::Eject, &drive, cx),
            _ => {}
        }
    }

    fn act(&mut self, act: Act, drive: &str, cx: &mut Context<Self>) {
        self.drives.update(cx, |drives, cx| match act {
            Act::Rip => drives.rip(drive, cx),
            Act::Stop => {
                drives.command::<DiscsStop>("The rip could not be stopped:", drive, cx);
            }
            Act::Keep => {
                drives.command::<DiscsKeep>("The album could not be added:", drive, cx);
            }
            Act::Eject => {
                drives.command::<DiscsEject>("The disc could not be ejected:", drive, cx);
            }
        });
    }

    /// What a drive needs of the person: a choice about a rip in doubt, or
    /// what went wrong.
    fn asks(
        &self,
        drive: &DiscDrive,
        disc: &DiscInDrive,
        may_change: bool,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let asking = self.drives.read(cx).asking;
        if drive.away {
            const AWAY: &str =
                "It is often back within seconds. If not, plug it in again and the rip goes on.";
            return Some(
                crate::controls::notice_with(Status::Need, "The drive went away", AWAY, [])
                    .debug_selector(|| "cd-away".into())
                    .mb(px(12.)),
            );
        }
        let wrong = drive.problem.clone().map(|problem| {
            crate::controls::notice_with(Status::Fail, "Not ripped", problem, []).mb(px(12.))
        });
        if drive.state != DiscDriveState::Held {
            return wrong;
        }
        let doubtful: Vec<&DiscTrack> = disc
            .tracks
            .iter()
            .filter(|track| track.state == DiscTrackState::Uncertain)
            .collect();
        let (title, again) = match doubtful.as_slice() {
            [one] => (
                format!("Track {} is uncertain", one.number),
                format!("Rip Track {}", one.number),
            ),
            many => (
                format!("{} tracks are uncertain", many.len()),
                format!("Rip {} Tracks", many.len()),
            ),
        };
        let lost: u64 = doubtful.iter().map(|t| t.damaged_duration_ms).sum();
        let what = if lost > 0 {
            format!(
                "{} could not be read cleanly. Clean the disc, then rip again.",
                seconds(lost)
            )
        } else {
            "It differs from every other rip, though the rest of the disc matches. Clean the disc, then rip again.".to_owned()
        };
        let button = |id: &'static str, words: String, role: Role, act: Act| {
            let drive = drive.drive.clone();
            Button::new(id, words, role)
                .disabled(!may_change || asking)
                .on_click(cx.listener(move |page, _, _, cx| page.act(act, &drive, cx)))
        };
        let held = crate::controls::notice_with(
            Status::Need,
            title,
            what,
            [
                button(
                    "cd-keep",
                    "Add Anyway".to_owned(),
                    Role::Secondary,
                    Act::Keep,
                ),
                button("cd-again", again, Role::Primary, Act::Rip),
            ],
        )
        .debug_selector(|| "cd-held".into())
        .mb(px(12.));
        Some(div().children(wrong).child(held))
    }

    fn drive_tiles(
        &self,
        drive: &DiscDrive,
        disc: &DiscInDrive,
        edition: Option<&DiscEdition>,
        shown: View,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let total: u64 = disc.tracks.iter().map(|track| track.duration_ms).sum();
        let vouched = |track: &&DiscTrack| {
            matches!(
                track.state,
                DiscTrackState::Verified | DiscTrackState::Repaired
            )
        };
        let verified = disc.tracks.iter().filter(vouched).count();
        // Nothing is said not to be known before it has been asked.
        let asking = drive.state == DiscDriveState::Identifying;
        let place = edition.map_or_else(
            || if asking { "—" } else { "Unknown" }.to_owned(),
            |edition| {
                let year = edition.date.as_deref().and_then(|date| date.get(..4));
                let place = edition.country.as_deref().map(country);
                let words: Vec<&str> = place.into_iter().chain(year).collect();
                words.join(", ")
            },
        );
        let tiles = [
            (
                View::Tracks,
                "Tracks",
                plural(disc.tracks.len() as u64, "track"),
                clock(total),
            ),
            (
                View::Edition,
                "Edition",
                place,
                match disc.editions.len() {
                    0 if asking => "looking up".to_owned(),
                    0 => "none found".to_owned(),
                    1 => "the only one".to_owned(),
                    many => format!("1 of {many} possible"),
                },
            ),
            (
                View::Verified,
                "Verified",
                match verified {
                    0 if asking => "—".to_owned(),
                    0 => "None".to_owned(),
                    some => format!("{some} of {}", disc.tracks.len()),
                },
                match disc.known_rips {
                    0 if asking => "looking up".to_owned(),
                    0 => "no other rips known".to_owned(),
                    rips => format!("{} other rips known", thousands(rips.into())),
                },
            ),
        ];
        const VIEWS: [View; 3] = [View::Tracks, View::Edition, View::Verified];
        div()
            .id("cd-tiles")
            .role(A11yRole::TabList)
            .aria_label("Disc sections")
            .flex()
            .gap(px(10.))
            .children(tiles.into_iter().enumerate().map(|(at, tile)| {
                let (view, label, value, sub) = tile;
                let on = view == shown;
                let quiet = matches!(value.as_str(), "None" | "Unknown" | "—");
                div()
                    .id(label)
                    .debug_selector(move || format!("cd-tile-{label}"))
                    .flex_1()
                    .min_w_0()
                    .px(px(12.))
                    .pt(px(8.))
                    .pb(px(9.))
                    .rounded(px(10.))
                    .border_1()
                    .cursor_pointer()
                    .keyboard_tab(label, on, theme::focus_ring())
                    .on_key_down(cx.listener(move |page, event: &KeyDownEvent, window, cx| {
                        if let Some(next) =
                            step_focus(&event.keystroke, at, VIEWS.len(), true, window, cx)
                            && let Some(&target) = VIEWS.get(next)
                        {
                            page.show_part(target, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .when(on, |tile| tile.bg(theme::lit()).border_color(lit_edge()))
                    .when(!on, |tile| {
                        tile.bg(theme::fill())
                            .border_color(gpui::transparent_black())
                            .hover(|tile| tile.bg(theme::fill2()).border_color(theme::line()))
                            .active(theme::pressed)
                    })
                    .on_click(cx.listener(move |page, _, _, cx| page.show_part(view, cx)))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .line_height(px(17.))
                            .when(on, |title| {
                                title
                                    .text_color(theme::lit_words())
                                    .font_weight(FontWeight(600.))
                            })
                            .when(!on, |title| {
                                title.text_color(theme::dim()).font_weight(FontWeight(500.))
                            })
                            .child(label),
                    )
                    .child(
                        div()
                            .mt(px(1.))
                            .truncate()
                            .text_size(px(19.))
                            .line_height(px(26.))
                            .font_weight(theme::text::WEIGHT_DEMI)
                            .when(quiet, |value| value.text_color(theme::dim()))
                            .child(value),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(12.5))
                            .line_height(px(17.))
                            .text_color(theme::dim())
                            .child(sub),
                    )
            }))
    }

    fn editions(
        &self,
        drive: &DiscDrive,
        disc: &DiscInDrive,
        chosen: Option<&DiscEdition>,
        cx: &Context<Self>,
    ) -> Div {
        if disc.editions.is_empty() {
            return rows::line(match drive.state {
                DiscDriveState::Identifying => "Looking up",
                _ => "No album was found for this disc in MusicBrainz.",
            });
        }
        // What was ripped is what it is.
        let open = matches!(drive.state, DiscDriveState::Ready | DiscDriveState::Failed);
        div().children(disc.editions.iter().map(|edition| {
            let on = chosen.is_some_and(|one| one.mb_release_id == edition.mb_release_id);
            let (of, release) = (disc.disc_id.clone(), edition.mb_release_id.clone());
            // Two editions can have come out in one place on one day, and differ
            // only in what they are called.
            let place = edition.country.as_deref().map(country);
            let when = edition.date.as_deref().map(day);
            let facts: Vec<String> = place.map(str::to_owned).into_iter().chain(when).collect();
            let barcode = edition.barcode.clone();
            let radio = div()
                .size(px(16.))
                .rounded_full()
                .border(px(if on { 5. } else { 1.5 }))
                .border_color(if on { theme::acc() } else { theme::faint() });
            div()
                .id(SharedString::from(format!("edition-{release}")))
                .rounded(px(8.))
                .when(open, |row| {
                    row.cursor_pointer()
                        .hover(theme::hovered)
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.drives.update(cx, |drives, cx| {
                                drives.chosen.insert(of.clone(), release.clone());
                                cx.notify();
                            });
                        }))
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .min_h(px(42.))
                        .child(div().flex_none().w(px(20.)).child(radio))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(13.5))
                                        .line_height(px(18.))
                                        .font_weight(FontWeight(550.))
                                        .child(edition.title.clone()),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(12.5))
                                        .line_height(px(16.))
                                        .text_color(theme::dim())
                                        .child(facts.join(" · ")),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(12.5))
                                .text_color(theme::dim())
                                .child(barcode.unwrap_or_else(|| "No barcode".to_owned())),
                        ),
                )
        }))
    }
}

/// What a button does.
#[derive(Debug, Clone, Copy)]
enum Act {
    Rip,
    Stop,
    Keep,
    Eject,
}

/// The drawing of a drive.
const DRAWING: &str = "cd_drive";

fn drive_pill(drive: &DiscDrive, disc: Option<&DiscInDrive>) -> Div {
    let (mark, words) = match (&drive.state, disc) {
        (DiscDriveState::Ready | DiscDriveState::Added, Some(disc)) if disc.in_library => {
            (Mark::here(Status::Ok), "In library".to_owned())
        }
        (DiscDriveState::Ready, _) => (Mark::here(Status::Quiet), "Not in library".to_owned()),
        (DiscDriveState::Ripping, _) if !drive.away => {
            (Mark::here(Status::Working), "Ripping".to_owned())
        }
        _ => state(drive),
    };
    let (ground, ink) = mark.status.pill();
    let color = match mark.status {
        Status::Quiet => theme::faint(),
        _ => ink,
    };
    div()
        .debug_selector(|| "cd-state".into())
        .flex()
        .flex_none()
        .items_center()
        .gap(px(6.))
        .h(px(22.))
        .pl(px(8.))
        .pr(px(10.))
        .rounded_full()
        .whitespace_nowrap()
        .text_size(px(12.5))
        .font_weight(FontWeight(600.))
        .bg(ground)
        .text_color(ink)
        .child(mark.draw_in(SAID, color))
        .child(words)
}

/// The disc as a bar: a piece for each track at its true length, filled as it
/// is read and coloured once it is judged.
fn bar(disc: &DiscInDrive) -> Div {
    let total: u64 = disc.tracks.iter().map(|track| track.duration_ms).sum();
    div()
        .debug_selector(|| "cd-bar".into())
        .h(px(9.))
        .flex()
        .gap(px(2.))
        .children(disc.tracks.iter().enumerate().map(|(at, track)| {
            let part = |of: u64, all: u64| of as f32 / all.max(1) as f32;
            let color = match track.state {
                DiscTrackState::Verified
                | DiscTrackState::Repaired
                | DiscTrackState::Consistent => theme::ok(),
                DiscTrackState::Uncertain => theme::need(),
                _ => theme::working(),
            };
            let (first, last) = (at == 0, at + 1 == disc.tracks.len());
            // The bar's ends are round, and no piece's between them is.
            let ends = |piece: Div| {
                piece
                    .when(first, |piece| piece.rounded_l(px(5.)))
                    .when(last, |piece| piece.rounded_r(px(5.)))
            };
            ends(div())
                .h_full()
                .min_w(px(3.))
                .flex_basis(relative(part(track.duration_ms, total)))
                .flex_shrink(1.)
                .bg(theme::fill2())
                .child(
                    ends(div())
                        .h_full()
                        .w(relative(part(track.read_duration_ms, track.duration_ms)))
                        .bg(color),
                )
        }))
}

/// The line under the bar: what is being read, and how long is left.
fn legend(drive: &DiscDrive, disc: &DiscInDrive, edition: Option<&DiscEdition>) -> Div {
    let reading = disc
        .tracks
        .iter()
        .enumerate()
        .find(|(_, track)| track.state == DiscTrackState::Reading);
    let (left, right) = match (&drive.state, reading) {
        (DiscDriveState::Ripping, Some((at, track))) => {
            let title = edition.and_then(|edition| edition.titles.get(at));
            let left = title.map_or_else(
                || format!("Track {}", track.number),
                |title| format!("{}  {title}", track.number),
            );
            let time = disc.remaining_duration_ms.map(|ms| {
                let minutes = ms.div_ceil(60_000).max(1);
                format!(" · {minutes} min left")
            });
            (
                left,
                format!("{}%{}", share(disc), time.unwrap_or_default()),
            )
        }
        (DiscDriveState::Ripping, None) if share(disc) > 0 => {
            ("Checking what was read".to_owned(), String::new())
        }
        (DiscDriveState::Ripping, None) => ("Starting the disc".to_owned(), String::new()),
        (DiscDriveState::Adding, _) => ("Encoding to FLAC".to_owned(), String::new()),
        _ => (String::new(), String::new()),
    };
    div()
        .debug_selector(|| "cd-legend".into())
        .mt(px(8.))
        .h(px(18.))
        .flex()
        .justify_between()
        .gap(px(18.))
        .text_size(px(12.5))
        .line_height(px(18.))
        .text_color(theme::dim())
        .child(div().min_w_0().truncate().child(left))
        .child(div().flex_none().child(right))
}

/// A track in either list: its number and title, then what is said of it in
/// columns of their own, the last at the page's edge.
fn track_row(
    track: &DiscTrack,
    at: usize,
    edition: Option<&DiscEdition>,
    columns: impl IntoIterator<Item = (f32, AnyElement)>,
) -> Div {
    let title = edition.and_then(|edition| edition.titles.get(at)).cloned();
    div()
        .debug_selector(|| "cd-track".into())
        .flex()
        .items_center()
        .gap(px(12.))
        .min_h(px(36.))
        .text_size(px(12.5))
        .text_color(theme::dim())
        .child(
            div()
                .flex_none()
                .w(px(20.))
                .text_right()
                .text_size(px(13.))
                .text_color(theme::faint())
                .child(track.number.to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(13.5))
                .font_weight(FontWeight(550.))
                .text_color(theme::ink())
                .child(title.unwrap_or_else(|| format!("Track {}", track.number))),
        )
        .children(columns.into_iter().map(|(width, column)| {
            div()
                .flex()
                .flex_none()
                .justify_end()
                .w(px(width))
                .whitespace_nowrap()
                .child(column)
        }))
}

fn tracks(disc: &DiscInDrive, edition: Option<&DiscEdition>) -> Div {
    div().children(disc.tracks.iter().enumerate().map(|(at, track)| {
        let says = |status, words: &str| said(Mark::here(status), words.to_owned());
        let damage = seconds(track.damaged_duration_ms);
        let state = match &track.state {
            DiscTrackState::Waiting | DiscTrackState::Unrecognized(_) => div(),
            DiscTrackState::Reading => says(Status::Working, "Reading"),
            DiscTrackState::Read => says(Status::Working, "Checking"),
            DiscTrackState::Verified => says(Status::Ok, "Verified"),
            DiscTrackState::Consistent => says(Status::Ok, "Read twice, the same"),
            DiscTrackState::Repaired => says(Status::Ok, &format!("Repaired, {damage}")),
            DiscTrackState::Uncertain if track.damaged_duration_ms == 0 => {
                says(Status::Need, "Differs from other rips")
            }
            DiscTrackState::Uncertain => says(Status::Need, &format!("{damage} unreadable")),
        };
        let length = div().child(clock(track.duration_ms));
        let columns = [
            (170., state.into_any_element()),
            (44., length.into_any_element()),
        ];
        track_row(track, at, edition, columns)
    }))
}

fn proofs(disc: &DiscInDrive, edition: Option<&DiscEdition>) -> Div {
    const WIDTH: f32 = 92.;
    let heading = |words: &'static str| div().flex_none().w(px(WIDTH)).text_right().child(words);
    let head = div()
        .flex()
        .justify_end()
        .gap(px(12.))
        .pb(px(4.))
        .text_size(px(12.5))
        .text_color(theme::faint())
        .child(heading("AccurateRip"))
        .child(heading("CTDB"));
    div()
        .child(head)
        .children(disc.tracks.iter().enumerate().map(|(at, track)| {
            let rips = |count: u32| {
                let words = match count {
                    0 => "—".to_owned(),
                    count => format!("{} rips", thousands(count.into())),
                };
                (WIDTH, div().child(words).into_any_element())
            };
            track_row(
                track,
                at,
                edition,
                [rips(track.accurate_rip), rips(track.ctdb)],
            )
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_is_said_as_far_as_it_is_known() {
        assert_eq!(day("2006-10-24"), "24 October 2006");
        assert_eq!(day("2006-10"), "October 2006");
        assert_eq!(day("2006"), "2006");
        assert_eq!(day("2006-13-01"), "2006");
    }

    #[test]
    fn damage_is_said_to_a_tenth_of_a_second_and_never_as_none() {
        assert_eq!(seconds(133), "0.2 s");
        assert_eq!(seconds(1), "0.1 s");
        assert_eq!(seconds(12_000), "12 s");
    }
}
