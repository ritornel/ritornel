use std::time::Duration;

use gpui::{
    IntoElement, Modifiers, ParentElement, Render, Styled, TestAppContext, VisualTestContext, div,
    point, px, size,
};
use ritornel_contract::{
    ArtworkKeyProgress, ArtworkTarget, ArtworkTileSource, CONTRACT_VERSION, CommandId, Event, Id,
    LibraryChange, LibraryEvent, Permission, Receipt, ServerRole,
};
use serde_json::json;

use super::*;
use crate::history::tests::{descriptor_with_contract, err_reply, gated_hub, reply};
use crate::menu::Entry;
use crate::places::tests::{Asked, until};

pub(super) fn release() -> ReleaseId {
    Id::from_bytes([5; 16]).into()
}

pub(super) fn tile(id: &str, name: &str) -> ArtworkTile {
    ArtworkTile {
        tile_id: id.to_owned(),
        kind: ArtworkTileKind::Found,
        sources: vec![ArtworkTileSource {
            key: name.to_lowercase(),
            name: name.into(),
            edition_unsure: false,
            credit: None,
            credit_url: None,
        }],
        image_id: None,
        width: None,
        height: None,
        is_automatic: false,
        is_chosen: false,
    }
}

/// The choice that is in force where one is.
fn decision() -> Option<ritornel_contract::DecisionId> {
    Some(Id::from_bytes([7; 16]).into())
}

pub(super) fn offers(seen: &str, names: &[&str]) -> ArtworkOffers {
    ArtworkOffers {
        target: ArtworkTarget::AlbumCover {
            release_id: release(),
        }
        .into(),
        seen: seen.into(),
        tiles: names.iter().map(|name| tile(name, name)).collect(),
        keys: vec![],
        in_force: ArtworkInForce::Automatic,
        decision_id: None,
        pick_state: None,
        library_revision: 1,
    }
}

#[test]
fn arrivals_update_in_place_until_reopened() {
    let old = offers("old", &["a", "b", "c"]);
    let mut fresh = offers("new", &["d", "b", "c", "a"]);
    let image = Some(Id::from_bytes([7; 16]).into());
    if let Some(first) = fresh.tiles.last_mut() {
        first.image_id = image;
        first.width = Some(123);
    }
    let mut visible = fresh.tiles.clone();
    reconcile(&old.tiles, &mut visible);
    let order = |tiles: &[ArtworkTile]| tiles.iter().map(|t| t.tile_id.clone()).collect::<Vec<_>>();
    assert_eq!(order(&visible), ["a", "b", "c", "d"]);
    assert_eq!(visible.first().and_then(|t| t.width), Some(123));
    assert_eq!(visible.first().and_then(|t| t.image_id), image);
    let mut merged = offers("merged", &["b", "d", "c"]);
    if let Some(last) = merged.tiles.last_mut() {
        last.image_id = image;
        last.sources.extend(tile("a", "a").sources);
    }
    reconcile(&visible, &mut merged.tiles);
    assert_eq!(order(&merged.tiles), ["c", "b", "d"]);
    let pending = offers("pending", &["a", "b", "c"]);
    let mut after = offers("after", &["b", "c"]);
    if let Some(last) = after.tiles.last_mut() {
        last.sources.extend(tile("a", "a").sources);
    }
    reconcile(&pending.tiles, &mut after.tiles);
    assert_eq!(order(&after.tiles), ["c", "b"]);
    reconcile(&[], &mut fresh.tiles);
    assert_eq!(order(&fresh.tiles), ["d", "b", "c", "a"]);
}

#[gpui::test]
fn menu_needs_contract_and_write_on_both_hops(cx: &mut TestAppContext) {
    for (local, hub, write, allowed) in [
        (22, None, true, false),
        (CONTRACT_VERSION, None, false, false),
        (CONTRACT_VERSION, None, true, true),
        (CONTRACT_VERSION, Some(22), true, false),
        (CONTRACT_VERSION, Some(CONTRACT_VERSION), false, false),
        (CONTRACT_VERSION, Some(CONTRACT_VERSION), true, true),
    ] {
        let role = if hub.is_some() {
            ServerRole::Satellite
        } else {
            ServerRole::Hub
        };
        let mut desc = descriptor_with_contract(role, local, hub);
        if write || hub.is_some() {
            desc.permissions.push(Permission::LibraryWrite);
        }
        if write && let Some(permissions) = &mut desc.hub_permissions {
            permissions.push(Permission::LibraryWrite);
        }
        let (net, _) = gated_hub(vec![], Some(desc));
        assert_eq!(
            permitted(&net),
            allowed,
            "local {local}, hub {hub:?}, write {write}"
        );
        assert_eq!(can_choose(&net), allowed && net.changes_library);
        let link = cx.update(crate::link::unlinked);
        link.update(cx, |l, _| {
            l.state = crate::link::State::Connected(Arc::new(net))
        });
        let notices = cx.new(|_| Notices::default());
        let art = cx.new(|cx| Artwork::new(link, notices, cx));
        cx.update(|cx| {
            for title in ["Choose Portrait", "Choose Header"] {
                assert_eq!(action(&art, title, cx).is_some(), allowed);
            }
        });
    }
    cx.run_until_parked();
}

