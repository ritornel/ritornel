//! The Devices page ("Devices" in docs/internals/desktop.md): the players
//! and folders music is synced to, in a column at the left, and the page of
//! the one chosen. A device has one page, the same before it is set up and
//! after: what it is and what the next sync would come to at the top, then
//! its room, then what happens next (`sync.rs`), what goes on it
//! (`music.rs`) and what was played on it (`plays.rs`). What is known of the
//! devices is the window's (`model.rs`), whatever page is open.

pub(crate) mod drawings;
mod model;
mod music;
mod plays;
mod room;
mod sync;
#[cfg(test)]
mod tests;
mod thumbs;
mod words;

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, ClickEvent, Context, Div, Entity, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, ScrollEvent, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, canvas, div, px,
};
use ritornel_contract::{
    Id, SyncDevice, SyncDeviceActionKind, SyncDeviceActionState, SyncDeviceAttentionLevel,
    SyncDeviceDetail, SyncDeviceKind, SyncDeviceLogging, SyncDeviceProblemReason,
    SyncDevicePurpose, SyncDeviceRole, SyncDeviceSetup, SyncDeviceUnit,
};

pub(crate) use model::Devices;
use model::{Doing, MainButton, Open, Primary, Shown, View};

use crate::blank::Blank;
use crate::button::{Button, Role, icon_button};
use crate::controls;
use crate::icons::icon;
use crate::input::{Field, FieldEvent};
use crate::marks::said;
use crate::menu::{Entry, item};
use crate::settings::words::Clock;
use crate::theme::{self, Status};
use crate::wall::viewport_of;

/// How wide the column of devices is, and the gap to the page.
const COLUMN: f32 = 206.;
const COLUMN_GAP: f32 = 30.;
/// How far down the page's content starts, and the column beside it.
const TOP: f32 = 24.;

/// What a field on the page is being typed into for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Typing {
    Name,
    Reserve,
    Limit,
    /// What to add to the music, and as what.
    Find(SyncDeviceRole),
}

pub(crate) struct DevicesPage {
    devices: Entity<Devices>,
    /// The window's own focus, given back when a field is done with.
    home: FocusHandle,
    field: Entity<Field>,
    typing: Option<(Id, Typing)>,
    /// The field has been put away, and the window takes the keys back.
    refocus: bool,
    found: music::Found,
    /// The device that is about to be forgotten, once that is agreed to.
    forgetting: Option<Id>,
    thumbs: thumbs::Thumbs,
    /// The device drawn last: another starts at its top.
    drawn: Option<Id>,
    pub top: f32,
    elastic: crate::elastic::Elastic,
    height: Rc<Cell<f32>>,
    _devices: Subscription,
    _field: Subscription,
}

impl DevicesPage {
    pub(crate) fn new(devices: Entity<Devices>, home: FocusHandle, cx: &mut Context<Self>) -> Self {
        let field = cx.new(|cx| Field::new("", cx));
        let typed = cx.subscribe(
            &field,
            |page: &mut Self, _, event: &FieldEvent, cx| match event {
                FieldEvent::Changed(text) => page.find(text.to_string(), cx),
                FieldEvent::Entered => page.entered(cx),
                FieldEvent::Escaped => page.stop_typing(cx),
                FieldEvent::Moved(_) => {}
            },
        );
        let heard = cx.observe(&devices, |_, _, cx| cx.notify());
        devices.update(cx, |devices, cx| devices.watch(true, cx));
        cx.on_release(|page, cx| {
            for image in page.thumbs.drain() {
                crate::covers::drop_unshared(image, None, cx);
            }
        })
        .detach();
        Self {
            devices,
            home,
            field,
            typing: None,
            refocus: false,
            found: music::Found::default(),
            forgetting: None,
            thumbs: thumbs::Thumbs::default(),
            drawn: None,
            top: 0.,
            elastic: crate::elastic::Elastic::default(),
            height: Rc::new(Cell::new(0.)),
            _devices: heard,
            _field: typed,
        }
    }

    /// The page shown again, or put behind another.
    pub(crate) fn seen(&mut self, seen: bool, cx: &mut Context<Self>) {
        if !seen {
            self.stop_typing(cx);
        }
        self.devices
            .update(cx, |devices, cx| devices.watch(seen, cx));
    }

    /// Whether it is ready to be seen: read, known not to be readable, or
    /// with no session to read it through.
    pub(crate) fn ready(&self, cx: &App) -> bool {
        let devices = self.devices.read(cx);
        if !devices.offered() || devices.net().is_none() || devices.list_problem.is_some() {
            return true;
        }
        match (&devices.list, &devices.open) {
            (None, _) => false,
            (Some(list), _) if list.is_empty() => true,
            (_, Some(open)) => open.detail.is_some() || open.problem.is_some(),
            (_, None) => false,
        }
    }

