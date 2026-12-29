// This file is part of Privatium
// crates/privatium-core/src/owner_only.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-12-28
// Last Modified: 2026-12-28
// Summary: Files and folders only the owner's account can open, and the check for ones that other
//          accounts can. Unix uses modes 0600 and 0700. Windows has no modes, so there the
//          node gives identity/ and each private key an access list of its own that lets in
//          only the owner's account and SYSTEM and inherits nothing from the folder above,
//          which in a portable folder or on a second drive often lets every account read.
// Notes: See README file for documentation and full license information.
//
// Copyright © 2026 Gabriel Mongefranco
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License along
// with this program. If not, see <https://www.gnu.org/licenses/>.

use std::fs;
use std::io;
use std::path::Path;

// ### Making files and folders ###

/// Create the folder `path`, whose parent exists, for this account alone, or leave it as
/// it is when it already exists.
///
/// On Unix the folder is made with mode `0700`. On Windows it is made with an access list
/// that gives this account and SYSTEM full control and nobody else anything, that inherits
/// nothing from the folder above, and whose two entries pass to every file and folder made
/// inside it. Both are set in the call that makes the folder, so there is no moment when
/// another account could open it.
pub(crate) fn create_dir(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        match windows::create_dir(path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
            made => made,
        }
    }
    #[cfg(not(windows))]
    {
        crate::config::create_private_dir_all(path)
    }
}

/// Options that create a new file for this account alone and refuse a name that exists.
/// Call [`restrict`] on the file they open before writing anything to it.
///
/// On Unix the mode `0600` is set in the call that makes the file. A `set_permissions`
/// afterward would leave a moment in which the file exists and other accounts can open
/// it. On Windows no other handle can be opened on the file while this one is open, and
/// this one may change the file's access list, which [`restrict`] does.
#[must_use]
pub(crate) fn new_file_options() -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Foundation::GENERIC_WRITE;
        use windows_sys::Win32::Storage::FileSystem::WRITE_DAC;
        options.share_mode(0).access_mode(GENERIC_WRITE | WRITE_DAC);
    }
    options
}

/// Give `file`, just opened by [`new_file_options`] and still empty, an access list that
/// gives this account and SYSTEM full control and nobody else anything, and inherits
/// nothing. A Windows drive that keeps no access lists, such as one formatted as FAT32 or
/// exFAT, has none to set, so the file is left as it is there, and the check at start
/// says so. Elsewhere the mode was already set when the file was made.
pub(crate) fn restrict(file: &fs::File) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows::restrict(file)
    }
    #[cfg(not(windows))]
    {
        let _ = file;
        Ok(())
    }
}

/// Whether an account other than this one can open `path`. False when `path` does not
/// exist or its permissions cannot be read, since nothing can then be said about them.
///
/// On Unix that is any permission for the group or for others. On Windows it is a drive
/// that keeps no access lists ([`keeps_access_lists`]), a missing access list, which lets
/// every account in, or an entry that lets another account read
/// the file or list the folder, or change its access list or owner, which would let that
/// account give itself the same. SYSTEM and the Administrators group are not counted,
/// because both can already open every file on the computer.
#[must_use]
pub(crate) fn open_to_others(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o077 != 0)
    }
    #[cfg(windows)]
    {
        if matches!(windows::keeps_access_lists(path), Ok(false)) {
            return true;
        }
        match (windows::read_dacl(path), windows::trusted()) {
            (Ok(entries), Ok(trusted)) => others_can_open(entries.as_deref(), &trusted),
            _ => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        false
    }
}

/// Whether the drive that holds `path` can keep a file from other accounts. Always on
/// Unix. On Windows a drive without access lists, such as one formatted as FAT32 or exFAT,
/// lets every account open every file on it. True when this cannot be read, so the check
/// of the file's own permissions decides.
#[must_use]
pub(crate) fn keeps_access_lists(path: &Path) -> bool {
    #[cfg(windows)]
    {
        windows::keeps_access_lists(path).unwrap_or(true)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        true
    }
}

// ### Reading an access list ###

// The values below are fixed by the Windows headers (winnt.h). They are written out here,
// rather than taken from windows-sys, so that the decision in `others_can_open` is built
// and tested on every platform; a Windows test checks each against windows-sys.