#[gpui::test]
fn banner_menu_keeps_both_picture_undos(cx: &mut TestAppContext) {
    use crate::shell::{AppState, Shell};
    use crate::wall::Wall;

    let (_, cx) = cx.add_window_view(|_, _| crate::banner::tests::Scrolled::default());
    let shell = cx.update(|window, cx| {
        let link = crate::link::unlinked(cx);
        let state = AppState::new(link.clone(), cx);
        let wall = cx.new(|cx| Wall::new(link.clone(), state.player.clone(), cx));
        let shell = cx.new(|cx| Shell::new(state, wall, window, cx));
        let (net, _) = gated_hub(vec![], Some(descriptor()));
        link.update(cx, |l, _| {
            l.state = crate::link::State::Connected(Arc::new(net))
        });
        shell
    });
    let artist_id = ArtistId::from(Id::from_bytes([1; 16]));
    let art = shell.read_with(cx, |shell, _| shell.artwork.clone());
    cx.update(|_, cx| {
        let entries = Artwork::artist_menu(art.clone(), artist_id, cx);
        assert!(matches!(
            entries.as_slice(),
            [Some(Entry::Action { .. }), Some(Entry::Action { .. })]
        ));
        art.update(cx, |state, _| {
            state.decisions = vec![
                (
                    ArtworkSubject::ArtistPortrait { artist_id },
                    Id::from_bytes([2; 16]).into(),
                ),
                (
                    ArtworkSubject::ArtistHeader { artist_id },
                    Id::from_bytes([3; 16]).into(),
                ),
            ];
        });
        let titles: Vec<_> = Artwork::artist_menu(art.clone(), artist_id, cx)
            .into_iter()
            .flatten()
            .map(|entry| match entry {
                Entry::Action { text, .. } => text,
                Entry::Separator => "-".into(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            titles,
            [
                "Choose Portrait",
                "Undo Portrait Change",
                "-",
                "Choose Header",
                "Undo Header Change"
            ]
        );
    });
    cx.simulate_resize(size(px(1100.), px(850.)));
    assert!(cx.refresh().is_ok());
    let at = cx.debug_bounds("banner").unwrap_or_default().center();
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, Modifiers::none());
    cx.simulate_mouse_up(at, gpui::MouseButton::Right, Modifiers::none());
    cx.update(|_, cx| assert!(cx.has_global::<crate::menu::Marked>()));
}

struct Host(Entity<Artwork>, Entity<Notices>);

impl Render for Host {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = window.viewport_size().width.into();
        let toast = self
            .1
            .read(cx)
            .shown()
            .map(|n| crate::bar::toast(n, false, width, true, window));
        div()
            .relative()
            .size_full()
            .children(self.0.read(cx).chooser())
            .children(toast)
    }
}

fn artist() -> ArtistId {
    Id::from_bytes([7; 16]).into()
}

fn action(art: &Entity<Artwork>, title: &str, cx: &App) -> Option<crate::menu::Run> {
    let mut entries = Vec::new();
    Artwork::cover_menu(art.clone(), release(), &mut entries, cx);
    entries.extend(Artwork::artist_menu(art.clone(), artist(), cx));
    entries.into_iter().flatten().find_map(|entry| match entry {
        Entry::Action {
            text,
            run,
            enabled: true,
            ..
        } if text == title => Some(run),
        _ => None,
    })
}

fn menu(art: &Entity<Artwork>, title: &str, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        let run = action(art, title, cx);
        assert!(run.is_some(), "missing {title}");
        if let Some(run) = run {
            run(window, cx);
        }
    });
}

fn click(selector: &'static str, cx: &mut VisualTestContext) {
    assert!(cx.refresh().is_ok());
    let bounds = cx.debug_bounds(selector);
    assert!(bounds.is_some(), "missing {selector}");
    cx.simulate_click(bounds.unwrap_or_default().center(), Modifiers::none());
}

fn ready(art: &Entity<Artwork>, seen: &str, cx: &mut TestAppContext) {
    until(cx, seen, |cx| {
        art.read_with(cx, |state, cx| {
            state.chooser().is_some_and(|card| {
                let card = card.read(cx);
                assert_eq!(card.problem, None);
                card.offers
                    .as_ref()
                    .is_some_and(|offers| offers.seen == seen)
            })
        })
    });
}

fn host(
    net: Net,
    cx: &mut TestAppContext,
) -> (
    Entity<Artwork>,
    Entity<Link>,
    Entity<Notices>,
    &mut VisualTestContext,
) {
    cx.executor().allow_parking();
    let link = cx.update(crate::link::unlinked);
    link.update(cx, |l, _| {
        l.state = crate::link::State::Connected(Arc::new(net))
    });
    let notices = cx.new(|_| Notices::default());
    let art = cx.new(|cx| Artwork::new(link.clone(), notices.clone(), cx));
    let (_, cx) = cx.add_window_view(|_, cx| {
        cx.observe(&art, |_, _, cx| cx.notify()).detach();
        cx.observe(&notices, |_, _, cx| cx.notify()).detach();
        Host(art.clone(), notices.clone())
    });
    cx.simulate_resize(size(px(1100.), px(850.)));
    (art, link, notices, cx)
}

