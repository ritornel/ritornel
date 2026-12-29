//! The page, sheet and calls over one in-memory session.
use super::*;

fn album(state: &str, outcome: &str) -> Value {
    let mut answer = match state {
        "looking" | "unmatched" => unmatched(outcome),
        _ => credited(vec![], vec![]),
    };
    let row = &mut answer["identification"];
    row["state"] = json!(state);
    row["outcome"] = json!(outcome);
    row["release"]["artist"] = json!("Moss Arcade");
    if outcome == "chosen" {
        row["choiceDecisionId"] = json!(decision(6));
    }
    if outcome == "tie" {
        let a = row["matched"].take();
        let mut b = a.clone();
        b["edition"]["value"] = json!("c2");
        row["tied"] = json!([a, b]);
    }
    answer
}

fn comparisons() -> Value {
    let a = credited(vec![], vec![])["identification"]["matched"].clone();
    let mut b = a.clone();
    b["edition"]["value"] = json!("c2");
    b["country"] = json!("FR");
    let track = json!({"title":"Ink Parade","disc":1,"number":1,"lengthMs":150000});
    let extra = json!({"title":"Dusty Sky","disc":2,"number":1});
    let other = json!({"title":"Warm Lights","disc":1,"number":1,"lengthMs":170000});
    json!({"libraryRevision":5, "more":3, "comparisons":[
        {"candidate":a, "pressings":2, "rows":[
            {"local":track,"candidate":other,"titleDiffers":true,"lengthDiffers":true},
            {"candidate":extra,"titleDiffers":false,"lengthDiffers":false}
        ]},
        {"candidate":b, "pressings":1, "misfit":"track_count", "rows":[
            {"local":track,"candidate":track,"titleDiffers":false,"lengthDiffers":false},
            {"local":extra,"titleDiffers":false,"lengthDiffers":false}
        ]}
    ]})
}

const EDITIONS: &str = "identification.editions";

fn first_page() -> Value {
    let mut page = comparisons();
    page["nextOffset"] = json!(25);
    page["comparisons"][0]["pressings"] = json!(24);
    page
}

fn last_page() -> Value {
    let mut page = comparisons();
    page["more"] = json!(0);
    page["comparisons"][1]["candidate"]["edition"]["value"] = json!("c3");
    page
}

fn results() -> Value {
    json!({"albums":[{
        "album":{"scheme":"tin:album","value":"a1"},
        "title":"Tin Weather","artist":"Moss Arcade","year":1987,
        "kinds":["Album"],"trackCounts":[TRACKS,12],"editions":5
    }]})
}

impl Open<'_> {
    fn wait_for(&mut self, selector: &'static str) {
        self.until(selector, |page| {
            page.identify.as_ref().is_some_and(|s| s.ready())
        });
        assert!(self.drawn(selector), "missing {selector}");
    }

    fn read_only(&mut self) {
        self.page.update(self.cx, |page, cx| {
            let mut net = Net::test_session(page.net.client.clone(), ServerRole::Hub);
            net.changes_library = false;
            page.net = Arc::new(net);
            cx.notify();
        });
        self.draw();
    }

    fn check_no_writes(&self) {
        for method in [
            "identification.refuse",
            "identification.choose",
            "identification.undo",
        ] {
            assert!(self.asked.of(method).is_empty(), "{method}");
        }
    }
}

#[gpui::test]
fn pending_and_unmatched_have_a_section(cx: &mut TestAppContext) {
    let mut open = Open::new(album("looking", "pending"), cx);
    assert!(open.drawn("credits"));
    assert!(!open.drawn("identify-album"));
    let mut next = album("unmatched", "nothing");
    next["identification"]["reason"] = json!("lengths");
    open.plan("albums.credits", Ok(next));
    open.change();
    open.finished();
    assert!(open.drawn("identify-album"));
    open.read_only();
    assert!(!open.drawn("identify-album"));
    assert!(open.drawn("credits"));
}

#[gpui::test]
fn hub_before_contract_24_offers_no_change(cx: &mut TestAppContext) {
    let mut open = Open::new(album("matched", "attached"), cx);
    for (hub, offered) in [(23, false), (24, true)] {
        open.linked_to(Some(hub));
        assert!(open.drawn("not-this-album"));
        assert_eq!(open.drawn("identify-album"), offered);
    }
}

#[gpui::test]
fn manual_choice_has_undo_instead_of_refuse(cx: &mut TestAppContext) {
    let mut open = Open::new(album("matched", "chosen"), cx);
    assert!(open.drawn("undo-choice") && open.drawn("identify-album"));
    assert!(!open.drawn("not-this-album"));
    open.plan("identification.undo", Ok(done(decision(6))));
    open.plan("albums.credits", Ok(album("matched", "attached")));
    open.click("undo-choice");
    open.finished();
    assert_eq!(
        open.asked.of("identification.undo")[0]["decisionId"],
        json!(decision(6))
    );
    assert!(open.drawn("not-this-album") && open.drawn("identify-album"));
    open.read_only();
    assert!(!open.drawn("not-this-album") && !open.drawn("identify-album"));
}