    /// Whether the page's field is what has the keys, typed into or put away.
    pub(crate) fn holds_keys(&self, window: &Window, cx: &App) -> bool {
        self.field.read(cx).focused(window)
    }

    /// The page's field, typed into, for tests.
    #[cfg(test)]
    pub(crate) fn focus_field(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.field
            .update(cx, |field, cx| field.focus_all(window, cx));
    }

    /// Whether a field of the page has the keys.
    pub(crate) fn typing(&self, window: &Window, cx: &App) -> bool {
        self.typing.is_some() && self.holds_keys(window, cx)
    }

    fn on_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let (_, viewport) = viewport_of(window);
        let max = (self.height.get() - viewport).max(0.);
        self.elastic
            .scroll(&mut self.top, crate::elastic::Wheel::of(event), max);
        cx.notify();
    }

    // ------------------------------------------------------------- the field

    fn type_into(
        &mut self,
        typing: Typing,
        text: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.devices.read(cx).open.as_ref().map(|open| open.id) else {
            return;
        };
        self.typing = Some((id, typing));
        self.found = music::Found::default();
        let text = text.into();
        self.field.update(cx, |field, cx| {
            field.fill(text, cx);
            field.focus_all(window, cx);
        });
        cx.notify();
    }

    fn stop_typing(&mut self, cx: &mut Context<Self>) {
        if self.typing.take().is_some() {
            self.refocus = true;
            self.found = music::Found::default();
            cx.notify();
        }
    }

    /// Takes what was typed.
    fn entered(&mut self, cx: &mut Context<Self>) {
        let Some((id, typing)) = self.typing else {
            return;
        };
        if !self.is_open(id, cx) {
            return self.stop_typing(cx);
        }
        let text = self.field.read(cx).text().to_string();
        match typing {
            Typing::Name => self
                .devices
                .update(cx, |devices, cx| devices.rename(&text, cx)),
            Typing::Reserve | Typing::Limit => {
                let Some(bytes) = music::gigabytes(&text) else {
                    return;
                };
                self.devices.update(cx, |devices, cx| {
                    if typing == Typing::Reserve {
                        music::set_reserve(devices, Some(bytes), cx);
                    } else {
                        music::set_limit(devices, Some(bytes), cx);
                    }
                });
            }
            Typing::Find(_) => return self.add_first_found(cx),
        }
        self.stop_typing(cx);
    }

    /// Whether `id` is the device chosen.
    fn is_open(&self, id: Id, cx: &App) -> bool {
        let open = self.devices.read(cx).open.as_ref();
        open.is_some_and(|open| open.id == id)
    }

    /// The field, where it is being typed into for `typing`.
    fn field_for(&self, typing: Typing, width: f32, cx: &Context<Self>) -> Option<Div> {
        let here = self
            .typing
            .is_some_and(|(id, now)| now == typing && self.is_open(id, cx));
        here.then(|| {
            div()
                .debug_selector(|| "device-field".into())
                .w(px(width))
                .h(px(30.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(8.))
                .bg(theme::fill())
                .border_1()
                .border_color(theme::acc())
                .text_size(px(13.))
                .on_mouse_down_out(cx.listener(move |page, _, _, cx| {
                    // A name is kept as the Finder keeps one, by clicking
                    // elsewhere; anything else is put away.
                    if typing == Typing::Name {
                        page.entered(cx);
                    } else if !matches!(typing, Typing::Find(_)) {
                        page.stop_typing(cx);
                    }
                }))
                .child(self.field.clone())
        })
    }

    // -------------------------------------------------------------- folders

    /// Asks for a folder with the system's chooser, and adds it.
    fn choose_folder(
        &self,
        purpose: Option<SyncDevicePurpose>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let handle = window.window_handle();
        let devices = self.devices.downgrade();
        cx.spawn(async move |_, cx| {
            let chosen = crate::platform::choose_folder(
                handle,
                "Choose".to_owned(),
                "Choose a folder, drive or card for Ritornel to sync music to.".to_owned(),
                cx,
            )
            .await;
            let _ = devices.update(cx, |devices, cx| match chosen {
                Ok(Some(path)) => devices.add_folder(path.display().to_string(), purpose, cx),
                Ok(None) => {}
                Err(error) => devices.chooser_failed(&error, cx),
            });
        })
        .detach();
    }

    /// The menu of what can be added. A player is found when it is plugged
    /// in, so it has nothing to choose.
    fn add_entries(&self, cx: &Context<Self>) -> Vec<Option<Entry>> {
        let mut entries = Vec::new();
        if self.devices.read(cx).may_add() {
            let page = cx.entity().downgrade();
            entries.push(Some(Entry::Sub {
                text: "Add Folder".to_owned(),
                items: PURPOSES
                    .iter()
                    .map(|(purpose, text)| {
                        let (page, purpose) = (page.clone(), *purpose);
                        item(text, move |window, cx| {
                            let _ = page.update(cx, |page, cx| {
                                page.choose_folder(Some(purpose), window, cx);
                            });
                        })
                    })
                    .collect(),
            }));
            entries.push(Some(Entry::Separator));
        }
        entries.push(Some(Entry::Action {
            text: "Players are found when they’re plugged in".to_owned(),
            enabled: false,
            checked: false,
            run: Box::new(|_, _| {}),
        }));
        entries
    }

    /// What the device chosen can have done to it, behind its dots.
    fn device_entries(&self, cx: &Context<Self>) -> Vec<Option<Entry>> {
        let devices = self.devices.read(cx);
        let Some(detail) = devices.open.as_ref().and_then(|open| open.detail.as_ref()) else {
            return self.add_entries(cx);
        };
        let idle = model::may_let_go(detail, devices.doing());
        let change = devices.may_change();
        let alone = devices.list.as_ref().is_some_and(|list| list.len() == 1);
        let page = cx.entity().downgrade();
        let act =
            |text: &str, enabled: bool, run: fn(&mut Self, &mut Window, &mut Context<Self>)| {
                let page = page.clone();
                Some(Entry::Action {
                    text: text.to_owned(),
                    enabled,
                    checked: false,
                    run: Box::new(move |window, cx| {
                        let _ = page.update(cx, |page, cx| run(page, window, cx));
                    }),
                })
            };
        let ignored = detail.device.setup == SyncDeviceSetup::Ignored;
        let now = drawings::key(&devices.icon(&detail.device), detail.device.kind);
        let icons = drawings::choices()
            .map(|(key, name)| {
                let devices = self.devices.clone();
                Some(Entry::Action {
                    text: name.to_owned(),
                    enabled: change,
                    checked: key == now,
                    run: Box::new(move |_, cx| {
                        devices.update(cx, |devices, cx| devices.set_icon(Some(key), cx));
                    }),
                })
            })
            .collect();
        let mut entries = vec![
            act("Rename", change, |page, window, cx| page.rename(window, cx)),
            Some(Entry::Sub {
                text: "Icon".to_owned(),
                items: icons,
            }),
            Some(Entry::Separator),
            act(
                if ignored { "Stop Ignoring" } else { "Ignore" },
                change && idle,
                |page, _, cx| {
                    page.devices.update(cx, |devices, cx| {
                        let ignored = devices
                            .open
                            .as_ref()
                            .and_then(|open| open.detail.as_ref())
                            .is_some_and(|detail| detail.device.setup == SyncDeviceSetup::Ignored);
                        devices.ignore(!ignored, cx);
                    });
                },
            ),
            act("Forget…", change && idle, |page, _, cx| {
                page.ask_to_forget(cx)
            }),
        ];
        // With one device there is no column, and adding another is here.
        if alone {
            entries.push(Some(Entry::Separator));
            entries.extend(self.add_entries(cx));
        }
        entries
    }

    fn rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .devices
            .read(cx)
            .open
            .as_ref()
            .and_then(|open| open.detail.as_ref())
            .map(|detail| self.devices.read(cx).name(&detail.device));
        if let Some(name) = name {
            self.type_into(Typing::Name, name, window, cx);
        }
    }

    fn ask_to_forget(&mut self, cx: &mut Context<Self>) {
        self.forgetting = self.devices.read(cx).open.as_ref().map(|open| open.id);
        self.top = 0.;
        cx.notify();
    }

    // ------------------------------------------------------------ the column

    fn column(&self, list: &[SyncDevice], clock: &Clock, cx: &Context<Self>) -> Div {
        let open = self.devices.read(cx).open.as_ref();
        let chosen = open.map(|open| open.id);
        let read = open.and_then(|open| open.detail.as_ref());
        let ordered = model::in_order(list);
        let group = |device: &SyncDevice| match (device.setup, device.kind) {
            (SyncDeviceSetup::Ignored, _) => "Ignored",
            (_, SyncDeviceKind::Player) => "Players",
            (_, SyncDeviceKind::Folder) => "Folders",
        };
        let mixed = ordered
            .first()
            .is_some_and(|first| ordered.iter().any(|one| group(one) != group(first)));
        let mut column = div().flex().flex_col().gap(px(3.));
        let mut last = None;
        for device in ordered {
            let of = group(device);
            if mixed && last != Some(of) {
                column = column.child(
                    div()
                        .px(px(10.))
                        .when(last.is_some(), |heading| heading.mt(px(12.)))
                        .mb(px(2.))
                        .text_size(px(12.))
                        .font_weight(FontWeight(600.))
                        .text_color(theme::faint())
                        .child(of),
                );
            }
            last = Some(of);
            let here = chosen == Some(device.device_id);
            column = column.child(self.tab(device, here, read.filter(|_| here), clock, cx));
        }
        column.child(
            div()
                .mt(px(8.))
                .pl(px(6.))
                .child(icon_button("add-device", "plus").on_click(cx.listener(
                    |page, event: &ClickEvent, window, cx| {
                        let entries = page.add_entries(cx);
                        crate::menu::popup(
                            "add-device".to_owned(),
                            entries,
                            event.position(),
                            window,
                            cx,
                        );
                    },
                ))),
        )
    }

    /// One device's tab: its drawing, its name and its state. A long name
    /// wraps rather than being cut.
    fn tab(
        &self,
        device: &SyncDevice,
        chosen: bool,
        read: Option<&SyncDeviceDetail>,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let (mark, words) = match read {
            Some(detail) => words::state_read(detail, clock),
            None => words::state(device, clock),
        };
        let id = device.device_id;
        let (name, icon) = {
            let devices = self.devices.read(cx);
            (devices.name(device), devices.icon(device))
        };
        let selector = format!("device-{name}");
        div()
            .id(SharedString::from(format!("device-{id}")))
            .debug_selector(move || selector.clone())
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
            .when(device.setup == SyncDeviceSetup::Ignored, |tab| {
                tab.text_color(theme::dim())
            })
            .on_click(cx.listener(move |page, _, _, cx| page.open(id, cx)))
            .child(drawings::draw(&icon, device.kind, 26.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(13.5))
                            .line_height(px(18.))
                            .font_weight(FontWeight(600.))
                            .child(name),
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

    fn open(&mut self, id: Id, cx: &mut Context<Self>) {
        self.stop_typing(cx);
        self.forgetting = None;
        self.devices
            .update(cx, |devices, cx| devices.choose(id, cx));
    }

    // -------------------------------------------------------------- the page

    /// The device's drawing, its name, its state and its facts, and at the
    /// right what the next sync comes to and the buttons.
    fn header(
        &self,
        open: &Open,
        detail: &SyncDeviceDetail,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> Div {
        let devices = self.devices.read(cx);
        let device = &detail.device;
        let (mark, state) = words::state_read(detail, clock);
        let host = devices.host_name(device);
        let facts = words::facts(detail, host.as_deref());
        let doing = devices.doing();
        let may_change = devices.may_change();
        let main = MainButton::of(detail, doing);
        let eject = model::may_eject(detail, doing);
        // Plainly where it is, beside what it needs.
        let here = match (device.connection.attached, detail.capabilities.removable) {
            (true, true) => "Connected",
            (true, false) => "Always here",
            (false, true) => "Not connected",
            (false, false) => "Not here",
        };
        let here = (state != here).then_some(here);
        let aside: Vec<String> = here
            .map(str::to_owned)
            .into_iter()
            .chain(words::synced(device, clock))
            .collect();
        let name = self.field_for(Typing::Name, 260., cx).map_or_else(
            || {
                div()
                    .debug_selector(|| "device-name".into())
                    .text_size(px(27.))
                    .line_height(px(34.))
                    .font_weight(FontWeight::BOLD)
                    .child(devices.name(device))
            },
            |field| div().py(px(2.)).child(field),
        );
        let primary = Button::new(
            "device-main",
            main.label(),
            match main.does {
                Primary::SetUp | Primary::Sync => Role::Primary,
                Primary::Stop | Primary::Use => Role::Secondary,
            },
        )
        .busy(main.busy)
        .disabled(!main.enabled || !may_change)
        .on_click(cx.listener(|page, _, _, cx| {
            page.devices.update(cx, |devices, cx| devices.press(cx));
        }));
        let eject = eject.map(|may| {
            Button::new("device-eject", "Eject", Role::Secondary)
                .busy(doing == Some(Doing::Ejecting))
                .disabled(!may || !may_change)
                .on_click(cx.listener(|page, _, _, cx| {
                    page.devices.update(cx, |devices, cx| devices.eject(cx));
                }))
        });
        let more = icon_button("device-more", "dots")
            .size(36.)
            .on_click(cx.listener(|page, event: &ClickEvent, window, cx| {
                let entries = page.device_entries(cx);
                crate::menu::popup(
                    "device-more".to_owned(),
                    entries,
                    event.position(),
                    window,
                    cx,
                );
            }));
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(24.))
            .gap_y(px(16.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(250.))
                    .flex()
                    .items_center()
                    .gap(px(16.))
                    .child(drawings::draw(&devices.icon(device), device.kind, 64.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(name)
                            .child(
                                div()
                                    .mt(px(2.))
                                    .flex()
                                    .flex_wrap()
                                    .gap_x(px(10.))
                                    .text_size(px(13.))
                                    .text_color(theme::ink())
                                    .child(said(mark, state))
                                    .when(!aside.is_empty(), |line| {
                                        line.child(
                                            div().text_color(theme::dim()).child(aside.join(" · ")),
                                        )
                                    }),
                            )
                            .children(detail.facts.path.clone().map(|path| {
                                div()
                                    .debug_selector(|| "device-path".into())
                                    .mt(px(1.))
                                    .truncate()
                                    .text_size(px(12.5))
                                    .text_color(theme::dim())
                                    .child(path)
                            }))
                            .when(!facts.is_empty(), |words| {
                                words.child(
                                    div()
                                        .debug_selector(|| "device-facts".into())
                                        .mt(px(1.))
                                        .text_size(px(12.5))
                                        .text_color(theme::dim())
                                        .child(facts),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(26.))
                    .gap_y(px(12.))
                    .child(figures(open, detail))
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(8.))
                            .child(primary)
                            .children(eject)
                            .child(more),
                    ),
            )
    }

    /// What waits on the person or went wrong, each in its box, and what is
    /// only said on a line.
    fn notices(
        &self,
        open: &Open,
        detail: &SyncDeviceDetail,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> Vec<Div> {
        let devices = self.devices.read(cx);
        let may_change = devices.may_change();
        let may_add = devices.may_add();
        let doing = devices.doing();
        let mut boxes = Vec::new();
        if self.forgetting == Some(open.id) {
            boxes.push(
                controls::notice_with(
                    Status::Need,
                    format!("Forget {}?", devices.name(&detail.device)),
                    "What was played on it stays in your history, and the music on it stays on it. Ritornel no longer knows its settings or the files it wrote.",
                    [
                        Button::new("forget-cancel", "Cancel", Role::Secondary).on_click(
                            cx.listener(|page, _, _, cx| {
                                page.forgetting = None;
                                cx.notify();
                            }),
                        ),
                        Button::new("forget-do", "Forget", Role::Destructive)
                            .busy(doing == Some(Doing::Forgetting))
                            .disabled(!may_change || !model::may_let_go(detail, doing))
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.forgetting = None;
                                page.devices.update(cx, |devices, cx| devices.forget(cx));
                            })),
                    ],
                )
                .debug_selector(|| "forget".into()),
            );
        }
        if let Some(problem) = &open.problem {
            boxes.push(problem.notice(
                format!("{} could not be read.", devices.name(&detail.device)),
                cx.listener(|page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.read_detail(cx));
                }),
            ));
        }
        if open.plan_changed || words::plan_had_changed(detail) {
            // Nothing went wrong: it is said, and the new plan is shown.
            boxes.push(
                div()
                    .debug_selector(|| "plan-changed".into())
                    .text_size(px(13.))
                    .text_color(theme::dim())
                    .child(said(
                        Status::Quiet.into(),
                        "What a sync would do had changed, so nothing was written. This is how it stands now.",
                    )),
            );
        }
        let problem = detail.device.connection.problem;
        if let Some(problem) = &problem {
            let (what, then) = words::problem(problem.reason, detail.device.kind);
            let find = (problem.reason == SyncDeviceProblemReason::RootUnbound
                && detail.device.kind == SyncDeviceKind::Folder
                && may_add)
                .then(|| {
                    Button::new("find-folder", "Choose Folder…", Role::Secondary).on_click(
                        cx.listener(|page, _, window, cx| page.choose_folder(None, window, cx)),
                    )
                });
            boxes.push(
                controls::notice(Status::Need, what, then, find)
                    .debug_selector(|| "connection-problem".into()),
            );
        }
        let level = detail.device.attention.level;
        for one in &detail.device.attention.reasons {
            // Said above, as a problem of the connection.
            if one.reason == "root_unbound" && problem.is_some() {
                continue;
            }
            // One that begins when it is set up says it on the button too.
            let status = words::reason_status(&one.reason, level);
            let (what, then) = words::attention(&one.reason, level);
            let then = match one.since_ms {
                Some(since) if one.reason != "connect" => {
                    format!(
                        "{then} Since {}.",
                        crate::settings::words::when(since, clock)
                    )
                }
                _ => then,
            };
            let selector = format!("attention-{}", one.reason);
            let boxed = if one.reason == "does_not_fit" {
                self.cut_notice(detail, doing, cx)
            } else {
                let action = self.way_out(&one.reason, open, cx);
                Some(controls::notice(status, what, then, action))
            };
            boxes.extend(boxed.map(|boxed| boxed.debug_selector(move || selector.clone())));
        }
        // A player that logs nothing says so even where it is ignored, as
        // long as its plays are wanted.
        let wanted = devices
            .settings()
            .is_some_and(|settings| settings.read_plays);
        let logging_off = wanted
            && detail.probe.as_ref().is_some_and(|probe| {
                probe.logging == SyncDeviceLogging::Off
                    || probe.notes.iter().any(|note| note == "logging_off")
            });
        let said_so = detail
            .device
            .attention
            .reasons
            .iter()
            .any(|one| one.reason == "logging_off");
        if logging_off && !said_so && open.view() == View::Plays {
            let (what, then) = words::attention("logging_off", SyncDeviceAttentionLevel::Failed);
            boxes.push(
                controls::notice(Status::Fail, what, then, None)
                    .debug_selector(|| "attention-logging_off".into()),
            );
        }
        boxes
    }

    /// The plan is cut to what fits, and the ways out of that side by side.
    fn cut_notice(
        &self,
        detail: &SyncDeviceDetail,
        doing: Option<Doing>,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let plan = detail.plan.as_ref().filter(|plan| !plan.fits)?;
        let over = detail.room.as_ref().and_then(|room| room.over_bytes);
        let what = match over {
            Some(over) => format!("What’s chosen is {} too much.", words::size(over)),
            None => "What’s chosen doesn’t all fit.".to_owned(),
        };
        let then = format!(
            "Filled in order, {} would be left out, {} of music. Sync what fits, or choose less or a smaller format.",
            words::amount(&plan.cut, SyncDeviceUnit::Albums),
            words::size(plan.cut.bytes),
        );
        let may_change = self.devices.read(cx).may_change();
        Some(controls::notice_with(
            Status::Need,
            what,
            then,
            [
                Button::new("cut-music", "Change Music", Role::Secondary).on_click(cx.listener(
                    |page, _, _, cx| {
                        page.devices
                            .update(cx, |devices, cx| devices.show(View::Music, cx));
                    },
                )),
                Button::new("cut-accept", "Sync what fits", Role::Secondary)
                    .busy(doing == Some(Doing::Starting))
                    .disabled(!may_change || doing.is_some() || !model::may_sync(detail))
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.devices
                            .update(cx, |devices, cx| devices.sync(true, cx));
                    })),
            ],
        ))
    }

    /// The button that does what a reason asks, where one can.
    fn way_out(&self, reason: &str, open: &Open, cx: &Context<Self>) -> Option<Button> {
        // Several reasons may have one at once.
        let id = SharedString::from(format!("way-out-{reason}"));
        let show = |label: &'static str, shown: Shown, cx: &Context<Self>| {
            Button::new(id.clone(), label, Role::Secondary).on_click(cx.listener(
                move |page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.filter(shown, cx));
                },
            ))
        };
        match reason {
            "conflict" => Some(show(
                "Review",
                Shown::Kind(SyncDeviceActionKind::Conflict),
                cx,
            )),
            "sync_failed_in_part" | "sync_failed" | "sync_cut_off" => {
                open.left.filter(|left| left.failed > 0)?;
                Some(show(
                    "Show",
                    Shown::State(SyncDeviceActionState::Failed),
                    cx,
                ))
            }
            "bad_source" => Some(
                Button::new(id.clone(), "Open Music", Role::Secondary).on_click(cx.listener(
                    |page, _, _, cx| {
                        page.devices
                            .update(cx, |devices, cx| devices.show(View::Music, cx));
                    },
                )),
            ),
            "log_too_long" if open.view() != View::Plays => Some(
                Button::new(id.clone(), "Open Plays", Role::Secondary).on_click(cx.listener(
                    |page, _, _, cx| {
                        page.devices
                            .update(cx, |devices, cx| devices.show(View::Plays, cx));
                    },
                )),
            ),
            "root_unbound" if self.devices.read(cx).may_add() => Some(
                Button::new(id.clone(), "Choose Folder…", Role::Secondary).on_click(
                    cx.listener(|page, _, window, cx| page.choose_folder(None, window, cx)),
                ),
            ),
            _ => None,
        }
    }

    /// The page of the device chosen, `width` across.
    fn device(
        &mut self,
        model: &Devices,
        open: &Open,
        clock: &Clock,
        width: f32,
        cx: &Context<Self>,
    ) -> Div {
        let Some(detail) = &open.detail else {
            // Nothing is shown of a device that has not been read.
            return div().children(open.problem.as_ref().map(|problem| {
                problem.notice(
                    "This device could not be read.",
                    cx.listener(|page, _, _, cx| {
                        page.devices
                            .update(cx, |devices, cx| devices.read_detail(cx));
                    }),
                )
            }));
        };
        let view = open.view();
        let mut views = vec![
            (View::Sync, "Sync"),
            (View::Music, "Music"),
            (View::Plays, "Plays"),
        ];
        views.retain(|(view, _)| *view != View::Plays || detail.capabilities.plays);
        let choices: Vec<(&'static str, bool)> = views
            .iter()
            .map(|(one, label)| (*label, *one == view))
            .collect();
        let notices = self.notices(open, detail, clock, cx);
        let shown = match view {
            View::Sync => self.sync_view(model, open, detail, clock, width, cx),
            View::Music => self.music_view(model, open, detail, clock, width, cx),
            View::Plays => self.plays_view(model, open, detail, clock, cx),
        };
        let figures = detail.plan.as_ref().map(|plan| {
            if open.skip_retags {
                &plan.figures_skipping_retags
            } else {
                &plan.figures
            }
        });
        div()
            .child(self.header(open, detail, clock, cx))
            .when(!notices.is_empty(), |page| {
                page.child(
                    div()
                        .mt(px(18.))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .children(notices),
                )
            })
            .children(
                detail
                    .room
                    .as_ref()
                    .map(|room| div().mt(px(22.)).child(room::bar(room, figures))),
            )
            .child(div().mt(px(20.)).flex().child(controls::segmented(
                "device-views",
                &choices,
                cx,
                move |page, at, cx| {
                    if let Some((view, _)) = views.get(at) {
                        page.stop_typing(cx);
                        page.devices
                            .update(cx, |devices, cx| devices.show(*view, cx));
                    }
                },
            )))
            .child(div().mt(px(18.)).child(shown))
    }
}

