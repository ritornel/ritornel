//! Taking apart what the hub joined: two spellings of an artist, two copies of an
//! album, or the discs of a set. Each is one press, with an undo.

use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{App, ElementId, Global, div, px};
use ritornel_client::Error;
use ritornel_contract::methods::CurationApply;
use ritornel_contract::{
    Answered, ArtistId, CommandId, CurationApplyParams, DecisionId, ErrorCode, KeepApartParams,
    ReleaseId, SplitParams, UndoParams,
};
use ritornel_ui::button::{Button, Role};

use crate::net::Net;
use crate::theme;

/// What is taken apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Joined {
    Artists([ArtistId; 2]),
    Copies([ReleaseId; 2]),
    Discs(ReleaseId),
}

impl Joined {
    fn params(self, command_id: CommandId) -> CurationApplyParams {
        let (artist_ids, release_ids) = match self {
            Self::Artists(both) => (both.to_vec(), Vec::new()),
            Self::Copies(both) => (Vec::new(), both.to_vec()),
            Self::Discs(release_id) => {
                return CurationApplyParams::Split(SplitParams {
                    command_id,
                    release_id,
                });
            }
        };
        CurationApplyParams::KeepApart(KeepApartParams {
            command_id,
            release_ids,
            artist_ids,
        })
    }

    fn label(self) -> &'static str {
        match self {
            Self::Artists(_) | Self::Copies(_) => "Keep separate",
            Self::Discs(_) => "Split",
        }
    }

    fn done(self) -> &'static str {
        match self {
            Self::Artists(_) => "Artists kept separate",
            Self::Copies(_) => "Albums kept separate",
            Self::Discs(_) => "Discs split",
        }
    }
}

/// The answer that was given last.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Given {
    #[default]
    None,
    /// It is on its way: of a control, or an undo, which is of none.
    Sent(Option<Joined>),
    /// It is done, and the page may not show that yet.
    Done(Joined),
}

impl Global for Given {}

/// The control that takes them apart, for whoever may change the library.
pub(crate) fn button(
    id: impl Into<ElementId>,
    about: &str,
    joined: Joined,
    net: &Arc<Net>,
    cx: &App,
) -> Option<gpui::Div> {
    let net = Arc::clone(net);
    let label = joined.label();
    let given = cx.try_global::<Given>().copied().unwrap_or_default();
    net.changes_library.then(|| {
        let button = Button::new(id, label, Role::Quiet)
            .name(format!("{label}: {about}"))
            .compact()
            .busy(given == Given::Sent(Some(joined)))
            .on_click(move |_, _, cx| press(&net, joined, cx));
        // Its ground under the pointer keeps clear of the words beside it.
        div().mx(px(theme::space::SM)).child(button)
    })
}

/// Takes them apart, unless that is just done: the hub would refuse it, and that would be
/// said in place of the undo.
fn press(net: &Arc<Net>, joined: Joined, cx: &mut App) {
    let has_undo = crate::menu::notices(cx).is_some_and(|notices| {
        let shown = notices.read(cx).shown();
        shown.is_some_and(|notice| notice.undo.is_some())
    });
    if !has_undo || *cx.default_global::<Given>() != Given::Done(joined) {
        apply(net, |id| joined.params(id), Some(joined), cx);
    }
}

