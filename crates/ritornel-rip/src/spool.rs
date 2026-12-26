//! A disc's audio while it is ripped: an unnamed file of sectors as the drive
//! read them, handed back with the drive's offset taken out.
//!
//! Every drive reads some samples early or late, always the same number. A
//! *sector* here is one as the drive counts them (which may be negative when a
//! drive overreads into the lead-in), and a *sample* is one as the disc was
//! mastered, counted from the end of the lead-in.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

use crate::toc::{SECTOR_BYTES, SECTOR_SAMPLES};

#[derive(Debug)]
pub struct Spool {
    file: File,
    sectors: Range<i32>,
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
    /// Room for these non-negative sectors, silent until written.
    pub fn new(sectors: Range<u32>, offset: i32) -> io::Result<Self> {
        let start = i32::try_from(sectors.start)
            .map_err(|_| io::Error::other("sector start outside signed LBA range"))?;
        let end = i32::try_from(sectors.end)
            .map_err(|_| io::Error::other("sector end outside signed LBA range"))?;
        Self::new_signed(start..end, offset)
    }

    /// Room for these signed sectors (supporting negative lead-in LBAs),
    /// silent until written.
    pub fn new_signed(sectors: Range<i32>, offset: i32) -> io::Result<Self> {
        let file = unnamed()?;
        let count = i64::from(sectors.end)
            .checked_sub(i64::from(sectors.start))
            .filter(|n| *n >= 0)
            .ok_or_else(|| io::Error::other("invalid spool sector range"))?;
        file.set_len(count as u64 * SECTOR_BYTES as u64)?;
        Ok(Self {
            file,
            sectors,
            offset,
        })
    }

