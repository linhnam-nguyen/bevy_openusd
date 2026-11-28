//! Native mapped storage for private, immutable copies of captured USD bytes.
//!
//! Never map an authored or externally supplied path. Logical resolver bindings
//! remain those of the original file. Platform enforcement is established before
//! the native unsafe opt-in. Unsupported storage returns the owned buffer.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use openusd::ar::SharedBuffer;

const MAX_RETAINED_BYTES: usize = 2 * 1024 * 1024 * 1024;
const MAX_RETAINED_OBJECTS: usize = 2048;

#[derive(Default)]
struct RetainedMappings {
    bytes: usize,
    objects: HashMap<blake3::Hash, SharedBuffer>,
}

static RETAINED: OnceLock<Mutex<RetainedMappings>> = OnceLock::new();

/// The bound applies to the whole process, including maps retained by USD.
/// Do not evict an admitted map or recycle its backing while the process runs.
pub(super) fn mapped_copy(bytes: &SharedBuffer) -> Option<SharedBuffer> {
    if bytes.is_empty() || bytes.is_mapping() || bytes.len() > MAX_RETAINED_BYTES {
        return None;
    }
    let key = blake3::hash(bytes.as_ref());
    let mut retained = RETAINED.get_or_init(Default::default).lock().ok()?;
    if let Some(view) = retained.objects.get(&key) {
        return (view.as_ref() == bytes.as_ref()).then(|| view.clone());
    }
    if retained.objects.len() >= MAX_RETAINED_OBJECTS
        || retained.bytes.checked_add(bytes.len())? > MAX_RETAINED_BYTES
    {
        return None;
    }
    let view = platform::map(bytes.as_ref()).ok()?;
    if !view.is_mapping() || view.as_ref() != bytes.as_ref() {
        return None;
    }
    retained.bytes += bytes.len();
    retained.objects.insert(key, view.clone());
    Some(view)
}

#[cfg(target_os = "linux")]
mod platform {
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::MetadataExt;

    use openusd::ar::{DefaultResolver, ResolvedPath, Resolver, SharedBuffer};

    pub(super) fn map(bytes: &[u8]) -> io::Result<SharedBuffer> {
        // SAFETY: name is NUL-terminated; flags are the documented memfd flags.
        let fd = unsafe {
            libc::memfd_create(
                c"nemeton-usd".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: memfd_create returned a new descriptor owned by this function.
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.write_all(bytes)?;
        let seals =
            libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
        // SAFETY: descriptor is live; fcntl command takes an integer seal mask.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: same live descriptor; F_GET_SEALS takes no third argument.
        let actual = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
        if actual < 0 || actual & seals != seals {
            return Err(io::Error::other("immutable memfd seals unavailable"));
        }
        let path = ResolvedPath::new(format!("/proc/self/fd/{}", file.as_raw_fd()));
        let sealed = file.metadata()?;
        let resolved = std::fs::metadata(path.as_ref())?;
        if (sealed.dev(), sealed.ino()) != (resolved.dev(), resolved.ino()) {
            return Err(io::Error::other("sealed fd is unavailable through procfs"));
        }
        // SAFETY: the live fd resolves to the sealed memfd, and write, shrink,
        // grow and further seal changes are denied by the kernel for every fd.
        // The resolver is used only here. Mapping retains the sealed inode.
        let resolver = unsafe { DefaultResolver::new().map_files() };
        resolver
            .open_asset(&path)?
            .into_buffer()
            .map(|bytes| bytes.into_shared())
    }
}

#[cfg(windows)]
mod platform {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Write};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::{Path, PathBuf};
    use std::ptr;

    use openusd::ar::{DefaultResolver, ResolvedPath, Resolver, SharedBuffer};
    use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX, FILE_NAME_NORMALIZED,
        FileDispositionInfoEx, GetDriveTypeW, GetFileInformationByHandle,
        GetFinalPathNameByHandleW, GetVolumeInformationByHandleW, SetFileInformationByHandle,
        VOLUME_NAME_GUID,
    };

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    // A volume-GUID root is stable without a restrictive directory handle.
    // Protect only a freshly created direct child of that root, never the
    // shared temp directory, profile, project directory, or volume root.
    // The guard is dropped before TempDir performs its normal cleanup.
    pub(super) struct PrivateNamespace {
        guard: File,
        directory: tempfile::TempDir,
    }

