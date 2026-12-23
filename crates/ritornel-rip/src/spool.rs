//! A disc's audio while it is ripped: an unnamed file of sectors as the drive
//! read them, handed back with the drive's offset taken out.
//!
//! Every drive reads some samples early or late, always the same number. A
//! *sector* here is one as the drive counts them, and a *sample* is one as the
//! disc was mastered, counted from the end of the lead-in.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

use crate::toc::{SECTOR_BYTES, SECTOR_SAMPLES};

#[derive(Debug)]
pub struct Spool {
    file: File,
    sectors: Range<u32>,
    offset: i32,
}

/// An unnamed file, with room for a whole disc.
fn unnamed() -> io::Result<File> {
    // Many Linux systems keep `/tmp` in memory, which can be less than a disc
    // holds, and `/var/tmp` on the disk. Where someone chose the place, or
    // there is no such folder, the usual one serves.
    let large = Path::new("/var/tmp");
    if std::env::var_os("TMPDIR").is_none()
        && large.is_dir()
        && let Ok(file) = tempfile::tempfile_in(large)
    {
        return Ok(file);
    }
    tempfile::tempfile()
}

impl Spool {
    /// Room for these sectors, silent until written.
    pub fn new(sectors: Range<u32>, offset: i32) -> io::Result<Self> {
        let file = unnamed()?;
        file.set_len(sectors.len() as u64 * SECTOR_BYTES as u64)?;
        Ok(Self {
            file,
            sectors,
            offset,
        })
    }

    pub fn copy(&mut self) -> io::Result<Self> {
        let mut file = unnamed()?;
        self.file.seek(SeekFrom::Start(0))?;
        io::copy(&mut self.file, &mut file)?;
        Ok(Self {
            file,
            sectors: self.sectors.clone(),
            offset: self.offset,
        })
    }

    fn seek(&mut self, sector: u32) -> io::Result<()> {
        if !self.sectors.contains(&sector) {
            return Err(io::Error::other("a sector outside the disc's audio"));
        }
        let at = u64::from(sector - self.sectors.start) * SECTOR_BYTES as u64;
        self.file.seek(SeekFrom::Start(at)).map(drop)
    }

    pub fn write(&mut self, sector: u32, audio: &[u8]) -> io::Result<()> {
        self.seek(sector)?;
        self.file.write_all(audio)
    }

    pub fn read(&mut self, sector: u32) -> io::Result<Vec<u8>> {
        self.seek(sector)?;
        let mut audio = vec![0; SECTOR_BYTES];
        self.file.read_exact(&mut audio)?;
        Ok(audio)
    }

    /// Samples from anywhere on the disc: silence where nothing was read.
    pub fn samples(&mut self, from: i64, count: usize) -> io::Result<Vec<u32>> {
        let start =
            from + i64::from(self.offset) - i64::from(self.sectors.start) * SECTOR_SAMPLES as i64;
        let held = (self.sectors.len() * SECTOR_SAMPLES) as i64;
        let first = start.clamp(0, held);
        let last = (start + count as i64).clamp(first, held);
        let mut bytes = vec![0_u8; (last - first) as usize * 4];
        self.file.seek(SeekFrom::Start(first as u64 * 4))?;
        self.file.read_exact(&mut bytes)?;
        let mut samples = vec![0; ((first - start).max(0) as usize).min(count)];
        samples.extend(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|sample| u32::from_le_bytes(*sample)),
        );
        samples.resize(count, 0);
        Ok(samples)
    }

    /// The sectors that hold these samples.
    pub fn sectors_of(&self, samples: Range<i64>) -> Range<u32> {
        let sector = SECTOR_SAMPLES as i64;
        let offset = i64::from(self.offset);
        let first = (samples.start + offset).div_euclid(sector);
        let last = (samples.end + offset + sector - 1).div_euclid(sector);
        let within = |at: i64| at.clamp(self.sectors.start.into(), self.sectors.end.into()) as u32;
        within(first)..within(last)
    }

    /// The first sample, as mastered, of a sector as the drive counts it.
    pub fn sample_of(&self, sector: u32) -> i64 {
        i64::from(sector) * SECTOR_SAMPLES as i64 - i64::from(self.offset)
    }

    /// Changes samples in place: each a sample's place and what to XOR in.
    pub fn alter(&mut self, changes: &[(i64, u32)]) -> io::Result<()> {
        for (sample, change) in changes {
            let at = sample + i64::from(self.offset)
                - i64::from(self.sectors.start) * SECTOR_SAMPLES as i64;
            let at = u64::try_from(at).map_err(|_| io::Error::other("a sample before the disc"))?;
            let mut bytes = [0; 4];
            self.file.seek(SeekFrom::Start(at * 4))?;
            self.file.read_exact(&mut bytes)?;
            let value = u32::from_le_bytes(bytes) ^ change;
            self.file.seek(SeekFrom::Start(at * 4))?;
            self.file.write_all(&value.to_le_bytes())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_is_taken_out_and_the_ends_are_silent() {
        for offset in [6, -30] {
            let mut spool = Spool::new(10..12, offset).unwrap();
            let sector = |first: u32| -> Vec<u8> {
                (first..first + SECTOR_SAMPLES as u32)
                    .flat_map(u32::to_le_bytes)
                    .collect()
            };
            spool.write(10, &sector(5880)).unwrap();
            spool.write(11, &sector(6468)).unwrap();
            // A drive that reads 6 late has sample 5880 at 5886.
            let samples = spool.samples(6000, 3).unwrap();
            let first = (6000 + offset) as u32;
            assert_eq!(samples, [first, first + 1, first + 2]);
            let from = 5880 - i64::from(offset);
            assert_eq!(spool.samples(from - 2, 3).unwrap(), [0, 0, 5880]);
            let to = 7056 - i64::from(offset);
            assert_eq!(spool.samples(to - 1, 3).unwrap(), [7055, 0, 0]);
            assert_eq!(spool.samples(-5000, 2).unwrap(), [0, 0]);
            assert_eq!(spool.samples(90_000, 2).unwrap(), [0, 0]);

            spool.alter(&[(from, 1 << 31)]).unwrap();
            assert_eq!(spool.samples(from, 1).unwrap(), [5880 | 1 << 31]);
        }
    }

    #[test]
    fn sectors_cover_what_the_samples_spill_into() {
        let spool = Spool::new(0..100, 6).unwrap();
        assert_eq!(spool.sectors_of(0..588), 0..2);
        assert_eq!(spool.sectors_of(582..1170), 1..2);
        assert_eq!(spool.sectors_of(58_212..58_800), 99..100);
        let spool = Spool::new(0..100, -6).unwrap();
        assert_eq!(spool.sectors_of(0..588), 0..1);
        assert_eq!(spool.sectors_of(588..1176), 0..2);
    }
}