#[gpui::test]
fn review_accepts_the_selected_tie_offline(cx: &mut TestAppContext) {
    let mut open = Open::new(album("review", "tie"), cx);
    open.plan("identification.compare", Ok(comparisons()));
    open.click("identify-album");
    open.wait_for("edition-1");
    assert!(open.drawn("diagnosis-0"));
    assert!(open.drawn("different-title") && open.drawn("different-length"));
    assert!(open.drawn("Missing file") && open.drawn("unknown-length"));
    open.click("edition-1");
    assert!(!open.drawn("different-title") && !open.drawn("different-length"));
    assert!(open.drawn("Not on this edition") && open.drawn("unknown-length"));
    assert!(open.drawn("diagnosis-1") && open.drawn("compare-disc-2"));
    assert_eq!(open.asked.of("identification.compare").len(), 1);
    assert!(open.asked.of("identification.editions").is_empty());
    assert!(open.asked.of("identification.search").is_empty());
    open.plan("identification.choose", Ok(done(decision(6))));
    open.plan("albums.credits", Ok(album("matched", "chosen")));
    open.click("confirm-match");
    open.finished();
    let picked = open.asked.of("identification.choose");
    assert_eq!(picked.len(), 1);
    assert_eq!(picked[0]["mode"], "accept");
    assert_eq!(picked[0]["seen"], "seen-1");
    assert_eq!(picked[0]["named"]["value"], "c2");
    assert!(!open.drawn("identify-sheet"));
    assert!(open.drawn("undo-choice"));
}

#[gpui::test]
fn search_looks_up_edition_with_an_extra_file(cx: &mut TestAppContext) {
    let mut open = Open::new(album("unmatched", "nothing"), cx);
    open.plan("identification.search", Ok(results()));
    open.click("identify-album");
    open.wait_for("album-result-0");
    assert_eq!(
        open.asked.of("identification.search")[0],
        json!({"releaseId":release()})
    );
    open.plan("identification.editions", Ok(comparisons()));
    open.click("album-result-0");
    open.wait_for("edition-1");
    open.click("edition-1");
    assert!(!open.drawn("refuse-edition"));
    assert_eq!(open.asked.of("identification.editions").len(), 1);
    open.plan("identification.choose", Ok(done(decision(6))));
    open.plan("albums.credits", Ok(album("matched", "chosen")));
    open.click("confirm-match");
    open.finished();
    let sent = open.asked.of("identification.choose");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["mode"], "look_up");
    assert_eq!(sent[0]["named"]["value"], "c2");
    assert_eq!(sent[0]["releaseId"], json!(release()));
}

#[gpui::test]
fn paging_keeps_the_selection_and_skips_repeated_editions(cx: &mut TestAppContext) {
    let gate = Gate::on(EDITIONS, 1);
    let mut open = Open::gated(album("matched", "attached"), Some(&gate), cx);
    open.plan(EDITIONS, Ok(first_page()));
    open.click("identify-album");
    open.wait_for("more-editions");
    let mut params = json!({"releaseId":release(), "album":results()["albums"][0]["album"]});
    assert_eq!(open.asked.of(EDITIONS), [params.clone()]);
    open.click("edition-1");
    let mut next = last_page();
    next["nextOffset"] = json!(50);
    next["comparisons"][0]["pressings"] = json!(24);
    next["more"] = json!(1);
    open.plan(EDITIONS, Ok(next));
    open.click("more-editions");
    until(open.cx, "second page requested", |_| {
        open.asked.of(EDITIONS).len() == 2
    });
    open.click("more-editions");
    assert!(open.drawn("diagnosis-1") && open.drawn("edition-0"));
    assert!(!open.drawn("edition-2"));
    gate.release_and_flush(&open.client, open.cx);
    open.wait_for("edition-2");
    params["offset"] = json!(25);
    assert_eq!(open.asked.of(EDITIONS).len(), 2);
    assert_eq!(open.asked.of(EDITIONS)[1], params);
    assert!(!open.drawn("edition-3") && open.drawn("diagnosis-1"));
    open.plan(EDITIONS, Ok(last_page()));
    open.click("more-editions");
    open.wait_for("diagnosis-1");
    params["offset"] = json!(50);
    assert_eq!(open.asked.of(EDITIONS)[2], params);
    assert!(!open.drawn("more-editions") && !open.drawn("edition-3"));
    assert!(!open.drawn("remaining-editions"));
    open.click("edition-2");
    open.plan("identification.choose", Ok(done(decision(7))));
    open.plan("albums.credits", Ok(album("matched", "chosen")));
    open.click("confirm-match");
    open.finished();
    assert_eq!(
        open.asked.of("identification.choose")[0]["named"]["value"],
        "c3"
    );
}

#[gpui::test]
fn retry_keeps_loaded_editions(cx: &mut TestAppContext) {
    let mut open = Open::new(album("unmatched", "nothing"), cx);
    open.plan("identification.search", Ok(results()));
    open.click("identify-album");
    open.wait_for("album-result-0");
    open.plan(EDITIONS, Ok(first_page()));
    open.click("album-result-0");
    open.wait_for("more-editions");
    open.click("edition-1");
    open.plan(EDITIONS, refused(ErrorCode::Unavailable, "offline"));
    open.click("more-editions");
    open.wait_for("edition-error");
    assert!(open.drawn("edition-0") && open.drawn("diagnosis-1"));
    open.plan(EDITIONS, Ok(last_page()));
    open.click("more-editions");
    open.wait_for("edition-2");
    assert!(!open.drawn("edition-error") && open.drawn("diagnosis-1"));
    let sent = open.asked.of(EDITIONS);
    assert_eq!(sent[1]["offset"], 25);
    assert_eq!(sent[1], sent[2]);
    open.check_no_writes();
}

