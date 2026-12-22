//! What the Library window shows while it starts, connects, updates, or has
//! nothing to show yet.
//!
//! One state decision drives the centered waiting view, the title bar's
//! connection mark, the Devices tab dimming, the player bar controls, and
//! whether a satellite's hub-away toast is suppressed because the body already
//! says it. The real wall loads behind the waiting view so the header never
//! shifts and the list reveals in place over 180 ms (skipped under Reduce
//! Motion).

use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, ClickEvent, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Styled, Window, div, prelude::FluentBuilder, px, relative,
};
use ritornel_contract::ServerRole;
use ritornel_contract::local::{Preparing, PreparingPhase, PreparingStatus};

use crate::away::{self, HubState};
use crate::frame;
use crate::library_header::{DISPLAY_FONT, Header, HeaderMenu};
use crate::link::{Link, State, Why};
use crate::marks::Mark;
use crate::theme::{self, Status};
use crate::words;

/// How long initial launch and Library window reopen wait for the first Library
/// list before opening the window, so a fast start or warm reopen draws the
/// Library on its first frame.
pub(crate) const PRESENT_WAIT: Duration = Duration::from_millis(250);

/// Minimum dwell on "Looking for the server" before switching to "Loading ..."
/// after a connection arrives, so fast list fetches never flash two messages.
const LOOKING_HOLD: Duration = Duration::from_millis(300);

/// Total duration of the message-clear + grid-reveal transition once the first
/// list arrives (skipped when Reduce Motion is enabled).
const REVEAL_SECS: f32 = 0.18;

/// What the Library window is presenting on this frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Scene {
    Looking,
    Starting,
    Preparing(PreparingStatus),
    Loading {
        collection: &'static str,
    },
    Calling {
        hub: String,
    },
    Away {
        hub: String,
        since_ms: i64,
    },
    Empty,
    Unassigned,
    Gone {
        title: &'static str,
        note: String,
        facts: Option<String>,
        can_look: bool,
    },
    Reconnecting {
        name: String,
    },
    Ready,
}

impl Scene {
    /// Whether the Library body itself is already showing the satellite's
    /// unreachable-hub state (or waiting through its 5-second quiet window),
    /// so a duplicate toast over the player bar must not fire.
    fn suppresses_hub_toast(&self) -> bool {
        matches!(self, Self::Calling { .. } | Self::Away { .. })
    }

    /// Whether the scene shows the real wall underneath without a waiting veil.
    fn shows_wall(&self) -> bool {
        matches!(self, Self::Ready | Self::Reconnecting { .. })
    }
}

/// Per-frame presentation flags derived by [`Stage::frame`] so the title bar,
/// player bar, and hub-away toast move in lockstep with the Library's launch
/// state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Presentation {
    /// 0.0 while waiting, rising to 1.0 across the 180 ms reveal fade, 1.0
    /// once the Library is ready (or reconnecting with a kept wall).
    pub level: f32,
    /// True while the Library body itself is showing a satellite hub wait or
    /// unreachable message, suppressing the duplicate hub-away toast.
    pub suppress_hub_toast: bool,
}

impl Default for Presentation {
    fn default() -> Self {
        Self {
            level: 1.,
            suppress_hub_toast: false,
        }
    }
}

/// Inputs for one frame's launch-state evaluation.
pub(crate) struct Inputs<'a> {
    pub link: &'a Link,
    /// Live `Link` entity for recovery buttons (`Look again`); `None` in pure
    /// state-machine unit tests.
    pub link_entity: Option<Entity<Link>>,
    /// Whether the Library tab's wall is the active page in the shell.
    pub on_wall: bool,
    /// Whether the wall has received its first list response without failing.
    pub listed: bool,
    /// Whether the wall is confirmed empty (no items, no active filters, and
    /// no loose songs hiding behind an empty Artists/Albums view).
    pub confirmed_empty: bool,
    /// Whether the wall has a non-hub read failure or active filter with zero
    /// results that the wall itself should render.
    pub wall_handles_blank: bool,
    /// Server/hub display name when the wall is kept read-only across a brief
    /// reconnect, keeping the wall visible and updating only the connection mark.
    pub reconnecting: Option<&'a str>,
    /// Current collection header title (`"Artists"`, `"Albums"`, `"Songs"`).
    pub title: &'static str,
    /// Lowercase collection name (`"artists"`, `"albums"`, `"songs"`).
    pub collection: &'static str,
    /// Current sort label (`"By name"`, etc.).
    pub order: &'static str,
    /// Active filter count.
    pub filter_count: usize,
    pub width: f32,
    pub rail: f32,
    pub height: f32,
    pub now: Instant,
    pub now_ms: i64,
}

/// Per-window launch choreography state held by `Shell`.
pub(crate) struct Stage {
    last: Scene,
    reveal: Option<Instant>,
    connected_at: Option<Instant>,
    #[cfg(feature = "dev-tools")]
    held: Option<Hold>,
}

