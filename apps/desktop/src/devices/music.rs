//! The Music view of a device's page: what goes on it, in order, and in what
//! form.

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AsyncApp, ClickEvent, Context, Div, FontWeight, InteractiveElement, ParentElement, Pixels,
    Point, SharedString, StatefulInteractiveElement, Styled, Task, Window, div, px,
};
use ritornel_client::idempotency_key;
use ritornel_contract::methods::LibrarySearch;
use ritornel_contract::{
    AlbumRef, FILTER_VERSION, Filter, Id, ListKind, Predicate, Query, RecordType, SearchParams,
    SearchResults, Sort, SortKey, SyncDeviceDetail, SyncDeviceFormat, SyncDeviceFormatOffer,
    SyncDeviceHiRes, SyncDeviceKind, SyncDeviceLossless, SyncDeviceRole, SyncDeviceSource,
    SyncDeviceSourceSpec, SyncDeviceUnit, SyncDeviceWhenFull,
};

use super::model::{Devices, Open};
use super::{DevicesPage, PURPOSES, Typing, choice, heading, label, more, words};
use crate::button::{Button, Role, icon_button};
use crate::controls;
use crate::menu::Entry;
use crate::settings::words::{Clock, when};
use crate::theme;
use crate::words::plural;

/// How long typing pauses before the library is asked.
const SETTLE: Duration = Duration::from_millis(80);
/// How many of each kind are found.
const EACH: u32 = 4;

const GB: u64 = 1_000_000_000;

/// What was found of what is typed, to be added.
#[derive(Default)]
pub(super) struct Found {
    hits: Vec<Hit>,
    failed: Option<String>,
    /// What the hits are for.
    text: String,
    asking: Option<Task<()>>,
}

#[derive(Clone)]
struct Hit {
    name: String,
    about: String,
    list: ListKind,
    is: Predicate,
}

/// A size in gigabytes, as it is typed.
pub(super) fn gigabytes(text: &str) -> Option<u64> {
    let text = text.trim().to_lowercase();
    let text = text.strip_suffix("gb").unwrap_or(&text).trim();
    let value: f64 = text.replace(',', ".").parse().ok()?;
    let bytes = value * GB as f64;
    (1. ..1e15).contains(&bytes).then_some(bytes as u64)
}

pub(super) fn set_reserve(devices: &mut Devices, bytes: Option<u64>, cx: &mut Context<Devices>) {
    devices.set(
        cx,
        |settings| settings.reserve_bytes = bytes,
        |params| params.reserve_bytes = Some(bytes),
    );
}

pub(super) fn set_limit(devices: &mut Devices, bytes: Option<u64>, cx: &mut Context<Devices>) {
    devices.set(
        cx,
        |settings| settings.limit_bytes = bytes,
        |params| params.limit_bytes = Some(bytes),
    );
}

fn query(is: Option<Predicate>, sort: Option<SortKey>) -> Query {
    Query {
        text: None,
        filter: is.map(|predicate| Filter {
            version: FILTER_VERSION,
            predicate,
        }),
        sort: sort.map(|key| vec![Sort { key }]),
    }
}

/// A rule that can be added from its menu.
#[derive(Clone)]
struct Rule {
    text: &'static str,
    list: ListKind,
    query: Query,
    limit: Option<u32>,
}

/// The rules a menu offers, in groups, each group under its heading.
fn rules() -> Vec<(Option<&'static str>, Vec<Rule>)> {
    let albums = |text, is, sort, limit| Rule {
        text,
        list: ListKind::Albums,
        query: query(is, sort),
        limit,
    };
    let songs = |text, is, sort, limit| Rule {
        text,
        list: ListKind::Songs,
        query: query(is, sort),
        limit,
    };
    let rated = |text, rating| songs(text, Some(Predicate::RatedAtLeast { rating }), None, None);
    let added = |text, days| {
        albums(
            text,
            Some(Predicate::AddedWithin { days }),
            Some(SortKey::Added),
            None,
        )
    };
    let played = |text, days| {
        albums(
            text,
            Some(Predicate::PlayedWithin { days }),
            Some(SortKey::Plays),
            None,
        )
    };
    let kind = |text, kind| albums(text, Some(Predicate::OfKind { kind }), None, None);
    vec![
        (None, vec![albums("Everything", None, None, None)]),
        (
            Some("Rated"),
            vec![
                rated("★★★★★", 100),
                rated("★★★★ or higher", 80),
                rated("★★★ or higher", 60),
            ],
        ),
        (
            Some("Added"),
            vec![
                added("In the Last 30 Days", 30),
                added("In the Last 3 Months", 90),
                added("In the Last Year", 365),
            ],
        ),
        (
            Some("Played"),
            vec![
                played("In the Last 30 Days", 30),
                played("In the Last 3 Months", 90),
                played("In the Last Year", 365),
            ],
        ),
        (
            Some("Most Played"),
            vec![
                albums("50 Albums", None, Some(SortKey::Plays), Some(50)),
                albums("200 Albums", None, Some(SortKey::Plays), Some(200)),
                songs("200 Tracks", None, Some(SortKey::Plays), Some(200)),
                songs("1,000 Tracks", None, Some(SortKey::Plays), Some(1_000)),
            ],
        ),
        (
            Some("Kind"),
            vec![
                kind("Albums", RecordType::Album),
                kind("EPs", RecordType::Ep),
                kind("Singles", RecordType::Single),
                kind("Broadcasts", RecordType::Broadcast),
            ],
        ),
    ]
}