    impl PrivateNamespace {
        pub(super) fn acquire() -> io::Result<Self> {
            let temporary = std::env::temp_dir().canonicalize()?;
            // Select a fixed local drive, not a UNC, SUBST or remote namespace.
            let spelling = temporary.to_string_lossy();
            let tail = spelling.strip_prefix(r"\\?\").unwrap_or(&spelling);
            if tail.as_bytes().get(1) != Some(&b':')
                || !tail.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            {
                return Err(io::Error::other("non-local immutable backing path"));
            }
            let drive = PathBuf::from(format!("{}\\", &tail[..2]));
            // SAFETY: drive path is a NUL-terminated drive root.
            if unsafe { GetDriveTypeW(wide(&drive).as_ptr()) } != 3 {
                return Err(io::Error::other(
                    "immutable backing requires a fixed local drive",
                ));
            }
            // Query metadata only, sharing read/write/delete. Do not retain a
            // common root handle across allocation, writing, mapping or unlink.
            let root = OpenOptions::new()
                .access_mode(0x80) // FILE_READ_ATTRIBUTES
                .share_mode(0x1 | 0x2 | 0x4)
                .custom_flags(0x0200_0000 | 0x0020_0000)
                .open(&drive)?;
            let volume = volume_guid_path(&root)?;
            drop(root);
            let directory = tempfile::Builder::new()
                .prefix("nemeton-sealed-usd-")
                .tempdir_in(&volume)?;
            if directory.path().parent() != Some(volume.as_path()) {
                return Err(io::Error::other(
                    "backing namespace is not a direct volume child",
                ));
            }
            let guard = OpenOptions::new()
                .read(true)
                .share_mode(0x1)
                .custom_flags(0x0200_0000 | 0x0020_0000)
                .open(directory.path())?;
            let namespace = Self { guard, directory };
            namespace.verify()?;
            require_ntfs(&namespace.guard)?;
            Ok(namespace)
        }

        pub(super) fn path(&self) -> &Path {
            self.directory.path()
        }

        fn verify(&self) -> io::Result<()> {
            let metadata = self.guard.metadata()?;
            if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
                return Err(io::Error::other(
                    "reparse point or non-directory backing namespace",
                ));
            }
            Ok(())
        }
    }

    fn require_ntfs(directory: &File) -> io::Result<()> {
        let mut flags = 0u32;
        let mut filesystem = [0u16; 32];
        // SAFETY: handle is live and both output buffers have the supplied size.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                directory.as_raw_handle(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut flags,
                filesystem.as_mut_ptr(),
                filesystem.len() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let end = filesystem
            .iter()
            .position(|v| *v == 0)
            .unwrap_or(filesystem.len());
        if flags & 0x8 == 0 || String::from_utf16_lossy(&filesystem[..end]) != "NTFS" {
            return Err(io::Error::other(
                "immutable USD backing requires NTFS persistent ACLs",
            ));
        }
        Ok(())
    }