/// An entry that allows access, with the SID right after the mask.
#[cfg(any(windows, test))]
const ACCESS_ALLOWED: u8 = 0;
/// An entry that allows access to a server acting for a client.
#[cfg(any(windows, test))]
const ACCESS_ALLOWED_COMPOUND: u8 = 4;
/// An entry that allows access to one kind of object or property.
#[cfg(any(windows, test))]
const ACCESS_ALLOWED_OBJECT: u8 = 5;
/// An entry that allows access under a condition, with the SID right after the mask.
#[cfg(any(windows, test))]
const ACCESS_ALLOWED_CALLBACK: u8 = 9;
/// An entry that allows access to one kind of object under a condition.
#[cfg(any(windows, test))]
const ACCESS_ALLOWED_CALLBACK_OBJECT: u8 = 11;
/// The flag of an entry that only passes to files and folders made inside, and does not
/// apply to the folder it is on.
#[cfg(any(windows, test))]
const INHERIT_ONLY: u8 = 8;
/// Reading a file's contents, or listing a folder's.
#[cfg(any(windows, test))]
const READ_DATA: u32 = 0x0000_0001;
/// Changing the access list.
#[cfg(any(windows, test))]
const WRITE_DAC: u32 = 0x0004_0000;
/// Taking ownership.
#[cfg(any(windows, test))]
const WRITE_OWNER: u32 = 0x0008_0000;
/// Full control, before Windows maps it to the rights of a file.
#[cfg(any(windows, test))]
const GENERIC_ALL: u32 = 0x1000_0000;
/// Reading, before Windows maps it to the rights of a file.
#[cfg(any(windows, test))]
const GENERIC_READ: u32 = 0x8000_0000;
/// The rights that let an account open what the entry is on, directly or by first giving
/// itself access.
#[cfg(any(windows, test))]
const OPENING_RIGHTS: u32 = READ_DATA | WRITE_DAC | WRITE_OWNER | GENERIC_ALL | GENERIC_READ;

/// The number of `u32` words in the largest security identifier (SID) there is, 68 bytes.
#[cfg(any(windows, test))]
const SID_WORDS: usize = 17;

/// A security identifier, the bytes Windows names an account or a group by, in a buffer
/// of the largest size a SID can have. The rest of the buffer is zero, so two equal SIDs
/// compare equal. The words give the buffer the alignment Windows reads a SID with.
#[cfg(any(windows, test))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sid([u32; SID_WORDS]);

/// One entry of an access list.
#[cfg(any(windows, test))]
#[derive(Debug)]
struct Ace {
    /// What kind of entry it is, such as [`ACCESS_ALLOWED`].
    kind: u8,
    /// How it passes to files and folders made inside, such as [`INHERIT_ONLY`].
    flags: u8,
    /// The rights it allows or denies.
    mask: u32,
    /// The account or group it is for, read only for [`ACCESS_ALLOWED`] and
    /// [`ACCESS_ALLOWED_CALLBACK`], whose SID follows the mask directly.
    sid: Option<Sid>,
}

/// Whether the access list `entries` lets an account outside `trusted` open what it is
/// on. `None` is no access list at all, which lets every account in.
///
/// An entry for one kind of object, or for a server acting for a client, names its
/// account in a place this does not read, so one that allows opening counts as open: a
/// warning that turns out to be needless costs less than a missed one.
#[cfg(any(windows, test))]
fn others_can_open(entries: Option<&[Ace]>, trusted: &[Sid]) -> bool {
    let Some(entries) = entries else {
        return true;
    };
    entries.iter().any(|ace| {
        if ace.flags & INHERIT_ONLY != 0 || ace.mask & OPENING_RIGHTS == 0 {
            return false;
        }
        match ace.kind {
            ACCESS_ALLOWED | ACCESS_ALLOWED_CALLBACK => {
                ace.sid.as_ref().is_none_or(|sid| !trusted.contains(sid))
            }
            ACCESS_ALLOWED_COMPOUND | ACCESS_ALLOWED_OBJECT | ACCESS_ALLOWED_CALLBACK_OBJECT => {
                true
            }
            _ => false,
        }
    })
}

