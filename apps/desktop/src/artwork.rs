//! The window's artwork chooser. A card owns one reading of a subject and
//! the pictures it shows. Undo belongs to the session, even after the card,
//! the notice and the page have gone away.

mod card;
pub(crate) mod credit;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, AppContext, Context, Entity, EventEmitter, FocusHandle, ScrollHandle, Subscription, Task,
    Window,
};
use ritornel_client::{Error, idempotency_key};
use ritornel_contract::methods::{ArtworkChoose, ArtworkLook, ArtworkOffersCall, ArtworkUndo};
use ritornel_contract::{
    AlbumRef, ArtistId, ArtworkChoice, ArtworkChooseParams, ArtworkInForce, ArtworkKeyState,
    ArtworkLookParams, ArtworkOffers, ArtworkOffersParams, ArtworkSubject, ArtworkTile,
    ArtworkTileKind, ArtworkUndoParams, DecisionId, ErrorCode, ReleaseId,
};

use crate::covers::ImageCache;
use crate::link::{Link, LinkEvent, OffersChanged};
use crate::net::Net;
use crate::notices::Notices;

#[derive(Clone, Copy)]
struct Labels {
    choose: &'static str,
    undo: &'static str,
    own: &'static str,
    heading: &'static str,
    empty: &'static str,
    automatic: &'static str,
    removed: &'static str,
    restored: &'static str,
    picked: &'static str,
    changed: &'static str,
}

const COVER: Labels = Labels {
    choose: "Choose Cover",
    undo: "Undo Cover Change",
    own: "Files",
    heading: "Choose cover",
    empty: "No cover",
    automatic: "Use automatic cover",
    removed: "Cover removed",
    restored: "Automatic cover restored",
    picked: "Cover set to",
    changed: "Cover changed",
};

const PORTRAIT: Labels = Labels {
    choose: "Choose Portrait",
    undo: "Undo Portrait Change",
    own: "Picture folder",
    heading: "Choose portrait",
    empty: "No picture",
    automatic: "Use automatic portrait",
    removed: "Portrait removed",
    restored: "Automatic portrait restored",
    picked: "Portrait set to",
    changed: "Portrait changed",
};

const HEADER: Labels = Labels {
    choose: "Choose Header",
    undo: "Undo Header Change",
    heading: "Choose header",
    automatic: "Use automatic header",
    removed: "Header removed",
    restored: "Automatic header restored",
    picked: "Header set to",
    changed: "Header changed",
    ..PORTRAIT
};

pub(crate) struct Artwork {
    link: Entity<Link>,
    notices: Entity<Notices>,
    active: Option<(Entity<Chooser>, Subscription)>,
    decisions: Vec<(ArtworkSubject, DecisionId)>,
    writing: Option<Task<()>>,
}

fn permitted(net: &Net) -> bool {
    net.holds && net.client.can::<ArtworkOffersCall>() && net.client.can::<ArtworkChoose>()
}

pub(crate) fn can_choose(net: &Net) -> bool {
    net.changes_library && permitted(net)
}

fn labels(subject: ArtworkSubject) -> Labels {
    match subject {
        ArtworkSubject::AlbumCover { .. } => COVER,
        ArtworkSubject::ArtistPortrait { .. } => PORTRAIT,
        ArtworkSubject::ArtistHeader { .. } => HEADER,
    }
}

pub(crate) fn choose(subject: ArtworkSubject, window: &mut Window, cx: &mut App) {
    let Some(shell) = cx
        .try_global::<crate::menu::Here>()
        .and_then(|here| here.0.upgrade())
    else {
        return;
    };
    let artwork = shell.read(cx).artwork.clone();
    artwork.update(cx, |state, cx| {
        state.open(subject, labels(subject), window, cx)
    });
}