/// Gives an answer unless another is on its way, and says what it did to `joined` with an
/// undo of it. The page reads itself again when the hub tells that the library changed.
fn apply(
    net: &Arc<Net>,
    params: impl FnOnce(CommandId) -> CurationApplyParams,
    joined: Option<Joined>,
    cx: &mut App,
) {
    if matches!(cx.default_global::<Given>(), Given::Sent(_)) {
        return;
    }
    let Ok(key) = ritornel_client::idempotency_key() else {
        return;
    };
    let (params, client) = (params(key.into()), Arc::clone(&net.client));
    let told = net
        .rt()
        .spawn(async move { client.call::<CurationApply>(&params).await });
    cx.set_global(Given::Sent(joined));
    cx.refresh_windows();
    let net = Arc::clone(net);
    cx.spawn(async move |cx| {
        let answer = told.await;
        cx.update(|cx| {
            let done = joined.filter(|_| matches!(answer, Ok(Ok(_))));
            cx.set_global(done.map_or(Given::None, Given::Done));
            cx.refresh_windows();
            let Some(notices) = crate::menu::notices(cx) else {
                return;
            };
            notices.update(cx, |notices, cx| match (answer, joined) {
                (Ok(Ok(answered)), Some(joined)) => {
                    notices.with_undo(joined.done().into(), undo(&net, &answered), cx);
                }
                (Ok(Ok(_)), None) => notices.clear_undo(cx),
                (Ok(Err(error)), _) if is_stale(&error) => {
                    notices.say("Library changed elsewhere", cx);
                }
                _ => notices.say("Couldn’t change the library", cx),
            });
        });
    })
    .detach();
}

/// Whether the hub refused as the library is no longer what the page shows.
fn is_stale(error: &Error) -> bool {
    let Error::Call(call) = error else {
        return false;
    };
    let stale = [
        ErrorCode::Invalid,
        ErrorCode::NotFound,
        ErrorCode::PlanStale,
    ];
    stale.contains(&call.known_kind())
}

fn undo(net: &Arc<Net>, answered: &Answered) -> crate::notices::Undo {
    let net = Arc::clone(net);
    let decision_ids: Vec<DecisionId> = answered.answers.iter().map(|of| of.decision_id).collect();
    Rc::new(move |cx| {
        let decision_ids = decision_ids.clone();
        let params = |command_id| {
            CurationApplyParams::Undo(UndoParams {
                command_id,
                decision_ids,
            })
        };
        apply(&net, params, None, cx);
    })
}

#[cfg(test)]
mod tests {
    use ritornel_contract::{Id, RpcError};
    use serde_json::json;

    use super::*;
    use crate::notices::{Notice, Notices};
    use crate::places::tests::{Answers, Asked, hub};
    use crate::shell::{AppState, MainWindow};
    use crate::wall::Wall;