impl Stage {
    pub(crate) fn new(initially_ready: bool, connected: bool, collection: &'static str) -> Self {
        Self {
            last: if initially_ready {
                Scene::Ready
            } else if connected {
                Scene::Loading { collection }
            } else {
                Scene::Looking
            },
            reveal: None,
            connected_at: None,
            #[cfg(feature = "dev-tools")]
            held: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn last_scene(&self) -> &Scene {
        &self.last
    }

    #[cfg(feature = "dev-tools")]
    pub(crate) fn hold(&mut self, hold: Option<Hold>) {
        self.held = hold;
        self.reveal = None;
        self.connected_at = None;
    }

    #[cfg(feature = "dev-tools")]
    pub(crate) fn hold_disconnected(&self) -> bool {
        matches!(
            self.held,
            Some(
                Hold::Looking
                    | Hold::Starting
                    | Hold::Backup
                    | Hold::Migration
                    | Hold::Catalog { .. }
                    | Hold::History { .. }
                    | Hold::Gain { .. }
                    | Hold::Gone
            )
        )
    }

    #[cfg(feature = "dev-tools")]
    pub(crate) fn hold_devices_dimmed(&self) -> bool {
        self.hold_disconnected() || matches!(self.held, Some(Hold::Unassigned))
    }

    /// Computes this frame's waiting overlay, reveal level, and title-bar
    /// connection override.
    pub(crate) fn frame(&mut self, inputs: &Inputs<'_>, window: &mut Window) -> Frame {
        let (scene, opacity, message, needs_frame) =
            self.step(inputs, crate::platform::reduce_motion());
        if needs_frame {
            window.request_animation_frame();
        }

        let page = if !inputs.on_wall || scene.shows_wall() {
            None
        } else {
            Some(waiting(&scene, inputs, opacity, message))
        };
        let revealing = self.reveal.is_some();

        let level = if !inputs.on_wall || scene.shows_wall() {
            1.
        } else {
            1. - opacity
        };

        let presentation = Presentation {
            level,
            suppress_hub_toast: inputs.on_wall && scene.suppresses_hub_toast(),
        };

        Frame {
            scene,
            page,
            revealing,
            presentation,
            on_wall: inputs.on_wall,
        }
    }

    fn step(&mut self, inputs: &Inputs<'_>, reduce_motion: bool) -> (Scene, f32, f32, bool) {
        let mut needs_frame = false;
        let raw = self.classify(inputs);
        let mut scene = match (&self.last, &raw) {
            (Scene::Looking, Scene::Loading { .. }) => {
                let since = *self.connected_at.get_or_insert(inputs.now);
                if inputs.now.duration_since(since) < LOOKING_HOLD {
                    needs_frame = true;
                    Scene::Looking
                } else {
                    raw
                }
            }
            _ => {
                if !matches!(raw, Scene::Loading { .. }) {
                    self.connected_at = None;
                }
                raw
            }
        };

        let mut opacity = 1.;
        let mut message = 1.;
        if scene == Scene::Ready && !self.last.shows_wall() && !reduce_motion && inputs.on_wall {
            let started = *self.reveal.get_or_insert(inputs.now);
            let t = (inputs.now.duration_since(started).as_secs_f32() / REVEAL_SECS).min(1.);
            // Clear the centered words before the first row's labels appear
            // underneath. The header stays in place throughout.
            message = (1. - t / 0.32).max(0.);
            opacity = ((1. - t) / 0.76).min(1.).powi(2);
            if t < 1. {
                scene = self.last.clone();
                needs_frame = true;
            } else {
                self.reveal = None;
            }
        } else {
            self.reveal = None;
        }

        self.last = scene.clone();
        (scene, opacity, message, needs_frame)
    }

    fn classify(&self, inputs: &Inputs<'_>) -> Scene {
        #[cfg(feature = "dev-tools")]
        if let Some(held) = &self.held {
            return held.scene(inputs.collection, inputs.now_ms);
        }

        if let Some(status) = &inputs.link.preparing {
            return Scene::Preparing(status.clone());
        }

        if let Some(name) = inputs.reconnecting {
            return Scene::Reconnecting {
                name: name.to_owned(),
            };
        }

        match &inputs.link.state {
            State::Looking => Scene::Looking,
            State::Away {
                why,
                message,
                data_dir,
            } => {
                let facts = message
                    .clone()
                    .or_else(|| data_dir.as_ref().map(|dir| format!("Looked in {dir}")));
                let can_look = why.words().2;
                match why {
                    Why::Starting => Scene::Starting,
                    Why::Lost => Scene::Looking,
                    Why::NotRunning => Scene::Gone {
                        title: "No server is running",
                        note: format!(
                            "Start the server on {} to open your library.",
                            this_computer_lower()
                        ),
                        facts,
                        can_look,
                    },
                    Why::Unreachable => Scene::Gone {
                        title: "The server isn’t answering",
                        note: format!(
                            "A server is running on {}, but it didn’t answer.",
                            this_computer_lower()
                        ),
                        facts,
                        can_look,
                    },
                    Why::Incompatible => Scene::Gone {
                        title: "The server is from another release",
                        note: "Use the app and server from the same release.".to_owned(),
                        facts,
                        can_look,
                    },
                    Why::Failed => Scene::Gone {
                        title: "Couldn’t find the server",
                        note: "Check that Ritornel can read its data folder.".to_owned(),
                        facts,
                        can_look,
                    },
                }
            }
            State::Connected(net) => {
                if !net.holds {
                    let facts = net.versions.as_ref().map(|v| {
                        format!(
                            "Server {} · Contract {} · SQLite {} · Schema {}",
                            v.server, v.contract, v.sqlite, v.server_schema
                        )
                    });
                    return match net.role {
                        ServerRole::Unassigned => Scene::Unassigned,
                        ServerRole::Hub => Scene::Gone {
                            title: "Couldn’t read the library",
                            note: format!("Connected to {}, which holds your library.", net.name),
                            facts,
                            can_look: false,
                        },
                        ServerRole::Satellite => Scene::Gone {
                            title: "Your library is on another server",
                            note: format!("Connected to {}, a linked satellite.", net.name),
                            facts,
                            can_look: false,
                        },
                    };
                }

                if !inputs.listed {
                    match away::state(net, inputs.now_ms) {
                        HubState::Away(away) => {
                            return Scene::Away {
                                hub: away.hub,
                                since_ms: away.since_ms,
                            };
                        }
                        HubState::Quiet { hub } => {
                            if inputs.wall_handles_blank {
                                return Scene::Ready;
                            }
                            return Scene::Calling { hub };
                        }
                        HubState::Fine => {
                            if inputs.wall_handles_blank {
                                return Scene::Ready;
                            }
                            return Scene::Loading {
                                collection: inputs.collection,
                            };
                        }
                    }
                }

                if inputs.confirmed_empty {
                    return Scene::Empty;
                }

                Scene::Ready
            }
        }
    }
}

/// Output of [`Stage::frame`], consumed by `Shell::render`.
pub(crate) struct Frame {
    pub scene: Scene,
    pub page: Option<AnyElement>,
    /// True while the waiting veil is fading out over the loaded wall. When
    /// false and `page` is `Some`, `Shell` mounts only `page` so hidden wall
    /// controls are absent from focus traversal and the accessibility tree.
    pub revealing: bool,
    pub presentation: Presentation,
    on_wall: bool,
}

impl Frame {
    /// Applies the single unified decision to the title bar's server/unconnected
    /// connection slot.
    pub(crate) fn connection(
        &self,
        mut server: Option<frame::Server>,
        unconnected: (&'static str, Status),
    ) -> (Option<frame::Server>, (String, Status)) {
        if !self.on_wall {
            return (server, (unconnected.0.to_owned(), unconnected.1));
        }
        let quiet = (String::new(), Status::Working);
        match &self.scene {
            Scene::Looking | Scene::Starting | Scene::Preparing(_) | Scene::Calling { .. } => {
                (None, quiet)
            }
            Scene::Away { hub, .. } => {
                if let Some(s) = &mut server {
                    s.name = hub.clone().into();
                    s.away = true;
                } else {
                    // Under a dev-tools hold without a live satellite session,
                    // still show the amber ring + hub name.
                    return (
                        Some(frame::Server {
                            name: hub.clone().into(),
                            away: true,
                            card: None,
                            bounds: std::rc::Rc::default(),
                            on_hover: std::rc::Rc::new(|_, _, _| {}),
                        }),
                        quiet,
                    );
                }
                (server, quiet)
            }
            Scene::Reconnecting { name } => (None, (name.clone(), Status::Working)),
            Scene::Gone { can_look, .. } => {
                if *can_look && unconnected.1 == Status::Working {
                    (None, (unconnected.0.to_owned(), unconnected.1))
                } else {
                    (None, ("Not connected".to_owned(), Status::Fail))
                }
            }
            Scene::Ready | Scene::Loading { .. } | Scene::Empty | Scene::Unassigned => {
                (server, (unconnected.0.to_owned(), unconnected.1))
            }
        }
    }
}

/// Human-facing phase title and optional count unit for `preparing.json`.
pub(crate) fn preparing_copy(status: &PreparingStatus) -> (&'static str, Option<&'static str>) {
    match &status.phase {
        PreparingPhase::Backup => ("Backing up your library", None),
        PreparingPhase::Migration => ("Updating your library", None),
        PreparingPhase::Catalog => ("Rebuilding the catalog", Some("tracks")),
        PreparingPhase::History => ("Updating listening history", Some("plays")),
        PreparingPhase::Gain => ("Reading volume levels", Some("tracks")),
        PreparingPhase::Unrecognized(_) => match status.step {
            Preparing::Backup => ("Backing up your library", None),
            Preparing::Migration => ("Preparing your library", None),
            Preparing::History => ("Updating listening history", Some("plays")),
        },
    }
}

fn preparing_parts(status: &PreparingStatus) -> (&'static str, Option<(u64, u64, &'static str)>) {
    let (title, unit) = preparing_copy(status);
    let count = unit.and_then(|unit| status.progress().map(|(done, total)| (done, total, unit)));
    (title, count)
}

/// Centered status column for a preparing server, shared by Library and
/// History pages.
pub(crate) fn preparing_column(status: &PreparingStatus) -> gpui::Div {
    let (title, count) = preparing_parts(status);
    status_column(title, None, count, true, None, None)
}

type ActionButton = (
    &'static str,
    Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>,
);

fn status_column(
    title: impl Into<gpui::SharedString>,
    note: Option<String>,
    count: Option<(u64, u64, &'static str)>,
    spinning: bool,
    action: Option<ActionButton>,
    facts: Option<String>,
) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .child(
            div()
                .font_family(DISPLAY_FONT)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(26.))
                .line_height(px(34.))
                .child(title.into()),
        )
        .when_some(note, |column, text| {
            column.child(div().mt(px(8.)).text_color(theme::dim()).child(text))
        })
        .when_some(count, |column, (done, total, unit)| {
            let ratio = done as f32 / total as f32;
            column
                .child(
                    div()
                        .mt(px(17.))
                        .w(px(288.))
                        .h(px(4.))
                        .rounded(px(2.))
                        .bg(theme::fill2())
                        .child(
                            div()
                                .h_full()
                                .rounded(px(2.))
                                .bg(theme::acc())
                                .w(relative(ratio)),
                        ),
                )
                .child(
                    div()
                        .mt(px(10.))
                        .font_features(crate::bar::tabular())
                        .text_size(px(13.))
                        .line_height(px(18.))
                        .text_color(theme::dim())
                        .child(format!(
                            "{} of {} {unit}",
                            words::thousands(done),
                            words::thousands(total)
                        )),
                )
        })
        .when(spinning && count.is_none(), |column| {
            column.child(
                div()
                    .mt(px(14.))
                    .child(Mark::here(Status::Working).draw(18.)),
            )
        })
        .when_some(action, |column, (label, on_click)| {
            column.child(
                div()
                    .mt(px(20.))
                    .flex()
                    .justify_center()
                    .debug_selector(|| "launch-action".into())
                    .child(
                        crate::button::Button::new(
                            "launch-action",
                            label,
                            crate::button::Role::Secondary,
                        )
                        .on_click(on_click),
                    ),
            )
        })
        .when_some(facts, |column, text| {
            column.child(
                div()
                    .mt(px(16.))
                    .max_w(px(520.))
                    .text_center()
                    .text_size(px(theme::text::LABEL))
                    .text_color(theme::faint())
                    .child(text),
            )
        })
}

struct WaitingCopy {
    title: String,
    note: Option<String>,
    count: Option<(u64, u64, &'static str)>,
    spinning: bool,
    action: Option<ActionButton>,
    facts: Option<String>,
}

fn waiting_copy(scene: &Scene, inputs: &Inputs<'_>) -> WaitingCopy {
    let mut copy = WaitingCopy {
        title: String::new(),
        note: None,
        count: None,
        spinning: false,
        action: None,
        facts: None,
    };
    match scene {
        Scene::Looking => {
            copy.title = "Looking for the server".to_owned();
            copy.spinning = true;
        }
        Scene::Starting => {
            copy.title = "Starting the server".to_owned();
            copy.spinning = true;
        }
        Scene::Preparing(status) => {
            let (title, count) = preparing_parts(status);
            copy.title = title.to_owned();
            copy.count = count;
            copy.spinning = true;
        }
        Scene::Loading { collection } => {
            copy.title = format!("Loading {collection}");
            copy.spinning = true;
        }
        Scene::Calling { hub } => {
            copy.title = format!("Connecting to {hub}");
            copy.spinning = true;
        }
        Scene::Away { hub, since_ms } => {
            let away = away::Away {
                hub: hub.clone(),
                since_ms: *since_ms,
            };
            let clock = away::clock();
            copy.title = format!("Can’t reach {hub}");
            copy.note = Some(away.retry_note(&clock));
        }
        Scene::Empty => {
            copy.title = "Your library is empty.".to_owned();
            copy.note = Some("Add a music folder in Settings › Library.".to_owned());
        }
        Scene::Unassigned => {
            copy.title = "No library yet".to_owned();
            copy.note = Some("Add a music folder or connect to a hub in Settings.".to_owned());
            copy.action = Some((
                "Open Settings",
                Box::new(|_, _, cx| {
                    crate::settings::open(Some(crate::settings::Section::Library), cx);
                }),
            ));
        }
        Scene::Gone {
            title,
            note,
            facts,
            can_look,
        } => {
            copy.title = (*title).to_owned();
            copy.note = Some(note.clone());
            copy.facts = facts.clone();
            if *can_look && let Some(link) = inputs.link_entity.clone() {
                let label = if inputs.link.looking {
                    "Looking…"
                } else {
                    "Look again"
                };
                copy.action = Some((
                    label,
                    Box::new(move |_, _, cx| link.update(cx, |link, cx| link.look_again(cx))),
                ));
            }
        }
        Scene::Reconnecting { .. } | Scene::Ready => {}
    }
    copy
}

fn waiting(scene: &Scene, inputs: &Inputs<'_>, opacity: f32, message: f32) -> AnyElement {
    let copy = waiting_copy(scene, inputs);

    let header = Header {
        title: inputs.title,
        enabled: true,
        count: None,
        facts: None,
        order: Some(inputs.order),
        filter: Some((inputs.filter_count, false)),
        panel: None,
        gutter: crate::wall::gutter(inputs.width - inputs.rail),
        scroll_start: 0.,
    }
    .render(inputs.rail, 0., |menu, _label| {
        let id = match menu {
            HeaderMenu::Collection => "launch-collection",
            HeaderMenu::Order => "launch-order",
            HeaderMenu::Filters => "launch-filters",
        };
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(8.))
            .rounded(px(8.))
            .px(px(8.))
            .opacity(if menu == HeaderMenu::Collection {
                1.
            } else {
                0.46
            })
    });