#[gpui::test]
fn late_editions_cannot_follow_a_new_search_or_release(cx: &mut TestAppContext) {
    for change_release in [false, true] {
        let gate = Gate::on(EDITIONS, 1);
        let mut open = Open::gated(album("matched", "attached"), Some(&gate), cx);
        open.plan(EDITIONS, Ok(first_page()));
        open.click("identify-album");
        open.wait_for("more-editions");
        open.plan(EDITIONS, Ok(last_page()));
        open.click("more-editions");
        until(open.cx, "page pending", |_| {
            open.asked.of(EDITIONS).len() == 2
        });
        if change_release {
            let other = about(other_release(), album("matched", "attached"));
            open.show(other_release(), 6, Ok(other));
            assert!(!open.drawn("identify-sheet"));
            open.plan(EDITIONS, Ok(comparisons()));
            open.click("identify-album");
        } else {
            open.click("back-albums");
            let mut found = results();
            found["albums"][0]["album"]["value"] = json!("a2");
            open.plan("identification.search", Ok(found));
            open.click("search-albums");
            open.wait_for("album-result-0");
            open.plan(EDITIONS, Ok(comparisons()));
            open.click("album-result-0");
        }
        open.wait_for("edition-1");
        assert!(!open.drawn("more-editions"));
        open.click("edition-1");
        gate.release_and_flush(&open.client, open.cx);
        open.draw();
        assert!(open.drawn("diagnosis-1") && !open.drawn("edition-2"));
        open.check_no_writes();
        open.click("close-identify");
    }
}

#[gpui::test]
fn suggestion_explains_an_incomplete_lookup_with_matching_tracks(cx: &mut TestAppContext) {
    let mut open = Open::new(album("review", "suggested"), cx);
    let mut result = comparisons();
    let row = result["comparisons"][1]["rows"][0].clone();
    result["comparisons"][0]["rows"] = json!([row]);
    result["step"] = json!("disc_id");
    result["reason"] = json!("incomplete_answer");
    result["localArtist"] = json!("The Night Charts");
    result["localHasDiscLayout"] = json!(true);
    result["comparisons"][0]["candidate"]["formats"] = json!(["Digital Media"]);
    open.plan("identification.compare", Ok(result));
    open.click("identify-album");
    open.wait_for("lookup-note");
    assert!(open.drawn("diagnosis-0") && open.drawn("confirm-match"));
    assert!(!open.drawn("different-title") && !open.drawn("different-length"));
    open.check_no_writes();
}

#[gpui::test]
fn summary_keeps_artist_details_without_an_empty_track_list(cx: &mut TestAppContext) {
    let mut open = Open::new(album("review", "suggested"), cx);
    let mut result = comparisons();
    result["localArtist"] = json!("The Night Charts");
    result["comparisons"][0]["rows"] = json!([]);
    open.plan("identification.compare", Ok(result));
    open.click("identify-album");
    open.wait_for("diagnosis-0");
    assert!(open.drawn("comparison-headings") && !open.drawn("track-comparison"));
    open.click("edition-1");
    assert!(open.drawn("track-comparison"));
}

#[test]
fn artist_comparison_ignores_case_apostrophes_and_conjunctions() -> Result<(), serde_json::Error> {
    let mut result: ritornel_contract::MatchComparisons = serde_json::from_value(comparisons())?;
    let mut candidate = result.comparisons[0].candidate.clone();
    for (local, credit) in [
        ("Björk", "BJÖRK"),
        ("Guns N' Roses", "Guns N’ Roses"),
        ("Simon & Garfunkel", "Simon and Garfunkel"),
    ] {
        result.local_artist = Some(format!(" {local} "));
        candidate.artist = format!(" {credit} ");
        assert_eq!(
            words::comparison_details(&result, &candidate),
            None,
            "{local}"
        );
    }
    Ok(())
}

