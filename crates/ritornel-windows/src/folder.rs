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
    FILE_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION,
    FILE_SYNCHRONOUS_IO_NONALERT, FileRenameInformation, NtCreateFile, NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError,
    UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_SUBDIRECTORY, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
    FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FULL_DIR_INFO, FILE_GENERIC_READ,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_TRAVERSE, FileDispositionInfo, FileDispositionInfoEx,
    FileFullDirectoryInfo, FileFullDirectoryRestartInfo, GetFileInformationByHandleEx, SYNCHRONIZE,
    SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

const DIR_ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;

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
        Open::Folder => (DIR_ACCESS, FILE_DIRECTORY_FILE),
        Open::Read => (FILE_GENERIC_READ, 0),
        Open::Attributes => (FILE_READ_ATTRIBUTES | SYNCHRONIZE, 0),
    };
    if !follow {
        options |= FILE_OPEN_REPARSE_POINT;
    }
    // Synchronous, as the standard library's own handles are.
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
pub fn open_root(path: &Path, rename: bool) -> io::Result<File> {
    let access = if rename {
        DIR_ACCESS | FILE_ADD_SUBDIRECTORY
    } else {
        DIR_ACCESS
    };
    let file = std::fs::OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    file.metadata()?
        .is_dir()
        .then_some(file)
        .ok_or_else(|| io::Error::other("not a directory"))
}

fn check_entry(file: &File, is_dir: bool) -> io::Result<()> {
    if crate::file::is_link(file)? || file.metadata()?.is_dir() != is_dir {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected kind",
        ));
    }
    Ok(())
}

fn open_checked_in(
    dir: &File,
    name: &OsStr,
    access: u32,
    share: u32,
    expected_id: Option<(u64, u128)>,
    is_dir: bool,
) -> io::Result<File> {
    let base = if is_dir { FILE_DIRECTORY_FILE } else { 0 };
    let opts = base | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT;
    let file = open_in_raw(dir, name, access, share, opts)?;
    check_entry(&file, is_dir)?;
    if let Some(exp) = expected_id
        && crate::file::identity(&file)? != Some(exp)
    {
        return Err(io::Error::other("directory identity changed"));
    }
    Ok(file)
}

/// Opens a regular non-link file or directory `name` inside `dir` without
/// following reparse points and without delete/rename sharing.
pub fn open_pinned_in(dir: &File, name: &OsStr, is_dir: bool) -> io::Result<File> {
    let acc = if is_dir {
        DIR_ACCESS
    } else {
        FILE_GENERIC_READ
    };
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    open_checked_in(dir, name, acc, share, None, is_dir)
}

fn set_disposition<T>(file: &File, class: i32, info: &T) -> io::Result<()> {
    let size = u32::try_from(std::mem::size_of::<T>()).unwrap_or(u32::MAX);
    // SAFETY: `file` is open with `DELETE`; `info` is valid for `size` bytes.
    let ok = unsafe {
        let ptr = (info as *const T).cast();
        SetFileInformationByHandle(file.as_raw_handle() as HANDLE, class, ptr, size)
    };
    (ok != 0).then_some(()).ok_or_else(io::Error::last_os_error)
}

/// Opens `name` inside `dir` without following reparse points, checks its type
/// and optional volume+file ID on the open handle, and marks it for deletion (preferring
/// POSIX delete semantics with `FileDispositionInfo` fallback).
pub fn delete_verified_in(
    dir: &File,
    name: &OsStr,
    expected_id: Option<(u64, u128)>,
    is_dir: bool,
) -> io::Result<()> {
    let del = DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    let file = open_checked_in(dir, name, del, 0, expected_id, is_dir)?;
    let ex = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    match set_disposition(&file, FileDispositionInfoEx, &ex) {
        Err(e) if matches!(e.raw_os_error(), Some(1 | 50 | 87)) => set_disposition(
            &file,
            FileDispositionInfo,
            &FILE_DISPOSITION_INFO { DeleteFile: true },
        ),
        other => other,
    }
}

fn nt_result(status: i32) -> io::Result<()> {
    if status < 0 {
        // SAFETY: a plain conversion of one status code.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(
            i32::try_from(code).unwrap_or(i32::MAX),
        ));
    }
    Ok(())
}