fn descriptor() -> ritornel_contract::Descriptor {
    let mut desc = descriptor_with_contract(ServerRole::Hub, CONTRACT_VERSION, None);
    desc.permissions.push(Permission::LibraryWrite);
    desc
}

fn receipt() -> Receipt {
    Receipt::done(CommandId::from(Id::from_bytes([1; 16])), None)
}

#[gpui::test]
fn lookup_refresh_pick_and_both_undo_paths(cx: &mut TestAppContext) {
    let mut first = offers("first", &[]);
    first.keys.push(ArtworkKeyProgress {
        source: "itunes".into(),
        name: "iTunes".into(),
        asked_by: "names".into(),
        state: ArtworkKeyState::NotAsked,
    });
    let mut waiting = offers("waiting", &["iTunes"]);
    waiting.keys = first.keys.clone();
    for key in &mut waiting.keys {
        key.state = ArtworkKeyState::Asking;
    }
    let mut found = offers("found", &["Discogs", "iTunes"]);
    for tile in &mut found.tiles {
        tile.image_id = Some(Id::from_bytes([tile.tile_id.len() as u8; 16]).into());
        tile.width = Some(600);
        tile.height = Some(580);
        tile.is_automatic = tile.tile_id == "iTunes";
    }
    let id = DecisionId::from(Id::from_bytes([2; 16]));
    let chosen = ritornel_contract::ArtworkChosen {
        receipt: receipt(),
        decision_id: id,
    };
    let look = ritornel_contract::ArtworkLookResult {
        receipt: receipt(),
        looking: true,
    };
    let (net, calls) = gated_hub(
        vec![
            reply("artwork.offers", json!(first)),
            reply("artwork.look", json!(look)),
            reply("artwork.offers", json!(waiting)),
            reply("artwork.offers", json!(found)),
            reply("artwork.choose", json!(chosen)),
            reply("artwork.undo", json!(receipt())),
            reply("artwork.offers", json!(found)),
            reply("artwork.choose", json!(chosen)),
            err_reply("artwork.undo", ErrorCode::PlanStale, "superseded"),
        ],
        Some(descriptor()),
    );
    let asked = Asked(calls);
    let (art, link, notices, cx) = host(net, cx);
    menu(&art, "Choose Cover", cx);
    ready(&art, "waiting", cx);
    assert_eq!(
        asked
            .of("artwork.look")
            .first()
            .and_then(|p| p.get("target")),
        Some(&json!(first.target))
    );
    link.update(cx, |l, cx| {
        l.forward(
            Event::Library(LibraryEvent {
                library_revision: 1,
                catalog_revision: 1,
                changed: vec![LibraryChange::ArtworkOffers],
            }),
            cx,
        )
    });
    ready(&art, "found", cx);
    assert!(cx.refresh().is_ok());
    let left = |cx: &mut VisualTestContext, name| cx.debug_bounds(name).unwrap_or_default().left();
    assert!(left(cx, "picture-iTunes") < left(cx, "picture-Discogs"));
    click("picture-iTunes", cx);
    until(cx, "picked", |cx| {
        notices.read_with(cx, |n, _| n.shown().is_some())
    });
    assert_eq!(
        notices.read_with(cx, |n, _| n.shown().map(|n| n.text.clone())),
        Some("Cover set to iTunes".into())
    );
    let params = asked.of("artwork.choose").pop().unwrap_or_default();
    assert_eq!(params.get("seen"), Some(&json!("found")));
    assert_eq!(
        params.get("choice"),
        Some(&json!({"type":"tile","tileId":"iTunes"}))
    );
    click("notice-undo", cx);
    until(cx, "undone", |cx| {
        art.read_with(cx, |a, _| a.decisions.is_empty())
    });
    menu(&art, "Choose Cover", cx);
    ready(&art, "found", cx);
    assert!(cx.refresh().is_ok());
    assert!(left(cx, "picture-iTunes") > left(cx, "picture-Discogs"));
    click("No cover", cx);
    until(cx, "removed", |cx| {
        notices.read_with(cx, |n, _| n.shown().is_some())
    });
    cx.executor().advance_clock(Duration::from_millis(5999));
    cx.run_until_parked();
    assert!(notices.read_with(cx, |n, _| {
        n.shown().is_some_and(|n| n.text == "Cover removed")
    }));
    cx.executor().advance_clock(Duration::from_millis(1));
    cx.run_until_parked();
    assert!(notices.read_with(cx, |n, _| n.shown().is_none()));
    menu(&art, "Undo Cover Change", cx);
    until(cx, "superseded", |cx| {
        notices.read_with(cx, |n, _| n.shown().is_some())
    });
    assert!(notices.read_with(cx, |n, _| {
        n.shown()
            .is_some_and(|n| n.text == "Artwork changed elsewhere")
    }));
    assert!(art.read_with(cx, |a, _| a.decisions.is_empty()));
    assert_eq!(asked.of("artwork.undo").len(), 2);
    for params in asked.of("artwork.undo") {
        assert_eq!(params.get("decisionId"), Some(&json!(id)));
        assert!(params.get("seen").is_none());
    }
}

