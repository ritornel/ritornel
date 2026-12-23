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
        copy_permitted: false,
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
    let mut other = SimDrive::new(toc(), noise(3, disc.len()), OFFSET, C2);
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
fn damage_in_what_is_hidden_is_track_ones() {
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
    let sure: Vec<bool> = rip.tracks.iter().map(Track::sure).collect();
    assert_eq!(sure, [false, true, true]);

    drive.damage.clear();
    let rip = again(&mut drive, rip, &known, &mut |_| None, &mut Quiet).unwrap();
    assert!(rip.tracks.iter().all(Track::sure));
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
