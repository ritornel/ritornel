use super::*;
use crate::accuraterip::Summing;
use crate::sim::{Damage, SimDrive};

const OFFSET: i32 = 6;
/// Longer than a track must be to hold AccurateRip's probe, and not a whole
/// number of the parity's rows.
const STARTS: [u32; 3] = [0, 600, 1200];
const LEAD_OUT: u32 = 1803;

fn toc() -> DiscToc {
    let entry = |(number, start): (u8, &u32)| Entry {
        number,
        start: *start,
        data: false,
        pre_emphasis: false,
    };
    DiscToc::checked((1..).zip(&STARTS).map(entry).collect(), LEAD_OUT).unwrap()
}

fn noise(seed: u32, samples: usize) -> Vec<u32> {
    let mut x = seed;
    (0..samples)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        })
        .collect()
}

fn disc() -> Vec<u32> {
    noise(0xCAFE_F00D, LEAD_OUT as usize * SECTOR_SAMPLES)
}

const C2: Extras = Extras {
    c2: true,
    subcode: true,
};
const BLIND: Extras = Extras {
    c2: false,
    subcode: false,
};

fn options() -> Options {
    Options {
        offset: OFFSET,
        cache: 100,
        ..Options::default()
    }
}

fn track(disc: &[u32], number: usize) -> &[u32] {
    let end = STARTS.get(number + 1).unwrap_or(&LEAD_OUT);
    &disc[STARTS[number] as usize * SECTOR_SAMPLES..*end as usize * SECTOR_SAMPLES]
}

/// What AccurateRip holds of these discs, one pressing each.
fn pressings(discs: &[&[u32]]) -> Vec<Pressing> {
    let sums = |samples: &[u32], first, last| {
        let mut summing = Summing::new(samples.len(), Place { first, last });
        summing.feed(samples);
        summing.sums()
    };
    discs
        .iter()
        .map(|disc| Pressing {
            tracks: (0..3)
                .map(|n| {
                    let track = track(disc, n);
                    accuraterip::Entry {
                        confidence: 20,
                        sum: sums(track, n == 0, n == 2).v2,
                        probe: sums(
                            &track[450 * SECTOR_SAMPLES..][..SECTOR_SAMPLES],
                            false,
                            false,
                        )
                        .v1,
                    }
                })
                .collect(),
        })
        .collect()
}

fn accurate(disc: &[u32]) -> Known {
    Known {
        pressings: pressings(&[disc]),
        entries: Vec::new(),
    }
}

/// What CTDB holds of a disc, and its parity.
fn ctdb(disc: &[u32]) -> (Known, Vec<u8>) {
    let covered = ctdb::covered(disc.len());
    let trimmed = |n: usize| {
        let start = STARTS[n] as usize * SECTOR_SAMPLES;
        let end = start + track(disc, n).len();
        crc32fast::hash(&bytes(
            &disc[start.max(covered.start)..end.min(covered.end)],
        ))
    };
    let words: Vec<u16> = disc[covered.clone()]
        .iter()
        .flat_map(|s| [*s as u16, (*s >> 16) as u16])
        .collect();
    let field = Field::default();
    let mut checking = Checking::new(&field, 16);
    checking.feed(&words);
    let parity = checking.checks().to_file();
    let entry = ctdb::Entry {
        id: "7".to_owned(),
        confidence: 30,
        disc: crc32fast::hash(&bytes(&disc[ctdb::covered(disc.len())])),
        tracks: (0..3).map(trimmed).collect(),
        checks: 16,
        parity: Some("http://parity.example/7".to_owned()),
    };
    let known = Known {
        pressings: Vec::new(),
        entries: vec![entry],
    };
    (known, parity)
}

struct Quiet;
impl Watch for Quiet {
    fn on(&mut self, _event: Event<'_>) -> bool {
        true
    }
}

fn run(drive: &mut SimDrive, known: &Known) -> Result<Rip, Error> {
    rip(drive, &toc(), options(), known, &mut |_| None, &mut Quiet)
}

/// The disc as it was ripped, whole.
fn ripped(rip: &mut Rip) -> Vec<u32> {
    rip.spool
        .samples(0, LEAD_OUT as usize * SECTOR_SAMPLES)
        .unwrap()
}

/// All but the last few samples, which this drive cannot reach.
fn assert_exact(rip: &mut Rip, disc: &[u32]) {
    let end = disc.len() - OFFSET as usize;
    assert!(ripped(rip)[..end] == disc[..end], "the rip differs");
}

struct ObservedDrive {
    sim: SimDrive,
    reads: Vec<(Range<i32>, Extras)>,
    refuse_c2: bool,
}

impl ObservedDrive {
    fn new(offset: i32) -> Self {
        let mut sim = SimDrive::new(toc(), disc(), offset, BLIND);
        sim.before_start = 2;
        sim.past_end = 2;
        Self {
            sim,
            reads: Vec::new(),
            refuse_c2: false,
        }
    }

    fn extract(&mut self, options: Options) -> Rip {
        rip(
            self,
            &toc(),
            options,
            &Known::default(),
            &mut |_| None,
            &mut Quiet,
        )
        .unwrap()
    }
}

impl Drive for ObservedDrive {
    fn model(&self) -> &crate::drive::Model {
        self.sim.model()
    }

    fn toc(&mut self) -> Result<DiscToc, Fault> {
        self.sim.toc()
    }

    fn extras(&self) -> Extras {
        BLIND
    }

    fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
        self.read_signed(sector as i32, count, extras)
    }

    fn read_signed(&mut self, sector: i32, count: u32, extras: Extras) -> Result<Block, Fault> {
        self.reads.push((sector..sector + count as i32, extras));
        if extras.c2 && self.refuse_c2 {
            return Err(Fault::Unsupported);
        }
        self.sim.read_signed(sector, count, extras)
    }

    fn reopen(&mut self) -> Result<(), Fault> {
        self.sim.reopen()
    }

    fn set_speed(&mut self, _: Option<u16>) {}
}

#[test]
fn disabled_lead_in_pads_without_negative_reads() {
    let mut drive = ObservedDrive::new(-OFFSET);
    let mut rip = drive.extract(Options {
        offset: -OFFSET,
        overread_lead_in: false,
        strict_edges: true,
        ..options()
    });
    assert!(drive.reads.iter().all(|(r, _)| r.start >= 0));
    assert!(!rip.overread_lead_in);
    assert!(rip.tracks[0].edge_uncertain);
    assert_eq!(rip.beyond_reach, OFFSET as u32);
    assert_eq!(rip.kept.evidence[0].state, EvidenceState::EdgeUnreachable);
    assert_eq!(
        rip.spool.samples(0, OFFSET as usize).unwrap(),
        [0; OFFSET as usize]
    );
}

#[test]
fn disabled_lead_out_pads_without_reads_beyond_audio() {
    let mut drive = ObservedDrive::new(OFFSET);
    let mut rip = drive.extract(Options {
        overread_lead_out: false,
        strict_edges: true,
        ..options()
    });
    assert!(drive.reads.iter().all(|(r, _)| r.end <= LEAD_OUT as i32));
    assert!(!rip.overread_lead_out);
    assert!(rip.tracks[2].edge_uncertain);
    assert_eq!(rip.beyond_reach, OFFSET as u32);
    assert_eq!(
        rip.kept.evidence.last().unwrap().state,
        EvidenceState::EdgeUnreachable
    );
    let at = i64::from(LEAD_OUT) * SECTOR_SAMPLES as i64 - i64::from(OFFSET);
    assert_eq!(
        rip.spool.samples(at, OFFSET as usize).unwrap(),
        [0; OFFSET as usize]
    );
}

#[test]
fn forced_c2_attempts_unadvertised_reads_until_refused() {
    for (force, refuse) in [(false, false), (true, false), (true, true)] {
        let mut drive = ObservedDrive::new(0);
        drive.refuse_c2 = refuse;
        let mut rip = drive.extract(Options {
            mode: RipMode::Burst,
            offset: 0,
            c2_force: force,
            ..options()
        });
        assert_eq!(drive.reads[0].1.c2, force);
        assert_eq!(rip.extras.c2, force && !refuse);
        if refuse {
            assert_eq!(drive.reads[0].0, drive.reads[1].0);
            assert!(drive.reads[1..].iter().all(|(_, extras)| !extras.c2));
            assert_eq!(rip.c2_status, C2Status::NotOffered);
        }
        assert_eq!(ripped(&mut rip), drive.sim.audio);
    }
}

#[test]
fn selected_retry_preserves_other_uncertain_tracks() {
    let mut drive = ObservedDrive::new(OFFSET);
    drive.sim.damage = vec![Damage::Dead(900..902), Damage::Dead(1400..1402)];
    let mut held = drive.extract(Options {
        cache: 0,
        rereads: 1,
        ..options()
    });
    assert!(!held.tracks[1].sure() && !held.tracks[2].sure());
    let before = ripped(&mut held);
    let evidence = held.kept.evidence.clone();
    let third = serde_json::to_value(&held.tracks[2]).unwrap();
    drive.reads.clear();
    drive.sim.damage.clear();
    let mut result = again_tracks(
        &mut drive,
        held,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
        Some(&[2]),
    )
    .unwrap();
    assert!(drive.reads.iter().any(|(r, _)| r.contains(&900)));
    assert!(
        drive
            .reads
            .iter()
            .all(|(r, _)| r.start >= 600 && r.end <= 1200)
    );
    assert!(result.tracks[1].sure());
    assert!(!result.tracks[2].sure());
    assert_eq!(serde_json::to_value(&result.tracks[2]).unwrap(), third);
    let after = ripped(&mut result);
    assert_eq!(track(&after, 0), track(&before, 0));
    assert_eq!(track(&after, 1), track(&drive.sim.audio, 1));
    assert_eq!(track(&after, 2), track(&before, 2));
    assert_eq!(result.kept.evidence[..=600], evidence[..=600]);
    assert_eq!(result.kept.evidence[1200..], evidence[1200..]);
    assert!(result.kept.doubtful_sectors.contains(&1400));
}

#[test]
fn selected_retry_test_and_copy_with_nonzero_offset_verifies_track() {
    let mut drive = ObservedDrive::new(OFFSET);
    drive.sim.damage = vec![Damage::Dead(900..902), Damage::Dead(1400..1402)];
    let mut held = drive.extract(Options {
        mode: RipMode::TestAndCopy,
        cache: 0,
        rereads: 1,
        ..options()
    });
    assert!(!held.tracks[1].sure() && !held.tracks[2].sure());
    let before = ripped(&mut held);
    let evidence = held.kept.evidence.clone();
    let third = serde_json::to_value(&held.tracks[2]).unwrap();

    drive.reads.clear();
    drive.sim.damage.clear();
    let mut result = again_tracks(
        &mut drive,
        held,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
        Some(&[2]),
    )
    .unwrap();
    assert!(
        result.tracks[1].test_copy_verified
            && !result.tracks[1].test_copy_inconclusive
            && result.tracks[1].sure(),
        "scoped Test & Copy retry with nonzero offset must verify track 2: {:?}",
        result.tracks[1]
    );
    assert!(!result.tracks[2].sure());
    assert_eq!(serde_json::to_value(&result.tracks[2]).unwrap(), third);
    let after = ripped(&mut result);
    assert_eq!(track(&after, 0), track(&before, 0));
    assert_eq!(track(&after, 1), track(&drive.sim.audio, 1));
    assert_eq!(track(&after, 2), track(&before, 2));
    assert_eq!(result.kept.evidence[..=600], evidence[..=600]);
    assert_eq!(result.kept.evidence[1200..], evidence[1200..]);
}

