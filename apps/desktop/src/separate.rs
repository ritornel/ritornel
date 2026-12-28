//! Taking apart what the hub joined: two spellings of an artist, two copies of an
//! album, or the discs of a set. Each is one press, with an undo.

use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{App, ElementId, SharedString, div};
use ritornel_contract::methods::CurationApply;
use ritornel_contract::{
    Answered, ArtistId, CommandId, CurationApplyParams, DecisionId, KeepApartParams, ReleaseId,
    SplitParams, UndoParams,
};
use ritornel_ui::InteractiveExt as _;

use crate::net::Net;
use crate::theme;

pub(crate) const KEEP_SEPARATE: &str = "Keep separate";
pub(crate) const SPLIT: &str = "Split";

/// What is taken apart.
#[derive(Debug, Clone, Copy)]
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

    fn done(self) -> &'static str {
        match self {
            Self::Artists(_) => "Artists kept separate",
            Self::Copies(_) => "Albums kept separate",
            Self::Discs(_) => "Discs split",
        }
    }
}

/// The control that takes them apart, for whoever may change the library.
pub(crate) fn button(
    id: ElementId,
    label: &'static str,
    about: &str,
    joined: Joined,
    net: &Arc<Net>,
) -> Option<impl IntoElement + use<>> {
    let net = Arc::clone(net);
    net.changes_library.then(|| {
        ritornel_ui::reveal_focus(
            div()
                .id(id)
                .debug_selector(move || label.to_owned())
                .rounded(gpui::px(4.))
                .keyboard_button(format!("{label}: {about}"), theme::focus_ring())
                .text_color(theme::dim())
                .hover(|style| style.underline())
                .active(theme::pressed)
                .on_click(move |_, _, cx| {
                    let params = |id| joined.params(id);
                    apply(&net, params, Some(joined.done()), cx);
                })
                .child(label),
        )
    })
}

/// Gives an answer, and says `done` with an undo of it. The page reads itself again when
/// the hub tells that the library changed.
fn apply(
    net: &Arc<Net>,
    params: impl FnOnce(CommandId) -> CurationApplyParams,
    done: Option<&'static str>,
    cx: &mut App,
) {
    let Ok(key) = ritornel_client::idempotency_key() else {
        return;
    };
    let (params, client) = (params(key.into()), Arc::clone(&net.client));
    let told = net
        .rt()
        .spawn(async move { client.call::<CurationApply>(&params).await });
    let net = Arc::clone(net);
    cx.spawn(async move |cx| {
        let answer = told.await;
        cx.update(|cx| {
            let Some(notices) = crate::menu::notices(cx) else {
                return;
            };
            match (answer, done) {
                (Ok(Ok(answered)), Some(done)) => {
                    let undo = undo(&net, &answered);
                    notices.update(cx, |notices, cx| notices.with_undo(done.into(), undo, cx));
                }
                (Ok(Ok(_)), None) => notices.update(cx, |notices, cx| notices.clear_undo(cx)),
                _ => notices.update(cx, |notices, cx| {
                    notices.say(SharedString::from("Couldn’t change the library"), cx);
                }),
            }
        });
    })
    .detach();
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
    use gpui::px;
    use ritornel_contract::Id;
    use serde_json::json;

    use super::*;
    use crate::places::tests::{Answers, hub};
    use crate::shell::{AppState, MainWindow};
    use crate::wall::Wall;

    #[gpui::test]
    fn answer_is_said_with_its_undo(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let id = |byte: u8| Id::from_bytes([byte; 16]);
        let decision = DecisionId::from(id(5));
        let answers = Answers::default();
        let answered = json!({
            "commandId": CommandId::from(id(4)), "status": "done",
            "answers": [{"decisionId": decision}], "moved": true,
        });
        let mut planned = answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        planned.push_back(("curation.apply".into(), Ok(answered.clone())));
        planned.push_back(("curation.apply".into(), Ok(answered)));
        drop(planned);
        let (net, asked) = hub(Vec::new(), answers);
        let (root, cx) = cx.add_window_view(|window, cx| {
            let state = AppState::new(crate::link::unlinked(cx), cx);
            let wall = cx.new(|cx| Wall::new(state.link.clone(), state.player.clone(), cx));
            MainWindow::new(state, wall, window, cx)
        });
        cx.simulate_resize(gpui::size(px(1100.), px(850.)));
        let notices = root.read_with(cx, |root, cx| root.shell.read(cx).notices.clone());
        let net = Arc::new(net);
        let joined = Joined::Discs(id(7).into());
        cx.update(|_, cx| apply(&net, |id| joined.params(id), Some(joined.done()), cx));
        let shown = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            notices.read_with(cx, |notices, _| notices.shown().cloned())
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let notice = loop {
            if let Some(notice) = shown(cx).filter(|notice| notice.undo.is_some()) {
                break notice;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the split was never said"
            );
            std::thread::yield_now();
        };
        assert_eq!(notice.text.as_ref(), "Discs split");
        cx.update(|_, cx| notice.undo.iter().for_each(|undo| undo(cx)));
        while shown(cx).is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "the undo was never done"
            );
            std::thread::yield_now();
        }
        let sent = asked.of("curation.apply");
        let types: Vec<_> = sent
            .iter()
            .filter_map(|params| params.get("type"))
            .collect();
        assert_eq!(types, [&json!("split"), &json!("undo")]);
        let undone = sent.last().and_then(|params| params.get("decisionIds"));
        assert_eq!(undone, Some(&json!([decision])));
    }
}