#[gpui::test]
fn overflowing_grid_keeps_the_actions_and_heading_in_place(cx: &mut TestAppContext) {
    let mut found = offers("six", &["a", "b", "c", "d", "e", "f"]);
    found.in_force = ArtworkInForce::Picked;
    found.decision_id = decision();
    for t in &mut found.tiles {
        t.image_id = Some(Id::from_bytes([3; 16]).into());
        t.is_automatic = t.tile_id == "a";
        t.is_chosen = t.tile_id == "b";
    }
    let (net, calls) = gated_hub(
        vec![
            reply("artwork.offers", json!(found)),
            reply("artwork.offers", json!(found)),
        ],
        Some(descriptor()),
    );
    let (art, _, _, cx) = host(net, cx);
    menu(&art, "Choose Cover", cx);
    ready(&art, "six", cx);
    assert!(cx.refresh().is_ok());
    let card = cx.debug_bounds("artwork-card").unwrap_or_default();
    let grid = cx.debug_bounds("artwork-grid").unwrap_or_default();
    let footer = cx.debug_bounds("artwork-footer").unwrap_or_default();
    assert_eq!(card.size.width, px(936.));
    assert_eq!(card.center(), point(px(550.), px(425.)));
    assert!(card.top() >= px(92.) && card.bottom() <= px(758.));
    assert!(grid.top() > card.top() && grid.bottom() < footer.top());
    assert_eq!(footer.bottom(), card.bottom());
    assert_eq!(
        cx.debug_bounds("picture-a").unwrap_or_default().size.width,
        px(280.)
    );
    assert!(cx.debug_bounds("Use automatic cover").is_some());
    assert!(cx.debug_bounds("automatic-badge").is_some());
    cx.simulate_keystrokes("shift-escape");
    assert!(art.read_with(cx, |a, _| a.chooser().is_some()));
    cx.simulate_keystrokes("escape");
    assert!(art.read_with(cx, |a, _| a.chooser().is_none()));
    menu(&art, "Choose Cover", cx);
    ready(&art, "six", cx);
    assert!(cx.refresh().is_ok());
    cx.simulate_click(point(px(20.), px(20.)), Modifiers::none());
    assert!(art.read_with(cx, |a, _| a.chooser().is_none()));
    assert!(Asked(calls).of("artwork.choose").is_empty());
}

#[gpui::test]
fn files_and_footer_restore_automatic_with_undo(cx: &mut TestAppContext) {
    let mut found = offers("manual", &["own"]);
    found.in_force = ArtworkInForce::None;
    found.decision_id = decision();
    for t in &mut found.tiles {
        t.kind = ArtworkTileKind::Own;
        t.sources.clear();
        t.is_automatic = true;
    }
    let chosen = ritornel_contract::ArtworkChosen {
        receipt: receipt(),
        decision_id: Id::from_bytes([9; 16]).into(),
    };
    let (net, calls) = gated_hub(
        (0..2)
            .flat_map(|_| {
                [
                    reply("artwork.offers", json!(found)),
                    reply("artwork.choose", json!(chosen)),
                    reply("artwork.undo", json!(receipt())),
                ]
            })
            .collect(),
        Some(descriptor()),
    );
    let (art, _, notices, cx) = host(net, cx);
    for action in ["picture-own", "Use automatic cover"] {
        menu(&art, "Choose Cover", cx);
        ready(&art, "manual", cx);
        click(action, cx);
        until(cx, "restored", |cx| {
            notices.read_with(cx, |n, _| n.shown().is_some())
        });
        assert!(
            notices.read_with(cx, |n, _| n.shown().is_some_and(|n| {
                n.text == "Automatic cover restored" && n.undo.is_some()
            }))
        );
        click("notice-undo", cx);
        until(cx, "undone", |cx| {
            art.read_with(cx, |a, _| a.decisions.is_empty())
        });
    }
    let calls = Asked(calls);
    assert_eq!(calls.of("artwork.choose").len(), 2);
    for params in calls.of("artwork.choose") {
        assert_eq!(params.get("choice"), Some(&json!({"type":"automatic"})));
    }
    assert!(calls.of("artwork.look").is_empty());
}

/// A small cover of the files gives way to one that was found, until it is picked.
#[gpui::test]
fn small_cover_of_the_files_is_picked_and_undone(cx: &mut TestAppContext) {
    let mut found = offers("small", &["own", "iTunes"]);
    for tile in &mut found.tiles {
        tile.image_id = Some(Id::from_bytes([4; 16]).into());
        tile.is_automatic = tile.tile_id == "iTunes";
        if tile.tile_id == "own" {
            tile.kind = ArtworkTileKind::Own;
            tile.sources.clear();
        }
    }
    let mut kept = found.clone();
    kept.seen = "kept".into();
    kept.in_force = ArtworkInForce::Own;
    kept.decision_id = decision();
    for tile in &mut kept.tiles {
        tile.is_chosen = tile.tile_id == "own";
    }
    let chosen = ritornel_contract::ArtworkChosen {
        receipt: receipt(),
        decision_id: Id::from_bytes([9; 16]).into(),
    };
    let (net, calls) = gated_hub(
        vec![
            reply("artwork.offers", json!(found)),
            reply("artwork.choose", json!(chosen)),
            reply("artwork.offers", json!(kept)),
            reply("artwork.choose", json!(chosen)),
        ],
        Some(descriptor()),
    );
    let (art, _, notices, cx) = host(net, cx);
    for (seen, action, says) in [
        ("small", "picture-own", "Cover changed"),
        ("kept", "Use automatic cover", "Automatic cover restored"),
    ] {
        menu(&art, "Choose Cover", cx);
        ready(&art, seen, cx);
        click(action, cx);
        until(cx, says, |cx| {
            notices.read_with(cx, |n, _| n.shown().is_some_and(|n| n.text == says))
        });
    }
    let calls = Asked(calls);
    let choices = calls.of("artwork.choose");
    let choices: Vec<_> = choices.iter().map(|of| of.get("choice").cloned()).collect();
    let own = json!({"type": "tile", "tileId": "own"});
    assert_eq!(choices, [Some(own), Some(json!({"type": "automatic"}))]);
}

