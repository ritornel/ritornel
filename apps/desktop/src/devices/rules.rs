//! Rules, of a device's page: what goes on it, in order, with what they
//! come to together, and under them the form the music is sent in and how
//! the device's room is used.

use std::time::Duration;

use gpui::{
    Bounds, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Pixels, SharedString, StatefulInteractiveElement, Styled, Task, Window, div, px,
};
use ritornel_client::idempotency_key;
use ritornel_contract::methods::LibrarySearch;
use ritornel_contract::{
    AlbumRef, DeviceDetail, DeviceFormat, DeviceFormatOffer, DeviceKind, DeviceOnLibraryChange,
    DeviceRole, DeviceUnit, DeviceWhenFull, FILTER_VERSION, Filter, Id, ListKind, OpenValue, Patch,
    Predicate, Query, RecordType, SearchParams, SearchResults, Sort, SortKey, SyncPlan,
    SyncRuleSpec,
};
use ritornel_ui::InteractiveExt as _;

use super::model::{Devices, Open, ShownRule, View};
use super::rows::{self, Row};
use super::{DevicesPage, PURPOSES, Typing, choice, heading, label, setting_entries, words};
use crate::button::{Button, Role, icon_button};
use crate::controls::Select;
use crate::menu::{self, Entry};
use crate::theme;
use crate::words::plural;

/// How long typing pauses before the library is asked.
const SETTLE: Duration = Duration::from_millis(80);
/// How many of each kind are found.
const EACH: u32 = 4;

const MB: u64 = 1_000_000;
const GB: u64 = 1_000_000_000;
const TB: u64 = 1_000_000_000_000;

/// What was found of what is typed, to be added.
#[derive(Default)]
pub(super) struct Found {
    hits: Vec<Hit>,
    failed: Option<String>,
    /// What the hits are for.
    text: String,
    /// Whether the first is added once what is typed is answered.
    adds_first: bool,
    /// The search for what is typed, until it is answered.
    pub(super) asking: Option<Task<()>>,
}

#[derive(Clone)]
struct Hit {
    name: String,
    about: String,
    list: ListKind,
    is: Predicate,
}

/// A size as typed: accepts `MB`, `GB`, `TB`, or a bare number in gigabytes.
pub(super) fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim().to_lowercase();
    let (number, unit) = if let Some(rest) = text.strip_suffix("tb") {
        (rest.trim(), TB as f64)
    } else if let Some(rest) = text.strip_suffix("gb") {
        (rest.trim(), GB as f64)
    } else if let Some(rest) = text.strip_suffix("mb") {
        (rest.trim(), MB as f64)
    } else {
        (text.as_str(), GB as f64)
    };
    let value: f64 = number.replace(',', ".").parse().ok()?;
    let bytes = value * unit;
    (1. ..1e15).contains(&bytes).then_some(bytes as u64)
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
    const RECENCY: [(&str, u32); 3] = [
        ("In the Last 30 Days", 30),
        ("In the Last 3 Months", 90),
        ("In the Last Year", 365),
    ];
    let make = |list, text, is, sort, limit| Rule {
        text,
        list,
        query: query(is, sort),
        limit,
    };
    let albums = |text, is, sort, limit| make(ListKind::Albums, text, is, sort, limit);
    let songs = |text, is, sort, limit| make(ListKind::Tracks, text, is, sort, limit);
    vec![
        (None, vec![albums("Everything", None, None, None)]),
        (
            Some("Rated"),
            [
                ("★★★★★", 100),
                ("★★★★ or Higher", 80),
                ("★★★ or Higher", 60),
            ]
            .into_iter()
            .map(|(text, rating)| songs(text, Some(Predicate::RatedAtLeast { rating }), None, None))
            .collect(),
        ),
        (
            Some("Added"),
            RECENCY
                .into_iter()
                .map(|(text, days)| {
                    albums(
                        text,
                        Some(Predicate::AddedWithin { days }),
                        Some(SortKey::Added),
                        None,
                    )
                })
                .collect(),
        ),
        (
            Some("Played"),
            RECENCY
                .into_iter()
                .map(|(text, days)| {
                    albums(
                        text,
                        Some(Predicate::PlayedWithin { days }),
                        Some(SortKey::Plays),
                        None,
                    )
                })
                .collect(),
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
            [
                ("Albums", RecordType::Album),
                ("EPs", RecordType::Ep),
                ("Singles", RecordType::Single),
                ("Broadcasts", RecordType::Broadcast),
            ]
            .into_iter()
            .map(|(text, kind)| albums(text, Some(Predicate::OfKind { kind }), None, None))
            .collect(),
        ),
    ]
}