#[test]
fn selected_retry_short_track_defeats_nonzero_cache() {
    // Track 2 is 600 sectors long, smaller than cache = 650, so restricting
    // filler reads to track 2 cannot defeat the cache, while disc-wide filler
    // reads across tracks 1 and 3 (~1,145 apart sectors) flush it cleanly
    // without modifying any other track's bytes or evidence.
    let mut drive = ObservedDrive::new(OFFSET);
    drive.sim.damage = vec![Damage::Dead(900..902)];
    let mut held = drive.extract(Options {
        cache: 650,
        rereads: 1,
        ..options()
    });
    assert!(!held.tracks[1].sure());
    let before = ripped(&mut held);
    let evidence = held.kept.evidence.clone();

    drive.sim.damage.clear();
    let mut result = again_tracks(
        &mut drive,
        held,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
        Some(&[2]),
    )
    .unwrap();
    assert!(
        result.tracks[1].sure() && result.cache_defeated,
        "short-track scoped retry must flush cache using disc-wide filler reads"
    );
    let after = ripped(&mut result);
    assert_eq!(track(&after, 0), track(&before, 0));
    assert_eq!(track(&after, 1), track(&drive.sim.audio, 1));
    assert_eq!(track(&after, 2), track(&before, 2));
    assert_eq!(result.kept.evidence[..=600], evidence[..=600]);
    assert_eq!(result.kept.evidence[1200..], evidence[1200..]);
}

#[test]
fn clean_disc_others_have_ripped_is_read_once() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    let mut rip = run(&mut drive, &accurate(&disc)).unwrap();
    assert_exact(&mut rip, &disc);
    for track in &rip.tracks {
        let found = track.proof.accurate_rip.unwrap();
        assert_eq!((found.confidence, found.version, found.shift), (20, 2, 0));
    }
    // Only the ends, which nothing covers, are read again, and the cache is
    // turned over once.
    assert!(drive.sectors < LEAD_OUT + 150, "{}", drive.sectors);
    assert_eq!(rip.beyond_reach, OFFSET as u32);
    assert_eq!(rip.tracks[1].gap, Some(525));
    assert_eq!(rip.tracks[0].gap, None);
}

#[test]
fn drive_that_reads_past_the_end_gives_the_last_samples_too() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.past_end = 1;
    let mut rip = run(&mut drive, &accurate(&disc)).unwrap();
    assert!(ripped(&mut rip) == disc);
    assert_eq!(rip.beyond_reach, 0);
    assert!(rip.tracks.iter().all(|track| track.doubtful == 0));
    assert_eq!(rip.states.last(), Some(&State::Settled));
}

#[test]
fn unknown_disc_is_read_twice() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    let mut rip = run(&mut drive, &Known::default()).unwrap();
    assert_exact(&mut rip, &disc);
    assert!(drive.sectors >= 2 * LEAD_OUT);
    assert!(rip.states.iter().all(|state| *state == State::Settled));
    assert!(rip.tracks.iter().all(|t| t.sure() && !t.proof.found()));
}

#[test]
fn negative_offset_is_taken_out() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), -700, C2);
    let options = Options {
        offset: -700,
        ..options()
    };
    let known = accurate(&disc);
    let mut rip = rip(
        &mut drive,
        &toc(),
        options,
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(ripped(&mut rip)[700..] == disc[700..]);
    assert_eq!(rip.beyond_reach, 700);
    assert!(rip.tracks.iter().all(|t| t.proof.found()));
}

#[test]
fn other_pressing_is_recognised_by_its_shift() {
    let disc = disc();
    // The same album, its audio 667 samples later.
    let mut other = noise(99, 667);
    other.extend(&disc[..disc.len() - 667]);
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    let mut rip = run(&mut drive, &accurate(&other)).unwrap();
    assert_exact(&mut rip, &disc);
    let shifts: Vec<i32> = rip
        .tracks
        .iter()
        .map(|t| t.proof.accurate_rip.unwrap().shift)
        .collect();
    assert_eq!(shifts, [-667; 3]);
}

#[test]
fn flagged_errors_are_voted_out() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Flaky {
        sectors: 700..712,
        share: 0.02,
        flagged: true,
    }];
    drive.cache = 60;
    let mut rip = run(&mut drive, &Known::default()).unwrap();
    assert_exact(&mut rip, &disc);
    assert_eq!(rip.tracks[1].reread, 12);
    assert!(rip.tracks[1].voted > 0);
    assert_eq!(rip.tracks[1].doubtful, 0);
}

#[test]
fn errors_on_a_drive_that_flags_nothing_are_voted_out() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, BLIND);
    drive.damage = vec![Damage::Flaky {
        sectors: 700..704,
        share: 0.001,
        flagged: false,
    }];
    drive.cache = 60;
    let mut rip = run(&mut drive, &Known::default()).unwrap();
    assert_exact(&mut rip, &disc);
    assert_eq!(rip.tracks[1].doubtful, 0);
}

#[test]
fn drive_that_goes_away_is_waited_for() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.leaves_at = Some((20, 5));
    let mut rip = run(&mut drive, &accurate(&disc)).unwrap();
    assert_exact(&mut rip, &disc);
    assert_eq!(rip.times_away, 1);
}

#[test]
fn damage_that_drives_the_drive_away_each_time_does_not_hold_the_rip_forever() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Deadly(900..902)];
    let options = Options {
        rereads: 2,
        ..options()
    };
    let known = accurate(&disc);
    let rip = rip(
        &mut drive,
        &toc(),
        options,
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(rip.tracks[1].doubtful, 2);
    assert!(rip.tracks[0].proof.found() && rip.tracks[2].proof.found());
}

#[test]
fn sectors_that_cannot_be_read_are_reported() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Dead(900..903)];
    let rip = run(&mut drive, &accurate(&disc)).unwrap();
    assert_eq!(rip.tracks[1].doubtful, 3);
    assert!(!rip.tracks[1].sure());
    assert!(rip.tracks[0].proof.found() && rip.tracks[2].proof.found());
    assert_eq!(rip.states[900..903], [State::Doubtful; 3]);
}

#[test]
fn cleaned_disc_needs_only_its_bad_track_read_again() {
    let disc = disc();
    let known = accurate(&disc);
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Dead(900..903)];
    let rip = run(&mut drive, &known).unwrap();
    assert!(!rip.tracks[1].sure());

    drive.damage.clear();
    let before = drive.sectors;
    let mut rip = again(&mut drive, rip, &known, &mut |_| None, &mut Quiet).unwrap();
    assert_exact(&mut rip, &disc);
    assert!(rip.tracks.iter().all(|track| track.proof.found()));
    assert_eq!(rip.tracks[1].reread, 0);
    assert!(drive.sectors - before < 700, "{}", drive.sectors - before);
}

#[test]
fn lost_stretch_comes_back_from_parity() {
    let disc = disc();
    let (known, parity) = ctdb(&disc);
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    // Too long for the parity unless it is told where to look.
    drive.damage = vec![Damage::Dead(650..760)];
    let mut fetched = 0;
    let mut fetch = |_: &ctdb::Entry| {
        fetched += 1;
        Some(parity.clone())
    };
    let mut rip = rip(
        &mut drive,
        &toc(),
        options(),
        &known,
        &mut fetch,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(fetched, 1);
    assert_exact(&mut rip, &disc);
    assert_eq!(rip.repaired_from.as_deref(), Some("7"));
    assert_eq!(rip.states[650..760], [State::Repaired; 110]);
    assert!(rip.tracks[1].repaired > 100 * SECTOR_SAMPLES as u32);
    assert!(rip.tracks.iter().all(|t| t.proof.ctdb == 30));
}

#[test]
fn error_the_drive_repeats_and_never_flags_is_found_by_parity() {
    let disc = disc();
    let (known, parity) = ctdb(&disc);
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Lies(1300..1310)];
    let mut fetch = |_: &ctdb::Entry| Some(parity.clone());
    let mut rip = rip(
        &mut drive,
        &toc(),
        options(),
        &known,
        &mut fetch,
        &mut Quiet,
    )
    .unwrap();
    assert_exact(&mut rip, &disc);
    assert!(rip.tracks[2].proof.found());
}

#[test]
fn error_the_drive_repeats_and_never_flags_is_suspected_without_parity() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Lies(700..710)];
    let rip = run(&mut drive, &accurate(&disc)).unwrap();
    let sure: Vec<bool> = rip.tracks.iter().map(Track::sure).collect();
    assert_eq!(sure, [true, false, true]);
    assert_eq!(rip.tracks[1].doubtful, 0);
}

#[test]
fn different_recording_is_never_repaired_into_the_known_one() {
    let disc = disc();
    let (known, _) = ctdb(&noise(5, disc.len()));
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    let mut fetch = |_: &ctdb::Entry| panic!("parity was asked for");
    let mut rip = rip(
        &mut drive,
        &toc(),
        options(),
        &known,
        &mut fetch,
        &mut Quiet,
    )
    .unwrap();
    assert_exact(&mut rip, &disc);
    assert_eq!(rip.repaired_from, None);
}

#[test]
fn another_disc_put_in_is_not_read_in_its_place() {
    /// Holds another disc for some looks after it was away.
    struct Swap(SimDrive, DiscToc, u32);
    impl Drive for Swap {
        fn model(&self) -> &crate::drive::Model {
            self.0.model()
        }
        fn extras(&self) -> Extras {
            self.0.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            if self.0.reads > 20 && self.2 > 0 {
                self.2 -= 1;
                return Ok(self.1.clone());
            }
            self.0.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            assert!(self.0.reads <= 20 || self.2 == 0, "another disc was read");
            self.0.read(sector, count, extras)
        }
        fn set_speed(&mut self, _: Option<u16>) {}
        fn reopen(&mut self) -> Result<(), Fault> {
            self.0.reopen()
        }
        fn wait(&mut self) {}
    }
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.leaves_at = Some((20, 1));
    let other = DiscToc::checked(toc().entries, LEAD_OUT + 1).unwrap();
    let mut rip = rip(
        &mut Swap(drive, other, 3),
        &toc(),
        options(),
        &accurate(&disc),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert_exact(&mut rip, &disc);
}

#[test]
fn rip_can_be_stopped_while_its_drive_is_away() {
    struct Patience(u32);
    impl Watch for Patience {
        fn on(&mut self, event: Event<'_>) -> bool {
            if matches!(event, Event::Away(true)) {
                self.0 -= 1;
            }
            self.0 > 0
        }
    }
    let mut drive = SimDrive::new(toc(), disc(), OFFSET, C2);
    drive.leaves_at = Some((20, u32::MAX));
    let done = rip(
        &mut drive,
        &toc(),
        options(),
        &Known::default(),
        &mut |_| None,
        &mut Patience(1000),
    );
    assert!(matches!(done, Err(Error::Stopped)));
}

#[test]
fn copy_of_a_rip_outlives_reading_on_from_it() {
    let disc = disc();
    let known = accurate(&disc);
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Dead(900..903)];
    let mut first = run(&mut drive, &known).unwrap();
    let copy = first.copy().unwrap();
    let mut other_disc = disc.clone();
    let t2_start = STARTS[1] as usize * SECTOR_SAMPLES;
    let t2_end = STARTS[2] as usize * SECTOR_SAMPLES;
    other_disc[t2_start..t2_end].copy_from_slice(&noise(3, t2_end - t2_start));
    let mut other = SimDrive::new(toc(), other_disc, OFFSET, C2);
    again(&mut other, first, &known, &mut |_| None, &mut Quiet).unwrap();

    assert_eq!(copy.tracks[1].doubtful, 3);
    drive.damage.clear();
    let mut rip = again(&mut drive, copy, &known, &mut |_| None, &mut Quiet).unwrap();
    assert_exact(&mut rip, &disc);
}

#[test]
fn audio_hidden_before_the_first_track_is_kept() {
    let mut entries = toc().entries;
    entries[0].start = 300;
    let toc = DiscToc::checked(entries, LEAD_OUT).unwrap();
    let whole = |drive: &mut SimDrive| {
        let known = Known::default();
        rip(drive, &toc, options(), &known, &mut |_| None, &mut Quiet)
    };
    let mut disc = disc();
    let mut drive = SimDrive::new(toc.clone(), disc.clone(), OFFSET, C2);
    let mut rip = whole(&mut drive).unwrap();
    assert_eq!(rip.hidden, Some(0..300));
    assert_exact(&mut rip, &disc);

    disc[..300 * SECTOR_SAMPLES].fill(0);
    let mut drive = SimDrive::new(toc.clone(), disc, OFFSET, C2);
    assert_eq!(whole(&mut drive).unwrap().hidden, None);
}

