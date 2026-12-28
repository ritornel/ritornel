//! The machine's own drives, through `ritornel-cdrom`.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant};

use ritornel_cdrom::{Beside, Disc, DriveCaps, Failed};

use crate::drive::{Block, C2_BYTES, Drive, Extras, Fault, Model, Order};
use crate::subcode::{self, SUBCODE_BYTES};
use crate::toc::DiscToc;

/// A drive, and the name of the disc in it, which [`toc`] and [`eject`] take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub model: Model,
    pub disc: Option<String>,
    pub serial: Option<String>,
    pub stable_id: Option<String>,
}

/// Every CD drive of the machine. One whose disc is among `busy` is left alone.
pub fn drives(busy: &[String]) -> Vec<Found> {
    ritornel_cdrom::drives(busy)
        .into_iter()
        .map(|found| Found {
            model: Model {
                vendor: found.vendor,
                product: found.product,
                revision: found.revision,
            },
            disc: found.disc,
            serial: found.serial,
            stable_id: found.stable_id,
        })
        .collect()
}

/// The table of contents of the disc in a drive.
pub fn toc(disc: &str) -> Result<DiscToc, Fault> {
    table(&Disc::open(disc).map_err(fault)?)
}

/// Lets go of a disc and opens the drive, unless a rip is reading it.
pub fn eject(disc: &str) -> Result<(), Fault> {
    let _claim = claim(&std::env::temp_dir(), disc)?;
    ritornel_cdrom::eject(disc).map_err(fault)
}

fn table(disc: &Disc) -> Result<DiscToc, Fault> {
    let bytes = disc.table_of_contents().map_err(fault)?;
    DiscToc::from_full(&bytes)
        .ok_or_else(|| Fault::Refused("the disc's table of contents makes no sense".to_owned()))
}

fn fault(failed: Failed) -> Fault {
    match failed {
        Failed::Unreadable => Fault::Unreadable,
        Failed::Gone => Fault::Gone,
        Failed::Denied => Fault::Denied,
        Failed::Unsupported => Fault::Unsupported,
        Failed::Other(error) => Fault::Refused(error.to_string()),
    }
}

/// How long a drive has to be ready.
const SPIN_UP: Duration = Duration::from_secs(60);
/// How many times in a row a drive may turn this account away. Linux lists one
/// that was just plugged in a moment before it says who may use it.
const TURNED_AWAY: u32 = 5;

/// Opens this disc in a drive of the given model.
pub fn open(model: &Model, toc: &DiscToc) -> Result<Box<dyn Drive>, Fault> {
    open_matching(None, model, None, None, toc)
}

/// Opens the selected drive, allowing the OS to rename a known device.
/// Only callers without a drive identity fall back to the model and TOC alone.
pub fn open_matching(
    disc_name: Option<&str>,
    model: &Model,
    stable_id: Option<&str>,
    serial: Option<&str>,
    toc: &DiscToc,
) -> Result<Box<dyn Drive>, Fault> {
    let wanted = Found {
        model: model.clone(),
        disc: disc_name.map(str::to_owned),
        stable_id: stable_id.map(str::to_owned),
        serial: serial.map(str::to_owned),
    };
    Ok(Box::new(RealDrive::open(&wanted, toc)?))
}

/// Opens a disc in a drive of this model, waiting for one that is not ready:
/// a drive that takes its power from the computer may drop off as it spins
/// up, and be back with its disc some seconds later. `waiting` is told why it
/// is not ready, and asked whether to go on.
pub fn open_when_ready(
    model: &Model,
    toc: &DiscToc,
    waiting: impl FnMut(&Fault) -> bool,
) -> Result<Box<dyn Drive>, Fault> {
    when_ready(|| open(model, toc), waiting, Duration::from_secs(1))
}

