//! Where a file's covers are, so that playing one still on its way need not
//! wait for them. See "Progressive masters" in docs/internals/playback.md.

use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;

/// The pixels of the covers before the audio of a FLAC or an MP3, up to the
/// first that `passes_over` says to wait for. Every size around them stays, so a
/// decoder shown nothing in their place reads the rest as it was.
///
/// Where there are any, all up to the audio has been looked at, whatever is waited
/// for: opened again once more of it has come, the file is not found to be in doubt.
///
/// `None` where anything says that Symphonia might take a frame to end elsewhere,
/// or past the `len` bytes there are: then all of the file is read.
pub(crate) fn covers(
    file: &mut (impl Read + Seek),
    len: u64,
    passes_over: impl Fn(Range<u64>) -> bool,
) -> Option<Vec<Range<u64>>> {
    let (mut found, mut waits) = (Vec::new(), false);
    // Whether any is passed over so far.
    let mut passed = |pixels: Range<u64>| {
        waits = waits || !passes_over(pixels.clone());
        if !waits {
            found.push(pixels);
        }
        !found.is_empty()
    };
    let mut at = 0;
    let head = read::<10>(file, 0)?;
    if head.starts_with(b"ID3") {
        // No flags: not unsynchronised, and with no extended header or footer.
        let [_, _, _, version @ 3..=4, 0, 0, size @ ..] = head else {
            return None;
        };
        let tag = 10 + number(size, 7)?;
        at = 10;
        while at + 10 <= tag {
            let [name @ .., a, b, c, d, flags, more] = read::<10>(file, at)?;
            // Padding, to the end of the tag.
            if name == [0; 4] {
                break;
            }
            let body = at + 10;
            at = body + number([a, b, c, d], if version == 3 { 8 } else { 7 })?;
            let odd = |c: &u8| !c.is_ascii_uppercase() && !c.is_ascii_digit();
            if name.iter().any(odd) || (flags, more) != (0, 0) || at > tag {
                return None;
            }
            if name == *b"APIC" && !passed(body..at) {
                return Some(Vec::new());
            }
        }
        at = tag;
    }
    if read(file, at)? == *b"fLaC" {
        at += 4;
        loop {
            let [kind, a, b, c] = read(file, at)?;
            // Past the block's size, and if it is a picture's, past its type.
            let mut pixels = at + 8;
            at += 4 + number([0, a, b, c], 8)?;
            if at > len {
                return None;
            }
            if kind & 0x7f == 6 {
                // Two texts, each after its length, and five numbers.
                for _ in 0..2 {
                    if pixels + 4 > at {
                        return None;
                    }
                    pixels += 4 + number(read(file, pixels)?, 8)?;
                }
                pixels += 20;
                if pixels > at {
                    return None;
                }
                if !passed(pixels..at) {
                    return Some(Vec::new());
                }
            }
            if kind & 0x80 != 0 {
                break;
            }
        }
    }
    Some(found)
}

fn read<const N: usize>(file: &mut (impl Read + Seek), at: u64) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    file.seek(SeekFrom::Start(at)).ok()?;
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