/// A new source, at the end of those of its role.
fn spec(
    role: SyncDeviceRole,
    list: ListKind,
    query: Query,
    limit: Option<u32>,
) -> Option<SyncDeviceSourceSpec> {
    Some(SyncDeviceSourceSpec {
        source_id: idempotency_key().ok()?,
        role,
        list,
        query,
        unit: match list {
            ListKind::Songs => SyncDeviceUnit::Tracks,
            ListKind::Albums | ListKind::Artists => SyncDeviceUnit::Albums,
        },
        limit,
    })
}

/// Moves a source up or down among those of its role.
pub(super) fn moved(sources: &mut [SyncDeviceSourceSpec], id: Id, up: bool) {
    let Some(at) = sources.iter().position(|one| one.source_id == id) else {
        return;
    };
    let Some(role) = sources.get(at).map(|one| one.role) else {
        return;
    };
    let same = |one: &SyncDeviceSourceSpec| one.role == role;
    let other = if up {
        sources
            .get(..at)
            .and_then(|before| before.iter().rposition(same))
    } else {
        sources
            .get(at + 1..)
            .and_then(|after| after.iter().position(same))
            .map(|by| at + 1 + by)
    };
    if let Some(other) = other {
        sources.swap(at, other);
    }
}

/// Whether two formats make the same files. What is done above a CD's
/// quality is part of sending lossless music as it is, and of nothing else.
fn same_format(a: &SyncDeviceFormat, b: &SyncDeviceFormat) -> bool {
    a.lossless == b.lossless && (a.lossless != SyncDeviceLossless::AsIs || a.hi_res == b.hi_res)
}

/// A format in its menu: its name and what it would come to, whether it can
/// be chosen, and whether it is the one now. One that does not fit cannot
/// be, unless none does: a person may then still make what is cut the
/// smaller.
pub(super) fn offered(
    offers: &[SyncDeviceFormatOffer],
    now: Option<&SyncDeviceFormat>,
) -> Vec<(String, bool, bool)> {
    let any = offers.iter().any(|offer| offer.fits);
    offers
        .iter()
        .map(|offer| {
            let name = words::format(&offer.format);
            let size = words::size(offer.estimated_bytes);
            let text = if offer.fits {
                format!("{name} · {size}")
            } else {
                match offer.over_bytes {
                    Some(over) => format!("{name} · {size}, {} too much", words::size(over)),
                    None => format!("{name} · {size}, doesn’t fit"),
                }
            };
            let checked = now.is_some_and(|now| same_format(now, &offer.format));
            (text, offer.fits || !any, checked)
        })
        .collect()
}

