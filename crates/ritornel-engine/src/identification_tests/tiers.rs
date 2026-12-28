//! Matches that fit less than exactly: what they give way to, what is stored of
//! them, and what an upgraded policy leaves of the decisions before it.

use super::*;

pub(super) const THIRD: [Song; 3] = [("Copper", 200), ("Static", 80), ("Northbound", 95)];

/// The policies as shipped before this one, the oldest first.
const BEFORE: &str = "6-539dd2bb2d3c9af63699866a28a262b1c55825e6";
const LAST: &str = "7-83fce0362eeaa80b60f69e3da07c54c1770d99bf";

/// A track of the source so much longer that it is no exact fit, and is one
/// that an ID allows.
fn drift(track: &mut Track) {
    track.length = track.length.map(|length| length + Duration::from_secs(5));
}

/// The disc, tagged with a release whose second track is a little longer.
fn tagged_near() -> (Evidence, Fake) {
    let (evidence, mut fake) = tagged(&FIRST);
    drift(&mut fake.releases[0].tracks[1]);
    fake.discs.clear();
    (evidence, fake)
}

/// The release with this medium as the disc that was asked about.
fn on_medium(release: &DiscRelease, disc: usize) -> DiscRelease {
    let mut on = release.clone();
    for (place, medium) in on.media.iter_mut().enumerate() {
        medium.is_disc = place == disc;
    }
    on
}

#[tokio::test]
async fn exact_match_by_disc_replaces_a_looser_one_by_tag() {
    let (evidence, mut fake) = tagged_near();
    let found_alone = attached(found(&evidence, &fake).await);
    assert_eq!((found_alone.0, &*found_alone.2), ("file_identifier", TAG));
    fake.discs = known(&[pressing("1", "h", 1987, &[&FIRST])]).discs;
    let by_disc = attached(found(&evidence, &fake).await);
    assert_eq!((by_disc.0, &*by_disc.2), ("disc_id", "1"));
}

#[tokio::test]
async fn match_as_loose_or_looser_replaces_none() {
    let mut near = pressing("1", "h", 1987, &[&FIRST]);
    drift(&mut near.media[0].tracks[0]);
    let part = pressing("2", "h", 1987, &[&FIRST, &SECOND]);
    for other in [near.clone(), part.clone()] {
        let (evidence, mut fake) = tagged_near();
        fake.discs = known(&[other]).discs;
        let found = attached(found(&evidence, &fake).await);
        assert_eq!((found.0, &*found.2), ("file_identifier", TAG));
        // It was looked at all the same.
        assert_eq!(asked(&fake).len(), 2);
    }
    // In the other order the part comes first, and gives way.
    let (evidence, mut fake) = tagged_near();
    fake.discs = known(&[part]).discs;
    let order = "order = [\"disc_id\", \"file_identifier\", \"toc\"]";
    let found = found_by(order, &evidence, &fake).await.unwrap();
    assert_eq!(attached(found).0, "file_identifier");
}

/// A tie counts among what fits as well as it does, and no further.
#[tokio::test]
async fn ties_go_by_how_well_they_fit() {
    let one = pressing("1", "h", 1987, &[&FIRST]);
    let two = [one.clone(), pressing("2", "i", 1987, &[&FIRST])];
    // Two albums that fit exactly are better than one that nearly does.
    let (evidence, mut fake) = tagged_near();
    fake.discs = known(&two).discs;
    let (step, releases) = tied(found(&evidence, &fake).await);
    assert_eq!((step, releases.len()), ("disc_id", 2));
    // Of two that nearly do, the one that fits exactly is none.
    let (mut evidence, mut fake) = tagged_near();
    let mut other = fake.releases[0].clone();
    other.edition.value = "other".to_owned();
    evidence.identifiers[0].push(Identifier {
        scheme: MUSICBRAINZ.to_owned(),
        value: "other".to_owned(),
    });
    fake.releases.push(other);
    assert_eq!(tied(found(&evidence, &fake).await).0, "file_identifier");
    fake.discs = known(&[one]).discs;
    let found = attached(found(&evidence, &fake).await);
    assert_eq!((found.0, &*found.2), ("disc_id", "1"));
}

