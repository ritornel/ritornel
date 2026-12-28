//! The three disc sections and their shared progress strip.
#![forbid(unsafe_code)]

use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, Div, FontWeight, InteractiveElement, KeyDownEvent, ParentElement, Role as A11yRole,
    SharedString, Stateful, StatefulInteractiveElement, Styled, div, px, relative,
};
use ritornel_contract::{
    DiscDetail, DiscDriveState as State, DiscEdition, DiscLookupAction as Lookup,
    DiscManualMetadata, DiscMetadataSource, DiscPhase, DiscTimeRange, DiscTrackDetail as Track,
    DiscTrackState,
};
use ritornel_ui::{InteractiveExt as _, step_focus};

use super::drives::{Act, Item, View};
use super::{DevicesPage, chrome, rows};
use crate::button::{Button, Role};
use crate::history::flow::Month;
use crate::marks::{Mark, said};
use crate::theme::{self, Status};
use crate::words::{clock, plural};

fn audio_tracks(disc: &DiscDetail) -> impl Iterator<Item = &Track> {
    disc.htoa.iter().chain(&disc.tracks).filter(|t| !t.is_data)
}

pub(super) fn audio_totals(disc: &DiscDetail) -> (u64, u64) {
    audio_tracks(disc).fold((0, 0), |(count, ms), t| (count + 1, ms + t.duration_ms))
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
    let mut parts = date.split('-');
    let year = parts.next().unwrap_or(date);
    let month = parts
        .next()
        .and_then(|month| Month::from_index(month.parse::<usize>().ok()?.checked_sub(1)?))
        .map(Month::full_name);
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

/// The disc as a bar: a piece for each track at its true length, filled as it
/// is read and coloured once it is judged.
fn bar(disc: &DiscDetail) -> Div {
    let tracks: Vec<_> = disc.htoa.iter().chain(&disc.tracks).collect();
    let total: u64 = tracks.iter().map(|track| track.duration_ms).sum();
    div()
        .debug_selector(|| "cd-bar".into())
        .h(px(9.))
        .flex()
        .gap(px(2.))
        .children(tracks.iter().enumerate().map(|(at, track)| {
            let part = |of: u64, all: u64| of as f32 / all.max(1) as f32;
            let color = match track.state {
                DiscTrackState::Verified
                | DiscTrackState::Repaired
                | DiscTrackState::Consistent => theme::ok(),
                DiscTrackState::Uncertain => theme::need(),
                _ => theme::working(),
            };
            let (first, last) = (at == 0, at + 1 == tracks.len());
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

fn speed(hundredths: u32) -> String {
    format!("{:.1}×", f64::from(hundredths) / 100.)
}

fn eta(ms: u64) -> String {
    if ms < 60_000 {
        format!("{} s left", ms.div_ceil(1000))
    } else {
        format!("{} min left", ms.div_ceil(60_000))
    }
}

fn interval(range: &DiscTimeRange) -> String {
    let stamp = |ms| format!("{:02}:{:02}", ms / 60_000, ms / 1000 % 60);
    let start = stamp(range.position_ms);
    let end = stamp(range.position_ms.saturating_add(range.duration_ms));
    if start == end {
        start
    } else {
        format!("{start}–{end}")
    }
}

fn edition_count(n: u32, looking: bool) -> String {
    match n {
        0 if looking => "Looking up".into(),
        0 => "None found".into(),
        _ => plural(n.into(), "edition"),
    }
}

fn legend(item: &Item, disc: &DiscDetail) -> Div {
    let mut details = Vec::new();
    let mut phase = String::new();
    if let Some(d) = item.drive() {
        if d.away {
            phase = "Waiting for drive".into();
        } else if item.busy() || d.phase.is_some() {
            phase = match d.phase {
                Some(DiscPhase::Reading) => "Reading",
                Some(DiscPhase::ReadingAgain) => "Rereading",
                Some(DiscPhase::Settling) => "Comparing reads",
                Some(DiscPhase::Repairing) => "Repairing",
                Some(DiscPhase::Encoding) => "Encoding",
                Some(DiscPhase::Scanning) => "Importing",
                Some(DiscPhase::Calibrating) => "Calibrating",
                Some(DiscPhase::Verifying) => "Verifying",
                _ if d.state == State::Identifying => "Identifying disc",
                _ if d.state == State::Calibrating => "Calibrating",
                _ if d.state == State::Adding => "Adding to library",
                _ => "Starting",
            }
            .into();
            if matches!(d.phase, Some(DiscPhase::Reading | DiscPhase::ReadingAgain))
                && let Some(t) = disc
                    .htoa
                    .iter()
                    .chain(&disc.tracks)
                    .find(|t| t.state == DiscTrackState::Reading)
            {
                phase.push_str(&format!(" · Track {:02}", t.number));
            }
            details.extend(d.progress_percent.map(|n| format!("{n}%")));
            details.extend(d.speed_x100.map(speed));
            details.extend(d.remaining_duration_ms.map(eta));
        }
    }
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
        .child(div().min_w_0().truncate().child(phase))
        .child(div().flex_none().child(details.join(" · ")))
}

fn status(t: &Track, phase: Option<&DiscPhase>) -> (Status, String) {
    use DiscTrackState::*;
    let reread = matches!(phase, Some(DiscPhase::ReadingAgain | DiscPhase::Settling));
    let damage = seconds(t.damaged_duration_ms);
    match t.state {
        _ if t.is_data => (Status::Quiet, "Data track".into()),
        Data => (Status::Quiet, "Data track".into()),
        Skipped => (Status::Quiet, "Skipped".into()),
        Reading if reread => (Status::Working, "Rereading".into()),
        Reading => (Status::Working, "Reading".into()),
        Read if phase == Some(&DiscPhase::Settling) => (Status::Working, "Rereading".into()),
        Read => (Status::Quiet, "Read once".into()),
        Verified => (Status::Ok, "Verified".into()),
        Consistent => (Status::Ok, "Read twice, matched".into()),
        Repaired => (Status::Ok, format!("Repaired, {damage}")),
        Uncertain if t.damaged_duration_ms == 0 => (Status::Need, "Differs from other rips".into()),
        Uncertain => (Status::Need, format!("{damage} unreadable")),
        _ => (Status::Quiet, String::new()),
    }
}

fn evidence(t: &Track) -> String {
    let mut facts = Vec::new();
    for (version, count) in [("v1", t.accurate_rip_v1), ("v2", t.accurate_rip_v2)] {
        if let Some(n) = count {
            facts.push(format!("AR {version} {n}/{}", t.accurate_rip_total));
        }
    }
    if let Some(shift) = t.accurate_rip_shift {
        facts.push(format!("Shift {shift:+}"));
    }
    if t.ctdb_total > 0 {
        facts.push(format!("CTDB {}/{}", t.ctdb, t.ctdb_total));
    }
    let test = match (t.test_copy_inconclusive, t.test_copy_verified) {
        (true, _) => Some("Inconclusive"),
        (_, Some(true)) => Some("OK"),
        (_, Some(false)) => Some("Mismatch"),
        _ => None,
    };
    if let Some(test) = test {
        facts.push(format!("Test & Copy {test}"));
    }
    for (n, label) in [
        (t.reread_sectors, "sectors reread"),
        (t.voted_sectors, "sectors voted"),
        (t.repaired_samples, "samples repaired"),
        (t.missing_edge_samples, "edge samples missing"),
    ] {
        if n > 0 {
            facts.push(format!("{n} {label}"));
        }
    }
    facts.join(" · ")
}

struct Titles<'a> {
    edition: Option<&'a DiscEdition>,
    manual: Option<&'a DiscManualMetadata>,
}

impl Titles<'_> {
    fn track(&self, t: &Track, at: usize) -> (String, String) {
        if t.number == 0 {
            return ("Hidden track".into(), String::new());
        }
        let manual = self
            .manual
            .and_then(|m| m.tracks.iter().find(|s| s.number == t.number));
        let title = manual
            .map(|m| &m.title)
            .or_else(|| self.edition?.titles.get(at))
            .cloned()
            .unwrap_or_else(|| format!("Track {}", t.number));
        let album_artist = self
            .manual
            .map(|m| &m.artist)
            .or_else(|| Some(&self.edition?.artist));
        let artist = match manual {
            Some(m) => m.artist.as_ref(),
            None => self.edition.and_then(|e| e.track_artists.get(at)),
        };
        let mut tags: Vec<_> = artist
            .filter(|a| Some(*a) != album_artist && !a.is_empty())
            .map(String::as_str)
            .into_iter()
            .collect();
        for (flag, label) in [
            (t.pre_emphasis, "Pre-emphasis"),
            (t.hdcd, "HDCD"),
            (t.copy_permitted, "Copy permitted"),
            (t.four_channel, "4ch"),
        ] {
            if flag {
                tags.push(label);
            }
        }
        (title, tags.join(" · "))
    }
}

fn edition_facts(e: &DiscEdition, barcode: Option<&str>) -> String {
    let mut facts: Vec<_> = [
        e.label.clone(),
        e.catalog_number.clone(),
        e.country.as_deref().map(country).map(str::to_owned),
        e.date.as_deref().map(day),
        e.media_format.clone(),
    ]
    .into_iter()
    .flatten()
    .collect();
    if e.disc_total > 1 {
        facts.push(format!("Disc {} of {}", e.disc_number, e.disc_total));
    }
    facts.extend(
        [e.disc_subtitle.clone(), e.packaging.clone(), e.note.clone()]
            .into_iter()
            .flatten(),
    );
    if let Some(code) = &e.barcode {
        facts.push(if barcode == Some(code) {
            format!("{code} · Barcode match")
        } else {
            code.clone()
        });
    }
    facts.join(" · ")
}

impl DevicesPage {
    pub(super) fn disc_sections(
        &self,
        item: &Item,
        disc: &DiscDetail,
        view: View,
        cx: &Context<Self>,
    ) -> (Div, Div) {
        let drives = self.drives.read(cx);
        let manual = drives.manual(item, disc);
        let edition = drives.edition(item, disc).filter(|_| manual.is_none());
        let header = div()
            .mt(px(18.))
            .child(bar(disc))
            .child(legend(item, disc))
            .child(self.disc_tiles(item, disc, edition, view, cx));
        let titles = Titles { manual, edition };
        let body = match view {
            View::Edition => self.editions(item, disc, edition, cx),
            View::Tracks | View::Verified => {
                let verified = view == View::Verified;
                let mut list = div();
                if verified {
                    let mut head = div().flex().items_center().justify_between().mb(px(8.));
                    let label = match disc.last_verify_ok {
                        Some(true) => "Verification passed",
                        Some(false) => "Verification failed",
                        None => "AccurateRip · CTDB · Test & Copy",
                    };
                    head = head.child(rows::line(label));
                    if let Some(id) = item.rip_id().filter(|_| disc.log_available) {
                        head = head.child(self.log_button("cd-verified-log", id, cx).compact());
                    }
                    list = list.child(head);
                }
                let all = disc
                    .htoa
                    .iter()
                    .map(|t| (0, t))
                    .chain(disc.tracks.iter().enumerate());
                list.children(all.map(|(at, t)| {
                    let (title, tags) = titles.track(t, at);
                    let phase = item.drive().and_then(|d| d.phase.as_ref());
                    let (tone, words) = status(t, phase);
                    let retry = item.state() == &State::Held
                        && t.state == DiscTrackState::Uncertain
                        && t.number != 0
                        && item.drive().is_some();
                    let mut lines = div().flex_1().min_w_0().child(
                        div()
                            .truncate()
                            .text_size(px(13.5))
                            .font_weight(FontWeight(550.))
                            .when(!t.is_data, |line| line.text_color(theme::ink()))
                            .child(title),
                    );
                    if !tags.is_empty() {
                        lines = lines.child(div().truncate().child(tags));
                    }
                    let mut row = div()
                        .flex()
                        .items_center()
                        .min_h(px(36.))
                        .gap(px(12.))
                        .child(
                            div()
                                .w(px(20.))
                                .flex_none()
                                .text_right()
                                .text_color(theme::faint())
                                .child(format!("{:02}", t.number)),
                        )
                        .child(lines)
                        .when(retry, |row| {
                            row.child(
                                self.drive_button(
                                    item,
                                    SharedString::from(format!("cd-retry-{}", t.number)),
                                    "Rip Again",
                                    Role::Quiet,
                                    Act::Rip(Some(t.number)),
                                    cx,
                                )
                                .compact(),
                            )
                        });
                    if !words.is_empty() {
                        row = row.child(
                            div()
                                .flex()
                                .justify_end()
                                .w(px(170.))
                                .min_w_0()
                                .overflow_hidden()
                                .child(said(Mark::here(tone), words)),
                        );
                    }
                    row = row.child(
                        div()
                            .flex_none()
                            .w(px(44.))
                            .text_right()
                            .child(clock(t.duration_ms)),
                    );
                    let mut facts = Vec::new();
                    if verified && !t.is_data {
                        let proof = evidence(t);
                        if !proof.is_empty() {
                            facts.push(proof);
                        }
                    }
                    if matches!(
                        t.state,
                        DiscTrackState::Uncertain | DiscTrackState::Repaired
                    ) {
                        facts.extend(t.suspicious_ranges.iter().map(interval));
                        let more = t
                            .suspicious_ranges_total
                            .saturating_sub(t.suspicious_ranges.len() as u32);
                        if more > 0 {
                            facts.push(format!("{more} more"));
                        }
                    }
                    div()
                        .debug_selector(|| "cd-track".into())
                        .text_size(px(12.5))
                        .text_color(theme::dim())
                        .when(t.is_data, |row| row.opacity(0.7))
                        .child(row)
                        .when(!facts.is_empty(), |row| {
                            row.child(div().pl(px(32.)).pb(px(8.)).child(facts.join(" · ")))
                        })
                }))
            }
        };
        (header, body)
    }

    fn disc_tiles(
        &self,
        item: &Item,
        disc: &DiscDetail,
        edition: Option<&DiscEdition>,
        view: View,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let (total, length) = audio_totals(disc);
        let verified = audio_tracks(disc)
            .filter(|t| matches!(t.state, DiscTrackState::Verified | DiscTrackState::Repaired))
            .count();
        let looking = item.state() == &State::Identifying;
        let place = if self.drives.read(cx).manual(item, disc).is_some() {
            "Manual".into()
        } else if let Some(e) = edition {
            let year = e.date.as_deref().and_then(|s| s.get(..4));
            let country = e.country.as_deref().map(country);
            let facts = [country, year]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(", ");
            if facts.is_empty() {
                "Undated".into()
            } else {
                facts
            }
        } else if looking {
            "—".into()
        } else {
            "Unknown".into()
        };
        let tiles = [
            ("Tracks", plural(total, "track"), clock(length)),
            (
                "Edition",
                place,
                edition_count(disc.editions_total, looking),
            ),
            (
                "Verified",
                format!("{verified} of {total}"),
                match disc.known_rips {
                    0 if looking => "Looking up".into(),
                    0 => "No other rips known".into(),
                    n => format!("{} known", plural(n.into(), "other rip")),
                },
            ),
        ];
        const VIEWS: [View; 3] = [View::Tracks, View::Edition, View::Verified];
        div()
            .id("cd-tiles")
            .role(A11yRole::TabList)
            .aria_label("Disc sections")
            .mt(px(16.))
            .flex()
            .gap(px(10.))
            .children(
                VIEWS
                    .into_iter()
                    .zip(tiles)
                    .enumerate()
                    .map(|(at, (part, tile))| {
                        let (label, value, sub) = tile;
                        chrome::Tile {
                            label,
                            of: "cd-tile",
                            on: part == view,
                            quiet: matches!(value.as_str(), "Unknown" | "—"),
                            waits: None,
                            value,
                            sub: div().truncate().text_color(theme::dim()).child(sub),
                        }
                        .draw()
                        .on_key_down(cx.listener(move |page, event: &KeyDownEvent, window, cx| {
                            if let Some(next) =
                                step_focus(&event.keystroke, at, VIEWS.len(), true, window, cx)
                                && let Some(&target) = VIEWS.get(next)
                            {
                                page.show_part(target, cx);
                                cx.stop_propagation();
                            }
                        }))
                        .on_click(cx.listener(move |page, _, _, cx| page.show_part(part, cx)))
                    }),
            )
    }

    fn editions(
        &self,
        item: &Item,
        disc: &DiscDetail,
        chosen: Option<&DiscEdition>,
        cx: &Context<Self>,
    ) -> Div {
        let key = item.key();
        let enabled = item.editable() && self.drives.read(cx).can_change(&key);
        let ids: Rc<[String]> = disc.editions.iter().map(|e| e.edition_id.clone()).collect();
        let mut body = div();
        if item.editable() {
            let mut actions = div().flex().flex_wrap().gap(px(8.)).mb(px(12.));
            for (id, label, lookup) in [
                ("cd-refresh", "Look Up Again", Lookup::Refresh),
                ("cd-fuzzy", "Search Similar", Lookup::Fuzzy),
            ] {
                actions = actions.child(
                    self.drive_button(item, id, label, Role::Secondary, Act::Lookup(lookup), cx)
                        .compact(),
                );
            }
            actions = actions.child(self.edit_button(cx).disabled(!enabled).compact());
            if let Some(url) = disc
                .submit_url
                .clone()
                .filter(|s| s.starts_with("https://musicbrainz.org/"))
            {
                actions = actions.child(
                    Button::new("cd-submit", "Add to MusicBrainz…", Role::Quiet)
                        .compact()
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                );
            }
            body = body.child(actions);
        }
        if ids.is_empty() {
            return body.child(rows::line(if item.state() == &State::Identifying {
                "Looking up"
            } else {
                "No editions found"
            }));
        }
        body.child(
            div()
                .id("cd-editions")
                .role(A11yRole::ListBox)
                .aria_label("Editions")
                .children(disc.editions.iter().enumerate().map(|(at, e)| {
                    let on = chosen.is_some_and(|one| one.edition_id == e.edition_id);
                    let id = e.edition_id.clone();
                    let ids = ids.clone();
                    let (click, keys) = (key.clone(), key.clone());
                    let source = match e.source {
                        DiscMetadataSource::MusicBrainz => "MusicBrainz",
                        DiscMetadataSource::Discogs => "Discogs",
                        DiscMetadataSource::CdText => "CD-Text",
                        DiscMetadataSource::Manual => "Manual",
                        DiscMetadataSource::Unrecognized(ref s) => s.as_str(),
                    };
                    let source = if e.approximate {
                        format!("{source} · Approximate")
                    } else {
                        source.to_owned()
                    };
                    let facts = edition_facts(e, disc.barcode.as_deref());
                    let title = format!("{} · {}", e.title, e.artist);
                    let radio = div()
                        .size(px(16.))
                        .flex_none()
                        .rounded_full()
                        .border(px(if on { 5. } else { 1.5 }))
                        .border_color(if on { theme::acc() } else { theme::faint() });
                    let words = div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(12.))
                                .justify_between()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight(550.))
                                        .child(title.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(theme::dim())
                                        .child(source),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme::dim())
                                .child(facts.clone()),
                        );
                    div()
                        .id(SharedString::from(format!("edition-{id}")))
                        .debug_selector(move || format!("cd-edition-{at}"))
                        .mx(px(-rows::REACH))
                        .px(px(rows::REACH))
                        .py(px(6.))
                        .rounded(px(8.))
                        .role(A11yRole::ListBoxOption)
                        .aria_label(format!("{title} · {facts}"))
                        .aria_selected(on)
                        .when(!enabled, |r| {
                            r.opacity(theme::DISABLED).aria_description("Disabled")
                        })
                        .when(enabled, |r| {
                            r.cursor_pointer()
                                .hover(theme::hovered)
                                .active(theme::pressed)
                                .keyboard_focus(theme::focus_ring())
                                .on_key_down(cx.listener(
                                    move |page, event: &KeyDownEvent, window, cx| {
                                        if let Some(next) = step_focus(
                                            &event.keystroke,
                                            at,
                                            ids.len(),
                                            false,
                                            window,
                                            cx,
                                        ) && let Some(id) = ids.get(next)
                                        {
                                            page.drives.update(cx, |d, cx| d.choose(&keys, id, cx));
                                            cx.stop_propagation();
                                        }
                                    },
                                ))
                                .on_click(cx.listener(move |page, _, _, cx| {
                                    page.drives.update(cx, |d, cx| d.choose(&click, &id, cx));
                                }))
                        })
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .child(radio)
                        .child(words)
                })),
        )
    }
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

    #[test]
    fn audio_totals_include_hidden_audio_but_skip_data() {
        use super::super::tests::{cd_detail, disc_track};
        let mut disc = cd_detail().disc.unwrap_or_else(|| unreachable!());
        disc.htoa = Some(Track {
            number: 0,
            duration_ms: 5_000,
            ..disc_track()
        });
        disc.tracks.push(Track {
            number: 2,
            is_data: true,
            ..disc_track()
        });
        assert_eq!(audio_totals(&disc), (2, 141_000));
    }

    #[test]
    fn live_figures() {
        assert_eq!(eta(42_000), "42 s left");
        assert_eq!(eta(60_000), "1 min left");
        assert_eq!(eta(61_000), "2 min left");
        assert_eq!(speed(1420), "14.2×");
        let range = DiscTimeRange {
            position_ms: 134_000,
            duration_ms: 2_000,
        };
        assert_eq!(interval(&range), "02:14–02:16");
    }

    #[test]
    fn edition_count_is_independent_of_selection() {
        assert_eq!(edition_count(0, true), "Looking up");
        assert_eq!(edition_count(0, false), "None found");
        assert_eq!(edition_count(1, false), "1 edition");
        assert_eq!(edition_count(4, false), "4 editions");
    }

    #[test]
    fn track_status_distinguishes_consistency_from_verification() {
        let mut track = super::super::tests::disc_track();
        assert_eq!(status(&track, None).1, "Read twice, matched");
        track.state = DiscTrackState::Verified;
        assert_eq!(status(&track, None).1, "Verified");
        track.state = DiscTrackState::Uncertain;
        assert_eq!(status(&track, None).1, "Differs from other rips");
        track.damaged_duration_ms = 1400;
        assert_eq!(status(&track, None).1, "1.4 s unreadable");
        track.state = DiscTrackState::Repaired;
        track.damaged_duration_ms = 150;
        assert_eq!(status(&track, None).1, "Repaired, 0.2 s");
        track.is_data = true;
        assert_eq!(status(&track, None).1, "Data track");
    }
}
