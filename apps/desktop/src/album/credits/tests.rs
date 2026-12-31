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
use ritornel_contract::{
    CONTRACT_VERSION, ClientKind, ErrorCode, ErrorReason, Event, HelloParams, Id, LibraryChange,
    LibraryEvent, MIN_CONTRACT_VERSION, RpcError, ServerRole, TrackRow,
};
use serde_json::{Value, json};

use super::*;
use crate::album::tests::{album_json, history_json, open_with_link};
use crate::history::tests::descriptor_with_contract;
use crate::link::{CreditsChanged, Link, LinkEvent};
use crate::net::Net;
use crate::places::tests::{Answers, Asked, Gate, scripted, until};

const TRACKS: u8 = 4;

fn track_id(n: u8) -> ritornel_contract::TrackId {
    Id::from_bytes([n + 100; 16]).into()
}

/// The tracks of the album.
fn tracks() -> Value {
    let row = |n: u8| {
        json!({
            "trackId": track_id(n),
            "recordingId": ritornel_contract::RecordingId::from(Id::from_bytes([n + 50; 16])),
            "releaseId": release(), "disc": 1, "track": n + 1,
            "playCount": 0, "copies": [], "loved": false,
        })
    };
    (0..TRACKS).map(row).collect()
}

/// What `albums.get` says of one release of the group.
fn page_of(release: ReleaseId, revision: u64) -> Value {
    let mut page = album_json(revision, "Tin Weather");
    page["releaseId"] = json!(release);
    page["tracks"] = tracks();
    page
}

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
    json!({
        "releaseId": release(),
        "identification": {
            "releaseId": release(), "seen": "seen-1", "outcome": "attached",
            "release": {"title": "Tin Weather", "trackCount": TRACKS, "missingTrackCount": 0},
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
        "trackIds": (0..TRACKS).map(track_id).collect::<Vec<_>>(),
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
        let mut open = Self::pending(credits, gate, cx);
        open.until("read the album and its credits", |page| {
            page.page.is_some() && page.credits.shown.is_some()
        });
        open
    }

    fn pending<'g>(
        credits: Value,
        gates: impl IntoIterator<Item = &'g Gate>,
        cx: &'a mut TestAppContext,
    ) -> Self {
        let answers = Answers::default();
        let (client, asked) = scripted(Arc::clone(&answers), gates);
        let plan = |method: &str, answer| {
            let mut answers = answers.lock().unwrap_or_else(PoisonError::into_inner);
            answers.push_back((method.to_owned(), Ok(answer)));
        };
        plan("albums.get", page_of(release(), 5));
        plan("history.album", history_json(5, 1));
        plan("albums.credits", credits);
        let net = Net::test_session(Arc::clone(&client), ServerRole::Hub);
        let (page, link, cx) = open_with_link(net, cx);
        cx.simulate_window_resize(cx.window_handle(), size(px(1400.), px(3000.)));
        Self {
            page,
            link,
            asked,
            answers,
            client,
            cx,
        }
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
        self.link
            .update(self.cx, |_, cx| cx.emit(CreditsChanged::default()));
    }

    /// Waits until nothing that the page asked for is on its way.
    fn finished(&mut self) {
        let ready = |task: &Option<Task<()>>| task.as_ref().is_none_or(Task::is_ready);
        self.until("finished what it asked", |page| {
            ready(&page.reading) && ready(&page.credits.reading) && page.credits.deciding.is_none()
        });
    }

    fn event(&mut self, revision: u64, changed: Vec<LibraryChange>) {
        let event = Event::Library(LibraryEvent {
            library_revision: revision,
            catalog_revision: revision,
            changed,
        });
        let link = self.link.clone();
        link.update(self.cx, |link, cx| link.forward(event, cx));
    }

    /// The page, as it is when it is put behind another or shown again.
    fn seen(&mut self, seen: bool) {
        let page = self.page.clone();
        page.update(self.cx, |page, cx| page.seen(seen, cx));
    }

    /// The server is a satellite, with a hub of this contract or one that is away.
    fn linked_to(&mut self, hub: Option<u32>) {
        let mut said = descriptor_with_contract(ServerRole::Satellite, CONTRACT_VERSION, hub);
        if hub.is_none() {
            (said.hub_permissions, said.hub_capabilities) = (None, None);
        }
        self.hello(said);
        let net = Net::satellite(Arc::clone(&self.client), hub.is_some());
        self.link
            .update(self.cx, |_, cx| cx.emit(LinkEvent::Restated(Arc::new(net))));
        self.finished();
    }

    fn hello(&self, said: ritornel_contract::Descriptor) {
        self.plan("server.hello", Ok(json!(said)));
        let hello = crate::net::rt().block_on(self.client.hello(&HelloParams {
            presence: None,
            name: "ritornel-desktop-gpui".to_owned(),
            kind: ClientKind::Desktop,
            version: "0.2.0".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: MIN_CONTRACT_VERSION,
        }));
        assert!(hello.is_ok(), "{hello:?}");
    }

    fn trouble(&self) -> Option<String> {
        self.page.read_with(self.cx, |page, _| {
            let trouble = page.credits.trouble.as_ref();
            trouble.map(|of| of.words.to_string())
        })
    }

    fn reads(&self) -> usize {
        self.asked.of("albums.credits").len()
    }
}