    let top =
        ((inputs.height - crate::wall::TITLE_BAR - crate::wall::PLAYER_BAR) * 0.40 - 30.).max(105.);
    let status = status_column(
        copy.title,
        copy.note,
        copy.count,
        copy.spinning,
        copy.action,
        copy.facts,
    )
    .opacity(message)
    .absolute()
    .top(px(top))
    .left_0()
    .right_0();

    div()
        .id("launch-waiting")
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .bg(theme::bg())
        .opacity(opacity)
        .occlude()
        .child(header)
        .child(status)
        .into_any_element()
}

fn this_computer_lower() -> String {
    let label = crate::platform::THIS_COMPUTER;
    let mut chars = label.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_lowercase(), chars.as_str()),
        None => "this computer".to_owned(),
    }
}

/// Dev-tools-only state override for inspecting and capturing every launch,
/// update, satellite, and reconnect state without replaying fake files in
/// shipped builds.
#[cfg(feature = "dev-tools")]
#[derive(Debug, Clone)]
pub(crate) enum Hold {
    Looking,
    Starting,
    Backup,
    Migration,
    Catalog { done: u64, total: u64 },
    History { done: u64, total: u64 },
    Gain { done: u64, total: u64 },
    Loading,
    Empty,
    Unassigned,
    Gone,
    Calling { hub: String },
    Away { hub: String },
    Reconnecting { name: String },
    Ready,
}

