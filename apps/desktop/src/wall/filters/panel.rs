//! Shortcuts and the searchable filter index share choices, counts and visit state.
use super::*;

impl Group {
    fn name(self, wall: &Wall) -> &'static str {
        match self {
            Listening if !wall.listening_supported() => "Recently played",
            Listening => "Listening",
            Count if wall.rules.choice(Period).is_some() => "Plays in period",
            Count => "Total plays",
            Period => "Played in",
            Year => "Released",
            Performer if wall.kind == WallKind::Albums => "Album artist",
            Performer => "Track artist",
            Kind => "Release type",
            AddedOn => "Date added",
            Rating if wall.kind == WallKind::Albums => "Song rating",
            Rating => "Rating",
        }
    }
    fn symbol(self) -> &'static str {
        match self {
            Listening => "recent",
            Count => "plays",
            Period => "calendar",
            Year => "disc",
            Performer => "person",
            Kind => "release",
            AddedOn => "added",
            Rating => "rating",
        }
    }
    fn choices(self, wall: &Wall, quick: bool) -> Vec<Rule> {
        let y = wall.panel.year;
        let decade = wall.panel.decade;
        let mut choices = match self {
            Listening if wall.kind == WallKind::Artists => vec![Heard(true), Heard(false)],
            Listening if !wall.listening_supported() => {
                vec![Played(7), Played(30), Played(365), Played(90), Played(180)]
            }
            Listening => vec![
                Heard(true),
                Heard(false),
                Played(30),
                Played(7),
                Played(90),
                Played(180),
                Played(365),
            ],
            Count
                if quick
                    && (wall.kind == WallKind::Songs
                        || matches!(wall.rules.choice(Period), Some(During(_, Some(_))))) =>
            {
                vec![Plays(2), Plays(5), Plays(10)]
            }
            Count if quick => vec![Plays(10), Plays(50), Plays(100)],
            Count => [2, 5, 10, 25, 50, 100, 250, 500, 1000].map(Plays).to_vec(),
            Period if quick => {
                let now = ZonedDateTime::now();
                let year = now.year() as u16;
                vec![
                    During(year, Some(now.month() as u8)),
                    During(year, None),
                    During(year - 1, None),
                ]
            }
            Period => std::iter::once(During(y, None))
                .chain((1..=12).map(|m| During(y, Some(m))))
                .collect(),
            Year if quick => {
                let first = ZonedDateTime::now().year() as u16 / 10 * 10;
                [first, first - 10, first - 20]
                    .map(|n| Released(n, n + 9))
                    .to_vec()
            }
            Year => std::iter::once(Released(decade, decade + 9))
                .chain((decade..=decade + 9).rev().map(|n| Released(n, n)))
                .collect(),
            Kind => {
                let mut types = vec![
                    Type(RecordType::Album),
                    Type(RecordType::Ep),
                    Type(RecordType::Single),
                    Type(RecordType::Broadcast),
                    Type(RecordType::Other),
                ];
                if wall.kind == WallKind::Songs {
                    types.push(Loose)
                }
                types
            }
            Performer => wall
                .panel
                .artists
                .iter()
                .map(|(id, _)| Artist(*id))
                .collect(),
            Rating => [100, 80, 60, 40, 20].map(Stars).to_vec(),
            AddedOn => [7, 30, 365, 90, 180, 730, 1825].map(Added).to_vec(),
        };
        if quick {
            choices.truncate(3);
            if let Some(active) = wall.rules.choice(self)
                && !choices.contains(&active)
            {
                choices.pop();
                choices.push(active);
            }
        }
        choices
    }
}

impl Wall {
    pub(in crate::wall) fn prepare_filters(&mut self) {
        let now = ZonedDateTime::now().year() as u16;
        self.panel.year = match self.rules.choice(Period) {
            Some(During(y, _)) => y,
            _ => now,
        };
        self.panel.decade = match self.rules.choice(Year) {
            Some(Released(y, _)) => y,
            _ => now,
        } / 10
            * 10;
    }

