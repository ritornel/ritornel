//! Reading a whole disc and being sure of it.
//!
//! The disc is read once, fast, with the drive's error pointers and the
//! subchannel beside the audio. A track whose checksum other people's rips
//! share is done: nothing read twice proves as much. Only what is left is
//! worked on, each step costing more than the one before:
//!
//! 1. A track no database knows is read again whole, and each sector that
//!    comes back the same with no error flagged is settled.
//! 2. A sector that did not is read again and again, slower as it goes on,
//!    until enough readings agree on every sample (see [`crate::settle`]).
//! 3. A track still in doubt is put right from CTDB's parity, if it has any.
//!
//! The few samples at each end of the disc that no database covers are always
//! read twice.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::ops::Range;

use crate::accuraterip::{self, Match, Place, Pressing, Sums};
use crate::ctdb::{self, Checking, Checks};
use crate::drive::{Block, C2_BYTES, Drive, Extras, Fault, Sector};
use crate::gf::Field;
use crate::settle::{Outcome, Reading, settle};
use crate::spool::Spool;
use crate::subcode::Notes;
use crate::toc::{DiscToc, Entry, SECTOR_SAMPLES};

/// The most bytes asked for at a time.
const CHUNK_BYTES: u32 = ritornel_cdrom::MOST_BYTES;
/// Times a drive may go away over the same sectors before they are taken for
/// what drives it away.
const LOSSES: u32 = 3;
/// Sectors read before the one that matters, so that the drive is on course.
const RUN_UP: u32 = 3;
/// Sectors stepped through on the way past the end of the disc.
const STEPS: u32 = 10;
/// What fewer rips than this say is not trusted against the disc in hand: not
/// to repair it from, nor to call a track wrong.
const TRUSTED: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Samples the drive reads late.
    pub offset: i32,
    /// Sectors the drive may hold in its cache: what must be read elsewhere
    /// before a sector is truly read again.
    pub cache: u32,
    /// The most times a sector is read again.
    pub rereads: u32,
    /// Readings that must agree when the drive flags its errors, and when it
    /// does not.
    pub agree: usize,
    pub agree_blind: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            offset: 0,
            // 4 MiB, more than nearly any drive has.
            cache: 1800,
            rereads: 40,
            agree: 3,
            agree_blind: 5,
        }
    }
}

/// What the databases know of the disc.
#[derive(Debug, Clone, Default)]
pub struct Known {
    pub pressings: Vec<Pressing>,
    pub entries: Vec<ctdb::Entry>,
}

/// Where one sector stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Unread,
    /// Read once.
    Read,
    /// The drive flagged it or could not read it, or two readings differ.
    Suspect,
    /// Enough readings agree.
    Settled,
    /// In a track whose checksum a database holds.
    Proven,
    /// Put right from parity.
    Repaired,
    /// Still in doubt after everything.
    Doubtful,
}

/// What is being done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Reading,
    ReadingAgain,
    Settling,
    Repairing,
}

#[derive(Debug)]
pub enum Event<'a> {
    Phase(Phase),
    /// Sectors from this one on now stand so.
    Sectors(u32, &'a [State]),
    /// A track's checksum is in a database.
    Proven(u8, Proof),
    /// The drive went away and is being waited for, or is back.
    Away(bool),
}

/// Told what happens; answers whether to go on.
pub trait Watch {
    fn on(&mut self, event: Event<'_>) -> bool;
}

/// What vouches for a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Proof {
    pub accurate_rip: Option<Match>,
    /// How many rips in CTDB have the same checksum.
    pub ctdb: u32,
}

impl Proof {
    pub fn found(&self) -> bool {
        self.accurate_rip.is_some() || self.ctdb > 0
    }
}

#[derive(Debug, Clone)]
pub struct Track {
    pub entry: Entry,
    /// The sector after its last.
    pub end: u32,
    pub sums: Sums,
    /// CRC-32 of its audio, whole.
    pub crc: u32,
    /// The loudest sample, as a share of the loudest there can be.
    pub peak: f32,
    pub proof: Proof,
    /// Whether rips that are the same elsewhere on the disc differ in this
    /// track: a sign of an error that comes back the same every time.
    pub odd_one_out: bool,
    /// Sectors that took more than one reading to settle, those settled
    /// sample by sample among them, and those still in doubt. Track 1 answers
    /// for what is hidden before it.
    pub reread: u32,
    pub voted: u32,
    pub doubtful: u32,
    /// Samples put right from parity.
    pub repaired: u32,
    /// Where the gap before it begins.
    pub gap: Option<u32>,
    pub indexes: Vec<(u8, u32)>,
    pub isrc: Option<String>,
    pub pre_emphasis: bool,
}

impl Track {
    /// Whether every sample is vouched for, and nothing speaks against it. A
    /// database's word covers only part of the disc's first and last track.
    pub fn sure(&self) -> bool {
        self.doubtful == 0 && (self.proof.found() || !self.odd_one_out)
    }
}

#[derive(Debug)]
pub struct Rip {
    pub toc: DiscToc,
    pub options: Options,
    pub extras: Extras,
    pub tracks: Vec<Track>,
    /// Sectors before track 1 that hold something other than silence.
    pub hidden: Option<Range<u32>>,
    pub barcode: Option<String>,
    /// CRC-32 of the disc, as CTDB takes it.
    pub disc_crc: u32,
    /// The CTDB entry whose parity put it right.
    pub repaired_from: Option<String>,
    /// Samples at the ends of the disc that the drive could not reach.
    pub beyond_reach: u32,
    pub times_away: u32,
    pub first_sector: u32,
    pub states: Vec<State>,
    pub spool: Spool,
    kept: Kept,
}

