//! Releases that an ID names and that do not fit: which of them is suggested,
//! what takes its place, and what becomes of it once the tags or the policy
//! are others. See docs/internals/identification.md.

use super::*;

type Change = fn(&mut ReleaseCredits);

/// What keeps a release from fitting, and a release that it is true of.
const MISFITS: [(Misfit, Change); 7] = [
    (Misfit::UnknownLength, |of| of.tracks[1].length = None),
    (Misfit::TrackCount, |of| of.tracks.truncate(2)),
    (Misfit::Lengths, |of| {
        of.tracks[1].length = Some(Duration::from_secs(60));
    }),
    (Misfit::Titles, |of| {
        of.tracks[1].title = "Quarry Road".to_owned();
    }),
    (Misfit::Artist, |of| {
        for of in [&mut of.artists, &mut of.album_artists] {
            of[0].name = "Fern Depot".to_owned();
        }
    }),
    (Misfit::Album, |of| of.title = "Copper Hours".to_owned()),
    (Misfit::Version, |of| {
        of.version_notes.push("Live".to_owned());
    }),
];

/// The first disc, as a release of its own that was changed so.
fn release(edition: &str, album: &str, change: Change) -> ReleaseCredits {
    let mut release = releases(&[edition]).releases.remove(0);
    release.album.as_mut().unwrap().value = album.to_owned();
    change(&mut release);
    release
}

/// The same, as the answer about the disc that is all of it.
fn on_disc(release: &ReleaseCredits) -> DiscRelease {
    DiscRelease {
        edition: release.edition.clone(),
        album: release.album.clone().unwrap(),
        title: release.title.clone(),
        album_title: None,
        version_notes: release.version_notes.clone(),
        artists: release.artists.clone(),
        album_artists: release.album_artists.clone(),
        pressing: release.pressing.clone(),
        media: vec![Medium {
            is_disc: true,
            tracks: release.tracks.clone(),
        }],
    }
}