#[test]
fn disc_is_not_read_as_another() {
    let mut drive = SimDrive::new(toc(), disc(), OFFSET, C2);
    let other = DiscToc::checked(toc().entries, LEAD_OUT + 1).unwrap();
    let known = Known::default();
    let done = rip(
        &mut drive,
        &other,
        options(),
        &known,
        &mut |_| None,
        &mut Quiet,
    );
    assert!(matches!(done, Err(Error::Drive(Fault::AnotherDisc))));
    assert_eq!(drive.reads, 0);
}

#[test]
fn damage_that_no_sum_covers_is_in_doubt() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Dead(0..1)];
    let rip = run(&mut drive, &accurate(&disc)).unwrap();
    assert!(rip.tracks[0].proof.found());
    assert_eq!(rip.tracks[0].doubtful, 1);
    assert!(!rip.tracks[0].sure());
}

#[test]
fn damage_between_the_sums_of_two_pressings_is_in_doubt() {
    let disc = disc();
    let mut other = noise(99, 667);
    other.extend(&disc[..disc.len() - 667]);
    let known = Known {
        pressings: pressings(&[&other, &disc]),
        entries: Vec::new(),
    };
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    // The end of track 1, which the sum of the other pressing leaves out.
    drive.damage = vec![Damage::Dead(599..600)];
    let rip = run(&mut drive, &known).unwrap();
    assert_eq!(rip.tracks[0].proof.accurate_rip.unwrap().shift, -667);
    assert_eq!(rip.tracks[1].proof.accurate_rip.unwrap().shift, 0);
    assert_eq!(rip.tracks[0].doubtful, 1);
}

#[test]
fn damage_in_what_is_hidden_surfaces_as_uncertain_htoa() {
    let mut entries = toc().entries;
    entries[0].start = 300;
    let toc = DiscToc::checked(entries, LEAD_OUT).unwrap();
    let mut drive = SimDrive::new(toc.clone(), disc(), OFFSET, C2);
    drive.damage = vec![Damage::Dead(80..81)];
    let known = Known::default();
    let rip = rip(
        &mut drive,
        &toc,
        options(),
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    // HTOA doubts are surfaced independently in `htoa`, not folded into Track 1.
    assert!(rip.tracks.iter().all(Track::sure));
    let htoa = rip.htoa.as_ref().expect("HTOA report expected");
    assert_eq!(htoa.doubtful, 1);
    assert!(!htoa.sure());
    assert!(!rip.sure());

    drive.damage.clear();
    let rip = again(&mut drive, rip, &known, &mut |_| None, &mut Quiet).unwrap();
    assert!(rip.tracks.iter().all(Track::sure));
    assert!(rip.htoa.as_ref().unwrap().sure());
    assert!(rip.sure());
}

#[test]
fn track_is_checked_again_when_the_one_after_it_is_read_again() {
    let disc = disc();
    let known = accurate(&disc);
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Dead(900..901)];
    let rip = run(&mut drive, &known).unwrap();
    assert!(rip.tracks[0].sure() && !rip.tracks[1].sure());
    assert_eq!(rip.beyond_reach, OFFSET as u32);

    // The last samples of track 1 are in the first sector of track 2.
    drive.damage = vec![Damage::Lies(600..601)];
    let rip = again(&mut drive, rip, &known, &mut |_| None, &mut Quiet).unwrap();
    let sure: Vec<bool> = rip.tracks.iter().map(Track::sure).collect();
    assert_eq!(sure, [false, false, true]);
    assert_eq!(rip.beyond_reach, OFFSET as u32);

    drive.damage.clear();
    let mut rip = again(&mut drive, rip, &known, &mut |_| None, &mut Quiet).unwrap();
    assert_exact(&mut rip, &disc);
    assert!(rip.tracks.iter().all(|track| track.proof.found()));
}

#[test]
fn repair_never_changes_what_is_vouched_for() {
    let disc = disc();
    let mut other = disc.clone();
    other[500 * SECTOR_SAMPLES] ^= 42;
    let (mut known, parity) = ctdb(&other);
    known.pressings = pressings(&[&disc]);
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Dead(900..901)];
    let mut fetch = |_: &ctdb::Entry| Some(parity.clone());
    let mut rip = rip(
        &mut drive,
        &toc(),
        options(),
        &known,
        &mut fetch,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(rip.repaired_from, None);
    assert_eq!(
        ripped(&mut rip)[..600 * SECTOR_SAMPLES],
        disc[..600 * SECTOR_SAMPLES]
    );
    assert!(!rip.tracks[1].sure());
}

#[test]
fn end_of_the_disc_is_not_read_again_from_the_cache() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, BLIND);
    drive.cache = 100;
    drive.damage = vec![Damage::Flaky {
        sectors: 1800..1801,
        share: 0.001,
        flagged: false,
    }];
    let mut rip = run(&mut drive, &accurate(&disc)).unwrap();
    assert_exact(&mut rip, &disc);
    assert!(rip.tracks[2].reread > 0);
}

#[test]
fn disc_that_fits_in_the_cache_is_in_doubt() {
    let toc = crate::sim::table(&[0, 1200]).unwrap();
    let mut drive = SimDrive::new(toc.clone(), disc(), OFFSET, C2);
    let options = Options {
        cache: 1300,
        ..options()
    };
    let known = Known::default();
    let rip = rip(&mut drive, &toc, options, &known, &mut |_| None, &mut Quiet).unwrap();
    assert!(!rip.tracks[0].sure());
}

#[test]
fn most_of_a_disc_differing_from_the_rips_it_matches_is_suspected() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Lies(710..711), Damage::Lies(1500..1501)];
    let rip = run(&mut drive, &accurate(&disc)).unwrap();
    let sure: Vec<bool> = rip.tracks.iter().map(Track::sure).collect();
    assert_eq!(sure, [true, false, false]);
}

#[test]
fn mutating_shared_boundary_sector_invalidates_verified_track_one_proof() {
    /// On the first read of boundary sector 600 (which holds Track 1's last 6
    /// samples and Track 2's first 582 samples), returns true Track-1 samples
    /// with a C2 flag in Track 2's portion so Track 1 verifies on pass 1 while
    /// sector 600 enters recovery. On subsequent reads, returns mutated Track-1
    /// samples cleanly so voting overwrites sector 600.
    struct MutatingBoundary {
        inner: SimDrive,
        sector600_reads: u32,
    }
    impl Drive for MutatingBoundary {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            let mut block = self.inner.read(sector, count, extras)?;
            if sector <= 600 && 600 < sector + count {
                self.sector600_reads += 1;
                let idx = (600 - sector) as usize;
                let stride = extras.sector_bytes();
                let start = idx * stride;
                if self.sector600_reads == 1 {
                    // Corrupt and C2-flag a byte well inside Track 2's portion
                    // of sector 600 so Track 1 verifies on pass 1 while Track 2
                    // does NOT verify and sector 600 enters recovery.
                    block.bytes[start + 200 * 4] ^= 0xAA;
                    if extras.c2 {
                        block.bytes[start + crate::toc::SECTOR_BYTES + 100] = 0xFF;
                    }
                } else {
                    // Mutate sample 0 of sector 600 (belongs to Track 1!) cleanly.
                    block.bytes[start] ^= 0xFF;
                }
            }
            Ok(block)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.inner.reopen()
        }
        fn wait(&mut self) {}
    }

    let disc = disc();
    // Only Track 1 is in AccurateRip, so Track 2 does not retire sector 600
    // early and voting actually completes and mutates sample 0 of sector 600.
    let mut known = accurate(&disc);
    known.pressings[0].tracks[1].sum = 0;
    known.pressings[0].tracks[1].probe = 0;
    let mut drive = MutatingBoundary {
        inner: SimDrive::new(toc(), disc.clone(), OFFSET, C2),
        sector600_reads: 0,
    };
    let rip = rip(
        &mut drive,
        &toc(),
        options(),
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    // Track 1's final audio changed on sector 600, so its stale AccurateRip
    // proof MUST be invalidated and never retained!
    assert!(!rip.tracks[0].proof.found());
    assert!(accuraterip::find(rip.tracks[0].sums, 0, 0, &known.pressings).is_none());
}