/// A number of this many bits a byte. Where a byte has more, some readers leave
/// them out and some count them, so it is none.
fn number(digits: [u8; 4], bits: u32) -> Option<u64> {
    let mut digits = digits.iter().map(|digit| u64::from(*digit));
    digits.try_fold(0, |sum, digit| {
        (digit >> bits == 0).then_some((sum << bits) | digit)
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::decode::{ByteSource, DecodeError, Opened, Source};

    const PIXELS: usize = 200_000;

    /// A file in memory, and which of its bytes were read.
    #[derive(Debug, Default)]
    struct Bytes {
        bytes: Vec<u8>,
        read: Mutex<Vec<Range<u64>>>,
    }

    impl ByteSource for Bytes {
        fn read_at(&self, buffer: &mut [u8], at: u64) -> std::io::Result<usize> {
            let mut rest = self.bytes.get(at as usize..).unwrap_or_default();
            let read = rest.read(buffer)?;
            self.read.lock().unwrap().push(at..at + read as u64);
            Ok(read)
        }
        fn unchanged(&self) -> Result<(), DecodeError> {
            Ok(())
        }
    }

    /// What a file plays: its samples and tags, or why it does not, and how
    /// many of its bytes were read for it.
    fn played(name: &str, bytes: &[u8], passes: bool) -> (String, Vec<f32>, usize) {
        let source = Arc::new(Bytes {
            bytes: bytes.to_vec(),
            ..Bytes::default()
        });
        let mut samples = Vec::new();
        let mut play = || {
            let opened = Opened::from_bytes(Path::new(name), source.clone(), bytes.len() as u64)?
                .passing_over(|_| passes)?;
            let mut playing = Source::of(&opened, 0)?;
            while playing.next_frames()? {
                samples.extend_from_slice(playing.frames());
            }
            Ok::<_, DecodeError>((playing.info.clone(), playing.tags, playing.bad_packets))
        };
        let how = format!("{:?}", play());
        let mut read = vec![false; bytes.len()];
        for range in source.read.lock().unwrap().iter() {
            read[range.start as usize..range.end as usize].fill(true);
        }
        (how, samples, read.iter().filter(|read| **read).count())
    }

    /// Holds a file to what a decoder that reads all of it plays. How many
    /// fewer bytes were read.
    fn saved(name: &str, bytes: &[u8]) -> usize {
        let (how, samples, all) = played(name, bytes, false);
        let (now, passed, some) = played(name, bytes, true);
        assert_eq!(now, how, "{name}");
        assert!(passed == samples, "{name}: other samples");
        all.saturating_sub(some)
    }

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(Path::new("../../fixtures/audio").join(name)).unwrap()
    }

    fn sized(size: usize, rest: &[&[u8]]) -> Vec<u8> {
        [&(size as u32).to_be_bytes()[..], &rest.concat()].concat()
    }

    /// A FLAC's picture block, whose picture says it is `says` bytes long.
    fn block(last: bool, says: usize) -> Vec<u8> {
        let mime = b"image/png";
        let body = [
            sized(3, &[]),
            sized(mime.len(), &[mime]),
            sized(5, &[b"cover"]),
            [0, 0, 2, 88, 0, 0, 2, 88, 0, 0, 0, 24, 0, 0, 0, 0].to_vec(),
            sized(says, &[&[0xab; PIXELS]]),
        ]
        .concat();
        let head = (u32::from(last) << 31 | 6 << 24 | body.len() as u32).to_be_bytes();
        [&head[..], &body].concat()
    }

    /// `rg.flac` with these blocks after its first.
    fn flac(blocks: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = fixture("rg.flac");
        bytes.splice(42..42, blocks.concat());
        bytes
    }

    /// `rg.flac` with nothing between its first block and this last one.
    fn flac_ending_in(last: Vec<u8>) -> Vec<u8> {
        let mut bytes = fixture("rg.flac");
        let (mut end, mut ended) = (4, false);
        while !ended {
            ended = bytes[end] & 0x80 != 0;
            let size = [0, bytes[end + 1], bytes[end + 2], bytes[end + 3]];
            end += 4 + u32::from_be_bytes(size) as usize;
        }
        bytes.splice(42..end, last);
        bytes
    }

    fn syncsafe(size: usize) -> [u8; 4] {
        [21, 14, 7, 0].map(|shift| ((size >> shift) & 127) as u8)
    }

    /// An ID3 tag: a cover, which says it is `says` longer than it is, and
    /// a gain after it.
    fn id3(version: u8, flags: u8, says: usize) -> Vec<u8> {
        let frame = |name: &[u8], body: &[&[u8]], more: usize| {
            let body = body.concat();
            let size = body.len() + more;
            let size = if version == 3 {
                (size as u32).to_be_bytes()
            } else {
                syncsafe(size)
            };
            [name, &size, &[0, 0], &body].concat()
        };
        let cover = [&b"\0image/png\0\x03cover\0"[..], &[0xab; PIXELS]];
        let gain = [&b"\0REPLAYGAIN_TRACK_GAIN\0-7.03 dB"[..]];
        let frames = [frame(b"APIC", &cover, says), frame(b"TXXX", &gain, 0)].concat();
        [
            b"ID3",
            &[version, 0, flags][..],
            &syncsafe(frames.len()),
            &frames,
        ]
        .concat()
    }

    #[test]
    fn covers_are_passed_over_and_nothing_else_changes() {
        let padding = [&[1, 0, 32, 0][..], &[0; 8192]].concat();
        let mp3 = |tag: Vec<u8>| [tag, fixture("a.mp3")].concat();
        let cover = || block(false, PIXELS);
        for (name, bytes, covers) in [
            ("one.flac", flac(&[cover()]), 1),
            (
                "several.flac",
                flac(&[cover(), padding, cover(), cover()]),
                3,
            ),
            ("last.flac", flac_ending_in(block(true, PIXELS)), 1),
            ("tagged.flac", [id3(3, 0, 0), flac(&[cover()])].concat(), 2),
            ("v3.mp3", mp3(id3(3, 0, 0)), 1),
            ("v4.mp3", mp3(id3(4, 0, 0)), 1),
        ] {
            // The decoder steps back into the last of a cover for what is before the next.
            let saved = saved(name, &bytes);
            assert!(saved > covers * (PIXELS - 70_000), "{name}: {saved}");
        }
    }

    /// Where it is not sure where a frame ends, all is read, and the gain after a
    /// cover is applied as it is in the file once kept.
    #[test]
    fn frames_whose_end_is_in_doubt_are_read() {
        let mp3 = |tag: Vec<u8>| [tag, fixture("a.mp3")].concat();
        // A cover of 2 MiB whose size has a high bit, which Symphonia leaves out.
        let frame = |size: [u8; 4], body: &[u8]| [&b"APIC"[..], &size, &[0, 0], body].concat();
        let gain = b"TXXX\0\0\0\x20\0\0\0REPLAYGAIN_TRACK_GAIN\0-7.03 dB";
        let cover = frame(
            [1, 0, 0, 0x80],
            &[&b"\0image/png\0\x03\0"[..], &[0xab; 2 << 20]].concat()[..2 << 20],
        );
        let body = [&cover, &gain[..], &[0; 256]].concat();
        let high = [&b"ID3\x04\0\0"[..], &syncsafe(body.len()), &body].concat();
        let edited = |version, at: usize, to: &[u8]| {
            let mut tag = id3(version, 0, 0);
            tag[at..at + to.len()].copy_from_slice(to);
            tag
        };
        let plain = (PIXELS as u32 + 18).to_be_bytes();
        for (name, tag, gains) in [
            ("a high bit in a frame's size", high, true),
            ("a high bit in the tag's size", edited(4, 6, &[0x80]), true),
            (
                "2.3 with a synchsafe size",
                edited(3, 14, &syncsafe(PIXELS + 18)),
                false,
            ),
            ("2.4 with a plain size", edited(4, 14, &plain), false),
            ("a frame past the tag", id3(3, 0, 500), false),
            (
                "a name that is none",
                edited(3, 10 + 10 + 18 + PIXELS, b"txxx"),
                false,
            ),
            ("a grouped frame", edited(3, 19, &[0x20]), true),
            ("flags of no meaning", edited(3, 19, &[1]), false),
            ("an experimental tag", id3(3, 0x20, 0), true),
            ("a later 2.4", edited(4, 4, &[1]), true),
        ] {
            let bytes = mp3(tag);
            let (how, ..) = played("a.mp3", &bytes, false);
            assert_eq!(how.contains("-7.03"), gains, "{name}: {how}");
            assert_eq!(saved(name, &bytes), 0, "{name}");
        }
    }

    /// Nothing is read after the last block of a FLAC that would say that it ends past
    /// the file. After a tag, the next four bytes are.
    #[test]
    fn cover_that_ends_past_the_file_is_not_passed_over() {
        let found = |bytes: &[u8]| {
            let file = &mut std::io::Cursor::new(bytes);
            covers(file, bytes.len() as u64, |_| true)
        };
        let flac = flac_ending_in(block(true, PIXELS));
        let covers = found(&flac).unwrap();
        // Cut off right after it, and within it.
        let end = covers.last().unwrap().end as usize;
        assert_eq!(found(&flac[..end]), Some(covers));
        assert_eq!(found(&flac[..end - 1]), None);
        let mut long = flac;
        long[43] = 0xff;
        assert_eq!(found(&long), None);

        let size = (1 << 24) + 18;
        let frame = [&b"APIC"[..], &(size as u32).to_be_bytes(), &[0, 0]].concat();
        let head = [&b"ID3\x03\0\0"[..], &syncsafe(size + 10), &frame].concat();
        assert_eq!(found(&[head, vec![0xab; PIXELS]].concat()), None);
    }

    /// What comes after a cover that is waited for decides about one before it that is
    /// not: looked at later, it would put in doubt what was passed over already.
    #[test]
    fn nothing_is_passed_over_before_all_up_to_the_audio_was_looked_at() {
        let found = |bytes: &[u8], waits_for_first: bool| {
            let file = &mut std::io::Cursor::new(bytes);
            let first = std::cell::Cell::new(true);
            covers(file, bytes.len() as u64, |_| {
                first.replace(false) != waits_for_first
            })
        };
        let frame = |name: &[u8], flags: u8, size: usize| {
            [
                name,
                &(size as u32).to_be_bytes(),
                &[flags, 0],
                &vec![1; size],
            ]
            .concat()
        };
        let tag = |last: Vec<u8>| {
            let frames = [frame(b"APIC", 0, 900), frame(b"APIC", 0, 500), last].concat();
            [&b"ID3\x03\0\0"[..], &syncsafe(frames.len()), &frames].concat()
        };
        let mp3 = |flags| [tag(frame(b"TXXX", flags, 20)), fixture("a.mp3")].concat();
        let mut third = block(false, PIXELS);
        // A description longer than its block.
        third[4 + 17] = 1;
        let good = flac(&[block(false, PIXELS), block(false, PIXELS)]);
        let bad = flac(&[block(false, PIXELS), block(false, PIXELS), third]);
        for (name, sound, doubtful) in [("mp3", mp3(0), mp3(0x20)), ("flac", good, bad)] {
            assert_eq!(
                found(&sound, false).map(|found| found.len()),
                Some(1),
                "{name}"
            );
            assert_eq!(found(&doubtful, false), None, "{name}");
            // Nothing was passed over, and nothing more is looked at.
            assert_eq!(found(&doubtful, true), Some(Vec::new()), "{name}");
        }
    }

    #[test]
    fn tags_that_lie_or_are_damaged_play_as_they_did() {
        let mp3 = |tag: Vec<u8>| [tag, fixture("a.mp3")].concat();
        // Unsynchronised, 0xff is followed by a 0 that no size counts.
        let mut escaped = id3(3, 0x80, 0);
        let size = u32::from_be_bytes(*escaped[14..].first_chunk().unwrap());
        escaped[14..18].copy_from_slice(&(size - PIXELS as u32 / 2).to_be_bytes());
        let pixels = escaped.iter().position(|byte| *byte == 0xab).unwrap();
        escaped[pixels..pixels + PIXELS].copy_from_slice(&[0xff, 0].repeat(PIXELS / 2));
        let gain = played("gain.mp3", &mp3(escaped.clone()), false).0;
        assert!(gain.contains("-7.03"), "{gain}");
        // The length of the picture is then looked for in its pixels.
        let mut described = flac(&[block(false, PIXELS)]);
        described[42 + 4 + 17 + 2] = 8;
        let mut long = flac(&[block(false, PIXELS)]);
        long[43] = 0xff;
        let mut last = flac_ending_in(block(true, PIXELS));
        last[43] = 0xff;
        for (name, bytes) in [
            ("none.flac", fixture("rg.flac")),
            ("more-pixels.flac", flac(&[block(false, 2 * PIXELS)])),
            ("fewer-pixels.flac", flac(&[block(false, 5)])),
            ("past-the-end.flac", long),
            ("last-past-the-end.flac", last),
            ("past-the-tag.mp3", mp3(id3(3, 0, 500))),
            ("past-the-file.mp3", mp3(id3(4, 0, 1 << 27))),
            ("unsynchronised.mp3", mp3(escaped)),
            ("extended.mp3", mp3(id3(4, 0x40, 0))),
            ("long-description.flac", described),
            (
                "cut.flac",
                flac(&[block(false, PIXELS)])[..PIXELS / 2].to_vec(),
            ),
        ] {
            saved(name, &bytes);
        }
        // Any one byte of what is around the pictures, whatever it says.
        let mut draw = 1_u64;
        for (name, bytes) in [
            (
                "damaged.flac",
                flac(&[block(false, PIXELS), block(false, PIXELS)]),
            ),
            ("damaged.mp3", mp3(id3(3, 0, 0))),
            ("damaged-v4.mp3", mp3(id3(4, 0, 0))),
        ] {
            let around: Vec<usize> = (0..bytes.len()).filter(|at| bytes[*at] != 0xab).collect();
            for _ in 0..150 {
                draw = draw.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let mut damaged = bytes.clone();
                damaged[around[(draw >> 33) as usize % around.len()]] = (draw >> 24) as u8;
                saved(name, &damaged);
            }
        }
    }
}
