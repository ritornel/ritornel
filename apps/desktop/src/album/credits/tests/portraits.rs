//! Portraits on the album page, over the same image route as artist pictures.
use super::*;
use crate::artist::tests::Pictures;
use LibraryChange::{Artwork, Credits, Identification};

const FACE: Id = Id::from_bytes([11; 16]);
const NINTH: Id = Id::from_bytes([12; 16]);
const LATER: Id = Id::from_bytes([13; 16]);

fn cast() -> Value {
    let sections = vec![section("performers", false, 9), section("artwork", true, 1)];
    credited(sections, vec![provider("Tin", "fetched")])
}

/// Set the scale and the image server before any portraits arrive.
fn with_pictures(address: std::net::SocketAddr, cx: &mut TestAppContext) -> Open<'_> {
    let mut open = Open::new(cast(), cx);
    set_pictures(&mut open, address);
    open
}

fn set_pictures(open: &mut Open<'_>, address: std::net::SocketAddr) {
    open.cx.simulate_scale_factor_change(1.);
    open.page.update(open.cx, |page, _| {
        let net = Net::test_session(page.net.client.clone(), ServerRole::Hub);
        page.net = Arc::new(net.with_art(address, vec![64, 96, 128]));
    });
}

fn pictured() -> Value {
    let mut answer = cast();
    let sections = &mut answer["sections"];
    sections[0]["entries"][0]["imageId"] = json!(ImageId::from(FACE));
    sections[0]["entries"][8]["imageId"] = json!(ImageId::from(NINTH));
    sections[1]["entries"][0]["imageId"] = json!(ImageId::from(LATER));
    answer["portraitSources"] = json!([{
        "source": "commons", "credit": "Grey Ink", "creditUrl": "https://ink.example/1"
    }]);
    answer["sections"][0]["entries"][0]["portraitSource"] = answer["portraitSources"][0].clone();
    answer
}

#[test]
fn initials_keep_whole_letters() {
    for (name, expected) in [
        ("Élan", "É"),
        ("Ann Lee (2)", "AL"),
        ("Ann (2)", "A"),
        ("(Echo)", "E"),
        ("  ‘aimée’ de  la  rive ", "AR"),
        ("e\u{301}cho Δέλτα", "E\u{301}Δ"),
        ("李 明", "李明"),
        ("ßeta", "ß"),
        (" — ... ", "?"),
        ("", "?"),
    ] {
        assert_eq!(initials(name), expected);
    }
}

#[gpui::test]
fn older_reply_needs_no_portrait_fields(cx: &mut TestAppContext) {
    let mut open = Open::new(cast(), cx);
    let circle = open.cx.debug_bounds("initials-0-0").unwrap_or_default();
    assert_eq!(circle.size, size(px(56.), px(56.)));
    let entry = open.cx.debug_bounds("credit-0-0").unwrap_or_default();
    assert_eq!(circle.left(), entry.left());
    assert!(!open.drawn("credits-portraits"));
}

#[gpui::test]
fn expanded_rows_request_only_their_own_portraits(cx: &mut TestAppContext) {
    let (pictures, address) = Pictures::start();
    pictures.hold(&[64]);
    let mut open = with_pictures(address, cx);
    open.plan("albums.credits", Ok(pictured()));
    open.change();
    open.until("ask for the visible portrait", |_| {
        pictures.asked(FACE, 64) == 1
    });
    assert!(open.drawn("initials-0-0"));
    pictures.hold(&[]);
    open.until("decode the first picture", |p| {
        p.portraits.contains(FACE, 56)
    });
    let circle = open.cx.debug_bounds("portrait-0-0").unwrap_or_default();
    assert_eq!(circle.size, size(px(56.), px(56.)));
    assert!(!open.drawn("initials-0-0"));
    assert_eq!(pictures.all(), 1);
    open.click("all-Performers");
    open.until("decode the ninth picture", |p| {
        p.portraits.contains(NINTH, 56)
    });
    assert_eq!(pictures.all(), 2);
    open.click("later-credits");
    open.until("decode the later picture", |p| {
        p.portraits.contains(LATER, 56)
    });
    assert_eq!(pictures.all(), 3);
}