    /// A window whose notices can be read, and a hub that gives these answers.
    fn window(
        answers: Vec<Result<serde_json::Value, RpcError>>,
        cx: &mut gpui::TestAppContext,
    ) -> (
        gpui::Entity<Notices>,
        Arc<Net>,
        Asked,
        &mut gpui::VisualTestContext,
    ) {
        cx.executor().allow_parking();
        let planned = Answers::default();
        planned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(answers.into_iter().map(|of| ("curation.apply".into(), of)));
        let (net, asked) = hub(Vec::new(), planned);
        let (root, cx) = cx.add_window_view(|window, cx| {
            let state = AppState::new(crate::link::unlinked(cx), cx);
            let wall = cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx));
            MainWindow::new(state, wall, window, cx)
        });
        cx.simulate_resize(gpui::size(px(1100.), px(850.)));
        let notices = root.read_with(cx, |root, cx| root.shell.read(cx).notices.clone());
        (notices, Arc::new(net), asked, cx)
    }

    fn id(byte: u8) -> Id {
        Id::from_bytes([byte; 16])
    }

    fn answered() -> serde_json::Value {
        json!({
            "commandId": CommandId::from(id(4)), "status": "done",
            "answers": [{"decisionId": DecisionId::from(id(5))}], "moved": true,
        })
    }

    /// Waits until the window says something that `is` this.
    fn until(
        notices: &gpui::Entity<Notices>,
        cx: &mut gpui::VisualTestContext,
        is: impl Fn(Option<&Notice>) -> bool,
    ) -> Option<Notice> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            cx.run_until_parked();
            let shown = notices.read_with(cx, |notices, _| notices.shown().cloned());
            if is(shown.as_ref()) {
                return shown;
            }
            assert!(std::time::Instant::now() < deadline, "it was never said");
            std::thread::yield_now();
        }
    }

    #[gpui::test]
    fn answer_is_said_with_its_undo(cx: &mut gpui::TestAppContext) {
        let (notices, net, asked, cx) = window(vec![Ok(answered()), Ok(answered())], cx);
        cx.update(|_, cx| press(&net, Joined::Discs(id(7).into()), cx));
        let has_undo = |notice: Option<&Notice>| notice.is_some_and(|of| of.undo.is_some());
        let notice = until(&notices, cx, has_undo);
        assert_eq!(
            notice.as_ref().map(|of| of.text.as_ref()),
            Some("Discs split")
        );
        let undo = notice.and_then(|of| of.undo);
        cx.update(|_, cx| undo.iter().for_each(|undo| undo(cx)));
        until(&notices, cx, |notice| notice.is_none());
        let sent = asked.of("curation.apply");
        let types: Vec<_> = sent.iter().filter_map(|of| of.get("type")).collect();
        assert_eq!(types, [&json!("split"), &json!("undo")]);
        let undone = sent.last().and_then(|params| params.get("decisionIds"));
        assert_eq!(undone, Some(&json!([DecisionId::from(id(5))])));
    }

    /// Neither while the first is on its way, nor before the page shows what it did.
    #[gpui::test]
    fn second_press_sends_nothing_and_leaves_the_undo(cx: &mut gpui::TestAppContext) {
        let gone = RpcError::new(ErrorCode::Invalid, "that release has no discs to split");
        let (notices, net, asked, cx) = window(vec![Ok(answered()), Err(gone)], cx);
        let joined = Joined::Discs(id(7).into());
        cx.update(|_, cx| {
            press(&net, joined, cx);
            press(&net, joined, cx);
        });
        let has_undo = |notice: Option<&Notice>| notice.is_some_and(|of| of.undo.is_some());
        until(&notices, cx, has_undo);
        cx.update(|_, cx| press(&net, joined, cx));
        cx.run_until_parked();
        assert_eq!(asked.of("curation.apply").len(), 1);
        assert!(has_undo(until(&notices, cx, |of| of.is_some()).as_ref()));
    }

    /// Until the undo is answered, neither it nor a control sends anything more.
    #[gpui::test]
    fn second_press_of_the_undo_sends_nothing(cx: &mut gpui::TestAppContext) {
        let answers = vec![Ok(answered()), Ok(answered()), Ok(answered())];
        let (notices, net, asked, cx) = window(answers, cx);
        let joined = Joined::Discs(id(7).into());
        cx.update(|_, cx| press(&net, joined, cx));
        let has_undo = |notice: Option<&Notice>| notice.is_some_and(|of| of.undo.is_some());
        let undo = until(&notices, cx, has_undo).and_then(|of| of.undo);
        cx.update(|_, cx| {
            for _ in 0..2 {
                undo.iter().for_each(|undo| undo(cx));
            }
            press(&net, Joined::Discs(id(8).into()), cx);
            press(&net, joined, cx);
        });
        until(&notices, cx, |notice| notice.is_none());
        assert_eq!(asked.of("curation.apply").len(), 2);
        // Then it can be split again.
        cx.update(|_, cx| press(&net, joined, cx));
        until(&notices, cx, has_undo);
        assert_eq!(asked.of("curation.apply").len(), 3);
    }

    #[gpui::test]
    fn library_that_changed_elsewhere_is_told_from_a_failure(cx: &mut gpui::TestAppContext) {
        let gone = RpcError::new(ErrorCode::Invalid, "that release has no discs to split");
        let failed = RpcError::new(ErrorCode::Internal, "the disk is full");
        let (notices, net, _, cx) = window(vec![Err(gone), Err(failed)], cx);
        for text in ["Library changed elsewhere", "Couldn’t change the library"] {
            cx.update(|_, cx| press(&net, Joined::Discs(id(7).into()), cx));
            until(&notices, cx, |of| {
                of.is_some_and(|of| of.text.as_ref() == text)
            });
        }
    }
}
