#![allow(
    clippy::indexing_slicing,
    clippy::panic,
    reason = "a test fails by saying what it found"
)]
#![allow(
    clippy::result_large_err,
    reason = "a fake server answers with a whole `RpcError`, as the wire carries it"
)]

use std::sync::PoisonError;

use gpui::{Entity, Modifiers, TestAppContext, VisualContext as _, VisualTestContext, size};
use ritornel_contract::{ErrorCode, Id, RpcError, ServerRole};
use serde_json::{Value, json};

use super::*;
use crate::album::tests::{album_json, history_json, open_with_link};
use crate::link::{CreditsChanged, Link, LinkEvent};
use crate::net::Net;
use crate::places::tests::{Answers, Asked, Gate, scripted, until};

const TRACKS: u32 = 4;

fn release() -> ReleaseId {
    Id::from_bytes([7; 16]).into()
}

fn decision(n: u8) -> DecisionId {
    Id::from_bytes([n; 16]).into()
}

/// People with a role each, on every track.
fn people(prefix: &str, count: usize) -> Value {
    let all = json!([{"first": 0, "last": TRACKS - 1}]);
    let entry = |n: usize| {
        json!({
            "name": format!("{prefix} {n}"), "tracks": all, "moreRoles": 0,
            "roles": [{"text": "Guitar", "tracks": all, "implied": false}],
        })
    };
    (1..=count).map(entry).collect()
}

fn section(heading: &str, later: bool, count: usize) -> Value {
    json!({"heading": heading, "secondary": later, "entries": people(heading, count)})
}

fn provider(name: &str, state: &str) -> Value {
    let key = name.to_lowercase();
    let page = json!([{"url": format!("https://{key}.example/1")}]);
    let pages = if state == "fetched" { page } else { json!([]) };
    json!({"key": key, "name": name, "state": state, "pages": pages})
}

/// An answer for an album that the hub matched, with these headings.
fn credited(sections: Vec<Value>, providers: Vec<Value>) -> Value {
    let track = |n: u32| {
        let id = Id::from_bytes([n as u8 + 100; 16]);
        json!(ritornel_contract::TrackId::from(id))
    };
    json!({
        "releaseId": release(),
        "identification": {
            "releaseId": release(), "seen": "seen-1", "outcome": "attached",
            "matched": {
                "edition": {"scheme": "tin:release", "value": "c1"},
                "album": {"scheme": "tin:album", "value": "a1"},
                "title": "Tin Weather", "artist": "Moss Arcade", "year": 1987,
                "country": "JP", "formats": ["CD"], "trackCount": TRACKS,
                "link": "https://tin.example/c1",
            },
            "tied": [], "decidedAtMs": 1, "dormantChoices": [],
            "moreDormantChoices": 0, "refusals": [], "moreRefusals": 0,
        },
        "providers": providers,
        "trackIds": (0..TRACKS).map(track).collect::<Vec<_>>(),
        "sections": sections, "moreEntries": 0, "libraryRevision": 5,
    })
}

/// An answer for an album without a match, which so has no credits.
fn unmatched(outcome: &str) -> Value {
    let mut answer = credited(vec![], vec![]);
    answer["identification"]["outcome"] = json!(outcome);
    if let Some(row) = answer["identification"].as_object_mut() {
        row.remove("matched");
    }
    answer
}

fn refused(code: ErrorCode, words: &str) -> Result<Value, RpcError> {
    Err(RpcError::new(code, words))
}

/// What refusing the match, or taking that back, answers.
fn done(of: DecisionId) -> Value {
    json!({
        "commandId": CommandId::from(Id::from_bytes([1; 16])), "status": "done",
        "decisionId": of, "undoesDecisionId": of, "title": "Tin Weather",
        "release": {"title": "Tin Weather", "artist": "Moss Arcade", "formats": [],
            "trackCount": TRACKS},
    })
}