/// The offers of an album whose files have a cover, and nobody else.
fn own_alone(seen: &str, is_small: bool) -> ArtworkOffers {
    let mut found = offers(seen, &["own"]);
    found.in_force = ArtworkInForce::Own;
    for tile in &mut found.tiles {
        tile.kind = ArtworkTileKind::Own;
        tile.sources.clear();
        tile.is_automatic = !is_small;
    }
    found
}

/// Nothing better was found yet, and nothing is to take its place.
#[gpui::test]
fn small_cover_of_the_files_is_picked_where_it_is_alone(cx: &mut TestAppContext) {
    let alone = own_alone("alone", true);
    let mut removed = own_alone("removed", true);
    removed.in_force = ArtworkInForce::None;
    removed.decision_id = decision();
    let chosen = ritornel_contract::ArtworkChosen {
        receipt: receipt(),
        decision_id: Id::from_bytes([9; 16]).into(),
    };
    let (net, calls) = gated_hub(
        vec![
            reply("artwork.offers", json!(alone)),
            reply("artwork.choose", json!(chosen)),
            reply("artwork.offers", json!(removed)),
            reply("artwork.choose", json!(chosen)),
        ],
        Some(descriptor()),
    );
    let calls = Asked(calls);
    let (art, _, _, cx) = host(net, cx);
    for (count, seen) in [(1, "alone"), (2, "removed")] {
        menu(&art, "Choose Cover", cx);
        ready(&art, seen, cx);
        click("picture-own", cx);
        until(cx, "picked", |_| calls.of("artwork.choose").len() == count);
        until(cx, "closed", |cx| {
            art.read_with(cx, |a, _| a.chooser().is_none())
        });
    }
    for params in calls.of("artwork.choose") {
        let own = json!({"type": "tile", "tileId": "own"});
        assert_eq!(params.get("choice"), Some(&own));
    }
}

#[gpui::test]
fn large_cover_of_the_files_is_no_choice(cx: &mut TestAppContext) {
    let found = own_alone("large", false);
    let (net, calls) = gated_hub(
        vec![reply("artwork.offers", json!(found))],
        Some(descriptor()),
    );
    let (art, _, _, cx) = host(net, cx);
    menu(&art, "Choose Cover", cx);
    ready(&art, "large", cx);
    click("picture-own", cx);
    until(cx, "closed", |cx| {
        art.read_with(cx, |a, _| a.chooser().is_none())
    });
    assert!(Asked(calls).of("artwork.choose").is_empty());
}

fn transition(link: &Entity<Link>, event: LinkEvent, cx: &mut TestAppContext) {
    use crate::link::{State, Why};
    link.update(cx, |link, cx| {
        link.state = match &event {
            LinkEvent::Connected(net) | LinkEvent::Restated(net) => State::Connected(net.clone()),
            LinkEvent::Away => State::Away {
                why: Why::Lost,
                message: None,
                data_dir: None,
            },
            LinkEvent::Server(_) => unreachable!(),
        };
        cx.emit(event);
    });
}

fn picked() -> ritornel_contract::ArtworkChosen {
    ritornel_contract::ArtworkChosen {
        receipt: receipt(),
        decision_id: Id::from_bytes([9; 16]).into(),
    }
}

fn remove_cover(art: &Entity<Artwork>, cx: &mut VisualTestContext) {
    menu(art, "Choose Cover", cx);
    ready(art, "before", cx);
    click("No cover", cx);
    until(cx, "saved the decision", |cx| {
        cx.update(|cx| action(art, "Undo Cover Change", cx).is_some())
    });
}