#[cfg(feature = "dev-tools")]
impl Hold {
    pub(crate) fn parse(spec: &str) -> Option<Self> {
        let mut parts = spec.split_whitespace();
        let name = parts.next()?.to_ascii_lowercase();
        let rest = parts.collect::<Vec<_>>().join(" ");
        let counts = |default: (u64, u64)| -> (u64, u64) {
            rest.split_once('/')
                .and_then(|(a, b)| a.trim().parse().ok().zip(b.trim().parse().ok()))
                .unwrap_or(default)
        };
        let hub = || {
            if rest.is_empty() {
                "Studio Mac".to_owned()
            } else {
                rest.clone()
            }
        };
        Some(match name.as_str() {
            "looking" => Self::Looking,
            "starting" => Self::Starting,
            "backup" => Self::Backup,
            "migration" => Self::Migration,
            "catalog" => {
                let (done, total) = counts((5_419, 12_000));
                Self::Catalog { done, total }
            }
            "history" => {
                let (done, total) = counts((6_000, 9_500));
                Self::History { done, total }
            }
            "gain" | "volume" => {
                let (done, total) = counts((1_000, 1_400));
                Self::Gain { done, total }
            }
            "loading" | "artists" => Self::Loading,
            "empty" => Self::Empty,
            "unassigned" => Self::Unassigned,
            "gone" | "stopped" => Self::Gone,
            "calling" | "connecting" => Self::Calling { hub: hub() },
            "away" => Self::Away { hub: hub() },
            "reconnecting" => Self::Reconnecting { name: hub() },
            "ready" => Self::Ready,
            _ => return None,
        })
    }