fn when_ready<T>(
    mut open: impl FnMut() -> Result<T, Fault>,
    mut waiting: impl FnMut(&Fault) -> bool,
    pause: Duration,
) -> Result<T, Fault> {
    let began = Instant::now();
    let mut denied = 0;
    loop {
        let fault = match open() {
            Ok(opened) => return Ok(opened),
            Err(fault) => fault,
        };
        denied = if fault == Fault::Denied {
            denied + 1
        } else {
            0
        };
        let may_pass = match fault {
            Fault::Unreadable | Fault::Gone => began.elapsed() < SPIN_UP,
            Fault::Denied => denied < TURNED_AWAY,
            _ => false,
        };
        if !(may_pass && waiting(&fault)) {
            return Err(fault);
        }
        std::thread::sleep(pause);
    }
}

/// A disc open for reading, its lock claim, and physical drive metadata.
#[derive(Debug)]
struct Opened {
    disc: Disc,
    _claim: Option<File>,
    found: Found,
    caps: Option<DriveCaps>,
}

/// Never switch to a twin just because the requested drive is busy or absent.
/// A name can be reused, so reject contradictory hardware IDs even at that name.
fn candidates(wanted: &Found, available: Vec<Found>) -> Vec<Found> {
    let mut matches = Vec::new();
    for found in available {
        if found.model != wanted.model || found.disc.is_none() {
            continue;
        }
        let same_name = found.disc == wanted.disc;
        let same_id = wanted.stable_id.is_some() && found.stable_id == wanted.stable_id;
        let same_serial = wanted.serial.is_some() && found.serial == wanted.serial;
        if wanted.stable_id.is_some() && found.stable_id.is_some() && !same_id {
            continue;
        }
        if wanted.serial.is_some() && found.serial.is_some() && !same_serial {
            continue;
        }
        let anonymous = wanted.stable_id.is_none() && wanted.serial.is_none();
        let rank = if same_id && same_name {
            0
        } else if same_id {
            1
        } else if same_name && (anonymous || same_serial) {
            2
        } else if same_serial {
            3
        } else if wanted.disc.is_none() && anonymous {
            4
        } else {
            continue;
        };
        matches.push((rank, found));
    }
    let best = matches.iter().map(|(rank, _)| *rank).min();
    matches
        .into_iter()
        .filter_map(|(rank, found)| (Some(rank) == best).then_some(found))
        .collect()
}

fn find(wanted: &Found, toc: &DiscToc) -> Result<Opened, Fault> {
    first_open(candidates(wanted, drives(&[])).into_iter().map(|found| {
        let name = found.disc.as_deref().ok_or(Fault::Gone)?;
        let disc = Disc::open(name).map_err(fault)?;
        if table(&disc)? != *toc {
            return Err(Fault::AnotherDisc);
        }
        let _claim = claim(&std::env::temp_dir(), name)?;
        let caps = disc.capabilities().ok().flatten();
        Ok(Opened {
            disc,
            _claim,
            found,
            caps,
        })
    }))
}

/// The first that opens. Keeps checking other matching drives when one returns
/// `InUse` (so a second identical drive with another copy of the disc is still
/// found). When none opens, `InUse` and access/hardware errors outweigh
/// `AnotherDisc`.
fn first_open<T>(tried: impl Iterator<Item = Result<T, Fault>>) -> Result<T, Fault> {
    let mut why = None;
    let mut in_use = false;
    for one in tried {
        match one {
            Ok(opened) => return Ok(opened),
            Err(Fault::InUse) => {
                in_use = true;
            }
            Err(Fault::AnotherDisc) => {
                why.get_or_insert(Fault::AnotherDisc);
            }
            Err(fault) => why = Some(fault),
        }
    }
    if in_use {
        return Err(Fault::InUse);
    }
    Err(why.unwrap_or(Fault::Gone))
}

/// Claims a disc for as long as the file is held, so that two copies of
/// Ritornel on one computer do not pull its drive two ways. The system gives
/// up a claim with the process that made it. With nowhere to make one, a rip
/// goes on without.
fn claim(folder: &Path, disc: &str) -> Result<Option<File>, Fault> {
    let name: String = disc.chars().filter(char::is_ascii_alphanumeric).collect();
    let path = folder.join(format!("ritornel-cd-{name}.lock"));
    let made = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path);
    let Ok(file) = made else { return Ok(None) };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Err(Fault::InUse),
        Err(TryLockError::Error(_)) => Ok(None),
    }
}