#[gpui::test]
fn undo_survives_hub_permission_gaps_and_reconnects_until_library_switch(cx: &mut TestAppContext) {
    let library = Id::from_bytes([1; 16]).into();
    let mut satellite = descriptor_with_contract(
        ServerRole::Satellite,
        CONTRACT_VERSION,
        Some(CONTRACT_VERSION),
    );
    satellite.permissions.push(Permission::LibraryWrite);
    satellite.hub_permissions = Some(satellite.permissions.clone());
    let (net, _) = gated_hub(
        vec![
            reply("artwork.offers", json!(offers("before", &[]))),
            reply("artwork.choose", json!(picked())),
        ],
        Some(satellite.clone()),
    );
    let (art, link, _, cx) = host(net.with_library_id(library), cx);
    remove_cover(&art, cx);
    let online = link.read_with(cx, |link, _| link.net().unwrap_or_else(|| unreachable!()));
    let mut missing = satellite.clone();
    missing.hub_permissions = None;
    let (offline, _) = gated_hub(vec![], Some(missing));
    let (reconnected, _) = gated_hub(vec![], Some(satellite.clone()));
    let (other, _) = gated_hub(vec![], Some(satellite));
    let other = other.with_library_id(Id::from_bytes([2; 16]).into());
    for (event, allowed, undo) in [
        (
            LinkEvent::Restated(Arc::new(offline.with_library_id(library))),
            false,
            false,
        ),
        (LinkEvent::Restated(online), true, true),
        (LinkEvent::Away, false, false),
        (
            LinkEvent::Connected(Arc::new(reconnected.with_library_id(library))),
            true,
            true,
        ),
        (LinkEvent::Connected(Arc::new(other)), true, false),
    ] {
        transition(&link, event, cx);
        cx.update(|_, cx| {
            assert_eq!(action(&art, "Choose Cover", cx).is_some(), allowed);
            assert_eq!(action(&art, "Undo Cover Change", cx).is_some(), undo);
        });
    }
    assert!(art.read_with(cx, |art, _| art.decisions.is_empty()));
}

#[gpui::test]
fn invalid_undo_retires_the_menu_item(cx: &mut TestAppContext) {
    let (net, _) = gated_hub(
        vec![
            reply("artwork.offers", json!(offers("before", &[]))),
            reply("artwork.choose", json!(picked())),
            err_reply("artwork.undo", ErrorCode::Invalid, "already undone"),
        ],
        Some(descriptor()),
    );
    let (art, _, _, cx) = host(net, cx);
    remove_cover(&art, cx);
    menu(&art, "Undo Cover Change", cx);
    until(cx, "finished undo", |cx| {
        art.read_with(cx, |a, _| a.writing.is_none())
    });
    cx.update(|_, cx| {
        assert!(action(&art, "Choose Cover", cx).is_some());
        assert!(action(&art, "Undo Cover Change", cx).is_none());
    });
}

#[gpui::test]
fn open_card_refreshes_on_restatement_and_reconnect(cx: &mut TestAppContext) {
    let library = Id::from_bytes([1; 16]).into();
    let mut waiting = offers("waiting", &[]);
    waiting.keys.push(ArtworkKeyProgress {
        source: "itunes".into(),
        name: "iTunes".into(),
        asked_by: "names".into(),
        state: ArtworkKeyState::Asking,
    });
    let (net, _) = gated_hub(
        vec![
            reply("artwork.offers", json!(waiting)),
            reply("artwork.offers", json!(offers("restated", &[]))),
        ],
        Some(descriptor()),
    );
    let (art, link, _, cx) = host(net.with_library_id(library), cx);
    menu(&art, "Choose Cover", cx);
    ready(&art, "waiting", cx);
    let online = link.read_with(cx, |link, _| link.net().unwrap_or_else(|| unreachable!()));
    transition(&link, LinkEvent::Restated(online), cx);
    ready(&art, "restated", cx);
    transition(&link, LinkEvent::Away, cx);
    let (new, _) = gated_hub(
        vec![reply("artwork.offers", json!(offers("connected", &[])))],
        Some(descriptor()),
    );
    transition(
        &link,
        LinkEvent::Connected(Arc::new(new.with_library_id(library))),
        cx,
    );
    ready(&art, "connected", cx);
}

#[gpui::test]
fn stale_choice_refreshes_in_place_before_retry(cx: &mut TestAppContext) {
    let mut fresh = offers("fresh", &["a"]);
    for t in &mut fresh.tiles {
        t.sources = tile("a", "Cover Art Archive").sources;
        t.sources.extend(tile("b", "Discogs").sources);
        t.image_id = Some(Id::from_bytes([3; 16]).into());
    }
    let (net, calls) = gated_hub(
        vec![
            reply("artwork.offers", json!(offers("before", &[]))),
            err_reply("artwork.choose", ErrorCode::PlanStale, "changed"),
            reply("artwork.offers", json!(fresh)),
            reply("artwork.choose", json!(picked())),
        ],
        Some(descriptor()),
    );
    let (art, _, notices, cx) = host(net, cx);
    menu(&art, "Choose Cover", cx);
    ready(&art, "before", cx);
    let original = art.read_with(cx, |a, _| a.chooser());
    click("No cover", cx);
    ready(&art, "fresh", cx);
    assert_eq!(original, art.read_with(cx, |a, _| a.chooser()));
    assert!(notices.read_with(cx, |n, _| n.shown().is_none()));
    click("picture-a", cx);
    until(cx, "closed after retry", |cx| {
        art.read_with(cx, |a, _| a.chooser().is_none())
    });
    assert_eq!(
        notices.read_with(cx, |n, _| n.shown().map(|n| n.text.clone())),
        Some("Cover set to Cover Art Archive".into())
    );
    let choices = Asked(calls).of("artwork.choose");
    assert_eq!(choices.len(), 2);
    assert_eq!(
        choices.last().and_then(|p| p.get("seen")),
        Some(&json!("fresh"))
    );
}

