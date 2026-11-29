//! The current user's default locale name for formatting dates and times.

use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
use windows_sys::Win32::System::SystemServices::LOCALE_NAME_MAX_LENGTH;

/// The locale name, including its region when Windows supplies one.
pub fn user_locale() -> Option<String> {
    let mut name = [0_u16; LOCALE_NAME_MAX_LENGTH as usize];
    // SAFETY: the buffer holds the stated number of UTF-16 code units.
    // Windows returns the length including the terminator, or zero on failure.
    let written = unsafe { GetUserDefaultLocaleName(name.as_mut_ptr(), name.len() as i32) };
    let units = name
        .get(..usize::try_from(written).ok()?)?
        .strip_suffix(&[0])?;
    String::from_utf16(units)
        .ok()
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_locale_returns_a_non_empty_name_without_nuls() {
        let locale = user_locale().expect("Windows reports a default user locale");
        assert!(!locale.is_empty());
        assert!(!locale.contains('\0'), "{locale:?}");
    }
}