/// The same action as the picture menu, also reachable by tab.
pub(crate) fn chooser_button(
    subject: ArtworkSubject,
    group: &'static str,
) -> impl gpui::IntoElement {
    use crate::theme::{self, on_media, space, text};
    use gpui::{InteractiveElement, ParentElement, StatefulInteractiveElement, Styled, div, px};
    use ritornel_ui::InteractiveExt as _;
    let label = labels(subject).choose;
    let button = div()
        .id(label)
        .debug_selector(move || label.into())
        .flex_none()
        .px(px(space::LG))
        .h(px(theme::control::COMPACT))
        .flex()
        .items_center()
        .rounded_full()
        .text_size(px(text::LABEL))
        .font_weight(text::WEIGHT_MEDIUM)
        .text_color(on_media::ink())
        .bg(on_media::dark().opacity(0.84))
        .cursor_pointer()
        .opacity(0.)
        .keyboard_button(label, on_media::white())
        .group_hover(group, |s| s.opacity(1.))
        .focus_visible(|s| ritornel_ui::focus_ring(on_media::white(), s).opacity(1.))
        .hover(|s| s.bg(on_media::dark()).text_color(on_media::white()))
        .active(theme::pressed)
        .on_click(move |_, window, cx| choose(subject, window, cx))
        .child(label);
    ritornel_ui::reveal_focus(button)
}

impl Artwork {
    pub(crate) fn new(
        link: Entity<Link>,
        notices: Entity<Notices>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (mut holds, mut library) = link
            .read(cx)
            .net()
            .map_or((false, None), |net| (net.holds, net.library_id));
        cx.subscribe(&link, move |this: &mut Self, _, event: &LinkEvent, cx| {
            let net = match event {
                LinkEvent::Server(_) => return,
                LinkEvent::Restated(net) | LinkEvent::Connected(net) => Some(net),
                LinkEvent::Away => None,
            };
            let switched = net.is_some_and(|net| {
                let switched = crate::net::library_switched(holds, library, net);
                library = if switched || !holds {
                    net.library_id
                } else {
                    net.library_id.or(library)
                };
                holds = net.holds;
                switched
            });
            let available = net.filter(|net| permitted(net));
            if switched {
                this.decisions.clear();
            }
            if switched || available.is_none() {
                this.writing = None;
                this.notices.update(cx, |n, cx| n.clear_undo(cx));
            }
            if let Some(card) = this.chooser() {
                card.update(cx, |card, cx| {
                    if switched {
                        cx.emit(CardEvent::Close);
                    } else {
                        card.refresh(available.cloned(), cx);
                    }
                });
            }
        })
        .detach();
        Self {
            link,
            notices,
            active: None,
            decisions: Vec::new(),
            writing: None,
        }
    }

    pub(crate) fn chooser(&self) -> Option<Entity<Chooser>> {
        self.active.as_ref().map(|(card, _)| card.clone())
    }

    fn available(&self, cx: &App) -> Option<Arc<Net>> {
        self.link
            .read(cx)
            .net()
            .filter(|net| self.writing.is_none() && permitted(net))
    }

    pub(crate) fn cover_menu(
        artwork: Entity<Self>,
        release: ReleaseId,
        entries: &mut Vec<Option<crate::menu::Entry>>,
        cx: &App,
    ) {
        // Name the release on the page even if a group later changes its default.
        let subject = ArtworkSubject::AlbumCover {
            album: AlbumRef::Release { id: release },
        };
        Self::picture_menu(artwork, subject, entries, cx);
    }

    pub(crate) fn artist_menu(
        artwork: Entity<Self>,
        artist_id: ArtistId,
        cx: &App,
    ) -> Vec<Option<crate::menu::Entry>> {
        let mut entries = Vec::new();
        for subject in [
            ArtworkSubject::ArtistPortrait { artist_id },
            ArtworkSubject::ArtistHeader { artist_id },
        ] {
            Self::picture_menu(artwork.clone(), subject, &mut entries, cx);
        }
        entries
    }