#[gpui::test]
fn unknown_target_is_unavailable(cx: &mut TestAppContext) {
    let mut future = offers("future", &["a"]);
    future.target = ritornel_contract::OpenValue::Unrecognized(Default::default());
    let (net, calls) = gated_hub(
        vec![reply("artwork.offers", json!(future))],
        Some(descriptor()),
    );
    let (art, _, _, cx) = host(net, cx);
    menu(&art, "Choose Cover", cx);
    until(cx, "reported unavailable", |cx| {
        art.read_with(cx, |a, cx| {
            a.chooser().is_some_and(|c| {
                c.read(cx).problem == Some("Artwork unavailable") && c.read(cx).offers.is_none()
            })
        })
    });
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("No cover").is_none());
    assert_eq!(Asked(calls).all().len(), 1);
}

#[gpui::test]
fn tab_reveals_the_next_row_before_keyboard_selection(cx: &mut TestAppContext) {
    let mut found = offers("six", &["a", "b", "c", "d", "e", "f"]);
    for t in &mut found.tiles {
        t.image_id = Some(Id::from_bytes([3; 16]).into());
    }
    let (net, calls) = gated_hub(
        vec![
            reply("artwork.offers", json!(found)),
            reply("artwork.choose", json!(picked())),
        ],
        Some(descriptor()),
    );
    let (art, _, _, cx) = host(net, cx);
    menu(&art, "Choose Cover", cx);
    ready(&art, "six", cx);
    assert!(cx.refresh().is_ok());
    let grid = cx.debug_bounds("artwork-grid").unwrap_or_default();
    let fourth = |cx: &mut VisualTestContext| cx.debug_bounds("picture-d").unwrap_or_default();
    assert!(fourth(cx).bottom() > grid.bottom());
    // Close, then the three scans in the first row and the first in the second.
    cx.simulate_keystrokes("tab tab tab tab tab");
    assert!(cx.refresh().is_ok());
    cx.update(|window, cx| window.simulate_next_frame(cx));
    assert!(cx.refresh().is_ok());
    assert!(fourth(cx).top() >= grid.top() && fourth(cx).bottom() <= grid.bottom());
    cx.update(|window, cx| {
        let keystroke = gpui::Keystroke::parse("enter").unwrap_or_else(|_| unreachable!());
        window.dispatch_keystroke(keystroke.clone(), cx);
        let _ = window.dispatch_event(
            gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
            cx,
        );
    });
    until(cx, "chose the focused scan", |cx| {
        art.read_with(cx, |a, _| !a.decisions.is_empty())
    });
    let choices = Asked(calls).of("artwork.choose");
    assert_eq!(choices.len(), 1);
    assert_eq!(
        choices.first().and_then(|p| p.get("choice")),
        Some(&json!({"type":"tile","tileId":"d"}))
    );
}

#[gpui::test]
fn portrait_choices(cx: &mut TestAppContext) {
    artist_choices(
        "Portrait",
        ArtworkTarget::ArtistPortrait {
            artist_id: artist(),
        },
        cx,
    );
}

#[gpui::test]
fn header_choices(cx: &mut TestAppContext) {
    artist_choices(
        "Header",
        ArtworkTarget::ArtistHeader {
            artist_id: artist(),
        },
        cx,
    );
}