#[test]
fn comparison_notes_follow_the_selected_pressing() -> Result<(), serde_json::Error> {
    let mut result: ritornel_contract::MatchComparisons = serde_json::from_value(comparisons())?;
    let mut candidate = result.comparisons[0].candidate.clone();
    candidate.formats = vec!["Digital Media".into()];
    assert_eq!(words::lookup(&result), None);
    assert_eq!(words::comparison_details(&result, &candidate), None);
    result.step = Some("toc".into());
    assert_eq!(
        words::lookup(&result).as_deref(),
        Some("Several CDs can share these track lengths")
    );
    result.step = Some("disc_id".into());
    result.reason = Some("incomplete_answer".into());
    assert_eq!(
        words::lookup(&result).as_deref(),
        Some("Some possible matches couldn’t be checked")
    );
    result.step = Some("unknown_step".into());
    result.reason = Some("artist".into());
    assert_eq!(words::lookup(&result).as_deref(), Some("Different artist"));
    result.local_artist = Some(" The Night Charts ".into());
    candidate.artist = " Moss Arcade ".into();
    result.local_has_disc_layout = Some(true);
    assert_eq!(
        words::comparison_details(&result, &candidate),
        Some((
            "Your files · CD rip · The Night Charts".into(),
            "MusicBrainz · Digital Media · Moss Arcade".into()
        ))
    );
    candidate.formats = vec!["CD".into()];
    assert_eq!(
        words::comparison_details(&result, &candidate),
        Some((
            "Your files · The Night Charts".into(),
            "MusicBrainz · Moss Arcade".into()
        ))
    );
    result.local_artist = Some(" moss arcade ".into());
    for cd in [
        "cd-R",
        "HDCD",
        "SHM-CD",
        "Blu-spec CD",
        "SACD",
        "Hybrid SACD",
        "Copy Control CD",
        "Data CD",
        "Enhanced CD",
        "DualDisc",
        " HQCD ",
        "8cm CD",
        "8cm CD-R",
        "8cm CD+G",
        "UHQCD",
        "Blu-spec CD2",
        "CD+G",
        "DTS CD",
        "Mixed Mode CD",
        "MiniMax CD",
        "Hybrid SACD (CD layer)",
        "SHM-SACD",
        "DualDisc (CD side)",
        "VinylDisc",
        "VinylDisc (CD side)",
        "DVDplus (CD side)",
    ] {
        candidate.formats = vec!["Vinyl".into(), cd.into()];
        assert_eq!(words::comparison_details(&result, &candidate), None, "{cd}");
    }
    for format in ["VCD", "SVCD", "DualDisc (DVD-Audio side)", "Compact Disc"] {
        candidate.formats = vec!["".into(), format!(" {format} "), "  ".into()];
        assert_eq!(
            words::comparison_details(&result, &candidate),
            Some((
                "Your files · CD rip".into(),
                format!("MusicBrainz · {format}")
            ))
        );
    }
    candidate.formats = vec![" ".into(), "".into()];
    assert_eq!(words::comparison_details(&result, &candidate), None);
    candidate.formats.clear();
    assert_eq!(words::comparison_details(&result, &candidate), None);
    candidate.formats.push("Vinyl".into());
    assert_eq!(
        words::comparison_details(&result, &candidate),
        Some(("Your files · CD rip".into(), "MusicBrainz · Vinyl".into()))
    );
    result.local_has_disc_layout = Some(false);
    assert_eq!(words::comparison_details(&result, &candidate), None);
    Ok(())
}

#[gpui::test]
fn back_from_change_is_only_navigation(cx: &mut TestAppContext) {
    cx.update(crate::input::bind_keys);
    let mut open = Open::new(album("matched", "attached"), cx);
    open.plan("identification.editions", Ok(comparisons()));
    open.click("identify-album");
    open.wait_for("refuse-edition");
    assert!(open.drawn("confirm-match"));
    assert_eq!(
        open.asked.of("identification.editions")[0]["album"]["value"],
        "a1"
    );
    open.click("edition-1");
    assert!(!open.drawn("refuse-edition"));
    open.click("back-albums");
    assert!(open.asked.of("identification.search").is_empty());
    open.plan("identification.search", Ok(results()));
    open.click("search-albums");
    open.wait_for("album-result-0");
    let sent = open.asked.of("identification.search");
    assert_eq!(sent[0], json!({"releaseId":release()}));
    open.cx.simulate_keystrokes("escape");
    open.draw();
    assert!(!open.drawn("identify-sheet"));
    open.check_no_writes();
}

#[gpui::test]
fn refusing_suggestion_keeps_undo_on_page(cx: &mut TestAppContext) {
    let mut open = Open::new(album("review", "suggested"), cx);
    open.plan("identification.compare", Ok(comparisons()));
    open.click("identify-album");
    open.wait_for("refuse-edition");
    open.plan("identification.refuse", Ok(done(decision(3))));
    let mut next = refused_row(&[decision(3)], 0);
    next["identification"]["state"] = json!("unmatched");
    open.plan("albums.credits", Ok(next));
    open.click("refuse-edition");
    open.finished();
    assert!(open.drawn("undo-not-this-album"));
    assert!(!open.drawn("identify-sheet"));
    let sent = open.asked.of("identification.refuse");
    assert_eq!(sent[0]["seen"], "seen-1");
    assert_eq!(sent[0]["named"]["value"], "c1");
}

#[gpui::test]
fn stale_plan_reads_again_without_replaying_choice(cx: &mut TestAppContext) {
    let mut open = Open::new(album("review", "suggested"), cx);
    open.plan("identification.compare", Ok(comparisons()));
    open.click("identify-album");
    open.wait_for("confirm-match");
    open.plan(
        "identification.choose",
        refused(ErrorCode::PlanStale, "stale"),
    );
    open.plan("albums.credits", Ok(album("looking", "pending")));
    open.click("confirm-match");
    open.finished();
    assert_eq!(open.reads(), 2);
    assert_eq!(open.asked.of("identification.choose").len(), 1);
    assert!(!open.drawn("identify-sheet") && !open.drawn("identify-album"));
    assert!(
        open.trouble()
            .is_some_and(|why| why.contains("match changed"))
    );
}

