//! Files and folders that only their owner can open: mode 0600 and 0700 on Unix; on Windows,
//! a protected access list (nothing inherited from the folder above) that grants the current
//! user, SYSTEM and the Administrators group, and no one else.

use std::fs::File;
use std::io;
use std::path::Path;

/// Creates a new, empty file that only its owner can read and write; fails when `path` exists.
pub fn new_private_file(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        windows::create_file(path)
    }
    #[cfg(not(windows))]
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    }
}

/// Creates a new folder that only its owner can enter, whose files take the same access;
/// fails when `path` exists.
pub fn new_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows::create_dir(path)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::create_dir(path)
    }
}

#[cfg(windows)]
pub(crate) mod windows {
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// A NUL-terminated UTF-16 copy of `text`.
    fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Memory the system allocated with `LocalAlloc`, freed when dropped.
    struct Local(*mut core::ffi::c_void);

    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the pointer came from a call that allocates with LocalAlloc.
                unsafe { LocalFree(self.0) };
            }
        }
    }

    /// The security identifier of the user this process runs as, in its text form (`S-1-5-...`).
    fn current_user_sid() -> io::Result<String> {
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: the pseudo handle of the current process needs no closing; `token` is
        // written on success and closed below.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let sid = (|| {
            let mut len = 0u32;
            // SAFETY: a first call with no buffer only reports the size needed.
            unsafe { GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut len) };
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            // u64 elements keep the buffer aligned for TOKEN_USER.
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            // SAFETY: `buf` holds at least `len` bytes.
            if unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the call filled `buf` with a TOKEN_USER, aligned by its element type.
            let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
            let mut text: *mut u16 = ptr::null_mut();
            // SAFETY: the SID points into `buf`, alive for this call; `text` is allocated by it.
            if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let _free = Local(text.cast());
            // SAFETY: `text` is a NUL-terminated UTF-16 string.
            let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
            // SAFETY: `len` characters are readable at `text`.
            Ok(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) }))
        })();
        // SAFETY: `token` was opened above.
        unsafe { CloseHandle(token) };
        sid
    }

    /// A security descriptor granting full control to the current user, SYSTEM and the
    /// Administrators group only, with no access inherited from above; `inherit` passes those
    /// grants to what a folder holds.
    fn private_descriptor(inherit: bool) -> io::Result<Local> {
        let user = current_user_sid()?;
        let flags = if inherit { "OICI" } else { "" };
        let sddl = format!("D:P(A;{flags};FA;;;{user})(A;{flags};FA;;;SY)(A;{flags};FA;;;BA)");
        let text = wide(std::ffi::OsStr::new(&sddl));
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `text` is NUL-terminated; the descriptor is allocated by the call.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Local(descriptor))
    }

    fn attributes(descriptor: &Local) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(u32::MAX),
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        }
    }

    pub(crate) fn create_file(path: &Path) -> io::Result<File> {
        let descriptor = private_descriptor(false)?;
        let sa = attributes(&descriptor);
        let name = wide(path.as_os_str());
        // SAFETY: `name` is NUL-terminated and `sa` points at a descriptor alive for the call.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                &sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle is a file just opened, owned by the File from now on.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    pub(crate) fn create_dir(path: &Path) -> io::Result<()> {
        let descriptor = private_descriptor(true)?;
        let sa = attributes(&descriptor);
        let name = wide(path.as_os_str());
        // SAFETY: `name` is NUL-terminated and `sa` points at a descriptor alive for the call.
        if unsafe { CreateDirectoryW(name.as_ptr(), &sa) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// The access list of `path` in its text form, such as `D:P(A;;FA;;;SY)...`.
    #[cfg(test)]
    pub(crate) fn access_list(path: &Path) -> String {
        use windows_sys::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
        };
        use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
        let name = wide(path.as_os_str());
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `name` is NUL-terminated; the descriptor is allocated by the call.
        let err = unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(err, 0, "reading the access list of {}", path.display());
        let _free = Local(descriptor);
        let mut text: *mut u16 = ptr::null_mut();
        // SAFETY: `descriptor` was just read; `text` is allocated by the call.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0);
        let _free_text = Local(text.cast());
        // SAFETY: `text` is a NUL-terminated UTF-16 string.
        let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
        // SAFETY: `len` characters are readable at `text`.
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) })
    }

    /// The text form of the current user's security identifier.
    #[cfg(test)]
    pub(crate) fn user() -> String {
        current_user_sid().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(std::path::PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dir() -> Dir {
        let mut bytes = [0u8; 8];
        rand::fill(&mut bytes[..]);
        let path = std::env::temp_dir().join(format!("pg-store-private-{}", hex::encode(bytes)));
        std::fs::create_dir_all(&path).unwrap();
        Dir(path)
    }

    #[test]
    fn private_files_and_folders_admit_their_owner_only() {
        use std::io::Write;
        let d = dir();
        let file = d.0.join("secret.txt");
        new_private_file(&file).unwrap().write_all(b"x").unwrap();
        assert_eq!(new_private_file(&file).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        let folder = d.0.join("backups");
        new_private_dir(&folder).unwrap();
        assert_eq!(new_private_dir(&folder).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        let inside = folder.join("inside.txt");
        std::fs::write(&inside, "y").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&file), 0o600);
            assert_eq!(mode(&folder), 0o700);
        }
        #[cfg(windows)]
        {
            let user = windows::user();
            for path in [&file, &folder, &inside] {
                let acl = windows::access_list(path);
                // Protected: nothing comes from the folder above; what the folder holds
                // inherits the folder's own grants.
                if path != &inside {
                    assert!(acl.starts_with("D:P"), "{}: {acl}", path.display());
                }
                assert!(acl.contains(&user) && acl.contains(";;;SY)") && acl.contains(";;;BA)"), "{acl}");
                // Everyone, Users and Authenticated Users get nothing.
                for other in [";;;WD)", ";;;BU)", ";;;AU)"] {
                    assert!(!acl.contains(other), "{}: {acl}", path.display());
                }
            }
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
    }
}