/// A new rule, at the end of those of its role.
fn spec(
    role: DeviceRole,
    list: ListKind,
    query: Query,
    limit: Option<u32>,
) -> Option<SyncRuleSpec> {
    let unit = match list {
        ListKind::Tracks => DeviceUnit::Tracks,
        ListKind::Albums | ListKind::Artists => DeviceUnit::Albums,
        ListKind::Unrecognized(_) => return None,
    };
    Some(SyncRuleSpec {
        sync_rule_id: (idempotency_key().ok()?).into(),
        role,
        list,
        query,
        unit,
        limit,
    })
}

/// Moves a rule up or down among those of its role.
pub(super) fn moved(rules: &mut [SyncRuleSpec], id: Id, up: bool) {
    let Some(at) = rules.iter().position(|one| one.sync_rule_id == id.into()) else {
        return;
    };
    let Some(role) = rules.get(at).map(|one| one.role) else {
        return;
    };
    let same = |one: &SyncRuleSpec| one.role == role;
    let other = if up {
        rules
            .get(..at)
            .and_then(|before| before.iter().rposition(same))
    } else {
        rules
            .get(at + 1..)
            .and_then(|after| after.iter().position(same))
            .map(|by| at + 1 + by)
    };
    if let Some(other) = other {
        rules.swap(at, other);
    }
}

fn offer_label(name: impl std::fmt::Display, offer: &DeviceFormatOffer) -> String {
    let size = words::size(offer.estimated_bytes);
    if offer.fits {
        format!("{name} · {size}")
    } else {
        match offer.over_bytes {
            Some(over) => format!("{name} · {size}, {} too much", words::size(over)),
            None => format!("{name} · {size}, doesn’t fit"),
        }
    }
}

/// A format in its menu: the format, its name and what it would come to,
/// whether it can be chosen, and whether it is the one now. One that does
/// not fit cannot be, unless none does: a person may then still make what is
/// cut the smaller. One a newer hub offers that this version cannot read is
/// left out.
pub(super) fn offered(
    offers: &[DeviceFormatOffer],
    now: Option<&OpenValue<DeviceFormat>>,
) -> Vec<(DeviceFormat, String, bool, bool)> {
    let readable: Vec<_> = offers
        .iter()
        .filter_map(|offer| Some((*offer.format.known()?, offer)))
        .collect();
    let any = readable.iter().any(|(_, offer)| offer.fits);
    readable
        .into_iter()
        .map(|(format, offer)| {
            let text = offer_label(words::format(&format), offer);
            let checked = now.and_then(OpenValue::known) == Some(&format);
            (format, text, offer.fits || !any, checked)
        })
        .collect()
}