impl DevicesPage {
    pub(super) fn music_view(
        &mut self,
        model: &Devices,
        open: &Open,
        detail: &SyncDeviceDetail,
        clock: &Clock,
        width: f32,
        cx: &Context<Self>,
    ) -> Div {
        let may_change = model.may_change();
        let mut view = div().flex().flex_col().gap(px(14.));
        if detail.device.kind == SyncDeviceKind::Folder {
            view = view.child(self.made_for(model, may_change, cx));
        }
        let sources = model.sources();
        let of = |role| {
            sources
                .iter()
                .filter(move |(spec, _)| spec.role == role)
                .collect::<Vec<_>>()
        };
        let rules = of(SyncDeviceRole::Rule);
        view = view.child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(heading("What goes on"))
                .child(label("in order, until it’s full"))
                .child(div().flex_1())
                .child(self.add_button(SyncDeviceRole::Rule, "Add", may_change, cx)),
        );
        if rules.is_empty() {
            let always = !of(SyncDeviceRole::Always).is_empty();
            view = view.child(
                div()
                    .debug_selector(|| "no-rules".into())
                    .text_size(px(13.))
                    .text_color(theme::dim())
                    .child(if always {
                        "No rules. Only what is always on it goes on."
                    } else {
                        "Nothing is chosen, so nothing goes on. Add a rule, an artist, an album or a track."
                    }),
            );
        }
        view = view.children(self.finder(SyncDeviceRole::Rule, width, cx));
        let mut list = div().flex().flex_col();
        for (at, (spec, read)) in rules.iter().enumerate() {
            list = list.child(self.source_row(
                open,
                spec,
                *read,
                Some((at, rules.len())),
                may_change,
                cx,
            ));
        }
        view = view.child(list);
        for (role, text, what) in [
            (
                SyncDeviceRole::Always,
                "Always",
                "on it before any rule, whatever else fits",
            ),
            (SyncDeviceRole::LeaveOut, "Leave out", "never on it"),
        ] {
            let rows = of(role);
            let mut section = div().mt(px(6.)).flex().flex_col().child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight(600.))
                            .child(text),
                    )
                    .child(label(what))
                    .child(div().flex_1())
                    .child(self.add_button(role, "Add", may_change, cx)),
            );
            section = section.children(self.finder(role, width, cx));
            for (spec, read) in rows {
                section = section.child(self.source_row(open, spec, *read, None, may_change, cx));
            }
            view = view.child(section);
        }
        view = view.child(self.already(open, detail, clock, cx));
        view.child(self.form(model, open, detail, may_change, cx))
    }

    fn made_for(&self, model: &Devices, may_change: bool, cx: &Context<Self>) -> Div {
        let now = model
            .settings()
            .and_then(|settings| settings.folder_purpose);
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(label("Made for"))
            .child(
                controls::pop_up(
                    "device-purpose",
                    now.map_or("Nothing in particular", words::purpose),
                    if now.is_some() { 138. } else { 190. },
                    cx.listener(move |page, event: &ClickEvent, window, cx| {
                        if !may_change {
                            return;
                        }
                        let entries = PURPOSES
                            .map(|(purpose, _)| {
                                let devices = page.devices.clone();
                                choice(
                                    words::purpose(purpose),
                                    now == Some(purpose),
                                    move |_, cx| {
                                        devices.update(cx, |devices, cx| {
                                            // It brings a format and a cover
                                            // size, which are then read.
                                            devices.set(
                                                cx,
                                                |settings| settings.folder_purpose = Some(purpose),
                                                |params| params.folder_purpose = Some(purpose),
                                            );
                                        });
                                    },
                                )
                            })
                            .into();
                        crate::menu::popup(
                            "device-purpose".to_owned(),
                            entries,
                            event.position(),
                            window,
                            cx,
                        );
                    }),
                )
                .when(!may_change, |control| control.opacity(theme::DISABLED)),
            )
            .child(label("which sets its format and covers to begin with"))
    }

    /// The button that adds a source of a role, from a menu.
    fn add_button(
        &self,
        role: SyncDeviceRole,
        text: &'static str,
        may_change: bool,
        cx: &Context<Self>,
    ) -> Button {
        let id = match role {
            SyncDeviceRole::Rule => "add-rule",
            SyncDeviceRole::Always => "add-always",
            SyncDeviceRole::LeaveOut => "add-leave-out",
        };
        Button::new(id, text, Role::Secondary)
            .icon("plus")
            .compact()
            .disabled(!may_change)
            .on_click(cx.listener(move |page, event: &ClickEvent, window, cx| {
                let entries = page.source_entries(role, cx);
                crate::menu::popup(id.to_owned(), entries, event.position(), window, cx);
            }))
    }

    /// What can be added as a source: something found by its name, or a rule.
    pub(super) fn source_entries(
        &self,
        role: SyncDeviceRole,
        cx: &Context<Self>,
    ) -> Vec<Option<Entry>> {
        let page = cx.entity().downgrade();
        let mut entries = vec![
            choice("Artist, Album or Track…", false, {
                let page = page.clone();
                move |window: &mut Window, cx: &mut gpui::App| {
                    let _ = page.update(cx, |page, cx| {
                        page.type_into(Typing::Find(role), "", window, cx);
                    });
                }
            }),
            Some(Entry::Separator),
        ];
        for (group, rules) in rules() {
            let items = rules
                .into_iter()
                .map(|rule| {
                    let devices = self.devices.clone();
                    choice(rule.text, false, move |_, cx| {
                        devices.update(cx, |devices, cx| {
                            add(devices, spec(role, rule.list, rule.query, rule.limit), cx);
                        });
                    })
                })
                .collect::<Vec<_>>();
            match group {
                // Everything is never left out.
                None if role == SyncDeviceRole::LeaveOut => {}
                None => entries.extend(items),
                Some(text) => entries.push(Some(Entry::Sub {
                    text: text.to_owned(),
                    items,
                })),
            }
        }
        entries
    }

    /// One source: its place, what it is, what it comes to, and what can be
    /// done with it.
    fn source_row(
        &self,
        open: &Open,
        spec: &SyncDeviceSourceSpec,
        read: Option<&SyncDeviceSource>,
        place: Option<(usize, usize)>,
        may_change: bool,
        cx: &Context<Self>,
    ) -> Div {
        let id = spec.source_id;
        let name = open.names.get(&id).map(String::as_str);
        let amount = read.map(|read| words::amount(&read.amount, spec.unit));
        let bytes = read
            .filter(|read| read.amount.bytes > 0)
            .map(|read| words::size(read.amount.bytes));
        let cut = read
            .map(|read| read.cut)
            .filter(|cut| cut.tracks > 0)
            .map(|cut| format!("{} don’t fit", words::amount(&cut, spec.unit)));
        let step = |up: bool| {
            let (name, can) = match place {
                Some((at, _)) if up => ("up", at > 0),
                Some((at, all)) => ("down", at + 1 < all),
                None => return None,
            };
            Some(
                icon_button(SharedString::from(format!("{name}-{id}")), name)
                    .enabled(may_change && can)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.devices.update(cx, |devices, cx| {
                            devices.set_sources(cx, |sources| moved(sources, id, up));
                        });
                    })),
            )
        };
        let kept = spec.clone();
        div()
            .debug_selector(|| "source-row".into())
            .flex()
            .items_center()
            .gap(px(12.))
            .min_h(px(38.))
            .children(place.map(|(at, _)| {
                div()
                    .flex_none()
                    .size(px(20.))
                    .rounded_full()
                    .bg(theme::fill())
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.))
                    .font_weight(FontWeight(600.))
                    .child((at + 1).to_string())
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.5))
                    .font_weight(FontWeight(550.))
                    .child(words::source(spec, name)),
            )
            .children(cut.map(|cut| {
                div()
                    .flex_none()
                    .text_size(px(12.5))
                    .text_color(theme::need_text())
                    .child(cut)
            }))
            .children(amount.map(|amount| {
                div()
                    .flex_none()
                    .text_size(px(12.5))
                    .text_color(theme::dim())
                    .child(amount)
            }))
            .child(
                div()
                    .flex_none()
                    .w(px(74.))
                    .text_right()
                    .text_size(px(13.))
                    .font_weight(FontWeight(550.))
                    .children(bytes),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .children(step(true))
                    .children(step(false))
                    .child(
                        icon_button(SharedString::from(format!("more-{id}")), "dots")
                            .enabled(may_change)
                            .on_click(cx.listener(move |page, event: &ClickEvent, window, cx| {
                                let entries = page.row_entries(&kept);
                                crate::menu::popup(
                                    format!("source-{id}"),
                                    entries,
                                    event.position(),
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        icon_button(SharedString::from(format!("remove-{id}")), "close")
                            .enabled(may_change)
                            .on_click(cx.listener(move |page, _, _, cx| {
                                page.devices.update(cx, |devices, cx| {
                                    devices.set_sources(cx, |sources| {
                                        sources.retain(|one| one.source_id != id);
                                    });
                                });
                            })),
                    ),
            )
    }

    /// What a source's dots offer.
    fn row_entries(&self, spec: &SyncDeviceSourceSpec) -> Vec<Option<Entry>> {
        let id = spec.source_id;
        let change = |text: String, checked: bool, to: fn(&mut SyncDeviceSourceSpec)| {
            let devices = self.devices.clone();
            choice(text, checked, move |_, cx| {
                devices.update(cx, |devices, cx| {
                    devices.set_sources(cx, |sources| {
                        if let Some(one) = sources.iter_mut().find(|one| one.source_id == id) {
                            to(one);
                        }
                    });
                });
            })
        };
        let limit = |limit: Option<u32>| {
            let devices = self.devices.clone();
            let text = limit.map_or_else(
                || "No Limit".to_owned(),
                |limit| format!("The First {}", crate::words::thousands(u64::from(limit))),
            );
            choice(text, spec.limit == limit, move |_, cx| {
                devices.update(cx, |devices, cx| {
                    devices.set_sources(cx, |sources| {
                        if let Some(one) = sources.iter_mut().find(|one| one.source_id == id) {
                            one.limit = limit;
                        }
                    });
                });
            })
        };
        let mut limits: Vec<Option<u32>> = vec![
            None,
            Some(25),
            Some(50),
            Some(100),
            Some(200),
            Some(500),
            Some(1_000),
        ];
        // One that was set otherwise is there too.
        if !limits.contains(&spec.limit) {
            limits.push(spec.limit);
        }
        vec![
            Some(Entry::Sub {
                text: "Take".to_owned(),
                items: vec![
                    change(
                        "Whole Albums".to_owned(),
                        spec.unit == SyncDeviceUnit::Albums,
                        |one| one.unit = SyncDeviceUnit::Albums,
                    ),
                    change(
                        "Tracks".to_owned(),
                        spec.unit == SyncDeviceUnit::Tracks,
                        |one| one.unit = SyncDeviceUnit::Tracks,
                    ),
                ],
            }),
            Some(Entry::Sub {
                text: "Limit".to_owned(),
                items: limits.into_iter().map(limit).collect(),
            }),
            Some(Entry::Separator),
            change(
                "In Order".to_owned(),
                spec.role == SyncDeviceRole::Rule,
                |one| one.role = SyncDeviceRole::Rule,
            ),
            change(
                "Always".to_owned(),
                spec.role == SyncDeviceRole::Always,
                |one| one.role = SyncDeviceRole::Always,
            ),
            change(
                "Leave Out".to_owned(),
                spec.role == SyncDeviceRole::LeaveOut,
                |one| one.role = SyncDeviceRole::LeaveOut,
            ),
        ]
    }

    // ------------------------------------------------------------- finding

    /// Looks for what is typed.
    pub(super) fn find(&mut self, text: String, cx: &mut Context<Self>) {
        if !matches!(self.typing, Some((_, Typing::Find(_)))) {
            return;
        }
        let text = text.trim().to_owned();
        if text.is_empty() {
            self.found = Found::default();
            cx.notify();
            return;
        }
        let Some(net) = self.devices.read(cx).net().cloned() else {
            return;
        };
        self.found.asking = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            let client = std::sync::Arc::clone(&net.client);
            let params = SearchParams {
                text: text.clone(),
                limit: Some(EACH),
            };
            let answer = net
                .rt()
                .spawn(async move { client.call::<LibrarySearch>(&params).await })
                .await;
            this.update(cx, |page, cx| {
                page.found.text = text;
                match answer {
                    Ok(Ok(results)) => {
                        page.found.hits = hits(results);
                        page.found.failed = None;
                    }
                    Ok(Err(error)) => page.found.failed = Some(words::refusal(&error)),
                    Err(error) => page.found.failed = Some(error.to_string()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    pub(super) fn add_first_found(&mut self, cx: &mut Context<Self>) {
        let (Some(hit), Some((_, Typing::Find(role)))) =
            (self.found.hits.first().cloned(), self.typing)
        else {
            return;
        };
        self.add_hit(&hit, role, cx);
    }

    fn add_hit(&mut self, hit: &Hit, role: SyncDeviceRole, cx: &mut Context<Self>) {
        let Some((id, _)) = self.typing else {
            return;
        };
        if !self.is_open(id, cx) {
            return self.stop_typing(cx);
        }
        let spec = spec(role, hit.list, query(Some(hit.is.clone()), None), None);
        self.devices.update(cx, |devices, cx| {
            if let Some(spec) = &spec {
                devices.named(spec.source_id, hit.name.clone());
            }
            add(devices, spec, cx);
        });
        self.stop_typing(cx);
    }

    /// The field that finds something to add, and what it found.
    fn finder(&self, role: SyncDeviceRole, width: f32, cx: &Context<Self>) -> Option<Div> {
        let field = self.field_for(Typing::Find(role), width.min(420.), cx)?;
        let found = &self.found;
        let none = !found.text.is_empty() && found.hits.is_empty() && found.failed.is_none();
        let rows = found.hits.iter().enumerate().map(|(at, hit)| {
            let kept = hit.clone();
            div()
                .id(("found", at))
                .debug_selector(move || format!("found-{at}"))
                .flex()
                .items_center()
                .gap(px(10.))
                .h(px(32.))
                .px(px(10.))
                .rounded(px(7.))
                .hover(theme::hovered)
                .active(theme::pressed)
                .on_click(cx.listener(move |page, _, _, cx| page.add_hit(&kept, role, cx)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.5))
                        .child(hit.name.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .max_w(px(180.))
                        .truncate()
                        .text_size(px(12.5))
                        .text_color(theme::dim())
                        .child(hit.about.clone()),
                )
        });
        Some(
            div()
                .my(px(6.))
                .w(px(width.min(420.)))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(field.flex_1())
                        .child(
                            icon_button("find-close", "close")
                                .on_click(cx.listener(|page, _, _, cx| page.stop_typing(cx))),
                        ),
                )
                .children(rows)
                .when(none, |list| {
                    list.child(
                        div()
                            .px(px(10.))
                            .py(px(6.))
                            .text_size(px(13.))
                            .text_color(theme::dim())
                            .child(format!("Nothing is called “{}”.", found.text)),
                    )
                })
                .children(found.failed.as_ref().map(|why| {
                    div()
                        .px(px(10.))
                        .py(px(6.))
                        .text_size(px(13.))
                        .text_color(theme::fail_text())
                        .child(why.clone())
                })),
        )
    }

    // -------------------------------------------------------- already on it

    /// The files on it that are not Ritornel's, which are left alone.
    fn already(
        &self,
        open: &Open,
        detail: &SyncDeviceDetail,
        clock: &Clock,
        cx: &Context<Self>,
    ) -> Div {
        let bytes = detail.room.as_ref().map(|room| room.now.unmanaged_bytes);
        let known = open
            .unmanaged
            .as_ref()
            .and_then(|pages| pages.read.as_ref())
            .map(|(total, _)| *total);
        let mut parts = Vec::new();
        parts.extend(known.map(|files| plural(files, "file")));
        parts.extend(
            bytes
                .filter(|bytes| *bytes > 0)
                .map(|bytes| format!("{} Ritornel didn’t write", words::size(bytes))),
        );
        let nothing = bytes == Some(0) && known.unwrap_or(0) == 0;
        let said = if nothing {
            "Nothing that isn’t Ritornel’s.".to_owned()
        } else if parts.is_empty() {
            "Files Ritornel didn’t write are left alone.".to_owned()
        } else {
            format!("{}, left alone", parts.join(" · "))
        };
        let reviewing = open.unmanaged.is_some();
        let mut section = div().mt(px(8.)).flex().flex_col().gap(px(8.)).child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight(600.))
                        .child("Already on it"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(13.))
                        .text_color(theme::dim())
                        .child(said),
                )
                .when(!nothing || reviewing, |line| {
                    line.child(
                        Button::new(
                            "review",
                            if reviewing { "Hide" } else { "Review" },
                            Role::Quiet,
                        )
                        .compact()
                        .on_click(cx.listener(|page, _, _, cx| {
                            page.devices.update(cx, |devices, cx| devices.review(cx));
                        })),
                    )
                }),
        );
        let Some(pages) = &open.unmanaged else {
            return section;
        };
        if let Some(problem) = &pages.problem {
            section = section.child(problem.notice(
                "Those files could not be listed.",
                cx.listener(|page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.read_unmanaged(cx));
                }),
            ));
        }
        let Some((total, files)) = &pages.read else {
            return section;
        };
        if files.is_empty() {
            return section.child(label("None."));
        }
        for file in files {
            let at = file.modified_ms.map(|at| when(at, clock));
            section = section.child(
                div()
                    .debug_selector(|| "unmanaged-file".into())
                    .flex()
                    .gap(px(12.))
                    .text_size(px(12.5))
                    .line_height(px(18.))
                    .child(div().flex_1().min_w_0().truncate().child(file.path.clone()))
                    .children(at.map(|at| div().flex_none().text_color(theme::dim()).child(at)))
                    .child(
                        div()
                            .flex_none()
                            .w(px(74.))
                            .text_right()
                            .text_color(theme::dim())
                            .child(words::size(file.bytes)),
                    ),
            );
        }
        let left = total.saturating_sub(files.len() as u64);
        if left > 0 {
            section = section.child(div().flex().child(
                more("more-unmanaged", left, "file").on_click(cx.listener(|page, _, _, cx| {
                    page.devices
                        .update(cx, |devices, cx| devices.more_unmanaged(cx));
                })),
            ));
        }
        section
    }

    // --------------------------------------------------------------- format

    fn form(
        &self,
        model: &Devices,
        open: &Open,
        detail: &SyncDeviceDetail,
        may_change: bool,
        cx: &Context<Self>,
    ) -> Div {
        let Some(settings) = model.settings() else {
            return div();
        };
        let format = settings.format;
        let as_is = format.lossless == SyncDeviceLossless::AsIs;
        let (cover, reserve, limit, full, id3v1) = (
            settings.cover_px,
            settings.reserve_bytes,
            settings.limit_bytes,
            settings.when_full,
            settings.id3v1,
        );
        let field = |text: &'static str, control: Div| {
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(label(text))
                .child(control)
        };
        let faded = |control: gpui::Stateful<Div>, enabled: bool| {
            div().child(control.when(!enabled, |control| control.opacity(theme::DISABLED)))
        };
        let formats = controls::pop_up(
            "device-format",
            if open.formats_reading() {
                "Working out sizes…".to_owned()
            } else {
                words::format(&format)
            },
            244.,
            cx.listener(move |page, event: &ClickEvent, window, cx| {
                if may_change {
                    page.open_formats(event.position(), window, cx);
                }
            }),
        )
        .debug_selector(|| "device-format".into());
        let hi_res = controls::pop_up(
            "device-hi-res",
            hi_res_words(format.hi_res),
            178.,
            cx.listener(move |page, event: &ClickEvent, window, cx| {
                if !may_change || !as_is {
                    return;
                }
                let entries = [SyncDeviceHiRes::AsIs, SyncDeviceHiRes::Cd]
                    .map(|hi_res| {
                        let devices = page.devices.clone();
                        choice(
                            hi_res_words(hi_res),
                            hi_res == format.hi_res,
                            move |_, cx| {
                                devices.update(cx, |devices, cx| {
                                    let format =
                                        ritornel_contract::SyncDeviceFormat { hi_res, ..format };
                                    set_format(devices, format, cx);
                                });
                            },
                        )
                    })
                    .into();
                crate::menu::popup(
                    "device-hi-res".to_owned(),
                    entries,
                    event.position(),
                    window,
                    cx,
                );
            }),
        );
        let mut sizes: Vec<Option<u32>> = vec![None];
        sizes.extend(detail.capabilities.cover_sizes.iter().copied().map(Some));
        if !sizes.contains(&cover) {
            sizes.push(cover);
        }
        let covers = controls::pop_up(
            "device-covers",
            words::cover(cover),
            156.,
            cx.listener(move |page, event: &ClickEvent, window, cx| {
                if !may_change {
                    return;
                }
                let entries = sizes
                    .iter()
                    .map(|size| {
                        let (devices, size) = (page.devices.clone(), *size);
                        choice(words::cover(size), size == cover, move |_, cx| {
                            devices.update(cx, |devices, cx| {
                                devices.set(
                                    cx,
                                    |settings| settings.cover_px = size,
                                    |params| params.cover_px = Some(size),
                                );
                            });
                        })
                    })
                    .collect();
                crate::menu::popup(
                    "device-covers".to_owned(),
                    entries,
                    event.position(),
                    window,
                    cx,
                );
            }),
        );
        let fulls = controls::pop_up(
            "device-full",
            words::when_full(full),
            146.,
            cx.listener(move |page, event: &ClickEvent, window, cx| {
                if !may_change {
                    return;
                }
                let entries = [SyncDeviceWhenFull::Ask, SyncDeviceWhenFull::Fill]
                    .map(|one| {
                        let devices = page.devices.clone();
                        choice(words::when_full(one), one == full, move |_, cx| {
                            devices.update(cx, |devices, cx| {
                                devices.set(
                                    cx,
                                    |settings| settings.when_full = one,
                                    |params| params.when_full = Some(one),
                                );
                            });
                        })
                    })
                    .into();
                crate::menu::popup(
                    "device-full".to_owned(),
                    entries,
                    event.position(),
                    window,
                    cx,
                );
            }),
        );
        let reserve = self.room_choice(
            Typing::Reserve,
            reserve,
            "1%, or 256 MB",
            &[GB / 2, GB, 5 * GB, 10 * GB, 20 * GB],
            may_change,
            cx,
        );
        let limit = (!detail.capabilities.removable).then(|| {
            self.room_choice(
                Typing::Limit,
                limit,
                "No limit",
                &[8 * GB, 16 * GB, 32 * GB, 64 * GB, 128 * GB, 256 * GB],
                may_change,
                cx,
            )
        });
        let id3 = (id3v1 || words::makes_mp3(&format)).then(|| {
            controls::toggle(
                "device-id3v1",
                "ID3v1 tags too, for older players",
                id3v1,
                may_change,
                cx.listener(move |page, _, _, cx| {
                    page.devices.update(cx, |devices, cx| {
                        devices.set(
                            cx,
                            |settings| settings.id3v1 = !id3v1,
                            |params| params.id3v1 = Some(!id3v1),
                        );
                    });
                }),
            )
            .text_size(px(13.))
        });
        let row = || div().flex().flex_wrap().gap_x(px(22.)).gap_y(px(14.));
        div()
            .mt(px(14.))
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(heading("Format"))
            .child(
                row()
                    .child(field("Lossless music", faded(formats, may_change)))
                    .child(field(
                        "Above CD quality",
                        faded(hi_res, may_change && as_is),
                    ))
                    .child(field("Covers", faded(covers, may_change))),
            )
            .children(id3.map(|toggle| div().flex().child(toggle)))
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme::dim())
                    .child("Music that’s already lossy is always sent as it is."),
            )
            .child(div().mt(px(8.)).child(heading("On the device")))
            .child(
                row()
                    .child(field("Keep free", reserve))
                    .children(limit.map(|limit| field("Use at most", limit)))
                    .child(field("When it doesn’t all fit", faded(fulls, may_change))),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme::dim())
                    .child(format!(
                        "Folders: {}",
                        words::layout(&detail.facts.layout, &detail.facts.music_root)
                    )),
            )
    }

    /// A size that is set from a few, or typed.
    fn room_choice(
        &self,
        typing: Typing,
        now: Option<u64>,
        none: &'static str,
        sizes: &[u64],
        may_change: bool,
        cx: &Context<Self>,
    ) -> Div {
        if let Some(field) = self.field_for(typing, 132., cx) {
            return div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(field)
                .child(label("GB"));
        }
        let said = move |bytes: Option<u64>| bytes.map_or_else(|| none.to_owned(), words::size);
        let mut offered: Vec<Option<u64>> = vec![None];
        offered.extend(sizes.iter().copied().map(Some));
        if !offered.contains(&now) {
            offered.push(now);
        }
        let id = if typing == Typing::Reserve {
            "device-reserve"
        } else {
            "device-limit"
        };
        div().child(
            controls::pop_up(
                id,
                said(now),
                142.,
                cx.listener(move |page, event: &ClickEvent, window, cx| {
                    if !may_change {
                        return;
                    }
                    let mut entries: Vec<Option<Entry>> = offered
                        .iter()
                        .map(|bytes| {
                            let (devices, bytes) = (page.devices.clone(), *bytes);
                            choice(said(bytes), bytes == now, move |_, cx| {
                                devices.update(cx, |devices, cx| {
                                    if typing == Typing::Reserve {
                                        set_reserve(devices, bytes, cx);
                                    } else {
                                        set_limit(devices, bytes, cx);
                                    }
                                });
                            })
                        })
                        .collect();
                    entries.push(Some(Entry::Separator));
                    let this = cx.entity().downgrade();
                    entries.push(choice("Other…", false, move |window, cx| {
                        let text = now.map_or_else(String::new, |bytes| {
                            (bytes as f64 / GB as f64).to_string()
                        });
                        let _ = this.update(cx, |page, cx| {
                            page.type_into(typing, text, window, cx);
                        });
                    }));
                    crate::menu::popup(id.to_owned(), entries, event.position(), window, cx);
                }),
            )
            .when(!may_change, |control| control.opacity(theme::DISABLED)),
        )
    }

    /// Reads the sizes in each format, then opens their menu. The server
    /// makes a plan for each, so they are not read before.
    pub(super) fn open_formats(&self, at: Point<Pixels>, window: &Window, cx: &mut Context<Self>) {
        let handle = window.window_handle();
        let devices = self.devices.clone();
        self.devices.update(cx, |model, cx| {
            let now = model.settings().map(|settings| settings.format);
            model.read_formats(cx, move |offers, cx: &mut AsyncApp| {
                let entries: Vec<Option<Entry>> = offered(&offers, now.as_ref())
                    .into_iter()
                    .zip(&offers)
                    .map(|((text, enabled, checked), offer)| {
                        let (devices, format) = (devices.clone(), offer.format);
                        Some(Entry::Action {
                            text,
                            enabled,
                            checked,
                            run: Box::new(move |_, cx| {
                                devices.update(cx, |devices, cx| set_format(devices, format, cx));
                            }),
                        })
                    })
                    .collect();
                let _ = handle.update(cx, |_, window, cx| {
                    crate::menu::popup("device-format".to_owned(), entries, at, window, cx);
                });
            });
        });
    }
}