/// Opens directory `from` inside `parent` without following reparse points, checks its
/// volume+file ID, and atomically renames it to `to` inside `parent` (failing if `to` exists).
/// Returns the open, pinned handle to the renamed directory.
pub fn rename_verified_in(
    parent: &File,
    from: &OsStr,
    to: &OsStr,
    expected_id: (u64, u128),
) -> io::Result<File> {
    use std::mem::{align_of, offset_of, size_of};
    #[repr(C)]
    struct RenameInfoBuf {
        flags: u32,
        root_directory: HANDLE,
        file_name_length: u32,
        file_name: [u16; 262],
    }
    const {
        assert!(
            align_of::<RenameInfoBuf>() == align_of::<FILE_RENAME_INFORMATION>()
                && offset_of!(RenameInfoBuf, flags)
                    == offset_of!(FILE_RENAME_INFORMATION, Anonymous)
                && offset_of!(RenameInfoBuf, root_directory)
                    == offset_of!(FILE_RENAME_INFORMATION, RootDirectory)
                && offset_of!(RenameInfoBuf, file_name_length)
                    == offset_of!(FILE_RENAME_INFORMATION, FileNameLength)
                && offset_of!(RenameInfoBuf, file_name)
                    == offset_of!(FILE_RENAME_INFORMATION, FileName)
                && size_of::<FILE_RENAME_INFORMATION>() + 259 * 2 <= size_of::<RenameInfoBuf>()
        );
    }
    let (wide, name_bytes) = plain_wide(to)?;
    if wide.len() >= 260 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "too long"));
    }
    let acc = DIR_ACCESS | DELETE;
    let dir = open_checked_in(parent, from, acc, 0, Some(expected_id), true)?;
    let mut buf = RenameInfoBuf {
        flags: 0,
        root_directory: parent.as_raw_handle() as HANDLE,
        file_name_length: u32::from(name_bytes),
        file_name: [0; 262],
    };
    if let Some(dst) = buf.file_name.get_mut(..wide.len()) {
        dst.copy_from_slice(&wide);
    }
    let len = u32::try_from(size_of::<FILE_RENAME_INFORMATION>() + usize::from(name_bytes))
        .unwrap_or(u32::MAX);
    // SAFETY: plain data, for which all zeroes is valid.
    let mut status: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: `dir` is open with `DELETE`, `parent` is an open directory handle,
    // and `buf` matches `FILE_RENAME_INFORMATION` for `len` initialized bytes.
    let done = unsafe {
        NtSetInformationFile(
            dir.as_raw_handle() as HANDLE,
            &mut status,
            (&raw const buf).cast(),
            len,
            FileRenameInformation,
        )
    };
    nt_result(done).map(|()| dir)
}

fn plain_wide(name: &OsStr) -> io::Result<(Vec<u16>, u16)> {
    let wide: Vec<u16> = name.encode_wide().collect();
    let plain = !wide.is_empty()
        && name != "."
        && name != ".."
        && !wide
            .iter()
            .any(|&unit| [0, u16::from(b'\\'), u16::from(b'/'), u16::from(b':')].contains(&unit));
    let Some(bytes) = u16::try_from(wide.len() * 2).ok().filter(|_| plain) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a single name",
        ));
    };
    Ok((wide, bytes))
}

fn open_in_raw(
    dir: &File,
    name: &OsStr,
    access: u32,
    share: u32,
    options: u32,
) -> io::Result<File> {
    let (wide, bytes) = plain_wide(name)?;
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
    nt_result(done)?;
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

    #[test]
    fn a_folder_is_staged_by_verified_id_without_replacing_existing() {
        let dir = scratch();
        std::fs::create_dir(dir.join("target")).unwrap();
        std::fs::write(dir.join("target/file.txt"), b"ok").unwrap();
        std::fs::create_dir(dir.join("taken")).unwrap();
        let id = crate::file::identity(&open_dir(&dir.join("target")))
            .unwrap()
            .unwrap();
        let parent = open_root(&dir, true).unwrap();
        let err =
            rename_verified_in(&parent, OsStr::new("target"), OsStr::new("taken"), id).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err:?}");
        let staged =
            rename_verified_in(&parent, OsStr::new("target"), OsStr::new(".staged"), id).unwrap();
        assert!(!dir.join("target").exists());
        assert!(dir.join(".staged").is_dir());
        assert_eq!(list(&staged).unwrap()[0].name, "file.txt");
        drop((staged, parent));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
