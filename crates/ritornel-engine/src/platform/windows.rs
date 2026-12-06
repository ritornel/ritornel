//! Windows boot identity and interrupt time.

#[cfg(test)]
use std::fs::Metadata;
#[cfg(test)]
use std::path::Path;

use crate::Id;

/// Milliseconds on the precise interrupt time, which only goes forward and
/// counts through sleep, as `CLOCK_BOOTTIME` does. The tick count moves in
/// steps of 10 to 16 ms.
pub(crate) fn mono_ms() -> i64 {
    i64::try_from(ritornel_windows::clock::since_boot_ms()).unwrap_or(i64::MAX)
}

/// The ID of this boot. Windows names no boot with a UUID. It counts them:
/// `BootId` under the prefetcher's parameters goes up by one at each start.
/// With the machine's own GUID, which tells this machine from another that
/// has started as often, it makes an ID that is the same for the whole of
/// one boot and another at the next. Both are asked of the system's `reg`
/// tool, once, as macOS's `sysctl` is.
pub(crate) fn read_boot() -> Option<Id> {
    let boot = reg_value(
        r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management\PrefetchParameters",
        "BootId",
    )?;
    let machine = reg_value(r"HKLM\SOFTWARE\Microsoft\Cryptography", "MachineGuid")?;
    Some(super::windows_boot_id(&machine, &boot))
}

/// One value under a registry key, as `reg query` prints it: the last word
/// of the line that names it.
fn reg_value(key: &str, name: &str) -> Option<String> {
    let done = std::process::Command::new("reg")
        .args(["query", key, "/v", name])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|done| done.status.success())?;
    let text = String::from_utf8(done.stdout).ok()?;
    super::reg_line(&text, name)
}

/// Whether a file is read-only, for a listing: Windows has no mode.
#[cfg(test)]
pub(crate) fn mode_of(metadata: &Metadata) -> String {
    format!("{}", metadata.permissions().readonly())
}

/// Makes nothing under `root` writable, or everything again. A read-only
/// folder can still be written in, so everyone, this user too, is denied
/// writing, deleting and renaming under it. The entry is added through
/// .NET, which leaves `SYNCHRONIZE` out of a denial: icacls puts it in
/// every entry it makes, and denying it denies every open, reading
/// included.
#[cfg(test)]
pub(crate) fn seal(root: &Path, sealed: bool) {
    const DENY: &str = "$folder = [System.IO.DirectoryInfo]::new($env:RITORNEL_SEAL); \
        $acl = $folder.GetAccessControl(); \
        $acl.AddAccessRule([System.Security.AccessControl.FileSystemAccessRule]::new( \
            [System.Security.Principal.SecurityIdentifier]::new('S-1-1-0'), \
            'WriteData, AppendData, WriteExtendedAttributes, WriteAttributes, Delete, DeleteSubdirectoriesAndFiles', \
            'ContainerInherit, ObjectInherit', 'None', 'Deny')); \
        $folder.SetAccessControl($acl)";
    let done = if sealed {
        // A module path from PowerShell 7, when the tests run in it,
        // would only confuse Windows PowerShell.
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", DENY])
            .env("RITORNEL_SEAL", root)
            .env_remove("PSModulePath")
            .output()
    } else {
        std::process::Command::new("icacls")
            .arg(root)
            .args(["/remove:d", "*S-1-1-0"])
            .output()
    }
    .unwrap();
    assert!(done.status.success() && done.stderr.is_empty(), "{done:?}");
}