#[gpui::test]
fn returning_to_the_first_scale_keeps_its_picture(cx: &mut TestAppContext) {
    let (pictures, address) = Pictures::start();
    let mut open = with_pictures(address, cx);
    open.plan("albums.credits", Ok(pictured()));
    open.change();
    open.until("decode the first picture", |p| {
        p.portraits.contains(FACE, 56)
    });
    pictures.hold(&[128]);
    open.cx.simulate_scale_factor_change(2.);
    open.draw();
    open.until("ask for the sharper picture", |_| {
        pictures.asked(FACE, 128) == 1
    });
    assert!(open.drawn("portrait-0-0"));
    open.cx.simulate_scale_factor_change(1.);
    open.draw();
    open.page.read_with(open.cx, |page, _| {
        assert!(!page.portraits.has_in_flight());
        assert!(page.portraits.contains(FACE, 56));
    });
    pictures.hold(&[]);
    open.cx.simulate_scale_factor_change(2.);
    open.draw();
    open.until("load the sharper picture", |p| {
        p.portraits.contains(FACE, 112)
    });
    assert_eq!(pictures.asked(FACE, 64), 1);
    assert!(open.drawn("portrait-0-0"));
}

#[gpui::test]
fn portraits_load_only_within_a_few_rows_of_the_viewport(cx: &mut TestAppContext) {
    let (pictures, address) = Pictures::start();
    let mut answer = credited(vec![section("performers", false, 21)], vec![]);
    let mut open = Open::new(answer.clone(), cx);
    set_pictures(&mut open, address);
    open.click("all-Performers");
    let window = open.cx.window_handle();
    open.cx
        .simulate_window_resize(window, size(px(1100.), px(500.)));
    open.draw();
    let top = open
        .cx
        .debug_bounds("initials-0-20")
        .unwrap_or_default()
        .top();
    assert!(top > px(860.), "{top:?}");
    answer["sections"][0]["entries"][20]["imageId"] = json!(ImageId::from(FACE));
    open.plan("albums.credits", Ok(answer));
    open.event(5, vec![Artwork]);
    open.finished();
    open.page.read_with(open.cx, |p, _| {
        assert!(!p.portraits.has_in_flight() && p.portraits.len() == 0);
    });
    assert_eq!(pictures.all(), 0);
    open.cx
        .simulate_window_resize(window, size(px(1100.), top - px(100.)));
    open.until("read ahead of the grid", |p| p.portraits.contains(FACE, 56));
    let circle = open.cx.debug_bounds("portrait-0-20").unwrap_or_default();
    assert_eq!(circle.top(), top);
    open.cx
        .simulate_window_resize(window, size(px(1100.), px(2000.)));
    open.draw();
    assert!(open.drawn("portrait-0-20"));
    assert_eq!(pictures.all(), 1);
}

fn missing_portrait(open: &mut Open<'_>, pictures: &Pictures) {
    pictures.missing(&[FACE]);
    open.plan("albums.credits", Ok(pictured()));
    open.change();
    open.until("receive the 404", |p| {
        pictures.asked(FACE, 64) == 1 && !p.portraits.has_in_flight()
    });
    pictures.missing(&[]);
    open.draw();
    assert!(open.drawn("initials-0-0"));
    open.plan("albums.credits", Ok(pictured()));
}

#[gpui::test]
fn credits_retry_a_missing_portrait(cx: &mut TestAppContext) {
    let (pictures, address) = Pictures::start();
    let mut open = with_pictures(address, cx);
    missing_portrait(&mut open, &pictures);
    open.event(5, vec![Credits]);
    open.until("replace the initials", |p| p.portraits.contains(FACE, 56));
    assert_eq!(pictures.asked(FACE, 64), 2);
}

#[gpui::test]
fn unresolved_credits_keep_the_decoded_portrait(cx: &mut TestAppContext) {
    let (pictures, address) = Pictures::start();
    let mut open = with_pictures(address, cx);
    open.plan("albums.credits", Ok(pictured()));
    open.change();
    open.until("load the portrait", |p| p.portraits.contains(FACE, 56));
    open.page.update(open.cx, |page, cx| {
        let mut answer = page.credits.answer.take().unwrap_or_else(|| unreachable!());
        page.arrange_credits(cx);
        assert!(page.portraits.contains(FACE, 56));
        answer.track_ids.clear();
        page.credits.answer = Some(answer);
        page.arrange_credits(cx);
        assert!(page.credits.shown.as_ref().is_some_and(|s| s.stale));
        assert!(page.portraits.contains(FACE, 56));
    });
    open.plan("albums.credits", Ok(pictured()));
    open.change();
    open.finished();
    assert_eq!(pictures.asked(FACE, 64), 1);
    assert!(open.drawn("portrait-0-0"));
    open.plan("albums.credits", Ok(cast()));
    open.change();
    open.finished();
    assert_eq!(open.page.read_with(open.cx, |p, _| p.portraits.len()), 0);
}

