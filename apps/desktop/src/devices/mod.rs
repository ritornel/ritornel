//! The Devices page ("Devices" in docs/internals/desktop.md): the players
//! and folders music is synced to, in a column at the left, and the page of
//! the one chosen. A device has one page, the same before it is set up and
//! after. Its header stays put: what it is and how it stands, its buttons,
//! its room (`room.rs`) and four tiles (`tiles.rs`) that say how each part
//! stands and are its tabs. Only the part chosen scrolls under them: what a
//! sync would do (`changes.rs`), what goes on it (`rules.rs`), what was
//! played on it (`history.rs`) and what is on it (`on_device.rs`), every one
//! in the same rows (`rows.rs`). What is known of the devices is the window's
//! (`model.rs`), whatever page is open.

mod changes;
pub(crate) mod drawings;
mod drives;
mod history;
mod model;
mod on_device;
mod room;
mod rows;
mod rules;
#[cfg(test)]
mod tests;
mod thumbs;
mod tiles;
mod words;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Bounds, ClickEvent, Context, Div, Entity, FocusHandle,
    FontWeight, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Pixels, Render,
    Role as A11yRole, ScrollEvent, SharedString, Stateful, StatefulInteractiveElement, Styled,
    Subscription, Task, Window, canvas, div, px,
};
use ritornel_contract::{
    Device, DeviceActivity, DeviceAttentionCode, DeviceDetail, DeviceKind, DeviceOnConnect,
    DeviceProblemReason, DevicePurpose, DeviceRole, DeviceSetup, DeviceUnit, Id, SyncActionKind,
    SyncActionState,
};
use ritornel_ui::{
    AnchorPlacement, InteractiveExt as _, OutsideDismiss, OverlayAnchor, OverlayHost,
    capture_bounds, popover, step_focus,
};

use crate::controls::Select;
use crate::menu;

use drives::Drives;
pub(crate) use model::Devices;
use model::{Doing, MainButton, Open, Primary, Shown, View};

use crate::blank::Blank;
use crate::button::{Button, IconSize, Role, icon_button};
use crate::icons::icon;
use crate::input::{Field, FieldEvent};
use crate::layout::Step;
use crate::link::LinkEvent;
use crate::marks::{Mark, SAID, said};
use crate::menu::{Entry, item};
use crate::settings::words::Clock;
use crate::theme::{self, Status};
use crate::wall::viewport_of;

/// Transient overlay ID for Devices header cards (State, About, Icon).
const DEVICE_CARD_ID: &str = "device-card";

/// How wide the column of devices is, and the gap to the page.
const COLUMN: f32 = 206.;
const COLUMN_GAP: f32 = 30.;
/// How far down the page's content starts, and the column beside it.
const TOP: f32 = 24.;
/// How wide the card of what a device's state asks for is, and that of what
/// is known of it.
const STATE_CARD: f32 = 380.;
const ABOUT_CARD: f32 = 340.;
/// How big a drawing's square is in the card of drawings, the gap between
/// two, and how many stand in a row: the card is as wide as that takes.
const ICON_CELL: f32 = 40.;
const ICON_GAP: f32 = 4.;
const ICON_ROW: f32 = 7.;
const ICON_CARD: f32 = ICON_ROW * ICON_CELL + (ICON_ROW - 1.) * ICON_GAP + 2. * CARD_PAD;
/// How far a card's content is from its sides.
const CARD_PAD: f32 = 16.;

/// A card open over the page, from the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Card {
    /// What the device's state asks for, from its pill.
    State,
    /// What is known of the device, from the mark beside when it last synced.
    About,
    /// The drawings it can be given, from its dots.
    Icon,
}

/// What a field on the page is being typed into for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Typing {
    Name,
    Reserve,
    Limit,
    /// What to add to the music, and as what.
    Find(DeviceRole),
}

/// Shared window-bounds cell updated on every paint.
type BoundsCell = Rc<Cell<Option<Bounds<Pixels>>>>;