/// Two discs of a set of three media, of which the last was not ripped.
#[tokio::test]
async fn missing_audio_disc_holds_the_set_for_review() {
    let mut rig = set();
    let evidence = only(&rig);
    let all = pressing("1", "g", 1987, &[&FIRST, &SECOND, &THIRD]);
    let mut fake = Fake::default();
    fake.discs.insert(disc_id(&FIRST), vec![on_medium(&all, 0)]);
    let second = disc_id(&SECOND);
    fake.discs.insert(second.clone(), vec![on_medium(&all, 1)]);
    let found = decided(&evidence, &fake).await;
    assert_eq!(asked(&fake), [disc_id(&FIRST), second.clone()]);
    assert_eq!(found.outcome, DecisionOutcome::Suggested);
    // With the media that the files are, and no others.
    let matched = found.matched.clone().unwrap();
    assert_eq!(matched.tracks.len(), 6);
    assert_eq!(matched.summary().track_count, 9);

    // So it still fits by itself once a tag has changed.
    store(&rig, found);
    assert_eq!(fate(&rig, ""), SETTLED);
    let mut stored = rig.library.identifiable().unwrap().unwrap().decisions;
    assert_eq!(stored.pop_first().unwrap().1.matched, Some(matched));
    for (disc, songs, seed) in [("1", FIRST, 10), ("2", SECOND, 20)] {
        let tags = [("TALB", "Tin Weather!"), ("TPOS", disc)];
        files(&mut rig, &format!("{FOLDER}/CD{disc}"), &songs, seed, &tags);
    }
    rig.scan();
    assert_eq!(fate(&rig, ""), DUE);

    // When the second ID names the last medium, its titles disagree.
    fake.discs.insert(second, vec![on_medium(&all, 2)]);
    let found = super::found(&evidence, &fake).await;
    rejected(found, "disc_id", Misfit::TrackCount);
}

/// Files numbered from 0, the first being before the disc's first track, with
/// the log of the disc.
fn with_pregap() -> Rig {
    let mut rig = ripped();
    let tags = [
        ("TIT2", "Tin Overture"),
        ("TPE1", "Moss Arcade"),
        ("TRCK", "0"),
        ("TALB", "Tin Weather"),
    ];
    let path = format!("{FOLDER}/00 Tin Overture.aiff");
    write(&mut rig, &path, &aiff(300, 40, &tags));
    rig.scan();
    rig
}

#[tokio::test]
async fn file_numbered_0_is_hidden_and_still_attaches() {
    let rig = with_pregap();
    let evidence = only(&rig);
    let hidden: Vec<_> = evidence.album.files.iter().map(|of| of.hidden).collect();
    assert_eq!(hidden, [true, false, false, false]);
    assert_eq!(evidence.discs, [disc(&FIRST, 1)]);
    let found = decided(&evidence, &one()).await;
    assert_eq!(found.outcome, DecisionOutcome::Attached);
    store(&rig, found);
    assert_eq!(fate(&rig, ""), SETTLED);
}

/// Its tag alone numbers it, whatever its name begins with.
#[tokio::test]
async fn file_tagged_0_is_hidden_by_any_name() {
    for name in ["HTOA", "1-00 Tin Overture"] {
        let mut rig = Rig::new();
        let on = [("TALB", "Tin Weather"), ("TPOS", "1")];
        files(&mut rig, FOLDER, &FIRST, 10, &on);
        write(
            &mut rig,
            &format!("{FOLDER}/rip.log"),
            log(&FIRST, 0).as_bytes(),
        );
        let mut tags = vec![("TIT2", "Tin Overture"), ("TPE1", "Moss Arcade")];
        tags.extend([("TRCK", "0"), ("TALB", "Tin Weather"), ("TPOS", "1")]);
        write(
            &mut rig,
            &format!("{FOLDER}/{name}.aiff"),
            &aiff(300, 40, &tags),
        );
        rig.scan();
        let evidence = only(&rig);
        let hidden: Vec<_> = evidence.album.files.iter().map(|of| of.hidden).collect();
        assert_eq!(hidden, [true, false, false, false], "{name}");
        assert_eq!(evidence.discs, [disc(&FIRST, 1)], "{name}");
        let found = found(&evidence, &one()).await;
        assert_eq!(attached(found).0, "disc_id", "{name}");
    }
}

