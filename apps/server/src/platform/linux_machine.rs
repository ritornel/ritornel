//! Linux: the machine's ID, as `machine-id(5)` defines it. It is built on
//! Linux, and for the tests on every Unix.

use std::path::Path;

/// The ID in the first of `files` that holds one: 32 hex digits that are not
/// all zero. A system not set up yet says `uninitialized`, and a container
/// image can hold an empty file or zeros, which every container of it would
/// share.
pub(super) fn id(files: &[impl AsRef<Path>]) -> Option<String> {
    files
        .iter()
        .filter_map(|file| std::fs::read_to_string(file).ok())
        .map(|text| text.trim().to_ascii_lowercase())
        .find(|id| {
            id.len() == 32
                && id.bytes().all(|byte| byte.is_ascii_hexdigit())
                && id.bytes().any(|byte| byte != b'0')
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;

    const ONE: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";
    const ZEROS: &str = "00000000000000000000000000000000";

    #[test]
    fn a_machine_id_is_32_hex_digits_that_are_not_all_zero() {
        let scratch = Scratch::new();
        let file = scratch.path().join("machine-id");
        let read = |text: &str| {
            std::fs::write(&file, text).unwrap();
            id(&[&file])
        };
        assert_eq!(read(&format!("{ONE}\n")).as_deref(), Some(ONE));
        assert_eq!(read(&ONE.to_uppercase()).as_deref(), Some(ONE));
        for not in [
            "",
            "\n",
            "uninitialized\n",
            ZEROS,
            &ONE[1..],
            &format!("{ONE}0"),
            &ONE.replace('f', "g"),
            "01234567-89ab-cdef-0123-456789abcdef",
        ] {
            assert_eq!(read(not), None, "{not:?}");
        }
        assert_eq!(id(&[scratch.path().join("missing")]), None);
    }

    #[test]
    fn the_first_file_that_holds_an_id_is_read() {
        let scratch = Scratch::new();
        let files = ["etc", "dbus"].map(|name| scratch.path().join(name));
        std::fs::write(&files[1], OTHER).unwrap();
        // Missing, and then with no ID in it.
        assert_eq!(id(&files).as_deref(), Some(OTHER));
        for none in ["", "uninitialized", ZEROS] {
            std::fs::write(&files[0], none).unwrap();
            assert_eq!(id(&files).as_deref(), Some(OTHER), "{none:?}");
        }
        std::fs::write(&files[0], ONE).unwrap();
        assert_eq!(id(&files).as_deref(), Some(ONE));
    }
}
