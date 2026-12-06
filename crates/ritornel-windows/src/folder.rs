//! Opening a name relative to an open folder, as Unix's `openat` does, and
//! listing a folder by its handle. Nothing is found again by a path from
//! elsewhere, so a folder above that is renamed, or replaced by a link or
//! a junction, changes nothing that is reached through the handle.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    NtCreateFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError,
    UNICODE_STRING,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, GetKernelObjectSecurity, GetSecurityDescriptorControl,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
    SetKernelObjectSecurity, UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO,
    FILE_GENERIC_READ, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FileDispositionInfo, FileFullDirectoryInfo,
    FileFullDirectoryRestartInfo, GetFileInformationByHandleEx, READ_CONTROL, SYNCHRONIZE,
    SetFileInformationByHandle, WRITE_DAC,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

/// What a name is opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Open {
    /// A folder, to list and to open names in. Anything else is refused,
    /// as `ERROR_DIRECTORY`.
    Folder,
    /// Anything, to read.
    Read,
    /// Anything, to read its attributes only.
    Attributes,
}

/// Opens `name`, a single name, in the folder `dir` is open on, relative to
/// that handle. A link or a junction at `name` is followed only if
/// `follow` says to: if not, the link itself is opened. What is opened may
/// still be read, written, renamed and deleted by others. A name that is
/// empty, `.` or `..`, or holds a separator, a colon or a NUL, is refused.
pub fn open_in(dir: &File, name: &OsStr, open: Open, follow: bool) -> io::Result<File> {
    let (access, mut options) = match open {
        Open::Folder => (
            FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_DIRECTORY_FILE,
        ),
        Open::Read => (FILE_GENERIC_READ, 0),
        Open::Attributes => (FILE_READ_ATTRIBUTES | SYNCHRONIZE, 0),
    };
    if !follow {
        options |= FILE_OPEN_REPARSE_POINT;
    }
    open_in_raw(
        dir,
        name,
        access,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        options | FILE_SYNCHRONOUS_IO_NONALERT,
    )
}

/// Opens a configured root directory at `path` (following symlinks on the root itself),
/// pinning a handle so every child operation inside stays link-safe.
pub fn open_root(path: &Path) -> io::Result<File> {
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    if !file.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "target is not a directory",
        ));
    }
    Ok(file)
}

/// Opens a regular non-link file `name` inside `dir` for reading without following reparse points.
pub fn open_pinned_file_in(dir: &File, name: &OsStr) -> io::Result<File> {
    let file = open_in_raw(
        dir,
        name,
        FILE_GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
    )?;
    if crate::file::is_link(&file)? || !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected regular file",
        ));
    }
    Ok(file)
}

/// Opens or creates a regular non-link lock file without truncating or following reparse points.
pub fn open_lock_file(path: &Path) -> io::Result<File> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() || !m.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "lock target is not a regular file",
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if crate::file::is_link(&file)? || !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "lock target is not a regular file",
        ));
    }
    Ok(file)
}