struct Open<'a> {
    page: Entity<Album>,
    link: Entity<Link>,
    asked: Asked,
    answers: Answers,
    client: Arc<ritornel_client::Client>,
    cx: &'a mut VisualTestContext,
}

impl<'a> Open<'a> {
    /// The page of an album with these credits, in a window with room for all.
    fn new(credits: Value, cx: &'a mut TestAppContext) -> Self {
        Self::gated(credits, None, cx)
    }

    fn gated(credits: Value, gate: Option<&Gate>, cx: &'a mut TestAppContext) -> Self {
        let answers = Answers::default();
        let (client, asked) = scripted(Arc::clone(&answers), gate);
        let plan = |method: &str, answer| {
            let mut answers = answers.lock().unwrap_or_else(PoisonError::into_inner);
            answers.push_back((method.to_owned(), Ok(answer)));
        };
        plan("albums.get", album_json(5, "Tin Weather"));
        plan("history.album", history_json(5, 1));
        plan("albums.credits", credits);
        let net = Net::test_session(Arc::clone(&client), ServerRole::Hub);
        let (page, link, cx) = open_with_link(net, cx);
        cx.simulate_window_resize(cx.window_handle(), size(px(1400.), px(3000.)));
        let mut open = Self {
            page,
            link,
            asked,
            answers,
            client,
            cx,
        };
        open.until("read the album and its credits", |page| {
            page.page.is_some() && page.credits.shown.is_some()
        });
        open
    }

    fn plan(&self, method: &str, answer: Result<Value, RpcError>) {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        answers.push_back((method.to_owned(), answer));
    }

    fn until(&mut self, what: &str, done: impl Fn(&Album) -> bool) {
        let page = self.page.clone();
        until(self.cx, what, |cx| page.read_with(cx, |page, _| done(page)));
        self.draw();
    }

    fn draw(&mut self) {
        self.cx.update(|window, _| window.refresh());
        self.cx.run_until_parked();
    }

    fn drawn(&mut self, selector: &'static str) -> bool {
        self.cx.debug_bounds(selector).is_some()
    }

    fn click(&mut self, selector: &'static str) {
        let at = self.cx.debug_bounds(selector).map(|of| of.center());
        assert!(at.is_some(), "{selector} is not drawn");
        self.cx
            .simulate_click(at.unwrap_or_default(), Modifiers::none());
        self.draw();
    }

    fn change(&mut self) {
        self.link.update(self.cx, |_, cx| cx.emit(CreditsChanged));
    }

    /// Lets whatever was asked reach the server.
    fn settle(&mut self) {
        for _ in 0..8 {
            crate::net::rt().block_on(async {
                let _ = self.client.unsubscribe(&[]).await;
            });
            self.cx.run_until_parked();
        }
    }

    fn reads(&self) -> usize {
        self.asked.of("albums.credits").len()
    }
}

fn shown_of(answer: Value) -> Shown {
    match serde_json::from_value(answer) {
        Ok(answer) => Shown::of(answer),
        Err(error) => panic!("no answer of albums.credits: {error}"),
    }
}

#[test]
fn columns_follow_the_width_of_the_tracks() {
    let across = |window: f32| columns(super::super::Layout::new(window, 772.).tracks_width());
    assert_eq!(across(1100.), 3);
    assert_eq!(across(1400.), 4);
    assert_eq!(across(2600.), 4);
    assert_eq!(across(3400.), 4);
    // The narrowest window has the cover under the header, and all its width.
    assert_eq!(across(860.), 3);
    assert_eq!(columns(100.), 1);
}

#[test]
fn heading_folds_only_past_two_rows() {
    assert_eq!(fold(8, 4, false), (8, None));
    assert_eq!(fold(9, 4, false), (8, Some("Show all 9".to_owned())));
    assert_eq!(fold(9, 4, true), (9, Some("Show less".to_owned())));
    assert_eq!(fold(7, 3, false), (6, Some("Show all 7".to_owned())));
}