fn shown_of(answer: Value) -> Shown {
    let rows: Result<Vec<TrackRow>, _> = serde_json::from_value(tracks());
    match (serde_json::from_value(answer), rows) {
        (Ok(answer), Ok(rows)) => Shown::of(&answer, &rows),
        (Err(error), _) | (_, Err(error)) => panic!("no such answer: {error}"),
    }
}

/// An answer that says that this refusal stands, or another decision.
fn refused_row(standing: &[DecisionId], more: u32) -> Value {
    let mut answer = unmatched("pending");
    let of = |id: &DecisionId| {
        let release = json!({"title": "Tin Weather", "artist": "Moss Arcade", "formats": [],
            "trackCount": TRACKS});
        json!({"decisionId": id, "release": release})
    };
    answer["identification"]["refusals"] = standing.iter().map(of).collect();
    answer["identification"]["moreRefusals"] = json!(more);
    answer
}

#[test]
fn columns_follow_the_width_of_the_page() {
    let across = |window: f32| columns(super::super::Layout::new(window, 772.).content);
    assert_eq!(across(1100.), 3);
    assert_eq!(across(1400.), 4);
    assert_eq!(across(2600.), 4);
    assert_eq!(across(3400.), 4);
    // The narrowest window has the cover under the header, and all its width.
    assert_eq!(across(860.), 2);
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
    assert!(open.drawn("credit-0-7") && !open.drawn("credit-0-8"));
    open.click("all-Performers");
    assert!(open.drawn("credit-0-8") && !open.drawn("credit-1-8"));
    open.click("all-Performers");
    assert!(!open.drawn("credit-0-8") && open.drawn("credit-0-7"));
}

#[gpui::test]
fn heading_that_fits_has_nothing_to_open(cx: &mut TestAppContext) {
    let sections = vec![section("performers", false, 8), section("artwork", true, 9)];
    let mut open = Open::new(credited(sections, vec![]), cx);
    assert!(!open.drawn("all-Performers"));
    open.click("later-credits");
    // Later headings are in full once they are open.
    assert!(open.drawn("credit-1-8") && !open.drawn("all-Artwork"));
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
    assert!(open.drawn("credit-1-1") && open.drawn("credit-2-8"));
    open.click("later-credits");
    assert!(!open.drawn("credits-Assistants") && !open.drawn("credits-Business"));
}

#[gpui::test]
fn later_headings_alone_are_shown_at_once(cx: &mut TestAppContext) {
    let sections = vec![section("artwork", true, 9), section("business", true, 1)];
    let mut open = Open::new(credited(sections, vec![]), cx);
    assert!(!open.drawn("later-credits"));
    assert!(open.drawn("credit-0-8") && open.drawn("credit-1-0"));
}