    fn scene(&self, collection: &'static str, now_ms: i64) -> Scene {
        match self {
            Self::Looking => Scene::Looking,
            Self::Starting => Scene::Starting,
            Self::Backup => Scene::Preparing(PreparingStatus {
                step: Preparing::Backup,
                phase: PreparingPhase::Backup,
                done: None,
                total: None,
            }),
            Self::Migration => Scene::Preparing(PreparingStatus {
                step: Preparing::Migration,
                phase: PreparingPhase::Migration,
                done: None,
                total: None,
            }),
            Self::Catalog { done, total } => Scene::Preparing(PreparingStatus {
                step: Preparing::Migration,
                phase: PreparingPhase::Catalog,
                done: Some(*done),
                total: Some(*total),
            }),
            Self::History { done, total } => Scene::Preparing(PreparingStatus {
                step: Preparing::History,
                phase: PreparingPhase::History,
                done: Some(*done),
                total: Some(*total),
            }),
            Self::Gain { done, total } => Scene::Preparing(PreparingStatus {
                step: Preparing::Migration,
                phase: PreparingPhase::Gain,
                done: Some(*done),
                total: Some(*total),
            }),
            Self::Loading => Scene::Loading { collection },
            Self::Empty => Scene::Empty,
            Self::Unassigned => Scene::Unassigned,
            Self::Gone => Scene::Gone {
                title: "No server is running",
                note: format!(
                    "Start the server on {} to open your library.",
                    this_computer_lower()
                ),
                facts: None,
                can_look: false,
            },
            Self::Calling { hub } => Scene::Calling { hub: hub.clone() },
            Self::Away { hub } => Scene::Away {
                hub: hub.clone(),
                since_ms: now_ms - away::QUIET_MS,
            },
            Self::Reconnecting { name } => Scene::Reconnecting { name: name.clone() },
            Self::Ready => Scene::Ready,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparing_copy_matches_every_phase_and_falls_back_on_unknown() {
        let status = |step, phase| PreparingStatus {
            step,
            phase,
            done: None,
            total: None,
        };
        assert_eq!(
            preparing_copy(&status(Preparing::Backup, PreparingPhase::Backup)),
            ("Backing up your library", None)
        );
        assert_eq!(
            preparing_copy(&status(Preparing::Migration, PreparingPhase::Migration)),
            ("Updating your library", None)
        );
        assert_eq!(
            preparing_copy(&status(Preparing::Migration, PreparingPhase::Catalog)),
            ("Rebuilding the catalog", Some("tracks"))
        );
        assert_eq!(
            preparing_copy(&status(Preparing::History, PreparingPhase::History)),
            ("Updating listening history", Some("plays"))
        );
        assert_eq!(
            preparing_copy(&status(Preparing::Migration, PreparingPhase::Gain)),
            ("Reading volume levels", Some("tracks"))
        );
        assert_eq!(
            preparing_copy(&status(
                Preparing::Migration,
                PreparingPhase::Unrecognized("future".into()),
            )),
            ("Preparing your library", None)
        );
    }

    #[test]
    fn connection_is_quiet_during_waiting_and_switches_at_away() {
        let frame = |scene| Frame {
            scene,
            page: None,
            revealing: false,
            presentation: Presentation::default(),
            on_wall: true,
        };
        for quiet_scene in [
            Scene::Looking,
            Scene::Starting,
            Scene::Calling {
                hub: "Studio Mac".into(),
            },
            Scene::Preparing(PreparingStatus {
                step: Preparing::Backup,
                phase: PreparingPhase::Backup,
                done: None,
                total: None,
            }),
        ] {
            let (server, (text, _)) =
                frame(quiet_scene).connection(None, ("Connecting…", Status::Working));
            assert!(server.is_none());
            assert!(text.is_empty());
        }
        let (server, (text, status)) = frame(Scene::Gone {
            title: "No server is running",
            note: String::new(),
            facts: None,
            can_look: false,
        })
        .connection(None, ("Connecting…", Status::Working));
        assert!(server.is_none());
        assert_eq!((text.as_str(), status), ("Not connected", Status::Fail));
    }

    fn test_inputs<'a>(link: &'a Link, now: Instant, now_ms: i64) -> Inputs<'a> {
        Inputs {
            link,
            link_entity: None,
            on_wall: true,
            listed: false,
            confirmed_empty: false,
            wall_handles_blank: false,
            reconnecting: None,
            title: "Artists",
            collection: "artists",
            order: "By name",
            filter_count: 0,
            width: 1200.,
            rail: 0.,
            height: 800.,
            now,
            now_ms,
        }
    }