#[gpui::test]
fn opening_a_heading_opens_that_one_alone(cx: &mut TestAppContext) {
    let sections = vec![
        section("performers", false, 9),
        section("writing", false, 9),
    ];
    let mut open = Open::new(credited(sections, vec![]), cx);
    assert!(open.drawn("credit-performers 8") && !open.drawn("credit-performers 9"));
    open.click("all-Performers");
    assert!(open.drawn("credit-performers 9") && !open.drawn("credit-writing 9"));
    open.click("all-Performers");
    assert!(!open.drawn("credit-performers 9") && open.drawn("credit-performers 8"));
}

#[gpui::test]
fn heading_that_fits_has_nothing_to_open(cx: &mut TestAppContext) {
    let sections = vec![section("performers", false, 8), section("artwork", true, 9)];
    let mut open = Open::new(credited(sections, vec![]), cx);
    assert!(!open.drawn("all-Performers"));
    open.click("later-credits");
    // Later headings are in full once they are open.
    assert!(open.drawn("credit-artwork 9") && !open.drawn("all-Artwork"));
}

#[gpui::test]
fn one_link_opens_every_later_heading(cx: &mut TestAppContext) {
    let sections = vec![
        section("performers", false, 1),
        section("assistants", true, 2),
        section("business", true, 9),
    ];
    let answer = credited(sections, vec![]);
    assert_eq!(shown_of(answer.clone()).folded_later(), Some(11));
    let mut open = Open::new(answer, cx);
    assert!(!open.drawn("credits-Assistants") && !open.drawn("credits-Business"));
    open.click("later-credits");
    assert!(open.drawn("credit-assistants 2") && open.drawn("credit-business 9"));
    open.click("later-credits");
    assert!(!open.drawn("credits-Assistants") && !open.drawn("credits-Business"));
}

#[gpui::test]
fn later_headings_alone_are_shown_at_once(cx: &mut TestAppContext) {
    let sections = vec![section("artwork", true, 9), section("business", true, 1)];
    let mut open = Open::new(credited(sections, vec![]), cx);
    assert!(!open.drawn("later-credits"));
    assert!(open.drawn("credit-artwork 9") && open.drawn("credit-business 1"));
}

#[gpui::test]
fn grid_keeps_its_columns_whatever_the_names(cx: &mut TestAppContext) {
    let mut first = section("performers", false, 6);
    first["entries"][0]["name"] = json!("Long");
    first["entries"][0]["roles"][0]["text"] = json!("Unbrokenly".repeat(30));
    first["entries"][1]["name"] = json!("W".repeat(150));
    let open = Open::new(credited(vec![first], vec![]), cx);
    let mut left = |selector| open.cx.debug_bounds(selector).map(|of| of.origin.x);
    assert_eq!(left("credit-Long"), left("credit-performers 5"));
    assert!(left("credit-performers 3") < left("credit-performers 4"));
    let mut wide = |selector| open.cx.debug_bounds(selector).map(|of| of.size.width);
    assert_eq!(wide("credit-Long"), wide("credit-performers 3"));
}

#[test]
fn entries_keep_the_order_they_came_in() {
    let mut first = section("performers", false, 3);
    first["entries"][0]["name"] = json!("Zoe");
    first["entries"][2]["name"] = json!("Abe");
    let shown = shown_of(credited(vec![first], vec![]));
    let names: Vec<_> = shown.sections[0]
        .entries
        .iter()
        .map(|e| e.name.as_ref())
        .collect();
    assert_eq!(names, ["Zoe", "performers 2", "Abe"]);
}

#[test]
fn entry_on_some_tracks_says_how_many() {
    let mut first = section("performers", false, 2);
    first["entries"][0]["tracks"] = json!([{"first": 1, "last": 2}]);
    first["entries"][0]["roles"][0]["tracks"] = json!([{"first": 2, "last": 2}]);
    first["entries"][0]["moreRoles"] = json!(3);
    let shown = shown_of(credited(vec![first], vec![]));
    let [some, all] = &shown.sections[0].entries[..] else {
        panic!("not two entries");
    };
    assert_eq!(some.roles.as_ref(), "Guitar (track 3) · +3");
    assert_eq!(some.coverage.as_deref(), Some("2 of 4 tracks"));
    assert_eq!((all.roles.as_ref(), &all.coverage), ("Guitar", &None));
}