pub(crate) struct DevicesPage {
    devices: Entity<Devices>,
    /// The CD drives, whose pages open in a device's place.
    drives: Entity<Drives>,
    /// The window's own focus, given back when a field is done with.
    home: FocusHandle,
    field: Entity<Field>,
    typing: Option<(Id, Typing)>,
    /// The field has been put away, and the window takes the keys back.
    refocus: bool,
    found: rules::Found,
    /// The device that is about to be forgotten, once that is agreed to.
    forgetting: Option<Id>,
    /// The card open over the page, and the device it is of.
    card: Option<(Id, Card)>,
    /// Focus scope owned by whichever header card is open.
    card_focus: FocusHandle,
    /// Last measured window bounds of the header's name/pill row (for State and Icon cards).
    title_row_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Last measured window bounds of the header's last-sync/about row (for About card).
    about_row_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The drawing the pointer is on in the card of drawings, which the card
    /// names.
    pointed: Option<&'static str>,
    /// The drawing the keys are on there, once a key has moved among them.
    marked: Option<&'static str>,
    thumbs: thumbs::Thumbs,
    /// The device and the part of it drawn last: another starts at its top.
    drawn: Option<(Id, View)>,
    /// How far the part shown is scrolled under the header.
    pub top: f32,
    elastic: crate::elastic::Elastic,
    /// How tall the part shown is, and how much of it there is room for.
    height: Rc<Cell<f32>>,
    room: Rc<Cell<f32>>,
    /// Last measured window bounds of the scrollable body viewport.
    body_bounds: BoundsCell,
    /// Persistent per-select bounds cells updated on every paint so menus open
    /// with freshly painted post-scroll window bounds.
    select_bounds: Rc<RefCell<HashMap<&'static str, BoundsCell>>>,
    /// Last focus handle revealed by `autoscroll_on_focus`.
    revealed: Rc<RefCell<Option<FocusHandle>>>,
    /// What time it is, which a test moves.
    clock: Rc<dyn Fn() -> Clock>,
    /// Until when a device is said to be safe to unplug, and what draws the
    /// page again then.
    safe: Option<(i64, Task<()>)>,
    _devices: Subscription,
    _drives: Subscription,
    _field: Subscription,
    _link: Subscription,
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
        let link = devices.read(cx).link().clone();
        let session = cx.subscribe(
            &link,
            |page: &mut Self, _, event: &LinkEvent, cx| match event {
                LinkEvent::Connected(_) => {
                    page.thumbs.reset_session();
                    cx.notify();
                }
                LinkEvent::Restated(_) => {
                    page.thumbs.reset_retries();
                    cx.notify();
                }
                _ => {}
            },
        );
        let notices = devices.read(cx).notices().clone();
        let drives = cx.new(|cx| Drives::new(&link, notices, cx));
        let turned = cx.observe(&drives, |_, _, cx| cx.notify());
        drives.update(cx, |drives, cx| drives.watch(true, cx));
        devices.update(cx, |devices, cx| devices.watch(true, cx));
        cx.on_release(|page, cx| page.thumbs.drain(cx)).detach();
        Self {
            devices,
            drives,
            home,
            field,
            typing: None,
            refocus: false,
            found: rules::Found::default(),
            forgetting: None,
            card: None,
            card_focus: cx.focus_handle(),
            title_row_bounds: Rc::default(),
            about_row_bounds: Rc::default(),
            pointed: None,
            marked: None,
            thumbs: thumbs::Thumbs::default(),
            drawn: None,
            top: 0.,
            elastic: crate::elastic::Elastic::default(),
            height: Rc::new(Cell::new(0.)),
            room: Rc::new(Cell::new(0.)),
            body_bounds: Rc::default(),
            select_bounds: Rc::default(),
            revealed: Rc::default(),
            clock: Rc::new(crate::away::clock),
            safe: None,
            _devices: heard,
            _drives: turned,
            _field: typed,
            _link: session,
        }
    }

    /// Rebinds the window-level focus handle when this page moves into a
    /// reopened main window.
    pub(crate) fn set_home(&mut self, home: FocusHandle) {
        self.home = home;
        *self.revealed.borrow_mut() = None;
    }

    /// The page shown again, or put behind another.
    pub(crate) fn seen(&mut self, seen: bool, cx: &mut Context<Self>) {
        if !seen {
            self.stop_typing(cx);
            self.close_card();
            self.forgetting = None;
            self.elastic.reset();
        }
        self.devices
            .update(cx, |devices, cx| devices.watch(seen, cx));
        self.drives.update(cx, |drives, cx| drives.watch(seen, cx));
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

    /// The page with `clock` for its time.
    #[cfg(test)]
    pub(crate) fn with_clock(&mut self, clock: impl Fn() -> Clock + 'static) {
        self.clock = Rc::new(clock);
    }

    /// How far the part shown can be scrolled.
    fn most(&self) -> f32 {
        (self.height.get() - self.room.get()).max(0.)
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let max = self.most();
        self.elastic
            .scroll(&mut self.top, crate::elastic::wheel(event), max);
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
        let Some(id) = self.devices.read(cx).open_id() else {
            return;
        };
        self.typing = Some((id, typing));
        self.found = rules::Found::default();
        let text = text.into();
        self.field.update(cx, |field, cx| {
            field.aria_label = match typing {
                Typing::Name => "Device name",
                Typing::Reserve => "Reserved space",
                Typing::Limit => "Space limit",
                Typing::Find(_) => "Find artist, album, or track",
            }
            .into();
            field.fill(text, cx);
            field.focus_all(window, cx);
        });
        cx.notify();
    }

    fn stop_typing(&mut self, cx: &mut Context<Self>) {
        if self.typing.take().is_some() {
            self.field.update(cx, |field, cx| field.clear_quiet(cx));
            self.refocus = true;
            self.found = rules::Found::default();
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
                let Some(bytes) = rules::parse_size(&text) else {
                    return;
                };
                self.devices.update(cx, |devices, cx| {
                    devices.set_room_bound(id, typing == Typing::Reserve, Some(bytes), cx);
                });
            }
            Typing::Find(_) => return self.add_first_found(cx),
        }
        self.stop_typing(cx);
    }

    /// Whether `id` is the device chosen.
    fn is_open(&self, id: Id, cx: &App) -> bool {
        self.devices.read(cx).open_id() == Some(id)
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
                .on_mouse_down_out(cx.listener(move |page, _, window, cx| {
                    if !ritornel_ui::modal_allows(&None, window, cx) {
                        return;
                    }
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
        purpose: Option<DevicePurpose>,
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
                Ok(Some(path)) => devices.add_folder(path, purpose, cx),
                Ok(None) => {}
                Err(error) => devices.chooser_failed(&error, cx),
            });
        })
        .detach();
    }

    /// The folder purposes offered when adding a folder directly.
    fn folder_purpose_entries(&self, cx: &Context<Self>) -> Vec<Option<Entry>> {
        let page = cx.entity().downgrade();
        PURPOSES
            .iter()
            .map(|(purpose, text)| {
                let (page, purpose) = (page.clone(), *purpose);
                item(text, move |window, cx| {
                    let _ = page.update(cx, |page, cx| {
                        page.choose_folder(Some(purpose), window, cx);
                    });
                })
            })
            .collect()
    }

    /// The menu of what can be added. A player is found when it is plugged
    /// in, so it has nothing to choose.
    fn add_entries(&self, cx: &Context<Self>) -> Vec<Option<Entry>> {
        let mut entries = Vec::new();
        if self.devices.read(cx).may_add() {
            entries.push(Some(Entry::Sub {
                text: "Add Folder".to_owned(),
                items: self.folder_purpose_entries(cx),
            }));
            entries.push(Some(Entry::Separator));
        }
        entries.push(menu_note("Players are found when they’re plugged in"));
        entries
    }

    /// What the device chosen can have done to it, behind its dots.
    fn device_entries(&self, cx: &Context<Self>) -> Vec<Option<Entry>> {
        let devices = self.devices.read(cx);
        let Some(detail) = devices.detail() else {
            return self.add_entries(cx);
        };
        let id = detail.device.device_id;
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
        let ignored = detail.device.setup == DeviceSetup::Ignored;
        let settings = devices.settings();
        // What a player does as it is plugged in. A folder that is always
        // here has no such moment.
        let connected = settings.and_then(|s| s.on_connect).map(|now| Entry::Sub {
            text: "When Connected".to_owned(),
            items: setting_entries(
                &self.devices,
                &[
                    DeviceOnConnect::Nothing,
                    DeviceOnConnect::Ask,
                    DeviceOnConnect::Sync,
                ],
                Some(now),
                change,
                |one| words::on_connect(one).to_owned(),
                move |d, v, cx| {
                    d.set_on(
                        id.into(),
                        cx,
                        |s| s.on_connect = Some(v),
                        |p| p.on_connect = Some(v),
                    );
                },
            ),
        });
        // The clock a player writes its play log in: rarely changed, tucked
        // into the device menu so History stays focused on plays.
        let log_clock = settings.and_then(|s| s.log_clock).map(|now| Entry::Sub {
            text: "Play Log Clock".to_owned(),
            items: setting_entries(
                &self.devices,
                &history::LOG_CLOCKS,
                Some(now),
                change,
                |one| words::log_clock(one).to_owned(),
                move |d, v, cx| {
                    d.set_on(
                        id.into(),
                        cx,
                        |s| s.log_clock = Some(v),
                        |p| p.log_clock = Some(v),
                    );
                },
            ),
        });
        let mut entries = vec![
            act("Rename", change, |page, window, cx| page.rename(window, cx)),
            // There are too many drawings for a menu, and they are told by
            // how they look: they open as a card.
            act("Icon…", change, |page, window, cx| {
                page.toggle_card(Card::Icon, window, cx)
            }),
            connected,
            log_clock,
            Some(Entry::Separator),
            act(
                if ignored { "Stop Ignoring" } else { "Ignore" },
                change && idle,
                |page, _, cx| {
                    page.devices.update(cx, |devices, cx| {
                        let ignored = devices
                            .detail()
                            .is_some_and(|detail| detail.device.setup == DeviceSetup::Ignored);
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
        let devices = self.devices.read(cx);
        let name = devices.detail().map(|detail| devices.name(&detail.device));
        if let Some(name) = name {
            self.type_into(Typing::Name, name, window, cx);
        }
    }

    fn ask_to_forget(&mut self, cx: &mut Context<Self>) {
        self.forgetting = self.devices.read(cx).open_id();
        self.close_card();
        cx.notify();
    }

    // ------------------------------------------------------------ the column

    fn column(
        &self,
        list: &[Device],
        drive: Option<&str>,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> Div {
        let chosen = self.devices.read(cx).open_id().filter(|_| drive.is_none());
        let drives = &self.drives.read(cx).list;
        let ordered = model::in_order(list);
        let group = |device: &Device| match (device.setup, device.kind) {
            (DeviceSetup::Ignored, _) => "Ignored",
            (_, DeviceKind::Portable) => "Players",
            (_, DeviceKind::Folder) => "Folders",
        };
        let mixed = ordered
            .first()
            .is_some_and(|first| ordered.iter().any(|one| group(one) != group(first)));
        let ids: Rc<[Id]> = ordered.iter().map(|d| d.device_id.into()).collect();
        let drive_ids: Rc<[String]> = drives.iter().map(|one| one.drive.clone()).collect();
        let mut column =
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .children(drives.iter().enumerate().map(|(at, one)| {
                    let here = drive == Some(one.drive.as_str());
                    self.drive_tab(one, here, at, Rc::clone(&drive_ids), cx)
                }));
        let mut last = None;
        for (at, device) in ordered.into_iter().enumerate() {
            let of = group(device);
            if mixed && last != Some(of) {
                column = column.child(
                    div()
                        .px(px(10.))
                        .when(last.is_some() || !drives.is_empty(), |heading| {
                            heading.mt(px(12.))
                        })
                        .mb(px(2.))
                        .text_size(px(12.))
                        .font_weight(FontWeight(600.))
                        .text_color(theme::faint())
                        .child(of),
                );
            }
            last = Some(of);
            let here = chosen == Some(device.device_id.into());
            column = column.child(self.tab(device, here, at, Rc::clone(&ids), clock, cx));
        }
        let may_add = self.devices.read(cx).may_add();
        column.when(may_add, |column| {
            column.child(div().mt(px(8.)).pl(px(6.)).child(
                icon_button("add-device", "plus", "Add device").on_click(self.popup_click(
                    "add-device",
                    |page, cx| page.add_entries(cx),
                    cx,
                )),
            ))
        })
    }

    /// One device's tab: its drawing, its name and its state. A long name
    /// wraps rather than being cut. One that is away is drawn quietly.
    fn tab(
        &self,
        device: &Device,
        chosen: bool,
        at: usize,
        ids: Rc<[Id]>,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let state = words::state(device, clock);
        let id = device.device_id;
        let (name, icon, percent) = {
            let devices = self.devices.read(cx);
            (
                devices.name(device),
                devices.icon(device),
                devices.percent(id.into()),
            )
        };
        let words = if device.activity == DeviceActivity::Syncing {
            words::syncing(percent)
        } else {
            state.column().to_owned()
        };
        let gone = away(device, &state);
        let quiet = gone || device.setup == DeviceSetup::Ignored;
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
            .when(quiet, |tab| tab.text_color(theme::dim()))
            .keyboard_focus(theme::focus_ring())
            .role(A11yRole::ListBoxOption)
            .aria_label(name.clone())
            .aria_selected(chosen)
            .on_key_down(cx.listener(move |page, event: &KeyDownEvent, window, cx| {
                if let Some(next) = step_focus(&event.keystroke, at, ids.len(), false, window, cx)
                    && let Some(&target) = ids.get(next)
                {
                    page.open(target, cx);
                    cx.stop_propagation();
                }
            }))
            .on_click(cx.listener(move |page, _, _, cx| page.open(id.into(), cx)))
            .child(
                div()
                    .flex_none()
                    .when(gone, |drawing| drawing.opacity(AWAY))
                    .child(drawings::draw(&icon, device.kind, 26.)),
            )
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
                            .debug_selector(|| "device-tab-state".into())
                            .mt(px(1.))
                            .text_size(px(12.))
                            .line_height(px(16.))
                            .text_color(theme::dim())
                            .child(stated(&state, words)),
                    ),
            )
    }

    /// Puts away whatever is open over the page that is left for another.
    fn put_away(&mut self, cx: &mut Context<Self>) {
        self.stop_typing(cx);
        self.forgetting = None;
        self.close_card();
        self.top = 0.;
        self.elastic.reset();
    }

    fn open(&mut self, id: Id, cx: &mut Context<Self>) {
        self.put_away(cx);
        self.drives.update(cx, |drives, cx| {
            drives.open = None;
            cx.notify();
        });
        self.devices
            .update(cx, |devices, cx| devices.choose(id, cx));
    }

    // -------------------------------------------------------------- the page

    /// The header, which stays put: the device's drawing, its name, its
    /// state and when it last synced, with its buttons at the right; then
    /// its room, and the tiles.
    fn header(
        &mut self,
        open: &Open,
        detail: &DeviceDetail,
        tiles: Vec<tiles::Tile>,
        clock: &Clock,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let devices = self.devices.read(cx);
        let device = &detail.device;
        let state = words::state_read(detail, open.skips_retags(), clock);
        let doing = devices.doing();
        let may_change = devices.may_change();
        let main = MainButton::of(detail, doing, open.skips_retags());
        let eject = model::may_eject(detail, doing);
        let last = words::last_run(detail, clock);
        let gone = away(device, &state);
        let quiet = gone || device.setup == DeviceSetup::Ignored;
        let name = self.field_for(Typing::Name, 260., cx).map_or_else(
            || {
                div()
                    .debug_selector(|| "device-name".into())
                    .text_size(px(27.))
                    .line_height(px(34.))
                    .font_weight(FontWeight::BOLD)
                    .when(quiet, |name| name.text_color(theme::dim()))
                    .child(devices.name(device))
            },
            |field| div().py(px(2.)).child(field),
        );
        let primary = Button::new(
            "device-main",
            main.label(),
            match main.does {
                Primary::SetUp | Primary::StartFresh | Primary::Sync => Role::Primary,
                Primary::Stop | Primary::Use => Role::Secondary,
            },
        )
        .busy(main.busy)
        .disabled(!main.enabled || !may_change)
        .on_click(cx.listener(|page, _, _, cx| {
            page.top = 0.;
            page.devices.update(cx, Devices::press);
        }));
        let eject = eject.map(|may| {
            Button::new("device-eject", "Eject", Role::Secondary)
                .busy(doing == Some(Doing::Ejecting))
                .disabled(!may || !may_change)
                .on_click(cx.listener(|page, _, _, cx| page.devices.update(cx, Devices::eject)))
        });
        let more = icon_button("device-more", "dots", "Device actions")
            .size(IconSize::Lg)
            .icon_size(18.)
            .on_click(self.popup_click("device-more", |page, cx| page.device_entries(cx), cx));
        let asked = self.asked(open, detail, clock, cx);
        let card = match self
            .card
            .filter(|(id, _)| *id == open.id)
            .map(|(_, card)| card)
        {
            Some(Card::State) if asked.is_empty() => {
                // Once nothing remains in the state card, dismiss it so Escape
                // and later state updates do not see a ghost open card.
                self.close_card();
                None
            }
            other => other,
        };
        let aside = words::away(device, &state, clock);
        let about = icon_button("device-about", "info", "Device details")
            .size(IconSize::Xs)
            .expanded(card == Some(Card::About))
            .lit(card == Some(Card::About))
            .on_click(cx.listener(|page, _, window, cx| page.toggle_card(Card::About, window, cx)));
        // A run takes the bar of room's place, and what was last seen of a
        // device that is away is drawn quietly.
        let room = match (open.running(), &detail.room) {
            (Some(run), _) => Some(room::progress(run)),
            (None, Some(room)) => {
                let figures = detail.plan.as_ref().map(|plan| open.figures(plan));
                let stale = !device.connection.attached;
                Some(room::bar(detail, room, figures).when(stale, |bar| bar.opacity(STALE)))
            }
            (None, None) => None,
        };
        let forget = (self.forgetting == Some(open.id)).then(|| {
            crate::controls::notice_with(
                Status::Need,
                format!("Forget {}?", devices.name(device)),
                "Its music stays on it, and its plays and past sync history stay in Ritornel. Its rules and settings are removed, and Ritornel stops tracking the files on it.",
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
            .debug_selector(|| "forget".into())
        });
        let problem = open.problem.as_ref().map(|problem| {
            self.problem_notice(
                problem,
                format!("{} could not be read.", devices.name(device)),
                Devices::read_detail,
                cx,
            )
        });
        let pill = self.pill(&state, !asked.is_empty(), card == Some(Card::State), cx);
        div()
            .child(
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
                            .gap(px(16.))
                            .child(
                                div()
                                    .flex_none()
                                    .when(gone, |drawing| drawing.opacity(AWAY))
                                    .child(drawings::draw(&devices.icon(device), device.kind, 64.)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        // The state's card opens under the
                                        // name, wherever its pill is.
                                        div()
                                            .relative()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_x(px(12.))
                                            .gap_y(px(3.))
                                            .child(capture_bounds(Rc::clone(
                                                &self.title_row_bounds,
                                            )))
                                            .child(name)
                                            .child(pill)
                                            .children(aside.map(|aside| {
                                                div()
                                                    .debug_selector(|| "device-away".into())
                                                    .whitespace_nowrap()
                                                    .text_size(px(13.))
                                                    .text_color(theme::dim())
                                                    .child(aside)
                                            }))
                                            .children(
                                                (card == Some(Card::State) && !asked.is_empty())
                                                    .then(|| {
                                                        self.card(
                                                            "state-card",
                                                            STATE_CARD,
                                                            self.title_row_bounds.get(),
                                                            div()
                                                                .flex()
                                                                .flex_col()
                                                                .gap(px(14.))
                                                                .children(asked),
                                                            window,
                                                            cx,
                                                        )
                                                    })
                                                    .flatten(),
                                            )
                                            .children(
                                                (card == Some(Card::Icon))
                                                    .then(|| {
                                                        self.card(
                                                            "icon-card",
                                                            ICON_CARD,
                                                            self.title_row_bounds.get(),
                                                            self.icons(detail, cx),
                                                            window,
                                                            cx,
                                                        )
                                                    })
                                                    .flatten(),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .relative()
                                            .mt(px(3.))
                                            .flex()
                                            .items_center()
                                            .gap(px(3.))
                                            .child(capture_bounds(Rc::clone(
                                                &self.about_row_bounds,
                                            )))
                                            .child(
                                                div()
                                                    .debug_selector(|| "last-sync".into())
                                                    .truncate()
                                                    .text_size(px(12.5))
                                                    .line_height(px(20.))
                                                    .text_color(theme::dim())
                                                    .child(
                                                        match words::after_sync(
                                                            detail,
                                                            devices.wrote(device),
                                                        ) {
                                                            Some(then) => {
                                                                format!("{last} · {then}")
                                                            }
                                                            None => last,
                                                        },
                                                    ),
                                            )
                                            .child(about)
                                            .children(
                                                (card == Some(Card::About))
                                                    .then(|| {
                                                        let host = devices.host_name(device);
                                                        self.card(
                                                            "about-card",
                                                            ABOUT_CARD,
                                                            self.about_row_bounds.get(),
                                                            facts(&words::about(
                                                                detail,
                                                                host.as_deref(),
                                                            )),
                                                            window,
                                                            cx,
                                                        )
                                                    })
                                                    .flatten(),
                                            ),
                                    ),
                            ),
                    )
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
            .children(forget.map(|forget| div().mt(px(14.)).child(forget)))
            .children(problem.map(|problem| div().mt(px(14.)).child(problem)))
            .children(room.map(|room| div().mt(px(18.)).child(room)))
            .child(div().mt(px(16.)).child(self.tiles(tiles, open.view(), cx)))
    }

    /// A device's state as a pill beside its name: a tint of its colour,
    /// its mark and a word or two. Where it asks for something or has more
    /// to say, it ends in a chevron and opens the card that says it.
    fn pill(
        &self,
        state: &words::State,
        opens: bool,
        open: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let status = state.mark.status;
        let (ground, words) = status.pill();
        div()
            .id("device-state")
            .debug_selector(|| "device-state".into())
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .h(px(22.))
            .pl(px(8.))
            .pr(px(if opens { 6. } else { 10. }))
            .rounded_full()
            .whitespace_nowrap()
            .text_size(px(12.5))
            .font_weight(FontWeight(600.))
            .bg(ground)
            .text_color(words)
            .child(state_mark(state, words))
            .child(state.words.clone())
            .when(opens, |pill| {
                pill.keyboard_disclosure(state.words.clone(), open, theme::focus_ring())
                    .child(icon("chevron", 12., words))
                    .active(theme::pressed)
                    .on_click(
                        cx.listener(|page, _, window, cx| {
                            page.toggle_card(Card::State, window, cx)
                        }),
                    )
            })
    }

    /// Puts away whichever header card is open and resets its transient pointer
    /// and keyboard state.
    fn close_card(&mut self) {
        self.card = None;
        self.pointed = None;
        self.marked = None;
    }

    fn close_card_in(&mut self, restore_focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.close_card();
        OverlayHost::close(DEVICE_CARD_ID, restore_focus, window, cx);
        cx.notify();
    }

    fn register_card_overlay(&self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        OverlayHost::open(
            DEVICE_CARD_ID,
            Some(self.card_focus.clone()),
            move |cx| {
                let _ = this.update(cx, |page, cx| {
                    page.close_card();
                    cx.notify();
                });
            },
            window,
            cx,
        );
    }

    /// Toggles `card` state on the active device; callers with a [`Window`]
    /// follow up through `toggle_card` so `OverlayHost` syncs synchronously.
    fn toggle_card_state(&mut self, card: Card, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.devices.read(cx).open_id() else {
            return false;
        };
        let next = (self.card != Some((id, card))).then_some((id, card));
        self.close_card();
        self.card = next;
        cx.notify();
        self.card.is_some()
    }

    /// Opens a card of the header, or puts it away.
    fn toggle_card(&mut self, card: Card, window: &mut Window, cx: &mut Context<Self>) {
        if self.toggle_card_state(card, cx) {
            self.register_card_overlay(window, cx);
        } else {
            OverlayHost::close(DEVICE_CARD_ID, true, window, cx);
        }
    }

    /// The drawing the device chosen has, while the card of drawings is
    /// open on it.
    fn drawing(&self, cx: &App) -> Option<&'static str> {
        let (id, Card::Icon) = self.card? else {
            return None;
        };
        let devices = self.devices.read(cx);
        let open = devices.open.as_ref().filter(|open| open.id == id)?;
        let device = &open.detail.as_ref()?.device;
        Some(drawings::key(&devices.icon(device), device.kind))
    }

    /// Page-level Esc for the inline Forget confirmation banner.
    pub(crate) fn key(&mut self, keystroke: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        let mods = keystroke.modifiers;
        if mods.platform || mods.control || mods.alt || mods.function || mods.shift {
            return false;
        }
        if keystroke.key == "escape" && self.forgetting.is_some() {
            self.forgetting = None;
            cx.notify();
            return true;
        }
        false
    }

    /// Overlay-owned keys for an open header card: Esc closes any open card and
    /// restores focus to its opener; while the icon card is open, arrows move
    /// among the drawings and Return or Space chooses the marked one without
    /// letting KeyUp reopen the opener.
    fn card_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mods = keystroke.modifiers;
        if mods.platform || mods.control || mods.alt || mods.function || mods.shift {
            return false;
        }
        if keystroke.key == "escape" && self.card.is_some() {
            self.close_card_in(true, window, cx);
            return true;
        }
        let Some(now) = self.drawing(cx) else {
            return false;
        };
        let step = match keystroke.key.as_str() {
            "left" => Step::Left,
            "right" => Step::Right,
            "up" => Step::Up,
            "down" => Step::Down,
            "enter" | "space" => {
                // Until the keys have moved, the one it has: nothing to send.
                match self.marked.filter(|marked| *marked != now) {
                    Some(marked) => self.choose_drawing(marked, true, window, cx),
                    None => self.close_card_in(true, window, cx),
                }
                return true;
            }
            _ => return false,
        };
        let from = self.marked.unwrap_or(now);
        self.marked = Some(drawings::beside(from, step, ICON_ROW as usize));
        cx.notify();
        true
    }

    /// Gives the device the card of drawings is open on that drawing, and
    /// puts the card away.
    fn choose_drawing(
        &mut self,
        key: &'static str,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chosen = self.drawing(cx).is_some();
        self.close_card_in(restore_focus, window, cx);
        if chosen {
            self.devices
                .update(cx, |devices, cx| devices.set_icon(Some(key), cx));
        }
    }

    /// The drawings a device can be given, each a square under what it is a
    /// drawing of, with the one it has lit and the one the keys are on in a
    /// ring of the accent, as a marked tile of the wall is. A drawing is
    /// told by how it looks, and the line under them names the one the
    /// pointer is on, or else the one the keys are on, or else the one it
    /// has.
    fn icons(&self, detail: &DeviceDetail, cx: &Context<Self>) -> Div {
        let now = {
            let devices = self.devices.read(cx);
            drawings::key(&devices.icon(&detail.device), detail.device.kind)
        };
        let marked = self.marked;
        let named = self.pointed.or(marked).unwrap_or(now);
        let mut card = div().flex().flex_col().gap(px(10.));
        let mut name = "";
        for (heading, group) in drawings::groups() {
            let cells = group.into_iter().map(|(key, said)| {
                if key == named {
                    name = said;
                }
                let on = key == now;
                div()
                    .id(SharedString::from(format!("icon-{key}")))
                    .debug_selector(move || format!("icon-{key}"))
                    .relative()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(ICON_CELL))
                    .rounded(px(8.))
                    .border_1()
                    .cursor_pointer()
                    .role(A11yRole::ListBoxOption)
                    .aria_label(said)
                    .aria_selected(on)
                    .when(marked == Some(key), |cell| cell.aria_active_descendant())
                    .when(on, |cell| cell.bg(theme::lit()).border_color(lit_edge()))
                    .when(!on, |cell| {
                        cell.border_color(gpui::transparent_black())
                            .hover(theme::hovered)
                            .active(theme::pressed)
                    })
                    .when(marked == Some(key), |cell| {
                        cell.child(
                            div()
                                .debug_selector(|| "icon-marked".into())
                                .absolute()
                                .top(px(-1.))
                                .left(px(-1.))
                                .size(px(ICON_CELL))
                                .rounded(px(8.))
                                .border(px(2.))
                                .border_color(theme::acc()),
                        )
                    })
                    .on_hover(cx.listener(move |page, over: &bool, _, cx| {
                        // Leaving one for the next may be heard after
                        // coming onto it.
                        if *over {
                            page.pointed = Some(key);
                        } else if page.pointed == Some(key) {
                            page.pointed = None;
                        }
                        cx.notify();
                    }))
                    .on_click(cx.listener(move |page, _, window, cx| {
                        page.choose_drawing(key, false, window, cx)
                    }))
                    .child(drawings::draw_keyed(key, 28.))
            });
            card = card.child(
                div()
                    .child(
                        div()
                            .mb(px(4.))
                            .text_size(px(12.))
                            .line_height(px(16.))
                            .font_weight(FontWeight(600.))
                            .text_color(theme::faint())
                            .child(heading),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(ICON_GAP))
                            // The lit square's edge lines up with the heading.
                            .mx(px(-1.))
                            .children(cells),
                    ),
            );
        }
        card.child(
            div()
                .debug_selector(|| "icon-name".into())
                .pt(px(8.))
                .border_t_1()
                .border_color(theme::line())
                .truncate()
                .text_color(theme::dim())
                .child(name),
        )
    }

    /// A card over the page, anchored to the header row that opened it: it moves
    /// nothing, stays inside the viewport, and a press outside puts it away
    /// without clicking through.
    fn card(
        &self,
        name: &'static str,
        width: f32,
        anchor_bounds: Option<Bounds<Pixels>>,
        content: Div,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let bounds = anchor_bounds?;
        let card = theme::card(theme::radius::CARD_LG)
            .id(name)
            .role(A11yRole::Dialog)
            .aria_label(name)
            .debug_selector(move || name.into())
            .track_focus(&self.card_focus)
            .on_key_down(cx.listener(|page, event: &KeyDownEvent, window, cx| {
                if page.card_key(&event.keystroke, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .w(px(width))
            .max_h(px(CARD_MOST))
            .overflow_y_scroll()
            .px(px(CARD_PAD))
            .py(px(14.))
            .whitespace_normal()
            .text_size(px(13.))
            .line_height(px(19.))
            .font_weight(FontWeight::NORMAL)
            .text_color(theme::ink())
            .child(content);
        let anchor = OverlayAnchor::Bounds {
            bounds,
            placement: AnchorPlacement::BelowStart,
            gap: 8.,
        };
        let this = cx.entity().downgrade();
        Some(popover(
            DEVICE_CARD_ID,
            anchor,
            OutsideDismiss::Block(Rc::new(move |window, cx| {
                let _ = this.update(cx, |page, cx| page.close_card_in(false, window, cx));
            })),
            card,
            window,
        ))
    }

    /// What a device's state asks for or has to say, each with what to do
    /// about it: what keeps it from being reached, each reason it asks for
    /// attention, what its plays are kept from, and what it said of itself.
    fn asked(
        &self,
        open: &Open,
        detail: &DeviceDetail,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> Vec<Div> {
        let devices = self.devices.read(cx);
        let may_add = devices.may_add();
        let doing = devices.doing();
        let mut asked = Vec::new();
        let problem = &detail.device.connection.problem;
        if let Some(problem) = problem {
            let (what, then) = words::problem(&problem.reason, detail.device.kind);
            let find = (problem.reason == DeviceProblemReason::RootUnbound
                && detail.device.kind == DeviceKind::Folder
                && may_add)
                .then(|| self.choose_again("find-folder", cx));
            asked.push(Asked {
                name: "connection-problem".to_owned(),
                status: Status::Need,
                what: what.to_owned(),
                then: then.to_owned(),
                actions: find.into_iter().collect(),
            });
        }
        for one in &detail.device.attention.reasons {
            // Said above, as a problem of the connection.
            if one.reason == DeviceAttentionCode::RootUnbound && problem.is_some() {
                continue;
            }
            let (what, then) = words::attention(&one.reason);
            let then = match one.since_at_ms {
                Some(since) if one.reason != DeviceAttentionCode::Connect => {
                    words::since(then, &crate::settings::words::when(since, clock))
                }
                _ => then.to_owned(),
            };
            let name = format!("attention-{}", one.reason.as_str());
            let status = words::attention_status(one.level);
            let (what, then, actions) = match self.cut(detail, doing, cx) {
                Some(cut) if one.reason == DeviceAttentionCode::DoesNotFit => cut,
                _ => (
                    what.to_owned(),
                    then,
                    self.way_out(&one.reason, open, cx).into_iter().collect(),
                ),
            };
            asked.push(Asked {
                name,
                status,
                what,
                then,
                actions,
            });
        }
        for (name, status, what, then) in history::warnings(detail, devices.settings(), clock) {
            asked.push(Asked {
                name: format!("attention-{name}"),
                status,
                what,
                then,
                actions: Vec::new(),
            });
        }
        for (at, note) in changes::notes(detail).into_iter().enumerate() {
            asked.push(Asked {
                name: format!("note-{at}"),
                status: Status::Quiet,
                what: String::new(),
                then: note,
                actions: Vec::new(),
            });
        }
        asked.into_iter().map(Asked::draw).collect()
    }

    /// A notice when a list or device could not be read, with its Retry button.
    pub(super) fn problem_notice(
        &self,
        problem: &crate::problem::Problem,
        message: impl Into<SharedString>,
        retry: fn(&mut Devices, &mut Context<Devices>),
        cx: &Context<Self>,
    ) -> Div {
        problem.notice(
            message.into(),
            cx.listener(move |page, _, _, cx| {
                page.devices.update(cx, retry);
            }),
        )
    }

    /// Click handler that lazily builds and opens a popup menu at the click point.
    pub(super) fn popup_click(
        &self,
        id: impl Into<String>,
        build: impl Fn(&mut Self, &mut Context<Self>) -> Vec<Option<Entry>> + 'static,
        cx: &Context<Self>,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let id = id.into();
        cx.listener(move |page, event: &ClickEvent, window, cx| {
            let entries = build(page, cx);
            crate::menu::popup(id.clone(), entries, event.position(), window, cx);
        })
    }

    /// A checkbox toggle that updates a boolean device setting.
    pub(super) fn setting_toggle(
        &self,
        id: &'static str,
        text: &'static str,
        on: bool,
        enabled: bool,
        apply: impl Fn(&mut Devices, &mut Context<Devices>) + 'static,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        crate::controls::toggle(
            id,
            text,
            on,
            enabled,
            cx.listener(move |page, _, _, cx| {
                page.devices.update(cx, |devices, cx| apply(devices, cx));
            }),
        )
    }

    /// A quiet "Show N more" button below a paged list.
    pub(super) fn more_button(
        &self,
        id: &'static str,
        left: u64,
        one: &str,
        load: fn(&mut Devices, &mut Context<Devices>),
        cx: &Context<Self>,
    ) -> Div {
        let text = format!(
            "Show {} more",
            crate::words::plural(left.min(model::PAGE), one)
        );
        div()
            .pt(px(8.))
            .flex()
            .child(
                Button::new(id, text, Role::Quiet)
                    .compact()
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.devices.update(cx, load);
                    })),
            )
    }

    /// The button that has a folder chosen again.
    fn choose_again(&self, id: impl Into<SharedString>, cx: &Context<Self>) -> Button {
        Button::new(id.into(), "Choose Folder…", Role::Secondary)
            .compact()
            .on_click(cx.listener(|page, _, window, cx| {
                page.close_card();
                page.choose_folder(None, window, cx);
            }))
    }

    /// The plan is cut to what fits: what that leaves out, and the ways out
    /// of it side by side.
    fn cut(
        &self,
        detail: &DeviceDetail,
        doing: Option<Doing>,
        cx: &Context<Self>,
    ) -> Option<(String, String, Vec<Button>)> {
        let plan = detail.plan.as_ref().filter(|plan| !plan.fits)?;
        let over = detail.room.as_ref().and_then(|room| room.over_bytes);
        let what = match over {
            Some(over) => format!("What’s chosen is {} too much.", words::size(over)),
            None => "What’s chosen doesn’t all fit.".to_owned(),
        };
        let then = format!(
            "Filled in order, {} would be left out, {} of music. Sync what fits, or choose less or a smaller format.",
            words::amount(&plan.cut, DeviceUnit::Albums),
            words::size(plan.cut.bytes),
        );
        let may_change = self.devices.read(cx).may_change();
        Some((
            what,
            then,
            vec![
                Button::new("cut-rules", "Change rules", Role::Secondary)
                    .compact()
                    .on_click(cx.listener(|page, _, _, cx| page.show(View::Rules, cx))),
                Button::new("cut-accept", "Sync what fits", Role::Secondary)
                    .compact()
                    .busy(doing == Some(Doing::Starting))
                    .disabled(!may_change || doing.is_some() || !model::may_sync(detail))
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.close_card();
                        page.devices
                            .update(cx, |devices, cx| devices.sync(true, cx));
                    })),
            ],
        ))
    }

    /// The button that does what a reason asks, where one can.
    fn way_out(
        &self,
        reason: &DeviceAttentionCode,
        open: &Open,
        cx: &Context<Self>,
    ) -> Option<Button> {
        use DeviceAttentionCode as Code;
        // Several reasons may have one at once.
        let id = SharedString::from(format!("way-out-{}", reason.as_str()));
        let btn = |label: &'static str| Button::new(id.clone(), label, Role::Secondary).compact();
        let list = |label, shown| {
            Some(btn(label).on_click(cx.listener(move |page, _, _, cx| {
                page.close_card();
                page.top = 0.;
                page.devices
                    .update(cx, |devices, cx| devices.filter(shown, cx));
            })))
        };
        let show = |label, view| {
            (open.view() != view).then(|| {
                btn(label).on_click(cx.listener(move |page, _, _, cx| page.show(view, cx)))
            })
        };
        match reason {
            Code::Conflict => list("Review", Shown::Kind(SyncActionKind::Conflict)),
            Code::PathsBlocked => list("Show blocked", Shown::Kind(SyncActionKind::Blocked)),
            Code::SyncFailedInPart | Code::SyncFailed | Code::SyncCutOff => {
                open.left.filter(|left| left.failed > 0)?;
                list("Show failed", Shown::State(SyncActionState::Failed))
            }
            Code::ManyChanges | Code::AskToSync => show("Show changes", View::Changes),
            Code::BadRule => show("Show rules", View::Rules),
            Code::LogTooLong => show("Show history", View::History),
            Code::RootUnbound if self.devices.read(cx).may_add() => Some(self.choose_again(id, cx)),
            _ => None,
        }
    }

    /// Shows a part of the page from its top, as its tile does.
    fn show(&mut self, view: View, cx: &mut Context<Self>) {
        self.stop_typing(cx);
        self.close_card();
        self.top = 0.;
        self.devices
            .update(cx, |devices, cx| devices.show(view, cx));
    }

    /// What a script asks of the page, as the click it stands for would
    /// (`script.rs`).
    #[cfg(feature = "dev-tools")]
    pub(crate) fn scripted(&mut self, words: &[&str], cx: &mut Context<Self>) {
        use ritornel_contract::DeviceGroupBy as By;
        match words {
            ["drive", what] => self.scripted_drive(what, cx),
            ["choose", name @ ..] => {
                let name = name.join(" ");
                let devices = self.devices.read(cx);
                let found = devices
                    .list
                    .iter()
                    .flatten()
                    .find(|device| devices.name(device) == name)
                    .map(|device| device.device_id);
                if let Some(id) = found {
                    self.open(id.into(), cx);
                }
            }
            ["show", part] => {
                let view = match *part {
                    "changes" => View::Changes,
                    "rules" => View::Rules,
                    "history" => View::History,
                    "music" => View::OnDevice,
                    _ => return,
                };
                self.show(view, cx);
            }
            ["by", by] => {
                let by = match *by {
                    "album" => By::Album,
                    "artist" => By::Artist,
                    "track" => By::Track,
                    "rule" => By::Rule,
                    _ => return,
                };
                self.top = 0.;
                self.devices.update(cx, |devices, cx| {
                    let music = devices
                        .open
                        .as_ref()
                        .is_some_and(|open| open.view() == View::OnDevice);
                    if music {
                        devices.group_music(by, cx);
                    } else {
                        devices.group(by, cx);
                    }
                });
            }
            ["icons"] => {
                self.toggle_card_state(Card::Icon, cx);
            }
            _ => {}
        }
    }

    /// The tiles, side by side and as wide as one another: the page's tabs.
    /// Each takes the pointer as a link does. The one whose part is shown is
    /// lit, as the title bar's tab is, within an edge of the accent; the others
    /// rest on `fill`, and under the pointer take `fill2` and an edge. A part
    /// with something waiting to be done has an amber dot beside its name,
    /// whichever is shown.
    fn tiles(&self, tiles: Vec<tiles::Tile>, shown: View, cx: &Context<Self>) -> Stateful<Div> {
        let views: Vec<View> = tiles.iter().map(|tile| tile.view).collect();
        div()
            .id("device-tiles")
            .role(A11yRole::TabList)
            .aria_label("Device sections")
            .debug_selector(|| "tiles".into())
            .flex()
            .gap(px(10.))
            .children(tiles.into_iter().enumerate().map(|(at, tile)| {
                let (view, label) = (tile.view, tile.label);
                let on = view == shown;
                let quiet = tile.quiet();
                let views = views.clone();
                let sub = match tile.status {
                    Some(status) => said(status.into(), tile.sub),
                    None => div().truncate().child(tile.sub),
                };
                let waits = tile.waits.then(|| {
                    div()
                        .debug_selector(move || format!("tile-{label}-waits"))
                        .flex_none()
                        .size(px(6.))
                        .rounded_full()
                        .bg(theme::need())
                        .when(tile.stale, |dot| dot.opacity(STALE))
                });
                div()
                    .id(label)
                    .debug_selector(move || format!("tile-{label}"))
                    .relative()
                    .flex_1()
                    .min_w_0()
                    // With its edge, 13 points at its sides, 9 over and 10
                    // under.
                    .px(px(12.))
                    .pt(px(8.))
                    .pb(px(9.))
                    .rounded(px(10.))
                    .border_1()
                    .cursor_pointer()
                    .keyboard_tab(label, on, theme::focus_ring())
                    .on_key_down(cx.listener(move |page, event: &KeyDownEvent, window, cx| {
                        if let Some(next) =
                            step_focus(&event.keystroke, at, views.len(), true, window, cx)
                            && let Some(&target) = views.get(next)
                        {
                            page.show(target, cx);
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
                    .on_click(cx.listener(move |page, _, _, cx| page.show(view, cx)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(12.5))
                            .line_height(px(17.))
                            .when(on, |title| {
                                title
                                    .debug_selector(move || format!("tile-{label}-on"))
                                    .text_color(theme::lit_words())
                                    .font_weight(FontWeight(600.))
                            })
                            .when(!on, |title| {
                                title.text_color(theme::dim()).font_weight(FontWeight(500.))
                            })
                            .child(label)
                            .children(waits),
                    )
                    .child(
                        div()
                            .debug_selector(move || format!("tile-{label}-value"))
                            .mt(px(1.))
                            .truncate()
                            .text_size(px(19.))
                            .line_height(px(26.))
                            .font_weight(theme::text::WEIGHT_DEMI)
                            .when(quiet, |value| value.text_color(theme::dim()))
                            .child(tile.value),
                    )
                    .child(
                        sub.h(px(17.))
                            .text_size(px(12.5))
                            .line_height(px(17.))
                            .when(tile.status.is_none(), |sub| sub.text_color(theme::dim())),
                    )
            }))
    }

    /// The header of the device chosen and the part of it that is shown
    /// under it, `width` across.
    fn device(
        &mut self,
        model: &Devices,
        open: &Open,
        clock: &Clock,
        width: f32,
        window: &Window,
        cx: &Context<Self>,
    ) -> (Div, Option<Div>) {
        let (Some(detail), Some(settings)) = (&open.detail, model.settings()) else {
            // Nothing is shown of a device that has not been read.
            let problem = open.problem.as_ref().map(|problem| {
                self.problem_notice(
                    problem,
                    "This device could not be read.",
                    Devices::read_detail,
                    cx,
                )
            });
            return (div().children(problem), None);
        };
        let tiles = tiles::of(open, detail, settings, &model.rules(), clock);
        let shown = match open.view() {
            View::Changes => self.changes_view(model, open, detail, clock, cx),
            View::OnDevice => self.on_device_view(open, detail, clock, cx),
            View::Rules => self.rules_view(model, open, detail, width, cx),
            View::History => self.history_view(model, open, detail, clock, cx),
        };
        (
            self.header(open, detail, tiles, clock, window, cx),
            Some(shown),
        )
    }
}

/// How much of itself what was last seen of a device that is away keeps: its
/// drawing, and its bar of room.
const AWAY: f32 = 0.4;
const STALE: f32 = 0.5;
/// The most a card of the header is tall, before it scrolls.
const CARD_MOST: f32 = 420.;

/// The edge of what is lit on the page, a tile or a drawing chosen: the
/// accent, distinct without competing with the tile's content.
fn lit_edge() -> gpui::Rgba {
    gpui::Rgba {
        a: 0.50,
        ..theme::acc()
    }
}

/// Whether a device is away, and drawn quietly: not one that was ejected a
/// moment ago, which is still in the person's hand.
fn away(device: &Device, state: &words::State) -> bool {
    !device.connection.attached && !state.ejected
}

/// A state's mark in `color`: the eject mark of a device just ejected, and
/// otherwise its dot, ring or arc.
fn state_mark(state: &words::State, color: gpui::Rgba) -> AnyElement {
    if state.ejected {
        return icon("eject", 11., color).into_any_element();
    }
    // What needs nothing has no colour of its own to wear.
    let color = match state.mark.status {
        Status::Quiet => theme::faint(),
        _ => color,
    };
    state.mark.draw_in(SAID, color)
}

/// A state on one line of the column: its mark, then `words`.
fn stated(state: &words::State, words: String) -> Div {
    if state.ejected {
        return div()
            .flex()
            .items_center()
            .gap(px(6.))
            .text_color(theme::ok_text())
            .child(state_mark(state, theme::ok()))
            .child(div().min_w_0().truncate().child(words));
    }
    said(state.mark, words)
}

/// One thing a device's state asks for or says, in its card: what it is,
/// since when and what to do about it, and the buttons that do it.
struct Asked {
    name: String,
    status: Status,
    what: String,
    then: String,
    actions: Vec<Button>,
}

impl Asked {
    fn draw(self) -> Div {
        let name = self.name;
        let mark = match self.status {
            Status::Quiet => theme::faint(),
            status => status.text(),
        };
        div()
            .debug_selector(move || name.clone())
            .flex()
            .gap(px(8.))
            .child(
                // In the middle of the first line.
                div()
                    .flex_none()
                    .mt(px((19. - SAID) / 2.))
                    .child(Mark::here(self.status).draw_in(SAID, mark)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when(!self.what.is_empty(), |words| {
                        words.child(div().font_weight(FontWeight(600.)).child(self.what))
                    })
                    .when(!self.then.is_empty(), |words| {
                        words.child(div().text_color(theme::dim()).child(self.then))
                    })
                    .when(!self.actions.is_empty(), |words| {
                        words.child(
                            div()
                                .mt(px(10.))
                                .flex()
                                .flex_wrap()
                                .gap(px(8.))
                                .children(self.actions),
                        )
                    }),
            )
    }
}

/// What is known of a device, each fact beside what it is a fact of.
fn facts(rows: &[(&'static str, String)]) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(7.))
        .text_size(px(12.5))
        .line_height(px(17.))
        .children(rows.iter().map(|(what, fact)| {
            let what = *what;
            div()
                .debug_selector(move || format!("about-{what}"))
                .flex()
                .gap(px(14.))
                .child(
                    div()
                        .flex_none()
                        .w(px(84.))
                        .text_color(theme::faint())
                        .child(what),
                )
                .child(div().flex_1().min_w_0().child(fact.clone()))
        }))
}

/// What a folder may be for, as its menu has them.
const PURPOSES: [(DevicePurpose, &str); 4] = [
    (DevicePurpose::CarStereo, "For a Car Stereo…"),
    (DevicePurpose::Phone, "For a Phone…"),
    (DevicePurpose::OtherPlayer, "For Another Player…"),
    (DevicePurpose::PlainCopy, "As a Plain Copy…"),
];

/// A disabled informational row inside a popup menu.
pub(super) fn menu_note(text: &str) -> Option<Entry> {
    Some(Entry::Action {
        text: text.to_owned(),
        enabled: false,
        checked: false,
        run: Box::new(|_, _| {}),
    })
}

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

impl Render for DevicesPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let devices = self.devices.clone();
        let chosen = devices
            .read(cx)
            .open
            .as_ref()
            .map(|open| (open.id, open.view()));
        if self.drawn != chosen {
            let (was, now) = (self.drawn.map(|(id, _)| id), chosen.map(|(id, _)| id));
            self.drawn = chosen;
            self.top = 0.;
            self.elastic.reset();
            // What was being typed or asked was of the last one.
            if self.typing.is_some_and(|(id, _)| Some(id) != now) {
                self.stop_typing(cx);
            }
            if was != now {
                self.close_card();
            }
            if self.forgetting != now {
                self.forgetting = None;
            }
        }
        if std::mem::take(&mut self.refocus) && self.holds_keys(window, cx) {
            window.focus(&self.home, cx);
        }
        let (window_width, viewport) = viewport_of(window);
        let width = window_width - crate::upnext::rail(cx);
        let gutter = crate::wall::gutter(width);
        self.top = self.top.clamp(0., self.most());
        if self.elastic.step(Instant::now()) {
            window.request_animation_frame();
        }
        let top = self.top + self.elastic.shown();
        let clock = (self.clock)();
        self.thumbs.frame();

        let safe_until = devices
            .read(cx)
            .list
            .iter()
            .flatten()
            .filter_map(words::safe_until)
            .filter(|until| *until > clock.now)
            .min();
        self.draw_again_at(safe_until, clock.now, cx);
        let model = devices.read(cx);
        let net = model.net().cloned();
        let list = model.list.as_deref().unwrap_or_default();
        let drives = self.drives.read(cx);
        let drive = drives.shown(list.is_empty()).cloned();
        // With one device there is nothing to switch between.
        let column = (list.len() + drives.list.len() > 1).then(|| {
            let open = drive.as_ref().map(|drive| drive.drive.as_str());
            self.column(list, open, &clock, cx)
        });
        let aside = if column.is_some() {
            COLUMN + COLUMN_GAP
        } else {
            0.
        };
        let content = (width - 2. * gutter - aside).max(0.);
        let problem = model.list_problem.as_ref().map(|problem| {
            self.problem_notice(
                problem,
                "Your devices could not be read.",
                Devices::read_list,
                cx,
            )
        });
        let (head, body) = match (&drive, &model.open, self.blank(model, cx)) {
            (Some(drive), ..) => self.drive_page(drive, model.may_change(), cx),
            (None, _, Some(blank)) => (div().child(blank.render(viewport)), None),
            (None, Some(open), None) => self.device(model, open, &clock, content, window, cx),
            (None, None, None) => (div(), None),
        };
        if self.card.is_some() && !OverlayHost::is_active(DEVICE_CARD_ID, window, cx) {
            self.register_card_overlay(window, cx);
        } else if self.card.is_none() && OverlayHost::is_active(DEVICE_CARD_ID, window, cx) {
            OverlayHost::close(DEVICE_CARD_ID, true, window, cx);
        }
        self.want_thumbs(net.as_ref(), cx);

        let (height, room) = (Rc::clone(&self.height), Rc::clone(&self.room));
        let body_bounds = Rc::clone(&self.body_bounds);
        let start = Rc::new(Cell::new(0f32));
        let from = Rc::clone(&start);
        let page_ref = cx.entity().downgrade();
        // The part shown scrolls under the header, which stays where it is.
        let list = body.map(|body| {
            let scroll_box = div()
                .debug_selector(|| "device-body".into())
                .relative()
                .flex_1()
                .min_h_0()
                // A row's ground under the pointer reaches past its words.
                .mx(px(-rows::REACH))
                .overflow_hidden()
                .child(
                    canvas(
                        move |bounds, _, _| {
                            room.set(f32::from(bounds.size.height));
                            body_bounds.set(Some(bounds));
                        },
                        |_, (), _, _| {},
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top(px(-top))
                        .w_full()
                        .px(px(rows::REACH))
                        .flex()
                        .flex_col()
                        .child(measure_y(move |y| from.set(y)))
                        .child(div().h(px(BODY_TOP)).flex_none())
                        .child(body)
                        .child(div().h(px(48.)).flex_none())
                        .child(measure_y(move |y| height.set(y - start.get()))),
                );
            ritornel_ui::autoscroll_on_focus(
                Rc::clone(&self.revealed),
                scroll_box,
                move |viewport, target, window, _| {
                    let delta = ritornel_ui::reveal_delta(viewport, target, 0., 12.);
                    if delta != 0. {
                        let page_ref = page_ref.clone();
                        window.on_next_frame(move |window, cx| {
                            let _ = page_ref.update(cx, |page, cx| {
                                if page.scroll_by_delta(delta, cx) != 0. {
                                    window.refresh();
                                }
                            });
                        });
                    }
                },
            )
        });
        let page = ritornel_ui::tab_group(
            2,
            div()
                .absolute()
                .left(px(gutter + aside))
                .top_0()
                .w(px(content))
                .h_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .debug_selector(|| "device-head".into())
                        .flex_none()
                        .pt(px(TOP))
                        .pb(px(HEAD_BOTTOM))
                        .children(problem.map(|problem| div().mb(px(16.)).child(problem)))
                        .child(head),
                )
                // A hairline under the header once anything is scrolled under it.
                .child(
                    div()
                        .debug_selector(|| "device-head-line".into())
                        .flex_none()
                        .h(px(1.))
                        .when(top > 0.5, |line| line.bg(theme::line())),
                )
                .children(list),
        );
        div()
            .id("devices")
            .role(A11yRole::Main)
            .aria_label("Devices")
            .relative()
            .size_full()
            .overflow_hidden()
            .on_scroll(cx.listener(Self::on_scroll))
            .child(page)
            .children(column.map(|column| {
                ritornel_ui::tab_group(
                    1,
                    div()
                        .id("device-column")
                        .role(A11yRole::ListBox)
                        .debug_selector(|| "device-column".into())
                        .absolute()
                        .left(px(gutter - 10.))
                        .top_0()
                        .w(px(COLUMN + 10.))
                        .h_full()
                        .overflow_y_scroll()
                        .pt(px(TOP - 6.))
                        .pb(px(24.))
                        .child(column),
                )
            }))
    }
}

/// The gap under the header's tiles, and above the first row under it.
const HEAD_BOTTOM: f32 = 14.;
const BODY_TOP: f32 = 10.;

impl DevicesPage {
    /// Scrolls the body by `delta` (clamped within scrollable range) and
    /// returns the actual delta applied.
    fn scroll_by_delta(&mut self, delta: f32, cx: &mut Context<Self>) -> f32 {
        let next = (self.top + delta).clamp(0., self.most());
        let applied = next - self.top;
        if applied.abs() > 0.5 {
            self.top = next;
            self.elastic.reset();
            cx.notify();
            applied
        } else {
            0.
        }
    }

    /// Persistent bounds cell for one `Select` control on this page.
    pub(super) fn select_bounds(&self, id: &'static str) -> BoundsCell {
        Rc::clone(
            self.select_bounds
                .borrow_mut()
                .entry(id)
                .or_insert_with(|| Rc::new(Cell::new(None))),
        )
    }

    /// A `Select` wired to one `id` for its open state (`aria_expanded`), disabled
    /// state, persistent bounds tracking, off-screen reveal, and lazy menu build.
    pub(super) fn select_button(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        width: f32,
        enabled: bool,
        build: impl Fn(&mut Self, &mut Context<Self>) -> Vec<Option<Entry>> + 'static,
        cx: &Context<Self>,
    ) -> Select {
        let build = Rc::new(build);
        Select::new(id, label, width)
            .track_bounds(self.select_bounds(id))
            .expanded(menu::is_open(id, cx))
            .disabled(!enabled)
            .on_open(
                cx.listener(move |page, bounds: &Bounds<Pixels>, window, cx| {
                    let build = Rc::clone(&build);
                    page.reveal_and_open(
                        id,
                        *bounds,
                        window,
                        cx,
                        move |page, fresh, window, cx| {
                            let entries = build(page, cx);
                            menu::select(id, entries, fresh, window, cx);
                        },
                    );
                }),
            )
    }

    /// Ensures a `Select` control and the field label above it are scrolled
    /// inside `device-body`, waiting for the post-scroll paint when scrolling
    /// occurred so `open` receives the control's freshly painted window bounds.
    pub(super) fn reveal_and_open(
        &mut self,
        id: &'static str,
        fallback: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
        open: impl FnOnce(&mut Self, Bounds<Pixels>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        // Reserve room above the control for its label and 6 pt gap.
        const FIELD_LABEL_HEIGHT: f32 = 24.;
        let cell = self.select_bounds(id);
        let current = cell.get().unwrap_or(fallback);
        let applied = self.body_bounds.get().map_or(0., |viewport| {
            let target = Bounds::new(
                gpui::point(current.origin.x, current.origin.y - px(FIELD_LABEL_HEIGHT)),
                gpui::size(
                    current.size.width,
                    current.size.height + px(FIELD_LABEL_HEIGHT),
                ),
            );
            let delta = ritornel_ui::reveal_delta(viewport, target, 0., 12.);
            self.scroll_by_delta(delta, cx)
        });
        if applied == 0. {
            open(self, current, window, cx);
            return;
        }
        window.refresh();
        let expected = self.devices.read(cx).open_id();
        let page = cx.entity().downgrade();
        // Frame N+1 paints the scrolled body and updates `cell` via `capture_bounds`;
        // the second `on_next_frame` runs right after Frame N+1 completes.
        window.on_next_frame(move |window, _| {
            window.on_next_frame(move |window, cx| {
                let _ = page.update(cx, |page, cx| {
                    if page.devices.read(cx).open_id() != expected {
                        return;
                    }
                    let fresh = cell.get().unwrap_or(current);
                    open(page, fresh, window, cx);
                });
            });
        });
    }

    /// Draws the page again at `until`, when the first device that was just
    /// ejected stops being said to be safe to unplug, so that it stops by
    /// itself.
    fn draw_again_at(&mut self, until: Option<i64>, now: i64, cx: &mut Context<Self>) {
        if self.safe.as_ref().map(|(until, _)| *until) == until {
            return;
        }
        self.safe = until.map(|until| {
            let wait = Duration::from_millis(u64::try_from(until - now).unwrap_or(0));
            let drawn = cx.spawn(async move |page, cx| {
                cx.background_executor().timer(wait).await;
                page.update(cx, |page, cx| {
                    page.safe = None;
                    cx.notify();
                })
                .ok();
            });
            (until, drawn)
        });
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
            if let Some(status) = &link.preparing {
                let (title, unit) = crate::launch::preparing_copy(status);
                let text = match (status.progress(), unit) {
                    (Some((done, total)), Some(unit)) => format!(
                        "{} of {} {unit}",
                        crate::words::thousands(done),
                        crate::words::thousands(total)
                    ),
                    _ => "Your library will be ready when this finishes.".to_owned(),
                };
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
                        let entries = page.folder_purpose_entries(cx);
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
        .text_size(px(theme::text::CONTROL))
        .text_color(theme::dim())
        .child(text.into())
}

/// A heading within a view.
fn heading(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(theme::text::SECTION_HEADING))
        .line_height(px(theme::text::SECTION_HEADING_LINE))
        .font_weight(theme::text::WEIGHT_DEMI)
        .child(text.into())
}

/// Zero-height marker element reporting its Y origin during prepaint.
fn measure_y(report: impl Fn(f32) + 'static) -> impl IntoElement {
    canvas(
        move |bounds, _, _| report(f32::from(bounds.origin.y)),
        |_, (), _, _| {},
    )
    .h(px(0.))
    .w_full()
}

/// A chevron that points at what it opens.
fn chevron(open: bool) -> gpui::Svg {
    icon(if open { "down" } else { "right" }, 12., theme::dim())
}

/// Builds checked setting menu entries for `options`.
pub(super) fn setting_entries<T: Copy + PartialEq + 'static>(
    devices: &Entity<Devices>,
    options: &[T],
    current: Option<T>,
    enabled: bool,
    label: impl Fn(T) -> String,
    apply: impl Fn(&mut Devices, T, &mut Context<Devices>) + Copy + 'static,
) -> Vec<Option<Entry>> {
    options
        .iter()
        .map(|&one| {
            let devices = devices.clone();
            Some(Entry::Action {
                text: label(one),
                enabled,
                checked: current == Some(one),
                run: Box::new(move |_, cx| {
                    devices.update(cx, |devices, cx| apply(devices, one, cx));
                }),
            })
        })
        .collect()
}
