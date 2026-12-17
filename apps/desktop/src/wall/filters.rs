//! One choice per group. Counts replace just that group's choice in the current query.
use super::*;
use crate::button::{Button, Role};
use crate::input::{Field, FieldEvent};
use gpui::AppContext as _;

const TERMS: f32 = 38.;
const PANEL: f32 = 202.;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Rule {
    Type(RecordType),
    Stars(u8),
    Added(u32),
    Played(u32),
}
use Rule::*;

const GROUPS: [(&str, &[Rule]); 4] = [
    (
        "Release type",
        &[
            Type(RecordType::Album),
            Type(RecordType::Ep),
            Type(RecordType::Single),
            Type(RecordType::Broadcast),
            Type(RecordType::Other),
        ],
    ),
    (
        "Rating",
        &[Stars(100), Stars(80), Stars(60), Stars(40), Stars(20)],
    ),
    (
        "Added within",
        &[Added(7), Added(30), Added(90), Added(180), Added(365)],
    ),
    (
        "Played within",
        &[Played(7), Played(30), Played(90), Played(180), Played(365)],
    ),
];

impl Rule {
    fn label(self) -> String {
        match self {
            Type(kind) => words::release_type(kind).to_owned(),
            Stars(100) => "5 stars".into(),
            Stars(20) => "1 star or more".into(),
            Stars(n) => format!("{} stars or more", n / 20),
            Added(days) | Played(days) => format!("{days} days"),
        }
    }
    fn term(self) -> String {
        match self {
            Added(n) => format!("Added in last {n} days"),
            Played(n) => format!("Played in last {n} days"),
            _ => self.label(),
        }
    }
    fn predicate(self) -> Predicate {
        match self {
            Type(kind) => Predicate::OfKind { kind },
            Stars(rating) => Predicate::RatedAtLeast { rating },
            Added(days) => Predicate::AddedWithin { days },
            Played(days) => Predicate::PlayedWithin { days },
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Rules {
    pub release: Option<RecordType>,
    stars: Option<u8>,
    added: Option<u32>,
    played: Option<u32>,
    at: Option<i64>,
}

impl Rules {
    pub(super) fn instant(self) -> Option<i64> {
        self.at
    }
    pub(super) fn active(self) -> impl Iterator<Item = Rule> {
        [
            self.release.map(Type),
            self.stars.map(Stars),
            self.added.map(Added),
            self.played.map(Played),
        ]
        .into_iter()
        .flatten()
    }
    pub(super) fn live(self) -> bool {
        self.stars.is_some() || self.played.is_some()
    }
    fn change(mut self, rule: Rule, on: bool, now: i64) -> Self {
        match rule {
            Type(kind) => self.release = on.then_some(kind),
            Stars(n) => self.stars = on.then_some(n),
            Added(n) => self.added = on.then_some(n),
            Played(n) => self.played = on.then_some(n),
        }
        self.at = if self.added.is_some() || self.played.is_some() {
            Some(self.at.unwrap_or(now))
        } else {
            None
        };
        self
    }
    pub(super) fn toggle(self, rule: Rule, now: i64) -> Self {
        self.change(rule, !self.active().any(|r| r == rule), now)
    }
    pub(super) fn filter(self) -> Option<Filter> {
        let mut of: Vec<_> = self.active().map(Rule::predicate).collect();
        let predicate = match of.len() {
            0 => return None,
            1 => of.pop()?,
            _ => Predicate::All { of },
        };
        Some(Filter {
            version: FILTER_VERSION,
            predicate,
        })
    }
    pub(super) fn query(self, kind: WallKind, sort: SortKey) -> Query {
        Query {
            kind,
            sort,
            filter: self.filter(),
            at: self.at,
        }
    }
}

#[derive(Default)]
pub(super) struct Counts {
    pub(super) values: HashMap<Rules, u64>,
    pending: HashSet<Rules>,
    generation: u64,
}
impl Counts {
    pub(super) fn clear(&mut self) {
        self.generation += 1;
        self.pending.clear();
        self.values.clear();
    }
}

impl Wall {
    pub(super) fn tracks_changes(&self) -> bool {
        self.kind == WallKind::Songs || self.rules.live() || self.filters_open
    }
    pub(super) fn panel_height(&self) -> f32 {
        if self.failed {
            return 0.;
        }
        let mut height = if self.kind == WallKind::Songs && self.total > 0 {
            songs::HEAD
        } else {
            0.
        };
        if self.rules.active().next().is_some() {
            height += TERMS;
        }
        if self.filters_open {
            height += PANEL;
        }
        height
    }
    pub(super) fn toggle_filters(&mut self, cx: &mut Context<Self>) {
        self.filters_open = !self.filters_open;
        if self.filters_open {
            self.panel_time = self.rules.at.unwrap_or_else(crate::away::now_ms);
            if self.heard_library_revision > self.library_revision {
                self.schedule_replace(cx);
            } else {
                self.count_types(cx);
            }
        } else {
            self.filter_search = None;
            cx.emit(Choice::Focus);
        }
        cx.notify();
    }

    /// Discard queued work when a different collection, session or revision takes over.
    /// An edit in one group can reuse the requests already running for that group.
    pub(super) fn count_types(&mut self, cx: &mut Context<Self>) {
        if !self.filters_open || !self.open {
            return;
        }
        let Some(net) = &self.net else { return };
        let wanted: HashSet<_> = GROUPS
            .iter()
            .flat_map(|(_, choices)| choices.iter())
            .map(|&rule| self.rules.change(rule, true, self.panel_time))
            .collect();
        self.counts.values.retain(|rules, _| wanted.contains(rules));
        let missing: Vec<_> = wanted
            .into_iter()
            .filter(|rules| {
                !self.counts.values.contains_key(rules) && self.counts.pending.insert(*rules)
            })
            .collect();
        if missing.is_empty() {
            return;
        }
        let kind = self.kind;
        let generation = self.counts.generation;
        let client = net.client.clone();
        let read = net.rt().spawn(async move {
            futures::stream::iter(missing)
                .map(|rules| {
                    let client = client.clone();
                    async move {
                        let sort = if kind == WallKind::Songs {
                            SortKey::Title
                        } else {
                            SortKey::Artist
                        };
                        (
                            rules,
                            rules.query(kind, sort).list(&client, 0, 0, false).await,
                        )
                    }
                })
                .buffer_unordered(3)
                .collect::<Vec<_>>()
                .await
        });
        cx.spawn(async move |this, cx| {
            let rows = read.await;
            let _ = this.update(cx, |wall, cx| {
                if wall.counts.generation != generation {
                    return;
                }
                let Ok(rows) = rows else {
                    wall.counts.pending.clear();
                    return;
                };
                for (rules, result) in rows {
                    wall.counts.pending.remove(&rules);
                    if let Ok(page) = result
                        && page.catalog_revision == wall.revision
                        && (!rules.live() || page.library_revision == wall.library_revision)
                    {
                        wall.counts.values.insert(rules, page.total);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn search_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((field, _)) = &self.filter_search {
            field.update(cx, |f, cx| f.focus_all(window, cx));
            return;
        }
        let field = cx.new(|cx| Field::new("Find a filter", cx));
        let subscription = cx.subscribe(&field, |wall, _, event: &FieldEvent, cx| {
            if matches!(event, FieldEvent::Escaped) {
                wall.filter_search = None;
                cx.emit(Choice::Focus);
            }
            cx.notify();
        });
        field.update(cx, |f, cx| f.focus_all(window, cx));
        self.filter_search = Some((field, subscription));
        cx.notify();
    }

    pub(super) fn controls(&self, width: f32, cx: &Context<Self>) -> Option<AnyElement> {
        if self.panel_height() == 0. {
            return None;
        }
        let edge = gutter(width);
        let mut panel = div();
        if self.rules.active().next().is_some() {
            panel = panel.child(div().h(px(TERMS)).px(px(edge)).flex().gap(px(6.)).children(
                self.rules.active().map(|rule| {
                    let text = rule.term();
                    div()
                        .id(SharedString::from(format!("remove-{text}")))
                        .keyboard_button(format!("Remove {text}"), theme::focus_ring())
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .px(px(8.))
                        .h(px(26.))
                        .bg(theme::fill())
                        .rounded(px(6.))
                        .text_size(px(13.))
                        .hover(theme::hovered_on_fill)
                        .active(theme::pressed)
                        .child(text)
                        .child(crate::icons::icon("close", 11., theme::dim()))
                        .on_click(
                            cx.listener(move |_, _, _, cx| cx.emit(Choice::Filter(Some(rule)))),
                        )
                }),
            ));
        }
        if self.filters_open {
            panel = panel.child(self.filters(edge, cx));
        }
        if self.kind == WallKind::Songs && self.total > 0 {
            panel = panel.child(self.columns(width, cx));
        }
        Some(panel.into_any_element())
    }

    fn filters(&self, edge: f32, cx: &Context<Self>) -> AnyElement {
        let needle = self
            .filter_search
            .as_ref()
            .map(|(field, _)| field.read(cx).text().to_lowercase())
            .unwrap_or_default();
        let mut groups = div().flex().gap(px(22.)).h(px(156.));
        let mut results = false;
        for (name, choices) in GROUPS {
            let mut group = div().flex_1().min_w_0().child(
                div()
                    .pl(px(8.))
                    .h(px(25.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(name),
            );
            for &rule in choices {
                let label = rule.label();
                let description = format!("{name} {label}");
                if !description.to_lowercase().contains(needle.trim()) {
                    continue;
                }
                results = true;
                let candidate = self.rules.change(rule, true, self.panel_time);
                let active = candidate == self.rules;
                let count = self
                    .counts
                    .values
                    .get(&candidate)
                    .map(|n| words::thousands(*n));
                let accessible = count.as_ref().map_or_else(
                    || description.clone(),
                    |n| format!("{description}, {n} matches"),
                );
                group = group.child(
                    div()
                        .id(SharedString::from(description))
                        .keyboard_button(accessible, theme::focus_ring())
                        .aria_toggled(active.into())
                        .h(px(26.))
                        .flex()
                        .items_center()
                        .px(px(8.))
                        .gap(px(5.))
                        .rounded(px(6.))
                        .when(active, |b| {
                            b.bg(theme::mix(theme::bg(), theme::focus_ring(), 0.15))
                        })
                        .hover(theme::hovered)
                        .active(theme::pressed)
                        .child(div().flex_1().min_w_0().truncate().child(label))
                        .when(active, |b| {
                            b.child(crate::icons::icon("check", 12., theme::ink()))
                        })
                        .children(count.map(|n| div().text_color(theme::dim()).child(n)))
                        .on_click(
                            cx.listener(move |_, _, _, cx| cx.emit(Choice::Filter(Some(rule)))),
                        ),
                );
            }
            groups = groups.child(group);
        }
        if !results {
            groups = div().h(px(156.)).child("No matching filters");
        }
        let search = if let Some((field, _)) = &self.filter_search {
            div()
                .w(px(210.))
                .h(px(28.))
                .px(px(8.))
                .bg(theme::fill())
                .rounded(px(6.))
                .child(field.clone())
                .into_any_element()
        } else {
            Button::new("find-filter", "Find a filter", Role::Quiet)
                .compact()
                .icon("search")
                .on_click(cx.listener(|wall, _, window, cx| wall.search_filters(window, cx)))
                .into_any_element()
        };
        div()
            .h(px(PANEL))
            .mx(px(edge))
            .pt(px(6.))
            .border_y_1()
            .border_color(theme::line())
            .text_size(px(13.))
            .child(groups)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(36.))
                    .child(search)
                    .when(self.rules.active().next().is_some(), |row| {
                        row.child(
                            Button::new("filter-Clear", "Clear all", Role::Quiet)
                                .compact()
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(Choice::Filter(None)))),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("filter-done", "Done", Role::Primary)
                            .compact()
                            .on_click(cx.listener(|wall, _, _, cx| wall.toggle_filters(cx))),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_choice_replaces_only_its_group() {
        let ep = Type(RecordType::Ep);
        let base = Rules::default().toggle(ep, 1).toggle(Stars(80), 2);
        let played = base.toggle(Played(30), 3);
        let edited = played.toggle(Played(90), 4);
        assert_eq!(edited.at, Some(3));
        assert_eq!(
            edited.active().collect::<Vec<_>>(),
            vec![ep, Stars(80), Played(90)]
        );
        assert_eq!(edited.toggle(Played(90), 5), base);
        assert!(base.toggle(ep, 6).toggle(Stars(80), 7).filter().is_none());
        assert!(!Rules::default().toggle(Added(30), 8).live());
    }
}