    fn connected_link(net: std::sync::Arc<crate::net::Net>) -> Link {
        let mut link = Link::testing_empty();
        link.state = State::Connected(net);
        link
    }

    #[tokio::test]
    async fn looking_holds_300ms_before_loading_and_reveals_over_180ms() {
        let (send, _calls) = tokio::sync::mpsc::channel(1);
        let (_answers, receive) = tokio::sync::mpsc::channel(1);
        let client = std::sync::Arc::new(ritornel_client::Client::over_memory(send, receive));
        let net = std::sync::Arc::new(crate::net::Net::test_session(client, ServerRole::Hub));
        let link = connected_link(net);

        let t0 = Instant::now();
        let mut stage = Stage::new(false, false, "artists");

        // Connected before 300 ms: still holds "Looking for the server".
        let (scene, opacity, message, needs_frame) =
            stage.step(&test_inputs(&link, t0, 1000), false);
        assert_eq!(scene, Scene::Looking);
        assert_eq!((opacity, message, needs_frame), (1., 1., true));

        let (scene, _, _, needs_frame) = stage.step(
            &test_inputs(&link, t0 + Duration::from_millis(299), 1299),
            false,
        );
        assert_eq!(scene, Scene::Looking);
        assert!(needs_frame);

        // At 300 ms, switches to "Loading artists".
        let (scene, _, _, needs_frame) = stage.step(
            &test_inputs(&link, t0 + Duration::from_millis(300), 1300),
            false,
        );
        assert_eq!(
            scene,
            Scene::Loading {
                collection: "artists"
            }
        );
        assert!(!needs_frame);

        // List arrives: 180 ms reveal clears words first (by 32%), then veil.
        let mut listed = test_inputs(&link, t0 + Duration::from_millis(300), 1300);
        listed.listed = true;
        let (scene, opacity0, msg0, needs_frame) = stage.step(&listed, false);
        assert!(matches!(scene, Scene::Loading { .. }));
        assert_eq!((opacity0, msg0, needs_frame), (1., 1., true));

        listed.now = t0 + Duration::from_millis(360);
        let (scene, opacity_mid, msg_mid, needs_frame) = stage.step(&listed, false);
        assert!(matches!(scene, Scene::Loading { .. }));
        assert_eq!(msg_mid, 0.);
        assert!(opacity_mid > 0. && opacity_mid < 1.);
        assert!(needs_frame);

        listed.now = t0 + Duration::from_millis(480);
        let (scene, _, _, needs_frame) = stage.step(&listed, false);
        assert_eq!(scene, Scene::Ready);
        assert!(!needs_frame);

        // Under Reduce Motion, arrival snaps directly to Ready with no animation.
        let mut still_stage = Stage::new(false, false, "artists");
        let (scene, _, _, needs_frame) = still_stage.step(&listed, true);
        assert_eq!(scene, Scene::Ready);
        assert!(!needs_frame);
    }