#[gpui::test]
fn artwork_burst_shares_one_album_follow_up(cx: &mut TestAppContext) {
    let gate = Gate::on("albums.get", 0);
    let mut open = Open::pending(cast(), [&gate], cx);
    let asked = open.asked.clone();
    open.until("ask for the album", |_| !asked.of("albums.get").is_empty());
    open.plan("albums.get", Ok(page_of(release(), 8)));
    open.plan("history.album", Ok(history_json(8, 1)));
    open.plan("albums.credits", Ok(cast()));
    for revision in 6..=8 {
        open.event(revision, vec![Artwork]);
    }
    gate.release_and_flush(&open.client, open.cx);
    open.finished();
    assert_eq!(open.page.read_with(open.cx, |p, _| p.revision), 8);
    assert_eq!(asked.of("albums.get").len(), 2);
    assert_eq!(open.reads(), 2);
}

#[test]
fn portraits_ease_in_over_the_initials() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let clock = crate::moves::PinGuard::at(start);
    let opacity = || crate::album::picture_opacity(start);
    assert_eq!(opacity(), 0.);
    clock.set(start + Duration::from_millis(100));
    assert!(opacity() > 0. && opacity() < 1.);
    clock.set(start + Duration::from_millis(200));
    assert_eq!(opacity(), 1.);
}

#[gpui::test]
fn artwork_retries_a_missing_picture_under_the_same_id(cx: &mut TestAppContext) {
    let (pictures, address) = Pictures::start();
    let mut open = with_pictures(address, cx);
    missing_portrait(&mut open, &pictures);
    open.event(5, vec![Artwork]);
    open.until("replace the initials", |p| p.portraits.contains(FACE, 56));
    assert_eq!(pictures.asked(FACE, 64), 2);
    assert!(open.drawn("portrait-0-0"));
}

#[gpui::test]
fn returning_hub_retries_missing_portraits(cx: &mut TestAppContext) {
    let (pictures, address) = Pictures::start();
    let mut open = with_pictures(address, cx);
    let restate = |open: &mut Open<'_>, answers| {
        let net = Net::satellite(open.client.clone(), answers).with_art(address, vec![64]);
        open.link
            .update(open.cx, |_, cx| cx.emit(LinkEvent::Restated(Arc::new(net))));
    };
    restate(&mut open, false);
    missing_portrait(&mut open, &pictures);
    open.plan("albums.get", Ok(page_of(release(), 5)));
    open.plan("history.album", Ok(history_json(5, 1)));
    restate(&mut open, true);
    open.until("replace the initials", |p| p.portraits.contains(FACE, 56));
    assert_eq!(pictures.asked(FACE, 64), 2);
    assert!(open.drawn("portrait-0-0"));
}

#[gpui::test]
fn failed_portrait_retries_on_reconnect(cx: &mut TestAppContext) {
    let (pictures, address) = Pictures::start();
    pictures.fail(&[64]);
    let mut open = with_pictures(address, cx);
    open.plan("albums.credits", Ok(pictured()));
    open.change();
    open.until("finish the failed request", |p| {
        pictures.asked(FACE, 64) > 0 && !p.portraits.has_in_flight()
    });
    assert!(open.drawn("initials-0-0"));
    pictures.fail(&[]);
    open.plan("albums.credits", Ok(pictured()));
    open.plan("albums.get", Ok(page_of(release(), 5)));
    open.plan("history.album", Ok(history_json(5, 1)));
    open.link.update(open.cx, |_, cx| {
        let net = Net::test_session(open.client.clone(), ServerRole::Hub);
        cx.emit(LinkEvent::Connected(Arc::new(
            net.with_art(address, vec![64]),
        )));
    });
    open.until("replace the initials", |p| p.portraits.contains(FACE, 56));
    assert!(open.drawn("portrait-0-0"));
}

