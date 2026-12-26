//! The drive's measured facts and the less frequent actions behind its dots.
#![forbid(unsafe_code)]

use std::rc::Rc;

use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Role as A11yRole, StatefulInteractiveElement, Styled, Window, div, point, px,
};
use ritornel_contract::methods::{
    DiscsCalibrate, DiscsSetProfile, DiscsVerify, ServerSetSettings, ServerSettingsCall,
};
use ritornel_contract::{
    DiscC2Mode, DiscCalibrateCheck as Check, DiscCalibrateParams, DiscDriveDetail, DiscDriveState,
    DiscFlacCompression as Flac, DiscGapMode as Gap, DiscOutputFormat as Format,
    DiscRipMode as Mode, DiscSetProfileParams, DiscVerifyParams, NoParams, Patch, ServerRole,
    SetRippingSettingsParams as Defaults, SetServerSettingsParams,
};
use ritornel_ui::{OutsideDismiss, OverlayAnchor, capture_bounds, popover};

use super::drive_edit::Editor;
use super::drive_log::Log;
use super::drives::{Act, Drives, Item, Key};
use super::{ABOUT_CARD, DEVICE_CARD_ID, DevicesPage};
use crate::button::{Button, IconSize, Role, icon_button};
use crate::menu::{Entry, SEPARATOR};
use crate::net::Net;
use crate::{platform, theme};

pub(super) enum Panel {
    About,
    Edit(Box<Editor>),
    Log(Log),
    Confirm(Key, Action),
}

pub(super) enum Action {
    Edit,
    Log(String),
    Show(String),
    Verify,
    Calibrate,
    Folder,
    Defaults(Defaults),
    C2(DiscC2Mode),
    Cache(bool),
    Reset,
}

fn manages(net: &Net) -> bool {
    net.role == ServerRole::Hub
        && net
            .client
            .descriptor()
            .is_some_and(|d| d.can::<DiscsSetProfile>())
}

fn mode(value: Mode) -> &'static str {
    match value {
        Mode::Secure => "Secure",
        Mode::TestAndCopy => "Test & Copy",
        Mode::Burst => "Burst",
    }
}

fn gaps(value: Gap) -> &'static str {
    match value {
        Gap::Append => "Append",
        Gap::Prepend => "Prepend",
        Gap::SingleFile => "Single-file image",
        Gap::LeaveOut => "Leave out",
    }
}

fn format(value: Format, compression: Flac) -> &'static str {
    match (value, compression) {
        (Format::Wav, _) => "WAV",
        (_, Flac::Fast) => "FLAC Fast",
        (_, Flac::Standard) => "FLAC Standard",
        (_, Flac::Best) => "FLAC Best",
    }
}

fn info(item: &Item, detail: &DiscDriveDetail, folder: Option<&str>) -> Div {
    let opts = &detail.effective_options;
    let mut facts = Vec::new();
    if let Some(d) = item.drive() {
        facts.push((
            "Drive",
            format!("{} {} {}", d.vendor, d.product, d.revision),
        ));
        facts.push(("Drive key", d.drive_key.clone()));
    } else if let Some(rip) = item.rip_id() {
        facts.push(("Rip", rip.to_owned()));
    }
    let source = match opts.offset_source.as_str() {
        "accuraterip_db" | "accuraterip" => "AccurateRip",
        "calibrated" => "Calibrated",
        "manual" => "Manual",
        "unknown" => "Unknown",
        other => other,
    };
    facts.push((
        "Offset",
        format!("{:+} samples · {source}", opts.read_offset),
    ));
    let p = detail.profile.as_ref();
    let cache = p
        .and_then(|p| p.cache_sectors)
        .map(|n| format!("{n} sectors"))
        .unwrap_or_else(|| "Unknown".into());
    facts.push(("Cache", cache));
    for (label, value) in [
        ("Accurate Stream", p.and_then(|p| p.accurate_stream)),
        ("C2 pointers", p.and_then(|p| p.c2_supported)),
        ("Lead-in overread", p.and_then(|p| p.overread_lead_in)),
        ("Lead-out overread", p.and_then(|p| p.overread_lead_out)),
    ] {
        facts.push((
            label,
            match value {
                Some(true) => "Yes",
                Some(false) => "No",
                None => "Unknown",
            }
            .into(),
        ));
    }
    facts.push(("Mode", mode(opts.rip_mode).into()));
    facts.push((
        "Format",
        format(opts.output_format, opts.flac_compression).into(),
    ));
    facts.push(("Gaps", gaps(opts.gap_mode).into()));
    if let Some(dir) = folder {
        facts.push(("Rips folder", dir.into()));
    }
    div()
        .font_features(crate::bar::tabular())
        .children(facts.into_iter().map(|(label, value)| {
            div()
                .flex()
                .gap(px(8.))
                .py(px(3.))
                .child(
                    div()
                        .w(px(118.))
                        .flex_none()
                        .text_color(theme::dim())
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(value))
        }))
}