/// What a folder may be for, as its menu has them.
const PURPOSES: [(SyncDevicePurpose, &str); 4] = [
    (SyncDevicePurpose::CarStereo, "For a Car Stereo…"),
    (SyncDevicePurpose::Phone, "For a Phone…"),
    (SyncDevicePurpose::OtherPlayer, "For Another Player…"),
    (SyncDevicePurpose::PlainCopy, "As a Plain Copy…"),
];

/// A popup's entry that is one of several choices.
fn choice(
    text: impl Into<String>,
    checked: bool,
    run: impl FnOnce(&mut Window, &mut App) + 'static,
) -> Option<Entry> {
    Some(Entry::Action {
        text: text.into(),
        enabled: true,
        checked,
        run: Box::new(run),
    })
}

/// What the next sync comes to: three figures, or a dash for what is not
/// known. They are never zero for want of a plan.
fn figures(open: &Open, detail: &SyncDeviceDetail) -> Div {
    let figures = detail.plan.as_ref().map(|plan| {
        if open.skip_retags {
            plan.figures_skipping_retags
        } else {
            plan.figures
        }
    });
    let about = figures.is_some_and(|figures| !figures.exact && figures.to_copy_bytes > 0);
    let left = figures.map(|figures| room::left_after(detail, figures.free_after_bytes));
    let limited = left.is_some_and(|(_, limited)| limited);
    let dash = || "—".to_owned();
    let how = match (
        detail.device.connection.attached,
        detail.device.connection.speed,
    ) {
        (false, _) if detail.capabilities.removable => "once connected".to_owned(),
        (true, Some(speed)) => format!("over {}", words::speed(speed)),
        _ => "to sync".to_owned(),
    };
    let one = |name: &'static str, value: String, label: String| {
        div()
            .debug_selector(move || format!("figure-{name}"))
            .child(
                div()
                    .text_size(px(19.))
                    .line_height(px(26.))
                    .font_weight(FontWeight(650.))
                    .whitespace_nowrap()
                    .child(value),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .whitespace_nowrap()
                    .text_color(theme::dim())
                    .child(label),
            )
    };
    div()
        .flex()
        .flex_none()
        .gap(px(26.))
        .child(one(
            "copy",
            figures.map_or_else(dash, |figures| words::size(figures.to_copy_bytes)),
            if about { "to copy, about" } else { "to copy" }.to_owned(),
        ))
        .child(one(
            "free",
            left.map_or_else(dash, |(left, _)| words::size(left)),
            if limited {
                "left of its limit"
            } else {
                "free after"
            }
            .to_owned(),
        ))
        .child(one(
            "time",
            figures.map_or_else(dash, |figures| words::span(figures.estimated_ms)),
            how,
        ))
}