impl Rip {
    /// Another of the same, to go back to if reading on goes wrong.
    pub fn copy(&mut self) -> io::Result<Self> {
        Ok(Self {
            toc: self.toc.clone(),
            options: self.options,
            extras: self.extras,
            tracks: self.tracks.clone(),
            hidden: self.hidden.clone(),
            barcode: self.barcode.clone(),
            disc_crc: self.disc_crc,
            repaired_from: self.repaired_from.clone(),
            beyond_reach: self.beyond_reach,
            times_away: self.times_away,
            first_sector: self.first_sector,
            states: self.states.clone(),
            spool: self.spool.copy()?,
            kept: self.kept.clone(),
        })
    }
}

/// What a rip keeps of its making, to go on from.
#[derive(Debug, Clone, Default)]
struct Kept {
    /// A checksum of each sector as it was first read.
    prints: Vec<u32>,
    /// How many readings each sector that needed more than two took.
    rereads: BTreeMap<u32, u32>,
    voted: Vec<u32>,
    notes: Notes,
    /// What a database says of each track, where it knows it.
    vouched: Vec<Option<Vouched>>,
    /// The samples put right.
    repairs: Vec<i64>,
}

/// A database's word for a track.
#[derive(Debug, Clone)]
struct Vouched {
    proof: Proof,
    /// The samples its sum covers, and so vouches for.
    samples: Range<i64>,
    /// The sums as they were found.
    sums: Sums,
    crc: u32,
}

#[derive(Debug)]
pub enum Error {
    Drive(Fault),
    NoAudio,
    Stopped,
    File(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Drive(fault) => fault.fmt(f),
            Self::NoAudio => write!(f, "the disc holds no audio"),
            Self::Stopped => write!(f, "stopped"),
            Self::File(error) => write!(f, "cannot keep the disc's audio: {error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::File(error)
    }
}

/// Fetches the parity of an entry.
pub type FetchParity<'a> = dyn FnMut(&ctdb::Entry) -> Option<Vec<u8>> + 'a;

/// Reads the whole of the disc with this table of contents.
pub fn rip(
    drive: &mut dyn Drive,
    toc: &DiscToc,
    options: Options,
    known: &Known,
    parity: &mut FetchParity<'_>,
    watch: &mut dyn Watch,
) -> Result<Rip, Error> {
    if drive.toc().map_err(Error::Drive)? != *toc {
        return Err(Error::Drive(Fault::AnotherDisc));
    }
    let audio = toc.audio();
    let (Some((first, _)), Some((_, end))) = (audio.first(), audio.last()) else {
        return Err(Error::NoAudio);
    };
    // What comes before track 1 is read too, unless it is a data track.
    let start = if toc.hidden_sectors() > 0 {
        0
    } else {
        first.start
    };
    let sector = SECTOR_SAMPLES as i32;
    let from = start.saturating_add_signed(options.offset.div_euclid(sector));
    let to = end.saturating_add_signed((options.offset + sector - 1).div_euclid(sector));
    let extras = drive.extras();
    let mut ripper = Ripper {
        drive,
        options,
        known,
        watch,
        extras,
        spool: Spool::new(from..to, options.offset)?,
        states: vec![State::Unread; (to - from) as usize],
        from,
        to,
        end: *end,
        readings: BTreeMap::new(),
        kept: Kept {
            prints: vec![0; (to - from) as usize],
            vouched: vec![None; audio.len()],
            ..Kept::default()
        },
        audio,
        toc: toc.clone(),
        field: Field::default(),
        repaired_from: None,
        beyond_reach: early(from, options.offset),
        times_away: 0,
        read_at: vec![0; (to - from) as usize],
        loads: 0,
        filler: from,
    };
    ripper.read_once(ripper.from..ripper.to)?;
    ripper.go_on(parity)
}

/// Samples that a drive which reads early would have to start before the disc
/// does to give.
fn early(from: u32, offset: i32) -> u32 {
    (-(i64::from(from) * SECTOR_SAMPLES as i64 + i64::from(offset))).max(0) as u32
}

/// Reads again the tracks of a rip that are not sure, such as once the disc
/// has been cleaned.
pub fn again(
    drive: &mut dyn Drive,
    rip: Rip,
    known: &Known,
    parity: &mut FetchParity<'_>,
    watch: &mut dyn Watch,
) -> Result<Rip, Error> {
    if drive.toc().map_err(Error::Drive)? != rip.toc {
        return Err(Error::Drive(Fault::AnotherDisc));
    }
    let unsure: Vec<usize> = (0..rip.tracks.len())
        .filter(|at| rip.tracks.get(*at).is_some_and(|track| !track.sure()))
        .collect();
    let audio = rip.toc.audio();
    let mut ripper = Ripper {
        drive,
        options: rip.options,
        known,
        watch,
        extras: rip.extras,
        from: rip.first_sector,
        to: rip.first_sector + rip.states.len() as u32,
        end: audio.last().map_or(0, |(_, end)| *end),
        spool: rip.spool,
        readings: BTreeMap::new(),
        audio,
        toc: rip.toc,
        field: Field::default(),
        kept: rip.kept,
        repaired_from: rip.repaired_from,
        beyond_reach: rip.beyond_reach,
        times_away: rip.times_away,
        read_at: vec![0; rip.states.len()],
        loads: 0,
        filler: rip.first_sector,
        states: rip.states,
    };
    for track in unsure {
        let mut samples = ripper.samples_of(track);
        if track == 0 && rip.hidden.is_some() {
            samples.start = 0;
        }
        if track + 1 == ripper.audio.len() {
            ripper.beyond_reach = early(ripper.from, ripper.options.offset);
        }
        let sectors = ripper.spool.sectors_of(samples);
        ripper.forget(sectors.clone())?;
        ripper
            .kept
            .rereads
            .retain(|sector, _| !sectors.contains(sector));
        ripper.kept.voted.retain(|sector| !sectors.contains(sector));
        ripper.mark(sectors.clone(), State::Unread)?;
        ripper.read_once(sectors)?;
    }
    ripper.check_unproven((0..ripper.audio.len()).collect())?;
    ripper.go_on(parity)
}

/// What is done with each sector read, or that could not be.
type Take<'a, R> = dyn FnMut(&mut R, u32, Option<Sector<'_>>) -> Result<(), Error> + 'a;