impl Drives {
    fn read_folder(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone().filter(|n| manages(n) && n.manages_folders) else {
            return;
        };
        let client = net.client.clone();
        let read = net
            .rt()
            .spawn(async move { client.call::<ServerSettingsCall>(&NoParams {}).await });
        cx.spawn(async move |this, cx| {
            let settings = read.await;
            let _ = this.update(cx, |d, cx| {
                if d.net
                    .as_ref()
                    .is_some_and(|n| n.same_session(&net) && n.manages_folders)
                {
                    d.folder = settings
                        .ok()
                        .and_then(Result::ok)
                        .and_then(|s| s.ripping?.output_dir.value);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn configure(&mut self, key: Key, action: Action, cx: &mut Context<Self>) {
        let Some(net) = &self.net else { return };
        // Server defaults still apply if the medium changed during the folder picker.
        if let Action::Defaults(patch) = action {
            if !manages(net) || (!patch.output_dir.is_omit() && !net.manages_folders) {
                return;
            }
            return self.send::<ServerSetSettings>(
                key,
                Act::Settings,
                |command_id| SetServerSettingsParams {
                    command_id,
                    awake: None,
                    ripping: Some(patch),
                },
                cx,
            );
        }
        let Some(item) = self.items().iter().find(|i| i.key() == key && !i.busy()) else {
            return;
        };
        match action {
            Action::Calibrate if item.loaded() && net.changes_library => {
                let Key::Drive(drive, media_rev) = key.clone() else {
                    return;
                };
                self.send::<DiscsCalibrate>(
                    key,
                    Act::Calibrate,
                    |command_id| DiscCalibrateParams {
                        command_id,
                        drive,
                        media_rev,
                        checks: vec![
                            Check::Cache,
                            Check::AccurateStream,
                            Check::C2,
                            Check::Offset,
                        ],
                    },
                    cx,
                );
            }
            Action::Verify if net.changes_library => {
                let rip_id = item.rip_id().map(str::to_owned);
                let release_id = self
                    .detail(&key)
                    .and_then(|d| d.disc.as_ref()?.release_id)
                    .filter(|_| rip_id.is_none());
                if rip_id.is_none() && release_id.is_none() {
                    return;
                }
                self.send::<DiscsVerify>(
                    key,
                    Act::Verify,
                    |command_id| DiscVerifyParams {
                        command_id,
                        rip_id,
                        release_id,
                        offline: None,
                    },
                    cx,
                );
            }
            Action::Cache(_) | Action::C2(_) | Action::Reset if manages(net) => {
                let Some(drive_key) = item.drive().map(|d| d.drive_key.clone()) else {
                    return;
                };
                let mut c2_mode = Patch::Omit;
                let mut defeat_cache = Patch::Omit;
                let mut reset = None;
                match action {
                    Action::Cache(on) => defeat_cache = Patch::Set(on),
                    Action::C2(mode) => c2_mode = Patch::Set(mode),
                    _ => reset = Some(true),
                }
                self.send::<DiscsSetProfile>(
                    key,
                    Act::Settings,
                    |command_id| DiscSetProfileParams {
                        command_id,
                        drive_key,
                        reset,
                        c2_mode,
                        defeat_cache,
                        read_offset: Patch::Omit,
                        overread_lead_in: Patch::Omit,
                        overread_lead_out: Patch::Omit,
                        speed_limit: Patch::Omit,
                        gap_mode: Patch::Omit,
                        rip_mode: Patch::Omit,
                    },
                    cx,
                );
            }
            _ => {}
        }
    }
}

impl DevicesPage {
    pub(super) fn drive_info_button(&self, cx: &Context<Self>) -> Div {
        div()
            .relative()
            .flex_none()
            .child(capture_bounds(self.about_row_bounds.clone()))
            .child(
                icon_button("cd-info", "info", "Drive details")
                    .size(IconSize::Xs)
                    .lit(matches!(self.panel, Some(Panel::About)))
                    .expanded(matches!(self.panel, Some(Panel::About)))
                    .on_click(cx.listener(|page, _, window, cx| {
                        page.drives.update(cx, Drives::read_folder);
                        page.show_panel(Panel::About, window, cx);
                    })),
            )
    }

    pub(super) fn drive_more(&self, key: Key, cx: &Context<Self>) -> impl IntoElement + use<> {
        icon_button("cd-more", "dots", "Disc actions")
            .size(IconSize::Lg)
            .icon_size(18.)
            .on_click(self.popup_click("cd-more", move |page, cx| page.drive_entries(&key, cx), cx))
    }

    fn drive_entries(&self, key: &Key, cx: &Context<Self>) -> Vec<Option<Entry>> {
        let drives = self.drives.read(cx);
        let Some(net) = &drives.net else {
            return vec![];
        };
        let Some(item) = drives.shown().filter(|i| i.key() == *key) else {
            return vec![];
        };
        let Some(detail) = drives.detail(key) else {
            return vec![];
        };
        let disc = detail.disc.as_ref();
        let opts = &detail.effective_options;
        let free = !item.busy() && !drives.asking.contains_key(key) && drives.problem.is_none();
        let write = free && net.changes_library;
        let action = |text: &str, enabled, checked, action: Action| {
            let page = cx.entity().downgrade();
            let key = key.clone();
            Some(Entry::Action {
                text: text.to_owned(),
                checked,
                enabled,
                run: Box::new(move |window, cx| {
                    let _ = page.update(cx, |page, cx| {
                        if page.drives.read(cx).shown().is_some_and(|i| i.key() == key) {
                            page.drive_action(key, action, window, cx);
                        }
                    });
                }),
            })
        };
        let mut entries = vec![];
        if let Some(id) = item
            .rip_id()
            .filter(|_| disc.is_some_and(|d| d.log_available))
        {
            entries.push(action(
                "View Rip Log",
                true,
                false,
                Action::Log(id.to_owned()),
            ));
        }
        let folder = disc
            .and_then(|d| d.destination_dir.as_ref())
            .or_else(|| detail.workspace.as_ref()?.destination_dir.as_ref());
        if net.role == ServerRole::Hub
            && net.manages_folders
            && let Some(path) = folder.filter(|p| std::path::Path::new(p).is_absolute())
        {
            entries.push(action(
                platform::SHOW_FOLDER,
                true,
                false,
                Action::Show(path.clone()),
            ));
        }
        if disc.is_some() && (item.editable() || item.state() == &DiscDriveState::Held) {
            entries.push(action("Edit Metadata…", write, false, Action::Edit));
        }
        if disc.is_some_and(|d| d.release_id.is_some())
            || (item.rip_id().is_some()
                && matches!(
                    item.state(),
                    DiscDriveState::Added | DiscDriveState::SavedUnimported
                ))
        {
            entries.push(action("Verify Rip", write, false, Action::Verify));
        }
        if item.drive().is_none() {
            return entries;
        }
        if item.loaded() {
            entries.push(action("Calibrate Drive…", write, false, Action::Calibrate));
        }
        if !manages(net) {
            return entries;
        }
        let submenu = |name: &str, items| {
            Some(Entry::Sub {
                text: name.to_owned(),
                items,
            })
        };
        entries.push(SEPARATOR);
        let defaults =
            |label: &str, checked, patch| action(label, free, checked, Action::Defaults(patch));
        if net.manages_folders {
            entries.push(submenu(
                "Rips Folder",
                vec![
                    action("Change Folder…", free, false, Action::Folder),
                    defaults(
                        "Use Default Folder",
                        false,
                        Defaults {
                            output_dir: Patch::Clear,
                            ..Defaults::default()
                        },
                    ),
                ],
            ));
        }
        entries.push(defaults(
            "Eject After Rip",
            opts.eject_after_rip,
            Defaults {
                eject_after_rip: Some(!opts.eject_after_rip),
                ..Defaults::default()
            },
        ));
        let modes = [Mode::Secure, Mode::TestAndCopy, Mode::Burst]
            .into_iter()
            .map(|value| {
                defaults(
                    mode(value),
                    value == opts.rip_mode,
                    Defaults {
                        rip_mode: Some(value),
                        ..Defaults::default()
                    },
                )
            })
            .collect();
        entries.push(submenu("Rip Mode", modes));
        let mut formats = Vec::new();
        for value in [Flac::Best, Flac::Standard, Flac::Fast] {
            let checked = opts.output_format == Format::Flac && opts.flac_compression == value;
            formats.push(defaults(
                format(Format::Flac, value),
                checked,
                Defaults {
                    output_format: Some(Format::Flac),
                    flac_compression: Some(value),
                    ..Defaults::default()
                },
            ));
        }
        formats.push(defaults(
            "WAV",
            opts.output_format == Format::Wav,
            Defaults {
                output_format: Some(Format::Wav),
                ..Defaults::default()
            },
        ));
        formats.push(SEPARATOR);
        for value in [Gap::Append, Gap::Prepend, Gap::LeaveOut, Gap::SingleFile] {
            formats.push(defaults(
                gaps(value),
                opts.gap_mode == value,
                Defaults {
                    gap_mode: Some(value),
                    ..Defaults::default()
                },
            ));
        }
        entries.push(submenu("Format & Gaps", formats));
        let mut overrides = Vec::new();
        for (label, value) in [
            ("C2 Auto", DiscC2Mode::Auto),
            ("C2 Force On", DiscC2Mode::ForceOn),
            ("C2 Force Off", DiscC2Mode::ForceOff),
        ] {
            overrides.push(action(
                label,
                free,
                opts.c2_mode == value,
                Action::C2(value),
            ));
        }
        overrides.push(action(
            "Defeat Cache",
            free,
            opts.defeat_cache,
            Action::Cache(!opts.defeat_cache),
        ));
        overrides.push(SEPARATOR);
        overrides.push(action("Reset Drive Profile…", free, false, Action::Reset));
        entries.push(submenu("Advanced Drive Overrides", overrides));
        entries
    }

    fn drive_action(
        &mut self,
        key: Key,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            Action::Edit => self.edit_metadata(window, cx),
            Action::Log(id) => self.open_log(id, window, cx),
            Action::Show(path) => cx.reveal_path(std::path::Path::new(&path)),
            Action::Calibrate | Action::Reset => {
                self.show_panel(Panel::Confirm(key, action), window, cx);
            }
            Action::Folder => {
                let handle = window.window_handle();
                let Some(net) = self.drives.read(cx).net.clone() else {
                    return;
                };
                cx.spawn(async move |page, cx| {
                    let chosen = platform::choose_folder(
                        handle,
                        "Choose".into(),
                        "Choose a folder for new rips.".into(),
                        cx,
                    )
                    .await;
                    let _ = page.update(cx, |page, cx| {
                        page.drives.update(cx, |d, cx| {
                            if !d.net.as_ref().is_some_and(|n| n.same_session(&net)) {
                                return;
                            }
                            match chosen {
                                Ok(Some(path)) => d.configure(
                                    key,
                                    Action::Defaults(Defaults {
                                        output_dir: Patch::Set(path),
                                        ..Defaults::default()
                                    }),
                                    cx,
                                ),
                                Ok(None) => {}
                                Err(e) => d.failed(e, cx),
                            }
                        })
                    });
                })
                .detach();
            }
            _ => self.drives.update(cx, |d, cx| d.configure(key, action, cx)),
        }
    }

    pub(super) fn show_panel(&mut self, panel: Panel, window: &mut Window, cx: &mut Context<Self>) {
        self.close_card();
        self.panel = Some(panel);
        self.register_card_overlay(window, cx);
        cx.notify();
    }

    pub(super) fn drive_panel(
        &mut self,
        item: Option<&Item>,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let Some(item) = item else {
            self.panel = None;
            return None;
        };
        let drives = self.drives.read(cx);
        let (name, content, height) = match self.panel.as_ref()? {
            Panel::About => {
                let detail = drives.detail(&item.key())?;
                let body = info(item, detail, drives.folder.as_deref());
                return self.card(
                    "cd-about",
                    ABOUT_CARD,
                    self.about_row_bounds.get(),
                    body,
                    window,
                    cx,
                );
            }
            Panel::Log(log) => ("Rip Log", log.content(cx), 540.),
            Panel::Edit(editor)
                if editor.key == item.edit_key()
                    && (item.editable() || item.state() == &DiscDriveState::Held) =>
            {
                ("Edit Metadata", editor.content(cx), 580.)
            }
            Panel::Confirm(key, action) if *key == item.key() => {
                let reset = matches!(action, Action::Reset);
                let (name, words, label, role) = if reset {
                    (
                        "Reset Drive Profile",
                        "Remove all measurements and overrides for this drive.",
                        "Reset",
                        Role::Destructive,
                    )
                } else {
                    (
                        "Calibrate Drive",
                        "Measure offset, cache, Accurate Stream and C2 support.",
                        "Calibrate",
                        Role::Primary,
                    )
                };
                let confirm = Button::new("cd-confirm", label, role).on_click(cx.listener(
                    |page, _, window, cx| {
                        if let Some(Panel::Confirm(key, action)) = page.panel.take() {
                            page.close_card_in(true, window, cx);
                            page.drives.update(cx, |d, cx| d.configure(key, action, cx));
                        }
                    },
                ));
                let body = div()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .child(words)
                    .child(div().flex().justify_end().child(confirm));
                (name, body, 172.)
            }
            _ => {
                self.panel = None;
                return None;
            }
        };
        let viewport = window.viewport_size();
        let width = (f32::from(viewport.width) - 48.).min(660.);
        let height = (f32::from(viewport.height) - 48.).min(height);
        let origin = point(
            (viewport.width - px(width)) / 2.,
            (viewport.height - px(height)) / 2.,
        );
        let close = Button::new("close-disc-card", "Close", Role::Secondary)
            .compact()
            .on_click(cx.listener(|page, _, window, cx| page.close_card_in(true, window, cx)));
        let card = theme::card(theme::radius::CARD_LG)
            .id("cd-panel")
            .role(A11yRole::Dialog)
            .aria_label(name)
            .track_focus(&self.card_focus)
            .on_key_down(cx.listener(|page, event: &KeyDownEvent, window, cx| {
                if page.card_key(&event.keystroke, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .w(px(width))
            .h(px(height))
            .flex()
            .flex_col()
            .p(px(20.))
            .gap(px(14.))
            .text_size(px(13.))
            .text_color(theme::ink())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(18.))
                            .font_weight(FontWeight(650.))
                            .child(name),
                    )
                    .child(close),
            )
            .child(content);
        let this = cx.entity().downgrade();
        Some(popover(
            DEVICE_CARD_ID,
            OverlayAnchor::Point(origin),
            OutsideDismiss::Block(Rc::new(move |window, cx| {
                let _ = this.update(cx, |page, cx| page.close_card_in(false, window, cx));
            })),
            card,
            window,
        ))
    }
}