    fn picture_menu(
        artwork: Entity<Self>,
        subject: ArtworkSubject,
        entries: &mut Vec<Option<crate::menu::Entry>>,
        cx: &App,
    ) {
        use crate::menu::{SEPARATOR, item};

        let state = artwork.read(cx);
        if state.available(cx).is_none() {
            return;
        }
        let labels = labels(subject);
        let open = artwork.clone();
        let undo = state.decisions.iter().find(|(of, _)| *of == subject);
        let adjacent_choices = matches!(subject, ArtworkSubject::ArtistHeader { .. })
            && entries.len() == 1
            && undo.is_none();
        if !entries.is_empty() && !adjacent_choices {
            entries.push(SEPARATOR);
        }
        entries.push(item(labels.choose, move |window, cx| {
            open.update(cx, |state, cx| state.open(subject, labels, window, cx));
        }));
        if let Some(&(_, id)) = undo {
            entries.push(item(labels.undo, move |_, cx| {
                artwork.update(cx, |state, cx| state.undo(subject, id, cx));
            }));
        }
    }

    fn open(
        &mut self,
        subject: ArtworkSubject,
        labels: Labels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(net) = self.available(cx) else {
            return;
        };
        if self.active.is_some() {
            return;
        }
        self.notices.update(cx, |n, cx| n.clear_undo(cx));
        ritornel_ui::OverlayHost::dismiss(window, cx);
        let saved = window.focused(cx);
        let card = cx.new(|cx| Chooser::new(net, &self.link, subject, labels, window, cx));
        let focus = card.read(cx).focus.clone();
        window.focus(&focus, cx);
        ritornel_ui::set_modal(Some(focus), window, cx);
        let done = cx.subscribe_in(
            &card,
            window,
            move |this, card, event, window, cx| match event {
                CardEvent::Choose(params, message) => {
                    if let Some(net) = this.available(cx)
                        && card
                            .read(cx)
                            .net
                            .as_ref()
                            .is_some_and(|n| n.same_session(&net))
                    {
                        this.choose(net, subject, params.clone(), message.clone(), cx);
                    }
                }
                CardEvent::Close => {
                    this.active = None;
                    ritornel_ui::set_modal(None, window, cx);
                    if let Some(saved) = &saved {
                        window.focus(saved, cx);
                    }
                    cx.notify();
                }
            },
        );
        self.active = Some((card, done));
        cx.notify();
    }

    pub(crate) fn close_window(&mut self) {
        self.active = None;
    }

    fn choose(
        &mut self,
        net: Arc<Net>,
        subject: ArtworkSubject,
        params: ArtworkChooseParams,
        message: String,
        cx: &mut Context<Self>,
    ) {
        let write = net
            .rt()
            .spawn(async move { net.client.call::<ArtworkChoose>(&params).await });
        self.writing = Some(cx.spawn(async move |this, cx| {
            let result = write.await;
            let _ = this.update(cx, |state, cx| {
                state.writing = None;
                if let Some(card) = state.chooser() {
                    if stale(&result) {
                        return card.update(cx, |card, cx| card.read(cx));
                    }
                    card.update(cx, |_, cx| cx.emit(CardEvent::Close));
                }
                let id = match result {
                    Ok(Ok(chosen)) => chosen.decision_id,
                    _ => return state.failure(result, cx),
                };
                state.decisions.retain(|(of, _)| *of != subject);
                state.decisions.push((subject, id));
                let owner = cx.entity().downgrade();
                let undo = Rc::new(move |cx: &mut App| {
                    let _ = owner.update(cx, |state, cx| state.undo(subject, id, cx));
                });
                state
                    .notices
                    .update(cx, |n, cx| n.with_undo(message, undo, cx));
            });
        }));
    }

    fn undo(&mut self, subject: ArtworkSubject, id: DecisionId, cx: &mut Context<Self>) {
        let Some(net) = self.available(cx) else {
            return;
        };
        if !self.decisions.contains(&(subject, id)) {
            return;
        }
        self.notices.update(cx, |n, cx| n.clear_undo(cx));
        let write = net.rt().spawn(async move {
            let params = ArtworkUndoParams {
                command_id: idempotency_key()?.into(),
                decision_id: id,
            };
            net.client.call::<ArtworkUndo>(&params).await
        });
        self.writing = Some(cx.spawn(async move |this, cx| {
            let result = write.await;
            let _ = this.update(cx, |state, cx| {
                state.writing = None;
                if matches!(&result, Ok(Ok(_)))
                    || matches!(&result, Ok(Err(Error::Call(rpc))) if matches!(
                        rpc.known_kind(), ErrorCode::PlanStale | ErrorCode::Invalid
                    ))
                {
                    state.decisions.retain(|(_, decision)| *decision != id);
                }
                if !matches!(&result, Ok(Ok(_))) {
                    state.failure(result, cx);
                }
            });
        }));
    }

