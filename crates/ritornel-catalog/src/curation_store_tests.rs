use ritornel_contract::{DecisionId, Id, ProposalId};

#[test]
fn kept_ids_are_bare_and_read_as_their_kind() {
    let id = Id::from_bytes([0x5a; 16]);
    let proposal: Option<ProposalId> = super::kept_id(&id.to_string());
    assert_eq!(proposal, Some(ProposalId::from(id)));
    let typed = DecisionId::from(id).to_string();
    let read: Option<DecisionId> = super::kept_id(&typed);
    assert_eq!(read, None);
}

#[test]
fn live_curation_application_ignores_dormant_or_missing_releases_and_groups() {
    let decisions = vec![
        (
            1,
            "release_group_choice".to_owned(),
            r#"{"releaseGroupId":99,"releaseId":42}"#.to_owned(),
        ),
        (
            2,
            "group_presentation".to_owned(),
            r#"{"releaseGroupId":99,"presentation":"expanded"}"#.to_owned(),
        ),
        (
            3,
            "group_preferred_release".to_owned(),
            r#"{"releaseGroupId":99,"releaseId":42}"#.to_owned(),
        ),
    ];

    let mut live = super::Library::default();
    super::apply_active_decision_rows(
        &mut live,
        decisions.clone(),
        &std::collections::HashSet::new(),
        None,
        false,
    )
    .unwrap();
    assert!(live.releases.is_empty());
    assert!(live.groups.is_empty());

    let mut rebuild = super::Library::default();
    super::apply_active_decision_rows(
        &mut rebuild,
        decisions,
        &std::collections::HashSet::new(),
        None,
        true,
    )
    .unwrap();
    assert_eq!(rebuild.releases.len(), 1);
    assert_eq!(rebuild.groups.len(), 1);
}
