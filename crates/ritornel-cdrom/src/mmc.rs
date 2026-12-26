//! The commands of the MMC standard that a CD is read with, and what a drive's
//! complaints mean: for the systems that pass commands on to it.

use std::io;

use crate::{Beside, DriveCaps, Failed};

// Both pass-through backends provide these operations in exactly the same way.
#[cfg(any(target_os = "linux", windows))]
impl crate::system::Device {
    pub(crate) fn capabilities(&self) -> Result<Option<DriveCaps>, Failed> {
        mode_sense_2a(self)
    }

    pub(crate) fn cd_text(&self) -> Result<Option<Vec<u8>>, Failed> {
        read_cd_text(self)
    }

    pub(crate) fn media_catalog_number(&self) -> Result<Option<String>, Failed> {
        read_mcn(self)
    }

    pub(crate) fn track_isrc(&self, track: u8) -> Result<Option<String>, Failed> {
        read_isrc(self, track)
    }
}

/// Room for a complaint ("sense data").
pub(crate) const SENSE_BYTES: usize = 32;
/// More than the largest table of contents there can be.
const TOC_BYTES: u16 = 4096;
/// Times a command is sent again after a drive says only that something
/// changed: it says so once for each thing.
const CHANGES: usize = 4;

/// What came of a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sent {
    /// It was done, and gave this many bytes.
    Done(usize),
    /// The drive complained.
    Complaint([u8; SENSE_BYTES]),
}

/// How a system sends a drive a command, and has what it answers written.
pub(crate) trait Send {
    fn send(&self, command: &[u8], answer: &mut [u8]) -> Result<Sent, Failed>;
}

/// What a complaint says: its kind, and the two numbers that narrow it down.
pub(crate) fn sense(bytes: &[u8; SENSE_BYTES]) -> (u8, u8, u8) {
    // Two layouts are in use, told apart by the first byte.
    if matches!(bytes[0] & 0x7F, 0x72 | 0x73) {
        (bytes[1] & 0x0F, bytes[2], bytes[3])
    } else {
        (bytes[2] & 0x0F, bytes[12], bytes[13])
    }
}

const NOT_READY: u8 = 2;
const MEDIUM_ERROR: u8 = 3;
const HARDWARE_ERROR: u8 = 4;
const ILLEGAL_REQUEST: u8 = 5;
const UNIT_ATTENTION: u8 = 6;
const BLANK: u8 = 8;
const ABORTED: u8 = 0xB;

fn failed(complaint: &[u8; SENSE_BYTES]) -> Failed {
    match sense(complaint) {
        // No disc, a disc still coming up to speed, or one that may not be the
        // one that was there.
        (NOT_READY | UNIT_ATTENTION, ..) => Failed::Gone,
        (MEDIUM_ERROR | HARDWARE_ERROR | BLANK | ABORTED, ..) => Failed::Unreadable,
        // An address past the end, or a sector that is no audio.
        (ILLEGAL_REQUEST, 0x21 | 0x63 | 0x64, _) => Failed::Unreadable,
        (kind, code, more) => Failed::Other(io::Error::other(format!(
            "the drive refused ({kind:X}/{code:02X}/{more:02X})"
        ))),
    }
}

/// Sends a command, again if the drive only wanted to say that something
/// changed since it was last asked.
fn request(drive: &impl Send, command: &[u8], answer: &mut [u8]) -> Result<Sent, Failed> {
    let mut changes = 0;
    loop {
        match drive.send(command, answer)? {
            Sent::Complaint(complaint)
                if sense(&complaint).0 == UNIT_ATTENTION && changes < CHANGES =>
            {
                changes += 1;
            }
            reply => return Ok(reply),
        }
    }
}

fn ask(drive: &impl Send, command: &[u8], answer: &mut [u8]) -> Result<usize, Failed> {
    match request(drive, command, answer)? {
        Sent::Done(count) => Ok(count),
        Sent::Complaint(complaint) => Err(failed(&complaint)),
    }
}

/// An optional page or format can be absent even on a working drive.
fn optional<'a>(
    drive: &impl Send,
    command: &[u8],
    answer: &'a mut [u8],
) -> Result<Option<&'a [u8]>, Failed> {
    match request(drive, command, answer)? {
        Sent::Done(count) => answer.get(..count).map(Some).ok_or(Failed::Unreadable),
        Sent::Complaint(bytes) if sense(&bytes).0 == ILLEGAL_REQUEST => Ok(None),
        Sent::Complaint(bytes) => Err(failed(&bytes)),
    }
}