#[gpui::test]
fn what_did_not_fit_is_counted_at_the_end(cx: &mut TestAppContext) {
    let mut answer = credited(vec![section("performers", false, 1)], vec![]);
    answer["moreEntries"] = json!(40);
    let mut open = Open::new(answer, cx);
    assert!(open.drawn("credits-left-out"));
    let words = |page: &Album| {
        page.credits
            .shown
            .as_ref()
            .and_then(|of| of.left_out.clone())
    };
    let left_out = open.page.read_with(open.cx, |page, _| words(page));
    assert_eq!(left_out.as_deref(), Some("and 40 more"));
}

#[gpui::test]
fn unknown_heading_and_state_leave_the_rest_as_it_is(cx: &mut TestAppContext) {
    let sections = vec![
        section("performers", false, 1),
        section("liner_notes", false, 2),
        section("holograms", true, 5),
    ];
    let providers = vec![provider("Tin", "resting"), provider("Discogs", "fetched")];
    let answer = credited(sections, providers);
    // A heading that is not shown is not offered either.
    assert_eq!(shown_of(answer.clone()).folded_later(), None);
    let mut open = Open::new(answer, cx);
    assert!(open.drawn("credit-performers 1") && !open.drawn("credit-liner_notes 1"));
    assert!(!open.drawn("credits-state") && open.drawn("credits-sources"));
}

#[gpui::test]
fn state_stands_in_for_credits_that_are_not_there(cx: &mut TestAppContext) {
    let waiting = vec![
        provider("MusicBrainz", "waiting"),
        provider("Discogs", "blocked"),
    ];
    let mut open = Open::new(credited(vec![], waiting), cx);
    assert!(open.drawn("credits-state") && open.drawn("not-this-album"));
    assert!(!open.drawn("credits-sources") && !open.drawn("later-credits"));
}

#[gpui::test]
fn state_goes_under_credits_that_are_there(cx: &mut TestAppContext) {
    let providers = vec![
        provider("MusicBrainz", "fetched"),
        provider("Discogs", "failed"),
    ];
    let sections = vec![section("performers", false, 1)];
    let open = Open::new(credited(sections, providers), cx);
    let mut top = |selector| open.cx.debug_bounds(selector).map(|of| of.origin.y);
    assert!(top("credits-state").is_some());
    assert!(top("credit-performers 1") < top("credits-state"));
}

#[test]
fn sources_are_those_that_were_fetched() {
    let named = |providers: Vec<Value>| {
        let shown = shown_of(credited(vec![section("writing", false, 1)], providers));
        let names: Vec<String> = shown.sources.iter().map(|of| of.name.to_string()).collect();
        (names, shown.discogs)
    };
    let (mb, discogs) = ("MusicBrainz", "Discogs");
    let both = vec![provider(mb, "fetched"), provider(discogs, "fetched")];
    assert_eq!(named(both), (vec![mb.into(), discogs.into()], true));
    let one = vec![provider(mb, "fetched"), provider(discogs, "no_token")];
    assert_eq!(named(one), (vec![mb.into()], false));
    let other = vec![provider(mb, "absent"), provider(discogs, "fetched")];
    assert_eq!(named(other), (vec![discogs.into()], true));
    let none = vec![provider(mb, "waiting"), provider(discogs, "waiting")];
    assert_eq!(named(none), (vec![], false));
}

#[gpui::test]
fn source_opens_its_first_page(cx: &mut TestAppContext) {
    let mut discogs = provider("Discogs", "fetched");
    let pages = ["https://discogs.example/7", "https://discogs.example/8"];
    discogs["pages"] = json!(pages.map(|url| json!({"url": url})));
    let sections = vec![section("performers", false, 1)];
    let mut open = Open::new(credited(sections, vec![discogs]), cx);
    open.click("page-Discogs");
    assert_eq!(open.cx.opened_url().as_deref(), Some(pages[0]));
}