impl Render for DevicesPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let devices = self.devices.clone();
        let chosen = devices.read(cx).open.as_ref().map(|open| open.id);
        if self.drawn != chosen {
            self.drawn = chosen;
            self.top = 0.;
            self.elastic.reset();
            // What was being typed or asked was of the last one.
            if self.typing.is_some_and(|(id, _)| Some(id) != chosen) {
                self.stop_typing(cx);
            }
            if self.forgetting != chosen {
                self.forgetting = None;
            }
        }
        if std::mem::take(&mut self.refocus) && self.holds_keys(window, cx) {
            window.focus(&self.home, cx);
        }
        let (window_width, viewport) = viewport_of(window);
        let width = window_width - crate::upnext::rail(cx);
        let gutter = crate::wall::gutter(width);
        let max = (self.height.get() - viewport).max(0.);
        self.top = self.top.clamp(0., max);
        if self.elastic.step(Instant::now()) {
            window.request_animation_frame();
        }
        let top = self.top + self.elastic.shown();
        let clock = crate::away::clock();
        self.thumbs.frame();

        let model = devices.read(cx);
        let net = model.net().cloned();
        let list = model.list.as_deref().unwrap_or_default();
        // With one device there is nothing to switch between.
        let column = (list.len() > 1).then(|| self.column(list, &clock, cx));
        let aside = if column.is_some() {
            COLUMN + COLUMN_GAP
        } else {
            0.
        };
        let content = (width - 2. * gutter - aside).max(0.);
        let problem = model.list_problem.as_ref().map(|problem| {
            problem.notice(
                "Your devices could not be read.",
                cx.listener(|page, _, _, cx| {
                    page.devices.update(cx, |devices, cx| devices.read_list(cx));
                }),
            )
        });
        let body = match (&model.open, self.blank(model, cx)) {
            (_, Some(blank)) => div().child(blank.render(viewport)),
            (Some(open), None) => self.device(model, open, &clock, content, cx),
            (None, None) => div(),
        };
        self.want_thumbs(net.as_ref(), cx);

        let height = Rc::clone(&self.height);
        let head = Rc::new(Cell::new(0f32));
        let start = Rc::clone(&head);
        let page = div()
            .absolute()
            .left(px(gutter + aside))
            .top(px(-top))
            .w(px(content))
            .flex()
            .flex_col()
            .child(
                canvas(
                    move |bounds, _, _| start.set(f32::from(bounds.origin.y)),
                    |_, (), _, _| {},
                )
                .h(px(0.))
                .w_full(),
            )
            .child(div().h(px(TOP)).flex_none())
            .children(problem.map(|problem| div().mb(px(16.)).child(problem)))
            .child(body)
            .child(div().h(px(48.)).flex_none())
            .child(
                canvas(
                    move |bounds, _, _| height.set(f32::from(bounds.origin.y) - head.get()),
                    |_, (), _, _| {},
                )
                .h(px(0.))
                .w_full(),
            );
        div()
            .id("devices")
            .relative()
            .size_full()
            .overflow_hidden()
            .on_scroll(cx.listener(Self::on_scroll))
            .child(page)
            .children(column.map(|column| {
                div()
                    .id("device-column")
                    .debug_selector(|| "device-column".into())
                    .absolute()
                    .left(px(gutter - 10.))
                    .top_0()
                    .w(px(COLUMN + 10.))
                    .h_full()
                    .overflow_y_scroll()
                    .pt(px(TOP - 6.))
                    .pb(px(24.))
                    .child(column)
            }))
    }
}