#[gpui::test]
fn artwork_refreshes_the_open_grid_once(cx: &mut TestAppContext) {
    let (pictures, address) = Pictures::start();
    let mut open = with_pictures(address, cx);
    open.click("all-Performers");
    open.click("later-credits");
    open.plan("albums.credits", Ok(pictured()));
    open.event(5, vec![Artwork]);
    open.until("show all three portraits", |p| p.portraits.len() == 3);
    assert_eq!(pictures.all(), 3);
    assert!(open.drawn("portrait-0-8") && open.drawn("portrait-1-0"));
    assert!(open.drawn("credits-portraits"));
    assert_eq!((open.reads(), open.asked.of("albums.get").len()), (2, 1));

    open.plan("albums.credits", Ok(cast()));
    open.event(5, vec![Artwork, Credits]);
    open.finished();
    assert_eq!(open.reads(), 3);
    assert!(open.drawn("initials-0-8") && !open.drawn("credits-portraits"));
    open.plan("albums.get", Ok(page_of(release(), 6)));
    open.plan("history.album", Ok(history_json(6, 1)));
    open.plan("albums.credits", Ok(pictured()));
    open.event(6, vec![Artwork, Identification, Credits]);
    open.finished();
    assert_eq!((open.reads(), open.asked.of("albums.get").len()), (4, 2));
}

#[gpui::test]
fn background_page_defers_artwork_until_shown(cx: &mut TestAppContext) {
    let mut open = Open::new(cast(), cx);
    open.seen(false);
    open.event(5, vec![Artwork]);
    open.finished();
    assert_eq!(open.reads(), 1);
    open.plan("albums.credits", Ok(cast()));
    open.seen(true);
    open.finished();
    assert_eq!(open.reads(), 2);
}

#[gpui::test]
fn artwork_leaves_refusal_in_place(cx: &mut TestAppContext) {
    let mut open = Open::new(cast(), cx);
    open.plan("identification.refuse", Ok(done(decision(3))));
    open.plan("albums.credits", Ok(refused_row(&[decision(3)], 0)));
    open.click("not-this-album");
    open.finished();
    open.event(5, vec![Artwork]);
    open.finished();
    assert_eq!(open.reads(), 2);
    assert!(open.drawn("undo-not-this-album"));
    open.plan("albums.credits", Ok(refused_row(&[decision(3)], 0)));
    open.event(5, vec![Artwork, Credits]);
    open.finished();
    assert!(open.drawn("undo-not-this-album"));
}

#[gpui::test]
fn portrait_sources_only_link_web_pages(cx: &mut TestAppContext) {
    let mut answer = cast();
    answer["portraitSources"] = json!([
        {"source":"commons", "credit":"Grey Ink", "creditUrl":"https://ink.example/1"},
        {"source":"discogs", "credit":"Amber"},
        {"source":"commons", "credit":"Blue", "creditUrl":"file:///album"},
        {"source":"commons", "credit":"Red", "creditUrl":"javascript:void(0)"},
        {"source":"other", "credit":"  "}
    ]);
    let mut open = Open::new(answer, cx);
    open.hello(descriptor_with_contract(ServerRole::Hub, 27, None));
    open.draw();
    let mut at = |id| open.cx.debug_bounds(id).unwrap_or_default();
    let sources = at("credits-sources");
    assert_eq!(
        at("credits-portraits").top() - sources.bottom(),
        px(theme::space::MD)
    );
    assert!(at("person-credit-0").right() < at("person-credit-1").left());
    for id in ["person-credit-1", "person-credit-2", "person-credit-3"] {
        open.click(id);
        assert!(open.cx.opened_url().is_none());
    }
    assert!(!open.drawn("person-credit-4"));
    open.click("person-credit-0");
    assert_eq!(
        open.cx.opened_url().as_deref(),
        Some("https://ink.example/1")
    );
    let mut alone = cast();
    alone["providers"] = json!([]);
    alone["portraitSources"] = pictured()["portraitSources"].take();
    open.plan("albums.credits", Ok(alone));
    open.change();
    open.finished();
    assert!(!open.drawn("credits-sources"));
    let line = open
        .cx
        .debug_bounds("credits-portraits")
        .unwrap_or_default();
    assert_eq!(line.top(), sources.top());

    let mut blank = cast();
    blank["portraitSources"] = json!([{"source":"theaudiodb"}, {"source":"other", "credit":" "}]);
    open.plan("albums.credits", Ok(blank));
    open.change();
    open.finished();
    assert!(!open.drawn("credits-portraits"));
}

