//! Seeking an MP3 past bytes that have not arrived. See "Progressive masters" in
//! docs/internals/playback.md.
//!
//! An exact seek counts every frame from the first, and an MP3 lists none of
//! them, so it reads the file up to its target. A file at the highest bitrate
//! its format allows says enough to do without, if its count of frames, each
//! of that size, fills its length. The headers of those not here are then
//! written instead of waited for, and the same exact seek counts them.
//!
//! With a true count and one sample rate, a frame can only be larger than the
//! average by what is left of its byte of padding. So frames padded or sized
//! in an order no encoder uses can put the target out by at most that byte's
//! share of a frame, for each frame of the file: at 44.1 kHz 0.01% of its
//! length, and nothing in one under four minutes, and at worst, at 24 kHz,
//! 0.21%. A wrong count that fits the length to the byte has no such bound.

use std::io::{Read, Seek, SeekFrom};

use symphonia::core::formats::Track;

use crate::decode::Opened;

/// The frames before the target that are read and not written. A frame may
/// need the four before it, and all of these must be where they are expected.
const CHECKED: u64 = 10;

/// What every frame header of a file shares: its sync, version, layer,
/// bitrate and sample rate.
const SHARED: u32 = 0xfffe_fc00;
const PADDED: u32 = 0x200;

/// The first frames of a file, known without their bytes.
#[derive(Debug)]
pub(crate) struct Skipped {
    /// Where the first begins, and where the last ends.
    pub(crate) from: u64,
    pub(crate) to: u64,
    /// How far those after the first are behind the bitrate: a byte, or none.
    late: u64,
    /// A header of the file, and the size of a frame times the sample rate.
    header: u32,
    bytes: u64,
    rate: u64,
}

fn read<const N: usize>(file: &mut (impl Read + Seek), at: u64) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    file.seek(SeekFrom::Start(at)).ok()?;
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

impl Skipped {
    /// The frames a seek to `start_ms` can do without, if they have not all
    /// arrived and the file shows where each of them is. It waits for the
    /// frames just before the target, to see that they are there.
    pub(crate) fn before(opened: &Opened, track: &Track, rate: u32, start_ms: u64) -> Option<Self> {
        if opened.has(0..opened.audio_end) {
            return None;
        }
        let mut file = opened.reader(opened.audio_end);
        let id3: [u8; 10] = read(&mut file, 0)?;
        let tag = match id3 {
            [b'I', b'D', b'3', _, _, _, size @ ..] => {
                let digits = size.iter().map(|byte| u64::from(*byte));
                10 + digits.fold(0, |size, digit| (size << 7) | digit)
            }
            _ => 0,
        };
        // Layer III, at the highest bitrate there is.
        let header = u32::from_be_bytes(read(&mut file, tag)?);
        if header & 0xffe6_f000 != 0xffe2_e000 {
            return None;
        }
        let mono = header & 0xc0 == 0xc0;
        // The samples in a frame, and its size times the sample rate.
        let (samples, bytes, side_info) = if header & 0x18_0000 == 0x18_0000 {
            (1152, 144 * 320_000, if mono { 17 } else { 32 })
        } else {
            (576, 72 * 160_000, if mono { 9 } else { 17 })
        };
        let rate = u64::from(rate);
        let size = bytes / rate;
        let padding = |header: u32| u64::from(header & PADDED != 0);

        // Encoders write `Info`, and not `Xing`, where the bitrate is constant.
        let [b'I', b'n', b'f', b'o', _, _, _, flags, count @ ..] =
            read::<12>(&mut file, tag + 4 + side_info)?
        else {
            return None;
        };
        let count = u64::from(u32::from_be_bytes(count));
        let delay = u64::from(track.delay.unwrap_or(0));
        let all = track.num_frames? + delay + u64::from(track.padding.unwrap_or(0));
        let from = tag + size + padding(header);
        // Frames are padded to keep to the bitrate, never a byte out.
        let begins = |frame: u64| from + frame * bytes / rate;
        let expected = |at: u64, frame: u64| (0..=1).contains(&at.wrapping_sub(begins(frame)));
        if flags & 1 == 0 || all != count * samples || !expected(opened.audio_end, count) {
            return None;
        }

        let target = (start_ms.checked_mul(rate)? / 1000 + delay) / samples;
        let frames = target.checked_sub(CHECKED).filter(|frames| *frames > 0)?;
        if target >= count || opened.has(from..begins(frames)) {
            return None;
        }
        let late = (0..=1).find(|late| {
            let mut at = begins(frames) + late;
            (frames..=target).all(|frame| {
                let next = read(&mut file, at).map_or(0, u32::from_be_bytes);
                let here = expected(at, frame) && (next ^ header) & SHARED == 0;
                at += size + padding(next);
                here
            })
        })?;
        Some(Self {
            from,
            to: begins(frames) + late,
            late,
            header: header & !PADDED,
            bytes,
            rate,
        })
    }

    /// Writes the bytes at `at`, inside these frames: a header where each
    /// begins, and nothing between them.
    pub(crate) fn write(&self, buffer: &mut [u8], at: u64) {
        let late = |frame: u64| self.late * frame.min(1);
        let begins = |frame: u64| self.from + late(frame) + frame * self.bytes / self.rate;
        buffer.fill(0);
        // The last to begin at `at` or before it.
        let into = (at - self.from).saturating_sub(self.late);
        let mut frame = ((into + 1) * self.rate - 1) / self.bytes;
        while begins(frame) < at + buffer.len() as u64 {
            let padded = begins(frame + 1) - begins(frame) > self.bytes / self.rate;
            let header = self.header | if padded { PADDED } else { 0 };
            for (place, byte) in (begins(frame)..).zip(header.to_be_bytes()) {
                let slot = usize::try_from(place.wrapping_sub(at)).ok();
                if let Some(slot) = slot.and_then(|slot| buffer.get_mut(slot)) {
                    *slot = byte;
                }
            }
            frame += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_written_meet_end_to_end_in_the_longest_file() {
        for (rate, bytes) in [(44_100, 144 * 320_000), (48_000, 144 * 320_000)] {
            for late in [0, 1] {
                let from = 700;
                let to = from + late + u64::from(u32::MAX) * bytes / rate;
                let skipped = Skipped {
                    from,
                    to,
                    late,
                    header: 0xfffb_e000,
                    bytes,
                    rate,
                };
                let mut buffer = vec![1; 40_000];
                let len = buffer.len() as u64;
                // From a frame's first byte, from inside a header, and up to the end.
                for start in [from, from + 1, to / 2, to - len] {
                    skipped.write(&mut buffer, start);
                    let word = |at: usize| {
                        let word = buffer.get(at..at + 4)?;
                        Some(u32::from_be_bytes(word.try_into().unwrap()))
                    };
                    let is_header = |word| word & !PADDED == 0xfffb_e000;
                    let mut at = (0..).find(|at| is_header(word(*at).unwrap())).unwrap();
                    assert!(at <= 1_045, "none for {at} bytes from {start}");
                    while let Some(header) = word(at) {
                        assert!(is_header(header), "none at {at} from {start}");
                        at += (bytes / rate) as usize + usize::from(header & PADDED != 0);
                    }
                    if start == to - len {
                        assert_eq!(at as u64, len);
                    }
                }
            }
        }
    }
}