fn read_dacl(handle: &File) -> io::Result<(Vec<u8>, u32)> {
    let mut needed = 0u32;
    // SAFETY: queries required buffer length for the handle's DACL.
    unsafe {
        GetKernelObjectSecurity(
            handle.as_raw_handle() as HANDLE,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` is at least `needed` bytes and writable for `GetKernelObjectSecurity`.
    let ok = unsafe {
        GetKernelObjectSecurity(
            handle.as_raw_handle() as HANDLE,
            DACL_SECURITY_INFORMATION,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut control = 0u16;
    let mut rev = 0u32;
    // SAFETY: `buf` holds a valid security descriptor returned by `GetKernelObjectSecurity`.
    let got_ctrl = unsafe {
        GetSecurityDescriptorControl(buf.as_ptr() as PSECURITY_DESCRIPTOR, &mut control, &mut rev)
    };
    if got_ctrl == 0 {
        return Err(io::Error::last_os_error());
    }
    let flags = DACL_SECURITY_INFORMATION
        | if (control & SE_DACL_PROTECTED) != 0 {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
    Ok((buf, flags))
}

fn write_dacl(handle: &File, sd: &[u8], flags: u32) -> io::Result<()> {
    // SAFETY: `handle` is open with `WRITE_DAC` and `sd` is a valid security descriptor.
    let ok = unsafe {
        SetKernelObjectSecurity(
            handle.as_raw_handle() as HANDLE,
            flags,
            sd.as_ptr() as PSECURITY_DESCRIPTOR,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Copies any existing non-link empty target directory's full DACL onto `to`
/// before sensitive files are staged into `to`.
pub fn copy_dacl_if_present(from_target: &Path, to_dir: &Path) -> io::Result<()> {
    let meta = match std::fs::symlink_metadata(from_target) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(m) => m,
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists));
    }
    let from_handle = std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | READ_CONTROL | SYNCHRONIZE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(from_target)?;
    if crate::file::is_link(&from_handle)? || !list(&from_handle)?.is_empty() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists));
    }
    let (sd, dacl_flags) = read_dacl(&from_handle)?;
    let to_handle = std::fs::OpenOptions::new()
        .access_mode(WRITE_DAC | SYNCHRONIZE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(to_dir)?;
    write_dacl(&to_handle, &sd, dacl_flags)
}

/// Replaces missing or empty `to` with `from`, preserving any existing `to` DACL.
pub fn replace_empty_dir(from: &Path, to: &Path) -> io::Result<()> {
    let meta = match std::fs::symlink_metadata(to) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return crate::file::rename_through(from, to);
        }
        Err(e) => return Err(e),
        Ok(m) => m,
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists));
    }
    let to_handle = std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | READ_CONTROL | DELETE | SYNCHRONIZE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(to)?;
    if crate::file::is_link(&to_handle)? || !list(&to_handle)?.is_empty() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists));
    }
    let (sd, dacl_flags) = read_dacl(&to_handle)?;

    let from_dir = std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | WRITE_DAC | SYNCHRONIZE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(from)?;
    for entry in list(&from_dir)? {
        let child = open_in_raw(
            &from_dir,
            &entry.name,
            WRITE_DAC | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        )?;
        write_dacl(&child, &sd, dacl_flags)?;
    }
    write_dacl(&from_dir, &sd, dacl_flags)?;
    drop(from_dir);
    drop(to_handle);

    std::fs::remove_dir(to)?;
    if let Err(err) = crate::file::rename_through(from, to) {
        if std::fs::create_dir(to).is_ok()
            && let Ok(recreated) = std::fs::OpenOptions::new()
                .access_mode(WRITE_DAC)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(to)
        {
            let _ = write_dacl(&recreated, &sd, dacl_flags);
        }
        return Err(err);
    }
    Ok(())
}

/// Opens a single non-link subdirectory `name` inside `dir` with non-zero list
/// access and no delete/rename sharing (`FILE_SHARE_READ | FILE_SHARE_WRITE`).
pub fn open_pinned_in(dir: &File, name: &OsStr) -> io::Result<File> {
    let file = open_in_raw(
        dir,
        name,
        FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
    )?;
    if crate::file::is_link(&file)? || !file.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "target is not a regular directory",
        ));
    }
    Ok(file)
}

/// Opens `name` inside `dir` without following reparse points, checks its type
/// and optional volume+file ID on the open handle, and marks it for deletion.
pub fn delete_verified_in(
    dir: &File,
    name: &OsStr,
    expected_id: Option<(u64, u64)>,
    is_dir: bool,
) -> io::Result<()> {
    let dir_flag = if is_dir { FILE_DIRECTORY_FILE } else { 0 };
    let file = open_in_raw(
        dir,
        name,
        DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        0,
        dir_flag | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
    )?;
    if crate::file::is_link(&file)? || file.metadata()?.is_dir() != is_dir {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "entry type mismatch before delete",
        ));
    }
    if let Some(expected) = expected_id
        && crate::file::id_of(&file)? != expected
    {
        return Err(io::Error::other(
            "directory identity changed before removal",
        ));
    }
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    let size = u32::try_from(std::mem::size_of::<FILE_DISPOSITION_INFO>()).unwrap_or(u32::MAX);
    // SAFETY: `file` is open with `DELETE`, `info` is valid for `size` bytes.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            FileDispositionInfo,
            (&raw const info).cast(),
            size,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn open_in_raw(
    dir: &File,
    name: &OsStr,
    access: u32,
    share: u32,
    options: u32,
) -> io::Result<File> {
    let wide: Vec<u16> = name.encode_wide().collect();
    let plain = !wide.is_empty()
        && name != "."
        && name != ".."
        && !wide
            .iter()
            .any(|&unit| [0, u16::from(b'\\'), u16::from(b'/'), u16::from(b':')].contains(&unit));
    let bytes = u16::try_from(wide.len() * 2).ok().filter(|_| plain);
    let Some(bytes) = bytes else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a single name",
        ));
    };
    let object = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: wide.as_ptr().cast_mut(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: u32::try_from(std::mem::size_of::<OBJECT_ATTRIBUTES>()).unwrap_or(u32::MAX),
        RootDirectory: dir.as_raw_handle() as HANDLE,
        ObjectName: &object,
        // Win32 names are matched without regard to case.
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut handle: HANDLE = std::ptr::null_mut();
    // SAFETY: plain data, for which all zeroes is valid.
    let mut status: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a value that outlives the call, and the
    // name's buffer holds `bytes` bytes.
    let done = unsafe {
        NtCreateFile(
            &mut handle,
            access,
            &attributes,
            &mut status,
            std::ptr::null(),
            0,
            share,
            FILE_OPEN,
            options,
            std::ptr::null(),
            0,
        )
    };
    if done < 0 {
        // SAFETY: a plain conversion of one status code.
        let code = unsafe { RtlNtStatusToDosError(done) };
        return Err(io::Error::from_raw_os_error(
            i32::try_from(code).unwrap_or(i32::MAX),
        ));
    }
    // SAFETY: the call succeeded, so `handle` is open and now owned here.
    Ok(unsafe { File::from_raw_handle(handle as _) })
}

/// One entry in a folder's listing, as the folder records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: OsString,
    /// Its `FILE_ATTRIBUTE_*` flags.
    pub attributes: u32,
    /// Its reparse tag, if it is a reparse point.
    pub reparse_tag: Option<u32>,
}

impl Entry {
    /// Whether it is a link: a symbolic link, a junction, or another
    /// reparse point that names somewhere else, as `file::is_link` says.
    pub fn is_link(&self) -> bool {
        self.reparse_tag.is_some_and(crate::file::names_elsewhere)
    }

    /// Whether it is a folder, and not a link to one.
    pub fn is_folder(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 && !self.is_link()
    }
}

/// Every entry in the folder `dir` is open on, but `.` and `..`, read from
/// the handle. `dir` must be open to list, as `Open::Folder` opens it.
pub fn list(dir: &File) -> io::Result<Vec<Entry>> {
    use std::mem::offset_of;
    // Room for many entries at once, in words, so that each record is
    // aligned as the call asks.
    let mut buffer = vec![0u64; 8 * 1024];
    let size = u32::try_from(buffer.len() * 8).unwrap_or(u32::MAX);
    let mut class = FileFullDirectoryRestartInfo;
    let mut entries = Vec::new();
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "a malformed folder listing");
    loop {
        // SAFETY: the handle is open for the call, and the buffer holds
        // `size` bytes.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                dir.as_raw_handle() as HANDLE,
                class,
                buffer.as_mut_ptr().cast(),
                size,
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            let code = |code: u32| error.raw_os_error() == i32::try_from(code).ok();
            // The root of a drive has no `.` or `..`: empty, it has nothing
            // to list from the start.
            let empty_root = class == FileFullDirectoryRestartInfo && code(ERROR_FILE_NOT_FOUND);
            if code(ERROR_NO_MORE_FILES) || empty_root {
                return Ok(entries);
            }
            return Err(error);
        }
        class = FileFullDirectoryInfo;
        let bytes: Vec<u8> = buffer.iter().flat_map(|word| word.to_ne_bytes()).collect();
        let mut at: usize = 0;
        loop {
            let field = |offset: usize| {
                let start = at.checked_add(offset).ok_or_else(malformed)?;
                bytes
                    .get(start..start.checked_add(4).ok_or_else(malformed)?)
                    .and_then(|field| field.try_into().ok())
                    .map(u32::from_ne_bytes)
                    .ok_or_else(malformed)
            };
            let next = field(offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset))?;
            let attributes = field(offset_of!(FILE_FULL_DIR_INFO, FileAttributes))?;
            let length = usize::try_from(field(offset_of!(FILE_FULL_DIR_INFO, FileNameLength))?)
                .map_err(|_| malformed())?;
            // The reparse tag of a reparse point is where the size of its
            // extended attributes would be.
            let tag = field(offset_of!(FILE_FULL_DIR_INFO, EaSize))?;
            let start = at
                .checked_add(offset_of!(FILE_FULL_DIR_INFO, FileName))
                .ok_or_else(malformed)?;
            let end = start.checked_add(length).ok_or_else(malformed)?;
            if length % 2 != 0 {
                return Err(malformed());
            }
            let name: Vec<u16> = bytes
                .get(start..end)
                .ok_or_else(malformed)?
                .as_chunks::<2>()
                .0
                .iter()
                .map(|unit| u16::from_ne_bytes(*unit))
                .collect();
            let name = OsString::from_wide(&name);
            if name != "." && name != ".." {
                entries.push(Entry {
                    name,
                    attributes,
                    reparse_tag: (attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0).then_some(tag),
                });
            }
            if next == 0 {
                break;
            }
            let next = usize::try_from(next).map_err(|_| malformed())?;
            at = at.checked_add(next).ok_or_else(malformed)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    fn scratch() -> std::path::PathBuf {
        tempfile::Builder::new()
            .prefix("ritornel-windows-folder-")
            .tempdir()
            .unwrap()
            .keep()
    }

    fn open_dir(path: &std::path::Path) -> File {
        std::fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap()
    }

    #[test]
    fn a_folder_is_listed_and_opened_in_by_its_handle_after_it_is_renamed() {
        let dir = scratch();
        std::fs::create_dir_all(dir.join("held/inner")).unwrap();
        std::fs::write(dir.join("held/01.flac"), b"12345").unwrap();
        std::fs::write(dir.join("held/Long name with spaces.flac"), b"x").unwrap();
        let held = open_dir(&dir.join("held"));
        // Renamed, and another folder made at its old path: the handle
        // still reaches the one it was opened on.
        std::fs::rename(dir.join("held"), dir.join("moved")).unwrap();
        std::fs::create_dir(dir.join("held")).unwrap();
        let mut names: Vec<(OsString, bool)> = list(&held)
            .unwrap()
            .into_iter()
            .map(|entry| (entry.name.clone(), entry.is_folder()))
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                (OsString::from("01.flac"), false),
                (OsString::from("Long name with spaces.flac"), false),
                (OsString::from("inner"), true),
            ]
        );
        let mut file = open_in(&held, OsStr::new("01.FLAC"), Open::Read, false).unwrap();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes).unwrap();
        assert_eq!(bytes, b"12345");
        let inner = open_in(&held, OsStr::new("inner"), Open::Folder, false).unwrap();
        assert!(list(&inner).unwrap().is_empty());
        let error = open_in(&held, OsStr::new("01.flac"), Open::Folder, false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotADirectory, "{error:?}");
        let error = open_in(&held, OsStr::new("gone.flac"), Open::Read, false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error:?}");
        for name in ["", ".", "..", "inner\\x", "a/b", "01.flac:stream"] {
            let error = open_in(&held, OsStr::new(name), Open::Read, false).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{name}");
        }
        drop((held, inner, file));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_junction_is_listed_as_a_link_and_opened_as_one_unless_followed() {
        let dir = scratch();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        std::fs::write(dir.join("outside/escaped.flac"), b"x").unwrap();
        std::fs::create_dir(dir.join("root")).unwrap();
        let done = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(dir.join("root").join("link"))
            .arg(dir.join("outside"))
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
        let root = open_dir(&dir.join("root"));
        let entries = list(&root).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].is_link() && !entries[0].is_folder());
        let link = open_in(&root, OsStr::new("link"), Open::Folder, false).unwrap();
        assert!(crate::file::is_link(&link).unwrap());
        let followed = open_in(&root, OsStr::new("link"), Open::Folder, true).unwrap();
        assert!(!crate::file::is_link(&followed).unwrap());
        assert_eq!(list(&followed).unwrap()[0].name, "escaped.flac");
        drop((root, link, followed));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
