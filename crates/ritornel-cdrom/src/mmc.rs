//! The commands of the MMC standard that a CD is read with, and what a drive's
//! complaints mean: for the systems that pass commands on to it.

use std::io;

use crate::{Beside, Failed};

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
fn sense(bytes: &[u8; SENSE_BYTES]) -> (u8, u8, u8) {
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
fn ask(drive: &impl Send, command: &[u8], answer: &mut [u8]) -> Result<usize, Failed> {
    let mut changes = 0;
    loop {
        match drive.send(command, answer)? {
            Sent::Done(count) => return Ok(count),
            Sent::Complaint(complaint)
                if sense(&complaint).0 == UNIT_ATTENTION && changes < CHANGES =>
            {
                changes += 1;
            }
            Sent::Complaint(complaint) => return Err(failed(&complaint)),
        }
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
fn read_command(sector: u32, count: u32, beside: Beside) -> [u8; 12] {
    const AUDIO_ONLY: u8 = 1 << 2;
    const USER_DATA: u8 = 0x10;
    let [a, b, c, d] = sector.to_be_bytes();
    let [_, x, y, z] = count.to_be_bytes();
    let areas = USER_DATA | if beside.c2 { 0x02 } else { 0 };
    let subchannel = u8::from(beside.subchannel);
    [0xBE, AUDIO_ONLY, a, b, c, d, x, y, z, areas, subchannel, 0]
}

/// Fills `into` with sectors, all of them or none.
pub(crate) fn read(
    drive: &impl Send,
    sector: u32,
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
            read(&drive, 0, 1, Beside::default(), &mut [0; 2352])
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
}