#[gpui::test]
fn grid_keeps_its_columns_whatever_the_names(cx: &mut TestAppContext) {
    let mut first = section("performers", false, 9);
    let role = json!({"text": "R".repeat(200), "tracks": [], "implied": false});
    first["entries"][0]["name"] = json!("Long");
    first["entries"][0]["roles"] = vec![role; 50].into();
    let unbroken = "W".repeat(200);
    first["entries"][1]["name"] = json!(unbroken);
    let open = Open::new(credited(vec![first], vec![]), cx);
    let mut at = |selector| open.cx.debug_bounds(selector).unwrap_or_default();
    let long = at("credit-0-0");
    let wide = at("credit-0-1");
    let (beside, below) = (at("credit-0-2"), at("credit-0-4"));
    // They wrapped, a line for each role at least.
    assert!(long.size.height > px(50. * 17.) && wide.size.height > beside.size.height);
    assert_eq!(long.size.width, beside.size.width);
    assert_eq!(wide.size.width, beside.size.width);
    assert!(long.right() < wide.left() && wide.right() < beside.left());
    assert_eq!(long.origin.x, below.origin.x);
    assert!(long.bottom() < below.top() && wide.bottom() < below.top());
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
    assert_eq!(some.roles.as_ref(), "Guitar · +3");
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
    assert_eq!(left_out.as_deref(), Some("40 more credits not shown"));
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
    assert!(open.drawn("credit-0-0") && !open.drawn("credit-1-0"));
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
    assert!(top("credit-0-0") < top("credits-state"));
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
fn source_opens_each_edition(cx: &mut TestAppContext) {
    let mut discogs = provider("Discogs", "fetched");
    let pages = ["https://discogs.example/7", "https://discogs.example/8"];
    discogs["pages"] = json!(pages.map(|url| json!({"url": url})));
    let sections = vec![section("performers", false, 1)];
    let mut open = Open::new(credited(sections, vec![discogs]), cx);
    open.click("credits-source-0");
    assert_eq!(open.cx.opened_url().as_deref(), Some(pages[0]));
    open.click("edition-0-1");
    assert_eq!(open.cx.opened_url().as_deref(), Some(pages[1]));
}

#[gpui::test]
fn many_editions_open_together(cx: &mut TestAppContext) {
    let mut discogs = provider("Discogs", "fetched");
    discogs["pages"] = (1..=8)
        .map(|n| json!({"url":format!("https://discogs.example/{n}")}))
        .collect();
    let mut open = Open::new(credited(vec![], vec![discogs]), cx);
    assert!(open.drawn("credits-source-0") && !open.drawn("edition-0-1"));
    open.click("editions-0");
    assert!(open.drawn("edition-0-1"));
    open.click("edition-0-7");
    assert_eq!(
        open.cx.opened_url().as_deref(),
        Some("https://discogs.example/8")
    );
    open.click("editions-0");
    assert!(!open.drawn("edition-0-7"));
}

/// The address comes from a service, which has no say in what else is opened.
#[gpui::test]
fn only_web_addresses_are_opened(cx: &mut TestAppContext) {
    let mut answer = credited(vec![], vec![]);
    answer["identification"]["matched"]["link"] = json!("file:///etc/hosts");
    let mut open = Open::new(answer, cx);
    assert!(open.drawn("not-this-album") && !open.drawn("credits-match"));
}

#[gpui::test]
fn match_opens_its_page(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.click("credits-match");
    assert_eq!(
        open.cx.opened_url().as_deref(),
        Some("https://tin.example/c1")
    );
}

#[test]
fn match_is_named_by_its_edition_or_else_its_album() {
    let named = |answer: Value| {
        let named = shown_of(answer).matched.and_then(|of| of.named);
        named.map(|of| (of.id.scheme, of.id.value))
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
    open.plan("albums.credits", Ok(refused_row(&[decision(3)], 0)));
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
    assert!(!open.drawn("credit-0-0"));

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
    open.plan("albums.credits", Ok(refused_row(&[decision(3)], 0)));
    open.click("not-this-album");
    open.until("removed the match", |page| {
        page.credits.removed.is_some() && page.credits.shown.is_some()
    });
    open.plan("identification.undo", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(unmatched("pending")));
    open.click("undo-not-this-album");
    open.until("took it back", |page| page.credits.removed.is_none());
    open.finished();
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
    let said = "Couldn’t remove the match: that release has no files.";
    assert_eq!(open.trouble().as_deref(), Some(said));
    assert!(open.drawn("credits-trouble") && open.drawn("not-this-album"));
    assert!(!open.drawn("undo-not-this-album"));
}

/// The word that the match changed comes before the answer to the call that
/// changed it.
#[gpui::test]
fn change_during_a_call_is_read_after_it(cx: &mut TestAppContext) {
    let gate = Gate::on("identification.refuse", 0);
    let mut open = Open::gated(credited(vec![], vec![]), Some(&gate), cx);
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(refused_row(&[decision(3)], 0)));
    open.click("not-this-album");
    open.change();
    open.click("not-this-album");
    // It is kept for afterwards, and none is on its way.
    open.page.read_with(open.cx, |page, _| {
        assert!(page.credits.missed && page.credits.reading.is_none());
    });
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
    open.finished();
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
    link.update(cx, |_, cx| cx.emit(CreditsChanged::default()));
    crate::net::rt().block_on(async {
        let _ = client.unsubscribe(&[]).await;
    });
    assert_eq!(asked.of("albums.credits").len(), 1);
}

#[gpui::test]
fn page_behind_another_reads_once_it_is_shown(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.seen(false);
    open.change();
    open.change();
    open.finished();
    assert_eq!(open.reads(), 1);
    open.plan("albums.credits", Ok(credited(vec![], vec![])));
    open.seen(true);
    open.finished();
    assert_eq!(open.reads(), 2);
    assert_eq!(open.asked.of("albums.get").len(), 1);
}

/// New titles can put a credit on other tracks. Plays cannot.
#[gpui::test]
fn change_of_the_album_reads_its_credits_too(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.event(6, vec![LibraryChange::Stats]);
    open.finished();
    assert_eq!((open.reads(), open.asked.of("albums.get").len()), (1, 2));
    open.event(7, vec![LibraryChange::Metadata]);
    open.finished();
    assert_eq!((open.reads(), open.asked.of("albums.get").len()), (2, 3));
}

/// The server sends as one event what changed since the last.
#[gpui::test]
fn event_of_several_words_reads_the_credits_once(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    let both = vec![LibraryChange::Metadata, LibraryChange::Identification];
    open.event(6, both.clone());
    open.finished();
    assert_eq!((open.reads(), open.asked.of("albums.get").len()), (2, 2));

    // The page is of that revision already, which says nothing of a service.
    open.page.update(open.cx, |page, _| page.revision = 6);
    open.event(6, both);
    open.finished();
    assert_eq!((open.reads(), open.asked.of("albums.get").len()), (3, 2));
}

#[gpui::test]
fn plays_and_credits_leave_the_other_records_alone(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.event(6, vec![LibraryChange::Stats, LibraryChange::Credits]);
    let whole = open.page.read_with(open.cx, |page, _| page.whole_wanted);
    assert!(!whole);
    open.finished();
    assert_eq!((open.reads(), open.asked.of("albums.get").len()), (2, 2));
}

fn other_release() -> ReleaseId {
    Id::from_bytes([8; 16]).into()
}

/// The same answer about another release of the group.
fn about(release: ReleaseId, mut answer: Value) -> Value {
    answer["releaseId"] = json!(release);
    answer["identification"]["releaseId"] = json!(release);
    answer
}

impl Open<'_> {
    /// The group is set to show this release, whose credits answer so.
    fn show(&mut self, release: ReleaseId, revision: u64, credits: Result<Value, RpcError>) {
        self.plan("albums.get", Ok(page_of(release, revision)));
        self.plan("history.album", Ok(history_json(revision, 1)));
        self.plan("albums.credits", credits);
        self.event(revision, vec![LibraryChange::Metadata]);
        self.finished();
        let shown = self.page.read_with(self.cx, |page, _| {
            page.page.as_ref().map(|page| page.release_id)
        });
        assert_eq!(shown, Some(release));
    }
}

