//! One choice per group. Counts replace just that group's choice in the current query.
use super::*;
use crate::icons::icon;
use crate::library_header::{CHIP_HEIGHT, TERMS, term_remove, terms_row, tint, tinted_text};
use jiff::ZonedDateTime;
use ritornel_contract::{ArtistId, ListKind, ListSupport, MatchState, PredicateName};
mod motion;
mod panel;
use crate::input::{Field, FieldEvent};
use gpui::AppContext as _;

const QUICK: f32 = 204.;
const DETAIL: f32 = 300.;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Rule {
    Heard(bool),
    Plays(u32),
    During(u16, Option<u8>),
    Released(u16, u16),
    Type(RecordType),
    Loose,
    NeedsReview,
    Unmatched,
    Artist(ArtistId),
    Stars(u8),
    Added(u32),
    Played(u32),
}
use Rule::*;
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

impl Rule {
    fn label(self) -> String {
        match self {
            Heard(true) => "Played".into(),
            Heard(false) => "Never played".into(),
            Plays(n) => format!("{} or more", words::thousands(n as u64)),
            During(y, month) => month
                .and_then(|m| MONTHS.get(usize::from(m.saturating_sub(1))))
                .map_or_else(|| y.to_string(), |name| format!("{name} {y}")),
            Released(a, b) if a == b => a.to_string(),
            Released(a, b) if b == a + 9 && a % 10 == 0 => format!("{a}s"),
            Released(a, b) => format!("{a}–{b}"),
            Type(kind) => words::release_type(kind).to_owned(),
            Loose => "No album".into(),
            NeedsReview => "Needs review".into(),
            Unmatched => "Unmatched".into(),
            Artist(_) => "Artist".into(),
            Stars(100) => "5 stars".into(),
            Stars(20) => "1 star or more".into(),
            Stars(n) => format!("{} stars or more", n / 20),
            Added(days) | Played(days) => format!("Last {days} days"),
        }
    }
    fn term(self, wall: &Wall) -> String {
        let album = wall.kind == WallKind::Albums;
        match self {
            Plays(n) => format!("{n}+ plays"),
            During(..) => format!("Played in {}", self.label()),
            Released(..) => format!("Released in {}", self.label()),
            Artist(id) => wall
                .panel
                .names
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "Artist".into()),
            Stars(n) if album => format!("Song rated {}★ or more", n / 20),
            Played(n) if album => format!("Song played in last {n} days"),
            Played(n) => format!("Played in last {n} days"),
            Added(n) => format!("Added in last {n} days"),
            _ => self.label(),
        }
    }
    fn predicate(self, threshold: Option<u32>) -> Predicate {
        match self {
            Heard(yes) => Predicate::Plays {
                at_least: yes.then_some(1),
                at_most: (!yes).then_some(0),
            },
            Plays(n) => Predicate::Plays {
                at_least: Some(n),
                at_most: None,
            },
            During(year, month) => Predicate::PlayedDuring {
                year,
                month,
                at_least: threshold,
            },
            Released(from_year, through_year) => Predicate::Released {
                from_year,
                through_year,
            },
            Type(kind) => Predicate::OfKind { kind },
            Loose => Predicate::NoRecord,
            NeedsReview => Predicate::Match {
                state: MatchState::Review,
            },
            Unmatched => Predicate::Match {
                state: MatchState::Unmatched,
            },
            Artist(artist_id) => Predicate::ByArtist { artist_id },
            Stars(rating) => Predicate::RatedAtLeast { rating },
            Added(days) => Predicate::AddedWithin { days },
            Played(days) => Predicate::PlayedWithin { days },
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Group {
    #[default]
    Listening,
    Count,
    Period,
    Year,
    Kind,
    Performer,
    Rating,
    AddedOn,
    Match,
}
use Group::*;
const GROUPS: [Group; 9] = [
    Listening, Count, Period, Year, Performer, Kind, Match, AddedOn, Rating,
];
const LEGACY: [Group; 4] = [Listening, AddedOn, Kind, Rating];

impl Group {
    fn of(rule: Rule) -> Self {
        match rule {
            Heard(_) | Played(_) => Listening,
            Plays(_) => Count,
            During(..) => Period,
            Released(..) => Year,
            Type(_) | Loose => Kind,
            NeedsReview | Unmatched => Match,
            Artist(_) => Performer,
            Stars(_) => Rating,
            Added(_) => AddedOn,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Rules {
    choices: [Option<Rule>; GROUPS.len()],
    at: Option<i64>,
}

impl Rules {
    /// One upper bound per result set. Replaying a track can move its last play
    /// past the previous bound, so a fresh result set needs a fresh clock.
    pub(super) fn refreshed(mut self, now: i64) -> Self {
        self.at = self.at.map(|_| now);
        self
    }

    pub(super) fn instant(self) -> Option<i64> {
        self.at
    }
    pub(crate) fn active(self) -> impl Iterator<Item = Rule> {
        self.choices.into_iter().flatten()
    }
    fn choice(&self, group: Group) -> Option<Rule> {
        self.choices.get(group as usize).copied().flatten()
    }
    pub(super) fn shows_plays(self) -> bool {
        self.active()
            .any(|r| matches!(r, Plays(_) | During(..) | Heard(_)))
    }
    pub(super) fn needs_listening(self) -> bool {
        self.shows_plays() || self.choice(Year).is_some()
    }
    pub(super) fn by_match(self) -> bool {
        self.choice(Match).is_some()
    }
    pub(super) fn live(self) -> bool {
        self.by_match()
            || self.shows_plays()
            || self.active().any(|r| matches!(r, Played(_) | Stars(_)))
    }
    fn conflicts(self, rule: Rule) -> bool {
        match rule {
            Heard(false) => self.choice(Count).is_some() || self.choice(Period).is_some(),
            Plays(_) | During(..) => self.choice(Listening) == Some(Heard(false)),
            _ => false,
        }
    }
    fn change(mut self, rule: Rule, on: bool, now: i64) -> Self {
        if let Some(choice) = self.choices.get_mut(Group::of(rule) as usize) {
            *choice = on.then_some(rule);
        }
        let relative = self.active().any(|r| matches!(r, Added(_) | Played(_)));
        self.at = relative.then_some(self.at.unwrap_or(now));
        self
    }
    pub(super) fn toggle(self, rule: Rule, now: i64) -> Self {
        if self.conflicts(rule) {
            return self;
        }
        self.change(rule, self.choice(Group::of(rule)) != Some(rule), now)
    }
    pub(super) fn filter(self) -> Option<Filter> {
        let threshold = match self.choice(Count) {
            Some(Plays(n)) => Some(n),
            _ => None,
        };
        let mut of: Vec<_> = self
            .active()
            .filter(|r| !matches!(r, Plays(_) if self.choice(Period).is_some()))
            .map(|r| r.predicate(threshold))
            .collect();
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
            by_match: self.by_match(),
            at: self.at,
        }
    }
}

#[derive(Default)]
pub(super) struct Counts {
    pub(super) values: HashMap<Rules, u64>,
    pending: HashSet<(u64, Rules)>,
    queued: Vec<Rules>,
    wanted: HashSet<Rules>,
    generation: u64,
}
impl Counts {
    pub(super) fn clear(&mut self) {
        self.generation += 1;
        self.queued.clear();
        self.wanted.clear();
        self.values.clear();
    }
}

impl Wall {
    pub(super) fn matches_changed(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.kind != WallKind::Albums {
            return;
        }
        if self.rules.by_match() {
            self.heard_library_revision = self.heard_library_revision.max(revision);
            if self.open && revision > self.library_revision {
                self.schedule_replace(cx);
            }
        } else {
            // A count from before the event can still be on its way. Keep
            // unrelated totals, including when the drawer is closed.
            self.counts.generation += 1;
            self.counts.values.retain(|rules, _| !rules.by_match());
            self.count_options(cx);
        }
    }

    pub(crate) fn filter_typing(&self, window: &Window, cx: &gpui::App) -> bool {
        self.filter_search
            .as_ref()
            .is_some_and(|(field, _)| field.read(cx).focused(window))
    }

    pub(crate) fn close_filters(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.available() || !self.filters_open || self.is_stale() {
            return false;
        }
        if self.filter_search.is_some() {
            self.quick(cx);
        } else {
            self.toggle_filters(cx);
        }
        true
    }

    pub(super) fn available(&self) -> bool {
        !self.failed && (self.net.as_ref().is_some_and(|n| n.holds) || self.is_stale())
    }

    pub(super) fn tracks_changes(&self) -> bool {
        self.kind == WallKind::Songs
            || self.rules.live()
            || self.order.key == SortKey::Plays
            || self.filters_open
    }

    pub(super) fn scroll_start(&self) -> f32 {
        self.panel.scroll_start.value
    }

    pub(super) fn panel_height(&self) -> f32 {
        if !self.available() {
            return 0.;
        }
        let mut height = if self.style.list() && self.total > 0 {
            songs::HEAD
        } else {
            0.
        };
        height += self.panel.terms.value + self.panel.body.value;
        height
    }

    pub(super) fn result_transition(&self) -> Option<AnyElement> {
        let alpha = self.panel.veil.value;
        if self.panel.pending.is_none() && alpha == 0. {
            return None;
        }
        Some(
            div()
                .absolute()
                .inset_0()
                .bg(gpui::Rgba {
                    a: alpha,
                    ..theme::bg()
                })
                .when(self.panel.pending.is_some(), |layer| layer.occlude())
                .into_any_element(),
        )
    }

    pub(super) fn animate_panel(
        &mut self,
        now: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let terms = self.rules.active().next().is_some();
        let target = if !self.filters_open {
            0.
        } else if self.filter_search.is_some() {
            DETAIL
        } else {
            QUICK
        };
        let snap = std::mem::take(&mut self.panel.snap);
        let instant = snap
            || cx.reduce_motion()
            || !self.available()
            || (self.kind == WallKind::Artists && !self.listening_supported());
        let terms_moving = self
            .panel
            .terms
            .advance(if terms { TERMS } else { 0. }, now, instant);
        let body_moving = self.panel.body.advance(target, now, instant);
        let at_start = self.top <= self.scroll_start();
        let collapsing = self.panel.scroll_start.advance(
            if self.available() && target > 0. {
                COLLAPSE
            } else {
                0.
            },
            now,
            instant,
        );
        if at_start && !snap {
            self.top = self.scroll_start();
        }
        if !self.filters_open && self.panel.body.value == 0. {
            self.close_filter_search(window, cx);
        }
        let dim = self.panel.veil.dim(self.panel.pending, now, instant);
        self.panel.opacity = 1.;
        if let Some(at) = self.panel.mode_at {
            if instant || crate::moves::since(at, now) >= 160. {
                self.panel.mode_at = None;
            } else {
                self.panel.opacity = crate::moves::ease_out(crate::moves::since(at, now) / 160.);
                window.request_animation_frame();
            }
        }
        if terms_moving || body_moving || collapsing || dim {
            window.request_animation_frame();
        }
    }

    #[cfg(test)]
    pub(crate) fn filter_panel_width(&self) -> f32 {
        self.panel.body.value
    }

    /// Clears and drops the inline filter search field, discarding any active
    /// OS IME composition session before the field disappears.
    pub(crate) fn close_filter_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((field, sub)) = self.filter_search.take() {
            drop(sub);
            field.update(cx, |f, cx| f.clear(window, cx));
        }
    }

    /// Drops the inline filter search field when no `&Window` is in scope,
    /// still discarding any active OS IME composition through the field's window.
    pub(super) fn drop_filter_search(&mut self, cx: &mut Context<Self>) {
        if let Some((field, sub)) = self.filter_search.take() {
            drop(sub);
            field.update(cx, |f, cx| f.clear_quiet(cx));
        }
    }

    pub(crate) fn toggle_filters(&mut self, cx: &mut Context<Self>) {
        if self.is_stale() {
            return;
        }
        self.filters_open = !self.filters_open;
        if self.filters_open {
            self.drop_filter_search(cx);
            self.prepare_filters();
            self.panel_time = self.rules.at.unwrap_or_else(crate::away::now_ms);
            if self.heard_library_revision > self.library_revision {
                self.schedule_replace(cx);
            } else {
                self.count_options(cx);
            }
        } else {
            // Keep the outgoing view intact until the drawer has closed.
            self.counts.queued.clear();
            self.panel.artist_request = None;
            cx.emit(Choice::Focus);
        }
        cx.notify();
    }

    /// Discard queued work when a different collection, session or revision takes over.
    /// An edit in one group can reuse the requests already running for that group.
    pub(super) fn count_options(&mut self, cx: &mut Context<Self>) {
        if !self.filters_open || !self.open {
            return;
        }
        let visible = self.shown_groups(cx);
        let counts = &mut self.counts;
        counts.wanted = visible
            .into_iter()
            .flat_map(|(_, choices)| choices)
            .filter(|r| !matches!(r, Artist(_)) && !self.rules.conflicts(*r))
            .map(|rule| self.rules.change(rule, true, self.panel_time))
            .collect();
        counts
            .values
            .retain(|rules, _| counts.wanted.contains(rules));
        counts.queued = counts
            .wanted
            .iter()
            .filter(|rule| {
                !counts.values.contains_key(rule)
                    && !counts.pending.contains(&(counts.generation, **rule))
            })
            .copied()
            .collect();
        self.pump_counts(cx);
    }

    fn pump_counts(&mut self, cx: &mut Context<Self>) {
        let Some(net) = &self.net else { return };
        let kind = self.kind;
        while self.filters_open && self.open && self.counts.pending.len() < 3 {
            let Some(rules) = self.counts.queued.pop() else {
                break;
            };
            let key = (self.counts.generation, rules);
            self.counts.pending.insert(key);
            let client = net.client.clone();
            let sort = kind.default_order().key;
            let read = net
                .rt()
                .spawn(async move { rules.query(kind, sort).list(&client, 0, 0, false).await });
            cx.spawn(async move |this, cx| {
                let result = read.await;
                let _ = this.update(cx, |wall, cx| {
                    wall.counts.pending.remove(&key);
                    if key.0 == wall.counts.generation
                        && wall.counts.wanted.contains(&rules)
                        && let Ok(Ok(page)) = result
                    {
                        if page.catalog_revision == wall.revision
                            && (!rules.live()
                                || page.library_revision == wall.library_revision
                                || (!wall.rules.by_match()
                                    && page.library_revision >= wall.library_revision
                                    && page.library_revision <= wall.match_revision))
                        {
                            wall.counts.values.insert(rules, page.total);
                            cx.notify();
                        } else if wall.open
                            && wall.replacing.is_none()
                            && (page.catalog_revision > wall.revision
                                || page.library_revision > wall.library_revision)
                        {
                            wall.schedule_replace(cx);
                        }
                    }
                    wall.pump_counts(cx);
                });
            })
            .detach();
        }
    }

    pub(super) fn controls(&self, width: f32, cx: &Context<Self>) -> Option<AnyElement> {
        if self.panel_height() == 0. {
            return None;
        }
        let edge = gutter(width);
        let mut panel = div();
        if self.panel.terms.value > 0. {
            // Move the chip toward the title, keeping the same overall inset.
            // At rest this leaves 12 points between the chip and the divider.
            let progress = (self.panel.terms.value / TERMS).min(1.);
            let lift = px(7. * progress);
            panel = panel.child(
                div()
                    .mt(-lift)
                    .mb(lift)
                    .h(px(self.panel.terms.value))
                    .overflow_hidden()
                    .child(self.chips(width, cx).opacity(progress)),
            );
        }
        if self.panel.body.value > 0. {
            let h = self.panel.body.value;
            let mut drawer = div().relative().h(px(h)).overflow_hidden();
            drawer = drawer.child(self.filters(width, cx).opacity((h / QUICK).clamp(0., 1.)));
            if !self.filters_open {
                drawer = drawer.child(div().absolute().inset_0().block_mouse_except_scroll());
            }
            panel = panel.child(drawer);
        }
        if self.style.list() && self.total > 0 {
            panel = panel.child(if self.kind == WallKind::Songs {
                self.columns(width, cx)
            } else {
                let artists = self.kind == WallKind::Artists;
                div()
                    .h(px(songs::HEAD))
                    .px(px(edge))
                    .flex()
                    .items_center()
                    .gap(px(LIST_GAP))
                    .text_size(px(13.))
                    .line_height(px(18.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::dim())
                    .child(
                        div()
                            .flex_1()
                            .ml(px(self.style.side() + LIST_GAP))
                            .child(if artists { "Artist" } else { "Album" }),
                    )
                    .when(self.tile_plays(), |h| {
                        h.child(div().w(px(96.)).text_right().child("Plays"))
                    })
                    .child(
                        div()
                            .w(px(if artists { 108. } else { 76. }))
                            .pr(px(12.))
                            .text_right()
                            .child(if artists { "Albums" } else { "Released" }),
                    )
                    .into_any_element()
            });
        }
        Some(panel.into_any_element())
    }
}
#[derive(Default)]
pub(super) struct Panel {
    body: motion::Slide,
    scroll_start: motion::Slide,
    terms: motion::Slide,
    group: Group,
    names: HashMap<ArtistId, String>,
    artists: Vec<(ArtistId, String)>,
    offset: usize,
    total: usize,
    pub(super) artist_request: Option<gpui::Task<()>>,
    failed: bool,
    year: u16,
    decade: u16,
    mode_at: Option<Instant>,
    opacity: f32,
    pub(super) pending: Option<Instant>,
    pub(super) snap: bool,
    veil: motion::Slide,
    pub(super) lists: Vec<ListSupport>,
}

impl Panel {
    // Keep the last known capabilities while a satellite is disconnected.
    pub(super) fn note_lists(
        &mut self,
        role: ServerRole,
        hub: Option<u32>,
        lists: Vec<ListSupport>,
    ) {
        if role != ServerRole::Satellite || hub.is_some() {
            self.lists = lists;
        }
    }

    pub(super) fn supports_match(&self, kind: WallKind) -> bool {
        kind == WallKind::Albums
            && self.lists.iter().any(|list| {
                list.kind == ListKind::Albums && list.predicates.contains(&PredicateName::Match)
            })
    }

    pub(super) fn supports_listening(&self, kind: WallKind) -> bool {
        let kind = match kind {
            WallKind::Artists => ListKind::Artists,
            WallKind::Albums => ListKind::Albums,
            WallKind::Songs => ListKind::Tracks,
        };
        self.lists.iter().any(|list| {
            list.kind == kind
                && list.sorts.contains(&SortKey::Plays)
                && list.predicates.contains(&PredicateName::Plays)
                && list.predicates.contains(&PredicateName::PlayedDuring)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnect_does_not_downgrade_the_filter_panel() {
        let mut panel = Panel::default();
        for (satellite, hub, enabled) in [
            (19, None, false),
            (19, Some(19), true),
            (19, None, true),
            (19, Some(18), false),
            (18, Some(19), false),
        ] {
            let role = ServerRole::Satellite;
            panel.note_lists(role, hub, ListSupport::for_server(role, satellite, hub));
            for kind in WallKind::ALL {
                assert_eq!(panel.supports_listening(kind), enabled);
            }
        }
    }

    #[test]
    fn only_album_lists_with_match_offer_the_two_states() {
        let mut panel = Panel::default();
        assert!(!panel.supports_match(WallKind::Albums));
        for (satellite, hub, offered) in [(24, 23, false), (23, 24, false), (24, 24, true)] {
            panel.lists = ListSupport::for_server(ServerRole::Satellite, satellite, Some(hub));
            assert_eq!(panel.supports_match(WallKind::Albums), offered);
        }
        panel.lists = ListSupport::all();
        assert!(panel.supports_match(WallKind::Albums));
        assert!(!panel.supports_match(WallKind::Artists));
        assert!(!panel.supports_match(WallKind::Songs));
        let review = Rules::default().toggle(NeedsReview, 0);
        let unmatched = review.toggle(Unmatched, 0);
        for (rules, state) in [
            (review, MatchState::Review),
            (unmatched, MatchState::Unmatched),
        ] {
            assert!(rules.live());
            assert_eq!(
                rules.filter().map(|f| f.predicate),
                Some(Predicate::Match { state })
            );
        }
    }

    #[test]
    fn thresholds_follow_the_period_without_changing_lifetime_status() {
        let all = Rules::default().toggle(Heard(true), 1).toggle(Plays(10), 2);
        let month = During(2024, Some(2));
        let scoped = all.toggle(month, 3);
        let predicate = scoped.filter().unwrap_or_else(|| unreachable!()).predicate;
        assert_eq!(
            predicate,
            Predicate::All {
                of: vec![
                    Predicate::Plays {
                        at_least: Some(1),
                        at_most: None
                    },
                    Predicate::PlayedDuring {
                        year: 2024,
                        month: Some(2),
                        at_least: Some(10)
                    }
                ]
            }
        );
        assert_eq!(scoped.toggle(month, 4), all);
        assert_eq!(
            Rules::default()
                .toggle(Heard(false), 1)
                .filter()
                .map(|f| f.predicate),
            Some(Predicate::Plays {
                at_least: None,
                at_most: Some(0)
            })
        );
    }

    #[test]
    fn never_played_excludes_positive_counts_in_either_order() {
        let unheard = Rules::default().toggle(Heard(false), 1);
        for rule in [Plays(2), During(2020, None)] {
            assert_eq!(unheard.toggle(rule, 2), unheard);
            let heard = Rules::default().toggle(rule, 1);
            assert_eq!(heard.toggle(Heard(false), 2), heard);
        }
    }

    #[test]
    fn loose_tracks_replace_the_release_type() {
        let rules = Rules::default()
            .toggle(Type(RecordType::Single), 0)
            .toggle(Loose, 1);
        assert_eq!(
            rules.filter().map(|f| f.predicate),
            Some(Predicate::NoRecord)
        );
        assert_eq!(
            rules.toggle(Type(RecordType::Album), 2).choice(Kind),
            Some(Type(RecordType::Album))
        );
    }

    #[test]
    fn replay_after_a_query_uses_a_new_upper_bound() {
        let old = Rules::default().toggle(Played(30), 123);
        assert_eq!(old.instant(), Some(123));
        let fresh = old.refreshed(999);
        assert_eq!(fresh.instant(), Some(999));
        assert_eq!(old.filter(), fresh.filter());
        assert_eq!(
            fresh.toggle(Played(30), 999).refreshed(1000).instant(),
            None
        );
    }

    #[test]
    fn a_choice_replaces_only_its_group() {
        let ep = Type(RecordType::Ep);
        let base = Rules::default().toggle(ep, 1).toggle(Stars(80), 2);
        let played = base.toggle(Played(30), 3);
        let edited = played.toggle(Played(90), 4);
        assert_eq!(edited.at, Some(3));
        assert_eq!(
            edited.active().collect::<Vec<_>>(),
            vec![Played(90), ep, Stars(80)]
        );
        assert_eq!(edited.toggle(Played(90), 5), base);
        assert!(base.toggle(ep, 6).toggle(Stars(80), 7).filter().is_none());
        assert!(!Rules::default().toggle(Added(30), 8).live());
    }
}