/// Result of probing a drive's supported extras and ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeResult {
    pub extras: Extras,
    pub order: Order,
    /// Drive supports C2-only and subcode-only independently, but not in a
    /// single combined read.
    pub separate_subcode: bool,
}

/// Candidate `(sector, count)` spans spread across the disc's audio tracks so
/// a scratch at the start of Track 1 never prevents probing or ripping.
fn probe_candidates(toc: &DiscToc) -> Vec<(u32, u32)> {
    const SAMPLE: u32 = 16;
    let audio = toc.audio();
    if audio.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    let mut push = |start: u32, end: u32| {
        let len = end.saturating_sub(start);
        if len == 0 {
            return;
        }
        let count = len.min(SAMPLE);
        if !candidates.contains(&(start, count)) {
            candidates.push((start, count));
        }
    };
    if let Some((first, end)) = audio.first().copied() {
        let offset = 150.min((end - first.start).saturating_sub(SAMPLE));
        push(first.start + offset, end);
        let mid = first.start + (end - first.start) / 2;
        push(mid, end);
        push(first.start, end);
    }
    if audio.len() >= 2 {
        let mid_idx = audio.len() / 2;
        if let Some((mid_entry, mid_end)) = audio.get(mid_idx).copied() {
            let at = mid_entry.start + (mid_end - mid_entry.start) / 3;
            push(at, mid_end);
        }
        if let Some((last, last_end)) = audio.last().copied() {
            let at = last.start + (last_end - last.start) / 2;
            push(at, last_end);
        }
    }
    // Single-sector fallbacks if multi-sector reads fail across scratches.
    let mut singles = Vec::new();
    for &(sector, count) in &candidates {
        if count > 1 {
            singles.push((sector, 1));
        }
    }
    candidates.extend(singles);
    candidates
}

/// Minimal interface for probing drive extras across fallback sectors.
pub(crate) trait ProbeTarget {
    fn probe_read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault>;
    fn probe_reopen(&mut self) -> Result<(), Fault>;
}

/// Probes drive extras across fallback sectors and tests C2 and raw subchannel
/// Q independently when a combined read fails or has ambiguous layout.
pub(crate) fn probe_extras(
    toc: &DiscToc,
    target: &mut dyn ProbeTarget,
) -> Result<ProbeResult, Fault> {
    let candidates = probe_candidates(toc);
    if candidates.is_empty() {
        return Err(Fault::Refused("the disc holds no audio".to_owned()));
    }
    // Find at least one readable anchor span across the disc.
    let mut anchor = None;
    let mut last_err = Fault::Unreadable;
    for &(sector, count) in &candidates {
        match target.probe_read(sector, count, Extras::default()) {
            Ok(_) => {
                anchor = Some((sector, count));
                break;
            }
            Err(Fault::Gone) => {
                target.probe_reopen()?;
                last_err = Fault::Gone;
            }
            Err(err) => last_err = err,
        }
    }
    let (at, count) = anchor.ok_or(last_err)?;

    let mut try_read = |extras: Extras| -> Result<Option<Block>, Fault> {
        match target.probe_read(at, count, extras) {
            Ok(block) => Ok(Some(block)),
            // Some systems report Gone on an unsupported read mode.
            Err(Fault::Gone) => {
                target.probe_reopen()?;
                Ok(None)
            }
            Err(_) => Ok(None),
        }
    };

    // 1. Try combined C2 + subchannel Q first.
    if let Some(block) = try_read(Extras {
        c2: true,
        subcode: true,
    })? && let Some(order) = block.find_order()
    {
        return Ok(ProbeResult {
            extras: Extras {
                c2: true,
                subcode: true,
            },
            order,
            separate_subcode: false,
        });
    }

    // 2. Probe C2 and raw subchannel Q independently so a drive supporting
    // both separately still yields both C2 and Q/MCN/ISRC.
    let c2_ok = try_read(Extras {
        c2: true,
        subcode: false,
    })?
    .is_some();
    let subcode_ok = try_read(Extras {
        c2: false,
        subcode: true,
    })?
    .is_some_and(|block| {
        block
            .sectors()
            .any(|sector| sector.subcode.and_then(subcode::decode).is_some())
    });

    Ok(ProbeResult {
        extras: Extras {
            c2: c2_ok,
            subcode: subcode_ok,
        },
        order: Order::C2First,
        separate_subcode: c2_ok && subcode_ok,
    })
}