/// The address comes from a service, which has no say in what else is opened.
#[gpui::test]
fn only_web_addresses_are_opened(cx: &mut TestAppContext) {
    let mut answer = credited(vec![], vec![]);
    answer["identification"]["matched"]["link"] = json!("file:///etc/hosts");
    let mut open = Open::new(answer, cx);
    open.click("page-Tin Weather");
    assert_eq!(open.cx.opened_url(), None);
}

#[gpui::test]
fn match_opens_its_page(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.click("page-Tin Weather");
    assert_eq!(
        open.cx.opened_url().as_deref(),
        Some("https://tin.example/c1")
    );
}

#[test]
fn match_is_named_by_its_edition_or_else_its_album() {
    let named = |answer: Value| {
        let named = shown_of(answer).matched.and_then(|of| of.named);
        named.map(|id| (id.scheme, id.value))
    };
    let mut answer = credited(vec![], vec![]);
    let edition = Some(("tin:release".to_owned(), "c1".to_owned()));
    assert_eq!(named(answer.clone()), edition);
    if let Some(matched) = answer["identification"]["matched"].as_object_mut() {
        matched.remove("edition");
    }
    let album = Some(("tin:album".to_owned(), "a1".to_owned()));
    assert_eq!(named(answer.clone()), album);
    answer["identification"]["outcome"] = json!("chosen");
    let how = shown_of(answer).matched.map(|of| of.how);
    assert_eq!(how, Some("Matched by hand"));
}

#[gpui::test]
fn album_without_a_match_has_no_section(cx: &mut TestAppContext) {
    let mut open = Open::new(unmatched("nothing"), cx);
    assert!(!open.drawn("credits"));
}

/// It is for the listener to say, and is not in force until they do.
#[test]
fn suggested_match_is_none() {
    let mut answer = credited(vec![], vec![]);
    answer["identification"]["outcome"] = json!("suggested");
    assert!(shown_of(answer).is_empty());
}

#[gpui::test]
fn refusing_the_match_offers_to_undo_it(cx: &mut TestAppContext) {
    let sections = vec![section("performers", false, 1)];
    let answer = credited(sections, vec![provider("Discogs", "fetched")]);
    let mut open = Open::new(answer.clone(), cx);
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(unmatched("pending")));
    open.click("not-this-album");
    open.until("read what is left", |page| {
        let left = page.credits.shown.as_ref().is_some_and(Shown::is_empty);
        left && page.credits.removed.is_some()
    });
    let sent = open.asked.of("identification.refuse");
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0]["named"],
        json!({"scheme": "tin:release", "value": "c1"})
    );
    assert_eq!(sent[0]["seen"], json!("seen-1"));
    assert_eq!(sent[0]["releaseId"], json!(release()));
    assert!(open.drawn("undo-not-this-album") && !open.drawn("not-this-album"));
    assert!(!open.drawn("credit-performers 1"));

    // Undone, the hub finds the album again, now or a while later.
    open.plan("identification.undo", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(answer));
    open.click("undo-not-this-album");
    open.until("read the match again", |page| {
        let of = page.credits.shown.as_ref();
        of.is_some_and(|of| of.matched.is_some())
    });
    let undone = open.asked.of("identification.undo");
    assert_eq!(undone.len(), 1);
    assert_eq!(undone[0]["decisionId"], json!(decision(3)));
    assert!(open.drawn("not-this-album") && !open.drawn("undo-not-this-album"));
}