/// Nothing is written of the others, so what was decided about them stands.
#[test]
fn hidden_is_written_of_hidden_files_alone() {
    let json = |rig: &Rig| serde_json::to_string(&only(rig).album).unwrap();
    assert!(!json(&ripped()).contains("hidden"));
    assert_eq!(json(&with_pregap()).matches("\"hidden\":true").count(), 1);
}

/// What an ID excuses, a release that was found by its lengths has to have.
#[tokio::test]
async fn contents_ask_about_one_difference() {
    let ripped = only(&ripped());
    let pregap = only(&with_pregap());
    let release = || pressing("1", "g", 1987, &[&FIRST]);
    let mut drifted = release();
    drift(&mut drifted.media[0].tracks[0]);
    let mut longer = release();
    drift(&mut longer.media[0].tracks[2]);
    let mut unknown = release();
    unknown.media[0].tracks[1].length = None;
    let mut live = release();
    live.version_notes.push("Live".to_owned());
    let set = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    for (evidence, release, misfit) in [
        (&ripped, drifted, Misfit::Lengths),
        (&ripped, longer, Misfit::Lengths),
        (&ripped, unknown, Misfit::UnknownLength),
        (&ripped, live, Misfit::Version),
        (&ripped, set, Misfit::TrackCount),
        (&pregap, release(), Misfit::TrackCount),
    ] {
        let by_id = found(evidence, &known(std::slice::from_ref(&release))).await;
        if release.media.len() > 1 {
            assert!(matches!(by_id.decision, Decision::Ask(_)));
        } else {
            assert_eq!(attached(by_id).0, "disc_id", "{misfit:?}");
        }
        let close = found(evidence, &close(&[release])).await;
        match misfit {
            Misfit::UnknownLength => asks(close, "toc", "unknown_length"),
            Misfit::Version => asks(close, "toc", "album_type"),
            Misfit::TrackCount if evidence == &ripped => asks(close, "toc", "part_of_set"),
            _ => rejected(close, "toc", misfit),
        }
    }
}

/// Another step might find a better match by the new names, if there is a disc
/// to find it by.
#[tokio::test]
async fn retag_leaves_a_loose_match_that_the_files_name_without_a_disc() {
    for (log_text, expected) in [("", SETTLED), (&*log(&FIRST, 0), DEMOTED)] {
        let mut rig = Rig::new();
        write(&mut rig, &format!("{FOLDER}/rip.log"), log_text.as_bytes());
        named_by(&mut rig, &[TAG; 3], "Tin Weather");
        let found = decided(&only(&rig), &tagged_near().1).await;
        assert_eq!(found.step.as_deref(), Some("file_identifier"));
        store(&rig, found);
        named_by(&mut rig, &[TAG; 3], "Tin Wether");
        assert_eq!(fate(&rig, ""), expected);
    }
}

/// The decision as the policy of this version stored it.
fn made_by(version: &str, decision: &mut StoredDecision, evidence: &Evidence) {
    decision.versions.policy = version.to_owned();
    decision.evidence = evidence.hashes_for(version).unwrap();
}

/// One decision of each kind, as the policy of this version made it.
async fn decided_under(version: &str) -> Vec<(DecisionOutcome, Rig, StoredDecision)> {
    let shipped = Policy::shipped().unwrap();
    let one = [pressing("1", "g", 1987, &[&FIRST])];
    let two = [one[0].clone(), pressing("2", "h", 1987, &[&FIRST])];
    let mut named = Rig::new();
    named_by(&mut named, &[TAG; 3], "Tin Weather");
    let mut all = Vec::new();
    for (outcome, rig, fake) in [
        (DecisionOutcome::Attached, named, tagged(&FIRST).1),
        (DecisionOutcome::Attached, ripped(), known(&one)),
        (DecisionOutcome::Suggested, ripped(), close(&one)),
        (DecisionOutcome::Tie, ripped(), known(&two)),
        (DecisionOutcome::Nothing, ripped(), Fake::default()),
    ] {
        let mut decision = decided_by(&shipped, &only(&rig), &fake).await;
        if outcome == DecisionOutcome::Suggested {
            assert_eq!(decision.outcome, DecisionOutcome::Attached);
            decision.outcome = outcome;
        }
        assert_eq!(decision.outcome, outcome);
        made_by(version, &mut decision, &only(&rig));
        store(&rig, decision.clone());
        all.push((outcome, rig, decision));
    }
    all
}