struct Ripper<'a> {
    drive: &'a mut dyn Drive,
    options: Options,
    known: &'a Known,
    watch: &'a mut dyn Watch,
    toc: DiscToc,
    audio: Vec<(Entry, u32)>,
    extras: Extras,
    spool: Spool,
    /// The sectors read, `from..to`, and where the audio ends.
    from: u32,
    to: u32,
    end: u32,
    states: Vec<State>,
    /// Every reading of each sector not settled yet.
    readings: BTreeMap<u32, Vec<Reading>>,
    kept: Kept,
    field: Field,
    repaired_from: Option<String>,
    beyond_reach: u32,
    times_away: u32,
    /// How many sectors the drive has read into its cache, and how many it
    /// had when it last gave each sector. 0 is one it never gave.
    loads: u64,
    read_at: Vec<u64>,
    /// The next sector to read only to turn the cache over.
    filler: u32,
}

impl Ripper<'_> {
    fn tell(&mut self, event: Event<'_>) -> Result<(), Error> {
        if self.watch.on(event) {
            Ok(())
        } else {
            Err(Error::Stopped)
        }
    }

    fn at(&self, sector: u32) -> usize {
        (sector - self.from) as usize
    }

    fn state(&self, sector: u32) -> State {
        self.states
            .get(self.at(sector))
            .copied()
            .unwrap_or(State::Unread)
    }

    fn mark(&mut self, sectors: Range<u32>, state: State) -> Result<(), Error> {
        let range = self.at(sectors.start)..self.at(sectors.end);
        if let Some(states) = self.states.get_mut(range) {
            states.fill(state);
        }
        self.show(sectors)
    }

    /// Tells how these sectors stand.
    fn show(&mut self, sectors: Range<u32>) -> Result<(), Error> {
        let range = self.at(sectors.start)..self.at(sectors.end);
        let states = self.states.get(range).unwrap_or_default().to_vec();
        self.tell(Event::Sectors(sectors.start, &states))
    }

    /// Reads some sectors, waiting for the drive if it goes away. `None` if
    /// they cannot be read.
    fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Option<Block>, Error> {
        for lost in 0.. {
            match self.drive.read(sector, count, extras) {
                Ok(block) => {
                    for sector in sector..sector + count {
                        // One it still held pushes no other out.
                        self.loads += u64::from(!self.held(sector));
                        let (at, loads) = (self.at(sector), self.loads);
                        if let Some(last) = self.read_at.get_mut(at) {
                            *last = loads;
                        }
                    }
                    return Ok(Some(block));
                }
                Err(Fault::Unreadable) => return Ok(None),
                Err(Fault::Gone) => {
                    self.wait_for_drive()?;
                    // Some damage makes a drive start itself again each time.
                    if lost >= LOSSES {
                        return Ok(None);
                    }
                }
                Err(fault) => return Err(Error::Drive(fault)),
            }
        }
        Ok(None)
    }

    /// Whether the drive can still hold a sector in its cache.
    fn held(&self, sector: u32) -> bool {
        let last = self.read_at.get(self.at(sector)).copied().unwrap_or(0);
        last > 0 && self.loads - last < u64::from(self.options.cache)
    }

    /// Makes sure of the disc after a while in which nothing was read, when
    /// another could have been put in unnoticed.
    fn same_disc(&mut self) -> Result<(), Error> {
        if self.drive.toc().ok().as_ref() == Some(&self.toc) {
            return Ok(());
        }
        self.wait_for_drive()
    }

    /// Waits until the drive is back with the disc, or the rip is stopped:
    /// nothing read so far is lost by waiting.
    fn wait_for_drive(&mut self) -> Result<(), Error> {
        self.times_away += 1;
        self.tell(Event::Away(true))?;
        while self.drive.reopen().is_err() || self.drive.toc().ok().as_ref() != Some(&self.toc) {
            self.drive.wait();
            self.tell(Event::Away(true))?;
        }
        self.tell(Event::Away(false))
    }

    /// Reads some sectors and hands each over, or `None` for one that cannot
    /// be read: a stretch that fails is read again sector by sector.
    fn each_sector(
        &mut self,
        sectors: Range<u32>,
        extras: Extras,
        take: &mut Take<'_, Self>,
    ) -> Result<(), Error> {
        let count = sectors.len() as u32;
        if sectors.start >= self.end {
            // A drive may refuse to go straight past the end of the disc, and
            // yet read on over it when it comes up to it one sector at a time.
            for sector in self.end.saturating_sub(STEPS).max(self.from)..self.end {
                self.read(sector, 1, extras)?;
            }
        }
        if let Some(block) = self.read(sectors.start, count, extras)? {
            for (sector, read) in sectors.zip(block.sectors()) {
                take(self, sector, Some(read))?;
            }
        } else if count == 1 {
            take(self, sectors.start, None)?;
        } else {
            for sector in sectors {
                self.each_sector(sector..sector + 1, extras, take)?;
            }
        }
        Ok(())
    }

    /// What to ask for beside the audio: past the end of the disc, nothing.
    fn extras_at(&self, sector: u32, subcode: bool) -> Extras {
        if sector < self.end {
            Extras {
                subcode: subcode && self.extras.subcode,
                ..self.extras
            }
        } else {
            Extras::default()
        }
    }

    /// Sectors gathered into stretches to read at once, none of which runs
    /// over the end of the disc.
    fn stretches(&self, sectors: &[u32], gap: u32, most: u32) -> Vec<Range<u32>> {
        let (within, past): (Vec<u32>, Vec<u32>) = sectors.iter().partition(|s| **s < self.end);
        let mut stretches = runs(&within, gap, most);
        stretches.extend(runs(&past, gap, most));
        stretches
    }

    /// Everything after the first reading.
    fn go_on(mut self, parity: &mut FetchParity<'_>) -> Result<Rip, Error> {
        self.look_for_other_pressings()?;
        self.read_again()?;
        self.settle_suspects()?;
        self.repair(parity)?;
        self.finish()
    }

    /// The first reading of some sectors.
    fn read_once(&mut self, sectors: Range<u32>) -> Result<(), Error> {
        self.tell(Event::Phase(Phase::Reading))?;
        self.drive.set_speed(None);
        let mut at = sectors.start;
        let mut checked = (0..self.audio.len())
            .find(|track| self.spool.sectors_of(self.samples_of(*track)).end > at)
            .unwrap_or(self.audio.len());
        while at < sectors.end {
            // The last sector may be the lead-out's, which is asked for alone.
            let limit = if at < self.end {
                self.end.min(sectors.end)
            } else {
                sectors.end
            };
            let extras = self.extras_at(at, true);
            let next = (at + chunk(extras)).min(limit);
            self.each_sector(at..next, extras, &mut |rip, sector, read| {
                rip.take_first(sector, read)
            })?;
            self.show(at..next)?;
            at = next;
            // Each track is checked as soon as the last of it is in.
            while let Some((_, end)) = self.audio.get(checked).copied() {
                let last = i64::from(end) * SECTOR_SAMPLES as i64;
                if self.spool.sectors_of(last - 1..last).end > at && at < self.to {
                    break;
                }
                self.check(checked, 0)?;
                checked += 1;
            }
        }
        Ok(())
    }

    fn take_first(&mut self, sector: u32, read: Option<Sector<'_>>) -> Result<(), Error> {
        let at = self.at(sector);
        let state = match read {
            Some(read) => {
                self.spool.write(sector, read.audio)?;
                if let Some(print) = self.kept.prints.get_mut(at) {
                    *print = crc32fast::hash(read.audio);
                }
                if let Some(subcode) = read.subcode {
                    self.kept.notes.note(sector, subcode);
                }
                if read.flagged() {
                    self.keep(sector, read);
                    State::Suspect
                } else {
                    State::Read
                }
            }
            // Past the end of the disc there is only what the offset asks
            // for: a few samples, nearly always silent.
            None if sector >= self.end => {
                let last = i64::from(self.end) * SECTOR_SAMPLES as i64;
                self.beyond_reach += (last - self.spool.sample_of(sector)).max(0) as u32;
                State::Settled
            }
            None => {
                self.readings.entry(sector).or_default();
                State::Suspect
            }
        };
        if let Some(slot) = self.states.get_mut(at) {
            *slot = state;
        }
        Ok(())
    }

    fn keep(&mut self, sector: u32, read: Sector<'_>) {
        self.readings.entry(sector).or_default().push(Reading {
            audio: read.audio.to_vec(),
            c2: read.c2.map(<[u8]>::to_vec),
        });
    }

    fn samples_of(&self, track: usize) -> Range<i64> {
        self.audio.get(track).map_or(0..0, |(entry, end)| {
            i64::from(entry.start) * SECTOR_SAMPLES as i64..i64::from(*end) * SECTOR_SAMPLES as i64
        })
    }

    /// The part of the disc that CTDB's sums and parity cover.
    fn covered(&self) -> Range<i64> {
        let start = self.samples_of(0).start;
        let end = self.samples_of(self.audio.len() - 1).end;
        let covered = ctdb::covered((end - start) as usize);
        start + covered.start as i64..start + covered.end as i64
    }

    /// The part of a track that is in it.
    fn covered_of(&self, track: usize) -> Range<i64> {
        let (samples, covered) = (self.samples_of(track), self.covered());
        let start = samples.start.max(covered.start).min(samples.end);
        start..samples.end.min(covered.end).max(start)
    }

    fn place(&self, track: usize) -> Place {
        Place {
            first: track == 0,
            last: track + 1 == self.audio.len(),
        }
    }

    /// Both databases' sums of a track, taken this many samples later.
    fn sum(&mut self, track: usize, shift: i32) -> Result<(Sums, u32), Error> {
        let samples = self.samples_of(track);
        let place = self.place(track);
        let length = (samples.end - samples.start) as usize;
        let mut accurate = accuraterip::Summing::new(length, place);
        let mut crc = crc32fast::Hasher::new();
        let covered = self.covered_of(track);
        let kept = (covered.start - samples.start) as usize..(covered.end - samples.start) as usize;
        let mut at = 0;
        while at < length {
            let count = (1 << 18).min(length - at);
            let piece = self
                .spool
                .samples(samples.start + at as i64 + i64::from(shift), count)?;
            accurate.feed(&piece);
            let from = kept.start.saturating_sub(at).min(count);
            let to = kept.end.saturating_sub(at).min(count);
            crc.update(&bytes(piece.get(from..to).unwrap_or_default()));
            at += count;
        }
        Ok((accurate.sums(), crc.finalize()))
    }

    /// Looks a track up in what the databases gave, taken this many samples
    /// later than its table of contents says.
    fn check(&mut self, track: usize, shift: i32) -> Result<bool, Error> {
        let (sums, crc) = self.sum(track, shift)?;
        let proof = Proof {
            accurate_rip: accuraterip::find(sums, track, shift, &self.known.pressings),
            ctdb: ctdb::confidence(&self.known.entries, track, crc),
        };
        if !proof.found() {
            return Ok(false);
        }
        // AccurateRip's sum covers a little more of the disc than CTDB's.
        let covered = if proof.accurate_rip.is_some() {
            let samples = self.samples_of(track);
            let length = (samples.end - samples.start) as usize;
            let covered = accuraterip::covered(length, self.place(track));
            samples.start + covered.start as i64..samples.start + covered.end as i64
        } else {
            self.covered_of(track)
        };
        let samples = covered.start + i64::from(shift)..covered.end + i64::from(shift);
        let sectors = self.spool.sectors_of(samples.clone());
        if let Some(vouched) = self.kept.vouched.get_mut(track) {
            *vouched = Some(Vouched {
                proof,
                samples,
                sums,
                crc,
            });
        }
        for sector in sectors.clone() {
            // The sectors at each end are shared with the tracks beside it.
            if self.vouched_for(self.samples_in(sector)) {
                let at = self.at(sector);
                if let Some(state) = self.states.get_mut(at) {
                    *state = State::Proven;
                }
                self.readings.remove(&sector);
            }
        }
        self.show(sectors)?;
        let number = self.audio.get(track).map_or(0, |(entry, _)| entry.number);
        self.tell(Event::Proven(number, proof))?;
        Ok(true)
    }

    fn proven(&self, track: usize) -> bool {
        matches!(self.kept.vouched.get(track), Some(Some(_)))
    }

    /// The samples of a sector as the drive counts them.
    fn samples_in(&self, sector: u32) -> Range<i64> {
        let first = self.spool.sample_of(sector);
        first..first + SECTOR_SAMPLES as i64
    }

    /// Whether the databases' sums cover all of these samples between them.
    fn vouched_for(&self, samples: Range<i64>) -> bool {
        let mut at = samples.start;
        for vouched in self.kept.vouched.iter().flatten() {
            if vouched.samples.start <= at {
                at = at.max(vouched.samples.end);
            }
        }
        at >= samples.end
    }

    /// Whether a sector is in doubt within these samples.
    fn doubts(&self, sector: u32, samples: &Range<i64>) -> bool {
        let own = self.samples_in(sector);
        let shared = own.start.max(samples.start)..own.end.min(samples.end);
        self.readings.contains_key(&sector) && !shared.is_empty() && !self.vouched_for(shared)
    }

    /// Takes back every sum that covers any of these sectors, which are to be
    /// read again: a sector can hold the end of one track and the start of the
    /// next.
    fn forget(&mut self, sectors: Range<u32>) -> Result<(), Error> {
        let samples = self.samples_in(sectors.start).start..self.samples_in(sectors.end).start;
        for track in 0..self.audio.len() {
            let Some(slot) = self.kept.vouched.get_mut(track) else {
                continue;
            };
            let covered = slot.as_ref().map(|vouched| vouched.samples.clone());
            let Some(covered) = covered
                .filter(|covered| covered.start < samples.end && samples.start < covered.end)
            else {
                continue;
            };
            *slot = None;
            self.mark(self.spool.sectors_of(covered), State::Settled)?;
        }
        Ok(())
    }

    /// Whether rips that are the same as this one in another track differ in
    /// this one. A silent track is the same on any disc, and says nothing.
    fn odd_one_out(&self, track: usize) -> bool {
        let same = |of: &dyn Fn(usize, &Vouched) -> bool| {
            self.kept
                .vouched
                .iter()
                .enumerate()
                .any(|(track, vouched)| {
                    vouched.as_ref().is_some_and(|vouched| {
                        (vouched.sums.v1, vouched.sums.v2) != (0, 0) && of(track, vouched)
                    })
                })
        };
        let pressing = self.known.pressings.iter().any(|pressing| {
            let entry = |track: usize| pressing.tracks.get(track);
            entry(track).is_some_and(|entry| u32::from(entry.confidence) >= TRUSTED)
                && same(&|track, vouched| {
                    entry(track).is_some_and(|entry| {
                        entry.confidence > 0
                            && (entry.sum == vouched.sums.v1 || entry.sum == vouched.sums.v2)
                    })
                })
        });
        !self.proven(track)
            && (pressing
                || self.known.entries.iter().any(|entry| {
                    entry.confidence >= TRUSTED
                        && same(&|track, vouched| entry.tracks.get(track) == Some(&vouched.crc))
                }))
    }

    /// Whether the disc is one the databases know with its audio shifted.
    fn look_for_other_pressings(&mut self) -> Result<(), Error> {
        let mut shifts: BTreeMap<i32, u32> = BTreeMap::new();
        for track in 0..self.audio.len() {
            if self.proven(track) {
                continue;
            }
            let samples = self.samples_of(track);
            let reach = accuraterip::REACH as i64;
            // Only what the probe can fall in.
            let count = (samples.end - samples.start + 2 * reach) as usize;
            let count = count.min(451 * SECTOR_SAMPLES + 2 * reach as usize);
            let around = self.spool.samples(samples.start - reach, count)?;
            for shift in accuraterip::shifts(&around, track, &self.known.pressings) {
                *shifts.entry(shift).or_default() += 1;
            }
        }
        shifts.remove(&0);
        // One pressing has one shift. The one most tracks point to is tried
        // first.
        let mut shifts: Vec<(i32, u32)> = shifts.into_iter().collect();
        shifts.sort_by_key(|(shift, tracks)| (std::cmp::Reverse(*tracks), shift.abs()));
        for (shift, _) in shifts.into_iter().take(16) {
            for track in 0..self.audio.len() {
                if !self.proven(track) {
                    self.check(track, shift)?;
                }
            }
        }
        Ok(())
    }

    /// Reads again what nothing vouches for yet.
    fn read_again(&mut self) -> Result<(), Error> {
        // A sector already in doubt waits for the next step.
        let wanted: Vec<u32> = (self.from..self.to)
            .filter(|sector| self.state(*sector) == State::Read)
            .collect();
        if wanted.is_empty() {
            return Ok(());
        }
        self.tell(Event::Phase(Phase::ReadingAgain))?;
        self.same_disc()?;
        for run in self.stretches(&wanted, 0, chunk(self.extras)) {
            if !self.turn_cache_over(&run)? {
                for sector in run.clone() {
                    self.doubt(sector)?;
                }
                self.mark(run, State::Suspect)?;
                continue;
            }
            let extras = self.extras_at(run.start, false);
            self.each_sector(run.clone(), extras, &mut |rip, sector, read| {
                let first = rip.kept.prints.get(rip.at(sector)).copied();
                let same = read.is_some_and(|read| {
                    !read.flagged() && first == Some(crc32fast::hash(read.audio))
                });
                if !same {
                    rip.doubt(sector)?;
                    if let Some(read) = read {
                        rip.keep(sector, read);
                    }
                }
                let at = rip.at(sector);
                if let Some(state) = rip.states.get_mut(at) {
                    *state = if same { State::Settled } else { State::Suspect };
                }
                Ok(())
            })?;
            self.show(run)?;
        }
        Ok(())
    }

    /// Puts the first reading of a sector, good enough for a while, among
    /// those that it takes to settle it.
    fn doubt(&mut self, sector: u32) -> Result<(), Error> {
        let audio = self.spool.read(sector)?;
        let c2 = self.extras.c2.then(|| vec![0; C2_BYTES]);
        self.readings
            .entry(sector)
            .or_default()
            .push(Reading { audio, c2 });
        Ok(())
    }

    /// Has the next read of these sectors come from the disc and not from the
    /// drive's cache, by reading others until it can hold them no longer.
    /// `false` if the disc has too few others.
    fn turn_cache_over(&mut self, sectors: &Range<u32>) -> Result<bool, Error> {
        // A drive reads on past what it is asked for, as far as its cache goes.
        let near = sectors.start.saturating_sub(self.options.cache)..sectors.end + RUN_UP;
        let mut left = self.end - self.from;
        while sectors.clone().any(|sector| self.held(sector)) {
            if left == 0 {
                return Ok(false);
            }
            if self.filler >= self.end {
                self.filler = self.from;
            }
            let next = (self.filler + chunk(Extras::default())).min(self.end);
            let stretch = self.filler..next;
            self.filler = next;
            left = left.saturating_sub(stretch.len() as u32);
            let apart = stretch.end <= near.start || near.end <= stretch.start;
            // Damage takes long to read, and gives nothing.
            if apart && self.readings.range(stretch.clone()).next().is_none() {
                self.read(stretch.start, stretch.len() as u32, Extras::default())?;
            }
        }
        Ok(true)
    }

    /// Reads each suspect sector until its readings settle it.
    fn settle_suspects(&mut self) -> Result<(), Error> {
        if self.readings.is_empty() {
            return Ok(());
        }
        self.tell(Event::Phase(Phase::Settling))?;
        self.same_disc()?;
        let enough = if self.extras.c2 {
            self.options.agree
        } else {
            self.options.agree_blind
        };
        for pass in 0..self.options.rereads {
            // A slower drive often reads better, and a drive that will not
            // slow down is no worse off.
            match pass {
                8 => self.drive.set_speed(Some(8)),
                16 => self.drive.set_speed(Some(4)),
                // Some errors read better fast.
                32 => self.drive.set_speed(None),
                _ => {}
            }
            let wanted: Vec<u32> = self.readings.keys().copied().collect();
            for run in self.stretches(&wanted, 2, chunk(self.extras) - RUN_UP) {
                let extras = self.extras_at(run.start, false);
                // A track may have been proven while others were read.
                if run
                    .clone()
                    .all(|sector| !self.readings.contains_key(&sector))
                {
                    continue;
                }
                if !self.turn_cache_over(&run)? {
                    continue;
                }
                let from = if run.start < self.end {
                    run.start.saturating_sub(RUN_UP).max(self.from)
                } else {
                    run.start
                };
                self.each_sector(from..run.end, extras, &mut |rip, sector, read| {
                    if rip.readings.contains_key(&sector) {
                        *rip.kept.rereads.entry(sector).or_default() += 1;
                        if let Some(read) = read {
                            rip.keep(sector, read);
                        }
                    }
                    Ok(())
                })?;
                for sector in run {
                    self.try_to_settle(sector, enough)?;
                }
            }
            // The databases may already be satisfied, which saves the rest.
            let read = |rip: &Self, track: &usize| {
                let own = rip.spool.sectors_of(rip.samples_of(*track));
                wanted.iter().any(|sector| own.contains(sector))
            };
            let tracks = (0..self.audio.len()).filter(|track| read(self, track));
            self.check_unproven(tracks.collect())?;
            if self.readings.is_empty() {
                break;
            }
        }
        self.drive.set_speed(None);
        // What is left is written as the best that could be made of it.
        for sector in self.readings.keys().copied().collect::<Vec<_>>() {
            self.mark(sector..sector + 1, State::Doubtful)?;
        }
        Ok(())
    }

    fn try_to_settle(&mut self, sector: u32, enough: usize) -> Result<(), Error> {
        let Some(readings) = self.readings.get(&sector).filter(|r| !r.is_empty()) else {
            return Ok(());
        };
        let (audio, settled) = match settle(readings, enough) {
            Outcome::Agreed(audio) => (audio, true),
            Outcome::Voted(audio) => {
                self.kept.voted.push(sector);
                (audio, true)
            }
            Outcome::Doubtful(audio, _) => (audio, false),
        };
        self.spool.write(sector, &audio)?;
        if settled {
            self.readings.remove(&sector);
            self.mark(sector..sector + 1, State::Settled)?;
        }
        Ok(())
    }

    /// Looks up each of these tracks that nothing vouches for, at every shift
    /// another track was found at.
    fn check_unproven(&mut self, tracks: Vec<usize>) -> Result<(), Error> {
        if self.known.pressings.is_empty() && self.known.entries.is_empty() {
            return Ok(());
        }
        let mut shifts = vec![0];
        shifts.extend(
            self.kept
                .vouched
                .iter()
                .flatten()
                .filter_map(|vouched| Some(vouched.proof.accurate_rip?.shift)),
        );
        shifts.sort_unstable();
        shifts.dedup();
        for track in tracks {
            for shift in &shifts {
                if self.proven(track) || self.check(track, *shift)? {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Puts right what re-reading could not, from the parity of a rip that
    /// others share.
    fn repair(&mut self, fetch: &mut FetchParity<'_>) -> Result<(), Error> {
        let known = self.known;
        let unproven = (0..self.audio.len()).filter(|t| !self.proven(*t)).count();
        if unproven == 0 {
            return Ok(());
        }
        let sums = (0..self.audio.len())
            .map(|track| Ok(self.sum(track, 0)?.1))
            .collect::<Result<Vec<u32>, Error>>()?;
        let doubtful = self.readings.keys().copied().collect::<Vec<_>>();
        for entry in &known.entries {
            // A rip that is sure of every sector and shares nothing with the
            // entry is of another pressing, not a damaged one.
            let shared = entry
                .tracks
                .iter()
                .zip(&sums)
                .filter(|(a, b)| a == b)
                .count();
            if entry.confidence < TRUSTED
                || entry.parity.is_none()
                || (doubtful.is_empty() && shared == 0)
            {
                continue;
            }
            self.tell(Event::Phase(Phase::Repairing))?;
            let Some(right) = fetch(entry).and_then(|f| Checks::from_file(&f, entry.checks)) else {
                continue;
            };
            if self.repair_from(entry, &right, &doubtful)? {
                self.repaired_from = Some(entry.id.clone());
                return self.check_unproven((0..self.audio.len()).collect());
            }
        }
        Ok(())
    }

    fn repair_from(
        &mut self,
        entry: &ctdb::Entry,
        right: &Checks,
        doubtful: &[u32],
    ) -> Result<bool, Error> {
        let start = self.samples_of(0).start;
        let samples = (self.samples_of(self.audio.len() - 1).end - start) as usize;
        let covered = ctdb::covered(samples);
        let mut own = Checking::new(&self.field, right.count());
        for from in covered.clone().step_by(ctdb::ROW_WORDS / 2 * 64) {
            let count = (ctdb::ROW_WORDS / 2 * 64).min(covered.end - from);
            let piece = self.spool.samples(start + from as i64, count)?;
            let words: Vec<u16> = piece
                .iter()
                .flat_map(|sample| [*sample as u16, (sample >> 16) as u16])
                .collect();
            own.feed(&words);
        }
        // One sector as the drive counts them reaches into two as mastered.
        let mut suspects: Vec<usize> = doubtful
            .iter()
            .flat_map(|sector| {
                let from = self.spool.sample_of(*sector) - start;
                let sector = SECTOR_SAMPLES as i64;
                [
                    from.div_euclid(sector),
                    (from + sector - 1).div_euclid(sector),
                ]
            })
            .filter_map(|sector| usize::try_from(sector).ok())
            .collect();
        suspects.dedup();
        let Some(fixes) = ctdb::fixes(&self.field, &own.checks(), right, samples, &suspects) else {
            return Ok(false);
        };
        let mut changes: BTreeMap<i64, u32> = BTreeMap::new();
        for (word, value) in fixes {
            *changes.entry(start + (word / 2) as i64).or_default() ^=
                u32::from(value) << (word % 2 * 16);
        }
        let changes: Vec<(i64, u32)> = changes.into_iter().collect();
        // A rip that differs where this one is vouched for is another disc's.
        if changes
            .iter()
            .any(|(sample, _)| self.vouched_for(*sample..*sample + 1))
        {
            return Ok(false);
        }
        self.spool.alter(&changes)?;
        // Decoding can be fooled at its limit, but not the disc's checksum.
        if self.disc_crc()? != entry.disc {
            self.spool.alter(&changes)?;
            return Ok(false);
        }
        self.kept.repairs = changes.iter().map(|(sample, _)| *sample).collect();
        Ok(true)
    }

    /// The disc's checksum as CTDB takes it.
    fn disc_crc(&mut self) -> Result<u32, Error> {
        let mut disc = crc32fast::Hasher::new();
        let Range { start, end } = self.covered();
        let mut at = start;
        while at < end {
            let count = (1 << 18).min(end - at);
            disc.update(&bytes(&self.spool.samples(at, count as usize)?));
            at += count;
        }
        Ok(disc.finalize())
    }

    fn finish(mut self) -> Result<Rip, Error> {
        // A repaired sector stays shown as one, though its track is proven.
        let mut last = None;
        for sample in self.kept.repairs.clone() {
            let sector = self.spool.sectors_of(sample..sample + 1).start;
            if last != Some(sector) {
                self.mark(sector..sector + 1, State::Repaired)?;
                last = Some(sector);
            }
        }
        let hidden = self.toc.hidden_sectors();
        let hidden = if hidden > 0 {
            let (_, peak) = self.measure(0..i64::from(hidden) * SECTOR_SAMPLES as i64)?;
            // A few discs leave hiss at the lowest level there.
            (peak > 4.0 / 32_768.0).then_some(0..hidden)
        } else {
            None
        };
        let mut tracks = Vec::new();
        let mut before = 0;
        for (track, (entry, end)) in self.audio.clone().into_iter().enumerate() {
            let samples = self.samples_of(track);
            let (sums, _) = self.sum(track, 0)?;
            let (crc, peak) = self.measure(samples.clone())?;
            let sectors = self.spool.sectors_of(samples.clone());
            let within = |sector: &u32| sectors.contains(sector);
            let from = if track == 0 && hidden.is_some() {
                0
            } else {
                samples.start
            };
            let answers_for = from..samples.end;
            let doubts = |sector: &&u32| self.doubts(**sector, &answers_for);
            tracks.push(Track {
                entry,
                end,
                sums,
                crc,
                peak,
                proof: match self.kept.vouched.get(track) {
                    Some(Some(vouched)) => vouched.proof,
                    _ => Proof::default(),
                },
                odd_one_out: self.odd_one_out(track),
                reread: self.kept.rereads.keys().filter(|s| within(s)).count() as u32,
                voted: self.kept.voted.iter().filter(|s| within(s)).count() as u32,
                doubtful: self.readings.keys().filter(doubts).count() as u32,
                repaired: self
                    .kept
                    .repairs
                    .iter()
                    .filter(|s| samples.contains(s))
                    .count() as u32,
                gap: self
                    .kept
                    .notes
                    .gap(entry.number)
                    // Not before the track that it is at the end of.
                    .filter(|gap| (before..entry.start).contains(gap)),
                indexes: self.kept.notes.later_indexes(entry.number),
                isrc: self.kept.notes.isrc(entry.number).map(str::to_owned),
                pre_emphasis: entry.pre_emphasis || self.kept.notes.pre_emphasis(entry.number),
            });
            before = entry.start;
        }
        let disc_crc = self.disc_crc()?;
        Ok(Rip {
            tracks,
            hidden,
            disc_crc,
            barcode: self.kept.notes.barcode().map(str::to_owned),
            toc: self.toc,
            options: self.options,
            extras: self.extras,
            repaired_from: self.repaired_from,
            beyond_reach: self.beyond_reach,
            times_away: self.times_away,
            first_sector: self.from,
            states: self.states,
            spool: self.spool,
            kept: self.kept,
        })
    }

    /// The CRC-32 and the peak of some samples.
    fn measure(&mut self, samples: Range<i64>) -> Result<(u32, f32), Error> {
        let mut crc = crc32fast::Hasher::new();
        let mut peak = 0_u16;
        let mut at = samples.start;
        while at < samples.end {
            let count = (1 << 18).min(samples.end - at);
            let piece = self.spool.samples(at, count as usize)?;
            for sample in &piece {
                let [left, right] = [*sample as i16, (sample >> 16) as i16];
                peak = peak.max(left.unsigned_abs()).max(right.unsigned_abs());
            }
            crc.update(&bytes(&piece));
            at += count;
        }
        Ok((crc.finalize(), f32::from(peak) / 32_768.0))
    }
}

/// Sectors asked for at a time with these beside the audio.
fn chunk(extras: Extras) -> u32 {
    CHUNK_BYTES / extras.sector_bytes() as u32
}

/// Samples as the bytes of a file, left first and low byte first.
pub fn bytes(samples: &[u32]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// Sectors gathered into stretches of at most `most`, over gaps of up to `gap`
/// sectors.
fn runs(sectors: &[u32], gap: u32, most: u32) -> Vec<Range<u32>> {
    let mut runs: Vec<Range<u32>> = Vec::new();
    for sector in sectors {
        match runs.last_mut() {
            Some(run) if *sector <= run.end + gap && sector - run.start < most => {
                run.end = sector + 1;
            }
            _ => runs.push(*sector..sector + 1),
        }
    }
    runs
}

#[cfg(test)]
mod tests;