    #[tokio::test]
    async fn satellite_calling_switches_to_away_at_5s_and_suppresses_toast() {
        let (send, _calls) = tokio::sync::mpsc::channel(1);
        let (_answers, receive) = tokio::sync::mpsc::channel(1);
        let client = std::sync::Arc::new(ritornel_client::Client::over_memory(send, receive));
        let went = 1_700_000_000_000;
        let mut net = crate::net::Net::satellite(client, false);
        let Some(status) = net.hub.as_mut() else {
            unreachable!("satellite has hub");
        };
        status.since_at_ms = Some(went);
        status.name = "Studio Mac".to_owned();
        let link = connected_link(std::sync::Arc::new(net));

        let t0 = Instant::now();
        let mut stage = Stage::new(false, false, "artists");

        let (scene, _, _, _) = stage.step(&test_inputs(&link, t0, went + away::QUIET_MS - 1), true);
        assert_eq!(
            scene,
            Scene::Calling {
                hub: "Studio Mac".to_owned()
            }
        );
        assert!(scene.suppresses_hub_toast());

        let (scene, _, _, _) = stage.step(&test_inputs(&link, t0, went + away::QUIET_MS), true);
        assert_eq!(
            scene,
            Scene::Away {
                hub: "Studio Mac".to_owned(),
                since_ms: went,
            }
        );
        assert!(scene.suppresses_hub_toast());
        let frame = Frame {
            scene,
            page: None,
            revealing: false,
            presentation: Presentation::default(),
            on_wall: true,
        };
        let (server, _) = frame.connection(None, ("Connecting…", Status::Working));
        let Some(server) = server else {
            unreachable!("away scene shows amber hub mark");
        };
        assert!(server.away);
        assert_eq!(server.name.as_ref(), "Studio Mac");
    }

    #[tokio::test]
    async fn confirmed_empty_and_unassigned_are_distinct() {
        let (send, _calls) = tokio::sync::mpsc::channel(1);
        let (_answers, receive) = tokio::sync::mpsc::channel(1);
        let client = std::sync::Arc::new(ritornel_client::Client::over_memory(send, receive));
        let mut unassigned =
            crate::net::Net::test_session(std::sync::Arc::clone(&client), ServerRole::Unassigned);
        unassigned.holds = false;
        let link = connected_link(std::sync::Arc::new(unassigned));
        let mut stage = Stage::new(false, false, "artists");
        let t0 = Instant::now();
        let (scene, _, _, _) = stage.step(&test_inputs(&link, t0, 1000), true);
        assert_eq!(scene, Scene::Unassigned);

        let hub_link = connected_link(std::sync::Arc::new(crate::net::Net::test_session(
            client,
            ServerRole::Hub,
        )));
        let mut inputs = test_inputs(&hub_link, t0, 1000);
        inputs.listed = true;
        inputs.confirmed_empty = true;
        let (scene, _, _, _) = stage.step(&inputs, true);
        assert_eq!(scene, Scene::Empty);

        // Filtered-empty wall renders its own blank state rather than "Your library is empty".
        inputs.confirmed_empty = false;
        inputs.wall_handles_blank = true;
        let (scene, _, _, _) = stage.step(&inputs, true);
        assert_eq!(scene, Scene::Ready);
    }

