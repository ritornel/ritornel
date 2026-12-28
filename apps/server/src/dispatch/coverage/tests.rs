use super::*;

fn every_state() -> impl Iterator<Item = CoverageState> {
    CoverageState::ALL.iter().cloned()
}

/// So that no credit is ever said to be off for want of a place in the order.
#[test]
fn each_state_of_a_credit_has_a_place() {
    for state in CreditState::ALL {
        let state = credit_state(state);
        assert!(MOST_TELLING.contains(&state), "{state:?}");
        assert_eq!(together(&[(state.clone(), false)]), state);
    }
}

#[test]
fn what_is_still_to_come_is_said_before_that_somebody_had_nothing() {
    use CoverageState::{Absent, Fetched, NoCredential, Off, Waiting};
    for (of_each, expected) in [
        ([Absent, Fetched], Fetched),
        ([Absent, Waiting], Waiting),
        ([Absent, NoCredential], NoCredential),
        ([Absent, Off], Absent),
        ([Off, Off], Off),
    ] {
        assert_eq!(together(&of_each.map(|state| (state, false))), expected);
    }
}

#[test]
fn own_picture_is_covered_while_a_better_one_is_looked_for() {
    let looked_for = |state| Far {
        state,
        is_left: true,
        retry_at: None,
    };
    for state in every_state().filter(|state| *state != CoverageState::Fetched) {
        let far = picture(OwnPicture::Local, Some(looked_for(state)), None);
        assert_eq!((far.state, far.is_left), (CoverageState::Local, true));
    }
    let better = picture(
        OwnPicture::Local,
        Some(looked_for(CoverageState::Fetched)),
        None,
    );
    assert_eq!(better.state, CoverageState::Fetched);
    // What a listener chose ends the search.
    let chosen = picture(
        OwnPicture::Chosen,
        Some(looked_for(CoverageState::Waiting)),
        None,
    );
    assert_eq!(
        (chosen.state, chosen.is_left),
        (CoverageState::Chosen, false)
    );
}

#[test]
fn counts_have_each_state_once() {
    let all: Vec<_> = every_state().chain(every_state()).collect();
    let counts = states(all.iter());
    assert_eq!(counts.len(), CoverageState::ALL.len());
    assert!(counts.iter().all(|of| of.count == 2));
    assert_eq!(covered(&counts), 6);
}

#[test]
fn focus_is_a_sessions_own_and_goes_with_it() {
    use ritornel_contract::{Frame, Request, RequestId};

    let (core, _scratch) = crate::testing::core();
    let open = || {
        let session = core.open_session(crate::session::SessionGrant::OWNER);
        let session = session.unwrap();
        session.greet();
        session
    };
    let on = LibrarySubject::Album {
        id: Id::from_bytes([1; 16]).into(),
    };
    let say = |session: &Session, params: serde_json::Value| {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: "focus".to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(response)) = core.dispatch(session, request) else {
            panic!("a request gets a response");
        };
        response.outcome.unwrap();
        core.reconciler().focuses.of(session.id())
    };
    let shown = serde_json::json!({ "subject": on });
    let (first, second) = (open(), open());
    assert_eq!(say(&first, shown.clone()), Some(on));
    assert_eq!(say(&second, shown), Some(on));
    core.close_session(&first);
    assert_eq!(core.reconciler().focuses.of(first.id()), None);
    assert_eq!(core.reconciler().focuses.of(second.id()), Some(on));
    assert_eq!(say(&second, serde_json::json!({})), None);
}

/// Nothing is left to do where nobody can be asked, however far the search was, and a
/// picture that shows still does.
#[test]
fn picture_is_at_rest_where_nobody_can_be_asked() {
    use CoverageState::{Chosen, Fetched, Local, NoCredential};
    for state in every_state() {
        let far = Far {
            state: state.clone(),
            is_left: true,
            retry_at: Some(Instant::now()),
        };
        let is_fetched = state == Fetched;
        for (own, told) in [
            (OwnPicture::Chosen, Chosen),
            (OwnPicture::Local, if is_fetched { Fetched } else { Local }),
            (
                OwnPicture::None,
                if is_fetched { Fetched } else { NoCredential },
            ),
        ] {
            let of = picture(own, Some(far.clone()), Some(&NoCredential));
            assert_eq!(of, at_rest(told), "{own:?} {state:?}");
        }
        assert_eq!(picture(OwnPicture::None, Some(far.clone()), None), far);
    }
    for (own, state) in [
        (OwnPicture::Local, Local),
        (OwnPicture::Chosen, Chosen),
        (OwnPicture::None, NoCredential),
    ] {
        assert_eq!(picture(own, None, Some(&NoCredential)), at_rest(state));
    }
    let unknown = picture(OwnPicture::None, None, None);
    assert_eq!(unknown.state, CoverageState::Blocked);
}

/// A satellite would say it again on each new connection to its hub.
#[test]
fn focus_that_cannot_be_read_is_not_kept() {
    use crate::dispatch::{MethodId, note_focus};

    let session = Session::new(1, crate::session::SessionGrant::OWNER);
    let subject = serde_json::json!({"type": "tin", "id": 1});
    let params = serde_json::json!({ "subject": subject });
    assert!(note_focus(&session, MethodId::Focus, Some(&params)).is_err());
    assert_eq!(session.focus(), None);
    let on = LibrarySubject::Album {
        id: Id::from_bytes([1; 16]).into(),
    };
    let params = serde_json::json!({ "subject": on });
    note_focus(&session, MethodId::AlbumsGet, Some(&params)).unwrap();
    assert_eq!(session.focus(), None);
    note_focus(&session, MethodId::Focus, Some(&params)).unwrap();
    assert_eq!(session.focus(), Some(on));
    note_focus(&session, MethodId::Focus, None).unwrap();
    assert_eq!(session.focus(), None);
}