#[gpui::test]
fn read_only_review_has_no_writes_or_online_search(cx: &mut TestAppContext) {
    let mut open = Open::new(album("review", "suggested"), cx);
    open.read_only();
    open.plan("identification.compare", Ok(comparisons()));
    open.click("identify-album");
    open.wait_for("edition-0");
    assert!(!open.drawn("confirm-match") && !open.drawn("refuse-edition"));
    assert!(!open.drawn("back-albums"));
    open.click("close-identify");
    open.check_no_writes();
}

#[gpui::test]
fn search_reports_disabled_and_busy_without_losing_inputs(cx: &mut TestAppContext) {
    cx.update(crate::input::bind_keys);
    let mut open = Open::new(album("unmatched", "nothing"), cx);
    let error = |why| RpcError::new(ErrorCode::Unavailable, "detail").with_reason(why);
    open.plan("identification.search", Err(error(ErrorReason::LookupsOff)));
    open.click("identify-album");
    open.wait_for("identify-error");
    let busy = error(ErrorReason::Busy).with_detail("retryAfterMs", 1200);
    open.plan("identification.search", Err(busy));
    open.cx.simulate_keystrokes("enter");
    open.wait_for("identify-error");
    let sent = open.asked.of("identification.search");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], json!({"releaseId":release()}));
    assert_eq!(sent[0], sent[1]);
    open.plan("identification.search", Ok(results()));
    open.click("search-albums");
    open.wait_for("album-result-0");
    assert!(!open.drawn("identify-error"));
    open.check_no_writes();
}

#[gpui::test]
fn confirming_twice_sends_only_one_choice(cx: &mut TestAppContext) {
    let gate = Gate::on("identification.choose", 0);
    let mut open = Open::gated(album("review", "suggested"), Some(&gate), cx);
    open.plan("identification.compare", Ok(comparisons()));
    open.click("identify-album");
    open.wait_for("confirm-match");
    open.plan("identification.choose", Ok(done(decision(6))));
    open.plan("albums.credits", Ok(album("matched", "chosen")));
    open.click("confirm-match");
    open.click("confirm-match");
    open.click("refuse-edition");
    gate.release_and_flush(&open.client, open.cx);
    open.finished();
    assert_eq!(open.asked.of("identification.choose").len(), 1);
    assert!(open.asked.of("identification.refuse").is_empty());
}

#[gpui::test]
fn long_lists_leave_the_comparison_and_footer_reachable(cx: &mut TestAppContext) {
    let mut open = Open::new(album("unmatched", "nothing"), cx);
    let mut found = results();
    found["albums"] = json!(vec![found["albums"][0].clone(); 25]);
    open.plan("identification.search", Ok(found));
    open.click("identify-album");
    open.wait_for("album-result-0");
    open.cx
        .simulate_window_resize(open.cx.window_handle(), size(px(860.), px(580.)));
    open.draw();
    let bounds =
        |open: &mut Open<'_>, id| open.cx.debug_bounds(id).unwrap_or_else(|| unreachable!());
    let card = bounds(&mut open, "identify-sheet");
    let results = bounds(&mut open, "album-results");
    assert!(
        card.contains(&results.bottom_right()),
        "{card:?} {results:?}"
    );
    let mut many = first_page();
    let mut one = many["comparisons"][0].clone();
    one["rows"] = json!(vec![one["rows"][0].clone(); 100]);
    many["comparisons"] = (0..15)
        .map(|n| {
            let mut edition = one.clone();
            edition["candidate"]["edition"]["value"] = json!(format!("pressing-{n}"));
            edition
        })
        .collect();
    open.plan("identification.editions", Ok(many));
    open.click("album-result-0");
    open.wait_for("confirm-match");
    let card = bounds(&mut open, "identify-sheet");
    let tracks = bounds(&mut open, "track-comparison");
    let confirm = bounds(&mut open, "confirm-match");
    assert!(tracks.size.height > px(60.), "{tracks:?}");
    assert!(tracks.bottom() <= confirm.top(), "{tracks:?} {confirm:?}");
    assert!(
        card.contains(&confirm.bottom_right()),
        "{card:?} {confirm:?}"
    );
    let list = bounds(&mut open, "edition-list");
    let position =
        |open: &mut Open<'_>| bounds(open, "edition-2").top() - bounds(open, "edition-list").top();
    let start = position(&mut open);
    open.cx.simulate_event(gpui::ScrollEvent {
        position: list.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-40.))),
        ..Default::default()
    });
    open.draw();
    let scrolled = position(&mut open);
    assert!(scrolled < start);
    open.plan(EDITIONS, Ok(last_page()));
    open.click("more-editions");
    open.wait_for("diagnosis-0");
    assert!(!open.drawn("more-editions"));
    assert_eq!(position(&mut open), scrolled);
    open.click("close-identify");
    open.check_no_writes();
}