/// The hub has yet to look for the album again.
#[gpui::test]
fn undone_match_that_is_not_back_leaves_no_section(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(unmatched("pending")));
    open.click("not-this-album");
    open.until("removed the match", |page| {
        page.credits.removed.is_some() && page.credits.shown.is_some()
    });
    open.plan("identification.undo", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(unmatched("pending")));
    open.click("undo-not-this-album");
    open.until("took it back", |page| page.credits.removed.is_none());
    open.settle();
    open.draw();
    assert!(!open.drawn("credits"));
}

/// Its terms ask for the sentence where what it gave is shown.
#[gpui::test]
fn discogs_is_credited_only_for_what_it_gave(cx: &mut TestAppContext) {
    let answer = |state| {
        let providers = vec![
            provider("MusicBrainz", "fetched"),
            provider("Discogs", state),
        ];
        credited(vec![section("performers", false, 1)], providers)
    };
    let mut open = Open::new(answer("absent"), cx);
    assert!(open.drawn("credits-sources") && !open.drawn("from-discogs"));
    open.plan("albums.credits", Ok(answer("fetched")));
    open.change();
    open.until("read what Discogs gave", |page| {
        page.credits.shown.as_ref().is_some_and(|of| of.discogs)
    });
    assert!(open.drawn("from-discogs"));
}

#[gpui::test]
fn another_match_takes_the_place_of_the_removed_one(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.plan("identification.refuse", Ok(done(decision(3))));
    let mut other = credited(vec![], vec![]);
    other["identification"]["matched"]["title"] = json!("Tin Season");
    open.plan("albums.credits", Ok(other));
    open.click("not-this-album");
    open.until("read the other match", |page| {
        let of = page
            .credits
            .shown
            .as_ref()
            .and_then(|of| of.matched.as_ref());
        of.is_some_and(|of| of.title.as_ref() == "Tin Season")
    });
    assert!(open.drawn("not-this-album") && !open.drawn("undo-not-this-album"));
    // Once that one goes too, there is nothing left to undo.
    open.plan("albums.credits", Ok(unmatched("pending")));
    open.change();
    open.until("read that it is gone", |page| {
        page.credits.shown.as_ref().is_some_and(Shown::is_empty)
    });
    assert!(!open.drawn("credits"));
}

#[gpui::test]
fn refusal_of_the_server_is_said_beside_the_match(cx: &mut TestAppContext) {
    let answer = credited(vec![], vec![]);
    let mut open = Open::new(answer.clone(), cx);
    let words = "that release has no files";
    open.plan("identification.refuse", refused(ErrorCode::Invalid, words));
    let mut fresh = answer;
    fresh["identification"]["seen"] = json!("seen-2");
    open.plan("albums.credits", Ok(fresh));
    open.click("not-this-album");
    // Read again, as what it was shown may be of the past.
    open.until("read the row again", |page| {
        let of = page
            .credits
            .shown
            .as_ref()
            .and_then(|of| of.matched.as_ref());
        of.is_some_and(|of| of.seen == "seen-2")
    });
    let trouble = open
        .page
        .read_with(open.cx, |page, _| page.credits.trouble.clone());
    let said = "Couldn't remove the match: that release has no files.";
    assert_eq!(trouble.as_deref(), Some(said));
    assert!(open.drawn("credits-trouble") && open.drawn("not-this-album"));
    assert!(!open.drawn("undo-not-this-album"));
}

#[gpui::test]
fn undo_that_is_refused_stays_there_to_try_again(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(unmatched("pending")));
    open.click("not-this-album");
    open.until("removed the match", |page| {
        page.credits.removed.is_some() && page.credits.shown.is_some()
    });
    let words = "the library is busy";
    open.plan(
        "identification.undo",
        refused(ErrorCode::Unavailable, words),
    );
    open.plan("albums.credits", Ok(unmatched("pending")));
    open.click("undo-not-this-album");
    open.until("said why not", |page| page.credits.trouble.is_some());
    let trouble = open
        .page
        .read_with(open.cx, |page, _| page.credits.trouble.clone());
    assert_eq!(
        trouble.as_deref(),
        Some("Couldn't undo: the library is busy.")
    );
    assert!(open.drawn("undo-not-this-album") && open.drawn("credits-trouble"));
}