/// Also with lookups off, which `fate_by` checks as well.
#[tokio::test]
async fn upgraded_policy_looks_up_only_what_is_not_settled() {
    let shipped = Policy::shipped().unwrap();
    let mut all = decided_under(BEFORE).await;
    all.extend(decided_under(LAST).await);
    all.extend(decided_under("8-dbab30e9658f42c2d3643cfdd666cef6749bf4e5").await);
    for (outcome, rig, decision) in all {
        let expected = match outcome {
            DecisionOutcome::Attached | DecisionOutcome::Tie => SETTLED,
            DecisionOutcome::Suggested | DecisionOutcome::Nothing => DUE,
        };
        assert_eq!(fate_by(&rig, &shipped, READER), expected, "{outcome:?}");
        assert_eq!(settle(&rig, &shipped), Some(decision), "{outcome:?}");
        // Another reader has each made again, as ever.
        let reread = fate_by(&rig, &shipped, "invented 2");
        assert_eq!(reread, DUE, "{outcome:?}");
    }
    // Once is enough.
    let rig = ripped();
    let again = decided_by(&shipped, &only(&rig), &Fake::default()).await;
    store(&rig, again);
    assert_eq!(fate_by(&rig, &shipped, READER), SETTLED);
}

/// A tag that changes with the upgrade counts as it does without one.
#[tokio::test]
async fn upgraded_policy_excuses_no_other_change() {
    let shipped = Policy::shipped().unwrap();
    for (outcome, mut rig, decision) in decided_under(LAST).await {
        if decision.step.as_deref() == Some("file_identifier") {
            named_by(&mut rig, &[TAG; 3], "Tin Weather!");
        } else {
            retag(&mut rig, "Tin Weather!");
        }
        let expected = match (outcome, decision.step.as_deref()) {
            (_, Some("file_identifier")) => SETTLED,
            (DecisionOutcome::Attached, _) => DEMOTED,
            (DecisionOutcome::Suggested, _) => DUE,
            _ => WITHDRAWN,
        };
        assert_eq!(fate_by(&rig, &shipped, READER), expected, "{outcome:?}");
    }
}

/// Before the upgrade a match had what its release says of itself among the
/// album's notes, which the looser test excuses. So it stands as it is, and not
/// once the files say another version.
#[tokio::test]
async fn retag_does_not_leave_a_match_whose_note_may_be_the_releases_own() {
    let shipped = Policy::shipped().unwrap();
    let mut fake = tagged(&FIRST).1;
    fake.discs.clear();
    fake.releases[0].disambiguation = Some("acoustic re-recording".to_owned());
    for (policy, expected) in [(BEFORE, DEMOTED), ("", WITHDRAWN)] {
        let mut rig = Rig::new();
        named_by(&mut rig, &[TAG; 3], "Tin Weather (Acoustic)");
        let mut decision = decided_by(&shipped, &only(&rig), &fake).await;
        assert_eq!(decision.outcome, DecisionOutcome::Attached);
        if !policy.is_empty() {
            made_by(policy, &mut decision, &only(&rig));
            let matched = decision.matched.as_mut().unwrap();
            matched.version_notes.extend(matched.disambiguation.take());
        }
        store(&rig, decision.clone());
        assert_eq!(fate_by(&rig, &shipped, READER), SETTLED, "{policy:?}");
        assert_eq!(settle(&rig, &shipped), Some(decision), "{policy:?}");

        named_by(&mut rig, &[TAG; 3], "Tin Weather");
        assert_eq!(fate_by(&rig, &shipped, READER), expected, "{policy:?}");
        let left = settle(&rig, &shipped).map(|of| of.outcome);
        let suggested = (expected == DEMOTED).then_some(DecisionOutcome::Suggested);
        assert_eq!(left, suggested, "{policy:?}");
        // The lookup then finds that the release is another version.
        let found = by(&shipped, &only(&rig), &fake).await.unwrap();
        rejected(found, "file_identifier", Misfit::Version);
    }
}