/// These, known by the IDs in the files' tags, by the disc's ID, and by its
/// table of contents, each with the step that finds them and files that have
/// nothing else to go by.
fn by_each_step(all: &[ReleaseCredits]) -> [(&'static str, Evidence, Fake); 3] {
    let ids: Vec<_> = all
        .iter()
        .map(|of| (MUSICBRAINZ, &*of.edition.value))
        .collect();
    let on_disc: Vec<_> = all.iter().map(on_disc).collect();
    let tagged = Fake {
        releases: all.to_vec(),
        ..Fake::default()
    };
    let ripped = only(&ripped());
    [
        ("file_identifier", carrying(&ids), tagged),
        ("disc_id", ripped.clone(), known(&on_disc)),
        ("toc", ripped, close(&on_disc)),
    ]
}

/// The outcome, the step and the reason, and the edition that was found.
fn told(of: &StoredDecision) -> (DecisionOutcome, Option<&str>, Option<&str>, Option<&str>) {
    let edition = of.matched.as_ref().and_then(|of| of.edition.as_ref());
    let edition = edition.map(|of| of.value.as_str());
    (
        of.outcome,
        of.step.as_deref(),
        of.reason.as_deref(),
        edition,
    )
}

/// By an ID it is suggested. Many albums have a disc of about the same
/// lengths, so one that was found by those is not.
#[tokio::test]
async fn nearest_release_is_suggested_with_its_reason() {
    let rig = ripped();
    for (misfit, change) in MISFITS {
        for (step, evidence, fake) in by_each_step(&[release("1", "g", change)]) {
            let decision = decided(&evidence, &fake).await;
            let expected = if step == "toc" {
                (DecisionOutcome::Nothing, None)
            } else {
                (DecisionOutcome::Suggested, Some("1"))
            };
            let (outcome, edition) = expected;
            let expected = (outcome, Some(step), Some(misfit.name()), edition);
            assert_eq!(told(&decision), expected);
            store(&rig, decision.clone());
            let read = rig.library.identifiable().unwrap().unwrap();
            assert_eq!(read.decisions.into_values().next(), Some(decision));
        }
    }
}

/// It fits, and both discs that the files are name its first medium.
#[tokio::test]
async fn release_without_every_disc_is_suggested() {
    let evidence = only(&set());
    let both = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    let mut fake = known(std::slice::from_ref(&both));
    fake.discs.insert(disc_id(&SECOND), vec![both]);
    let decision = decided(&evidence, &fake).await;
    let suggested = DecisionOutcome::Suggested;
    let expected = (suggested, Some("disc_id"), Some("discs"), Some("1"));
    assert_eq!(told(&decision), expected);
}

#[tokio::test]
async fn two_albums_as_near_are_nothing() {
    for (misfit, change) in MISFITS {
        let two = [release("1", "g", change), release("2", "h", change)];
        for (step, evidence, fake) in by_each_step(&two) {
            let found = found(&evidence, &fake).await;
            assert_eq!(found, nothing(Some(step), misfit));
        }
    }
}

/// Neither the one that was refused nor another of its album is suggested.
#[tokio::test]
async fn refused_release_is_not_suggested() {
    let other_title: Change = |of| of.title = "Copper Hours".to_owned();
    let refused = |scheme: &str, value: &str| Identifier {
        scheme: scheme.to_owned(),
        value: value.to_owned(),
    };
    for no in [
        refused(MUSICBRAINZ, "1"),
        refused("musicbrainz:release-group", "g"),
    ] {
        for (step, mut evidence, fake) in by_each_step(&[release("1", "g", other_title)]) {
            evidence.refused.insert(no.clone());
            let decision = decided(&evidence, &fake).await;
            let (outcome, _, reason, edition) = told(&decision);
            assert_eq!((outcome, edition), (DecisionOutcome::Nothing, None));
            assert_eq!(reason, Some("refused"), "{step}");
        }
    }
}

/// The release in the tags does not fit by its titles, and the disc's ID is
/// asked about all the same.
#[tokio::test]
async fn later_step_takes_the_place_of_a_misfit() {
    let titles = MISFITS[3].1;
    let fits: Change = |_| {};
    let other_album: Change = |of| of.title = "Copper Hours".to_owned();
    let shorter: Change = |of| of.tracks.truncate(2);
    let mut evidence = carrying(&[(MUSICBRAINZ, "1")]);
    evidence.discs = only(&ripped()).discs;
    let suggested = DecisionOutcome::Suggested;
    let asks = "disc_id.outcome = \"ask\"";
    let (by_tag, by_disc) = ("file_identifier", "disc_id");
    for (policy, on, expected) in [
        (
            "",
            &[("2", "h", fits)][..],
            (DecisionOutcome::Attached, by_disc, None, Some("2")),
        ),
        (
            asks,
            &[("2", "h", fits)],
            (suggested, by_disc, None, Some("2")),
        ),
        (
            "",
            &[("2", "h", fits), ("3", "i", fits)],
            (DecisionOutcome::Tie, by_disc, None, None),
        ),
        // One that comes nearer does, and one that does not leaves it.
        (
            "",
            &[("2", "h", other_album)],
            (suggested, by_disc, Some("album"), Some("2")),
        ),
        (
            "",
            &[("2", "h", shorter)],
            (suggested, by_tag, Some("titles"), Some("1")),
        ),
        // So do two that came nearer and that nothing tells apart.
        (
            "",
            &[("2", "h", other_album), ("3", "i", other_album)],
            (suggested, by_tag, Some("titles"), Some("1")),
        ),
        ("", &[], (suggested, by_tag, Some("titles"), Some("1"))),
    ] {
        let on: Vec<_> = on
            .iter()
            .map(|(edition, album, change)| on_disc(&release(edition, album, *change)))
            .collect();
        let fake = Fake {
            releases: vec![release("1", "g", titles)],
            ..known(&on)
        };
        let decision = decided_by(&attaching(policy), &evidence, &fake).await;
        let (outcome, step, reason, edition) = expected;
        assert_eq!(told(&decision), (outcome, Some(step), reason, edition));
        // A release was found, so the table of contents is not asked about.
        assert_eq!(asked(&fake), ["1".to_owned(), disc_id(&FIRST)]);
    }
}

/// One that fits is asked about in place of one that does not, also when
/// another may fit as well, and no misfit takes its place in turn.
#[tokio::test]
async fn incomplete_match_goes_before_a_misfit() {
    let other_album: Change = |of| of.title = "Copper Hours".to_owned();
    let fits = on_disc(&release("2", "h", |_| {}));
    let mut evidence = carrying(&[(MUSICBRAINZ, "1")]);
    evidence.discs = only(&ripped()).discs;
    let cut_off = Fake {
        cut_off: vec![disc_id(&FIRST)],
        releases: vec![release("1", "g", other_album)],
        ..close(std::slice::from_ref(&fits))
    };
    let after_all = "toc.only_without_candidate = false";
    let first = "order = [\"toc\", \"file_identifier\", \"disc_id\"]";
    for order in ["", first] {
        let policy = attaching(&format!("{after_all}\n{order}"));
        let decision = decided_by(&policy, &evidence, &cut_off).await;
        let (suggested, reason) = (DecisionOutcome::Suggested, "incomplete_answer");
        let expected = (suggested, Some("toc"), Some(reason), Some("2"));
        assert_eq!(told(&decision), expected);
    }
}

/// The reason is of the tags and the policy that it was found with. It may be
/// another now, or none, and only a search can tell.
#[tokio::test]
async fn misfit_goes_with_a_retag_or_another_policy() {
    let other_title: Change = |of| of.title = "Copper Hours".to_owned();
    let mut rig = Rig::new();
    let path = format!("{FOLDER}/rip.log");
    write(&mut rig, &path, log(&FIRST, 0).as_bytes());
    for (id, step) in [(TAG, "file_identifier"), (UNUSABLE, "disc_id")] {
        named_by(&mut rig, &[id; 3], "Tin Weather");
        let one = release(TAG, "g", other_title);
        let mut fake = known(&[on_disc(&one)]);
        if step == "file_identifier" {
            fake.discs.clear();
            fake.releases.push(one);
        }
        let decision = decided(&only(&rig), &fake).await;
        let suggested = DecisionOutcome::Suggested;
        let expected = (suggested, Some(step), Some("album"), Some(TAG));
        assert_eq!(told(&decision), expected);
        store(&rig, decision);
        assert_eq!(fate(&rig, ""), SETTLED);
        // Another reader says nothing against it.
        assert_eq!(fate_by(&rig, &attaching(""), "invented 2"), DUE);
        for policy in [
            "fit.names = 4",
            "fit.album = 0.1",
            &format!("{step}.on = false"),
        ] {
            assert_eq!(fate(&rig, policy), WITHDRAWN, "{policy}");
        }
        // The first still does not fit, and the second does.
        for album in ["Ten Feathers", "Copper Hours"] {
            named_by(&mut rig, &[id; 3], album);
            assert_eq!(fate(&rig, ""), WITHDRAWN, "{album}");
        }
        assert_eq!(settle(&rig, &attaching("")), None);
    }
}

/// One of a release whose files are away stays, but under another policy.
#[tokio::test]
async fn misfit_of_absent_files_goes_with_the_policy() {
    let mut rig = ripped();
    let shorter = on_disc(&release("1", "g", |of| of.tracks.truncate(2)));
    store(&rig, decided(&only(&rig), &known(&[shorter])).await);
    std::fs::remove_file(rig.root().join(FOLDER).join("03 Relay.aiff")).unwrap();
    rig.scan();
    assert_eq!(fate(&rig, ""), SETTLED);
    assert_eq!(fate(&rig, "fit.names = 4"), (false, true, false));
}

/// A decision from before the nearest release was kept. One that found nothing
/// is searched for once more, where that can be asked, and every other stands
/// as it is.
#[tokio::test]
async fn only_nothing_from_before_is_looked_up_again() {
    let now = format!("{READER}{NEAREST_KEPT}");
    let fits: Change = |_| {};
    let shorter: Change = |of| of.tracks.truncate(2);
    let one = [release("1", "g", fits)];
    let two = [release("1", "g", fits), release("2", "h", fits)];
    let none = [release("1", "g", shorter), release("2", "h", shorter)];
    let mut rig = ripped();
    for id in ["", TAG] {
        if !id.is_empty() {
            named_by(&mut rig, &[id; 3], "Tin Weather");
        }
        let evidence = only(&rig);
        for (all, outcome, fate) in [
            (&one[..], DecisionOutcome::Attached, SETTLED),
            (&two, DecisionOutcome::Tie, SETTLED),
            (&none, DecisionOutcome::Nothing, DUE),
        ] {
            let on_disc: Vec<_> = all.iter().map(on_disc).collect();
            let mut decision = decided(&evidence, &known(&on_disc)).await;
            assert_eq!(decision.outcome, outcome);
            if !id.is_empty() {
                decision.step = Some("file_identifier".to_owned());
            }
            store(&rig, decision.clone());
            assert_eq!(fate_by(&rig, &attaching(""), &now), fate, "{outcome:?}");
            let read = rig.library.identifiable().unwrap().unwrap();
            let offline = check(read, &attaching(""), None).unwrap();
            assert_eq!(offline, Checked::default());
            // What the search finds then is not searched for again.
            decision.versions.reader.clone_from(&now);
            store(&rig, decision);
            assert_eq!(fate_by(&rig, &attaching(""), &now), SETTLED);
        }
    }
}