#[gpui::test]
fn trimming_preserves_ids_but_changing_release_drops_them(cx: &mut TestAppContext) {
    let (pictures, address) = Pictures::start();
    let mut open = with_pictures(address, cx);
    open.plan("albums.credits", Ok(pictured()));
    open.change();
    open.until("load the portrait", |p| p.portraits.contains(FACE, 56));
    open.seen(false);
    open.page.update(open.cx, |page, cx| page.trim_behind(cx));
    // The shell can still paint an outgoing page during its fade.
    open.draw();
    assert!(open.drawn("initials-0-0"));
    open.page.read_with(open.cx, |p, _| {
        assert!(!p.portraits.has_in_flight() && p.portraits.len() == 0);
    });
    open.seen(true);
    open.draw();
    open.until("reload the trimmed portrait", |p| {
        p.portraits.contains(FACE, 56)
    });
    assert_eq!(pictures.asked(FACE, 64), 2);
    open.show(other_release(), 6, Ok(about(other_release(), cast())));
    assert!(open.drawn("initials-0-0") && !open.drawn("credits-portraits"));
    open.page.read_with(open.cx, |p, _| {
        assert!(!p.portraits.is_protected(FACE) && p.portraits.len() == 0);
    });
}

impl Open<'_> {
    fn wait_for_read(&mut self, count: usize) {
        let asked = self.asked.clone();
        self.until("start reading credits", |page| {
            page.page.is_some() && asked.of("albums.credits").len() == count
        });
    }
}

#[gpui::test]
fn artwork_while_reading_keeps_the_first_match(cx: &mut TestAppContext) {
    let (_, address) = Pictures::start();
    let first = Gate::on("albums.credits", 0);
    let next = Gate::on("albums.credits", 1);
    let mut open = Open::pending(pictured(), [&first, &next], cx);
    open.hello(descriptor_with_contract(
        ServerRole::Hub,
        CONTRACT_VERSION,
        None,
    ));
    set_pictures(&mut open, address);
    open.wait_for_read(1);
    assert!(open.drawn("Reading match…"));
    open.plan("albums.credits", Ok(cast()));
    open.event(5, vec![Artwork]);
    open.draw();
    assert!(!open.drawn("Match unavailable"));
    assert!(open.drawn("Reading match…"));

    first.release_and_flush(&open.client, open.cx);
    open.wait_for_read(2);
    assert!(open.drawn("credit-0-0") && open.drawn("credits-portraits"));
    open.until("show the first portrait", |p| {
        p.portraits.contains(FACE, 56)
    });
    assert!(open.drawn("portrait-0-0"));
    next.release_and_flush(&open.client, open.cx);
    open.finished();
    assert!(open.drawn("initials-0-0"));
}

#[gpui::test]
fn successive_artwork_changes_show_each_reply(cx: &mut TestAppContext) {
    let gates = [0, 1, 2].map(|n| Gate::on("albums.credits", n));
    let mut open = Open::pending(cast(), &gates, cx);
    let (_, address) = Pictures::start();
    set_pictures(&mut open, address);
    open.wait_for_read(1);
    open.plan("albums.credits", Ok(pictured()));
    open.plan("albums.credits", Ok(credited(vec![], vec![])));
    for (index, gate) in gates.iter().take(2).enumerate() {
        open.event(5, vec![Artwork]);
        open.event(5, vec![Artwork]);
        gate.release_and_flush(&open.client, open.cx);
        open.wait_for_read(index + 2);
        assert!(open.drawn("credit-0-0"));
        assert_eq!(open.drawn("credits-portraits"), index == 1);
    }
    gates[2].release_and_flush(&open.client, open.cx);
    open.finished();
    assert_eq!(open.reads(), 3);
    assert!(!open.drawn("credit-0-0"));
}