    #[tokio::test]
    async fn non_hub_failure_breaks_out_of_quiet_satellite_wait_and_gone_exposes_look_again() {
        let (send, _calls) = tokio::sync::mpsc::channel(1);
        let (_answers, receive) = tokio::sync::mpsc::channel(1);
        let client = std::sync::Arc::new(ritornel_client::Client::over_memory(send, receive));
        let went = 1_700_000_000_000;
        let mut net = crate::net::Net::satellite(client, false);
        let Some(status) = net.hub.as_mut() else {
            unreachable!("satellite has hub");
        };
        status.since_at_ms = Some(went);
        status.name = "Studio Mac".to_owned();
        let link = connected_link(std::sync::Arc::new(net));

        let t0 = Instant::now();
        let mut stage = Stage::new(false, false, "artists");
        let mut inputs = test_inputs(&link, t0, went + 100);
        inputs.wall_handles_blank = true;
        let (scene, _, _, _) = stage.step(&inputs, true);
        assert_eq!(
            scene,
            Scene::Ready,
            "non-hub read error must not stay trapped behind Calling spinner"
        );

        // Once the hub is confirmed Away, Away still takes precedence.
        inputs.now_ms = went + away::QUIET_MS;
        let (scene, _, _, _) = stage.step(&inputs, true);
        assert!(matches!(scene, Scene::Away { .. }));

        // A failed server start exposes Look again and diagnostic facts.
        let mut failed = Link::testing_empty();
        failed.state = State::Away {
            why: Why::Failed,
            message: Some("spawn failed".into()),
            data_dir: Some("/tmp/ritornel".into()),
        };
        let (scene, _, _, _) = stage.step(&test_inputs(&failed, t0, 1000), true);
        assert_eq!(
            scene,
            Scene::Gone {
                title: "Couldn’t find the server",
                note: "Check that Ritornel can read its data folder.".to_owned(),
                facts: Some("spawn failed".to_owned()),
                can_look: true,
            }
        );
    }

    #[test]
    fn reconnecting_keeps_wall_visible_and_yields_to_preparing() {
        let mut link = Link::testing_empty();
        link.state = State::Away {
            why: Why::Lost,
            message: None,
            data_dir: None,
        };
        let t0 = Instant::now();
        let mut stage = Stage::new(true, true, "artists");
        let mut inputs = test_inputs(&link, t0, 1000);
        inputs.reconnecting = Some("Studio Mac");

        let (scene, _, _, needs_frame) = stage.step(&inputs, false);
        assert_eq!(
            scene,
            Scene::Reconnecting {
                name: "Studio Mac".to_owned()
            }
        );
        assert!(scene.shows_wall());
        assert!(!needs_frame);
        let frame = Frame {
            scene,
            page: None,
            revealing: false,
            presentation: Presentation::default(),
            on_wall: true,
        };
        let (server, (text, status)) = frame.connection(None, ("Connecting…", Status::Working));
        assert!(server.is_none());
        assert_eq!((text.as_str(), status), ("Studio Mac", Status::Working));

        // Preparing takes precedence over reconnecting.
        link.preparing = Some(PreparingStatus {
            step: Preparing::Backup,
            phase: PreparingPhase::Backup,
            done: None,
            total: None,
        });
        let inputs = Inputs {
            link: &link,
            reconnecting: Some("Studio Mac"),
            ..test_inputs(&link, t0, 1000)
        };
        let (scene, _, _, _) = stage.step(&inputs, true);
        assert!(matches!(scene, Scene::Preparing(_)));
    }

    #[tokio::test]
    async fn connected_stage_starts_loading_never_looking() {
        let t0 = Instant::now();
        let (send, _calls) = tokio::sync::mpsc::channel(1);
        let (_answers, receive) = tokio::sync::mpsc::channel(1);
        let client = std::sync::Arc::new(ritornel_client::Client::over_memory(send, receive));
        let net = std::sync::Arc::new(crate::net::Net::satellite(client, true));
        let link = connected_link(net);
        let mut stage = Stage::new(false, true, "artists");
        let inputs = test_inputs(&link, t0, 10_000);
        let (scene, _, _, needs_frame) = stage.step(&inputs, false);
        assert_eq!(
            scene,
            Scene::Loading {
                collection: "artists",
            }
        );
        assert!(
            !needs_frame,
            "an already-connected stage must not hold LOOKING_HOLD"
        );
    }

    #[cfg(feature = "dev-tools")]
    #[test]
    fn hold_parse_covers_every_scene() {
        for name in [
            "looking",
            "starting",
            "backup",
            "migration",
            "catalog",
            "history",
            "gain",
            "loading",
            "empty",
            "unassigned",
            "gone",
            "calling",
            "away",
            "reconnecting",
            "ready",
        ] {
            assert!(Hold::parse(name).is_some(), "missing Hold::parse({name})");
        }
        assert!(Hold::parse("unknown").is_none());
    }
}