/// The word that the match changed comes before the answer to the call that
/// changed it.
#[gpui::test]
fn change_during_a_call_is_read_after_it(cx: &mut TestAppContext) {
    let gate = Gate::on("identification.refuse", 0);
    let mut open = Open::gated(credited(vec![], vec![]), Some(&gate), cx);
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(unmatched("pending")));
    open.click("not-this-album");
    open.change();
    open.click("not-this-album");
    open.settle();
    assert_eq!(open.reads(), 1);
    gate.release_and_flush(&open.client, open.cx);
    open.until("removed the match", |page| {
        page.credits.removed.is_some() && page.credits.shown.is_some()
    });
    assert_eq!(open.reads(), 2);
    assert_eq!(open.asked.of("identification.refuse").len(), 1);
}

#[gpui::test]
fn change_reads_the_credits_once_and_nothing_else(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    let sections = vec![section("performers", false, 1)];
    open.plan("albums.credits", Ok(credited(sections, vec![])));
    open.change();
    open.until("showed the new credits", |page| {
        let of = page.credits.shown.as_ref();
        of.is_some_and(|of| of.has_credits())
    });
    open.settle();
    assert_eq!(open.reads(), 2);
    assert_eq!(open.asked.of("albums.get").len(), 1);
    assert_eq!(open.asked.of("history.album").len(), 1);
}

#[gpui::test]
fn closed_page_reads_nothing(cx: &mut TestAppContext) {
    let open = Open::new(credited(vec![], vec![]), cx);
    let Open {
        page,
        link,
        asked,
        client,
        cx,
        ..
    } = open;
    let held = page.downgrade();
    drop(page);
    cx.update(|window, _| window.remove_window());
    until(cx, "let go of the page", |_| held.upgrade().is_none());
    link.update(cx, |_, cx| cx.emit(CreditsChanged));
    crate::net::rt().block_on(async {
        let _ = client.unsubscribe(&[]).await;
    });
    assert_eq!(asked.of("albums.credits").len(), 1);
}

#[gpui::test]
fn page_behind_another_reads_once_it_is_shown(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.page.update(open.cx, |page, cx| page.seen(false, cx));
    open.change();
    open.change();
    open.settle();
    assert_eq!(open.reads(), 1);
    open.plan("albums.credits", Ok(credited(vec![], vec![])));
    open.page.update(open.cx, |page, cx| page.seen(true, cx));
    open.settle();
    assert_eq!(open.reads(), 2);
    assert_eq!(open.asked.of("albums.get").len(), 1);
}

/// New titles can put a credit on other tracks. Plays cannot.
#[gpui::test]
fn change_of_the_album_reads_its_credits_too(cx: &mut TestAppContext) {
    use ritornel_contract::{Event, LibraryChange, LibraryEvent};
    let mut open = Open::new(credited(vec![], vec![]), cx);
    let changed = |open: &mut Open<'_>, revision, change| {
        let event = LibraryEvent {
            library_revision: revision,
            catalog_revision: revision,
            changed: vec![change],
        };
        let event = LinkEvent::Server(Event::Library(event));
        open.link.update(open.cx, |_, cx| cx.emit(event));
        open.settle();
    };
    changed(&mut open, 6, LibraryChange::Stats);
    assert_eq!(open.reads(), 1);
    changed(&mut open, 7, LibraryChange::Metadata);
    assert_eq!(open.reads(), 2);
}

#[gpui::test]
fn credits_that_cannot_be_read_stay_as_they_were(cx: &mut TestAppContext) {
    let sections = vec![section("performers", false, 1)];
    let mut open = Open::new(credited(sections, vec![]), cx);
    open.plan("albums.credits", refused(ErrorCode::Unavailable, "busy"));
    open.change();
    open.settle();
    assert_eq!(open.reads(), 2);
    open.draw();
    assert!(open.drawn("credit-performers 1"));
}