#[derive(Debug)]
struct RealDrive {
    found: Found,
    toc: DiscToc,
    /// `None` while the drive is away.
    opened: Option<Opened>,
    extras: Extras,
    order: Order,
    separate_subcode: bool,
}

impl RealDrive {
    fn open(wanted: &Found, toc: &DiscToc) -> Result<Self, Fault> {
        let opened = find(wanted, toc)?;
        let mut drive = Self {
            found: opened.found.clone(),
            opened: Some(opened),
            toc: toc.clone(),
            extras: Extras::default(),
            order: Order::C2First,
            separate_subcode: false,
        };
        drive.learn()?;
        Ok(drive)
    }

    fn disc(&self) -> Result<&Disc, Fault> {
        self.opened
            .as_ref()
            .map(|opened| &opened.disc)
            .ok_or(Fault::Gone)
    }

    fn raw_read(&self, sector: i32, count: u32, extras: Extras) -> Result<Block, Fault> {
        let beside = Beside {
            c2: extras.c2,
            subchannel: extras.subcode,
        };
        Ok(Block {
            bytes: self
                .disc()?
                .read_signed(sector, count, beside)
                .map_err(fault)?,
            extras,
            order: self.order,
        })
    }

    /// Finds out what this drive reads beside the audio, probing fallback
    /// sectors if Track 1's start is unreadable and probing C2 and Q
    /// independently when combined reads fail.
    fn learn(&mut self) -> Result<(), Fault> {
        let toc = self.toc.clone();
        let probed = probe_extras(&toc, self)?;
        self.extras = probed.extras;
        self.order = probed.order;
        self.separate_subcode = probed.separate_subcode;
        Ok(())
    }
}

impl ProbeTarget for RealDrive {
    fn probe_read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
        let sector = i32::try_from(sector)
            .map_err(|_| Fault::Refused("sector outside signed LBA range".to_owned()))?;
        self.raw_read(sector, count, extras)
    }

    fn probe_reopen(&mut self) -> Result<(), Fault> {
        self.opened = None;
        let reopened = find(&self.found, &self.toc)?;
        self.found.disc.clone_from(&reopened.found.disc);
        self.opened = Some(reopened);
        Ok(())
    }
}

impl Drive for RealDrive {
    fn model(&self) -> &Model {
        &self.found.model
    }

    fn extras(&self) -> Extras {
        self.extras
    }

    fn toc(&mut self) -> Result<DiscToc, Fault> {
        table(self.disc()?)
    }

    fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
        let sector = i32::try_from(sector)
            .map_err(|_| Fault::Refused("sector outside signed LBA range".to_owned()))?;
        self.read_signed(sector, count, extras)
    }

    fn read_signed(&mut self, sector: i32, count: u32, extras: Extras) -> Result<Block, Fault> {
        if extras.c2 && extras.subcode && (self.separate_subcode || !self.extras.c2) {
            let c2_block = self.raw_read(
                sector,
                count,
                Extras {
                    c2: true,
                    subcode: false,
                },
            )?;
            let sub_block = self.raw_read(
                sector,
                count,
                Extras {
                    c2: false,
                    subcode: true,
                },
            )?;
            let mut bytes = Vec::with_capacity(count as usize * extras.sector_bytes());
            for (c2_sec, sub_sec) in c2_block.sectors().zip(sub_block.sectors()) {
                bytes.extend_from_slice(c2_sec.audio);
                if let Some(c2) = c2_sec.c2 {
                    bytes.extend_from_slice(c2);
                } else {
                    bytes.extend([0; C2_BYTES]);
                }
                if let Some(sub) = sub_sec.subcode {
                    bytes.extend_from_slice(sub);
                } else {
                    bytes.extend([0; SUBCODE_BYTES]);
                }
            }
            return Ok(Block {
                bytes,
                extras,
                order: Order::C2First,
            });
        }
        self.raw_read(sector, count, extras)
    }

    fn capabilities(&self) -> Option<DriveCaps> {
        self.opened.as_ref().and_then(|opened| opened.caps)
    }

    fn cd_text(&mut self) -> Result<Option<Vec<u8>>, Fault> {
        self.disc()?.cd_text().map_err(fault)
    }

    fn mcn(&mut self) -> Result<Option<String>, Fault> {
        self.disc()?.media_catalog_number().map_err(fault)
    }

    fn isrc(&mut self, track: u8) -> Result<Option<String>, Fault> {
        self.disc()?.track_isrc(track).map_err(fault)
    }

    fn physical_id(&self) -> Option<String> {
        self.found
            .stable_id
            .clone()
            .or_else(|| self.found.serial.clone())
    }

    fn set_speed(&mut self, times: Option<u16>) {
        // A drive that will not change its speed is left at the one it has.
        let _ = self.disc().map(|disc| disc.set_speed(times));
    }

    fn reopen(&mut self) -> Result<(), Fault> {
        // The system cannot clear away a drive that is still held open.
        self.probe_reopen()?;
        // Re-verify extras and byte order after reconnect.
        self.learn()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toc::{Entry, SECTOR_BYTES};

    fn twin(name: &str, id: &str, serial: &str) -> Found {
        Found {
            model: Model {
                vendor: "Acme".into(),
                product: "CD".into(),
                revision: "1".into(),
            },
            disc: Some(name.into()),
            stable_id: Some(id.into()),
            serial: Some(serial.into()),
        }
    }

    #[test]
    fn requested_drive_wins_even_when_listed_last() {
        let first = twin("D:", "one", "a");
        let second = twin("E:", "two", "b");
        let both = vec![first.clone(), second.clone()];
        let mut wanted = second.clone();
        wanted.serial = None;
        wanted.stable_id = None;
        assert_eq!(
            candidates(&wanted, both.clone()),
            std::slice::from_ref(&second)
        );
        assert!(candidates(&wanted, vec![first]).is_empty());
        wanted.disc = None;
        assert_eq!(candidates(&wanted, both.clone()), both);
        wanted.stable_id = second.stable_id.clone();
        assert_eq!(
            candidates(&wanted, both.clone()),
            std::slice::from_ref(&second)
        );
        wanted.stable_id = None;
        wanted.serial = second.serial.clone();
        assert_eq!(candidates(&wanted, both), [second]);
    }

    #[test]
    fn reused_letter_cannot_override_the_hardware_identity() {
        let wanted = twin("D:", "one", "a");
        let moved = twin("E:", "one", "a");
        let other = twin("D:", "two", "b");
        assert!(candidates(&wanted, vec![other.clone()]).is_empty());
        assert_eq!(candidates(&wanted, vec![other, moved.clone()]), [moved]);
    }

    /// Opens a drive that says these in turn, and then opens. Gives what came
    /// of it and how often it was tried.
    fn opened(says: &[Fault]) -> (Result<(), Fault>, usize) {
        let mut tries = 0;
        let open = || {
            tries += 1;
            says.get(tries - 1).cloned().map_or(Ok(()), Err)
        };
        (when_ready(open, |_| true, Duration::ZERO), tries)
    }

    #[test]
    fn drive_just_plugged_in_has_a_moment_to_let_this_account_in() {
        let mut says = vec![Fault::Gone; 9];
        says.extend([Fault::Denied, Fault::Denied]);
        assert_eq!(opened(&says), (Ok(()), 12));
        // One that never does is not waited for as one that is away.
        assert_eq!(opened(&vec![Fault::Denied; 9]), (Err(Fault::Denied), 5));
        assert_eq!(opened(&[Fault::InUse]), (Err(Fault::InUse), 1));
    }

    #[test]
    fn drive_that_may_have_the_disc_outweighs_its_twin_with_another() {
        let why = |tried: &[Fault]| first_open(tried.iter().cloned().map(Err::<(), _>)).err();
        let (denied, other) = (Fault::Denied, Fault::AnotherDisc);
        assert_eq!(why(&[denied.clone(), other.clone()]), Some(Fault::Denied));
        assert_eq!(why(&[other.clone(), denied]), Some(Fault::Denied));
        assert_eq!(why(&[other]), Some(Fault::AnotherDisc));
        assert_eq!(why(&[]), Some(Fault::Gone));
    }

    #[test]
    fn in_use_drive_does_not_block_second_matching_drive() {
        let res = first_open([Err(Fault::InUse), Ok("second-drive")].into_iter());
        assert_eq!(res, Ok("second-drive"));
        let err = first_open([Err(Fault::InUse), Err(Fault::AnotherDisc)].into_iter()
            as std::array::IntoIter<Result<(), Fault>, 2>);
        assert_eq!(err, Err(Fault::InUse));
    }

    #[test]
    fn probe_falls_back_past_scratched_track_one_start_and_probes_c2_and_q_separately() {
        let toc = DiscToc::checked(
            vec![
                Entry {
                    number: 1,
                    start: 0,
                    data: false,
                    pre_emphasis: false,
                },
                Entry {
                    number: 2,
                    start: 600,
                    data: false,
                    pre_emphasis: false,
                },
            ],
            1200,
        )
        .unwrap();

        struct MockProbe;
        impl ProbeTarget for MockProbe {
            fn probe_read(
                &mut self,
                sector: u32,
                count: u32,
                extras: Extras,
            ) -> Result<Block, Fault> {
                // Scratch covers the beginning of Track 1 (sectors 0..200).
                if sector < 200 {
                    return Err(Fault::Unreadable);
                }
                // Combined C2+subcode is rejected by this drive, while C2-only
                // and subcode-only both succeed independently!
                if extras.c2 && extras.subcode {
                    return Err(Fault::Unsupported);
                }
                let mut bytes = Vec::new();
                for s in sector..sector + count {
                    bytes.extend([0x11; SECTOR_BYTES]);
                    if extras.c2 {
                        bytes.extend([0; C2_BYTES]);
                    }
                    if extras.subcode {
                        bytes.extend(subcode::position(1, 1, s));
                    }
                }
                Ok(Block {
                    bytes,
                    extras,
                    order: Order::C2First,
                })
            }

            fn probe_reopen(&mut self) -> Result<(), Fault> {
                Ok(())
            }
        }

        let probed = probe_extras(&toc, &mut MockProbe).unwrap();

        assert_eq!(
            probed,
            ProbeResult {
                extras: Extras {
                    c2: true,
                    subcode: true,
                },
                order: Order::C2First,
                separate_subcode: true,
            }
        );
    }

    #[test]
    fn disc_is_claimed_by_one_at_a_time() {
        let files = tempfile::tempdir().unwrap();
        let first = claim(files.path(), "disk4").unwrap();
        assert!(first.is_some());
        assert!(matches!(claim(files.path(), "disk4"), Err(Fault::InUse)));
        assert!(claim(files.path(), "D:").unwrap().is_some());
        drop(first);
        assert!(claim(files.path(), "disk4").unwrap().is_some());
        // Nowhere to make a claim.
        assert!(claim(&files.path().join("none"), "sr0").unwrap().is_none());
    }

    #[test]
    fn candidates_rejects_contradictory_stable_id_and_prefers_exact_stable_id() {
        let model = Model {
            vendor: "Acme".into(),
            product: "Twin".into(),
            revision: "1.0".into(),
        };
        let wanted = Found {
            model: model.clone(),
            disc: Some("sr0".into()),
            serial: Some("DUP-SERIAL".into()),
            stable_id: Some("usb-port-A".into()),
        };
        let wrong_at_same_name = Found {
            model: model.clone(),
            disc: Some("sr0".into()),
            serial: Some("DUP-SERIAL".into()),
            stable_id: Some("usb-port-B".into()),
        };
        let exact_at_other_name = Found {
            model,
            disc: Some("sr1".into()),
            serial: Some("DUP-SERIAL".into()),
            stable_id: Some("usb-port-A".into()),
        };
        let chosen = candidates(
            &wanted,
            vec![wrong_at_same_name, exact_at_other_name.clone()],
        );
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].disc.as_deref(), Some("sr1"));
        assert_eq!(chosen[0].stable_id.as_deref(), Some("usb-port-A"));
    }
}