/// `TEST UNIT READY`: whether a disc is in the drive.
pub(crate) fn holds_disc(drive: &impl Send) -> bool {
    for _ in 0..=CHANGES {
        match drive.send(&[0; 6], &mut []) {
            Ok(Sent::Done(_)) => return true,
            Ok(Sent::Complaint(complaint)) => match sense(&complaint) {
                (UNIT_ATTENTION, ..) => {}
                // One that is there and not ready yet is in it all the same.
                (kind, code, _) => return kind == NOT_READY && code == 0x04,
            },
            Err(_) => return false,
        }
    }
    false
}

/// `INQUIRY`: a drive's maker, model and revision.
#[cfg(any(test, windows))]
pub(crate) fn names(drive: &impl Send) -> Result<(String, String, String), Failed> {
    let mut answer = [0; 36];
    ask(drive, &[0x12, 0, 0, 0, 36, 0], &mut answer)?;
    let text = |from: usize, to: usize| {
        let bytes = answer.get(from..to).unwrap_or_default();
        String::from_utf8_lossy(bytes)
            .trim_matches(['\0', ' '])
            .to_owned()
    };
    Ok((text(8, 16), text(16, 32), text(32, 36)))
}

/// Unit serial number from the INQUIRY vital product data page.
pub(crate) fn vpd_serial(bytes: &[u8]) -> Option<String> {
    let &[_, 0x80, hi, lo, ref data @ ..] = bytes else {
        return None;
    };
    let serial = data.get(..usize::from(u16::from_be_bytes([hi, lo])))?;
    let serial = str::from_utf8(serial).ok()?.trim_matches([' ', '\0']);
    (!serial.is_empty() && !serial.chars().any(char::is_control)).then(|| serial.to_owned())
}

#[cfg(any(test, windows))]
pub(crate) fn serial(drive: &impl Send) -> Option<String> {
    let mut answer = [0; 254];
    let count = ask(drive, &[0x12, 1, 0x80, 0, 254, 0], &mut answer).ok()?;
    vpd_serial(answer.get(..count)?)
}

/// MODE SENSE (10), current values of the capabilities and mechanical status page.
pub(crate) fn mode_sense_2a(drive: &impl Send) -> Result<Option<DriveCaps>, Failed> {
    let mut answer = [0; 512];
    let command = [0x5A, 0x08, 0x2A, 0, 0, 0, 0, 2, 0, 0];
    optional(drive, &command, &mut answer)?
        .map(|bytes| capabilities(bytes).ok_or(Failed::Unreadable))
        .transpose()
}

fn capabilities(bytes: &[u8]) -> Option<DriveCaps> {
    // Some drives include block descriptors even with DBD set.
    let &[hi, lo, _, _, _, _, a, b, ..] = bytes else {
        return None;
    };
    let end = 2 + usize::from(u16::from_be_bytes([hi, lo]));
    let start = 8 + usize::from(u16::from_be_bytes([a, b]));
    let page = bytes.get(start..end)?;
    let &[code, length, ..] = page else {
        return None;
    };
    // Ignore PS (parameters savable), but reject the subpage layout.
    if code & 0x7F != 0x2A {
        return None;
    }
    let &[_, _, _, _, audio, flags, _, _, s1, s2, _, _, b1, b2, ..] =
        page.get(..2 + usize::from(length))?
    else {
        return None;
    };
    let reported = |bytes| {
        let value = u16::from_be_bytes(bytes);
        (value != 0).then_some(value)
    };
    Some(DriveCaps {
        audio_play: audio & 1 != 0,
        accurate_stream: flags & 0x02 != 0,
        c2_pointers: flags & 0x10 != 0,
        max_read_speed_kbps: reported([s1, s2]),
        buffer_kib: reported([b1, b2]),
        lead_in_overread: true,
    })
}