/// A policy of the listener's own is another one after the upgrade.
#[tokio::test]
async fn upgrade_of_a_changed_policy_counts_as_any_other() {
    let own = "fit.names = 4\ntoc.min_files = 2";
    let own = Policy::effective(&own.parse().unwrap()).unwrap();
    for (outcome, rig, decision) in decided_under(LAST).await {
        let expected = match (outcome, decision.step.as_deref()) {
            (_, Some("file_identifier")) => SETTLED,
            (DecisionOutcome::Attached, _) => DEMOTED,
            (DecisionOutcome::Tie, _) => WITHDRAWN,
            _ => DUE,
        };
        assert_eq!(fate_by(&rig, &own, READER), expected, "{outcome:?}");
    }
}

/// Nothing can be looked up for it, and what it has stays.
#[tokio::test]
async fn upgraded_policy_leaves_a_release_whose_files_are_away() {
    let shipped = Policy::shipped().unwrap();
    for (outcome, mut rig, _) in decided_under(LAST).await {
        std::fs::remove_file(rig.root().join(FOLDER).join("03 Relay.aiff")).unwrap();
        rig.scan();
        assert_eq!(fate_by(&rig, &shipped, READER), SETTLED, "{outcome:?}");
    }
}

/// Its media were not stored then, and say which disc each track is on. It stays
/// attached until the lookup, also where there is none, and is then settled.
#[tokio::test]
async fn upgraded_policy_looks_up_a_match_of_several_discs() {
    let shipped = Policy::shipped().unwrap();
    let both = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    let mut fake = known(&[on_medium(&both, 0)]);
    fake.discs
        .insert(disc_id(&SECOND), vec![on_medium(&both, 1)]);
    for version in [BEFORE, LAST] {
        let rig = set();
        let now = decided_by(&shipped, &only(&rig), &fake).await;
        assert_eq!(now.outcome, DecisionOutcome::Attached);
        assert_eq!(now.matched.as_ref().unwrap().media, [3, 3]);
        let mut then = now.clone();
        then.matched.as_mut().unwrap().media.clear();
        made_by(version, &mut then, &only(&rig));
        store(&rig, then.clone());
        assert_eq!(fate_by(&rig, &shipped, READER), DUE, "{version}");
        assert_eq!(settle(&rig, &shipped), Some(then), "{version}");
        store(&rig, now);
        assert_eq!(fate_by(&rig, &shipped, READER), SETTLED, "{version}");
    }
}

/// One disc of a set is a part of it, and which it is was not stored either.
#[tokio::test]
async fn upgraded_policy_looks_up_a_part_of_a_set() {
    let shipped = Policy::shipped().unwrap();
    let whole = pressing("1", "g", 1987, &[&SECOND, &FIRST]);
    let rig = ripped();
    let fake = known(&[on_medium(&whole, 1)]);
    let mut decision = decided_by(&shipped, &only(&rig), &fake).await;
    // The place of its medium says which disc of the set it is.
    assert_eq!(decision.matched.as_ref().unwrap().media, [0, 3]);
    decision.matched.as_mut().unwrap().media.clear();
    made_by(LAST, &mut decision, &only(&rig));
    store(&rig, decision);
    assert_eq!(fate_by(&rig, &shipped, READER), DUE);
}

#[tokio::test]
async fn policy_eight_cannot_keep_an_audio_subset() {
    let policy = Policy::shipped().unwrap();
    let rig = ripped();
    let evidence = only(&rig);
    let mut set = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    for format in ["CD", "DVD-Audio", "DVD"] {
        set.media[1].format = Some(format.to_owned());
        let fake = known(std::slice::from_ref(&set));
        let mut decision = decided_by(&policy, &evidence, &fake).await;
        let video = format == "DVD";
        assert_eq!(decision.outcome == DecisionOutcome::Attached, video);
        store(&rig, decision.clone());
        assert_eq!(fate_by(&rig, &policy, READER), SETTLED);
        // Older rows lack the per-medium formats, even when the list
        // of all formats includes a DVD.
        let matched = decision.matched.as_mut().unwrap();
        matched.non_audio.clear();
        matched.formats = vec!["CD".to_owned(), "DVD".to_owned()];
        decision.outcome = DecisionOutcome::Attached;
        made_by(
            "8-dbab30e9658f42c2d3643cfdd666cef6749bf4e5",
            &mut decision,
            &evidence,
        );
        store(&rig, decision);
        assert_eq!(fate_by(&rig, &policy, READER), DEMOTED);
        assert_eq!(
            settle(&rig, &policy).unwrap().outcome,
            DecisionOutcome::Suggested
        );
        store(&rig, decided_by(&policy, &evidence, &fake).await);
        assert_eq!(fate_by(&rig, &policy, READER), SETTLED);
    }
}