#[gpui::test]
fn only_the_release_on_the_page_can_be_refused(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.show(other_release(), 6, refused(ErrorCode::Unavailable, "busy"));
    assert!(!open.drawn("credits") && !open.drawn("not-this-album"));

    let answer = about(other_release(), credited(vec![], vec![]));
    open.plan("albums.credits", Ok(answer));
    open.change();
    open.finished();
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.click("not-this-album");
    open.finished();
    let sent = open.asked.of("identification.refuse");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["releaseId"], json!(other_release()));
}

#[gpui::test]
fn undo_is_offered_for_the_release_that_it_is_of(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(refused_row(&[decision(3)], 0)));
    open.click("not-this-album");
    open.finished();
    assert!(open.drawn("undo-not-this-album"));
    let other = about(other_release(), unmatched("nothing"));
    open.show(other_release(), 6, Ok(other));
    assert!(!open.drawn("credits"));
    open.show(release(), 7, Ok(refused_row(&[decision(3)], 0)));
    assert!(open.drawn("undo-not-this-album"));
}

#[gpui::test]
fn refused_match_is_gone_though_nothing_can_be_read(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.plan("albums.credits", refused(ErrorCode::Unavailable, "busy"));
    open.click("not-this-album");
    open.finished();
    assert!(open.drawn("undo-not-this-album") && !open.drawn("not-this-album"));
}

/// An answer from before a refusal has the match that was refused.
#[gpui::test]
fn read_from_before_a_refusal_is_let_go(cx: &mut TestAppContext) {
    let gate = Gate::on("albums.credits", 1);
    let mut open = Open::gated(credited(vec![], vec![]), Some(&gate), cx);
    open.plan("albums.credits", Ok(credited(vec![], vec![])));
    open.change();
    open.event(5, vec![LibraryChange::Artwork]);
    open.plan("identification.refuse", Ok(done(decision(3))));
    // Left before the refusal is answered.
    let page = open.page.clone();
    page.update(open.cx, |page, cx| {
        page.refuse_match(cx);
        page.seen(false, cx);
    });
    open.until("refused the match", |page| page.credits.removed.is_some());
    gate.release_and_flush(&open.client, open.cx);
    // It lands now, unless it was let go.
    open.finished();
    open.plan("albums.credits", Ok(refused_row(&[decision(3)], 0)));
    open.seen(true);
    open.finished();
    open.draw();
    assert!(open.drawn("undo-not-this-album"));
    // The refusal cancelled both the held read and its queued refresh.
    assert_eq!(open.reads(), 3);
}

#[gpui::test]
fn undo_goes_with_the_refusal(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(refused_row(&[decision(3)], 0)));
    open.click("not-this-album");
    open.finished();
    assert!(open.drawn("undo-not-this-album"));
    // The row leaves some out, and it may be one of those.
    open.plan("albums.credits", Ok(refused_row(&[decision(4)], 1)));
    open.change();
    open.finished();
    assert!(open.drawn("undo-not-this-album"));
    // Another client took it back.
    open.plan("albums.credits", Ok(refused_row(&[decision(4)], 0)));
    open.change();
    open.finished();
    assert!(!open.drawn("credits"));
}

#[gpui::test]
fn sources_are_named_for_an_answer_without_anybody(cx: &mut TestAppContext) {
    let mut discogs = provider("Discogs", "fetched");
    discogs["pages"] = json!([]);
    let mut open = Open::new(credited(vec![], vec![discogs]), cx);
    assert!(open.drawn("credits-sources") && open.drawn("from-discogs"));
}

#[gpui::test]
fn trouble_is_said_until_another_match_comes(cx: &mut TestAppContext) {
    let answer = credited(vec![], vec![]);
    let mut open = Open::new(answer.clone(), cx);
    let stale = refused(ErrorCode::PlanStale, "list it again");
    open.plan("identification.refuse", stale);
    open.plan("albums.credits", Ok(answer.clone()));
    open.click("not-this-album");
    open.finished();
    let said = "The match changed. Check the album and try again.";
    assert_eq!(open.trouble().as_deref(), Some(said));
    let mut other = answer;
    other["identification"]["matched"]["edition"]["value"] = json!("c2");
    open.plan("albums.credits", Ok(other));
    open.change();
    open.finished();
    assert!(open.drawn("not-this-album") && !open.drawn("credits-trouble"));
    assert_eq!(open.trouble(), None);
}

/// The page went on to another release while the call was on its way.
#[gpui::test]
fn trouble_is_not_said_of_another_release(cx: &mut TestAppContext) {
    let gate = Gate::on("identification.refuse", 0);
    let mut open = Open::gated(credited(vec![], vec![]), Some(&gate), cx);
    open.plan("identification.refuse", refused(ErrorCode::Invalid, "no"));
    open.click("not-this-album");
    open.plan("albums.get", Ok(page_of(other_release(), 6)));
    open.plan("history.album", Ok(history_json(6, 1)));
    let other = about(other_release(), credited(vec![], vec![]));
    open.plan("albums.credits", Ok(other));
    open.event(6, vec![LibraryChange::Metadata]);
    open.until("showed the other release", |page| {
        page.page
            .as_ref()
            .is_some_and(|page| page.release_id == other_release())
    });
    gate.release_and_flush(&open.client, open.cx);
    open.finished();
    assert_eq!(open.trouble(), None);
    assert!(open.drawn("not-this-album"));
}

