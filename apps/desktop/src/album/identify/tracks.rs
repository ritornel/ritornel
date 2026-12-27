//! The hub has already paired and tested the tracks. Keep its order and
//! highlight only the differences it found.

use super::View;
use crate::{
    theme,
    words::{self, plural},
};
use gpui::{
    Div, InteractiveElement, ParentElement, StatefulInteractiveElement, Styled, div,
    prelude::FluentBuilder, px,
};
use ritornel_contract::{AlbumCandidate, ComparedRow, ComparedTrack, Comparison, MatchComparisons};

pub(super) fn album_facts(album: &AlbumCandidate, local: u32) -> Div {
    let mut facts = vec![album.artist.clone()];
    facts.extend(album.year.map(|y| y.to_string()));
    facts.extend(album.kinds.iter().cloned());
    let mut line = div()
        .flex()
        .items_center()
        .text_size(px(theme::text::LABEL))
        .child(div().min_w_0().truncate().child(facts.join(" · ")));
    for (i, count) in album.track_counts.iter().enumerate() {
        line = line.child(if i == 0 { " · " } else { ", " }).child(
            div()
                .when(*count == local, |n| n.text_color(theme::ink()))
                .child(count.to_string()),
        );
    }
    line.when(!album.track_counts.is_empty(), |line| line.child(" tracks"))
        .child(format!(" · {}", plural(album.editions.into(), "edition")))
}

pub(super) fn edition(of: &Comparison, current: bool) -> String {
    let album = &of.candidate;
    let mut facts = Vec::new();
    if current {
        facts.push("Current".into());
    }
    facts.extend(album.year.map(|y| y.to_string()));
    facts.extend(album.country.clone());
    facts.extend(album.formats.iter().map(|format| format.trim().to_owned()));
    facts.push(plural(album.track_count.into(), "track"));
    if of.pressings > 1 {
        facts.push(plural(of.pressings.into(), "pressing"));
    }
    facts.extend([album.title.clone(), album.artist.clone()]);
    facts.retain(|s| !s.is_empty());
    facts.join(" · ")
}

fn diagnosis(of: &Comparison, view: &View) -> String {
    let misfit = of
        .misfit
        .as_deref()
        .map(|code| words::credits::reason(code).unwrap_or("Different edition"));
    if of.rows.is_empty() {
        // Both calls can run out of room. Only Review can also lack a saved
        // track list, and a misfit means the hub did compare the tracks.
        let omitted = "Track list didn’t fit in this comparison";
        return match misfit {
            Some(why) => format!("{why} · {omitted}"),
            None if *view == View::Review => "Track list unavailable for this suggestion".into(),
            None => omitted.into(),
        };
    }
    let mut extras = 0;
    let mut missing = 0;
    let mut agree = 0;
    for row in &of.rows {
        if row.local.is_none() {
            missing += 1;
        } else if row.candidate.is_none() {
            extras += 1;
        } else if !row.title_differs && !row.length_differs {
            agree += 1;
        }
    }
    let mut facts = Vec::new();
    if extras > 0 {
        facts.push(plural(extras, "extra file"));
    }
    if missing > 0 {
        facts.push(plural(missing, "missing file"));
    }
    let total = of.rows.len() as u64 - extras;
    if facts.is_empty() {
        if let Some(why) = misfit {
            facts.push(why.into());
        } else if agree == total {
            return format!("Fits all {}", plural(total, "track"));
        }
    }
    facts.push(format!("{agree} of {} match", plural(total, "track")));
    facts.join(" · ")
}

fn cell(track: Option<&ComparedTrack>, row: &ComparedRow, absent: &'static str) -> Div {
    let cell = div().flex_1().min_w_0().flex().items_center().gap(px(8.));
    let Some(track) = track else {
        return cell.debug_selector(move || absent.into()).child(absent);
    };
    let emphasis = |different| {
        div().when(different, |part| {
            part.text_color(theme::ink())
                .font_weight(theme::text::WEIGHT_MEDIUM)
        })
    };
    cell.child(
        div()
            .w(px(26.))
            .text_right()
            .child(track.number.to_string()),
    )
    .child(
        emphasis(row.title_differs)
            .when(row.title_differs, |title| {
                title.debug_selector(|| "different-title".into())
            })
            .flex_1()
            .min_w_0()
            .truncate()
            .child(track.title.clone()),
    )
    .child(
        emphasis(row.length_differs)
            .flex_none()
            .w(px(64.))
            .text_right()
            .when(row.length_differs, |length| {
                length.debug_selector(|| "different-length".into())
            })
            .when(track.length_ms.is_none(), |length| {
                length.debug_selector(|| "unknown-length".into())
            })
            .child(track.length_ms.map_or_else(|| "—".into(), words::clock)),
    )
}