impl DevicesPage {
    /// What the page says with no device to show.
    fn blank(&self, model: &Devices, cx: &Context<Self>) -> Option<Blank> {
        if !model.offered() {
            return Some(Blank::new(
                "No devices here.",
                "This server doesn’t sync music to players or folders.",
            ));
        }
        let Some(list) = &model.list else {
            if model.net().is_some() {
                // Being read, or said above that it could not be.
                return None;
            }
            let link = model.link().read(cx);
            if let Some(step) = link.preparing {
                let (title, text) = crate::link::preparing_words(step);
                return Some(Blank::new(title, text));
            }
            return match &link.state {
                crate::link::State::Away { why, .. } => {
                    let (title, text, _) = why.words();
                    Some(Blank::new(title, text))
                }
                _ => None,
            };
        };
        if !list.is_empty() {
            return None;
        }
        let mut blank = Blank::new(
            "No devices yet.",
            if model.may_add() {
                "Plug in a player and it appears here. Or add a folder: a drive, a card, or a folder another app syncs to your phone."
            } else {
                "Plug a player into the hub and it appears here."
            },
        );
        if model.may_add() {
            let page = cx.entity().downgrade();
            blank.button = Some((
                "Add Folder…".into(),
                Box::new(move |event: &ClickEvent, window, cx| {
                    let _ = page.update(cx, |page, cx| {
                        let entries = page.add_entries(cx);
                        crate::menu::popup(
                            "add-device".to_owned(),
                            entries,
                            event.position(),
                            window,
                            cx,
                        );
                    });
                }),
            ));
        }
        Some(blank)
    }
}

/// A small label before a control.
fn label(text: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .text_size(px(13.))
        .text_color(theme::dim())
        .child(text.into())
}

/// A heading within a view.
fn heading(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(16.))
        .line_height(px(22.))
        .font_weight(FontWeight(650.))
        .child(text.into())
}

/// A quiet line with a button for more of the same list.
fn more(id: &'static str, left: u64, one: &str) -> Button {
    Button::new(
        id,
        format!(
            "Show {} more",
            crate::words::plural(left.min(model::PAGE), one)
        ),
        Role::Quiet,
    )
    .compact()
}

/// A chevron that points at what it opens.
fn chevron(open: bool) -> gpui::Svg {
    icon(if open { "down" } else { "right" }, 12., theme::dim())
}