/// `READ TOC/PMA/ATIP`, format 5. Ask for the header before the full page.
pub(crate) fn read_cd_text(drive: &impl Send) -> Result<Option<Vec<u8>>, Failed> {
    let command = |length: u16| {
        let [high, low] = length.to_be_bytes();
        [0x43, 0, 5, 0, 0, 0, 0, high, low, 0]
    };
    let mut header = [0; 4];
    let Some(&[hi, lo, _, _]) = optional(drive, &command(4), &mut header)? else {
        return Ok(None);
    };
    let declared = u16::from_be_bytes([hi, lo]);
    if declared <= 2 {
        return Ok(None);
    }
    // Include the length field and round up to an even transfer, capped at 0xFFFE.
    let length = (declared.saturating_add(3) & !1).min(crate::CD_TEXT_BYTES);
    let mut answer = vec![0; usize::from(length)];
    let Some(bytes) = optional(drive, &command(length), &mut answer)? else {
        return Ok(None);
    };
    let count = bytes.len();
    answer.truncate(count);
    crate::cd_text(answer)
}

/// READ SUB-CHANNEL with SubQ set. Both formats have a validity bit before
/// the code and a four-byte header whose length counts the following bytes.
fn subchannel(drive: &impl Send, format: u8, track: u8) -> Result<Option<String>, Failed> {
    let mut answer = [0; 24];
    let command = [0x42, 0, 0x40, format, 0, 0, track, 0, 24, 0];
    let Some(&[_, _, 0, 20, kind, _, number, _, valid, ref data @ ..]) =
        optional(drive, &command, &mut answer)?
    else {
        return Ok(None);
    };
    if kind != format || data.len() != 15 || valid & 0x80 == 0 {
        return Ok(None);
    }
    Ok(match format {
        2 => crate::mcn(data),
        3 if number == track => crate::isrc(data),
        _ => None,
    })
}

pub(crate) fn read_mcn(drive: &impl Send) -> Result<Option<String>, Failed> {
    subchannel(drive, 2, 0)
}

pub(crate) fn read_isrc(drive: &impl Send, track: u8) -> Result<Option<String>, Failed> {
    subchannel(drive, 3, track)
}

/// `READ TOC/PMA/ATIP`, format 2: every point of every session.
pub(crate) fn table_of_contents(drive: &impl Send) -> Result<Vec<u8>, Failed> {
    let [high, low] = TOC_BYTES.to_be_bytes();
    let mut answer = vec![0; usize::from(TOC_BYTES)];
    // Times as minutes and seconds, from the first session on.
    let command = [0x43, 0x02, 0x02, 0, 0, 0, 1, high, low, 0];
    let count = ask(drive, &command, &mut answer)?;
    answer.truncate(count);
    Ok(answer)
}

/// `READ CD` for sectors of audio.
fn read_command(sector: i32, count: u32, beside: Beside) -> [u8; 12] {
    const AUDIO_ONLY: u8 = 1 << 2;
    const USER_DATA: u8 = 0x10;
    let [a, b, c, d] = sector.to_be_bytes();
    let [_, x, y, z] = count.to_be_bytes();
    let areas = USER_DATA | if beside.c2 { 0x02 } else { 0 };
    let subchannel = u8::from(beside.subchannel);
    [0xBE, AUDIO_ONLY, a, b, c, d, x, y, z, areas, subchannel, 0]
}

/// Fills `into` with sectors, all of them or none.
pub(crate) fn read_cd(
    drive: &impl Send,
    sector: i32,
    count: u32,
    beside: Beside,
    into: &mut [u8],
) -> Result<(), Failed> {
    // Sent once: a drive that says something changed may hold another disc,
    // and whoever reads must look.
    match drive.send(&read_command(sector, count, beside), into)? {
        Sent::Done(read) if read == into.len() => Ok(()),
        Sent::Done(_) => Err(Failed::Unreadable),
        Sent::Complaint(complaint) => Err(failed(&complaint)),
    }
}