    fn failure<T>(&self, result: Answer<T>, cx: &mut Context<Self>) {
        let message = if stale(&result) {
            "Artwork changed elsewhere"
        } else {
            "Couldn’t change artwork"
        };
        self.notices.update(cx, |n, cx| n.say(message, cx));
    }
}

type Answer<T> = Result<Result<T, Error>, tokio::task::JoinError>;

fn stale<T>(result: &Answer<T>) -> bool {
    matches!(result, Ok(Err(Error::Call(rpc))) if rpc.known_kind() == ErrorCode::PlanStale)
}

enum CardEvent {
    Close,
    Choose(ArtworkChooseParams, String),
}

pub(crate) struct Chooser {
    net: Option<Arc<Net>>,
    scroll: ScrollHandle,
    revealed: Rc<RefCell<Option<FocusHandle>>>,
    pub(crate) focus: FocusHandle,
    subject: ArtworkSubject,
    labels: Labels,
    offers: Option<ArtworkOffers>,
    pictures: ImageCache,
    reading: Option<Task<()>>,
    again: bool,
    lookup: Option<Task<()>>,
    problem: Option<&'static str>,
}

impl EventEmitter<CardEvent> for Chooser {}

impl Chooser {
    fn new(
        net: Arc<Net>,
        link: &Entity<Link>,
        subject: ArtworkSubject,
        labels: Labels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(|card, cx| {
            card.pictures.drain(None, cx);
        })
        .detach();
        cx.subscribe(link, |card: &mut Self, _, _: &OffersChanged, cx| {
            card.pictures.retry_missing();
            card.read(cx);
        })
        .detach();
        let focus = cx.focus_handle();
        cx.on_focus_out(&focus, window, |card: &mut Self, _, window, cx| {
            if ritornel_ui::modal_allows(&Some(card.focus.clone()), window, cx) {
                window.focus(&card.focus, cx);
            }
        })
        .detach();
        let mut card = Self {
            net: Some(net),
            scroll: ScrollHandle::new(),
            revealed: Rc::default(),
            focus,
            subject,
            labels,
            offers: None,
            pictures: ImageCache::scans(),
            reading: None,
            again: false,
            lookup: None,
            problem: None,
        };
        card.read(cx);
        card
    }

    // A new session or a restarted hub can leave either reply outstanding.
    fn refresh(&mut self, net: Option<Arc<Net>>, cx: &mut Context<Self>) {
        self.reading = None;
        self.lookup = None;
        self.again = false;
        self.pictures.reset_session();
        self.net = net;
        if self.net.is_some() {
            self.problem = None;
            self.read(cx);
        } else {
            self.offers = None;
            self.problem = Some("Artwork unavailable");
        }
        cx.notify();
    }