    fn groups(&self) -> impl Iterator<Item = Group> + '_ {
        GROUPS
            .into_iter()
            .filter(|g| self.kind != WallKind::Artists || matches!(g, Listening | Count | Period))
            .filter(|g| self.listening_supported() || !matches!(g, Count | Period | Year))
    }

    fn matches(&self, cx: &gpui::App) -> Vec<(Group, Vec<Rule>)> {
        let needle = self
            .filter_search
            .as_ref()
            .map(|(f, _)| f.read(cx).committed_text().trim().to_lowercase())
            .unwrap_or_default();
        self.groups()
            .filter_map(|g| {
                let mut values = g.choices(self, false);
                let group_hit = g.name(self).to_lowercase().contains(&needle)
                    || (g == Count
                        && ("listens".contains(&needle) || "play count".contains(&needle)))
                    || (g == Listening && "unplayed".contains(&needle))
                    || (g == Year && "release year".contains(&needle));
                if !group_hit && g != Performer {
                    values.retain(|r| {
                        r.label().to_lowercase().contains(&needle)
                            || r.term(self).to_lowercase().contains(&needle)
                    });
                }
                (group_hit
                    || !values.is_empty()
                    || g == Performer && (self.panel.artist_request.is_some() || self.panel.failed))
                    .then_some((g, values))
            })
            .collect()
    }

    pub(super) fn shown_groups(&self, cx: &gpui::App) -> Vec<(Group, Vec<Rule>)> {
        if self.filter_search.is_none() {
            let quick: &[Group] = if self.kind == WallKind::Artists {
                &[Listening, Count, Period]
            } else if self.listening_supported() {
                &[Listening, Count, Period, Year]
            } else {
                &LEGACY
            };
            return quick
                .iter()
                .copied()
                .map(|g| (g, g.choices(self, true)))
                .collect();
        }
        let mut groups = self.matches(cx);
        let selected = groups
            .iter()
            .position(|(g, _)| *g == self.panel.group)
            .unwrap_or(0);
        if groups.is_empty() {
            Vec::new()
        } else {
            vec![groups.swap_remove(selected)]
        }
    }

    pub(super) fn quick(&mut self, cx: &mut Context<Self>) {
        if self.is_stale() {
            return;
        }
        self.filter_search = None;
        self.panel.artist_request = None;
        self.panel.mode_at = Some(Instant::now());
        self.count_options(cx);
        cx.emit(Choice::Focus);
        cx.notify();
    }

    fn reveal_group(
        &mut self,
        group: Group,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_stale() {
            return;
        }
        if !self.filters_open {
            self.toggle_filters(cx);
        }
        if self.filter_search.is_none() {
            self.prepare_filters();
        }
        self.panel.group = group;
        self.panel.mode_at = Some(Instant::now());
        if self.filter_search.is_none() {
            let placeholder = if self.kind == WallKind::Artists {
                "Search filters or enter a year"
            } else {
                "Search filters and artists"
            };
            let field = cx.new(|cx| Field::new(placeholder, cx));
            let sub = cx.subscribe(&field, |wall, _, event: &FieldEvent, cx| {
                if wall.is_stale() {
                    return;
                }
                match event {
                    FieldEvent::Escaped => wall.quick(cx),
                    FieldEvent::Changed(text) => {
                        if let Some(y) = text
                            .split(|ch: char| !ch.is_ascii_digit())
                            .find(|p| p.len() == 4)
                            .and_then(|p| p.parse::<u16>().ok())
                            .filter(|y| *y >= 1000)
                        {
                            wall.panel.year = y;
                            wall.panel.decade = y / 10 * 10;
                        }
                        wall.find_artists(0, cx);
                        wall.count_options(cx);
                        cx.notify();
                    }
                    _ => {}
                }
            });
            self.filter_search = Some((field, sub));
        }
        if focus && let Some((field, _)) = &self.filter_search {
            field.update(cx, |f, cx| f.focus_all(window, cx));
        }
        if group == Performer {
            self.find_artists(0, cx);
        }
        self.count_options(cx);
        cx.notify();
    }

    fn find_artists(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.kind == WallKind::Artists {
            return;
        }
        let Some((field, _)) = &self.filter_search else {
            return;
        };
        let Some(net) = &self.net else { return };
        let needle = field.read(cx).committed_text().trim().to_owned();
        self.panel.artists.clear();
        self.panel.artist_request = None;
        self.panel.failed = false;
        self.panel.offset = offset;
        self.panel.total = 0;
        if needle.is_empty() && self.panel.group != Performer {
            return;
        }
        let text = (!needle.is_empty()).then_some(needle);
        let net = net.clone();
        self.panel.artist_request = Some(cx.spawn(async move |this, cx| {
            if text.is_some() {
                cx.background_executor()
                    .timer(Duration::from_millis(140))
                    .await;
            }
            let read = net
                .rt()
                .spawn(async move {
                    net.client
                        .call::<ArtistsList>(&ListParams {
                            text,
                            offset: offset as u64,
                            limit: Some(9),
                            ..Default::default()
                        })
                        .await
                })
                .await;
            let _ = this.update(cx, |wall, cx| {
                wall.panel.artist_request = None;
                if let Ok(Ok(page)) = read {
                    wall.panel.total = page.total as usize;
                    wall.panel.artists = page
                        .items
                        .into_iter()
                        .map(|a| {
                            (
                                a.artist_id,
                                a.name.unwrap_or_else(|| "Unknown artist".into()),
                            )
                        })
                        .collect();
                } else {
                    wall.panel.failed = true;
                }
                wall.count_options(cx);
                cx.notify();
            });
        }));
    }

    fn browse_dates(&mut self, g: Group, forward: bool, cx: &mut Context<Self>) {
        if self.is_stale() {
            return;
        }
        let (number, step, max) = if g == Period {
            (&mut self.panel.year, 1, ZonedDateTime::now().year() as u16)
        } else {
            (&mut self.panel.decade, 10, 9990)
        };
        *number = if forward {
            number.saturating_add(step).min(max)
        } else {
            number.saturating_sub(step).max(1000)
        };
        if let Some((field, _)) = &self.filter_search {
            field.update(cx, |f, cx| f.fill("", cx));
        }
        self.panel.group = g;
        self.count_options(cx);
        cx.notify();
    }

    pub(super) fn chips(&self, width: f32, cx: &Context<Self>) -> gpui::Div {
        let edge = gutter(width);
        div()
            .h(px(TERMS))
            .px(px(edge))
            .flex()
            .gap(px(7.))
            .items_center()
            .children(self.rules.active().map(|rule| {
                let text = rule.term(self);
                let id = SharedString::from(format!("chip-{rule:?}"));
                div()
                    .id(id)
                    .flex()
                    .min_w_0()
                    .h(px(28.))
                    .items_center()
                    .rounded(px(7.))
                    .bg(tint())
                    .text_color(tinted_text())
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .child(
                        div()
                            .id("edit")
                            .keyboard_button(format!("Edit {text}"), theme::focus_ring())
                            .min_w_0()
                            .px(px(8.))
                            .h_full()
                            .flex()
                            .gap(px(6.))
                            .items_center()
                            .rounded(px(6.))
                            .hover(theme::hovered_on_fill)
                            .active(theme::pressed)
                            .child(icon(Group::of(rule).symbol(), 13., tinted_text()))
                            .child(div().min_w_0().truncate().child(text.clone()))
                            .on_click(cx.listener(move |wall, _, window, cx| {
                                if wall.is_stale() {
                                    return;
                                }
                                // An edited chip takes precedence over the previous search.
                                if let Some((field, sub)) = wall.filter_search.take() {
                                    drop(sub);
                                    field.update(cx, |f, cx| f.clear(window, cx));
                                }
                                wall.reveal_group(Group::of(rule), false, window, cx);
                                if let Artist(id) = rule
                                    && let Some(name) = wall.panel.names.get(&id)
                                    && let Some((field, _)) = &wall.filter_search
                                {
                                    field.update(cx, |f, cx| {
                                        f.fill(name.clone(), cx);
                                        f.focus_all(window, cx);
                                    });
                                    wall.find_artists(0, cx);
                                }
                            })),
                    )
                    .child(
                        crate::button::icon_button("remove", "close", format!("Remove {text}"))
                            .tooltip("Remove filter")
                            .variant(crate::button::IconVariant::Subtle)
                            .dimensions(22., 24.)
                            .icon_size(11.)
                            .radius(theme::radius::SM)
                            .icon_color(tinted_text())
                            .hover_bg(theme::fill2())
                            .on_click(
                                cx.listener(move |_, _, _, cx| cx.emit(Choice::Filter(Some(rule)))),
                            ),
                    )
            }))
    }

    fn value(&self, rule: Rule, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let label = match rule {
            Artist(id) => self
                .panel
                .artists
                .iter()
                .find(|(a, _)| *a == id)
                .map(|(_, s)| s.clone())
                .unwrap_or_else(|| rule.term(self)),
            During(_, Some(m)) if self.filter_search.is_some() => MONTHS
                .get(usize::from(m.saturating_sub(1)))
                .map_or_else(|| rule.label(), |name| name.to_string()),
            During(_, None) if self.filter_search.is_some() => "Whole year".into(),
            Released(a, b) if a != b && self.filter_search.is_some() => "Whole decade".into(),
            _ => rule.label(),
        };
        let candidate = self.rules.change(rule, true, self.panel_time);
        let active = candidate == self.rules;
        let count = if self.rules.conflicts(rule) {
            Some(0)
        } else {
            self.counts.values.get(&candidate).copied()
        };
        let enabled = active || count != Some(0);
        let ink = if count == Some(0) && !active {
            theme::faint()
        } else if active {
            tinted_text()
        } else {
            theme::mix(theme::ink(), theme::dim(), 0.32)
        };
        let spoken = if matches!(rule, During(..) | Released(..)) {
            rule.label()
        } else {
            label.clone()
        };
        let name = format!("{} · {spoken}", Group::of(rule).name(self));
        let accessible = count.map_or(name.clone(), |n| format!("{name}, {n} matches"));
        let artist_name = label.clone();
        div()
            .id(SharedString::from(format!("rule-{rule:?}")))
            .debug_selector(move || name.clone())
            .when(enabled, |b| {
                b.keyboard_button(accessible, theme::focus_ring())
                    .aria_toggled(active.into())
                    .hover(theme::hovered)
                    .active(theme::pressed)
            })
            .flex()
            .items_center()
            .h(px(31.))
            .gap(px(6.))
            .px(px(9.))
            .min_w_0()
            .rounded(px(6.))
            .text_size(px(13.5))
            .text_color(ink)
            .when(active, |b| b.bg(tint()).font_weight(FontWeight::MEDIUM))
            .child(div().min_w_0().flex_1().truncate().child(label))
            .when(active, |b| b.child(icon("check", 13., tinted_text())))
            .when(!matches!(rule, Artist(_)), |b| {
                b.child(
                    div()
                        .flex_none()
                        .text_size(px(12.))
                        .font_features(crate::bar::tabular())
                        .text_color(if active { tinted_text() } else { theme::dim() })
                        .child(count.map_or_else(|| "–".to_owned(), words::thousands)),
                )
            })
            .on_click(cx.listener(move |wall, _, _, cx| {
                if !enabled || !wall.filters_open {
                    return;
                }
                if let Artist(id) = rule {
                    wall.panel.names.insert(id, artist_name.clone());
                }
                cx.emit(Choice::Filter(Some(rule)));
            }))
    }

    fn quick_columns(&self, width: f32, cx: &Context<Self>) -> gpui::Div {
        let gap = if width < 960. {
            14.
        } else {
            (width * 0.023).clamp(16., 46.)
        };
        let mut body = div().pt(px(10.)).h(px(146.)).flex().gap(px(gap));
        for (group, values) in self.shown_groups(cx) {
            let name = group.name(self);
            let title = div()
                .id(name)
                .keyboard_button(format!("All {name} filters"), theme::focus_ring())
                .flex()
                .items_center()
                .px(px(8.))
                .h(px(32.))
                .mb(px(4.))
                .gap(px(7.))
                .rounded(px(7.))
                .hover(theme::hovered)
                .active(theme::pressed)
                .child(icon(group.symbol(), 15., theme::dim()))
                .child(crate::tracked::tracked(
                    name,
                    if width < 960. { 14. } else { 15.5 },
                    22.,
                    FontWeight(620.),
                    theme::ink(),
                    -0.012,
                ))
                .child(icon("chevronRight", 11., theme::dim()))
                .on_click(cx.listener(move |wall, _, window, cx| {
                    wall.reveal_group(group, false, window, cx)
                }));
            body = body.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(title)
                    .children(values.into_iter().map(|r| self.value(r, cx))),
            );
        }
        body
    }
    fn detail(&self, field: &gpui::Entity<Field>, cx: &Context<Self>) -> gpui::Div {
        let selected = self.shown_groups(cx).into_iter().next();
        let matches = self.matches(cx);
        let mut fields = div()
            .w(px(184.))
            .pr(px(12.))
            .border_r_1()
            .border_color(theme::line());
        for (g, _) in &matches {
            let group = *g;
            let name = group.name(self);
            let here = selected.as_ref().is_some_and(|(s, _)| s == g);
            let ink = if here { tinted_text() } else { theme::dim() };
            fields = fields.child(
                div()
                    .id(name)
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(8.))
                    .keyboard_button(name, theme::focus_ring())
                    .aria_toggled(here.into())
                    .text_color(ink)
                    .rounded(px(6.))
                    .when(here, |b| b.bg(tint()))
                    .hover(theme::hovered)
                    .active(theme::pressed)
                    .child(icon(group.symbol(), 14., ink))
                    .child(name)
                    .child(div().flex_1())
                    .when(self.rules.choice(group).is_some(), |b| {
                        b.child(icon("check", 12., tinted_text()))
                    })
                    .on_click(cx.listener(move |wall, _, window, cx| {
                        wall.reveal_group(group, false, window, cx)
                    })),
            );
        }
        let mut values = div().flex_1().min_w_0();
        if let Some((group, mut options)) = selected {
            if matches!(group, Period | Year | Performer) {
                let p = &self.panel;
                let (label, prev, next) = match group {
                    Period => (
                        p.year.to_string(),
                        p.year > 1000,
                        p.year < ZonedDateTime::now().year() as u16,
                    ),
                    Year => (format!("{}s", p.decade), p.decade > 1000, p.decade < 9990),
                    _ => (
                        if p.failed {
                            "Could not read artists".into()
                        } else if p.artist_request.is_some() {
                            "Finding artists…".into()
                        } else if p.total == 0 {
                            "No matching artists".into()
                        } else if p.total == 1 {
                            "1 artist".into()
                        } else if p.total <= 9 {
                            format!("{} artists", p.total)
                        } else {
                            format!(
                                "{}–{} of {}",
                                p.offset + 1,
                                p.offset + p.artists.len(),
                                words::thousands(p.total as u64)
                            )
                        },
                        p.offset > 0,
                        p.offset + 9 < p.total,
                    ),
                };
                let arrow = |forward, enabled: bool| {
                    crate::button::icon_button(
                        if forward { "later" } else { "earlier" },
                        if forward { "forward" } else { "back" },
                        if forward { "Next" } else { "Previous" },
                    )
                    .square(26.)
                    .disabled(!enabled)
                    .on_click(cx.listener(move |wall, _, _, cx| {
                        if group == Performer {
                            let offset = if forward {
                                wall.panel.offset + 9
                            } else {
                                wall.panel.offset.saturating_sub(9)
                            };
                            wall.find_artists(offset, cx);
                            cx.notify();
                        } else {
                            wall.browse_dates(group, forward, cx);
                        }
                    }))
                };
                let whole = match options.first() {
                    Some(During(_, None)) => Some(options.remove(0)),
                    Some(Released(a, b)) if a != b => Some(options.remove(0)),
                    _ => None,
                };
                let paging = group != Performer || prev || next;
                values = values.child(
                    div()
                        .flex()
                        .h(px(34.))
                        .items_center()
                        .gap(px(8.))
                        .when(paging, |row| row.child(arrow(false, prev)))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
                        .when(paging, |row| row.child(arrow(true, next)))
                        .when_some(whole, |row, rule| {
                            row.child(div().flex_1())
                                .child(div().w(px(172.)).child(self.value(rule, cx)))
                        }),
                );
            }
            for cells in options.chunks(3) {
                let mut row = div().flex().gap(px(10.));
                for i in 0..3 {
                    row = row.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .children(cells.get(i).map(|r| self.value(*r, cx))),
                    );
                }
                values = values.child(row);
            }
        } else {
            values = values.child(
                div()
                    .pt(px(30.))
                    .text_color(theme::dim())
                    .child("No matching filters"),
            );
        }
        let live = !self.is_stale();
        let back = div()
            .id("quick")
            .keyboard_button("Back to quick filters", theme::focus_ring())
            .flex()
            .items_center()
            .gap(px(6.))
            .rounded(px(6.))
            .h(px(30.))
            .px(px(9.))
            .when(live, |el| el.hover(theme::hovered).active(theme::pressed))
            .child(icon("back", 13., theme::dim()))
            .child("Back")
            .on_click(cx.listener(|wall, _, window, cx| {
                if let Some((field, sub)) = wall.filter_search.take() {
                    drop(sub);
                    field.update(cx, |f, cx| f.clear(window, cx));
                }
                wall.quick(cx);
            }));
        let search_body = if live {
            div().flex_1().h_full().child(field.clone())
        } else {
            let text = field.read(cx).text().clone();
            let placeholder = if self.kind == WallKind::Artists {
                "Search filters or enter a year"
            } else {
                "Search filters and artists"
            };
            div()
                .flex_1()
                .h_full()
                .flex()
                .items_center()
                .overflow_hidden()
                .text_color(if text.is_empty() {
                    theme::faint()
                } else {
                    theme::ink()
                })
                .child(if text.is_empty() {
                    SharedString::from(placeholder)
                } else {
                    text
                })
        };
        let search = div()
            .flex()
            .flex_1()
            .items_center()
            .gap(px(8.))
            .bg(theme::fill())
            .rounded(px(8.))
            .pl(px(10.))
            .pr(px(4.))
            .h(px(32.))
            .child(icon("search", 15., theme::dim()))
            .child(search_body)
            .child(
                crate::button::icon_button("clear-filter-search", "close", "Clear search")
                    .square(23.)
                    .on_click(cx.listener(|wall, _, window, cx| {
                        if wall.is_stale() {
                            return;
                        }
                        if let Some((field, _)) = &wall.filter_search {
                            field.update(cx, |f, cx| {
                                f.clear(window, cx);
                                f.focus_all(window, cx);
                            });
                        }
                    })),
            );
        div()
            .child(
                div()
                    .h(px(50.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(back)
                    .child(search),
            )
            .child(
                div()
                    .flex()
                    .gap(px(16.))
                    .h(px(192.))
                    .child(fields)
                    .child(values),
            )
    }

    fn layout_switch(&self, cx: &Context<Self>) -> gpui::Div {
        let compact = matches!(self.style, Style::CompactList | Style::CompactGrid);
        div()
            .flex()
            .items_center()
            .rounded(px(8.))
            .bg(theme::fill())
            .gap(px(1.))
            .p(px(2.))
            .children([("Grid", "grid", false), ("List", "rows", true)].map(
                |(name, glyph, list)| {
                    let active = self.style.list() == list;
                    let style = match (list, compact) {
                        (false, false) => Style::Grid,
                        (false, true) => Style::CompactGrid,
                        (true, false) => Style::List,
                        (true, true) => Style::CompactList,
                    };
                    div()
                        .id(name)
                        .keyboard_button(name, theme::focus_ring())
                        .aria_toggled(active.into())
                        .h(px(26.))
                        .w(px(34.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.))
                        .when(active, |b| {
                            b.bg(if theme::dark() {
                                theme::fill2()
                            } else {
                                theme::raised()
                            })
                        })
                        .hover(theme::hovered)
                        .active(theme::pressed)
                        .child(icon(
                            glyph,
                            15.,
                            if active { theme::ink() } else { theme::dim() },
                        ))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            if !active {
                                cx.emit(Choice::Display(style))
                            }
                        }))
                },
            ))
    }

    pub(super) fn filters(&self, width: f32, cx: &Context<Self>) -> gpui::Div {
        let detail = self.filter_search.is_some();
        let body = if let Some((field, _)) = &self.filter_search {
            self.detail(field, cx)
        } else {
            self.quick_columns(width, cx)
        };
        let neutral = theme::mix(theme::ink(), theme::dim(), 0.32);
        let quiet = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .keyboard_button(label, theme::focus_ring())
                .flex()
                .items_center()
                .gap(px(7.))
                .h(px(30.))
                .px(px(9.))
                .text_color(neutral)
                .rounded(px(7.))
                .font_weight(FontWeight::MEDIUM)
                .hover(theme::hovered)
                .active(theme::pressed)
        };
        let footer = div()
            .flex()
            .gap(px(10.))
            .h(px(51.))
            .mt(px(3.))
            .border_t_1()
            .border_color(theme::line())
            .items_center()
            .when(!detail, |bar| {
                bar.child(
                    quiet("find-filter", "All filters")
                        .child(icon("search", 15., theme::dim()))
                        .child("All filters")
                        .on_click(cx.listener(|wall, _, window, cx| {
                            wall.reveal_group(
                                if wall.listening_supported() {
                                    Listening
                                } else {
                                    Kind
                                },
                                true,
                                window,
                                cx,
                            )
                        })),
                )
            })
            .when(self.rules.active().next().is_some(), |bar| {
                bar.child(
                    quiet("filter-Clear", "Clear all")
                        .child("Clear all")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(Choice::Filter(None)))),
                )
            })
            .child(div().flex_1())
            .when(self.kind != WallKind::Songs, |bar| {
                bar.child(self.layout_switch(cx))
            })
            .child(
                div()
                    .id("filter-done")
                    .debug_selector(|| "filter-done".into())
                    .keyboard_button("Done", theme::focus_ring())
                    .rounded(px(7.))
                    .bg(theme::ink())
                    .text_color(theme::bg())
                    .font_weight(FontWeight::MEDIUM)
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(30.))
                    .px(px(17.))
                    .hover(theme::hovered_solid)
                    .active(theme::pressed)
                    .child("Done")
                    .on_click(cx.listener(|wall, _, _, cx| wall.toggle_filters(cx))),
            );
        div()
            .mx(px(gutter(width)))
            .text_size(px(13.))
            .text_color(theme::ink())
            .border_t_1()
            .border_color(theme::line())
            .child(body.opacity(self.panel.opacity))
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn ime_preedit_does_not_empty_filter_groups(cx: &mut gpui::TestAppContext) {
        use gpui::EntityInputHandler as _;

        let (wall, cx) = cx.add_window_view(|_, cx| {
            let link = crate::link::unlinked(cx);
            let notices = cx.new(|_| crate::notices::Notices::default());
            let player = cx.new(|cx| crate::player::Player::new(&link, notices, cx));
            Wall::new(link, player, cx)
        });
        wall.update_in(cx, |w, window, cx| {
            w.reveal_group(Group::Listening, true, window, cx);
            let before = w.matches(cx).len();
            assert!(before > 0);
            let (field, _) = w.filter_search.as_ref().unwrap_or_else(|| unreachable!());
            field.update(cx, |f, cx| {
                f.replace_and_mark_text_in_range(None, "やまだ", None, window, cx);
            });
            assert_eq!(
                w.matches(cx).len(),
                before,
                "uncommitted IME preedit must not empty the filter groups"
            );
            assert!(!w.shown_groups(cx).is_empty());
        });
    }
}