/// A track is gone from the album, and what the credits are of has not been
/// read again.
#[gpui::test]
fn credits_of_other_tracks_are_held_back(cx: &mut TestAppContext) {
    let mut first = section("performers", false, 1);
    first["entries"][0]["tracks"] = json!([{"first": 2, "last": 3}]);
    first["entries"][0]["roles"][0]["tracks"] = json!([{"first": 2, "last": 3}]);
    let mut answer = credited(vec![first], vec![provider("Discogs", "fetched")]);
    answer["moreEntries"] = json!(3);
    let mut open = Open::new(answer.clone(), cx);
    assert!(open.drawn("credit-0-0") && !open.drawn("credits-state"));

    let mut fewer = page_of(release(), 6);
    let rows = fewer["tracks"].as_array().map(|rows| rows[..3].to_vec());
    fewer["tracks"] = json!(rows);
    open.plan("albums.get", Ok(fewer));
    open.plan("history.album", Ok(history_json(6, 1)));
    open.plan("albums.credits", refused(ErrorCode::Unavailable, "busy"));
    open.event(6, vec![LibraryChange::Membership]);
    open.finished();
    assert!(!open.drawn("credits-Performers") && !open.drawn("credits-left-out"));
    assert!(open.drawn("not-this-album") && open.drawn("from-discogs"));
    let state = |page: &Album| page.credits.shown.as_ref().and_then(|of| of.state.clone());
    let state = open.page.read_with(open.cx, |page, _| state(page));
    assert_eq!(state.as_deref(), Some("Looking up credits…"));

    answer["identification"]["release"]["trackCount"] = json!(3);
    answer["trackIds"] = json!((0..3).map(track_id).collect::<Vec<_>>());
    answer["sections"][0]["entries"][0]["tracks"] = json!([{"first": 2, "last": 2}]);
    answer["sections"][0]["entries"][0]["roles"][0]["tracks"] = json!([{"first": 2, "last": 2}]);
    open.plan("albums.credits", Ok(answer));
    open.change();
    open.finished();
    assert!(open.drawn("credit-0-0") && !open.drawn("credits-state"));
}

/// Its track list is read later than its credits, or not at all.
#[gpui::test]
fn match_of_tracks_not_listed_is_not_refused(cx: &mut TestAppContext) {
    let providers = vec![provider("Discogs", "fetched")];
    let mut answer = credited(vec![section("performers", false, 1)], providers);
    let mut open = Open::new(answer.clone(), cx);
    answer["identification"]["seen"] = json!("seen-2");
    answer["identification"]["release"]["trackCount"] = json!(3);
    answer["trackIds"] = json!((0..3).map(track_id).collect::<Vec<_>>());
    answer["sections"][0]["entries"] = json!([]);
    open.plan("albums.get", refused(ErrorCode::Unavailable, "busy"));
    open.plan("albums.credits", Ok(answer.clone()));
    open.event(6, vec![LibraryChange::Membership]);
    open.finished();
    assert!(open.drawn("credits-match") && open.drawn("from-discogs"));
    open.click("not-this-album");
    let page = open.page.clone();
    page.update(open.cx, |page, cx| page.refuse_match(cx));
    open.finished();
    assert_eq!(open.asked.of("identification.refuse").len(), 0);

    // With the list read, it is the row that goes with it.
    let mut fewer = page_of(release(), 7);
    let rows = fewer["tracks"].as_array().map(|rows| rows[..3].to_vec());
    fewer["tracks"] = json!(rows);
    open.plan("albums.get", Ok(fewer));
    open.plan("history.album", Ok(history_json(7, 1)));
    open.plan("albums.credits", Ok(answer));
    open.event(7, vec![LibraryChange::Membership]);
    open.finished();
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.click("not-this-album");
    open.finished();
    let sent = open.asked.of("identification.refuse");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["seen"], json!("seen-2"));
}

#[test]
fn tracks_are_compared_by_count_where_none_are_named() {
    let answer = |release: Value| {
        let mut answer = credited(vec![], vec![]);
        answer["trackIds"] = json!([]);
        answer["identification"]["release"] = release;
        answer
    };
    let of = |tracks: u8, missing: u8| json!({"trackCount": tracks, "missingTrackCount": missing});
    assert!(!shown_of(answer(of(TRACKS, 0))).stale);
    // The page lists the tracks whose files are missing too.
    assert!(!shown_of(answer(of(TRACKS, 1))).stale);
    assert!(shown_of(answer(of(TRACKS + 1, 1))).stale);
    assert!(shown_of(answer(of(TRACKS - 1, 0))).stale);
    // The library has the release no longer.
    assert!(shown_of(answer(Value::Null)).stale);
}

/// There is nothing to wait for without a match, whatever the tracks.
#[test]
fn unmatched_album_of_other_tracks_has_no_section() {
    let mut answer = unmatched("nothing");
    answer["identification"]["release"]["trackCount"] = json!(TRACKS + 1);
    assert!(shown_of(answer).is_empty());
}