#[test]
fn overlapping_three_sector_run_up_never_counts_cached_duplicate_votes() {
    // 25 consecutive suspect sectors split across two runs (run 1: 700..720,
    // run 2: 720..725 with 3-sector run-up reading 717..720 from cache!).
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.cache = 40;
    drive.damage = vec![Damage::Flaky {
        sectors: 700..725,
        share: 0.05,
        flagged: true,
    }];
    let opts = Options {
        rereads: 1,
        ..options()
    };
    let rip = rip(
        &mut drive,
        &toc(),
        opts,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    // With `rereads: 1`, sectors 717, 718, 719 in Run 2's 3-sector run-up must
    // each record EXACTLY 1 reread (never 2 from cached run-up overlap!).
    for sector in 717..720 {
        assert_eq!(
            rip.kept.rereads.get(&sector).copied(),
            Some(1),
            "sector {sector} got duplicate run-up vote"
        );
    }
}

#[test]
fn arv1_only_match_never_suppresses_c2_flagged_high_bit_error() {
    let disc = disc();
    // Build an AccurateRip reply holding ONLY v1 sums (no v2, no CTDB).
    let v1_entry = |n: usize| {
        let slice = track(&disc, n);
        let mut summing = Summing::new(
            slice.len(),
            Place {
                first: n == 0,
                last: n == 2,
            },
        );
        summing.feed(slice);
        accuraterip::Entry {
            confidence: 12,
            sum: summing.sums().v1,
            probe: 0,
        }
    };
    let known = Known {
        pressings: vec![Pressing {
            tracks: (0..3).map(v1_entry).collect(),
        }],
        entries: Vec::new(),
    };

    /// Always flips bit 31 of an even 1-based sample in Track 2 (completely
    /// invisible to ARv1!) and flags that byte in C2 on every read.
    struct HighBitC2Drive(SimDrive);
    impl Drive for HighBitC2Drive {
        fn model(&self) -> &crate::drive::Model {
            self.0.model()
        }
        fn extras(&self) -> Extras {
            self.0.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.0.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            let mut block = self.0.read(sector, count, extras)?;
            if sector <= 700 && 700 < sector + count {
                let idx = (700 - sector) as usize;
                let stride = extras.sector_bytes();
                let start = idx * stride;
                // Sample index 100 in sector 700 -> even 1-based position in Track 2
                // (offset = +6 -> 100*588 + 100 - 6 = 58894, 1-based = 58895 odd;
                // use sample index 101 -> 1-based = 58896 even -> bit 31 invisible to ARv1!).
                let byte_in_sector = 101 * 4 + 3;
                block.bytes[start + byte_in_sector] ^= 0x80;
                if extras.c2 {
                    let c2_off = start + crate::toc::SECTOR_BYTES + byte_in_sector / 8;
                    block.bytes[c2_off] |= 0x80 >> (byte_in_sector % 8);
                }
            }
            Ok(block)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.0.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.0.reopen()
        }
        fn wait(&mut self) {}
    }

    let mut drive = HighBitC2Drive(SimDrive::new(toc(), disc.clone(), OFFSET, C2));
    let opts = Options {
        rereads: 2,
        ..options()
    };
    let rip = rip(&mut drive, &toc(), opts, &known, &mut |_| None, &mut Quiet).unwrap();
    let t2 = &rip.tracks[1];
    let ar = t2.proof.accurate_rip.expect("v1 match expected");
    assert!(ar.matched_v1 && !ar.matched_v2);
    assert!(t2.proof.v1_only());
    // C2-flagged sector 700 MUST remain in doubt despite the ARv1-only match!
    assert_eq!(t2.doubtful, 1);
    assert!(!t2.sure());
}

#[test]
fn positive_667_offset_exact_missing_edge_samples_and_bidirectional_overread() {
    let disc = disc();
    let known = accurate(&disc);
    let opts = Options {
        offset: 667,
        ..options()
    };

    // Both extra lead-out sectors (1803 and 1804) unreadable -> EXACTLY 667, not 746!
    let mut no_overread = SimDrive::new(toc(), disc.clone(), 667, C2);
    let rip_missing = rip(
        &mut no_overread,
        &toc(),
        opts.clone(),
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(rip_missing.beyond_reach, 667);
    assert_eq!(rip_missing.tracks[0].missing_edge_samples, 0);
    assert_eq!(rip_missing.tracks[1].missing_edge_samples, 0);
    assert_eq!(rip_missing.tracks[2].missing_edge_samples, 667);
    assert!(!rip_missing.overread_lead_out);
    assert!(rip_missing.tracks[2].sure());

    // Strict edges marks the track with missing edge samples uncertain.
    let strict_opts = Options {
        strict_edges: true,
        ..opts.clone()
    };
    let mut strict_drive = SimDrive::new(toc(), disc.clone(), 667, C2);
    let rip_strict = rip(
        &mut strict_drive,
        &toc(),
        strict_opts,
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(!rip_strict.tracks[2].sure());
    assert!(rip_strict.tracks[2].edge_uncertain);

    // Multi-sector lead-out sequential walk-up with past_end = 2 recovers ALL 667 samples!
    let mut with_lead_out = SimDrive::new(toc(), disc.clone(), 667, C2);
    with_lead_out.past_end = 2;
    let mut rip_lo = rip(
        &mut with_lead_out,
        &toc(),
        opts,
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(rip_lo.beyond_reach, 0);
    assert!(rip_lo.overread_lead_out);
    assert!(ripped(&mut rip_lo) == disc);

    // Negative-LBA lead-in overread with before_start = 2 recovers ALL 700 leading samples!
    let mut with_lead_in = SimDrive::new(toc(), disc.clone(), -700, C2);
    with_lead_in.before_start = 2;
    let neg_opts = Options {
        offset: -700,
        ..options()
    };
    let mut rip_li = rip(
        &mut with_lead_in,
        &toc(),
        neg_opts,
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(rip_li.beyond_reach, 0);
    assert!(rip_li.overread_lead_in);
    assert!(ripped(&mut rip_li) == disc);
}

#[test]
fn entire_unreadable_htoa_is_never_classified_as_silence() {
    let mut entries = toc().entries;
    entries[0].start = 300;
    let toc = DiscToc::checked(entries, LEAD_OUT).unwrap();
    let mut drive = SimDrive::new(toc.clone(), disc(), OFFSET, C2);
    // Entire HTOA is dead -> spool stays zero (peak 0.0), MUST NOT be dropped as silence!
    drive.damage = vec![Damage::Dead(0..300)];
    let known = Known::default();
    let rip = rip(
        &mut drive,
        &toc,
        options(),
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(rip.hidden, Some(0..300));
    let htoa = rip
        .htoa
        .as_ref()
        .expect("unreadable HTOA must surface HtoaReport");
    assert_eq!(htoa.doubtful, 300);
    assert!(!htoa.sure());
    assert!(!rip.sure());
    assert_eq!(rip.tracks[0].doubtful, 0);
    assert_eq!(
        htoa.doubtful_ranges,
        vec![SectorRange {
            start_sector: 0,
            end_sector: 300
        }]
    );

    // Cleaning and calling `again()` re-reads HTOA and clears uncertainty.
    drive.damage.clear();
    let rip = again(&mut drive, rip, &known, &mut |_| None, &mut Quiet).unwrap();
    assert!(rip.htoa.as_ref().unwrap().sure());
    assert!(rip.sure());
}

#[test]
fn again_invalidating_one_pass_neighbor_proof_reverts_sectors_to_be_reread() {
    let disc = disc();
    let known = accurate(&disc);
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Dead(900..901)];
    let first = run(&mut drive, &known).unwrap();
    assert!(first.tracks[0].proof.found());
    assert!(!first.tracks[1].sure());
    // Track 1 interior sectors were read only once!
    assert_eq!(first.kept.evidence[50].reads, 1);

    // Clean Track 2 and call `again()` WITHOUT database proof: invalidating
    // Track 1's overlapping proof MUST revert its 1-read sectors to State::Read
    // so `read_again()` actually rereads them!
    drive.damage.clear();
    let before = drive.sectors;
    let second = again(
        &mut drive,
        first,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(
        drive.sectors - before >= 1100,
        "Track 1's 1-pass sectors were not reread: {}",
        drive.sectors - before
    );
    assert!(second.kept.evidence[50].reads >= 2);
    assert!(second.sure());
}

#[test]
fn different_audio_with_identical_toc_after_reconnect_refuses_continuation() {
    /// Drops the drive after read 20 and swaps in different audio with the
    /// exact same TOC on reopen.
    struct PressingSwap {
        inner: SimDrive,
        other_audio: Vec<u32>,
        swapped: bool,
    }
    impl Drive for PressingSwap {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            self.inner.read(sector, count, extras)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.inner.reopen()?;
            if !self.swapped {
                self.swapped = true;
                self.inner.audio = self.other_audio.clone();
            }
            Ok(())
        }
        fn wait(&mut self) {}
    }

    let disc = disc();
    let mut inner = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    inner.leaves_at = Some((20, 1));
    let mut drive = PressingSwap {
        inner,
        other_audio: noise(0x9999_1111, disc.len()),
        swapped: false,
    };
    let err = rip(
        &mut drive,
        &toc(),
        options(),
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap_err();
    assert!(matches!(err, Error::Drive(Fault::AnotherDisc)));
    // RAII drop guard restored drive max speed even on early error!
    assert_eq!(drive.inner.speed_history.last(), Some(&None));
}

#[test]
fn unreliable_c2_auto_degrades_to_blind_agreement_and_c2_off_works() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.cache = 60;
    // Drive claims C2 support (c2: true), returns ALL-ZERO C2 on errors!
    drive.damage = vec![Damage::Flaky {
        sectors: 700..703,
        share: 0.002,
        flagged: false,
    }];
    let mut rip_auto = run(&mut drive, &Known::default()).unwrap();
    assert_exact(&mut rip_auto, &disc);
    assert_eq!(rip_auto.c2_status, C2Status::UnreliableFallback);
    assert_eq!(rip_auto.tracks[1].doubtful, 0);

    let mut drive_off = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    let opts_off = Options {
        c2_mode: C2Mode::Off,
        ..options()
    };
    let rip_off = rip(
        &mut drive_off,
        &toc(),
        opts_off,
        &accurate(&disc),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(rip_off.c2_status, C2Status::Disabled);
    assert!(!rip_off.extras.c2);
}

#[test]
fn genuine_alternate_pressing_is_never_silently_rewritten_by_ctdb_parity() {
    let disc = disc();
    // Alternate pressing differs by 3 samples in each track (easily within
    // CTDB Reed-Solomon's correction capacity if blindly applied!).
    let mut alt = disc.clone();
    alt[100 * SECTOR_SAMPLES] ^= 0x0001_0001;
    alt[700 * SECTOR_SAMPLES] ^= 0x0001_0001;
    alt[1300 * SECTOR_SAMPLES] ^= 0x0001_0001;
    let (known, parity) = ctdb(&disc);

    // 1. Clean read of alternate pressing: CTDB parity must NOT rewrite it.
    let mut drive = SimDrive::new(toc(), alt.clone(), OFFSET, C2);
    let mut fetch = |_: &ctdb::Entry| Some(parity.clone());
    let mut rip_clean = rip(
        &mut drive,
        &toc(),
        options(),
        &known,
        &mut fetch,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(rip_clean.repaired_from, None);
    assert_exact(&mut rip_clean, &alt);

    // 2. Even when Track 2 has a dead sector, CTDB parity from `disc` would
    // alter cleanly-settled Track 1 and Track 3, so it MUST be refused!
    let mut drive_damaged = SimDrive::new(toc(), alt.clone(), OFFSET, C2);
    drive_damaged.damage = vec![Damage::Dead(750..751)];
    let mut rip_damaged = rip(
        &mut drive_damaged,
        &toc(),
        options(),
        &known,
        &mut fetch,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(rip_damaged.repaired_from, None);
    assert_eq!(
        ripped(&mut rip_damaged)[..600 * SECTOR_SAMPLES],
        alt[..600 * SECTOR_SAMPLES]
    );
}

#[test]
fn test_and_copy_burst_and_partial_modes_behave_honestly() {
    let mut disc = disc();
    // Insert some null stereo samples into Track 1 so copy_crc_no_null != crc.
    disc[100 * SECTOR_SAMPLES..101 * SECTOR_SAMPLES].fill(0);
    let known = accurate(&disc);

    // 1. TestAndCopy: two full cache-defeated passes with separate Test & Copy CRCs.
    let mut tc_drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    tc_drive.cache = 50;
    tc_drive.past_end = 1;
    let tc_opts = Options {
        mode: RipMode::TestAndCopy,
        ..options()
    };
    let tc_rip = rip(
        &mut tc_drive,
        &toc(),
        tc_opts,
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(tc_rip.cache_defeated);
    assert!(tc_drive.sectors >= 2 * LEAD_OUT);
    for track in &tc_rip.tracks {
        assert_eq!(track.test_crc, Some(track.crc));
        assert!(track.test_copy_verified);
        assert!(!track.test_copy_inconclusive);
        assert!(track.sure());
    }
    assert_ne!(tc_rip.tracks[0].copy_crc_no_null, tc_rip.tracks[0].crc);
    assert!(tc_rip.tracks[0].silent_samples >= SECTOR_SAMPLES as u64);

    // 2. Burst mode: single pass, NEVER claims locally-settled secure confidence
    // for unverified tracks!
    let mut burst_drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    let burst_opts = Options {
        mode: RipMode::Burst,
        ..options()
    };
    let burst_unverified = rip(
        &mut burst_drive,
        &toc(),
        burst_opts.clone(),
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(burst_drive.sectors < LEAD_OUT + 50);
    assert!(
        burst_unverified
            .tracks
            .iter()
            .all(|t| t.burst_unverified && !t.sure())
    );
    assert!(!burst_unverified.sure());

    // Burst mode with AccurateRip verification:
    // (a) Track 1 with corrupted sector 0 still matches ARv2 (first 5 sectors
    //     excluded), yet MUST NOT be `sure()` because sectors 0..5 are unverified!
    // (b) Interior Track 2 has 100% ARv2 sample coverage, so it IS `sure()`!
    // (c) Track 3's final 5 sectors lie outside ARv2, so it is NOT `sure()`!
    let mut burst_known_drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    burst_known_drive.damage = vec![Damage::Lies(0..1)];
    let burst_verified = rip(
        &mut burst_known_drive,
        &toc(),
        burst_opts,
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(burst_verified.tracks[0].proof.found());
    assert!(burst_verified.tracks[0].burst_unverified);
    assert!(!burst_verified.tracks[0].sure());
    assert!(burst_verified.tracks[1].proof.found());
    assert!(!burst_verified.tracks[1].burst_unverified);
    assert!(burst_verified.tracks[1].sure());
    assert!(burst_verified.tracks[2].proof.found());
    assert!(burst_verified.tracks[2].burst_unverified);
    assert!(!burst_verified.tracks[2].sure());
    assert!(!burst_verified.sure());

    // 3. Partial rip via `selected_tracks`: skips unselected tracks, sets partial = true.
    let mut partial_drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    let partial_opts = Options {
        selected_tracks: Some(vec![2]),
        ..options()
    };
    let partial_rip = rip(
        &mut partial_drive,
        &toc(),
        partial_opts,
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(partial_rip.partial);
    assert_eq!(partial_rip.tracks.len(), 1);
    assert_eq!(partial_rip.tracks[0].entry.number, 2);
    assert!(partial_rip.tracks[0].proof.found());
    assert!(partial_drive.sectors < 800, "{}", partial_drive.sectors);
}

#[test]
fn checkpoint_round_trip_restores_held_rip_and_repairs_on_again() {
    let disc = disc();
    let known = accurate(&disc);
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Dead(900..903)];
    let mut held = run(&mut drive, &known).unwrap();
    assert!(!held.tracks[1].sure());
    assert_eq!(
        held.tracks[1].doubtful_ranges,
        vec![SectorRange {
            start_sector: 900,
            end_sector: 903
        }]
    );
    assert!(held.ctdb_tocid.is_some());

    // Persist spool + checkpoint bytes and drop the original in-memory Rip.
    let mut saved_spool = tempfile::tempfile().unwrap();
    held.spool.copy_to_file(&mut saved_spool).unwrap();
    let checkpoint_bytes = held.export_checkpoint().unwrap();
    let expected_tocid = held.ctdb_tocid.clone();
    drop(held);

    // Reject unknown checkpoint version cleanly.
    let mut bad_json: serde_json::Value = serde_json::from_slice(&checkpoint_bytes).unwrap();
    bad_json["version"] = serde_json::json!(999);
    let bad_bytes = serde_json::to_vec(&bad_json).unwrap();
    let bad_spool = tempfile::tempfile().unwrap();
    assert!(Rip::from_checkpoint(bad_spool, &bad_bytes).is_err());

    // Restore from checkpoint and retry cleaned disc via `again()`.
    let restored = Rip::from_checkpoint(saved_spool, &checkpoint_bytes).unwrap();
    assert_eq!(restored.tracks[1].doubtful, 3);
    assert_eq!(restored.ctdb_tocid, expected_tocid);
    assert!(!restored.sure());

    drive.damage.clear();
    let mut finished = again(&mut drive, restored, &known, &mut |_| None, &mut Quiet).unwrap();
    assert_exact(&mut finished, &disc);
    assert!(finished.sure());
    assert!(finished.tracks.iter().all(|t| t.proof.found()));
}

#[test]
fn large_suspect_run_settles_with_bounded_active_window_memory() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.cache = 40;
    // 200 consecutive suspect sectors (> 12× MAX_ACTIVE_SUSPECT_SECTORS = 16).
    drive.damage = vec![Damage::Flaky {
        sectors: 700..900,
        share: 0.015,
        flagged: true,
    }];
    let mut rip = run(&mut drive, &Known::default()).unwrap();
    assert_exact(&mut rip, &disc);
    assert_eq!(rip.tracks[1].doubtful, 0);
    assert_eq!(rip.tracks[1].reread, 200);
    assert_eq!(
        rip.tracks[1].reread_ranges,
        vec![SectorRange {
            start_sector: 700,
            end_sector: 900
        }]
    );
    // Active window memory bound is strictly under 8 MiB even for a whole disc.
    let sample_acc = crate::settle::SectorAccumulator::new();
    assert!(
        sample_acc.memory_bytes() * MAX_ACTIVE_SUSPECT_SECTORS < 8 * 1024 * 1024,
        "active window exceeded memory budget"
    );
}

#[test]
fn wait_for_drive_stops_on_permanent_denied_and_unsupported_faults() {
    struct FailingReopen {
        inner: SimDrive,
        fault: Fault,
        reopen_calls: u32,
    }
    impl Drive for FailingReopen {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            self.inner.read(sector, count, extras)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.reopen_calls += 1;
            Err(self.fault.clone())
        }
        fn wait(&mut self) {}
    }

    let disc = disc();
    let mut denied_inner = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    denied_inner.leaves_at = Some((5, 10));
    let mut denied = FailingReopen {
        inner: denied_inner,
        fault: Fault::Denied,
        reopen_calls: 0,
    };
    let err = rip(
        &mut denied,
        &toc(),
        options(),
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap_err();
    assert!(matches!(err, Error::Drive(Fault::Denied)));
    assert_eq!(denied.reopen_calls, RECONNECT_DENIED_GRACE);

    let mut unsup_inner = SimDrive::new(toc(), disc, OFFSET, C2);
    unsup_inner.leaves_at = Some((5, 10));
    let mut unsup = FailingReopen {
        inner: unsup_inner,
        fault: Fault::Unsupported,
        reopen_calls: 0,
    };
    let err = rip(
        &mut unsup,
        &toc(),
        options(),
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap_err();
    assert!(matches!(err, Error::Drive(Fault::Unsupported)));
    assert_eq!(unsup.reopen_calls, 1);
}

#[test]
fn mmc_mcn_and_isrc_fallbacks_populate_metadata_without_raw_subchannel() {
    let disc = disc();
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, BLIND);
    drive.mcn_code = Some("0123456789012".to_owned());
    drive.isrc_codes.insert(1, "USABC0412345".to_owned());
    drive.isrc_codes.insert(3, "GBXYZ2500001".to_owned());
    let rip = run(&mut drive, &accurate(&disc)).unwrap();
    assert_eq!(rip.barcode.as_deref(), Some("0123456789012"));
    assert_eq!(rip.tracks[0].isrc.as_deref(), Some("USABC0412345"));
    assert_eq!(rip.tracks[1].isrc, None);
    assert_eq!(rip.tracks[2].isrc.as_deref(), Some("GBXYZ2500001"));
    assert_eq!(
        rip.tracks[0].pre_emphasis_source,
        FlagSource::SubchannelUnavailable
    );
}

#[test]
fn arv1_plus_ctdb_never_retires_c2_flagged_sector_outside_ctdb_coverage() {
    let disc = disc();
    // Build ARv1-only entries + CTDB entry (CTDB excludes Track 1 sectors 0..10!).
    let v1_entry = |n: usize| {
        let slice = track(&disc, n);
        let mut summing = Summing::new(
            slice.len(),
            Place {
                first: n == 0,
                last: n == 2,
            },
        );
        summing.feed(slice);
        accuraterip::Entry {
            confidence: 12,
            sum: summing.sums().v1,
            probe: 0,
        }
    };
    let (ctdb_known, _) = ctdb(&disc);
    let known = Known {
        pressings: vec![Pressing {
            tracks: (0..3).map(v1_entry).collect(),
        }],
        entries: ctdb_known.entries,
    };

    /// Corrupts bit 31 at an even 1-based sample inside Track 1 sector 7
    /// (covered by ARv1, invisible to ARv1, and excluded by CTDB 0..10) with a
    /// C2 flag. When `recover_after_first` is true, rereads return clean audio.
    struct Sector7Drive {
        inner: SimDrive,
        sector7_reads: u32,
        recover_after_first: bool,
    }
    impl Drive for Sector7Drive {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            let mut block = self.inner.read(sector, count, extras)?;
            if sector <= 7 && 7 < sector + count {
                self.sector7_reads += 1;
                if !self.recover_after_first || self.sector7_reads == 1 {
                    let idx = (7 - sector) as usize;
                    let start = idx * extras.sector_bytes();
                    // At OFFSET = +6, sample index 101 in sector 7 maps to
                    // mastered index 7*588 + 101 - 6 = 4211 (1-based 4212 = even!).
                    let byte_in_sector = 101 * 4 + 3;
                    block.bytes[start + byte_in_sector] ^= 0x80;
                    if extras.c2 {
                        let c2_off = start + crate::toc::SECTOR_BYTES + byte_in_sector / 8;
                        block.bytes[c2_off] |= 0x80 >> (byte_in_sector % 8);
                    }
                }
            }
            Ok(block)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.inner.reopen()
        }
        fn wait(&mut self) {}
    }

    // 1. Recoverable: sector 7 MUST NOT be retired by ARv1+CTDB; it must enter
    // settling and recover exact audio!
    let mut inner = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    inner.cache = 50;
    let mut drive = Sector7Drive {
        inner,
        sector7_reads: 0,
        recover_after_first: true,
    };
    let mut recovered = rip(
        &mut drive,
        &toc(),
        options(),
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    let t1 = &recovered.tracks[0];
    let ar = t1.proof.accurate_rip.expect("ARv1 match expected");
    assert!(ar.matched_v1 && !ar.matched_v2);
    assert!(t1.proof.ctdb > 0);
    assert!(
        t1.reread >= 1,
        "sector 7 was wrongly retired without reread"
    );
    assert_eq!(t1.doubtful, 0);
    assert_exact(&mut recovered, &disc);

    // 2. Persistent C2 error on sector 7: MUST stay doubtful despite ARv1+CTDB!
    let mut inner2 = SimDrive::new(toc(), disc, OFFSET, C2);
    inner2.cache = 50;
    let mut stuck = Sector7Drive {
        inner: inner2,
        sector7_reads: 0,
        recover_after_first: false,
    };
    let opts = Options {
        rereads: 2,
        ..options()
    };
    let stuck_rip = rip(&mut stuck, &toc(), opts, &known, &mut |_| None, &mut Quiet).unwrap();
    assert_eq!(stuck_rip.tracks[0].doubtful, 1);
    assert!(!stuck_rip.tracks[0].sure());
}

#[test]
fn c2_seed_budget_exhaustion_drops_pass1_seed_instead_of_counting_as_clean() {
    let lead_out = 2200_u32;
    let big_toc = crate::sim::table(&[0, lead_out]).unwrap();
    let big_disc = noise(0x5EED_C200, lead_out as usize * SECTOR_SAMPLES);

    /// Flags 2,060 sectors (10..2070 > MAX_SEED_C2 = 2048) with a C2 error on
    /// pass 1. For sector 2065, pass 1 returns corrupt audio WITH C2 flag and
    /// reread 1 returns that SAME corrupt audio WITHOUT C2 flag!
    struct SeedOverflowDrive {
        inner: SimDrive,
        seen_pass1: BTreeSet<u32>,
    }
    impl Drive for SeedOverflowDrive {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            let mut block = self.inner.read(sector, count, extras)?;
            for i in 0..count {
                let s = sector + i;
                if (10..2070).contains(&s) {
                    let first_time = self.seen_pass1.insert(s);
                    let start = i as usize * extras.sector_bytes();
                    if first_time {
                        block.bytes[start] ^= 0xAA;
                        if extras.c2 {
                            block.bytes[start + crate::toc::SECTOR_BYTES] |= 0x80;
                        }
                    } else if s == 2065 {
                        // Return the same corrupt audio UNFLAGGED on reread 1.
                        block.bytes[start] ^= 0xAA;
                    }
                }
            }
            Ok(block)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.inner.reopen()
        }
        fn wait(&mut self) {}
    }

    let mut inner = SimDrive::new(big_toc.clone(), big_disc, 0, C2);
    inner.cache = 40;
    let mut drive = SeedOverflowDrive {
        inner,
        seen_pass1: BTreeSet::new(),
    };
    let opts = Options {
        offset: 0,
        cache: 40,
        agree: 2,
        agree_blind: 2,
        rereads: 1,
        ..Options::default()
    };
    let rip = rip(
        &mut drive,
        &big_toc,
        opts,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(rip.kept.evidence[2065].seed_discarded);
    assert_eq!(rip.states[2065], State::Doubtful);
    assert!(!rip.tracks[0].sure());
}

#[test]
fn withdrawing_proof_never_manufactures_two_pass_agreed_from_disagreeing_reads() {
    /// On Track 1 sector 100, Pass 1 returns true audio, Pass 2 returns corrupt
    /// unflagged audio (producing 2 disagreeing reads with `!local_agreed`),
    /// and if `kill_sector_100` is set, later reads fail so recovery cannot
    /// secretly mask a bogus `TwoPassAgreed` promotion.
    struct DisagreeDrive {
        inner: SimDrive,
        sector100_reads: u32,
        kill_sector_100: bool,
    }
    impl Drive for DisagreeDrive {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            if self.kill_sector_100 && sector <= 100 && 100 < sector + count {
                return Err(Fault::Unreadable);
            }
            let mut block = self.inner.read(sector, count, extras)?;
            if sector <= 100 && 100 < sector + count {
                self.sector100_reads += 1;
                if self.sector100_reads == 2 {
                    let start = (100 - sector) as usize * extras.sector_bytes();
                    block.bytes[start] ^= 0x55;
                }
            }
            Ok(block)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.inner.reopen()
        }
        fn wait(&mut self) {}
    }

    let disc = disc();
    let known = accurate(&disc);
    let mut inner = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    inner.cache = 50;
    inner.damage = vec![Damage::Dead(900..901)];
    let mut drive = DisagreeDrive {
        inner,
        sector100_reads: 0,
        kill_sector_100: false,
    };
    let tc_opts = Options {
        mode: RipMode::TestAndCopy,
        ..options()
    };
    let held = rip(
        &mut drive,
        &toc(),
        tc_opts,
        &known,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    // Track 1 sector 100 had 2 disagreeing reads (`!local_agreed`) and was
    // retired by ARv2; Track 2 is held because of dead sector 900.
    assert_eq!(held.states[100], State::Proven);
    assert_eq!(held.kept.evidence[100].reads, 2);
    assert!(!held.kept.evidence[100].local_agreed);
    assert!(held.kept.evidence[100].had_disagreement);
    assert!(!held.tracks[1].sure());

    // Now clean Track 2, make sector 100 unreadable, and withdraw DB proofs.
    // Track 2's retry overlaps Track 1's boundary sector 600, withdrawing
    // Track 1's proof: sector 100 MUST NOT become `TwoPassAgreed`!
    drive.inner.damage.clear();
    drive.kill_sector_100 = true;
    let retried = again(
        &mut drive,
        held,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(retried.states[100], State::Doubtful);
    assert!(!retried.kept.evidence[100].local_agreed);
    assert!(retried.tracks[0].doubtful >= 1);
    assert!(!retried.tracks[0].sure());
    assert!(!retried.sure());
}

#[test]
fn retry_with_downgraded_arv1_only_proof_marks_c2_sector_doubtful() {
    let disc = disc();
    let v1_entry = |n: usize| {
        let slice = track(&disc, n);
        let mut summing = Summing::new(
            slice.len(),
            Place {
                first: n == 0,
                last: n == 2,
            },
        );
        summing.feed(slice);
        accuraterip::Entry {
            confidence: 10,
            sum: summing.sums().v1,
            probe: 0,
        }
    };
    let arv1_only = Known {
        pressings: vec![Pressing {
            tracks: (0..3).map(v1_entry).collect(),
        }],
        entries: Vec::new(),
    };
    let (ctdb_known, _) = ctdb(&disc);
    let arv1_plus_ctdb = Known {
        pressings: arv1_only.pressings.clone(),
        entries: ctdb_known.entries,
    };

    /// Flags sector 200 (inside Track 1) with C2 on Pass 1 while keeping audio
    /// intact so CTDB strongly proves Track 1 and retires sector 200 on Pass 1.
    struct FlagSector200 {
        inner: SimDrive,
        flagged_once: bool,
    }
    impl Drive for FlagSector200 {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            let mut block = self.inner.read(sector, count, extras)?;
            if !self.flagged_once && sector <= 200 && 200 < sector + count {
                self.flagged_once = true;
                let start = (200 - sector) as usize * extras.sector_bytes();
                if extras.c2 {
                    block.bytes[start + crate::toc::SECTOR_BYTES] |= 0x80;
                }
            }
            Ok(block)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.inner.reopen()
        }
        fn wait(&mut self) {}
    }

    let mut inner = SimDrive::new(toc(), disc, 0, C2);
    inner.damage = vec![Damage::Dead(900..901)];
    let mut drive = FlagSector200 {
        inner,
        flagged_once: false,
    };
    let opts = Options {
        offset: 0,
        ..options()
    };
    let held = rip(
        &mut drive,
        &toc(),
        opts,
        &arv1_plus_ctdb,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(held.states[200], State::Proven);
    assert!(held.kept.evidence[200].had_error);
    assert!(!held.kept.evidence[200].local_agreed);
    assert!(!held.tracks[1].sure());

    // Clean Track 2 and retry with REDUCED DB reply leaving ONLY ARv1 (no CTDB).
    // `verify_final_proofs` MUST downgrade Track 1's C2-flagged sector 200 to
    // Doubtful so `sure()` is false!
    drive.inner.damage.clear();
    let downgraded = again(&mut drive, held, &arv1_only, &mut |_| None, &mut Quiet).unwrap();
    assert!(downgraded.tracks[0].proof.v1_only());
    assert_eq!(downgraded.states[200], State::Doubtful);
    assert_eq!(downgraded.tracks[0].doubtful, 1);
    assert!(!downgraded.tracks[0].sure());
    assert!(!downgraded.sure());
}

#[test]
fn test_and_copy_with_cache_larger_than_disc_reports_inconclusive_even_with_arv2() {
    let disc = disc();
    let known = accurate(&disc);
    let mut drive = SimDrive::new(toc(), disc, OFFSET, C2);
    drive.cache = 2500;
    let opts = Options {
        mode: RipMode::TestAndCopy,
        cache: 2500,
        ..options()
    };
    let rip = rip(&mut drive, &toc(), opts, &known, &mut |_| None, &mut Quiet).unwrap();
    assert!(!rip.cache_defeated);
    // Even Track 2 (100% ARv2-proven) MUST NOT report fake identical Test/Copy CRCs!
    assert!(rip.tracks[1].proof.accurate_rip.is_some());
    for track in &rip.tracks {
        assert!(track.test_copy_inconclusive);
        assert!(!track.test_copy_verified);
        assert_eq!(track.test_crc, None);
        assert_eq!(track.copy_crc, None);
    }
}

#[test]
fn test_and_copy_differing_pass2_records_distinct_test_and_copy_crcs_while_recovering() {
    /// Returns true audio on Pass 1, flipped audio on Pass 2 for sector 700,
    /// and true audio on all subsequent rereads.
    struct Pass2Glitch {
        inner: SimDrive,
        sector700_reads: u32,
    }
    impl Drive for Pass2Glitch {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            let mut block = self.inner.read(sector, count, extras)?;
            if sector <= 700 && 700 < sector + count {
                self.sector700_reads += 1;
                if self.sector700_reads == 2 {
                    let start = (700 - sector) as usize * extras.sector_bytes();
                    block.bytes[start] ^= 0xFF;
                }
            }
            Ok(block)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.inner.reopen()
        }
        fn wait(&mut self) {}
    }

    let disc = disc();
    let mut inner = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    inner.cache = 50;
    let mut drive = Pass2Glitch {
        inner,
        sector700_reads: 0,
    };
    let opts = Options {
        mode: RipMode::TestAndCopy,
        ..options()
    };
    let mut rip = rip(
        &mut drive,
        &toc(),
        opts,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    let t2 = &rip.tracks[1];
    assert!(t2.test_crc.is_some());
    assert!(t2.copy_crc.is_some());
    assert_ne!(t2.test_crc, t2.copy_crc);
    assert!(!t2.test_copy_verified);
    assert!(!t2.test_copy_inconclusive);
    assert_eq!(Some(t2.crc), t2.test_crc);
    assert!(t2.sure());
    // Track 1 matched cleanly across Pass 1 and Pass 2; Track 3 has 6
    // unreachable lead-out samples (past_end == 0) so Test & Copy is inconclusive.
    assert!(rip.tracks[0].test_copy_verified);
    assert!(rip.tracks[2].test_copy_inconclusive);
    assert!(!rip.tracks[2].test_copy_verified);
    assert_eq!(rip.tracks[2].test_crc, None);
    assert_eq!(rip.tracks[2].copy_crc, None);
    assert_exact(&mut rip, &disc);
}

#[test]
fn negative_lba_lead_in_overread_participates_in_second_pass_and_recovery() {
    /// Corrupts negative lead-in sector `-1` on its first read and returns
    /// clean audio on every subsequent read.
    struct BadLeadInFirstPass {
        inner: SimDrive,
        neg1_reads: u32,
    }
    impl Drive for BadLeadInFirstPass {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            self.inner.read(sector, count, extras)
        }
        fn read_signed(&mut self, sector: i32, count: u32, extras: Extras) -> Result<Block, Fault> {
            let mut block = self.inner.read_signed(sector, count, extras)?;
            if sector == -1 && count == 1 {
                self.neg1_reads += 1;
                if self.neg1_reads == 1 {
                    // Last 6 samples of sector -1 hold mastered samples 0..6!
                    let off = (SECTOR_SAMPLES - 6) * 4;
                    block.bytes[off] ^= 0xFF;
                    block.bytes[off + 4] ^= 0xAA;
                }
            }
            Ok(block)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.inner.reopen()
        }
        fn wait(&mut self) {}
    }

    let disc = disc();
    let known = accurate(&disc);
    let mut inner = SimDrive::new(toc(), disc.clone(), -6, C2);
    inner.before_start = 1;
    inner.cache = 50;
    let mut drive = BadLeadInFirstPass {
        inner,
        neg1_reads: 0,
    };
    let opts = Options {
        offset: -6,
        cache: 50,
        ..options()
    };
    let mut rip = rip(&mut drive, &toc(), opts, &known, &mut |_| None, &mut Quiet).unwrap();
    assert!(rip.overread_lead_in);
    assert_eq!(rip.beyond_reach, 0);
    assert!(
        drive.neg1_reads >= 3,
        "sector -1 was not re-read and settled"
    );
    assert!(rip.tracks[0].reread >= 1);
    assert!(rip.tracks[0].sure());
    assert_eq!(ripped(&mut rip), disc);
}

#[test]
fn large_pending_suspect_set_settles_linearly_and_cancels_immediately() {
    struct AllDeadDrive {
        model: crate::drive::Model,
        toc: DiscToc,
        reads: u32,
    }
    impl Drive for AllDeadDrive {
        fn model(&self) -> &crate::drive::Model {
            &self.model
        }
        fn extras(&self) -> Extras {
            Extras::default()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            Ok(self.toc.clone())
        }
        fn read(&mut self, _sector: u32, _count: u32, _extras: Extras) -> Result<Block, Fault> {
            self.reads += 1;
            Err(Fault::Unreadable)
        }
        fn set_speed(&mut self, _: Option<u16>) {}
        fn reopen(&mut self) -> Result<(), Fault> {
            Ok(())
        }
        fn wait(&mut self) {}
    }

    let sectors = 5_000_u32;
    let big_toc = crate::sim::table(&[0, sectors]).unwrap();
    let model = crate::drive::Model {
        vendor: "Test".to_owned(),
        product: "Dead".to_owned(),
        revision: "1".to_owned(),
    };

    // 1. O(N) finalization over 5,000 pending suspects (~79 batches of 64).
    let mut drive = AllDeadDrive {
        model: model.clone(),
        toc: big_toc.clone(),
        reads: 0,
    };
    let opts = Options {
        offset: 0,
        cache: 10,
        rereads: 0,
        ..Options::default()
    };
    let done = rip(
        &mut drive,
        &big_toc,
        opts,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(done.tracks[0].doubtful, sectors);

    // 2. Immediate cancellation during Phase::Settling on a large pending set.
    struct CancelOnSettling {
        in_settling: bool,
        polls: u32,
    }
    impl Watch for CancelOnSettling {
        fn on(&mut self, event: Event<'_>) -> bool {
            if matches!(event, Event::Phase(Phase::Settling)) {
                self.in_settling = true;
            } else if self.in_settling {
                self.polls += 1;
                if self.polls >= 2 {
                    return false;
                }
            }
            true
        }
    }
    let mut drive2 = AllDeadDrive {
        model,
        toc: big_toc.clone(),
        reads: 0,
    };
    let opts2 = Options {
        offset: 0,
        cache: 10,
        rereads: 4,
        ..Options::default()
    };
    let mut watch = CancelOnSettling {
        in_settling: false,
        polls: 0,
    };
    let err = rip(
        &mut drive2,
        &big_toc,
        opts2,
        &Known::default(),
        &mut |_| None,
        &mut watch,
    )
    .unwrap_err();
    assert!(matches!(err, Error::Stopped));
    assert!(watch.in_settling);
    assert!(watch.polls <= 2);
}

#[test]
fn checkpoint_rejects_overflow_repairs_tampered_spool_and_invalid_arrays() {
    use std::io::{Read, Seek, SeekFrom, Write};

    let disc = disc();
    let known = accurate(&disc);
    let mut drive = SimDrive::new(toc(), disc, OFFSET, C2);
    drive.damage = vec![Damage::Dead(900..903)];
    let mut held = run(&mut drive, &known).unwrap();

    let mut spool_copy = tempfile::tempfile().unwrap();
    held.spool.copy_to_file(&mut spool_copy).unwrap();
    let valid_bytes = held.export_checkpoint().unwrap();

    let clone_spool = |src: &mut File| -> File {
        let mut dst = tempfile::tempfile().unwrap();
        src.seek(SeekFrom::Start(0)).unwrap();
        std::io::copy(src, &mut dst).unwrap();
        dst.seek(SeekFrom::Start(0)).unwrap();
        dst
    };

    // (a) `repairs: [i64::MAX]` (previously overflowed `sample + 1`!) -> rejected.
    let mut json_repairs: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
    json_repairs["kept"]["repairs"] = serde_json::json!([i64::MAX]);
    let bad_repairs = serde_json::to_vec(&json_repairs).unwrap();
    assert!(Rip::from_checkpoint(clone_spool(&mut spool_copy), &bad_repairs).is_err());

    // (b) Same-sized stale spool file with 1 altered PCM byte -> BLAKE3 rejects!
    let mut tampered = clone_spool(&mut spool_copy);
    tampered.seek(SeekFrom::Start(4096)).unwrap();
    let mut byte = [0_u8; 1];
    tampered.read_exact(&mut byte).unwrap();
    byte[0] ^= 0xFF;
    tampered.seek(SeekFrom::Start(4096)).unwrap();
    tampered.write_all(&byte).unwrap();
    tampered.seek(SeekFrom::Start(0)).unwrap();
    assert!(Rip::from_checkpoint(tampered, &valid_bytes).is_err());

    // (c) Out-of-range suspect index -> rejected.
    let mut json_suspect: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
    json_suspect["kept"]["doubtful_sectors"] = serde_json::json!([999_999]);
    let bad_suspect = serde_json::to_vec(&json_suspect).unwrap();
    assert!(Rip::from_checkpoint(clone_spool(&mut spool_copy), &bad_suspect).is_err());

    // (d) Mismatched proof array length (`kept.vouched`) -> rejected.
    let mut json_vouched: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
    json_vouched["kept"]["vouched"]
        .as_array_mut()
        .unwrap()
        .pop();
    let bad_vouched = serde_json::to_vec(&json_vouched).unwrap();
    assert!(Rip::from_checkpoint(clone_spool(&mut spool_copy), &bad_vouched).is_err());

    // (e) Out-of-range read offset -> rejected.
    let mut json_offset: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
    json_offset["options"]["offset"] = serde_json::json!(5000);
    let bad_offset = serde_json::to_vec(&json_offset).unwrap();
    assert!(Rip::from_checkpoint(clone_spool(&mut spool_copy), &bad_offset).is_err());

    // Sanity check: unmodified spool + checkpoint still loads cleanly.
    assert!(Rip::from_checkpoint(clone_spool(&mut spool_copy), &valid_bytes).is_ok());
}

#[test]
fn reconnect_reopen_ok_with_toc_denied_aborts_after_grace_streak() {
    struct TocDeniedDrive {
        inner: SimDrive,
        gone: bool,
        toc_denied_calls: u32,
    }
    impl Drive for TocDeniedDrive {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            if self.gone {
                self.toc_denied_calls += 1;
                return Err(Fault::Denied);
            }
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            if self.inner.reads >= 5 {
                self.gone = true;
                return Err(Fault::Gone);
            }
            self.inner.read(sector, count, extras)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            // Reopen succeeds every time, while toc() keeps returning Denied!
            Ok(())
        }
        fn wait(&mut self) {}
    }

    let mut drive = TocDeniedDrive {
        inner: SimDrive::new(toc(), disc(), OFFSET, C2),
        gone: false,
        toc_denied_calls: 0,
    };
    let err = rip(
        &mut drive,
        &toc(),
        options(),
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap_err();
    assert!(matches!(err, Error::Drive(Fault::Denied)));
    assert_eq!(drive.toc_denied_calls, RECONNECT_DENIED_GRACE);
}

#[test]
fn reconnect_with_silent_edges_and_midpoint_still_catches_swapped_pressing() {
    /// Drops after read 20 and swaps interior non-silent audio (or makes all
    /// anchors unreadable when `anchors_unreadable` is true).
    struct SilentEdgesSwap {
        inner: SimDrive,
        other_audio: Vec<u32>,
        swapped: bool,
        anchors_unreadable: bool,
    }
    impl Drive for SilentEdgesSwap {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            if self.swapped && self.anchors_unreadable && count == 1 {
                return Err(Fault::Unreadable);
            }
            self.inner.read(sector, count, extras)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.inner.reopen()?;
            if !self.swapped {
                self.swapped = true;
                self.inner.audio = self.other_audio.clone();
            }
            Ok(())
        }
        fn wait(&mut self) {}
    }

    // Make sectors 0..30, 150..350, and 450..LEAD_OUT completely silent so
    // first, midpoint, and last already-read sectors at read 20 are ALL silent,
    // while interior sectors 60..120 hold non-silent audio!
    let mut sparse = vec![0_u32; LEAD_OUT as usize * SECTOR_SAMPLES];
    let interior = noise(0xABCD_1234, 60 * SECTOR_SAMPLES);
    sparse[60 * SECTOR_SAMPLES..120 * SECTOR_SAMPLES].copy_from_slice(&interior);

    let mut swapped_audio = sparse.clone();
    let other_interior = noise(0xDEAD_5678, 60 * SECTOR_SAMPLES);
    swapped_audio[60 * SECTOR_SAMPLES..120 * SECTOR_SAMPLES].copy_from_slice(&other_interior);

    // 1. Swapped disc with silent first/mid/last sectors MUST be caught!
    let mut inner = SimDrive::new(toc(), sparse.clone(), OFFSET, C2);
    inner.leaves_at = Some((20, 1));
    let mut drive = SilentEdgesSwap {
        inner,
        other_audio: swapped_audio,
        swapped: false,
        anchors_unreadable: false,
    };
    let err = rip(
        &mut drive,
        &toc(),
        options(),
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap_err();
    assert!(matches!(err, Error::Drive(Fault::AnotherDisc)));

    // 2. If ALL non-silent anchors are unreadable on reconnect, MUST refuse!
    let mut inner2 = SimDrive::new(toc(), sparse.clone(), OFFSET, C2);
    inner2.leaves_at = Some((20, 1));
    let mut unread = SilentEdgesSwap {
        inner: inner2,
        other_audio: sparse,
        swapped: false,
        anchors_unreadable: true,
    };
    let err2 = rip(
        &mut unread,
        &toc(),
        options(),
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap_err();
    assert!(matches!(err2, Error::Drive(Fault::Gone)));
}

#[test]
fn single_track_alternate_pressing_clean_sector_is_never_overwritten_by_ctdb() {
    let single_toc = crate::sim::table(&[0, 600]).unwrap();
    let base_disc = noise(0x4242_1337, 600 * SECTOR_SAMPLES);
    // Genuine alternate pressing differs by 1 sample at cleanly settled sector 100.
    let mut alt = base_disc.clone();
    alt[100 * SECTOR_SAMPLES] ^= 0x0001_0001;

    // Build CTDB entry + parity for `base_disc` (single-track disc).
    let covered = ctdb::covered(base_disc.len());
    let disc_crc = crc32fast::hash(&bytes(&base_disc[covered.clone()]));
    let words: Vec<u16> = base_disc[covered]
        .iter()
        .flat_map(|s| [*s as u16, (*s >> 16) as u16])
        .collect();
    let field = Field::default();
    let mut checking = Checking::new(&field, 16);
    checking.feed(&words);
    let parity = checking.checks().to_file();
    let known = Known {
        pressings: Vec::new(),
        entries: vec![ctdb::Entry {
            id: "single-1".to_owned(),
            confidence: 30,
            disc: disc_crc,
            tracks: vec![disc_crc],
            checks: 16,
            parity: Some("http://parity.example/single-1".to_owned()),
        }],
    };

    // Rip `alt` with dead sector 200: sector 100 settles cleanly across two
    // cache-defeated passes (`local_agreed && !had_error && !doubtful`), so
    // CTDB MUST NOT overwrite cleanly settled sector 100!
    let mut drive = SimDrive::new(single_toc.clone(), alt.clone(), 0, C2);
    drive.cache = 50;
    drive.damage = vec![Damage::Dead(200..201)];
    let mut fetch = |_: &ctdb::Entry| Some(parity.clone());
    let opts = Options {
        offset: 0,
        cache: 50,
        ..options()
    };
    let mut result = rip(
        &mut drive,
        &single_toc,
        opts,
        &known,
        &mut fetch,
        &mut Quiet,
    )
    .unwrap();
    assert_eq!(result.repaired_from, None);
    let sector100 = result
        .spool
        .samples(100 * SECTOR_SAMPLES as i64, SECTOR_SAMPLES)
        .unwrap();
    assert_eq!(
        sector100,
        alt[100 * SECTOR_SAMPLES..101 * SECTOR_SAMPLES],
        "CTDB silently overwrote cleanly settled alternate-pressing sector 100"
    );
    assert_eq!(result.tracks[0].doubtful, 1);
    assert!(!result.tracks[0].sure());
}

#[test]
fn rip_rejects_out_of_range_read_offsets() {
    let disc = disc();
    for bad_offset in [
        i32::MAX,
        i32::MIN,
        accuraterip::REACH as i32 + 1,
        -(accuraterip::REACH as i32 + 1),
    ] {
        let mut drive = SimDrive::new(toc(), disc.clone(), 0, C2);
        let opts = Options {
            offset: bad_offset,
            ..options()
        };
        let err = rip(
            &mut drive,
            &toc(),
            opts,
            &Known::default(),
            &mut |_| None,
            &mut Quiet,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::Drive(Fault::Refused(_))),
            "offset {bad_offset} should be refused, got {err:?}"
        );
    }
}

#[test]
fn rip_rejects_excessive_rereads() {
    let disc = disc();
    for bad_rereads in [MAX_REREADS + 1, 1_000, u32::MAX] {
        let mut drive = SimDrive::new(toc(), disc.clone(), 0, C2);
        let opts = Options {
            offset: 0,
            rereads: bad_rereads,
            ..options()
        };
        let err = rip(
            &mut drive,
            &toc(),
            opts,
            &Known::default(),
            &mut |_| None,
            &mut Quiet,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::Drive(Fault::Refused(_))),
            "rereads {bad_rereads} should be refused, got {err:?}"
        );
    }

    // `MAX_REREADS` itself is accepted.
    let mut ok_drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    let ok_opts = Options {
        rereads: MAX_REREADS,
        ..options()
    };
    let ok_rip = rip(
        &mut ok_drive,
        &toc(),
        ok_opts,
        &accurate(&disc),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(ok_rip.sure());
}

#[test]
fn test_and_copy_requires_readable_pcm_on_both_passes_for_tracks_and_htoa() {
    /// Fails `target` on either Pass 1 (`fail_pass == 1`) or Pass 2
    /// (`fail_pass == 2`) while succeeding cleanly on the other passes.
    struct FailOnePass {
        inner: SimDrive,
        target: u32,
        fail_pass: u32,
        seen: u32,
    }
    impl Drive for FailOnePass {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            if sector <= self.target && self.target < sector + count {
                if count > 1 {
                    return Err(Fault::Unreadable);
                }
                self.seen += 1;
                if self.seen == self.fail_pass {
                    return Err(Fault::Unreadable);
                }
            }
            self.inner.read(sector, count, extras)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.inner.reopen()
        }
        fn wait(&mut self) {}
    }

    // Make sector 700 (inside Track 2) pure silence so an unreadable pass
    // leaves identical zeros in the unpopulated spool if unchecked!
    let mut silent_disc = disc();
    silent_disc[700 * SECTOR_SAMPLES..701 * SECTOR_SAMPLES].fill(0);
    let tc_opts = Options {
        offset: 0,
        cache: 50,
        mode: RipMode::TestAndCopy,
        ..options()
    };

    // (a) Silent sector 700 readable on Pass 1, unreadable on Pass 2.
    let mut inner_a = SimDrive::new(toc(), silent_disc.clone(), 0, C2);
    inner_a.cache = 50;
    let mut drive_a = FailOnePass {
        inner: inner_a,
        target: 700,
        fail_pass: 2,
        seen: 0,
    };
    let rip_a = rip(
        &mut drive_a,
        &toc(),
        tc_opts.clone(),
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(rip_a.tracks[1].test_copy_inconclusive);
    assert!(!rip_a.tracks[1].test_copy_verified);
    assert_eq!(rip_a.tracks[1].test_crc, None);
    assert_eq!(rip_a.tracks[1].copy_crc, None);
    assert!(rip_a.tracks[0].test_copy_verified);
    assert!(rip_a.tracks[2].test_copy_verified);

    // (b) Silent sector 700 unreadable on Pass 1, readable on Pass 2.
    let mut inner_b = SimDrive::new(toc(), silent_disc, 0, C2);
    inner_b.cache = 50;
    let mut drive_b = FailOnePass {
        inner: inner_b,
        target: 700,
        fail_pass: 1,
        seen: 0,
    };
    let rip_b = rip(
        &mut drive_b,
        &toc(),
        tc_opts.clone(),
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(rip_b.tracks[1].test_copy_inconclusive);
    assert!(!rip_b.tracks[1].test_copy_verified);
    assert_eq!(rip_b.tracks[1].test_crc, None);
    assert_eq!(rip_b.tracks[1].copy_crc, None);

    // (c) HTOA sector 80 readable on Pass 1, unreadable on Pass 2.
    let mut htoa_entries = toc().entries;
    htoa_entries[0].start = 300;
    let htoa_toc = DiscToc::checked(htoa_entries, LEAD_OUT).unwrap();
    let mut inner_c = SimDrive::new(htoa_toc.clone(), disc(), 0, C2);
    inner_c.cache = 50;
    let mut drive_c = FailOnePass {
        inner: inner_c,
        target: 80,
        fail_pass: 2,
        seen: 0,
    };
    let rip_c = rip(
        &mut drive_c,
        &htoa_toc,
        tc_opts,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    let htoa = rip_c.htoa.as_ref().expect("HTOA report expected");
    assert!(htoa.test_copy_inconclusive);
    assert!(!htoa.test_copy_verified);
    assert_eq!(htoa.test_crc, None);
    assert_eq!(htoa.copy_crc, None);
}

#[test]
fn oversized_cache_test_and_copy_with_arv1_only_keeps_middle_track_doubtful() {
    let disc = disc();
    let v1_entry = |n: usize| {
        let slice = track(&disc, n);
        let mut summing = Summing::new(
            slice.len(),
            Place {
                first: n == 0,
                last: n == 2,
            },
        );
        summing.feed(slice);
        accuraterip::Entry {
            confidence: 12,
            sum: summing.sums().v1,
            probe: 0,
        }
    };
    let arv1_only = Known {
        pressings: vec![Pressing {
            tracks: (0..3).map(v1_entry).collect(),
        }],
        entries: Vec::new(),
    };

    let mut drive = SimDrive::new(toc(), disc, 0, C2);
    drive.cache = 2500;
    let opts = Options {
        offset: 0,
        cache: 2500,
        mode: RipMode::TestAndCopy,
        ..options()
    };
    let rip = rip(
        &mut drive,
        &toc(),
        opts,
        &arv1_only,
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(!rip.cache_defeated);
    let mid = &rip.tracks[1];
    assert!(mid.proof.v1_only());
    assert!(mid.doubtful > 0);
    assert!(!mid.sure());
    assert!(mid.test_copy_inconclusive);
    assert!(!mid.test_copy_verified);
}

#[test]
fn checkpoint_rejects_out_of_bounds_vouched_intervals_empty_tracks_and_htoa_mismatch() {
    use std::io::{Seek, SeekFrom};

    let disc = disc();
    let known = accurate(&disc);
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Dead(900..903)];
    let mut held = run(&mut drive, &known).unwrap();

    let mut spool_copy = tempfile::tempfile().unwrap();
    held.spool.copy_to_file(&mut spool_copy).unwrap();
    let valid_bytes = held.export_checkpoint().unwrap();

    let clone_spool = |src: &mut File| -> File {
        let mut dst = tempfile::tempfile().unwrap();
        src.seek(SeekFrom::Start(0)).unwrap();
        std::io::copy(src, &mut dst).unwrap();
        dst.seek(SeekFrom::Start(0)).unwrap();
        dst
    };

    // (a) `ar_samples = 0..i64::MAX` -> rejected.
    let mut json_ar: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
    json_ar["kept"]["vouched"][0]["ar_samples"] = serde_json::json!({"start": 0, "end": i64::MAX});
    let bad_ar = serde_json::to_vec(&json_ar).unwrap();
    assert!(Rip::from_checkpoint(clone_spool(&mut spool_copy), &bad_ar).is_err());

    // (b) Negative start in `strong_samples` -> rejected.
    let mut json_strong: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
    json_strong["kept"]["vouched"][0]["strong_samples"] =
        serde_json::json!([{"start": -1, "end": 100}]);
    let bad_strong = serde_json::to_vec(&json_strong).unwrap();
    assert!(Rip::from_checkpoint(clone_spool(&mut spool_copy), &bad_strong).is_err());

    // (c) Empty `tracks` -> rejected.
    let mut json_empty_tracks: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
    json_empty_tracks["tracks"] = serde_json::json!([]);
    let bad_empty = serde_json::to_vec(&json_empty_tracks).unwrap();
    assert!(Rip::from_checkpoint(clone_spool(&mut spool_copy), &bad_empty).is_err());

    // (d) Subset of tracks not matching `options.selected_tracks` -> rejected.
    let mut json_short_tracks: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
    json_short_tracks["tracks"].as_array_mut().unwrap().pop();
    let bad_short = serde_json::to_vec(&json_short_tracks).unwrap();
    assert!(Rip::from_checkpoint(clone_spool(&mut spool_copy), &bad_short).is_err());

    // (e) Excessive `options.rereads` -> rejected.
    let mut json_rereads: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
    json_rereads["options"]["rereads"] = serde_json::json!(MAX_REREADS + 1);
    let bad_rereads = serde_json::to_vec(&json_rereads).unwrap();
    assert!(Rip::from_checkpoint(clone_spool(&mut spool_copy), &bad_rereads).is_err());

    // (f) Omitting `htoa` when HTOA audio is present -> rejected.
    let mut htoa_entries = toc().entries;
    htoa_entries[0].start = 300;
    let htoa_toc = DiscToc::checked(htoa_entries, LEAD_OUT).unwrap();
    let mut htoa_drive = SimDrive::new(htoa_toc.clone(), disc, OFFSET, C2);
    let mut htoa_rip = rip(
        &mut htoa_drive,
        &htoa_toc,
        options(),
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(htoa_rip.htoa.is_some());
    let mut htoa_spool = tempfile::tempfile().unwrap();
    htoa_rip.spool.copy_to_file(&mut htoa_spool).unwrap();
    let htoa_bytes = htoa_rip.export_checkpoint().unwrap();
    assert!(Rip::from_checkpoint(clone_spool(&mut htoa_spool), &htoa_bytes).is_ok());

    let mut json_no_htoa: serde_json::Value = serde_json::from_slice(&htoa_bytes).unwrap();
    json_no_htoa["htoa"] = serde_json::Value::Null;
    json_no_htoa["hidden"] = serde_json::Value::Null;
    let bad_no_htoa = serde_json::to_vec(&json_no_htoa).unwrap();
    assert!(Rip::from_checkpoint(clone_spool(&mut htoa_spool), &bad_no_htoa).is_err());
}

#[test]
fn c2_flag_with_identical_pcm_does_not_mark_had_disagreement() {
    /// Returns identical clean PCM on every read of sector 700, but flags C2
    /// on Pass 2 only.
    struct C2OnlyOnPass2 {
        inner: SimDrive,
        sector700_reads: u32,
    }
    impl Drive for C2OnlyOnPass2 {
        fn model(&self) -> &crate::drive::Model {
            self.inner.model()
        }
        fn extras(&self) -> Extras {
            self.inner.extras()
        }
        fn toc(&mut self) -> Result<DiscToc, Fault> {
            self.inner.toc()
        }
        fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
            let mut block = self.inner.read(sector, count, extras)?;
            if sector <= 700 && 700 < sector + count {
                self.sector700_reads += 1;
                if self.sector700_reads == 2 && extras.c2 {
                    let start = (700 - sector) as usize * extras.sector_bytes();
                    block.bytes[start + crate::toc::SECTOR_BYTES] |= 0x80;
                }
            }
            Ok(block)
        }
        fn set_speed(&mut self, times: Option<u16>) {
            self.inner.set_speed(times);
        }
        fn reopen(&mut self) -> Result<(), Fault> {
            self.inner.reopen()
        }
        fn wait(&mut self) {}
    }

    let disc = disc();
    let mut inner = SimDrive::new(toc(), disc, 0, C2);
    inner.cache = 50;
    let mut drive = C2OnlyOnPass2 {
        inner,
        sector700_reads: 0,
    };
    let opts = Options {
        offset: 0,
        cache: 50,
        rereads: 0,
        ..options()
    };
    let rip = rip(
        &mut drive,
        &toc(),
        opts,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(rip.kept.evidence[700].had_error);
    assert!(!rip.kept.evidence[700].had_disagreement);
}

#[test]
fn again_rejects_swapped_alternate_pressing_with_identical_toc() {
    let disc = disc();
    let known = accurate(&disc);
    let mut drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    drive.damage = vec![Damage::Dead(900..903)];
    let held = run(&mut drive, &known).unwrap();
    assert!(held.tracks[0].sure());
    assert!(!held.tracks[1].sure());
    assert!(held.tracks[2].sure());

    // Swap to a different pressing with the exact same TOC before `again()`.
    let mut alt_drive = SimDrive::new(toc(), noise(0xBEEF_CAFE, disc.len()), OFFSET, C2);
    let err = again(&mut alt_drive, held, &known, &mut |_| None, &mut Quiet).unwrap_err();
    assert!(matches!(err, Error::Drive(Fault::AnotherDisc)));
}

#[test]
fn test_and_copy_marks_unreachable_edge_samples_inconclusive() {
    let disc = disc();

    // Positive offset without lead-out overread leaves Track 3's final 6
    // samples zero-filled on both passes -> Track 3 MUST be inconclusive.
    let mut pos_drive = SimDrive::new(toc(), disc.clone(), OFFSET, C2);
    pos_drive.cache = 50;
    let pos_opts = Options {
        mode: RipMode::TestAndCopy,
        ..options()
    };
    let pos_rip = rip(
        &mut pos_drive,
        &toc(),
        pos_opts,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(pos_rip.tracks[0].test_copy_verified);
    assert!(pos_rip.tracks[1].test_copy_verified);
    assert!(pos_rip.tracks[2].test_copy_inconclusive);
    assert!(!pos_rip.tracks[2].test_copy_verified);
    assert_eq!(pos_rip.tracks[2].test_crc, None);
    assert_eq!(pos_rip.tracks[2].copy_crc, None);

    // Negative offset without lead-in overread leaves Track 1's first 6
    // samples zero-filled on both passes -> Track 1 MUST be inconclusive.
    let mut neg_drive = SimDrive::new(toc(), disc.clone(), -OFFSET, C2);
    neg_drive.cache = 50;
    let neg_opts = Options {
        offset: -OFFSET,
        mode: RipMode::TestAndCopy,
        ..options()
    };
    let neg_rip = rip(
        &mut neg_drive,
        &toc(),
        neg_opts.clone(),
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    assert!(neg_rip.tracks[0].test_copy_inconclusive);
    assert!(!neg_rip.tracks[0].test_copy_verified);
    assert_eq!(neg_rip.tracks[0].test_crc, None);
    assert_eq!(neg_rip.tracks[0].copy_crc, None);
    assert!(neg_rip.tracks[1].test_copy_verified);
    assert!(neg_rip.tracks[2].test_copy_verified);

    // Same for HTOA when negative offset cannot overread lead-in sector -1.
    let mut htoa_entries = toc().entries;
    htoa_entries[0].start = 300;
    let htoa_toc = DiscToc::checked(htoa_entries, LEAD_OUT).unwrap();
    let mut htoa_drive = SimDrive::new(htoa_toc.clone(), disc, -OFFSET, C2);
    htoa_drive.cache = 50;
    let htoa_rip = rip(
        &mut htoa_drive,
        &htoa_toc,
        neg_opts,
        &Known::default(),
        &mut |_| None,
        &mut Quiet,
    )
    .unwrap();
    let htoa = htoa_rip.htoa.as_ref().expect("HTOA report expected");
    assert!(htoa.test_copy_inconclusive);
    assert!(!htoa.test_copy_verified);
    assert_eq!(htoa.test_crc, None);
    assert_eq!(htoa.copy_crc, None);
    assert!(htoa_rip.tracks[0].test_copy_verified);
}