#[test]
fn labels_explain_states_without_internal_codes() -> Result<(), serde_json::Error> {
    let line = |answer: Value| {
        serde_json::from_value::<AlbumCredits>(answer)
            .map(|of| words::match_status(&of.identification))
    };
    assert_eq!(line(album("looking", "pending"))?, "Looking up album…");
    assert_eq!(line(album("review", "tie"))?, "2 possible albums");
    assert_eq!(
        line(album("review", "suggested"))?,
        "Suggested · Tin Weather · Moss Arcade · 1987 · JP · CD"
    );
    let mut next = album("unmatched", "nothing");
    next["identification"]["reason"] = json!("track_count");
    assert_eq!(line(next.clone())?, "No match · Different number of tracks");
    next["identification"]["reason"] = json!("future_reason");
    assert_eq!(line(next.clone())?, "No match");
    let candidate = comparisons()["comparisons"][0]["candidate"].take();
    next["identification"]["near"] = json!({"candidate":candidate, "delta":"Track 2 · +51 s"});
    assert_eq!(line(next)?, "No match · Tin Weather · Track 2 · +51 s");
    Ok(())
}

#[test]
fn retry_hint_rounds_up() {
    let rpc = RpcError::new(ErrorCode::Unavailable, "later")
        .with_reason(ErrorReason::Busy)
        .with_detail("retryAfterMs", 1200);
    let line = words::identify_error(&Error::Call(Box::new(rpc)));
    assert_eq!(line, "MusicBrainz is busy. Try again in 2 seconds.");
    let denied = RpcError::new(ErrorCode::Forbidden, "library:write");
    let line = words::identify_error(&Error::Call(Box::new(denied)));
    assert!(line.contains("permission") && !line.contains("library:write"));
    let line = words::identify_error(&Error::Transport("closed".into()));
    assert_eq!(line, crate::words::HUB_SILENT);
}

#[gpui::test]
fn change_only_confirms_a_different_hand_pick(cx: &mut TestAppContext) {
    let mut open = Open::new(album("matched", "chosen"), cx);
    open.plan("identification.editions", Ok(comparisons()));
    open.click("identify-album");
    open.wait_for("edition-1");
    assert!(open.drawn("diagnosis-0"));
    assert!(!open.drawn("confirm-match") && !open.drawn("refuse-edition"));
    open.check_no_writes();
    open.click("edition-1");
    open.plan("identification.choose", Ok(done(decision(7))));
    open.plan("albums.credits", Ok(album("matched", "chosen")));
    open.click("confirm-match");
    open.finished();
    let sent = open.asked.of("identification.choose");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["named"]["value"], "c2");
    assert_eq!(sent[0]["mode"], "look_up");
}

#[gpui::test]
fn corrected_query_wins_over_a_late_initial_search(cx: &mut TestAppContext) {
    let gate = Gate::on("identification.search", 0);
    let mut open = Open::gated(album("unmatched", "nothing"), Some(&gate), cx);
    open.plan("identification.search", Ok(json!({"albums":[]})));
    open.click("identify-album");
    until(open.cx, "initial search", |_| {
        open.asked.of("identification.search").len() == 1
    });
    open.cx.simulate_input("Moss");
    open.plan("identification.search", Ok(results()));
    open.click("search-albums");
    open.wait_for("album-result-0");
    assert_eq!(open.asked.of("identification.search")[1]["artist"], "Moss");
    gate.release_and_flush(&open.client, open.cx);
    open.draw();
    assert!(open.drawn("album-result-0"));
    open.check_no_writes();
}

#[gpui::test]
fn retry_repeats_the_failed_comparison(cx: &mut TestAppContext) {
    for (state, outcome, method) in [
        ("review", "tie", "identification.compare"),
        ("matched", "attached", "identification.editions"),
    ] {
        let mut open = Open::new(album(state, outcome), cx);
        open.plan(method, refused(ErrorCode::Unavailable, "offline"));
        open.click("identify-album");
        open.wait_for("retry-identify");
        open.plan(method, Ok(comparisons()));
        open.click("retry-identify");
        open.wait_for("edition-1");
        assert_eq!(open.asked.of(method)[0], open.asked.of(method)[1]);
        open.check_no_writes();
        open.click("close-identify");
    }
}

#[gpui::test]
fn artist_owns_shortcuts_and_composition_escape(cx: &mut TestAppContext) {
    use crate::shell::{AppState, Page, Shell};
    use crate::wall::Wall;
    use gpui::AppContext as _;
    use gpui::EntityInputHandler as _;

    cx.update(crate::input::bind_keys);
    let mut open = Open::new(album("unmatched", "nothing"), cx);
    let shell = open.cx.update(|window, cx| {
        let state = AppState::new(open.link.clone(), cx);
        let wall = cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx));
        cx.new(|cx| {
            let mut shell = Shell::new(state, wall, window, cx);
            shell.pages.go(Page::Album {
                album: open.page.clone(),
                events: None,
            });
            shell
        })
    });
    open.plan("identification.search", Ok(results()));
    open.click("identify-album");
    open.wait_for("album-result-0");
    assert!(
        open.cx
            .update(|window, cx| shell.read(cx).in_text_field(window, cx))
    );
    assert!(
        !open
            .cx
            .update(|window, cx| ritornel_ui::modal_allows(&None, window, cx))
    );
    let artist = open.page.read_with(open.cx, |page, _| {
        page.identify
            .as_ref()
            .unwrap_or_else(|| unreachable!())
            .artist()
    });
    artist.update_in(open.cx, |field, window, cx| {
        field.replace_and_mark_text_in_range(None, "や", None, window, cx);
    });
    open.cx.simulate_keystrokes("escape");
    open.draw();
    assert!(open.drawn("identify-sheet"));
    let _ = crate::platform::take_discard_marked_text_count();
    open.plan("identification.editions", Ok(comparisons()));
    open.click("album-result-0");
    open.wait_for("edition-1");
    assert!(crate::platform::take_discard_marked_text_count() > 0);
    assert!(
        !open
            .cx
            .update(|window, cx| shell.read(cx).in_text_field(window, cx))
    );
    open.cx.simulate_keystrokes("ctrl-escape");
    open.draw();
    assert!(open.drawn("identify-sheet"));
    open.cx.simulate_keystrokes("escape");
    open.draw();
    assert!(!open.drawn("identify-sheet"));
    assert!(
        open.cx
            .update(|window, cx| ritornel_ui::modal_allows(&None, window, cx))
    );
}