#[gpui::test]
fn lead_and_preview_share_the_large_image(cx: &mut TestAppContext) {
    let (pictures, address) = Pictures::start();
    let mut open = with_pictures(address, cx);
    let mut answer = credited(vec![], vec![]);
    answer["lead"] = people("Band", 1);
    answer["lead"][0]["imageId"] = json!(ImageId::from(FACE));
    open.plan("albums.credits", Ok(answer));
    open.change();
    open.until("load a protected lead portrait", |p| {
        p.portraits.is_protected(FACE) && p.portraits.contains(FACE, 175)
    });
    assert_eq!(pictures.all(), 1);
    assert!(open.drawn("portrait-preview-lead-0") && open.drawn("portrait-lead-0"));
}

#[gpui::test]
fn preview_credits_a_featured_performer_in_a_folded_row(cx: &mut TestAppContext) {
    let (_pictures, address) = Pictures::start();
    let mut open = with_pictures(address, cx);
    let mut answer = credited(vec![section("performers", false, 10)], vec![]);
    let guest = &mut answer["sections"][0]["entries"][9];
    guest["roles"][0]["text"] = json!("Featured");
    guest["imageId"] = json!(ImageId::from(FACE));
    guest["portraitSource"] = json!({
        "source":"wikimedia", "credit":"Wren — CC BY 4.0 (Wikimedia Commons)",
        "creditUrl":"https://example.org/File:Wren"
    });
    open.plan("albums.credits", Ok(answer));
    open.change();
    open.until("show the guest", |page| page.portraits.contains(FACE, 56));
    assert!(open.drawn("portrait-preview-0-9") && !open.drawn("credit-0-9"));
    assert!(open.drawn("credits-portraits"));
    open.click("person-credit-0");
    open.click("person-credit-0-file");
    assert_eq!(
        open.cx.opened_url().as_deref(),
        Some("https://example.org/File:Wren")
    );
    open.click("all-Performers");
    assert!(open.drawn("credit-0-9") && !open.drawn("person-credit-1"));
}

#[gpui::test]
fn footer_follows_both_folds_and_the_lineup(cx: &mut TestAppContext) {
    let mut answer = cast();
    answer["lead"] = people("Lead", 1);
    let source = |name| json!({"source":"other", "credit":name});
    answer["portraitSources"] = json!([source("Hidden")]);
    answer["sections"][0]["entries"][8]["portraitSource"] = source("Ninth");
    answer["sections"][1]["entries"][0]["portraitSource"] = source("Later");
    let mut open = Open::new(answer.clone(), cx);
    assert!(!open.drawn("credits-portraits"));
    open.click("all-Performers");
    assert!(open.drawn("person-credit-0") && !open.drawn("person-credit-1"));
    open.click("later-credits");
    assert!(open.drawn("person-credit-1"));
    open.click("all-Performers");
    assert!(!open.drawn("person-credit-1"));
    open.click("later-credits");
    assert!(!open.drawn("credits-portraits"));
    answer["lead"][0]["portraitSource"] = json!({
        "source":"wikimedia", "credit":"User:Ink (talk) — CC BY 4.0 (Wikimedia Commons)",
        "creditUrl":"https://example.org/File:Ink"
    });
    open.plan("albums.credits", Ok(answer));
    open.change();
    open.finished();
    assert!(!open.drawn("person-credit-0-file"));
    open.click("person-credit-0");
    assert!(open.cx.opened_url().is_none());
    open.click("person-credit-0-file");
    assert_eq!(
        open.cx.opened_url().as_deref(),
        Some("https://example.org/File:Ink")
    );
}

#[gpui::test]
fn discogs_has_one_acknowledgment_across_the_footer(cx: &mut TestAppContext) {
    let mut answer = cast();
    for index in 0..2 {
        answer["sections"][0]["entries"][index]["portraitSource"] = json!({
            "source":"discogs", "credit":"Data provided by Discogs",
            "creditUrl":format!("https://discogs.example/{index}")
        });
    }
    let mut open = Open::new(answer.clone(), cx);
    assert!(open.drawn("person-credit-0") && !open.drawn("person-credit-1"));
    answer["providers"] = json!([provider("Discogs", "fetched")]);
    open.plan("albums.credits", Ok(answer));
    open.change();
    open.finished();
    assert!(!open.drawn("from-discogs") && open.drawn("credits-portraits"));
    assert!(!open.drawn("person-credit-1"));
    open.click("person-credit-0");
    assert_eq!(
        open.cx.opened_url().as_deref(),
        Some("https://discogs.example/0")
    );
}