    fn volume_guid_path(root: &File) -> io::Result<PathBuf> {
        let mut output = [0u16; 64];
        // SAFETY: root is a live handle and the output array is writable.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                root.as_raw_handle(),
                output.as_mut_ptr(),
                output.len() as u32,
                VOLUME_NAME_GUID | FILE_NAME_NORMALIZED,
            )
        } as usize;
        if len == 0 || len >= output.len() {
            return Err(io::Error::other(
                "immutable backing volume has no stable GUID path",
            ));
        }
        let path = std::ffi::OsString::from_wide(&output[..len]);
        let spelling = path.to_string_lossy();
        if !spelling.starts_with(r"\\?\Volume{") || !spelling.ends_with("}\\") {
            return Err(io::Error::other(
                "immutable backing drive is not a volume root",
            ));
        }
        Ok(path.into())
    }

    fn file_identity(file: &File) -> io::Result<(u32, u32, u32)> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file is live and info can receive the complete identity.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    }

    fn unlink_mapped(path: &Path, expected: (u32, u32, u32)) -> io::Result<()> {
        const DELETE: u32 = 0x0001_0000;
        let file = OpenOptions::new()
            .access_mode(DELETE)
            .share_mode(0x1 | 0x4)
            .custom_flags(0x0020_0000)
            .open(path)?;
        if file_identity(&file)? != expected {
            return Err(io::Error::other(
                "immutable backing path changed before unlink",
            ));
        }
        let info = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        };
        // SAFETY: file is a live delete handle and the initialized disposition
        // record has the type and size required by FileDispositionInfoEx.
        if unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfoEx,
                ptr::from_ref(&info).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn create_sealed_writer(path: &Path) -> io::Result<File> {
        // Protected DACL with OWNER RIGHTS ACE (not CREATOR OWNER). The ACE
        // suppresses the owner's implicit WRITE_DAC permission. Future opens
        // grant only file read + delete, never write, append or ACL changes.
        // The sole write handle is issued by CREATE_NEW, not by opening an
        // existing file. If the platform refuses that access, fall back.
        let sddl: Vec<u16> = "D:P(A;;FRSD;;;OW)".encode_utf16().chain(Some(0)).collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: SDDL is NUL terminated; output pointer is writable.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        // SAFETY: path is NUL-terminated, descriptor valid until call returns;
        // CREATE_NEW cannot open/modify an existing object. Share only reads.
        let handle = unsafe {
            CreateFileW(
                wide(path).as_ptr(),
                0x4000_0000,
                0x1,
                &attributes,
                1,
                0x80 | 0x0020_0000,
                ptr::null_mut(),
            )
        };
        let error = if handle == INVALID_HANDLE_VALUE {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        // SAFETY: conversion allocated the descriptor using LocalAlloc.
        unsafe {
            LocalFree(descriptor);
        }
        if let Some(error) = error {
            return Err(error);
        }
        // SAFETY: CreateFileW returned a new, non-inheritable owned handle.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    pub(super) fn map(bytes: &[u8]) -> io::Result<SharedBuffer> {
        let namespace = PrivateNamespace::acquire()?;
        let path = namespace.path().join("source.usdc");
        let mut writer = create_sealed_writer(&path)?;
        writer.write_all(bytes)?;
        writer.sync_all()?;
        let identity = file_identity(&writer)?;
        // Acquire the no-delete reader BEFORE closing the unique write handle.
        // The reader shares the already open writer, but no delete. No window
        // exists in which another file can replace the name before mapping.
        let guard = OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .custom_flags(0x0020_0000)
            .open(&path)?;
        if guard.metadata()?.file_attributes() & 0x400 != 0 || file_identity(&guard)? != identity {
            return Err(io::Error::other(
                "immutable backing identity changed before sealing",
            ));
        }
        drop(writer);
        // A second no-write/no-delete handle confirms no writable handle
        // remains. The protected DACL forbids future writes and ACL changes
        // by unprivileged processes. Keep both guards during native open.
        let read_guard = OpenOptions::new()
            .read(true)
            .share_mode(0x1)
            .custom_flags(0x0020_0000)
            .open(&path)?;
        if read_guard.metadata()?.file_attributes() & 0x400 != 0
            || file_identity(&read_guard)? != identity
        {
            return Err(io::Error::other(
                "sealed backing identity changed before native open",
            ));
        }
        // Recheck the directory after the protected file has been admitted.
        // NTFS cannot turn a nonempty directory into a reparse point; its
        // only child is now held without delete sharing. A pre-creation
        // reparse/substitution cannot silently change the writer identity.
        namespace.verify()?;
        // SAFETY: newly created local NTFS file, protected OWNER RIGHTS ACL,
        // unique writer closed, and two no-delete file handles identifying
        // the created object. Its only directory component below the stable
        // volume-GUID root is the guarded non-reparse private directory.
        // No unprivileged writer can overwrite or truncate the backing,
        // including after unlink. The existing OS/admin trust boundary
        // excludes backup/restore privilege, raw disk and volume management.
        let resolver = unsafe { DefaultResolver::new().map_files() };
        let view = resolver
            .open_asset(&ResolvedPath::new(path.clone()))?
            .into_buffer()?
            .into_shared();
        drop(read_guard);
        drop(guard);
        // Avoid unbounded on-disk retention: if the OS cannot unlink a live
        // mapping safely, drop the map and return to the ordinary owned path.
        // Unlink only, never modify the mapped file. The native map retains
        // its original file object when unlink succeeds.
        if let Err(error) = unlink_mapped(&path, identity) {
            drop(view);
            return Err(error);
        }
        drop(namespace);
        Ok(view)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use openusd::ar::SharedBuffer;
    use std::io;

    pub(super) fn map(_bytes: &[u8]) -> io::Result<SharedBuffer> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no immutable backing primitive",
        ))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/live/sealed_source_tests.rs"]
mod tests;