#[tokio::test]
async fn disc_id_needs_two_ordinary_tracks() {
    for n in [1, 2] {
        let songs = &FIRST[..n];
        let mut evidence = only(&ripped());
        evidence.album.files.truncate(n);
        evidence.identifiers.truncate(n);
        evidence.discs = vec![disc(songs, 0)];
        let mut fake = Fake::default();
        fake.discs
            .insert(disc_id(songs), vec![pressing("1", "g", 1987, &[songs])]);
        let result = found(&evidence, &fake).await;
        if n == 1 {
            assert!(asked(&fake).is_empty());
            assert!(matches!(
                result.decision,
                Decision::Nothing(Misfit::TooFewFiles, None)
            ));
        } else {
            assert_eq!(attached(result).0, "disc_id");
        }
    }
}

#[tokio::test]
async fn logged_rip_prefers_cd_with_cue_barcode() {
    let mut rig = ripped();
    put_sheet(&mut rig, "disc.cue", "", "Tin Weather");
    let path = format!("{FOLDER}/disc.cue");
    let sheet = std::fs::read_to_string(rig.root().join(&path)).unwrap();
    write(
        &mut rig,
        &path,
        format!("CATALOG 0000000000000\nCATALOG 0000000000017\n{sheet}").as_bytes(),
    );
    rig.scan();
    let evidence = only(&rig);
    assert!(evidence.discs[0].barcodes.contains("0000000000017"));
    assert!(!evidence.discs[0].barcodes.contains("0000000000000"));
    let mut pressings = [
        ("1", "Digital Media", 1980),
        ("2", "CD", 1987),
        ("3", "CD", 1990),
    ]
    .map(|(id, format, year)| {
        let mut edition = pressing(id, "g", year, &[&FIRST]);
        edition.pressing.formats = vec![format.to_owned()];
        edition
    });
    assert_eq!(attached(found(&evidence, &known(&pressings)).await).2, "2");
    pressings[2].barcode = Some("000000000017".to_owned());
    assert_eq!(attached(found(&evidence, &known(&pressings)).await).2, "3");
}

#[tokio::test]
async fn waived_lengths_need_each_disc_in_place() {
    let evidence = only(&set());
    let mut set = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    set.media[0].tracks[0].length = Some(Duration::from_secs(120));
    let mut fake = known(&[on_medium(&set, 0)]);
    let policy = Policy::shipped().unwrap();
    for medium in [0, 1] {
        fake.discs
            .insert(disc_id(&SECOND), vec![on_medium(&set, medium)]);
        let result = by(&policy, &evidence, &fake).await.unwrap();
        assert_eq!(matches!(result.decision, Decision::Attach(_)), medium == 1);
    }
    let mut incomplete = evidence;
    incomplete.discs.pop();
    let result = by(&policy, &incomplete, &fake).await.unwrap();
    assert!(!matches!(result.decision, Decision::Attach(_)));
}

#[tokio::test]
async fn one_track_disc_can_confirm_a_larger_set() {
    let mut evidence = only(&set());
    evidence.album.files.truncate(4);
    evidence.identifiers.truncate(4);
    let last = &SECOND[..1];
    evidence.discs[1] = disc(last, 3);
    let both = pressing("1", "g", 1987, &[&FIRST, last]);
    let mut fake = known(&[on_medium(&both, 0)]);
    fake.discs.insert(disc_id(last), vec![on_medium(&both, 1)]);
    let result = found(&evidence, &fake).await;
    assert_eq!(attached(result).0, "disc_id");
    assert_eq!(asked(&fake), [disc_id(&FIRST), disc_id(last)]);
}