fn set_format(
    devices: &mut Devices,
    format: ritornel_contract::SyncDeviceFormat,
    cx: &mut Context<Devices>,
) {
    devices.set(
        cx,
        |settings| settings.format = format,
        |params| params.format = Some(format),
    );
}

fn hi_res_words(hi_res: SyncDeviceHiRes) -> &'static str {
    match hi_res {
        SyncDeviceHiRes::AsIs => "As it is",
        SyncDeviceHiRes::Cd => "16-bit 44.1 kHz",
    }
}

/// Adds a source after those of its role.
fn add(devices: &mut Devices, spec: Option<SyncDeviceSourceSpec>, cx: &mut Context<Devices>) {
    if let Some(spec) = spec {
        devices.set_sources(cx, |sources| sources.push(spec));
    }
}

/// What was found, the best kind first: artists, albums, then tracks.
fn hits(results: SearchResults) -> Vec<Hit> {
    let mut artists: Vec<Hit> = results
        .artists
        .into_iter()
        .filter_map(|row| {
            Some(Hit {
                name: row.name?,
                about: "Artist".to_owned(),
                list: ListKind::Albums,
                is: Predicate::Artists {
                    artist_ids: vec![row.artist_id],
                },
            })
        })
        .collect();
    let mut albums: Vec<Hit> = results
        .albums
        .into_iter()
        .filter_map(|tile| {
            let by = tile.artist_credit.map(|credit| credit.text);
            let album: AlbumRef = tile.album;
            Some(Hit {
                name: tile.title?,
                about: by.map_or_else(|| "Album".to_owned(), |by| format!("Album · {by}")),
                list: ListKind::Albums,
                is: Predicate::Albums {
                    albums: vec![album],
                },
            })
        })
        .collect();
    let mut songs: Vec<Hit> = results
        .songs
        .into_iter()
        .filter_map(|found| {
            let by = found.song.artist_credit.map(|credit| credit.text);
            Some(Hit {
                name: found.song.title?,
                about: by.map_or_else(|| "Track".to_owned(), |by| format!("Track · {by}")),
                list: ListKind::Songs,
                is: Predicate::Tracks {
                    appearance_ids: vec![found.song.appearance_id],
                },
            })
        })
        .collect();
    let mut hits = Vec::new();
    match results.top {
        Some(ListKind::Albums) => {
            hits.append(&mut albums);
            hits.append(&mut artists);
            hits.append(&mut songs);
        }
        Some(ListKind::Songs) => {
            hits.append(&mut songs);
            hits.append(&mut artists);
            hits.append(&mut albums);
        }
        _ => {
            hits.append(&mut artists);
            hits.append(&mut albums);
            hits.append(&mut songs);
        }
    }
    hits
}