/// `SET CD SPEED`, in kilobytes a second.
#[cfg(any(test, windows))]
pub(crate) fn set_speed(drive: &impl Send, times: Option<u16>) -> Result<(), Failed> {
    // Playing speed is 176.4 kilobytes a second.
    let speed = times.map_or(u16::MAX, |times| {
        u16::try_from(u32::from(times) * 1764 / 10).unwrap_or(u16::MAX)
    });
    let [high, low] = speed.to_be_bytes();
    let command = [0xBB, 0, high, low, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0];
    ask(drive, &command, &mut []).map(drop)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// A drive that gives these answers in turn, and keeps what it was sent.
    struct Script {
        answers: RefCell<Vec<Sent>>,
        sent: RefCell<Vec<Vec<u8>>>,
    }

    impl Script {
        fn new(answers: &[Sent]) -> Self {
            Self {
                answers: RefCell::new(answers.iter().rev().copied().collect()),
                sent: RefCell::default(),
            }
        }
    }

    impl Send for Script {
        fn send(&self, command: &[u8], answer: &mut [u8]) -> Result<Sent, Failed> {
            self.sent.borrow_mut().push(command.to_vec());
            answer.fill(b'x');
            Ok(self
                .answers
                .borrow_mut()
                .pop()
                .expect("one command too many"))
        }
    }

    struct Reply<'a> {
        command: &'a [u8],
        bytes: &'a [u8],
    }

    impl Send for Reply<'_> {
        fn send(&self, command: &[u8], answer: &mut [u8]) -> Result<Sent, Failed> {
            assert_eq!(command, self.command);
            answer[..self.bytes.len()].copy_from_slice(self.bytes);
            Ok(Sent::Done(self.bytes.len()))
        }
    }

    fn complaint(kind: u8, code: u8) -> Sent {
        let mut bytes = [0; SENSE_BYTES];
        (bytes[0], bytes[2], bytes[12]) = (0x70, kind, code);
        Sent::Complaint(bytes)
    }

    #[test]
    fn read_asks_for_audio_with_what_is_wanted_beside_it() {
        let both = Beside {
            c2: true,
            subchannel: true,
        };
        assert_eq!(
            read_command(0x0001_0203, 23, both),
            [0xBE, 0x04, 0, 1, 2, 3, 0, 0, 23, 0x12, 1, 0]
        );
        let command = read_command(5, 1, Beside::default());
        assert_eq!((command[9], command[10]), (0x10, 0));
    }

    #[test]
    fn complaint_is_read_in_either_layout() {
        let mut other = [0; SENSE_BYTES];
        (other[0], other[1], other[2]) = (0x72, MEDIUM_ERROR, 0x11);
        assert_eq!(sense(&other), (MEDIUM_ERROR, 0x11, 0));
        assert!(matches!(failed(&other), Failed::Unreadable));
    }

    #[test]
    fn read_that_fails_says_whether_the_disc_or_the_drive_is_at_fault() {
        let read = |answer| {
            let drive = Script::new(&[answer]);
            read_cd(&drive, 0, 1, Beside::default(), &mut [0; 2352])
        };
        assert!(read(Sent::Done(2352)).is_ok());
        assert!(matches!(read(Sent::Done(100)), Err(Failed::Unreadable)));
        for (kind, code) in [(MEDIUM_ERROR, 0x11), (ILLEGAL_REQUEST, 0x21), (ABORTED, 0)] {
            let failed = read(complaint(kind, code));
            assert!(matches!(failed, Err(Failed::Unreadable)), "{kind}");
        }
        // No disc, and a disc that may be another.
        for (kind, code) in [(NOT_READY, 0x3A), (UNIT_ATTENTION, 0x28)] {
            assert!(matches!(read(complaint(kind, code)), Err(Failed::Gone)));
        }
        // A command the drive does not know.
        let refused = read(complaint(ILLEGAL_REQUEST, 0x20));
        assert!(matches!(refused, Err(Failed::Other(_))));
    }

    #[test]
    fn table_is_asked_for_again_after_a_change_is_announced() {
        let changed = complaint(UNIT_ATTENTION, 0x28);
        let drive = Script::new(&[changed, changed, Sent::Done(37)]);
        assert_eq!(table_of_contents(&drive).unwrap().len(), 37);
        assert_eq!(drive.sent.borrow()[0], [0x43, 2, 2, 0, 0, 0, 1, 16, 0, 0]);

        let endless = Script::new(&[changed; CHANGES + 1]);
        assert!(matches!(table_of_contents(&endless), Err(Failed::Gone)));
    }

    #[test]
    fn disc_still_spinning_up_is_in_the_drive_and_no_disc_is_not() {
        let spinning = complaint(NOT_READY, 0x04);
        assert!(holds_disc(&Script::new(&[Sent::Done(0)])));
        assert!(holds_disc(&Script::new(&[spinning, spinning])));
        let empty = complaint(NOT_READY, 0x3A);
        assert!(!holds_disc(&Script::new(&[empty, empty])));
    }

    #[test]
    fn names_are_taken_without_their_padding() {
        struct Named;
        impl Send for Named {
            fn send(&self, _: &[u8], answer: &mut [u8]) -> Result<Sent, Failed> {
                answer.copy_from_slice(b"\x05\x80\x02\x02\x1f\0\0\0Acme    DVD+-RW X1      1.02");
                Ok(Sent::Done(answer.len()))
            }
        }
        let found = names(&Named).unwrap();
        assert_eq!(found, ("Acme".into(), "DVD+-RW X1".into(), "1.02".into()));
    }

    #[test]
    fn speed_is_in_kilobytes_and_the_fastest_is_the_most_there_is() {
        let drive = Script::new(&[Sent::Done(0), Sent::Done(0)]);
        set_speed(&drive, Some(8)).unwrap();
        set_speed(&drive, None).unwrap();
        let sent = drive.sent.borrow();
        assert_eq!(sent[0][..4], [0xBB, 0, 0x05, 0x83]);
        assert_eq!(sent[1][..4], [0xBB, 0, 0xFF, 0xFF]);
    }

    #[test]
    fn read_cd_keeps_signed_addresses() {
        for (sector, bytes) in [
            (-150, [255, 255, 255, 106]),
            (-1, [255; 4]),
            (0, [0; 4]),
            (12345, [0, 0, 0x30, 0x39]),
        ] {
            let command = read_command(sector, 1, Beside::default());
            assert_eq!(&command[2..6], &bytes);
        }
    }

    const MODE_SENSE: &[u8] = &[0x5A, 8, 0x2A, 0, 0, 0, 0, 2, 0, 0];

    fn mode_page(descriptors: u8) -> Vec<u8> {
        let mut bytes = vec![0, 24 + descriptors, 0, 0, 0, 0, 0, descriptors];
        bytes.resize(8 + usize::from(descriptors), 0xCC);
        bytes.extend([
            0xAA, 16, 0, 0, 1, 0x12, 0, 0, 0x12, 0x34, 0, 0, 8, 0, 0, 0, 0, 0,
        ]);
        bytes
    }

    #[test]
    fn capabilities_follow_block_descriptors() {
        for length in [0, 8, 16] {
            let drive = Reply {
                command: MODE_SENSE,
                bytes: &mode_page(length),
            };
            assert_eq!(
                mode_sense_2a(&drive).unwrap(),
                Some(DriveCaps {
                    c2_pointers: true,
                    accurate_stream: true,
                    audio_play: true,
                    max_read_speed_kbps: Some(0x1234),
                    buffer_kib: Some(2048),
                    lead_in_overread: true,
                })
            );
        }
    }

    #[test]
    fn capabilities_use_only_the_advertised_bits() {
        let mut bytes = mode_page(0);
        bytes[12..22].fill(0);
        bytes[12] = 0xFE;
        for flags in [0xED, 0x02, 0x10] {
            bytes[13] = flags;
            assert_eq!(
                capabilities(&bytes),
                Some(DriveCaps {
                    c2_pointers: flags == 0x10,
                    accurate_stream: flags == 0x02,
                    lead_in_overread: true,
                    ..DriveCaps::default()
                })
            );
        }
    }

    #[test]
    fn invalid_mode_pages_do_not_advertise_features() {
        let good = mode_page(8);
        for n in 0..good.len() {
            assert!(capabilities(&good[..n]).is_none());
        }
        for (at, value) in [(1, 6), (6, 1), (16, 0x2B), (16, 0x6A), (17, 3), (17, 99)] {
            let mut bytes = good.clone();
            bytes[at] = value;
            let drive = Reply {
                command: MODE_SENSE,
                bytes: &bytes,
            };
            assert!(matches!(mode_sense_2a(&drive), Err(Failed::Unreadable)));
        }
    }

    fn text_reply(bytes: &[u8], lengths: &[usize]) -> Result<Option<Vec<u8>>, Failed> {
        struct Text<'a> {
            bytes: &'a [u8],
            lengths: RefCell<Vec<usize>>,
        }
        impl Send for Text<'_> {
            fn send(&self, command: &[u8], answer: &mut [u8]) -> Result<Sent, Failed> {
                let [hi, lo] = u16::try_from(answer.len()).unwrap().to_be_bytes();
                assert_eq!(command, [0x43, 0, 5, 0, 0, 0, 0, hi, lo, 0]);
                self.lengths.borrow_mut().push(answer.len());
                let count = self.bytes.len().min(answer.len());
                answer[..count].copy_from_slice(&self.bytes[..count]);
                Ok(Sent::Done(count))
            }
        }

        let drive = Text {
            bytes,
            lengths: RefCell::default(),
        };
        let result = read_cd_text(&drive);
        assert_eq!(*drive.lengths.borrow(), lengths);
        result
    }

    #[test]
    fn cd_text_keeps_header_without_transfer_padding() {
        let mut bytes = [0; 36];
        bytes[1] = 20;
        bytes[4] = 0x80;
        assert_eq!(text_reply(&bytes, &[4, 22]).unwrap().unwrap(), &bytes[..22]);
        assert!(matches!(
            text_reply(&bytes[..21], &[4, 22]),
            Err(Failed::Unreadable)
        ));
        bytes[1] = 21;
        assert_eq!(text_reply(&bytes, &[4, 24]).unwrap().unwrap(), &bytes[..23]);
    }

    #[test]
    fn cd_text_probes_before_requesting_an_even_transfer() {
        assert!(text_reply(&[], &[4]).unwrap().is_none());
        assert!(text_reply(&[0, 2, 0, 0], &[4]).unwrap().is_none());
        assert!(text_reply(&[0; 10], &[4]).unwrap().is_none());
        let too_long = text_reply(&[255, 255, 0, 0], &[4, 65534]);
        assert!(matches!(too_long, Err(Failed::Unreadable)));
    }

    #[test]
    fn unsupported_optional_commands_are_distinct_from_losing_the_disc() {
        let drive = Script::new(&[complaint(ILLEGAL_REQUEST, 0x24); 4]);
        assert!(read_cd_text(&drive).unwrap().is_none());
        assert!(mode_sense_2a(&drive).unwrap().is_none());
        assert!(read_mcn(&drive).unwrap().is_none());
        assert!(read_isrc(&drive, 1).unwrap().is_none());
        let gone = Script::new(&[complaint(NOT_READY, 0x3A)]);
        assert!(matches!(read_cd_text(&gone), Err(Failed::Gone)));
    }

    #[test]
    fn subchannel_codes_need_valid_flags_and_characters() {
        for (format, track, code) in [(2, 0, "0123456789012"), (3, 7, "USABC2412345")] {
            let command = [0x42, 0, 0x40, format, 0, 0, track, 0, 24, 0];
            let read = |bytes: &[u8]| {
                let drive = Reply {
                    command: &command,
                    bytes,
                };
                if format == 2 {
                    read_mcn(&drive).unwrap()
                } else {
                    read_isrc(&drive, track).unwrap()
                }
            };
            let mut bytes = [0; 24];
            bytes[3] = 20;
            bytes[4] = format;
            bytes[6] = track;
            bytes[8] = 0x80;
            bytes[9..9 + code.len()].copy_from_slice(code.as_bytes());
            assert_eq!(read(&bytes).as_deref(), Some(code));
            assert!(read(&bytes[..23]).is_none());
            for (at, value) in [(3, 0), (4, 1), (8, 0x7F), (9, b'-'), (20, 0xFF)] {
                let mut bad = bytes;
                bad[at] = value;
                assert!(read(&bad).is_none());
            }
            if format == 2 {
                bytes[21] = b'X';
            } else {
                bytes[6] = 8;
            }
            assert!(read(&bytes).is_none());
        }
    }

    #[test]
    fn serial_uses_the_declared_page_only() {
        let drive = Reply {
            command: &[0x12, 1, 0x80, 0, 254, 0],
            bytes: b"\x05\x80\0\x06 X123 bad",
        };
        assert_eq!(serial(&drive).as_deref(), Some("X123"));
        assert!(vpd_serial(b"\x05\x80\0\x09short").is_none());
        assert!(vpd_serial(b"\x05\x83\0\x03bad").is_none());
        assert!(vpd_serial(b"\x05\x80\0\x03   ").is_none());
    }
}