/// What a satellite's hub can do is not known while it is away.
#[gpui::test]
fn undo_outlasts_a_hub_that_goes_away(cx: &mut TestAppContext) {
    let answer = credited(vec![], vec![]);
    let mut open = Open::new(answer.clone(), cx);
    open.linked_to(Some(CONTRACT_VERSION));
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(refused_row(&[decision(3)], 0)));
    open.click("not-this-album");
    open.finished();

    open.linked_to(None);
    assert!(!open.client.can::<AlbumsCredits>());
    let away = || {
        let error = RpcError::new(ErrorCode::Unavailable, "no route to 10.0.0.4");
        Err(error.with_reason(ErrorReason::HubUnreachable))
    };
    open.plan("identification.undo", away());
    open.plan("albums.credits", away());
    open.click("undo-not-this-album");
    open.finished();
    assert_eq!(open.trouble().as_deref(), Some("The hub doesn’t answer."));
    assert!(open.drawn("credits-trouble") && open.drawn("undo-not-this-album"));

    // Back, it does answer, and can be asked again.
    open.plan("albums.credits", Ok(refused_row(&[decision(3)], 0)));
    open.linked_to(Some(CONTRACT_VERSION));
    assert_eq!(open.trouble(), None);
    assert!(!open.drawn("credits-trouble") && open.drawn("undo-not-this-album"));
    open.plan("identification.undo", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(answer));
    open.click("undo-not-this-album");
    open.finished();
    assert_eq!(open.asked.of("identification.undo").len(), 2);
    assert!(open.drawn("not-this-album") && !open.drawn("undo-not-this-album"));
}

#[gpui::test]
fn older_hub_is_not_asked(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.linked_to(Some(AlbumsCredits::SINCE - 1));
    let before = open.reads();
    open.change();
    open.finished();
    assert_eq!(open.reads(), before);
    assert!(!open.drawn("credits"));
}

#[gpui::test]
fn trouble_of_an_undo_is_not_said_of_another_release(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(refused_row(&[decision(3)], 0)));
    open.click("not-this-album");
    open.finished();
    open.plan("identification.undo", refused(ErrorCode::Invalid, "no"));
    open.plan("albums.credits", Ok(refused_row(&[decision(3)], 0)));
    open.click("undo-not-this-album");
    open.finished();
    assert!(open.drawn("credits-trouble"));
    assert_eq!(open.trouble().as_deref(), Some("Couldn’t undo: no."));

    let other = about(other_release(), credited(vec![], vec![]));
    open.show(other_release(), 6, Ok(other));
    assert!(open.drawn("not-this-album") && !open.drawn("credits-trouble"));
    assert_eq!(open.trouble(), None);
    // The refusal of the first can still be taken back there.
    open.show(release(), 7, Ok(refused_row(&[decision(3)], 0)));
    assert!(open.drawn("undo-not-this-album") && !open.drawn("credits-trouble"));
}

#[gpui::test]
fn listener_who_only_reads_is_offered_no_change(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    let mut net = Net::test_session(Arc::clone(&open.client), ServerRole::Hub);
    net.changes_library = false;
    let net = Arc::new(net);
    let page = open.page.clone();
    page.update(open.cx, |page, _| page.net = Arc::clone(&net));
    open.draw();
    assert!(open.drawn("credits-match") && !open.drawn("not-this-album"));
    page.update(open.cx, |page, _| {
        let (release, decision) = (release(), decision(3));
        page.credits.removed = Some(Removed { release, decision });
        page.credits.shown = None;
    });
    open.draw();
    assert!(open.drawn("credits") && !open.drawn("undo-not-this-album"));
}

#[gpui::test]
fn failed_read_is_tried_again_at_the_next_visit(cx: &mut TestAppContext) {
    let sections = vec![section("performers", false, 1)];
    let mut open = Open::new(credited(sections, vec![]), cx);
    open.plan("albums.credits", refused(ErrorCode::Unavailable, "busy"));
    open.change();
    open.finished();
    assert_eq!(open.reads(), 2);
    assert!(open.drawn("credit-0-0"));
    open.seen(false);
    let sections = vec![section("writing", false, 1)];
    open.plan("albums.credits", Ok(credited(sections, vec![])));
    open.seen(true);
    open.finished();
    assert!(open.reads() == 3 && open.drawn("credits-Writing") && open.drawn("credit-0-0"));
    // One that was read is not.
    open.seen(false);
    open.seen(true);
    open.finished();
    assert_eq!(open.reads(), 3);
}

mod identify;
mod portraits;