/// The calls into Windows. Each `unsafe` block is as small as the call it makes, and its
/// comment says why the pointers it passes are valid for that call.
#[cfg(windows)]
mod windows {
    use std::fs;
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use std::path::Path;
    use std::ptr::{addr_of, null, null_mut};

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AddAccessAllowedAceEx,
        CONTAINER_INHERIT_ACE, CopySid, CreateWellKnownSid, DACL_SECURITY_INFORMATION, GetAce,
        GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor, OBJECT_INHERIT_ACE,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
        SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SetSecurityDescriptorControl,
        SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER, TokenUser, WELL_KNOWN_SID_TYPE,
        WinBuiltinAdministratorsSid, WinLocalSystemSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, FILE_ALL_ACCESS, FILE_FLAG_BACKUP_SEMANTICS,
        GetVolumeInformationByHandleW, READ_CONTROL,
    };
    use windows_sys::Win32::System::SystemServices::{
        FILE_PERSISTENT_ACLS, SECURITY_DESCRIPTOR_REVISION,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows_sys::core::BOOL;

    use super::{ACCESS_ALLOWED, ACCESS_ALLOWED_CALLBACK, Ace, SID_WORDS, Sid};

    /// The number of `u32` words in a buffer for an access list of two entries: an
    /// 8-byte header and two entries of at most 8 + 68 bytes need 160, and 256 leave room.
    const ACL_WORDS: usize = 64;

    /// The size in bytes of a [`Sid`], 68, which fits a `u32`.
    const SID_BYTES: u32 = (SID_WORDS * 4) as u32;

    /// An access list in a buffer of its own. The words give it the alignment Windows
    /// requires of one, and its contents hold no pointers, so it may be moved.
    struct Acl([u32; ACL_WORDS]);

    impl Acl {
        fn as_ptr(&self) -> *const ACL {
            self.0.as_ptr().cast()
        }
    }

    impl Sid {
        /// The SID as the pointer Windows takes; the calls it is passed to only read it.
        fn as_psid(&self) -> PSID {
            self.0.as_ptr().cast_mut().cast()
        }

        /// Copy the SID that `sid` points at into a buffer of its own.
        ///
        /// # Safety
        ///
        /// `sid` must point at a valid SID.
        #[allow(unsafe_code)]
        unsafe fn copy_from(sid: PSID) -> io::Result<Self> {
            let mut out = Sid([0; SID_WORDS]);
            // SAFETY: the caller guarantees `sid` is a valid SID. `out` holds SID_BYTES
            // bytes, the length passed, and CopySid fails instead of writing past it.
            ok(unsafe { CopySid(SID_BYTES, out.0.as_mut_ptr().cast(), sid) })?;
            Ok(out)
        }
    }

    /// The error Windows recorded for a call that returned `FALSE`.
    fn ok(result: BOOL) -> io::Result<()> {
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// The SID of the account this process runs as.
    #[allow(unsafe_code)]
    fn current_user() -> io::Result<Sid> {
        let mut token: HANDLE = null_mut();
        // SAFETY: GetCurrentProcess returns a handle that needs no closing, and `token` is
        // valid for one write of a handle.
        ok(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
        // A TOKEN_USER followed by the SID it points at, 8 + 8 + 68 bytes at most. The
        // `u64` words give the buffer the alignment of the pointer inside TOKEN_USER.
        let mut buffer = [0u64; 16];
        let mut needed = 0u32;
        // SAFETY: `token` was opened above with TOKEN_QUERY. `buffer` is valid for writes
        // of 128 bytes, the length passed, and `needed` for one `u32`.
        let read = ok(unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                128,
                &mut needed,
            )
        });
        // SAFETY: `token` is a handle this function opened, closed once here.
        unsafe { CloseHandle(token) };
        read?;
        // SAFETY: GetTokenInformation succeeded, so `buffer` starts with a TOKEN_USER
        // whose SID pointer points at a valid SID inside `buffer`, which is still alive.
        unsafe {
            let user = buffer.as_ptr().cast::<TOKEN_USER>().read();
            Sid::copy_from(user.User.Sid)
        }
    }

    /// A SID Windows defines for every computer, such as SYSTEM's.
    #[allow(unsafe_code)]
    fn well_known(kind: WELL_KNOWN_SID_TYPE) -> io::Result<Sid> {
        let mut out = Sid([0; SID_WORDS]);
        let mut size = SID_BYTES;
        // SAFETY: `out` is valid for writes of `size` bytes, which hold any SID, and
        // `size` for one `u32`. The domain may be null for SYSTEM and Administrators,
        // which belong to no domain.
        ok(unsafe { CreateWellKnownSid(kind, null_mut(), out.0.as_mut_ptr().cast(), &mut size) })?;
        Ok(out)
    }

    /// SYSTEM's SID.
    pub(super) fn system() -> io::Result<Sid> {
        well_known(WinLocalSystemSid)
    }

    /// The SIDs whose access does not make a file open to others: this account, SYSTEM
    /// and the Administrators group.
    pub(super) fn trusted() -> io::Result<Vec<Sid>> {
        Ok(vec![
            current_user()?,
            system()?,
            well_known(WinBuiltinAdministratorsSid)?,
        ])
    }

    /// This account's SID, for the tests that read an access list back.
    #[cfg(test)]
    pub(super) fn user() -> io::Result<Sid> {
        current_user()
    }

    /// An access list that gives this account and SYSTEM full control and nobody else
    /// anything. With `inherit`, its entries pass to the files and folders made inside.
    #[allow(unsafe_code)]
    fn owner_only_acl(inherit: bool) -> io::Result<Acl> {
        let flags = if inherit {
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        } else {
            0
        };
        let user = current_user()?;
        let system = system()?;
        let mut acl = Acl([0; ACL_WORDS]);
        let list = acl.0.as_mut_ptr().cast::<ACL>();
        // SAFETY: `list` points at the 256 bytes of `acl`, the length passed, aligned for
        // an ACL.
        ok(unsafe { InitializeAcl(list, (ACL_WORDS * 4) as u32, ACL_REVISION) })?;
        for sid in [&user, &system] {
            // SAFETY: `list` was initialized above, and the call fails instead of writing
            // past the length it was initialized with. `sid` is a valid SID, which the
            // call copies into the list.
            ok(unsafe {
                AddAccessAllowedAceEx(list, ACL_REVISION, flags, FILE_ALL_ACCESS, sid.as_psid())
            })?;
        }
        Ok(acl)
    }

    /// Make the folder `path` with [`owner_only_acl`], inherited by what is made inside
    /// and inheriting nothing itself.
    #[allow(unsafe_code)]
    pub(super) fn create_dir(path: &Path) -> io::Result<()> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        if wide[..wide.len() - 1].contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a folder name cannot contain a NUL character",
            ));
        }
        let acl = owner_only_acl(true)?;
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let pointer: PSECURITY_DESCRIPTOR = (&raw mut descriptor).cast();
        // SAFETY: `pointer` points at a SECURITY_DESCRIPTOR, which the call initializes.
        ok(unsafe { InitializeSecurityDescriptor(pointer, SECURITY_DESCRIPTOR_REVISION) })?;
        // SAFETY: the descriptor was initialized above. It keeps a pointer to `acl`, which
        // lives until the end of this function, past the last use of the descriptor.
        ok(unsafe { SetSecurityDescriptorDacl(pointer, 1, acl.as_ptr(), 0) })?;
        // SAFETY: as above. This marks the access list as inheriting nothing.
        ok(unsafe { SetSecurityDescriptorControl(pointer, SE_DACL_PROTECTED, SE_DACL_PROTECTED) })?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: pointer,
            bInheritHandle: 0,
        };
        // SAFETY: `wide` is a path ending in its only NUL, and `attributes` points at the
        // descriptor above; both live until the call returns.
        ok(unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) })
    }

    /// Replace the access list of `file`, opened with WRITE_DAC, with [`owner_only_acl`],
    /// inheriting nothing.
    #[allow(unsafe_code)]
    pub(super) fn restrict(file: &fs::File) -> io::Result<()> {
        // A drive that cannot say whether it keeps access lists gets one set anyway, so a
        // failure there is reported instead of skipped.
        if matches!(volume_keeps_access_lists(file.as_raw_handle()), Ok(false)) {
            return Ok(());
        }
        let acl = owner_only_acl(false)?;
        // SAFETY: the handle stays open while `file` is borrowed. `acl` is a valid access
        // list, which the call copies; the owner, group and audit list are left as they
        // are, which null pointers ask for.
        let status = unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                acl.as_ptr(),
                null(),
            )
        };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }

    /// Whether the drive that holds the file or folder `path` keeps access lists.
    pub(super) fn keeps_access_lists(path: &Path) -> io::Result<bool> {
        let file = fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        volume_keeps_access_lists(file.as_raw_handle())
    }

    /// Whether the drive that holds the open file `handle` keeps access lists. FAT32 and
    /// exFAT do not.
    #[allow(unsafe_code)]
    fn volume_keeps_access_lists(handle: HANDLE) -> io::Result<bool> {
        let mut flags = 0u32;
        // SAFETY: the caller keeps `handle` open for the call. `flags` is valid for one
        // `u32` write, and the outputs not wanted are null with a length of zero, which
        // the call allows.
        ok(unsafe {
            GetVolumeInformationByHandleW(
                handle,
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut flags,
                null_mut(),
                0,
            )
        })?;
        Ok(flags & FILE_PERSISTENT_ACLS != 0)
    }

    /// The entries of the access list of the file or folder `path`, or `None` when it has
    /// no access list.
    #[allow(unsafe_code)]
    pub(super) fn read_dacl(path: &Path) -> io::Result<Option<Vec<Ace>>> {
        let file = fs::OpenOptions::new()
            .access_mode(READ_CONTROL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let mut list: *mut ACL = null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: the handle is open with READ_CONTROL while `file` lives. `list` and
        // `descriptor` are each valid for one pointer write; the outputs not wanted are
        // null, which the call allows.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut list,
                null_mut(),
                &mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let entries = if list.is_null() {
            Ok(None)
        } else {
            read_entries(list).map(Some)
        };
        // SAFETY: GetSecurityInfo allocated `descriptor` for this caller to free once.
        // `list` points inside it and is not used after this.
        unsafe { LocalFree(descriptor) };
        entries
    }

    /// The entries of the access list `list`, which GetSecurityInfo has just returned
    /// and which stays allocated while this runs.
    #[allow(unsafe_code)]
    fn read_entries(list: *const ACL) -> io::Result<Vec<Ace>> {
        // SAFETY: `list` points at a valid access list, as the caller says.
        let count = unsafe { (*list).AceCount };
        let mut entries = Vec::with_capacity(usize::from(count));
        for index in 0..u32::from(count) {
            let mut entry = null_mut();
            // SAFETY: `index` is below the list's own count, and `entry` is valid for one
            // pointer write.
            ok(unsafe { GetAce(list, index, &mut entry) })?;
            // SAFETY: GetAce points `entry` at an entry inside the list. Every entry
            // starts with an ACE_HEADER whose size covers the whole entry.
            let header = unsafe { entry.cast::<ACE_HEADER>().read_unaligned() };
            if usize::from(header.AceSize) < size_of::<ACCESS_ALLOWED_ACE>() {
                continue;
            }
            let allowed = entry.cast::<ACCESS_ALLOWED_ACE>();
            // SAFETY: the entry is at least as long as an ACCESS_ALLOWED_ACE, checked
            // above, and every kind of entry keeps its mask right after the header.
            let mask = unsafe { addr_of!((*allowed).Mask).read_unaligned() };
            let sid = if matches!(header.AceType, ACCESS_ALLOWED | ACCESS_ALLOWED_CALLBACK) {
                // SAFETY: these two kinds keep a valid SID where SidStart begins, inside
                // the entry.
                Some(unsafe { Sid::copy_from(addr_of!((*allowed).SidStart).cast_mut().cast()) }?)
            } else {
                None
            };
            entries.push(Ace {
                kind: header.AceType,
                flags: header.AceFlags,
                mask,
                sid,
            });
        }
        Ok(entries)
    }
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    fn sid(last: u32) -> Sid {
        let mut words = [0; SID_WORDS];
        words[0] = 0x0105_0101;
        words[1] = last;
        Sid(words)
    }

    fn allow(sid: Option<Sid>, mask: u32) -> Ace {
        Ace {
            kind: ACCESS_ALLOWED,
            flags: 0,
            mask,
            sid,
        }
    }

    /// Full control of a file, as Windows reports it in an entry (FILE_ALL_ACCESS).
    const FULL_CONTROL: u32 = 0x001F_01FF;

    /// Only entries that let an account outside the trusted ones read, list, or change
    /// the access list or owner make a file open to others.
    #[test]
    fn an_entry_for_another_account_that_allows_reading_makes_a_file_open() {
        let (me, system, other) = (sid(1), sid(2), sid(3));
        let trusted = [me.clone(), system.clone()];

        assert!(!others_can_open(Some(&[]), &trusted));
        let owner_only = [
            allow(Some(me), FULL_CONTROL),
            allow(Some(system), GENERIC_ALL),
        ];
        assert!(!others_can_open(Some(&owner_only), &trusted));
        // The last mask is FILE_GENERIC_READ, the rights a "Read" entry holds.
        for mask in [
            READ_DATA,
            GENERIC_READ,
            GENERIC_ALL,
            WRITE_DAC,
            WRITE_OWNER,
            0x0012_0089,
        ] {
            let entry = [allow(Some(other.clone()), mask)];
            assert!(others_can_open(Some(&entry), &trusted), "{mask:#x}");
        }
        // Writing data and reading attributes, without reading data, open nothing.
        let write_only = [allow(Some(other), 0x0000_0002 | 0x0000_0080)];
        assert!(!others_can_open(Some(&write_only), &trusted));
    }

    /// No access list lets every account in, and an entry that only passes to what is
    /// made inside does not apply to the folder itself.
    #[test]
    fn no_access_list_is_open_and_an_inherit_only_entry_is_not() {
        assert!(others_can_open(None, &[sid(1)]));
        let inherit_only = Ace {
            flags: INHERIT_ONLY,
            ..allow(Some(sid(3)), GENERIC_ALL)
        };
        assert!(!others_can_open(Some(&[inherit_only]), &[sid(1)]));
        let applies = allow(Some(sid(3)), GENERIC_ALL);
        assert!(others_can_open(Some(&[applies]), &[sid(1)]));
    }

    /// An entry that denies access never opens anything, and an allowing entry whose
    /// account is not read counts as open.
    #[test]
    fn denying_entries_are_ignored_and_unread_allowing_ones_count() {
        let deny = Ace {
            kind: 1,
            ..allow(Some(sid(3)), GENERIC_ALL)
        };
        assert!(!others_can_open(Some(&[deny]), &[sid(1)]));
        for kind in [
            ACCESS_ALLOWED_COMPOUND,
            ACCESS_ALLOWED_OBJECT,
            ACCESS_ALLOWED_CALLBACK_OBJECT,
        ] {
            let entry = Ace {
                kind,
                ..allow(None, READ_DATA)
            };
            assert!(others_can_open(Some(&[entry]), &[sid(1)]), "kind {kind}");
        }
        let callback = Ace {
            kind: ACCESS_ALLOWED_CALLBACK,
            ..allow(Some(sid(3)), READ_DATA)
        };
        assert!(others_can_open(Some(&[callback]), &[sid(1)]));
    }

    /// The drive that holds a temporary folder keeps access lists: on Unix every drive
    /// counts, and Windows keeps its temporary folder on NTFS. A path that cannot be read
    /// counts too, so the check of its permissions decides.
    #[test]
    fn a_drive_that_keeps_access_lists_is_recognized() {
        let dir = tempfile::tempdir().unwrap();
        assert!(keeps_access_lists(dir.path()));
        assert!(keeps_access_lists(&dir.path().join("missing")));
    }

    /// On Unix a new private file is `0600`, and any permission for the group or for
    /// others is reported.
    #[cfg(unix)]
    #[test]
    fn a_new_private_file_is_for_the_owner_alone_on_unix() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.key");
        let file = new_file_options().open(&path).unwrap();
        restrict(&file).unwrap();
        drop(file);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!open_to_others(&path));
        assert!(
            new_file_options().open(&path).is_err(),
            "an existing name is refused"
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(open_to_others(&path));
        assert!(!open_to_others(&dir.path().join("missing")));
    }

    /// The tests that read access lists back. They give a folder an entry that lets
    /// every account read, through the `icacls` program every Windows has.
    #[cfg(windows)]
    mod on_windows {
        use super::super::windows;
        use super::*;

        /// Give `path` an entry that lets Everyone (S-1-1-0) read, passed to what is made
        /// inside it.
        fn let_everyone_read(path: &Path) {
            let status = std::process::Command::new("icacls")
                .arg(path)
                .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "icacls failed on {}", path.display());
        }

        /// The two entries every owner-only access list holds, with `flags`.
        fn owner_only(flags: u32) -> Vec<(u8, u8, u32, Option<Sid>)> {
            let flags = u8::try_from(flags).unwrap();
            vec![
                (
                    ACCESS_ALLOWED,
                    flags,
                    FULL_CONTROL,
                    Some(windows::user().unwrap()),
                ),
                (
                    ACCESS_ALLOWED,
                    flags,
                    FULL_CONTROL,
                    Some(windows::system().unwrap()),
                ),
            ]
        }

        fn entries(path: &Path) -> Vec<(u8, u8, u32, Option<Sid>)> {
            windows::read_dacl(path)
                .unwrap()
                .unwrap()
                .into_iter()
                .map(|ace| (ace.kind, ace.flags, ace.mask, ace.sid))
                .collect()
        }

        /// The values written out above are the ones windows-sys gives.
        #[test]
        fn the_written_out_values_match_windows_sys() {
            use windows_sys::Win32::Foundation as foundation;
            use windows_sys::Win32::Security as security;
            use windows_sys::Win32::Storage::FileSystem as file_system;
            use windows_sys::Win32::System::SystemServices as services;
            assert_eq!(u32::from(ACCESS_ALLOWED), services::ACCESS_ALLOWED_ACE_TYPE);
            assert_eq!(
                u32::from(ACCESS_ALLOWED_COMPOUND),
                services::ACCESS_ALLOWED_COMPOUND_ACE_TYPE
            );
            assert_eq!(
                u32::from(ACCESS_ALLOWED_OBJECT),
                services::ACCESS_ALLOWED_OBJECT_ACE_TYPE
            );
            assert_eq!(
                u32::from(ACCESS_ALLOWED_CALLBACK),
                services::ACCESS_ALLOWED_CALLBACK_ACE_TYPE
            );
            assert_eq!(
                u32::from(ACCESS_ALLOWED_CALLBACK_OBJECT),
                services::ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE
            );
            assert_eq!(u32::from(INHERIT_ONLY), security::INHERIT_ONLY_ACE);
            assert_eq!(READ_DATA, file_system::FILE_READ_DATA);
            assert_eq!(WRITE_DAC, file_system::WRITE_DAC);
            assert_eq!(WRITE_OWNER, file_system::WRITE_OWNER);
            assert_eq!(GENERIC_ALL, foundation::GENERIC_ALL);
            assert_eq!(GENERIC_READ, foundation::GENERIC_READ);
            assert_eq!(FULL_CONTROL, file_system::FILE_ALL_ACCESS);
            assert_eq!(SID_WORDS * 4, security::SECURITY_MAX_SID_SIZE as usize);
        }

        /// A folder made for the owner holds only the owner's and SYSTEM's entries, both
        /// passed to what is made inside, even under a folder that lets everyone read.
        #[test]
        fn a_private_folder_inherits_nothing_from_an_open_parent() {
            let parent = tempfile::tempdir().unwrap();
            let_everyone_read(parent.path());
            assert!(open_to_others(parent.path()));

            let dir = parent.path().join("identity");
            create_dir(&dir).unwrap();
            use windows_sys::Win32::Security::{CONTAINER_INHERIT_ACE, OBJECT_INHERIT_ACE};
            assert_eq!(
                entries(&dir),
                owner_only(OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE)
            );
            assert!(!open_to_others(&dir));
            create_dir(&dir).unwrap();
        }

        /// A private file holds only the owner's and SYSTEM's entries, even in a folder
        /// whose entries would let everyone read it, and an ordinary file made there is
        /// reported as open.
        #[test]
        fn a_private_file_inherits_nothing_from_an_open_folder() {
            let dir = tempfile::tempdir().unwrap();
            let_everyone_read(dir.path());

            let path = dir.path().join("node.key");
            let file = new_file_options().open(&path).unwrap();
            restrict(&file).unwrap();
            drop(file);
            assert_eq!(entries(&path), owner_only(0));
            assert!(!open_to_others(&path));

            let ordinary = dir.path().join("node.pub");
            fs::write(&ordinary, b"public").unwrap();
            assert!(open_to_others(&ordinary));
        }
    }
}
