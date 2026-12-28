//! Seeking an MP3 past bytes that have not arrived. See "Progressive masters" in
//! docs/internals/playback.md.
//!
//! An exact seek counts every frame from the first, and an MP3 lists none of
//! them, so it reads the file up to its target. A file at the highest bitrate
//! its format allows says enough to do without: no frame can be larger, so
//! its count of frames fills its length only if every frame is that size.
//! The headers of those not here are then written instead of waited for, and
//! the same exact seek counts them.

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
    frames: u64,
    /// A header of the file, and the bytes of a frame that is not padded.
    header: u32,
    size: u64,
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
        let size = bytes / u64::from(rate);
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
        let begins = |frame: u64| from + frame * bytes / u64::from(rate);
        let expected = |at: u64, frame: u64| (0..=1).contains(&at.wrapping_sub(begins(frame)));
        if flags & 1 == 0 || all != count * samples || !expected(opened.audio_end, count) {
            return None;
        }

        let target = (start_ms.checked_mul(u64::from(rate))? / 1000 + delay) / samples;
        let frames = target.checked_sub(CHECKED).filter(|frames| *frames > 0)?;
        if target >= count || opened.has(from..begins(frames)) {
            return None;
        }
        let to = (begins(frames)..=begins(frames) + 1).find(|to| {
            let mut at = *to;
            (frames..=target).all(|frame| {
                let next = read(&mut file, at).map_or(0, u32::from_be_bytes);
                let here = expected(at, frame) && (next ^ header) & SHARED == 0;
                at += size + padding(next);
                here
            })
        })?;
        Some(Self {
            from,
            to,
            frames,
            header: header & !PADDED,
            size,
        })
    }

    /// Writes the bytes at `at`, inside these frames: a header where each
    /// begins, and nothing between them.
    pub(crate) fn write(&self, buffer: &mut [u8], at: u64) {
        let begins = |frame: u64| self.from + frame * (self.to - self.from) / self.frames;
        buffer.fill(0);
        let mut frame = ((at - self.from) / (self.size + 1)).saturating_sub(1);
        while begins(frame) < at + buffer.len() as u64 {
            let padded = begins(frame + 1) - begins(frame) > self.size;
            let header = self.header | if padded { PADDED } else { 0 };
            for (place, byte) in (begins(frame)..).zip(header.to_be_bytes()) {
                let slot = place.checked_sub(at).and_then(|i| usize::try_from(i).ok());
                if let Some(slot) = slot.and_then(|i| buffer.get_mut(i)) {
                    *slot = byte;
                }
            }
            frame += 1;
        }
    }
}