#[gpui::test]
fn namesakes_expand_independently_across_rows(cx: &mut TestAppContext) {
    let mut answer = credited(vec![section("performers", false, 2)], vec![]);
    answer["lead"] = people("Lead", 1);
    let mut person = people("Person", 1)[0].take();
    person["sameName"] = json!(true);
    person["tracks"] = json!([{"first":0,"last":1}]);
    person["roles"] = json!([
        {"text":"Guitar","tracks":[{"first":0,"last":0}],"implied":false},
        {"text":"Vocals","tracks":[{"first":1,"last":1}],"implied":false}
    ]);
    answer["lead"][0] = person.clone();
    answer["sections"][0]["entries"] = json!([person, person]);
    let shown = shown_of(answer.clone());
    let lead = &shown.lead[0];
    assert_eq!(lead.roles.as_ref(), "Guitar · Vocals");
    assert_eq!(lead.coverage.as_deref(), Some("2 of 4 tracks"));
    assert_eq!(
        lead.breakdown,
        ["tracks 1–2", "Guitar · track 1", "Vocals · track 2"]
    );
    let mut open = Open::new(answer, cx);
    assert!(!open.drawn("tracks-0-0"));
    open.click("credit-0-1");
    assert!(open.drawn("tracks-0-1") && !open.drawn("tracks-0-0"));
    open.click("credit-lead-0");
    assert!(open.drawn("tracks-lead-0") && open.drawn("tracks-0-1"));
    open.click("credit-0-1");
    assert!(open.drawn("tracks-lead-0") && !open.drawn("tracks-0-1"));
}

#[test]
fn preview_prioritizes_the_lineup_then_guests_and_one_producer() {
    let mut answer = credited(
        vec![
            section("performers", false, 4),
            section("production_and_sound", false, 2),
        ],
        vec![],
    );
    answer["lead"] = people("Lead", 1);
    let people = &mut answer["sections"][0]["entries"];
    people[0]["roles"][0]["text"] = json!("Lead vocals");
    people[1]["bandMember"] = json!(true);
    people[2]["name"] = json!("Lead 1");
    people[2]["roles"][0]["text"] = json!("Featured");
    for index in [0, 1] {
        answer["sections"][1]["entries"][index]["roles"][0]["text"] = json!("Producer");
    }
    let keys = |answer| {
        shown_of(answer)
            .preview()
            .iter()
            .map(|entry| entry.key.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(answer.clone()), ["lead-0", "0-1", "0-0", "1-0"]);
    answer["sections"][0]["entries"][2]["sameName"] = json!(true);
    assert_eq!(keys(answer.clone()), ["lead-0", "0-1", "0-0", "0-2"]);
    answer["lead"] = json!([]);
    answer["sections"][0]["entries"] = json!([]);
    assert_eq!(keys(answer), ["1-0"]);
}

#[test]
fn unpictured_member_appears_once_even_with_a_namesake() {
    let mut answer = credited(vec![section("artwork", true, 1)], vec![]);
    let member = &mut answer["sections"][0]["entries"][0];
    member["sameName"] = json!(true);
    member["bandMember"] = json!(true);
    answer["lead"] = json!([member]);
    let shown = shown_of(answer);
    assert_eq!(shown.preview().len(), 1);
    assert_eq!(shown.preview()[0].key, "lead-0");
}

#[gpui::test]
fn late_credits_leave_the_first_track_in_place(cx: &mut TestAppContext) {
    let gate = Gate::on("albums.credits", 0);
    let mut answer = credited(vec![], vec![]);
    answer["lead"] = people("Band", 4);
    let mut open = Open::pending(answer, [&gate], cx);
    open.until("show the tracks", |page| page.page.is_some());
    open.page
        .update(open.cx, |page, cx| page.mark(track_id(0).into(), cx));
    let y = |open: &mut Open<'_>, width| {
        open.cx.simulate_resize(size(px(width), px(1400.)));
        open.draw();
        open.page.read_with(open.cx, |page, cx| {
            page.tracks
                .read(cx)
                .marked
                .take()
                .unwrap_or_else(|| panic!("first track missing"))
                .origin
                .y
        })
    };
    assert!(!open.drawn("credits-preview"));
    let before = [860., 1400.].map(|width| y(&mut open, width));
    gate.release_and_flush(&open.client, open.cx);
    open.finished();
    assert!(open.drawn("credits-preview"));
    assert_eq!(before, [860., 1400.].map(|width| y(&mut open, width)));
}

#[gpui::test]
fn lineup_fits_the_page_at_each_width(cx: &mut TestAppContext) {
    let mut answer = credited(vec![section("pressing", true, 10)], vec![]);
    answer["lead"] = people("Lineup", 6);
    let mut open = Open::new(answer, cx);
    for width in [1100., 1400., 2000., 2600., 3400.] {
        open.cx.simulate_resize(size(px(width), px(2600.)));
        open.draw();
        let mut at = |id| open.cx.debug_bounds(id).unwrap_or_else(|| panic!("{id}"));
        let first = at("initials-lead-0");
        let last = at("initials-lead-5");
        let bounds = at("credits");
        assert!(first.left() >= bounds.left() && last.right() <= bounds.right());
        assert_eq!(first.size.width, first.size.height);
        assert!((px(144.)..=px(175.)).contains(&first.size.width));
        assert_eq!(at("initials-preview-lead-0").size.width, px(36.));
        assert_eq!(first.top(), last.top());
    }
    assert!(!open.drawn("credits-This pressing"));
    open.click("later-credits");
    assert!(open.drawn("credits-This pressing") && open.drawn("credit-0-9"));
}

