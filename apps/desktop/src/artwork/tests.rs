use std::time::Duration;

use gpui::{
    IntoElement, Modifiers, ParentElement, Render, Styled, TestAppContext, VisualTestContext, div,
    point, px, size,
};
use ritornel_contract::{
    ArtworkKeyProgress, ArtworkTarget, ArtworkTileSource, CommandId, Event, Id, LibraryChange,
    LibraryEvent, Permission, Receipt, ServerRole,
};
use serde_json::json;

use super::*;
use crate::history::tests::{descriptor_with_contract, err_reply, gated_hub, reply};
use crate::menu::Entry;
use crate::places::tests::{Asked, until};

fn release() -> ReleaseId {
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
        cassette_only: false,
        is_automatic: false,
        is_chosen: false,
    }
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
        (23, None, false, false),
        (23, None, true, true),
        (23, Some(22), true, false),
        (23, Some(23), false, false),
        (23, Some(23), true, true),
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
    }
    cx.run_until_parked();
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

fn menu(art: &Entity<Artwork>, title: &str, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        let mut entries = Vec::new();
        Artwork::cover_menu(art.clone(), release(), &mut entries, cx);
        let run = entries.into_iter().flatten().find_map(|entry| match entry {
            Entry::Action {
                text,
                run,
                enabled: true,
                ..
            } if text == title => Some(run),
            _ => None,
        });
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
    let mut desc = descriptor_with_contract(ServerRole::Hub, 23, None);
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