fn artist_choices(name: &str, target: ArtworkTarget, cx: &mut TestAppContext) {
    let mut first = offers("empty", &[]);
    first.target = target.into();
    let mut found = offers("found", &["Fanart.tv"]);
    found.target = target.into();
    for tile in &mut found.tiles {
        tile.image_id = Some(Id::from_bytes([4; 16]).into());
    }
    let mut removed = found.clone();
    removed.in_force = ArtworkInForce::None;
    removed.decision_id = decision();
    removed.seen = "removed".into();
    let (net, calls) = gated_hub(
        vec![
            reply("artwork.offers", json!(first)),
            reply("artwork.offers", json!(found)),
            reply("artwork.choose", json!(picked())),
            reply("artwork.undo", json!(receipt())),
            reply("artwork.offers", json!(found)),
            reply("artwork.choose", json!(picked())),
            reply("artwork.offers", json!(removed)),
            reply("artwork.choose", json!(picked())),
            reply("artwork.undo", json!(receipt())),
        ],
        Some(descriptor()),
    );
    let (art, link, notices, cx) = host(net, cx);
    let choose = format!("Choose {name}");
    let undo = format!("Undo {name} Change");
    menu(&art, &choose, cx);
    ready(&art, "empty", cx);
    link.update(cx, |l, cx| {
        l.forward(
            Event::Library(LibraryEvent {
                library_revision: 1,
                catalog_revision: 1,
                changed: vec![LibraryChange::ArtworkOffers],
            }),
            cx,
        )
    });
    ready(&art, "found", cx);
    assert!(cx.refresh().is_ok());
    let well = cx.debug_bounds("picture-well").unwrap_or_default().size;
    assert!(well.width > px(0.));
    assert_eq!(
        well.width,
        well.height * if name == "Header" { 3. } else { 1. }
    );
    let saved = |text: String, cx: &mut VisualTestContext| {
        until(cx, "saved choice", |cx| {
            notices.read_with(cx, |n, _| {
                n.shown()
                    .is_some_and(|n| n.text == text && n.undo.is_some())
            })
        });
    };
    click("picture-Fanart.tv", cx);
    saved(format!("{name} set to Fanart.tv"), cx);
    click("notice-undo", cx);
    until(cx, "toast undo", |cx| {
        art.read_with(cx, |a, _| a.decisions.is_empty())
    });

    menu(&art, &choose, cx);
    ready(&art, "found", cx);
    click("No picture", cx);
    saved(format!("{name} removed"), cx);
    menu(&art, &choose, cx);
    ready(&art, "removed", cx);
    let automatic = if name == "Header" {
        "Use automatic header"
    } else {
        "Use automatic portrait"
    };
    click(automatic, cx);
    saved(format!("Automatic {} restored", name.to_lowercase()), cx);
    menu(&art, &undo, cx);
    until(cx, "menu undo", |cx| {
        art.read_with(cx, |a, _| a.decisions.is_empty())
    });

    let calls = Asked(calls);
    let reads = calls.of("artwork.offers");
    assert_eq!(reads.len(), 4);
    for read in reads {
        assert_eq!(read.get("subject"), Some(&json!(target)));
    }
    let choices = calls.of("artwork.choose");
    assert_eq!(choices.len(), 3);
    let expected = [
        ("found", json!({"type":"tile","tileId":"Fanart.tv"})),
        ("found", json!({"type":"none"})),
        ("removed", json!({"type":"automatic"})),
    ];
    for (params, (seen, choice)) in choices.iter().zip(expected) {
        assert_eq!(params.get("target"), Some(&json!(target)));
        assert_eq!(params.get("choice"), Some(&choice));
        assert_eq!(params.get("seen"), Some(&json!(seen)));
    }
    let undos = calls.of("artwork.undo");
    assert_eq!(undos.len(), 2);
    for params in undos {
        assert_eq!(params.get("decisionId"), Some(&json!(picked().decision_id)));
    }
}

#[gpui::test]
fn tile_links_never_pick_a_picture(cx: &mut TestAppContext) {
    let mut found = offers("links", &["a"]);
    let Some(tile) = found.tiles.first_mut() else {
        unreachable!()
    };
    tile.image_id = Some(Id::from_bytes([3; 16]).into());
    tile.sources = ["one", "two"]
        .map(|key| ArtworkTileSource {
            key: key.into(),
            name: key.into(),
            edition_unsure: true,
            credit: Some(format!("By {key}")),
            credit_url: Some(format!("https://example.org/{key}")),
        })
        .into();
    let (net, calls) = gated_hub(
        vec![reply("artwork.offers", json!(found))],
        Some(descriptor()),
    );
    let (art, _, _, cx) = host(net, cx);
    menu(&art, "Choose Cover", cx);
    ready(&art, "links", cx);
    for (id, url) in [
        ("tile-credit-a-0", "https://example.org/one"),
        ("tile-credit-a-1", "https://example.org/two"),
    ] {
        click(id, cx);
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some(url));
        assert!(art.read_with(cx, |art, _| art.chooser().is_some()));
    }
    assert!(Asked(calls).of("artwork.choose").is_empty());
}

#[gpui::test]
fn commons_details_leave_the_tile_unselected(cx: &mut TestAppContext) {
    let mut found = offers("commons", &["a", "b", "c"]);
    for (tile, url) in
        found
            .tiles
            .iter_mut()
            .zip([None, Some("file:///a"), Some("https://example.org/a")])
    {
        tile.image_id = Some(Id::from_bytes([3; 16]).into());
        let source = tile.sources.first_mut().unwrap_or_else(|| unreachable!());
        source.key = "wikimedia".into();
        source.credit = Some("Wren — CC BY 4.0 (Wikimedia Commons)".into());
        source.credit_url = url.map(str::to_owned);
    }
    let (net, calls) = gated_hub(
        vec![reply("artwork.offers", json!(found))],
        Some(descriptor()),
    );
    let (art, _, _, cx) = host(net, cx);
    menu(&art, "Choose Cover", cx);
    ready(&art, "commons", cx);
    for id in ["tile-credit-a-0", "tile-credit-b-0", "tile-credit-c-0"] {
        click(id, cx);
    }
    assert!(cx.refresh().is_ok());
    let mut height = |id| {
        cx.debug_bounds(id)
            .unwrap_or_else(|| unreachable!())
            .size
            .height
    };
    let plain = height("tile-credit-a-0-details");
    assert_eq!(plain, height("tile-credit-b-0-details"));
    assert!(plain < height("tile-credit-c-0-details"));
    assert!(cx.debug_bounds("tile-credit-a-0-file").is_none());
    assert!(cx.debug_bounds("tile-credit-b-0-file").is_none());
    assert!(cx.debug_bounds("tile-credit-c-0-file").is_some());
    click("tile-credit-a-0-details", cx);
    cx.run_until_parked();
    assert!(art.read_with(cx, |art, _| art.chooser().is_some()));
    assert!(Asked(calls).of("artwork.choose").is_empty());
}