    // Coalesce bursts, including changes sent while the first read is on the wire.
    fn read(&mut self, cx: &mut Context<Self>) {
        let Some(net) = &self.net else { return };
        if self.reading.is_some() {
            self.again = true;
            return;
        }
        let params = ArtworkOffersParams {
            subject: self.subject,
        };
        let client = net.client.clone();
        let read = net
            .rt()
            .spawn(async move { client.call::<ArtworkOffersCall>(&params).await });
        self.reading = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            let _ = this.update(cx, |card, cx| {
                card.reading = None;
                if let Ok(Ok(mut offers)) = answer
                    && let Some(&target) = offers.target.known()
                {
                    card.problem = None;
                    if let Some(old) = &card.offers {
                        reconcile(&old.tiles, &mut offers.tiles);
                    } else if needs_look(&offers) {
                        card.look(target, cx);
                    }
                    card.offers = Some(offers);
                } else {
                    card.offers = None;
                    card.problem = Some("Artwork unavailable");
                }
                if std::mem::take(&mut card.again) {
                    card.read(cx);
                }
                cx.notify();
            });
        }));
    }

    fn look(&mut self, target: ritornel_contract::ArtworkTarget, cx: &mut Context<Self>) {
        let Some(net) = &self.net else { return };
        let client = net.client.clone();
        let look = net.rt().spawn(async move {
            let params = ArtworkLookParams {
                command_id: idempotency_key()?.into(),
                target,
            };
            client.call::<ArtworkLook>(&params).await
        });
        self.lookup = Some(cx.spawn(async move |this, cx| {
            let answer = look.await;
            let _ = this.update(cx, |card, cx| {
                card.lookup = None;
                match answer {
                    Ok(Ok(result)) => {
                        if result.looking {
                            card.read(cx);
                        }
                    }
                    _ => {
                        card.problem = Some("Lookup unavailable");
                    }
                }
                cx.notify();
            });
        }));
    }

    /// Bind the write to what was drawn. A new reply can be in the model
    /// before its frame has replaced the one under the pointer.
    fn select(
        &self,
        choice: Option<ArtworkChoice>,
        text: String,
        cx: &Context<Self>,
    ) -> impl Fn(&mut Window, &mut App) + Clone + use<> {
        let owner = cx.entity().downgrade();
        let shown = self
            .offers
            .as_ref()
            .and_then(|o| Some((*o.target.known()?, o.seen.clone())));
        move |_, cx| {
            let _ = owner.update(cx, |card, cx| {
                let Some(choice) = &choice else {
                    cx.emit(CardEvent::Close);
                    return;
                };
                let Some((target, seen)) = &shown else { return };
                let Ok(key) = idempotency_key() else {
                    card.problem = Some("Couldn’t change artwork");
                    cx.notify();
                    return;
                };
                let params = ArtworkChooseParams {
                    command_id: key.into(),
                    target: *target,
                    seen: seen.clone(),
                    choice: choice.clone(),
                };
                cx.emit(CardEvent::Choose(params, text.clone()));
            });
        }
    }
}

fn needs_look(offers: &ArtworkOffers) -> bool {
    use ArtworkKeyState::{Asking, NotAsked, NotNow};
    // A service can already have named a picture whose download is still pending.
    if offers
        .tiles
        .iter()
        .any(|t| t.kind == ArtworkTileKind::Found && t.image_id.is_none())
        || offers.pick_state == Some(Asking)
    {
        return true;
    }
    offers
        .keys
        .iter()
        .map(|k| &k.state)
        .chain(&offers.pick_state)
        .any(|state| matches!(state, NotAsked | NotNow))
}

// Keep the earliest slot of a merged picture, even if its new representative
// has a different image ID. A pending offer has no pixels to match: use its
// source only when it disappeared into a single unambiguous merged tile.
fn reconcile(old: &[ArtworkTile], tiles: &mut [ArtworkTile]) {
    let mut slots = Vec::new();
    for (index, prior) in old.iter().enumerate() {
        let direct = tiles.iter().find(|t| t.tile_id == prior.tile_id);
        let image = tiles.iter().find(|t| {
            t.kind == prior.kind && prior.image_id.is_some() && t.image_id == prior.image_id
        });
        let merged = || {
            let mut matches = tiles.iter().filter(|tile| {
                tile.sources.len() > prior.sources.len()
                    && !prior.sources.is_empty()
                    && prior
                        .sources
                        .iter()
                        .all(|s| tile.sources.iter().any(|t| s.key == t.key))
            });
            let first = matches.next()?;
            matches.next().is_none().then_some(first)
        };
        if let Some(tile) = direct.or(image).or_else(merged) {
            slots.push((tile.tile_id.clone(), index));
        }
    }
    tiles.sort_by_key(|tile| {
        slots
            .iter()
            .find(|(id, _)| *id == tile.tile_id)
            .map_or(old.len(), |(_, slot)| *slot)
    });
}