#[gpui::test]
fn details_can_stand_alone(cx: &mut TestAppContext) {
    let mut answer = credited(vec![], vec![]);
    answer["trackIds"] = json!([]);
    answer["details"] = json!({
        "labels":[{"name":"North","catalogueNumber":"N-4"},{"name":"West"}],
        "genres":["Rock","Pop"],"styles":["Jangle pop"]
    });
    let shown = shown_of(answer.clone());
    assert_eq!(
        shown.details,
        [
            ("Labels", "North (N-4) · West".into()),
            ("Genres", "Rock · Pop".into()),
            ("Styles", "Jangle pop".into())
        ]
    );
    let mut open = Open::new(answer.clone(), cx);
    assert!(open.drawn("credits-Album details") && open.drawn("credits-preview"));
    answer["details"] = json!({"labels":[],"genres":[],"styles":[]});
    open.plan("albums.credits", Ok(answer));
    open.change();
    open.finished();
    assert!(!open.drawn("credits-Album details") && !open.drawn("credits-preview"));
}

#[test]
fn lead_waits_for_both_track_ids_and_local_count() {
    let mut answer = credited(vec![], vec![]);
    answer["lead"] = people("Band", 2);
    assert_eq!(shown_of(answer.clone()).lead.len(), 2);
    answer["trackIds"][0] = json!(track_id(1));
    let stale = shown_of(answer.clone());
    assert!(stale.stale && stale.lead.is_empty());
    answer["trackIds"][0] = json!(track_id(0));
    answer["identification"]["release"]["trackCount"] = json!(TRACKS + 1);
    let stale = shown_of(answer);
    assert!(stale.stale && stale.lead.is_empty());
}

#[gpui::test]
fn preview_restores_the_exact_track_offset(cx: &mut TestAppContext) {
    let mut answer = credited(vec![section("writing", false, 8)], vec![]);
    answer["lead"] = people("Band", 4);
    let mut open = Open::new(answer, cx);
    open.cx.simulate_resize(size(px(1100.), px(580.)));
    open.draw();
    let state = open.page.read_with(open.cx, |page, _| page.scroll.clone());
    state.update(open.cx, |s, cx| s.jump(61.25, 452., cx));
    open.draw();
    let top = |open: &Open<'_>| state.read_with(open.cx, |s, _| s.top());
    let before = top(&open);
    assert_eq!(before, 61.25);
    open.click("credits-preview");
    let finish = |open: &mut Open<'_>| {
        open.cx
            .executor()
            .advance_clock(std::time::Duration::from_millis(250));
        open.draw();
    };
    finish(&mut open);
    assert!(top(&open) > before);
    assert!(open.drawn("back-to-tracks"));
    open.click("back-to-tracks");
    finish(&mut open);
    assert_eq!(top(&open), before);
    assert!(!open.drawn("back-to-tracks"));

    open.click("credits-preview");
    finish(&mut open);
    assert!(open.drawn("back-to-tracks"));
    state.update(open.cx, |s, cx| s.jump(-s.top(), 452., cx));
    open.draw();
    assert_eq!(top(&open), 0.);
    assert!(!open.drawn("back-to-tracks"));
}

/// Credits is too near the end to come to the top of the window. Opening the later
/// headings makes room for it to.
#[gpui::test]
fn back_to_tracks_outlasts_a_page_that_grows(cx: &mut TestAppContext) {
    let mut answer = credited(vec![section("pressing", true, 40)], vec![]);
    answer["lead"] = people("Band", 4);
    let mut open = Open::new(answer, cx);
    let state = open.page.read_with(open.cx, |page, _| page.scroll.clone());
    for height in [800., 1000.] {
        open.cx.simulate_resize(size(px(1100.), px(height)));
        state.update(open.cx, |s, cx| s.jump(-s.top(), height, cx));
        open.draw();
        let at = |open: &Open<'_>| state.read_with(open.cx, |s, _| (s.top(), s.max()));
        open.click("credits-preview");
        open.cx
            .executor()
            .advance_clock(std::time::Duration::from_millis(250));
        open.draw();
        let (landed, end) = at(&open);
        assert!(landed > 16., "{height}");
        assert_eq!(landed, end, "{height}");
        assert!(open.drawn("back-to-tracks"), "{height}");

        open.click("later-credits");
        open.draw();
        let (top, end) = at(&open);
        assert_eq!(top, landed, "{height}");
        let heading = open.page.read_with(open.cx, |page, cx| {
            page.credits.destination(page.scroll.read(cx))
        });
        assert!(end > landed && heading > Some(landed + 8.), "{height}");
        assert!(open.drawn("back-to-tracks"), "{height}");

        let scroll = |open: &mut Open<'_>, dy: f32| {
            state.update(open.cx, |s, cx| s.jump(dy, height, cx));
            open.draw();
            open.drawn("back-to-tracks")
        };
        assert!(scroll(&mut open, -2.), "{height}");
        assert!(!scroll(&mut open, -8.), "{height}");
        // It does not come back by itself.
        assert!(!scroll(&mut open, 10.), "{height}");
        open.click("later-credits");
    }
}

#[gpui::test]
fn hub_without_credits_leaves_no_room_for_them(cx: &mut TestAppContext) {
    let mut open = Open::new(credited(vec![], vec![]), cx);
    let row_top = |open: &mut Open<'_>| {
        open.page
            .update(open.cx, |page, cx| page.mark(track_id(0).into(), cx));
        open.draw();
        open.page.read_with(open.cx, |page, cx| {
            let row = page.tracks.read(cx).marked.take();
            f32::from(row.unwrap_or_else(|| panic!("no first track")).origin.y)
        })
    };
    let before = row_top(&mut open);
    open.linked_to(Some(20));
    assert_eq!(row_top(&mut open), before - PREVIEW - theme::space::LG);
}