#[gpui::test]
fn dismissal_discards_preedit_and_releases_modal_scope(cx: &mut TestAppContext) {
    use gpui::EntityInputHandler as _;
    let mut open = Open::new(album("unmatched", "nothing"), cx);
    for external in [false, true] {
        open.plan("identification.search", Ok(results()));
        open.click("identify-album");
        open.wait_for("album-result-0");
        let artist = open.page.read_with(open.cx, |page, _| {
            page.identify
                .as_ref()
                .unwrap_or_else(|| unreachable!())
                .artist()
        });
        artist.update_in(open.cx, |field, window, cx| {
            field.replace_and_mark_text_in_range(None, "や", None, window, cx);
        });
        let _ = crate::platform::take_discard_marked_text_count();
        if external {
            open.cx
                .update(|window, cx| ritornel_ui::OverlayHost::dismiss(window, cx));
            open.draw();
        } else {
            open.click("close-identify");
        }
        assert!(!open.drawn("identify-sheet"));
        assert!(crate::platform::take_discard_marked_text_count() > 0);
        assert!(
            open.cx
                .update(|window, cx| ritornel_ui::modal_allows(&None, window, cx))
        );
    }
}

#[test]
fn offline_service_and_invalid_choice_have_specific_errors() {
    let unavailable = RpcError::new(ErrorCode::Unavailable, "MusicBrainz could not be asked");
    let error = Error::Call(Box::new(unavailable.clone()));
    assert_eq!(
        words::identify_error(&error),
        "MusicBrainz isn’t answering."
    );
    let hub = Error::Call(Box::new(
        unavailable.with_reason(ErrorReason::HubUnreachable),
    ));
    assert_eq!(words::identify_error(&hub), crate::words::HUB_SILENT);
    let invalid = Error::Call(Box::new(RpcError::new(ErrorCode::Invalid, "invalid")));
    assert_eq!(
        words::search_error(&invalid),
        "Check the artist and album names."
    );
    assert_eq!(
        words::identify_error(&invalid),
        "Check the selected edition."
    );
}

#[gpui::test]
fn artwork_keeps_the_selected_edition(cx: &mut TestAppContext) {
    let answer = album("matched", "attached");
    let mut open = Open::new(answer.clone(), cx);
    open.plan(EDITIONS, Ok(comparisons()));
    open.click("identify-album");
    open.wait_for("refuse-edition");
    open.click("edition-1");
    open.plan("albums.credits", Ok(answer));
    open.event(5, vec![LibraryChange::Artwork]);
    open.finished();
    assert_eq!(open.reads(), 2);
    assert_eq!(open.asked.of(EDITIONS).len(), 1);
    assert!(open.drawn("identify-sheet") && !open.drawn("refuse-edition"));
}