pub(super) fn table(of: &Comparison, index: usize, result: &MatchComparisons, view: &View) -> Div {
    let details = words::credits::comparison_details(result, &of.candidate);
    let diagnosis = diagnosis(of, view);
    let title = div()
        .flex_none()
        .text_color(theme::ink())
        .font_weight(theme::text::WEIGHT_MEDIUM)
        .debug_selector(move || format!("diagnosis-{index}"))
        .child(diagnosis);
    if of.rows.is_empty() && details.is_none() {
        return title;
    }
    let pair = || {
        div()
            .flex()
            .font_features(crate::bar::tabular())
            .gap(px(28.))
            .py(px(4.))
    };
    let (local, theirs) = details.unwrap_or_else(|| ("Your files".into(), "MusicBrainz".into()));
    let headings = pair()
        .debug_selector(|| "comparison-headings".into())
        .flex_none()
        .text_size(px(theme::text::LABEL))
        .child(div().flex_1().min_w_0().truncate().child(local))
        .child(div().flex_1().min_w_0().truncate().child(theirs));
    let table = div().flex().flex_col().min_h_0().gap(px(6.)).child(title);
    if of.rows.is_empty() {
        return table.child(headings);
    }
    let discs = |row: &ComparedRow| {
        (
            row.local.as_ref().map(|t| t.disc),
            row.candidate.as_ref().map(|t| t.disc),
        )
    };
    let mut previous = (None, None);
    let multiple = of.rows.iter().any(|row| {
        let (left, right) = discs(row);
        left > Some(1) || right > Some(1)
    });
    let mut list = div()
        .id(("track-comparison", index))
        .debug_selector(|| "track-comparison".into())
        .overflow_y_scroll();
    for row in &of.rows {
        if multiple {
            let (left, right) = discs(row);
            let heading = |disc: Option<u32>, last: &mut Option<u32>| {
                let disc = disc.filter(|n| Some(*n) != *last)?;
                *last = Some(disc);
                Some(
                    div()
                        .debug_selector(move || format!("compare-disc-{disc}"))
                        .child(format!("Disc {disc}")),
                )
            };
            let local = heading(left, &mut previous.0);
            let candidate = heading(right, &mut previous.1);
            if local.is_some() || candidate.is_some() {
                list = list.child(
                    pair()
                        .mt(px(6.))
                        .text_color(theme::ink())
                        .child(div().flex_1().children(local))
                        .child(div().flex_1().children(candidate)),
                );
            }
        }
        list = list.child(
            pair()
                .child(cell(row.local.as_ref(), row, "Missing file"))
                .child(cell(row.candidate.as_ref(), row, "Not on this edition")),
        );
    }
    table
        .child(headings.border_b_1().border_color(theme::line()))
        .child(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_keeps_the_reason_when_tracks_are_omitted() -> Result<(), serde_json::Error> {
        let mut of = serde_json::from_value::<Comparison>(serde_json::json!({
            "candidate":{"title":"Blue Lane", "artist":"The Night Charts", "formats":[],
                "trackCount":200},
            "rows":[], "pressings":1
        }))?;
        let album = ritornel_contract::ExternalId {
            scheme: "tin:album".into(),
            value: "a1".into(),
        };
        let editions = View::Editions(album.clone());
        assert_eq!(
            diagnosis(&of, &View::Review),
            "Track list unavailable for this suggestion"
        );
        assert_eq!(
            diagnosis(&of, &editions),
            "Track list didn’t fit in this comparison"
        );
        of.misfit = Some("lengths".into());
        for view in [View::Review, View::Current(album), editions] {
            assert_eq!(
                diagnosis(&of, &view),
                "Track lengths differ · Track list didn’t fit in this comparison"
            );
        }
        Ok(())
    }

    #[test]
    fn diagnosis_counts_agreements_and_gaps() -> Result<(), serde_json::Error> {
        let mut of = serde_json::from_value::<Comparison>(serde_json::json!({
            "candidate":{"title":"Blue Lane", "artist":"The Night Charts", "formats":[" CD "," "],
                "country":"FR", "year":2010, "trackCount":2},
            "rows":[], "pressings":3
        }))?;
        assert!(edition(&of, false).starts_with("2010 · FR · CD · 2 tracks · 3 pressings"));
        assert!(edition(&of, true).starts_with("Current · 2010 · FR · CD · 2 tracks"));
        let track = ComparedTrack {
            title: "Folding Glass".into(),
            disc: 1,
            number: 1,
            length_ms: None,
        };
        let row = ComparedRow {
            local: Some(track.clone()),
            candidate: Some(track),
            title_differs: false,
            length_delta_ms: None,
            length_differs: false,
        };
        of.rows = vec![row.clone(); 2];
        assert_eq!(diagnosis(&of, &View::Review), "Fits all 2 tracks");
        of.rows.push(ComparedRow {
            candidate: None,
            ..row.clone()
        });
        assert_eq!(
            diagnosis(&of, &View::Review),
            "1 extra file · 2 of 2 tracks match"
        );
        of.rows.pop();
        of.rows.push(ComparedRow { local: None, ..row });
        assert_eq!(
            diagnosis(&of, &View::Review),
            "1 missing file · 2 of 3 tracks match"
        );
        Ok(())
    }
}