impl DevicesPage {
    pub(super) fn rules_view(
        &mut self,
        model: &Devices,
        open: &Open,
        detail: &DeviceDetail,
        width: f32,
        cx: &Context<Self>,
    ) -> Div {
        let may_change = model.may_change();
        // The rules are sent whole, so none is changed over one this version
        // cannot read.
        let may_change_rules = may_change && model.rules_readable();
        let mut view = div().flex().flex_col();
        let all_rules = model.rules();
        // One whose role this version does not know is shown in order.
        let of = |role| {
            all_rules
                .iter()
                .filter(move |rule| rule.role().unwrap_or(DeviceRole::InOrder) == role)
                .collect::<Vec<_>>()
        };
        let in_order = of(DeviceRole::InOrder);
        let always = of(DeviceRole::Always);
        let said = if !in_order.is_empty() {
            "In order, until the device is full"
        } else if !always.is_empty() {
            "No rules. Only what is always included goes on."
        } else {
            "No rules yet. Add a rule, an artist, an album or a track."
        };
        view = view.child(ritornel_ui::reveal_focus(
            rows::bar()
                .child(label(said).debug_selector(|| "rules-said".into()))
                .child(div().flex_1())
                .child(self.add_button(
                    DeviceRole::InOrder,
                    "Add",
                    Role::Secondary,
                    may_change_rules,
                    cx,
                )),
        ));
        if may_change && !may_change_rules {
            view = view.child(
                rows::line("Rules can’t be changed here until the app is updated.")
                    .debug_selector(|| "rules-locked".into()),
            );
        }
        if may_change_rules {
            view = view.children(self.finder(DeviceRole::InOrder, width, cx));
        }
        for (at, rule) in in_order.iter().enumerate() {
            let place = Some((at, in_order.len()));
            view = view.child(self.rule_row(open, rule, place, may_change_rules, cx));
        }
        // A role with nothing in it is a quiet button to add to it.
        let mut empty = Vec::new();
        for (role, text, what) in [
            (
                DeviceRole::Always,
                "Always include",
                "first, whatever else fits",
            ),
            (DeviceRole::Exclude, "Exclude", "never on it"),
        ] {
            let rows = of(role);
            let typing = if may_change_rules {
                self.finder(role, width, cx)
            } else {
                None
            };
            if rows.is_empty() && typing.is_none() {
                empty.push(self.add_button(role, text, Role::Quiet, may_change_rules, cx));
                continue;
            }
            view = view.child(ritornel_ui::reveal_focus(
                div()
                    .mt(px(14.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .min_h(px(30.))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight(600.))
                            .child(text),
                    )
                    .child(label(what))
                    .child(div().flex_1())
                    .child(self.add_button(role, "Add", Role::Secondary, may_change_rules, cx)),
            ));
            view = view.children(typing);
            for rule in rows {
                view = view.child(self.rule_row(open, rule, None, may_change_rules, cx));
            }
        }
        if !empty.is_empty() && !all_rules.is_empty() {
            view = view.child(
                div()
                    .mt(px(8.))
                    .ml(px(-rows::REACH))
                    .flex()
                    .gap(px(2.))
                    .children(empty),
            );
        }
        if let Some(plan) = detail.plan.as_ref().filter(|_| !all_rules.is_empty()) {
            // What the rules now come to is listed on Changes, one click
            // from here. While a sync runs it is the run's to say.
            let changes = super::changes::all(&plan.counts);
            let review = (changes > 0 && open.running().is_none()).then(|| {
                Button::new(
                    "review-changes",
                    format!("Review {} →", plural(changes, "change")),
                    Role::Quiet,
                )
                .compact()
                .on_click(cx.listener(|page, _, _, cx| page.show(View::Changes, cx)))
            });
            view = view.child(wanted(plan, review));
        }
        view.child(self.form(model, open, detail, may_change, cx))
    }

    /// The button that adds a rule of a role, from a menu.
    fn add_button(
        &self,
        role: DeviceRole,
        text: &'static str,
        look: Role,
        may_change: bool,
        cx: &Context<Self>,
    ) -> Button {
        let id = match role {
            DeviceRole::InOrder => "add-rule",
            DeviceRole::Always => "add-always",
            DeviceRole::Exclude => "add-exclude",
        };
        Button::new(id, text, look)
            .icon("plus")
            .compact()
            .disabled(!may_change)
            .on_click(self.popup_click(id, move |page, cx| page.rule_entries(role, cx), cx))
    }