#[gpui::test]
fn unmodified_prefills_keep_hub_cleanup_and_single_field_edits_override_only_that_field(
    cx: &mut TestAppContext,
) {
    cx.update(crate::input::bind_keys);
    // Unknown Artist: open, Search, and Enter omit artist/title so the hub runs SearchTerms::of.
    let mut unknown = album("unmatched", "nothing");
    unknown["identification"]["release"]["artist"] = json!("Unknown Artist");
    unknown["identification"]["release"]["title"] = json!("Untitled");
    let mut open = Open::new(unknown, cx);
    open.plan("identification.search", Ok(results()));
    open.click("identify-album");
    open.wait_for("album-result-0");
    open.plan("identification.search", Ok(results()));
    open.click("search-albums");
    open.wait_for("album-result-0");
    open.plan("identification.search", Ok(results()));
    open.cx.simulate_keystrokes("enter");
    open.wait_for("album-result-0");
    let sent = open.asked.of("identification.search");
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0], json!({"releaseId": release()}));
    assert_eq!(sent[1], sent[0]);
    assert_eq!(sent[2], sent[0]);
    open.click("close-identify");

    // Bracketed title: unmodified open/Search omit both; editing one field overrides only it.
    let mut bracketed = album("unmatched", "nothing");
    bracketed["identification"]["release"]["artist"] = json!("Moss Arcade");
    bracketed["identification"]["release"]["title"] = json!("Tin Weather [FLAC] (Disc 2)");
    let mut open = Open::new(bracketed, cx);
    open.plan("identification.search", Ok(results()));
    open.click("identify-album");
    open.wait_for("album-result-0");
    assert_eq!(
        open.asked.of("identification.search")[0],
        json!({"releaseId": release()})
    );

    // Edit Artist only: artist is sent while untouched bracketed title stays omitted.
    open.cx.simulate_input("Moss");
    open.plan("identification.search", Ok(results()));
    open.click("search-albums");
    open.wait_for("album-result-0");
    assert_eq!(
        open.asked.of("identification.search")[1],
        json!({"releaseId": release(), "artist": "Moss"})
    );

    // Restore Artist to its prefill and edit Album only: only title is sent.
    let (artist, title) = open.page.read_with(open.cx, |page, _| {
        let sheet = page.identify.as_ref().unwrap_or_else(|| unreachable!());
        (sheet.artist(), sheet.title())
    });
    artist.update(open.cx, |field, cx| field.fill("Moss Arcade", cx));
    title.update(open.cx, |field, cx| field.fill("Tin Weather", cx));
    open.plan("identification.search", Ok(results()));
    open.click("search-albums");
    open.wait_for("album-result-0");
    assert_eq!(
        open.asked.of("identification.search")[2],
        json!({"releaseId": release(), "title": "Tin Weather"})
    );

    // Clearing Artist sends an explicit empty string while keeping the edited title.
    artist.update(open.cx, |field, cx| field.fill("", cx));
    open.plan("identification.search", Ok(results()));
    open.click("search-albums");
    open.wait_for("album-result-0");
    assert_eq!(
        open.asked.of("identification.search")[3],
        json!({"releaseId": release(), "artist": "", "title": "Tin Weather"})
    );
    open.check_no_writes();
}

#[gpui::test]
fn rejected_candidate_opens_read_only_comparison(cx: &mut TestAppContext) {
    let mut answer = album("unmatched", "nothing");
    let mut result = comparisons();
    let closest = result["comparisons"][0]["candidate"].clone();
    let delta = "Track 1 · -51 s";
    answer["identification"]["near"] = json!({"candidate": closest, "delta":delta});
    result["nearDelta"] = json!(delta);
    let mut open = Open::new(answer, cx);
    open.read_only();
    open.plan("identification.compare", Ok(result));
    open.click("identify-album");
    open.wait_for("lookup-note");
    assert!(open.drawn("track-comparison"));
    assert!(!open.drawn("confirm-match"));
    assert!(open.asked.of("identification.search").is_empty());
    open.check_no_writes();
}

#[test]
fn review_names_the_difference() -> Result<(), serde_json::Error> {
    let mut result: ritornel_contract::MatchComparisons = serde_json::from_value(comparisons())?;
    result.step = Some("search".into());
    result.reason = Some("part_of_set".into());
    assert_eq!(
        words::lookup(&result).as_deref(),
        Some("The files cover only part of a multi-disc set")
    );
    result.near_delta = Some("Track 2 · +51 s".into());
    assert_eq!(
        words::lookup(&result).as_deref(),
        Some("Closest release · Track 2 · +51 s")
    );
    Ok(())
}

#[gpui::test]
fn narrow_match_wraps_without_overlapping_the_actions(cx: &mut TestAppContext) {
    let mut answer = album("matched", "attached");
    answer["identification"]["matched"]["title"] = json!("Northern Rain ".repeat(14));
    let mut open = Open::new(answer, cx);
    for width in [860., 1100., 2000., 2600., 3400.] {
        open.cx.simulate_resize(size(px(width), px(1800.)));
        open.draw();
        let mut at = |id| open.cx.debug_bounds(id).unwrap_or_else(|| panic!("{id}"));
        let bounds = at("credits");
        let title = at("credits-match");
        let change = at("identify-album");
        let refuse = at("not-this-album");
        for item in [title, change, refuse] {
            assert!(item.left() >= bounds.left() && item.right() <= bounds.right());
        }
        assert!(change.left() >= title.right() || change.top() >= title.bottom());
        assert!(refuse.left() >= change.right() || refuse.top() >= change.bottom());
    }
}

#[gpui::test]
fn stale_review_does_not_open_the_sheet(cx: &mut TestAppContext) {
    let mut answer = album("review", "tie");
    answer["identification"]["release"]["trackCount"] = json!(TRACKS + 1);
    let mut open = Open::new(answer, cx);
    open.click("identify-album");
    assert!(open.page.read_with(open.cx, |p, _| p.identify.is_none()));
    assert!(open.asked.of("identification.compare").is_empty());
}

#[gpui::test]
fn cover_choice_requires_a_writable_session(cx: &mut TestAppContext) {
    let mut open = Open::new(album("matched", "attached"), cx);
    let mut descriptor = descriptor_with_contract(ServerRole::Hub, CONTRACT_VERSION, None);
    descriptor
        .permissions
        .push(ritornel_contract::Permission::LibraryWrite);
    open.hello(descriptor);
    open.draw();
    let cover = open.cx.debug_bounds("album-cover").unwrap_or_default();
    let button = open
        .cx
        .debug_bounds("Choose Cover")
        .unwrap_or_else(|| panic!("no choice"));
    assert!(cover.contains(&button.center()) && button.right() < cover.right());
    open.read_only();
    assert!(!open.drawn("Choose Cover"));
}