    /// Reconstructs a spool from an existing backing file (for checkpoint
    /// restoration), validating its exact byte length.
    pub fn from_file(file: File, sectors: Range<i32>, offset: i32) -> io::Result<Self> {
        let count = i64::from(sectors.end)
            .checked_sub(i64::from(sectors.start))
            .filter(|n| *n >= 0)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid spool sector range")
            })?;
        let expected = count as u64 * SECTOR_BYTES as u64;
        let actual = file.metadata()?.len();
        if actual != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("spool size {actual} does not match expected {expected}"),
            ));
        }
        Ok(Self {
            file,
            sectors,
            offset,
        })
    }

    /// Copies the entire spool backing file into `dest` from byte 0.
    pub fn copy_to_file(&mut self, dest: &mut File) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        dest.seek(SeekFrom::Start(0))?;
        dest.set_len(0)?;
        io::copy(&mut self.file, dest)?;
        dest.seek(SeekFrom::Start(0))?;
        Ok(())
    }

    /// Computes the BLAKE3 digest and exact byte length of the spool file.
    pub fn blake3_digest(&self) -> io::Result<([u8; 32], u64)> {
        blake3_file(&self.file)
    }

    pub fn sectors_signed(&self) -> Range<i32> {
        self.sectors.clone()
    }

    pub fn offset(&self) -> i32 {
        self.offset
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

    fn seek_signed(&mut self, sector: i32) -> io::Result<()> {
        if !self.sectors.contains(&sector) {
            return Err(io::Error::other("a sector outside the disc's audio"));
        }
        let at = (i64::from(sector) - i64::from(self.sectors.start)) as u64 * SECTOR_BYTES as u64;
        self.file.seek(SeekFrom::Start(at)).map(drop)
    }

    pub fn write(&mut self, sector: u32, audio: &[u8]) -> io::Result<()> {
        let sector = i32::try_from(sector)
            .map_err(|_| io::Error::other("sector outside signed LBA range"))?;
        self.write_signed(sector, audio)
    }

    pub fn write_signed(&mut self, sector: i32, audio: &[u8]) -> io::Result<()> {
        self.seek_signed(sector)?;
        self.file.write_all(audio)
    }

    pub fn read(&mut self, sector: u32) -> io::Result<Vec<u8>> {
        let sector = i32::try_from(sector)
            .map_err(|_| io::Error::other("sector outside signed LBA range"))?;
        self.read_signed(sector)
    }

    pub fn read_signed(&mut self, sector: i32) -> io::Result<Vec<u8>> {
        self.seek_signed(sector)?;
        let mut audio = vec![0; SECTOR_BYTES];
        self.file.read_exact(&mut audio)?;
        Ok(audio)
    }

    /// Samples from anywhere on the disc: silence where nothing was read.
    pub fn samples(&mut self, from: i64, count: usize) -> io::Result<Vec<u32>> {
        let start =
            from + i64::from(self.offset) - i64::from(self.sectors.start) * SECTOR_SAMPLES as i64;
        let held =
            (i64::from(self.sectors.end) - i64::from(self.sectors.start)) * SECTOR_SAMPLES as i64;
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

    /// The non-negative sectors that hold these samples.
    pub fn sectors_of(&self, samples: Range<i64>) -> Range<u32> {
        let signed = self.sectors_of_signed(samples);
        signed.start.max(0) as u32..signed.end.max(0) as u32
    }

    /// The signed sectors that hold these samples.
    pub fn sectors_of_signed(&self, samples: Range<i64>) -> Range<i32> {
        let sector = SECTOR_SAMPLES as i128;
        let offset = i128::from(self.offset);
        let within = |at: i128| {
            at.clamp(i128::from(self.sectors.start), i128::from(self.sectors.end)) as i32
        };
        if samples.is_empty() {
            let at = within(
                i128::from(samples.start)
                    .saturating_add(offset)
                    .div_euclid(sector),
            );
            return at..at;
        }
        let first = i128::from(samples.start)
            .saturating_add(offset)
            .div_euclid(sector);
        let last = i128::from(samples.end)
            .saturating_add(offset)
            .saturating_add(sector - 1)
            .div_euclid(sector);
        let start = within(first);
        let end = within(last).max(start);
        start..end
    }

    /// The first sample, as mastered, of a sector as the drive counts it.
    pub fn sample_of(&self, sector: u32) -> i64 {
        i64::from(sector) * SECTOR_SAMPLES as i64 - i64::from(self.offset)
    }

    /// The first sample, as mastered, of a signed sector as the drive counts it.
    pub fn sample_of_signed(&self, sector: i32) -> i64 {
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

/// Computes the BLAKE3 digest and exact byte length of a spool backing file.
pub fn blake3_file(mut file: &File) -> io::Result<([u8; 32], u64)> {
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(buf.get(..n).unwrap_or_default());
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "spool size overflow"))?;
    }
    file.seek(SeekFrom::Start(0))?;
    Ok((*hasher.finalize().as_bytes(), total))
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
    fn negative_lead_in_sectors_map_to_first_mastered_samples() {
        let mut spool = Spool::new_signed(-2..2, -700).unwrap();
        let sector = |s: i32| -> Vec<u8> {
            let start = i64::from(s) * SECTOR_SAMPLES as i64 + 700;
            (start..start + SECTOR_SAMPLES as i64)
                .flat_map(|v| (v.max(0) as u32).to_le_bytes())
                .collect()
        };
        for s in -2..2 {
            spool.write_signed(s, &sector(s)).unwrap();
        }
        assert_eq!(spool.samples(0, 4).unwrap(), [0, 1, 2, 3]);
        assert_eq!(spool.samples(698, 4).unwrap(), [698, 699, 700, 701]);
        assert_eq!(spool.sectors_of_signed(0..700), -2..0);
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

    #[test]
    fn sectors_of_signed_saturates_extreme_sample_bounds_without_overflow() {
        let spool = Spool::new_signed(-2..100, 667).unwrap();
        assert_eq!(spool.sectors_of_signed(0..i64::MAX), 1..100);
        assert_eq!(spool.sectors_of_signed(i64::MIN..i64::MAX), -2..100);
        assert_eq!(spool.sectors_of_signed(i64::MAX..i64::MAX), 100..100);
        assert_eq!(spool.sectors_of_signed(100..100), 1..1);
    }
}