    /// What can be added as a rule: something found by its name, or a built-in rule.
    pub(super) fn rule_entries(&self, role: DeviceRole, cx: &Context<Self>) -> Vec<Option<Entry>> {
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
                // Everything is never excluded.
                None if role == DeviceRole::Exclude => {}
                None => entries.extend(items),
                Some(text) => entries.push(Some(Entry::Sub {
                    text: text.to_owned(),
                    items,
                })),
            }
        }
        entries
    }

    /// One rule: its place, what it is, what it comes to, and what can be
    /// done with it. One this version cannot read is only its place.
    fn rule_row(
        &self,
        open: &Open,
        rule: &ShownRule<'_>,
        place: Option<(usize, usize)>,
        may_change: bool,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let ShownRule::Read(spec, read) = rule else {
            return numbered(Row::new(words::UNREADABLE_RULE), place)
                .draw()
                .debug_selector(|| "rule-unreadable".into())
                .into_any_element();
        };
        let read = *read;
        let id = spec.sync_rule_id;
        let name = open.names.get(&Id::from(id)).map(String::as_str);
        let amount = read.map(|read| words::amount(&read.amount, spec.unit));
        let bytes = read
            .filter(|read| read.amount.bytes > 0)
            .map(|read| words::size(read.amount.bytes));
        let cut = read
            .map(|read| read.cut)
            .filter(|cut| cut.tracks > 0)
            .map(|cut| words::doesnt_fit(&cut, spec.unit));
        let step = |up: bool| {
            let (name, can) = match place {
                // One rule alone has no order to change.
                Some((_, 1)) | None => return None,
                Some((at, _)) if up => ("up", at > 0),
                Some((at, all)) => ("down", at + 1 < all),
            };
            let label = if up { "Move rule up" } else { "Move rule down" };
            let key: SharedString = format!("{name}-{id}").into();
            Some(
                icon_button(key, name, label)
                    .disabled(!(may_change && can))
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.devices.update(cx, |devices, cx| {
                            devices.set_rules(cx, |rules| moved(rules, id.into(), up));
                        });
                    })),
            )
        };
        let kept = spec.clone();
        let more_id: SharedString = format!("more-{id}").into();
        let dots = icon_button(more_id, "dots", "Rule actions")
            .disabled(!may_change)
            .on_click(self.popup_click(
                format!("rule-{id}"),
                move |page, _| page.row_entries(&kept),
                cx,
            ));
        let row = Row::new(words::rule(spec, name))
            .sub(amount)
            .in_pill_column(div().flex().children(step(true)).children(step(false)))
            .size(bytes.unwrap_or_default())
            .end(dots, DOTS);
        let row = numbered(row, place);
        ritornel_ui::reveal_focus(
            match cut {
                Some(cut) => {
                    row.about_with(div().truncate().text_color(theme::need_text()).child(cut))
                }
                None => row,
            }
            .draw()
            .debug_selector(|| "rule-row".into()),
        )
        .into_any_element()
    }

    /// What a rule's dots offer.
    pub(super) fn row_entries(&self, spec: &SyncRuleSpec) -> Vec<Option<Entry>> {
        let id = spec.sync_rule_id;
        let change = |text: String, checked: bool, to: Box<dyn Fn(&mut SyncRuleSpec)>| {
            let devices = self.devices.clone();
            choice(text, checked, move |_, cx| {
                devices.update(cx, |devices, cx| {
                    devices.set_rules(cx, |rules| {
                        if let Some(one) = rules.iter_mut().find(|one| one.sync_rule_id == id) {
                            to(one);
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
        let mut entries = Vec::new();
        // Exclude rules omit Take (whole albums vs tracks), while keeping
        // Limit so limited rules (such as Most Played → 50 Albums) stay
        // bounded and editable when moved to Exclude.
        if spec.role != DeviceRole::Exclude {
            entries.push(Some(Entry::Sub {
                text: "Take".to_owned(),
                items: [
                    ("Whole Albums", DeviceUnit::Albums),
                    ("Tracks", DeviceUnit::Tracks),
                ]
                .into_iter()
                .map(|(text, unit)| {
                    change(
                        text.to_owned(),
                        spec.unit == unit,
                        Box::new(move |one| one.unit = unit),
                    )
                })
                .collect(),
            }));
        }
        entries.push(Some(Entry::Sub {
            text: "Limit".to_owned(),
            items: limits
                .into_iter()
                .map(|limit| {
                    let text = limit.map_or_else(
                        || "No Limit".to_owned(),
                        |limit| format!("The First {}", crate::words::thousands(u64::from(limit))),
                    );
                    change(
                        text,
                        spec.limit == limit,
                        Box::new(move |one| one.limit = limit),
                    )
                })
                .collect(),
        }));
        entries.push(Some(Entry::Separator));
        for (text, role) in [
            ("Include in Order", DeviceRole::InOrder),
            ("Always Include", DeviceRole::Always),
            ("Exclude", DeviceRole::Exclude),
        ] {
            entries.push(change(
                text.to_owned(),
                spec.role == role,
                Box::new(move |one| one.role = role),
            ));
        }
        entries.push(Some(Entry::Separator));
        entries.push(choice("Remove", false, {
            let devices = self.devices.clone();
            move |_, cx| {
                devices.update(cx, |devices, cx| {
                    devices.set_rules(cx, |rules| {
                        rules.retain(|one| one.sync_rule_id != id);
                    });
                });
            }
        }));
        entries
    }

    // ------------------------------------------------------------- finding

    /// Looks for what is typed.
    pub(super) fn find(&mut self, text: String, cx: &mut Context<Self>) {
        if !matches!(self.typing, Some((_, Typing::Find(_)))) {
            return;
        }
        let text = text.trim().to_owned();
        let net = self.devices.read(cx).net().cloned();
        let Some(net) = net.filter(|_| !text.is_empty()) else {
            self.found = Found::default();
            cx.notify();
            return;
        };
        self.found.adds_first = false;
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
                page.found.asking = None;
                page.found.text = text;
                page.found.hits.clear();
                page.found.failed = None;
                match answer {
                    Ok(Ok(results)) => page.found.hits = hits(results),
                    Ok(Err(error)) => page.found.failed = Some(words::refusal(&error)),
                    Err(error) => page.found.failed = Some(error.to_string()),
                }
                // Not while more is being composed, which says nothing until it is committed.
                let is_all = page.field.read(cx).text().trim() == page.found.text;
                if std::mem::take(&mut page.found.adds_first) && is_all {
                    page.add_first_found(cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Looks again in a session that has just begun, and forgets what the last one found.
    pub(super) fn find_again(&mut self, cx: &mut Context<Self>) {
        let text = self.field.read(cx).committed_text().to_string();
        self.find(text, cx);
    }

    /// Adds the first of what is found for the text as it is now, once that is known.
    pub(super) fn add_first_found(&mut self, cx: &mut Context<Self>) {
        self.found.adds_first = self.found.asking.is_some();
        if self.found.adds_first {
            self.found.hits.clear();
            cx.notify();
            return;
        }
        let (Some(hit), Some((_, Typing::Find(role)))) =
            (self.found.hits.first().cloned(), self.typing)
        else {
            return;
        };
        self.add_hit(&hit, role, cx);
    }

    fn add_hit(&mut self, hit: &Hit, role: DeviceRole, cx: &mut Context<Self>) {
        let Some((id, _)) = self.typing else {
            return;
        };
        if !self.is_open(id, cx) {
            return self.stop_typing(cx);
        }
        let spec = spec(
            role,
            hit.list.clone(),
            query(Some(hit.is.clone()), None),
            None,
        );
        self.devices.update(cx, |devices, cx| {
            if let Some(spec) = &spec {
                devices.named(spec.sync_rule_id.into(), hit.name.clone());
            }
            add(devices, spec, cx);
        });
        self.stop_typing(cx);
    }

    /// The field that finds something to add, and what it found.
    fn finder(&self, role: DeviceRole, width: f32, cx: &Context<Self>) -> Option<Div> {
        let field = self.field_for(Typing::Find(role), width.min(420.), cx)?;
        let found = &self.found;
        let none = !found.text.is_empty() && found.hits.is_empty() && found.failed.is_none();
        let rows = found.hits.iter().enumerate().map(|(at, hit)| {
            let kept = hit.clone();
            ritornel_ui::reveal_focus(
                div()
                    // By what it is, so that a press is not taken over by what replaces it.
                    .id(SharedString::from(format!("found-{:?}", hit.is)))
                    .debug_selector(move || format!("found-{at}"))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .h(px(32.))
                    .px(px(10.))
                    .rounded(px(7.))
                    .keyboard_button(hit.name.clone(), theme::focus_ring())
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
                    ),
            )
        });
        let note = match (&found.failed, none) {
            _ if found.adds_first => Some(("Searching…".to_owned(), theme::dim())),
            (Some(why), _) => Some((why.clone(), theme::fail_text())),
            (None, true) => Some((format!("Nothing is called “{}”.", found.text), theme::dim())),
            (None, false) => None,
        };
        Some(
            div()
                .mb(px(6.))
                .w(px(width.min(420.)))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(ritornel_ui::reveal_focus(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(field.flex_1())
                        .child(
                            icon_button("find-close", "close", "Close search")
                                .on_click(cx.listener(|page, _, _, cx| page.stop_typing(cx))),
                        ),
                ))
                .children(rows)
                .children(note.map(|(text, color)| {
                    div()
                        .px(px(10.))
                        .py(px(6.))
                        .text_size(px(13.))
                        .text_color(color)
                        .child(text)
                })),
        )
    }

    // --------------------------------------------------------------- format

    /// The form the music is sent in and how the device's room is used: set
    /// once, and so under the rules, which they decide the size of.
    fn form(
        &self,
        model: &Devices,
        open: &Open,
        detail: &DeviceDetail,
        may_change: bool,
        cx: &Context<Self>,
    ) -> Div {
        let Some(settings) = model.settings() else {
            return div();
        };
        let id = open.id;
        let format = settings.format.clone();
        let cover = settings.cover_px;
        let full = settings.when_full;
        let id3v1 = settings.id3v1;
        let purpose = settings.folder_purpose;
        fn field(text: &'static str, control: impl IntoElement) -> gpui::AnyElement {
            ritornel_ui::reveal_focus(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(label(text))
                    .child(control),
            )
            .into_any_element()
        }
        let formats = Select::new(
            "device-format",
            if open.formats_awaited() {
                "Working out sizes…".to_owned()
            } else {
                words::open_format(&format)
            },
            244.,
        )
        .track_bounds(self.select_bounds("device-format"))
        .expanded(menu::is_open("device-format", cx))
        .disabled(!may_change)
        .on_open(
            cx.listener(move |page, bounds: &Bounds<Pixels>, window, cx| {
                page.reveal_and_open(
                    "device-format",
                    *bounds,
                    window,
                    cx,
                    move |page, fresh, window, cx| page.open_formats(id, fresh, window, cx),
                );
            }),
        );
        let mut sizes: Vec<Option<u32>> = vec![None];
        sizes.extend(detail.capabilities.cover_sizes.iter().copied().map(Some));
        if !sizes.contains(&cover) {
            sizes.push(cover);
        }
        let embedded_art = detail.capabilities.embedded_cover;
        let covers = self.select_button(
            "device-covers",
            words::cover(cover, embedded_art),
            172.,
            may_change,
            move |page, _| {
                setting_entries(
                    &page.devices,
                    &sizes,
                    Some(cover),
                    true,
                    |size| words::cover(size, embedded_art),
                    move |d, v, cx| {
                        d.set_on(
                            id,
                            cx,
                            |s| s.cover_px = v,
                            |p| p.cover_px = Patch::from_option(v),
                        )
                    },
                )
            },
            cx,
        );
        let fulls = self.select_button(
            "device-full",
            words::when_full(full),
            146.,
            may_change,
            move |page, _| when_full_entries(&page.devices, id, full),
            cx,
        );
        let reserve = self.room_choice(id, Typing::Reserve, settings.reserve_bytes, may_change, cx);
        let limit = (!detail.capabilities.removable)
            .then(|| self.room_choice(id, Typing::Limit, settings.limit_bytes, may_change, cx));
        // A folder that is always here is synced as the library changes.
        let on_change = settings.on_library_change.map(|now| {
            self.select_button(
                "device-on-change",
                words::on_library_change(now),
                112.,
                may_change,
                move |page, _| {
                    setting_entries(
                        &page.devices,
                        &[DeviceOnLibraryChange::Nothing, DeviceOnLibraryChange::Sync],
                        Some(now),
                        true,
                        |one| words::on_library_change(one).to_owned(),
                        move |d, v, cx| {
                            d.set_on(
                                id,
                                cx,
                                |s| s.on_library_change = Some(v),
                                |p| p.on_library_change = Some(v),
                            );
                        },
                    )
                },
                cx,
            )
        });
        // What a folder is made for sets its format and covers to begin
        // with, so it is chosen beside them.
        let made_for = (detail.device.kind == DeviceKind::Folder).then(|| {
            self.select_button(
                "device-purpose",
                purpose.map_or("Nothing in particular", words::purpose),
                if purpose.is_some() { 138. } else { 190. },
                may_change,
                move |page, _| {
                    let mut entries = vec![
                        super::menu_note("Also sets format and album art"),
                        Some(Entry::Separator),
                    ];
                    let options = PURPOSES.map(|(one, _)| one);
                    entries.extend(setting_entries(
                        &page.devices,
                        &options,
                        purpose,
                        true,
                        |one| words::purpose(one).to_owned(),
                        move |d, v, cx| {
                            d.set_on(
                                id,
                                cx,
                                |s| s.folder_purpose = Some(v),
                                |p| p.folder_purpose = Some(v),
                            );
                        },
                    ));
                    entries
                },
                cx,
            )
        });
        let mp3 = format.known().is_some_and(words::makes_mp3);
        let id3 = (detail.capabilities.id3v1 && (id3v1 || mp3)).then(|| {
            self.setting_toggle(
                "device-id3v1",
                "ID3v1 tags too, for older players",
                id3v1,
                may_change,
                move |d, cx| {
                    d.set_on(id, cx, |s| s.id3v1 = !id3v1, |p| p.id3v1 = Some(!id3v1));
                },
                cx,
            )
            .text_size(px(13.))
        });
        let row = || {
            div()
                .flex()
                .flex_wrap()
                .items_end()
                .gap_x(px(22.))
                .gap_y(px(14.))
        };
        div()
            .debug_selector(|| "format-and-storage".into())
            .mt(px(26.))
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(10.))
                    .child(heading("Format and storage"))
                    .child(label("Lossy music is always sent as it is")),
            )
            .child(
                row()
                    .children(made_for.map(|c| field("Made for", c)))
                    .child(field("Format", formats))
                    .child(field("Album art", covers))
                    .children(id3.map(|toggle| {
                        ritornel_ui::reveal_focus(
                            div().h(px(30.)).flex().items_center().child(toggle),
                        )
                    })),
            )
            .child(
                row()
                    .child(field("Keep free", reserve))
                    .children(limit.map(|c| field("Limit", c)))
                    .child(field("When space runs out", fulls))
                    .children(on_change.map(|c| field("When library changes", c))),
            )
    }

    /// A size that is set from a few, or typed.
    fn room_choice(
        &self,
        id: Id,
        typing: Typing,
        now: Option<u64>,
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
        let (control_id, none, sizes): (&'static str, &'static str, &[u64]) =
            if typing == Typing::Reserve {
                (
                    "device-reserve",
                    "1%, or 256 MB",
                    &[GB / 2, GB, 5 * GB, 10 * GB, 20 * GB],
                )
            } else {
                (
                    "device-limit",
                    "No limit",
                    &[8 * GB, 16 * GB, 32 * GB, 64 * GB, 128 * GB, 256 * GB],
                )
            };
        let said = move |bytes: Option<u64>| bytes.map_or_else(|| none.to_owned(), words::size);
        let mut offered: Vec<Option<u64>> = vec![None];
        offered.extend(sizes.iter().copied().map(Some));
        if !offered.contains(&now) {
            offered.push(now);
        }
        div().child(self.select_button(
            control_id,
            said(now),
            142.,
            may_change,
            move |page, cx| {
                let mut entries = setting_entries(
                    &page.devices,
                    &offered,
                    Some(now),
                    true,
                    said,
                    move |d, v, cx| d.set_room_bound(id, typing == Typing::Reserve, v, cx),
                );
                entries.push(Some(Entry::Separator));
                let this = cx.entity().downgrade();
                entries.push(choice("Other…", false, move |window, cx| {
                    let text = now
                        .map_or_else(String::new, |bytes| (bytes as f64 / GB as f64).to_string());
                    let _ = this.update(cx, |page, cx| {
                        if page.is_open(id, cx) {
                            page.type_into(typing, text, window, cx);
                        }
                    });
                }));
                entries
            },
            cx,
        ))
    }

    /// Opens the menu of formats, each with what it would come to: at once
    /// where the sizes were read ahead, and otherwise once they are.
    pub(super) fn open_formats(
        &self,
        id: Id,
        bounds: Bounds<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_open(id, cx) {
            return;
        }
        let handle = window.window_handle();
        let devices = self.devices.clone();
        self.devices.update(cx, |model, cx| {
            model.with_formats(cx, move |offers, cx| {
                let Some(now) = devices.read_with(cx, |model, _| {
                    (model.open_id() == Some(id))
                        .then(|| model.settings().map(|settings| settings.format.clone()))
                }) else {
                    return;
                };
                let entries = format_entries(id, &devices, &offers, now.as_ref());
                let _ = handle.update(cx, |_, window, cx| {
                    menu::select("device-format", entries, bounds, window, cx);
                });
            });
        });
    }
}

/// The menu for "When space runs out", bound to `id`.
pub(super) fn when_full_entries(
    devices: &Entity<Devices>,
    id: Id,
    full: DeviceWhenFull,
) -> Vec<Option<Entry>> {
    setting_entries(
        devices,
        &[DeviceWhenFull::Ask, DeviceWhenFull::Fill],
        Some(full),
        true,
        |one| words::when_full(one).to_owned(),
        move |d, v, cx| d.set_on(id, cx, |s| s.when_full = v, |p| p.when_full = Some(v)),
    )
}

/// The menu of formats: each that this version reads, which sets it on `id`
/// when chosen.
pub(super) fn format_entries(
    id: Id,
    devices: &Entity<Devices>,
    offers: &[DeviceFormatOffer],
    now: Option<&OpenValue<DeviceFormat>>,
) -> Vec<Option<Entry>> {
    offered(offers, now)
        .into_iter()
        .map(|(format, text, enabled, checked)| {
            let devices = devices.clone();
            Some(Entry::Action {
                text,
                enabled,
                checked,
                run: Box::new(move |_, cx| {
                    devices.update(cx, |devices, cx| {
                        devices.set_on(
                            id,
                            cx,
                            |settings| settings.format = format.into(),
                            |params| params.format = Some(format),
                        );
                    });
                }),
            })
        })
        .collect()
}

/// A rule's row with its place in order, where it has one.
fn numbered(row: Row, place: Option<(usize, usize)>) -> Row {
    let Some((at, _)) = place else {
        return row;
    };
    row.lead(
        div()
            .size(px(20.))
            .rounded_full()
            .bg(theme::fill())
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.))
            .font_weight(FontWeight(600.))
            .child((at + 1).to_string()),
    )
}

/// How wide a rule's dots are, at its row's end.
const DOTS: f32 = 28.;

/// What all the rules want together, under them: each album and track
/// counted once, before anything is cut for room, in line with their sizes.
/// Beside it, what does not fit, and `review`, the way to what a sync would
/// now do.
fn wanted(plan: &SyncPlan, review: Option<Button>) -> impl IntoElement {
    let wanted = &plan.wanted;
    let sub = if wanted.albums > 0 || wanted.tracks == 0 {
        format!(
            "{} · {}",
            plural(wanted.albums, "album"),
            plural(wanted.tracks, "track")
        )
    } else {
        plural(wanted.tracks, "track")
    };
    let row = Row::new("Together")
        .sub(Some(sub))
        .size(words::size(wanted.bytes))
        .end_width(DOTS);
    let cut = (!plan.fits).then(|| {
        div()
            .min_w_0()
            .truncate()
            .text_color(theme::need_text())
            .child(format!(
                "{}, {}",
                words::doesnt_fit(&plan.cut, DeviceUnit::Albums),
                words::size(plan.cut.bytes)
            ))
    });
    let row = if cut.is_some() || review.is_some() {
        row.about_with(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .min_w_0()
                .children(cut)
                .children(review.map(|review| div().flex_none().child(review))),
        )
    } else {
        row
    };
    ritornel_ui::reveal_focus(
        div()
            .debug_selector(|| "wanted".into())
            .mt(px(6.))
            .border_t_1()
            .border_color(theme::line())
            .child(row.draw()),
    )
}

/// Adds a rule after those of its role.
fn add(devices: &mut Devices, spec: Option<SyncRuleSpec>, cx: &mut Context<Devices>) {
    if let Some(spec) = spec {
        devices.set_rules(cx, |rules| rules.push(spec));
    }
}

/// What was found, the best kind first: artists, albums, then tracks.
fn hits(results: SearchResults) -> Vec<Hit> {
    let about = |kind: &str, by: Option<String>| match by {
        Some(by) => format!("{kind} · {by}"),
        None => kind.to_owned(),
    };
    let artists: Vec<Hit> = results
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
    let albums: Vec<Hit> = results
        .albums
        .into_iter()
        .filter_map(|tile| {
            let album: AlbumRef = tile.album;
            Some(Hit {
                name: tile.title?,
                about: about("Album", tile.artist_credit.map(|credit| credit.text)),
                list: ListKind::Albums,
                is: Predicate::Albums {
                    albums: vec![album],
                },
            })
        })
        .collect();
    let songs: Vec<Hit> = results
        .tracks
        .into_iter()
        .filter_map(|found| {
            Some(Hit {
                name: found.track.title?,
                about: about("Track", found.track.artist_credit.map(|credit| credit.text)),
                list: ListKind::Tracks,
                is: Predicate::Tracks {
                    track_ids: vec![found.track.track_id],
                },
            })
        })
        .collect();
    match results.top {
        Some(ListKind::Albums) => [albums, artists, songs],
        Some(ListKind::Tracks) => [songs, artists, albums],
        _ => [artists, albums, songs],
    }
    .into_iter()
    .flatten()
    .collect()
}
